use std::io::{Seek, SeekFrom, Write};

use std::fs;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Error};

use clap::{Parser, ValueEnum, arg, command};

use rayon::prelude::*;

use iso2god::executable::TitleInfo;
use iso2god::god::ContentType;
use iso2god::{game_list, god, iso};

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
#[command(color = clap::ColorChoice::Never)]
struct Cli {
    /// ISO file to convert
    source_iso: PathBuf,

    /// A folder to write resulting GOD files to
    dest_dir: PathBuf,

    /// Do not convert anything, just print the title info
    #[arg(long)]
    dry_run: bool,

    /// Set game title
    #[arg(long, value_name = "TITLE")]
    game_title: Option<String>,

    /// Whether to trim off unused space from the ISO image;
    /// passing no --trim flag at all is equivalent to "from-end"
    #[arg(
        verbatim_doc_comment,
        long,
        value_enum,
        require_equals = true,
        num_args = 0..=1,
        default_missing_value = "from-end"
    )]
    trim: Option<TrimMode>,

    /// Number of worker threads to use
    #[arg(long, short = 'j', value_name = "N", default_value_t = 1)]
    num_threads: usize,

    /// Write the CON header and DEST_DIR/layout.json (hash chain, sizes, offsets) instead of
    /// the part files, so that the part files can be built on the fly from the ISO
    #[arg(long)]
    layout: bool,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Default, ValueEnum)]
enum TrimMode {
    /// (default) Trim unallocated space from the end
    #[default]
    FromEnd,

    /// Trim nothing
    None,
    // TODO
    // FullRebuild,
}

fn main() -> Result<(), Error> {
    let args = Cli::parse();

    if args.num_threads == 1 {
        eprintln!(
            "The default number of threads was changed to 1 because of the problems witn Windows and/or hard drives."
        );
        eprintln!(
            "If you don't use Windows or use and SSD, might be worth increasing it with the -j <N> flag!"
        );
    }

    rayon::ThreadPoolBuilder::new()
        .num_threads(args.num_threads)
        .build_global()?;

    println!("extracting ISO metadata");

    let source_iso_file = File::open(&args.source_iso).context("error opening source ISO file")?;

    let source_iso_file_meta =
        fs::metadata(&args.source_iso).context("error reading source ISO file metadata")?;

    let mut source_iso =
        iso::IsoReader::read(source_iso_file).context("error reading source ISO")?;

    let title_info =
        TitleInfo::from_image(&mut source_iso).context("error reading image executable")?;

    let exe_info = title_info.execution_info;
    let content_type = title_info.content_type;

    {
        let title_id = format!("{:08X}", exe_info.title_id);
        let name = game_list::find_title_by_id(exe_info.title_id).unwrap_or("(unknown)".to_owned());

        println!("Title ID: {title_id}");
        println!("    Name: {name}");
        match content_type {
            ContentType::GamesOnDemand => println!("    Type: Games on Demand"),
            ContentType::XboxOriginal => println!("    Type: Xbox Original"),
        }
    }

    if args.dry_run {
        return Ok(());
    }

    let data_size = if args.trim.unwrap_or_default() == TrimMode::FromEnd {
        source_iso.get_max_used_prefix_size()
    } else {
        let root_offset = source_iso.volume_descriptor.root_offset;
        source_iso_file_meta.len() - root_offset
    };

    let block_count = data_size.div_ceil(god::BLOCK_SIZE);
    let part_count = block_count.div_ceil(god::BLOCKS_PER_PART);

    let file_layout = god::FileLayout::new(&args.dest_dir, &exe_info, content_type);

    let game_title = args
        .game_title
        .clone()
        .or(game_list::find_title_by_id(exe_info.title_id));

    if args.layout {
        return write_layout(
            &args,
            &source_iso,
            source_iso_file_meta.len(),
            data_size,
            block_count,
            part_count,
            &file_layout,
            &exe_info,
            content_type,
            game_title,
        );
    }

    println!("clearing data directory");

    ensure_empty_dir(&file_layout.data_dir_path()).context("error clearing data directory")?;

    println!("writing part files:  0/{part_count}");

    let progress = AtomicUsize::new(0);

    (0..part_count).into_par_iter().try_for_each(|part_index| {
        let mut iso_data_volume = File::open(&args.source_iso)?;
        iso_data_volume.seek(SeekFrom::Start(source_iso.volume_descriptor.root_offset))?;

        let part_file = file_layout.part_file_path(part_index);

        let part_file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&part_file)
            .context("error creating part file")?;

        god::write_part(iso_data_volume, part_index, part_file)
            .context("error writing part file")?;

        let cur = 1 + progress.fetch_add(1, Ordering::Relaxed);
        println!("writing part files: {cur:2}/{part_count}");

        Ok::<_, anyhow::Error>(())
    })?;

    println!("calculating MHT hash chain");

    let mut mht =
        read_part_mht(&file_layout, part_count - 1).context("error reading part file MHT")?;

    for prev_part_index in (0..part_count - 1).rev() {
        let mut prev_mht =
            read_part_mht(&file_layout, prev_part_index).context("error reading part file MHT")?;

        prev_mht.add_hash(&mht.digest());

        write_part_mht(&file_layout, prev_part_index, &prev_mht)
            .context("error writing part file MHT")?;

        mht = prev_mht;
    }

    let last_part_size = fs::metadata(file_layout.part_file_path(part_count - 1))
        .map(|m| m.len())
        .context("error reading part file")?;

    println!("writing con header");

    write_con_header(
        &file_layout,
        &exe_info,
        content_type,
        block_count,
        part_count,
        last_part_size,
        &mht.digest(),
        game_title,
    )?;

    println!("done");

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_con_header(
    file_layout: &god::FileLayout,
    exe_info: &iso2god::executable::TitleExecutionInfo,
    content_type: ContentType,
    block_count: u64,
    part_count: u64,
    last_part_size: u64,
    mht_digest: &[u8; 20],
    game_title: Option<String>,
) -> Result<(), Error> {
    let mut con_header = god::ConHeaderBuilder::new()
        .with_execution_info(exe_info)
        .with_block_counts(block_count as u32, 0)
        .with_data_parts_info(
            part_count as u32,
            last_part_size + (part_count - 1) * god::BLOCK_SIZE * 0xa290,
        )
        .with_content_type(content_type)
        .with_mht_hash(mht_digest);

    if let Some(game_title) = game_title {
        con_header = con_header.with_game_title(&game_title);
    }

    let con_header = con_header.finalize();

    if let Some(parent) = file_layout.con_header_file_path().parent() {
        fs::create_dir_all(parent).context("error creating the header's directory")?;
    }
    let mut con_header_file = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(file_layout.con_header_file_path())
        .context("cannot open con header file")?;

    con_header_file
        .write_all(&con_header)
        .context("error writing con header file")?;
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn json_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn relative(dest_dir: &Path, path: &Path) -> String {
    path.strip_prefix(dest_dir)
        .unwrap_or(path)
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// The part files' contents without the part files: per part its master hash list (with the hash chain), file size
/// and the range of the data volume it holds; the CON header is written as usual.
#[allow(clippy::too_many_arguments)]
fn write_layout(
    args: &Cli,
    source_iso: &iso::IsoReader<File>,
    iso_size: u64,
    data_size: u64,
    block_count: u64,
    part_count: u64,
    file_layout: &god::FileLayout,
    exe_info: &iso2god::executable::TitleExecutionInfo,
    content_type: ContentType,
    game_title: Option<String>,
) -> Result<(), Error> {
    let root_offset = source_iso.volume_descriptor.root_offset;
    println!("hashing parts:  0/{part_count}");
    let progress = AtomicUsize::new(0);

    let mut parts = (0..part_count)
        .into_par_iter()
        .map(|part_index| {
            let mut iso_data_volume = File::open(&args.source_iso)?;
            iso_data_volume.seek(SeekFrom::Start(root_offset))?;
            let layout = god::part_layout(iso_data_volume, part_index).context("error hashing part")?;
            let cur = 1 + progress.fetch_add(1, Ordering::Relaxed);
            println!("hashing parts: {cur:2}/{part_count}");
            Ok::<_, anyhow::Error>(layout)
        })
        .collect::<Result<Vec<_>, _>>()?;

    // The hash chain, as the conversion adds it: each part's list ends with the digest of the next one's.
    for prev in (0..parts.len().saturating_sub(1)).rev() {
        let next_digest = parts[prev + 1].master_hash_list.digest();
        parts[prev].master_hash_list.add_hash(&next_digest);
    }

    let last_part_size = parts.last().map(|p| p.file_size).unwrap_or(0);
    write_con_header(
        file_layout,
        exe_info,
        content_type,
        block_count,
        part_count,
        last_part_size,
        &parts[0].master_hash_list.digest(),
        game_title,
    )?;

    let mut json = String::from("{\n");
    json += "  \"format\": 1,\n";
    json += &format!("  \"title_id\": \"{:08X}\",\n", exe_info.title_id);
    json += &format!("  \"root_offset\": {root_offset},\n");
    json += &format!("  \"iso_size\": {iso_size},\n");
    json += &format!("  \"data_size\": {data_size},\n");
    json += &format!("  \"block_count\": {block_count},\n");
    json += &format!(
        "  \"header\": {},\n",
        json_string(&relative(&args.dest_dir, &file_layout.con_header_file_path()))
    );
    json += "  \"parts\": [\n";
    let mut volume_offset = 0u64;
    for (index, part) in parts.iter().enumerate() {
        json += &format!(
            "    {{\"file\": {}, \"size\": {}, \"volume_offset\": {}, \"volume_bytes\": {}, \"mht\": \"{}\"}}{}\n",
            json_string(&relative(&args.dest_dir, &file_layout.part_file_path(index as u64))),
            part.file_size,
            volume_offset,
            part.volume_bytes,
            hex(part.master_hash_list.bytes()),
            if index + 1 < parts.len() { "," } else { "" }
        );
        volume_offset += god::BLOCKS_PER_PART * god::BLOCK_SIZE;
    }
    json += "  ]\n}\n";
    fs::write(args.dest_dir.join("layout.json"), json).context("error writing layout.json")?;
    println!("done");
    Ok(())
}

fn ensure_empty_dir(path: &Path) -> Result<(), Error> {
    if fs::exists(path)? {
        fs::remove_dir_all(path)?;
    };
    fs::create_dir_all(path)?;
    Ok(())
}

fn read_part_mht(file_layout: &god::FileLayout, part_index: u64) -> Result<god::HashList, Error> {
    let part_file = file_layout.part_file_path(part_index);
    let mut part_file = File::options().read(true).open(part_file)?;
    god::HashList::read(&mut part_file)
}

fn write_part_mht(
    file_layout: &god::FileLayout,
    part_index: u64,
    mht: &god::HashList,
) -> Result<(), Error> {
    let part_file = file_layout.part_file_path(part_index);
    let mut part_file = File::options().write(true).open(part_file)?;
    mht.write(&mut part_file)?;
    Ok(())
}
