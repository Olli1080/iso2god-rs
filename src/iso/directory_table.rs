use byteorder::{LE, ReadBytesExt};

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};

use bitflags::bitflags;

use anyhow::{Error, bail};

use super::*;

/// Guards against directory entries that point back at an ancestor table.
const MAX_DIRECTORY_DEPTH: u32 = 64;

pub struct DirectoryTable {
    pub sector: u32,
    pub size: u32,
    pub entries: Vec<DirectoryEntry>,
}

pub struct DirectoryEntry {
    pub attributes: DirectoryEntryAttributes,
    pub name: String,
    pub name_length: u8,
    pub sector: u32,
    pub size: u32,
    pub subtree_left: u16,
    pub subtree_right: u16,
    pub subdirectory: Option<DirectoryTable>,
}

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct DirectoryEntryAttributes: u8 {
        const ARCHIVE = 0x20;
        const DIRECTORY = 0x10;
        const HIDDEN = 0x02;
        const NORMAL = 0x80;
        const READ_ONLY = 0x01;
        const SYSTEM = 0x04;
    }
}

impl DirectoryTable {
    pub fn read_root<R: Read + Seek>(
        mut reader: R,
        volume: &VolumeDescriptor,
    ) -> Result<DirectoryTable, Error> {
        Self::read(
            &mut reader,
            volume,
            volume.root_directory_sector,
            volume.root_directory_size,
        )
    }

    /// A directory table is a binary tree: every entry holds the offsets (in 4-byte units from the start of the
    /// table) of its left and right subtrees, 0 meaning none. The tree is walked from the entry at offset 0.
    /// Reading the table front to back instead would see unused slots and stale entries, and treating a
    /// zero-size file (common on retail discs) as the end of the table would skip every entry after it.
    fn read<R: Read + Seek>(
        reader: &mut R,
        volume: &VolumeDescriptor,
        sector: u32,
        size: u32,
    ) -> Result<DirectoryTable, Error> {
        Self::read_at_depth(reader, volume, sector, size, 0)
    }

    fn read_at_depth<R: Read + Seek>(
        reader: &mut R,
        volume: &VolumeDescriptor,
        sector: u32,
        size: u32,
        depth: u32,
    ) -> Result<DirectoryTable, Error> {
        if depth > MAX_DIRECTORY_DEPTH {
            bail!("directory tree deeper than {MAX_DIRECTORY_DEPTH} levels");
        }

        let mut table = vec![0_u8; size as usize];
        reader.seek(SeekFrom::Start(
            (sector as u64) * volume.sector_size + volume.root_offset,
        ))?;
        reader.read_exact(&mut table)?;

        let mut entries = Vec::<DirectoryEntry>::new();
        let mut visited = HashSet::<usize>::new();
        let mut pending = vec![0_usize];

        while let Some(offset) = pending.pop() {
            if !visited.insert(offset) {
                continue;
            }
            let Some(mut entry) = DirectoryEntry::parse(&table, offset)? else {
                continue;
            };
            if entry.is_directory() {
                entry.subdirectory = Some(Self::read_at_depth(
                    reader,
                    volume,
                    entry.sector,
                    entry.size,
                    depth + 1,
                )?);
            }
            for subtree in [entry.subtree_right, entry.subtree_left] {
                if subtree != 0 {
                    pending.push(subtree as usize * 4);
                }
            }
            entries.push(entry);
        }

        Ok(DirectoryTable {
            sector,
            size,
            entries,
        })
    }

    pub fn get_entry(&self, name: &str) -> Option<&DirectoryEntry> {
        self.entries
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(name))
    }
}

impl DirectoryEntry {
    /// The entry at `offset` of a directory table, or None for an unused slot (0xff padding) or an
    /// offset outside the table. The subdirectory is not read here.
    fn parse(table: &[u8], offset: usize) -> Result<Option<DirectoryEntry>, Error> {
        const HEADER: usize = 14;
        if offset + HEADER > table.len() {
            return Ok(None);
        }
        let mut header = &table[offset..offset + HEADER];

        let subtree_left = header.read_u16::<LE>()?;
        let subtree_right = header.read_u16::<LE>()?;
        if subtree_left == 0xffff && subtree_right == 0xffff {
            return Ok(None);
        }

        let sector = header.read_u32::<LE>()?;
        let size = header.read_u32::<LE>()?;
        let attributes = DirectoryEntryAttributes::from_bits_truncate(header.read_u8()?);
        let name_length = header.read_u8()?;

        let name_end = offset + HEADER + name_length as usize;
        if name_length == 0 || name_end > table.len() {
            bail!("malformed directory entry at table offset {offset:#x}");
        }
        let name = String::from_utf8_lossy(&table[offset + HEADER..name_end]).into_owned();

        Ok(Some(DirectoryEntry {
            subtree_left,
            subtree_right,
            sector,
            size,
            attributes,
            name_length,
            name,
            subdirectory: None,
        }))
    }

    pub fn is_directory(&self) -> bool {
        self.attributes
            .contains(DirectoryEntryAttributes::DIRECTORY)
    }
}
