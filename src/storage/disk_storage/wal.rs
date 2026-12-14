use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::core::db_error::DbError;
use crate::core::number_conversion::offset_to_usize;
use crate::storage::disk_storage::file_manager::FileManager;

const INIT_CAP_TRANSACTION: usize = 1 << 10;
const POISON_NUMBER: [u8; 8] = 0xdead_beef_dead_beef_u64.to_be_bytes();
const CRC32C_POLY: u32 = 0x82F6_3B78;

#[allow(clippy::indexing_slicing)]
const fn generate_crc32c_tables() -> [[u32; 256]; 8] {
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ CRC32C_POLY
            } else {
                crc >> 1
            };
            bit += 1;
        }
        tables[0][i] = crc;
        i += 1;
    }

    let mut t = 1usize;
    while t < 8 {
        let mut j = 0usize;
        while j < 256 {
            let prev = tables[t - 1][j];
            tables[t][j] = (prev >> 8) ^ tables[0][(prev & 0xFF) as usize];
            j += 1;
        }
        t += 1;
    }
    tables
}

const CRC32C_TABLES: [[u32; 256]; 8] = generate_crc32c_tables();

#[inline]
fn table_lookup(table_idx: usize, byte: u8) -> u32 {
    CRC32C_TABLES
        .get(table_idx)
        .and_then(|row| row.get(usize::from(byte)))
        .copied()
        .unwrap_or(0)
}

/// Computes a Slice-by-8 Castagnoli CRC32C update over `data`.
fn crc32c_update(mut crc: u32, data: &[u8]) -> u32 {
    crc = !crc;
    let (chunks, remainder) = data.as_chunks::<8>();
    for &[b0, b1, b2, b3, b4, b5, b6, b7] in chunks {
        let lo = u32::from_le_bytes([b0, b1, b2, b3]) ^ crc;
        let hi = u32::from_le_bytes([b4, b5, b6, b7]);
        crc = table_lookup(7, (lo & 0xFF) as u8)
            ^ table_lookup(6, ((lo >> 8) & 0xFF) as u8)
            ^ table_lookup(5, ((lo >> 16) & 0xFF) as u8)
            ^ table_lookup(4, ((lo >> 24) & 0xFF) as u8)
            ^ table_lookup(3, (hi & 0xFF) as u8)
            ^ table_lookup(2, ((hi >> 8) & 0xFF) as u8)
            ^ table_lookup(1, ((hi >> 16) & 0xFF) as u8)
            ^ table_lookup(0, ((hi >> 24) & 0xFF) as u8);
    }
    for &b in remainder {
        crc = (crc >> 8) ^ table_lookup(0, ((crc ^ u32::from(b)) & 0xFF) as u8);
    }
    !crc
}

/// Identifies which backing file a WAL record targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileId {
    Node = 0,
    Structure = 1,
    Reverse = 2,
    Data = 3,
    NodeId = 4,
    NodeValue = 5,
}

impl FileId {
    /// Converts a `u8` value into an `Option<FileId>`.
    #[must_use]
    pub fn from_u8(val: u8) -> Option<Self> {
        match val {
            0 => Some(Self::Node),
            1 => Some(Self::Structure),
            2 => Some(Self::Reverse),
            3 => Some(Self::Data),
            4 => Some(Self::NodeId),
            5 => Some(Self::NodeValue),
            _ => None,
        }
    }

    #[inline]
    const fn bit_mask(self) -> u8 {
        1u8 << (self as u8)
    }
}

/// A single operation to be replayed against a data file.
#[derive(Debug, Clone)]
pub enum WalRecord {
    /// Overwrite bytes at the given offset.
    Write {
        file_id: FileId,
        offset: u64,
        start_bytes: u64,
        len_bytes: u64,
    },
    /// Zero out the byte range `[offset, end)`.
    Zero {
        file_id: FileId,
        offset: u64,
        end: u64,
    },
    /// Grow the file, recording the target `size` so replay can skip redundant resizes.
    IncreaseFileSize { file_id: FileId, size: u64 },
}

impl WalRecord {
    /// Returns the [`FileId`] this record targets.
    #[must_use]
    pub fn file_id(&self) -> FileId {
        match self {
            Self::Write { file_id, .. }
            | Self::Zero { file_id, .. }
            | Self::IncreaseFileSize { file_id, .. } => *file_id,
        }
    }

    const fn serialized_len(&self) -> usize {
        match self {
            Self::Write { .. } => 26,
            Self::Zero { .. } => 18,
            Self::IncreaseFileSize { .. } => 10,
        }
    }
}

#[derive(Debug)]
pub enum WalError {
    DifferentLengths,
}

#[derive(Debug, Clone, Copy)]
enum OverlaySource {
    Arena { offset: u64, len: u64 },
    Zero,
}

#[derive(Debug, Clone, Copy)]
struct MapInfo {
    end: u64,
    source: OverlaySource,
}

impl MapInfo {
    const fn new(end: u64, source: OverlaySource) -> Self {
        Self { end, source }
    }
}

#[derive(Debug, Default)]
struct WalOverlay {
    map_writes: BTreeMap<(FileId, u64), MapInfo>,
    indexed_up_to: usize,
}

/// A group of [`WalRecord`]s that are committed atomically.
///
/// Writes append directly to `arena_buf` and `records` with zero tree-map overhead;
/// the disjoint interval index for read-your-own-writes (`read_bytes`) is built
/// lazily only if an uncommitted read hits a file dirtied by this transaction.
#[derive(Debug)]
pub struct WalTransaction {
    pub records: Vec<WalRecord>,
    pub arena_buf: Vec<u8>,
    overlay: RefCell<WalOverlay>,
    dirty_files_mask: u8,
}

impl Default for WalTransaction {
    fn default() -> Self {
        Self::new()
    }
}

fn poison_dst(dst: &mut [u8]) {
    let n = dst.len().min(POISON_NUMBER.len());
    if let (Some(dst_head), Some(poison_head)) = (dst.get_mut(..n), POISON_NUMBER.get(..n)) {
        dst_head.copy_from_slice(poison_head);
    }
}

fn split_right_tail(
    file_id: FileId,
    new_end: u64,
    meta: MapInfo,
) -> ((FileId, u64), MapInfo) {
    let source = match meta.source {
        OverlaySource::Zero => OverlaySource::Zero,
        OverlaySource::Arena { offset, len } => {
            let delta = meta.end - new_end;
            OverlaySource::Arena {
                offset: offset + len - delta,
                len: delta,
            }
        }
    };
    ((file_id, new_end), MapInfo::new(meta.end, source))
}

fn truncate_left_source(source: &mut OverlaySource, kept_len: u64) {
    if let OverlaySource::Arena { len, .. } = source {
        *len = kept_len;
    }
}

fn insert_disjoint(
    map_writes: &mut BTreeMap<(FileId, u64), MapInfo>,
    file_id: FileId,
    new_offset: u64,
    len: u64,
    source: OverlaySource,
) {
    if len == 0 {
        return;
    }

    let new_end = new_offset.saturating_add(len);
    let mut right_tail: Option<((FileId, u64), MapInfo)> = None;

    if let Some((&(_, start_offset), meta)) = map_writes
        .range_mut((file_id, 0)..(file_id, new_offset))
        .next_back()
        && meta.end > new_offset
    {
        if meta.end > new_end {
            right_tail = Some(split_right_tail(file_id, new_end, *meta));
        }
        meta.end = new_offset;
        truncate_left_source(&mut meta.source, new_offset - start_offset);
    }

    if let Some((key, meta)) = right_tail {
        map_writes.insert(key, meta);
    } else {
        loop {
            let next_entry = map_writes
                .range((file_id, new_offset)..(file_id, new_end))
                .next()
                .map(|(&(_, start), &meta)| (start, meta));

            let Some((start, meta)) = next_entry else {
                break;
            };
            map_writes.remove(&(file_id, start));
            if meta.end > new_end {
                right_tail = Some(split_right_tail(file_id, new_end, meta));
                break;
            }
        }
        if let Some((key, meta)) = right_tail {
            map_writes.insert(key, meta);
        }
    }

    map_writes.insert((file_id, new_offset), MapInfo::new(new_end, source));
}

impl WalTransaction {
    /// Creates a new, empty transaction.
    #[must_use]
    pub fn new() -> Self {
        Self {
            records: Vec::new(),
            arena_buf: Vec::with_capacity(INIT_CAP_TRANSACTION),
            overlay: RefCell::new(WalOverlay::default()),
            dirty_files_mask: 0,
        }
    }

    fn from_deserialized(records: Vec<WalRecord>, arena_buf: Vec<u8>) -> Self {
        let mut mask = 0u8;
        for rec in &records {
            if matches!(rec, WalRecord::Write { .. } | WalRecord::Zero { .. }) {
                mask |= rec.file_id().bit_mask();
            }
        }
        Self {
            records,
            arena_buf,
            overlay: RefCell::new(WalOverlay::default()),
            dirty_files_mask: mask,
        }
    }

    /// Appends a [`WalRecord::Write`] overwriting `bytes` at `offset`.
    pub fn write_bytes(&mut self, file_id: FileId, offset: u64, bytes: &[u8]) {
        if bytes.is_empty() {
            let start_offset = self.arena_buf.len() as u64;
            self.records.push(WalRecord::Write {
                file_id,
                offset,
                start_bytes: start_offset,
                len_bytes: 0,
            });
            return;
        }
        let start_offset = self.arena_buf.len() as u64;
        let len_bytes = bytes.len() as u64;
        self.arena_buf.extend_from_slice(bytes);
        self.records.push(WalRecord::Write {
            file_id,
            offset,
            start_bytes: start_offset,
            len_bytes,
        });
        self.dirty_files_mask |= file_id.bit_mask();
    }

    /// Appends a [`WalRecord::Zero`] that zeroes the range `[offset, end)`.
    pub fn zero_mmap(&mut self, file_id: FileId, offset: u64, end: u64) {
        self.records.push(WalRecord::Zero {
            file_id,
            offset,
            end,
        });
        if end > offset {
            self.dirty_files_mask |= file_id.bit_mask();
        }
    }

    /// Appends a [`WalRecord::IncreaseFileSize`] recording the new target `size`.
    pub fn increase_file_size(&mut self, file_id: FileId, size: u64) {
        self.records
            .push(WalRecord::IncreaseFileSize { file_id, size });
    }

    fn sync_overlay(&self, overlay: &mut WalOverlay) {
        let Some(pending) = self.records.get(overlay.indexed_up_to..) else {
            return;
        };
        for record in pending {
            match *record {
                WalRecord::Write {
                    file_id,
                    offset,
                    start_bytes,
                    len_bytes,
                } => {
                    insert_disjoint(
                        &mut overlay.map_writes,
                        file_id,
                        offset,
                        len_bytes,
                        OverlaySource::Arena {
                            offset: start_bytes,
                            len: len_bytes,
                        },
                    );
                }
                WalRecord::Zero {
                    file_id,
                    offset,
                    end,
                } if end > offset => {
                    insert_disjoint(
                        &mut overlay.map_writes,
                        file_id,
                        offset,
                        end - offset,
                        OverlaySource::Zero,
                    );
                }
                WalRecord::Zero { .. } | WalRecord::IncreaseFileSize { .. } => {}
            }
        }
        overlay.indexed_up_to = self.records.len();
    }

    /// Returns `true` if `file_id` has pending writes or zeroes recorded in this transaction.
    pub(crate) const fn has_writes(&self, file_id: FileId) -> bool {
        (self.dirty_files_mask & file_id.bit_mask()) != 0
    }

    /// Merges uncommitted overlay writes/zeroes for `file_id` directly over `dst` in place.
    pub(crate) fn apply_overlay(&self, file_id: FileId, offset: u64, dst: &mut [u8]) {
        let len = dst.len();
        if len == 0 || !self.has_writes(file_id) {
            return;
        }

        let mut overlay = self.overlay.borrow_mut();
        self.sync_overlay(&mut overlay);

        let read_end = offset.saturating_add(len as u64);
        let max_start = read_end.saturating_sub(1);
        let range = (Bound::Included((file_id, 0)), Bound::Included((file_id, max_start)));
        let mut iter = overlay.map_writes.range(range);

        while let Some((&(_, start_offset), meta)) = iter.next_back() {
            if meta.end <= offset {
                break;
            }

            let overlap_start = start_offset.max(offset);
            let overlap_end = meta.end.min(read_end);
            if overlap_start >= overlap_end {
                continue;
            }

            let dst_start = (overlap_start - offset) as usize;
            let dst_end = (overlap_end - offset) as usize;
            let Some(dst_slice) = dst.get_mut(dst_start..dst_end) else {
                continue;
            };

            match meta.source {
                OverlaySource::Zero => dst_slice.fill(0),
                OverlaySource::Arena {
                    offset: arena_off,
                    len: arena_len,
                } => {
                    let delta_start = overlap_start - start_offset;
                    let delta_end = meta.end - overlap_end;
                    let arena_start = (arena_off + delta_start) as usize;
                    let arena_end = (arena_off + arena_len - delta_end) as usize;
                    if let Some(src_slice) = self.arena_buf.get(arena_start..arena_end) {
                        dst_slice.copy_from_slice(src_slice);
                    }
                }
            }
        }
    }

    /// Reads bytes in `[offset, offset + dst.len())` by starting from `commited`
    /// and overlaying any uncommitted writes or zeroings recorded in this transaction.
    ///
    /// On length mismatch, writes a `0xdeadbeefdeadbeef` poison prefix to `dst` and
    /// returns [`WalError::DifferentLengths`].
    ///
    /// # Errors
    /// Returns [`WalError::DifferentLengths`] if `commited.len() != dst.len()`.
    pub fn read_bytes(
        &self,
        file_id: FileId,
        commited: &[u8],
        offset: u64,
        dst: &mut [u8],
    ) -> Result<(), WalError> {
        let len = commited.len();
        if len != dst.len() {
            poison_dst(dst);
            return Err(WalError::DifferentLengths);
        }

        dst.copy_from_slice(commited);
        self.apply_overlay(file_id, offset, dst);
        Ok(())
    }

    /// Serializes the transaction into a single contiguous byte buffer protected
    /// by a Castagnoli CRC32C checksum covering both the arena bytes and record payload.
    #[must_use]
    pub fn serialize(&self) -> Vec<u8> {
        let records_bytes_len: usize = self.records.iter().map(WalRecord::serialized_len).sum();
        let payload_len = 4usize + records_bytes_len;
        let total_len = 4 + 8 + self.arena_buf.len() + 4 + 4 + payload_len;

        let mut buf = Vec::with_capacity(total_len);
        buf.extend_from_slice(b"WALT");

        let arena_len_bytes = (self.arena_buf.len() as u64).to_le_bytes();
        buf.extend_from_slice(&arena_len_bytes);
        buf.extend_from_slice(&self.arena_buf);

        let payload_len_u32 = u32::try_from(payload_len)
            .expect("WAL transaction payload exceeds u32::MAX bytes");
        let records_len_u32 = u32::try_from(self.records.len())
            .expect("WAL transaction record count exceeds u32::MAX");
        let payload_len_bytes = payload_len_u32.to_le_bytes();
        buf.extend_from_slice(&payload_len_bytes);

        let checksum_pos = buf.len();
        buf.extend_from_slice(&[0u8; 4]);

        let payload_start = buf.len();
        buf.extend_from_slice(&records_len_u32.to_le_bytes());
        for record in &self.records {
            match record {
                WalRecord::Write {
                    file_id,
                    offset,
                    start_bytes,
                    len_bytes,
                } => {
                    buf.push(0);
                    buf.push(*file_id as u8);
                    buf.extend_from_slice(&offset.to_le_bytes());
                    buf.extend_from_slice(&start_bytes.to_le_bytes());
                    buf.extend_from_slice(&len_bytes.to_le_bytes());
                }
                WalRecord::Zero {
                    file_id,
                    offset,
                    end,
                } => {
                    buf.push(1);
                    buf.push(*file_id as u8);
                    buf.extend_from_slice(&offset.to_le_bytes());
                    buf.extend_from_slice(&end.to_le_bytes());
                }
                WalRecord::IncreaseFileSize { file_id, size } => {
                    buf.push(3);
                    buf.push(*file_id as u8);
                    buf.extend_from_slice(&size.to_le_bytes());
                }
            }
        }

        let mut crc = crc32c_update(0, &arena_len_bytes);
        crc = crc32c_update(crc, &self.arena_buf);
        crc = crc32c_update(crc, &payload_len_bytes);
        if let Some(payload_slice) = buf.get(payload_start..) {
            crc = crc32c_update(crc, payload_slice);
        }

        if let Some(checksum_slot) = buf.get_mut(checksum_pos..checksum_pos + 4) {
            checksum_slot.copy_from_slice(&crc.to_le_bytes());
        }
        buf
    }

    /// Deserializes every valid transaction from `file`, stopping cleanly at the
    /// first corrupted, truncated, or unverified record.
    ///
    /// Protects against corrupt lengths exceeding the remaining file size and
    /// verifies the CRC32C across both arena bytes and serialized records.
    ///
    /// # Errors
    /// Returns [`DbError::Io`] if seeking or querying file metadata fails.
    pub fn deserialize_all(file: &mut File) -> Result<Vec<Self>, DbError> {
        Self::deserialize_all_checked(file).map(|(txns, _)| txns)
    }

    pub(crate) fn deserialize_all_checked(file: &mut File) -> Result<(Vec<Self>, bool), DbError> {
        file.rewind()?;
        let file_len = file.metadata()?.len();
        let mut pos = 0u64;
        let mut valid_end_pos = 0u64;
        let mut transactions = Vec::new();

        loop {
            if file_len.saturating_sub(pos) < 12 {
                break;
            }
            let mut magic = [0u8; 4];
            if file.read_exact(&mut magic).is_err() || &magic != b"WALT" {
                break;
            }
            pos += 4;

            let mut arena_len_buf = [0u8; 8];
            if file.read_exact(&mut arena_len_buf).is_err() {
                break;
            }
            pos += 8;

            let arena_len = u64::from_le_bytes(arena_len_buf);
            if arena_len > file_len.saturating_sub(pos) {
                break;
            }
            let Ok(arena_len_usize) = offset_to_usize(arena_len) else {
                break;
            };
            let mut arena_buf = vec![0u8; arena_len_usize];
            if file.read_exact(&mut arena_buf).is_err() {
                break;
            }
            pos += arena_len;

            if file_len.saturating_sub(pos) < 8 {
                break;
            }
            let mut len_buf = [0u8; 4];
            if file.read_exact(&mut len_buf).is_err() {
                break;
            }
            let payload_len = u32::from_le_bytes(len_buf);
            pos += 4;

            let mut checksum_buf = [0u8; 4];
            if file.read_exact(&mut checksum_buf).is_err() {
                break;
            }
            let expected_checksum = u32::from_le_bytes(checksum_buf);
            pos += 4;

            if u64::from(payload_len) > file_len.saturating_sub(pos) {
                break;
            }
            let mut payload = vec![0u8; payload_len as usize];
            if file.read_exact(&mut payload).is_err() {
                break;
            }
            pos += u64::from(payload_len);

            let mut crc = crc32c_update(0, &arena_len_buf);
            crc = crc32c_update(crc, &arena_buf);
            crc = crc32c_update(crc, &len_buf);
            crc = crc32c_update(crc, &payload);
            if crc != expected_checksum {
                break;
            }

            let Some(records) = decode_records(&payload, arena_len) else {
                break;
            };
            valid_end_pos = pos;
            transactions.push(Self::from_deserialized(records, arena_buf));
        }

        let stopped_early = valid_end_pos != file_len;
        Ok((transactions, stopped_early))
    }
}

fn read_u32_at(buf: &[u8], cursor: &mut usize) -> Option<u32> {
    let end = cursor.checked_add(4)?;
    let slice = buf.get(*cursor..end)?;
    let arr: [u8; 4] = slice.try_into().ok()?;
    *cursor = end;
    Some(u32::from_le_bytes(arr))
}

fn read_u64_at(buf: &[u8], cursor: &mut usize) -> Option<u64> {
    let end = cursor.checked_add(8)?;
    let slice = buf.get(*cursor..end)?;
    let arr: [u8; 8] = slice.try_into().ok()?;
    *cursor = end;
    Some(u64::from_le_bytes(arr))
}

fn decode_records(payload: &[u8], arena_len: u64) -> Option<Vec<WalRecord>> {
    let mut cursor = 0usize;
    let num_records = read_u32_at(payload, &mut cursor)?;

    // Each record is at least 10 bytes on disk; guard against bogus huge counts.
    if (num_records as usize) > payload.len().saturating_sub(cursor) / 10 {
        return None;
    }

    let mut records = Vec::with_capacity(num_records as usize);
    for _ in 0..num_records {
        let rec_type = *payload.get(cursor)?;
        let file_id_val = *payload.get(cursor + 1)?;
        cursor += 2;
        let file_id = FileId::from_u8(file_id_val)?;

        match rec_type {
            0 => {
                let offset = read_u64_at(payload, &mut cursor)?;
                let start_bytes = read_u64_at(payload, &mut cursor)?;
                let len_bytes = read_u64_at(payload, &mut cursor)?;
                if start_bytes.checked_add(len_bytes)? > arena_len {
                    return None;
                }
                records.push(WalRecord::Write {
                    file_id,
                    offset,
                    start_bytes,
                    len_bytes,
                });
            }
            1 => {
                let offset = read_u64_at(payload, &mut cursor)?;
                let end = read_u64_at(payload, &mut cursor)?;
                records.push(WalRecord::Zero {
                    file_id,
                    offset,
                    end,
                });
            }
            3 => {
                let size = read_u64_at(payload, &mut cursor)?;
                records.push(WalRecord::IncreaseFileSize { file_id, size });
            }
            _ => return None,
        }
    }

    if cursor != payload.len() {
        return None;
    }
    Some(records)
}

struct DBFiles<'a> {
    node: &'a mut FileManager,
    structure: &'a mut FileManager,
    reverse: &'a mut FileManager,
    data: &'a mut FileManager,
    node_id: &'a mut FileManager,
    node_value: &'a mut FileManager,
}

impl<'a> DBFiles<'a> {
    const fn new(
        node: &'a mut FileManager,
        structure: &'a mut FileManager,
        reverse: &'a mut FileManager,
        data: &'a mut FileManager,
        node_id: &'a mut FileManager,
        node_value: &'a mut FileManager,
    ) -> Self {
        Self {
            node,
            structure,
            reverse,
            data,
            node_id,
            node_value,
        }
    }

    fn get_mut(&mut self, file_id: FileId) -> &mut FileManager {
        match file_id {
            FileId::Node => self.node,
            FileId::Structure => self.structure,
            FileId::Reverse => self.reverse,
            FileId::Data => self.data,
            FileId::NodeId => self.node_id,
            FileId::NodeValue => self.node_value,
        }
    }
}

fn replay_file(path: &Path, files: &mut DBFiles<'_>) -> Result<bool, DbError> {
    if !path.exists() {
        return Ok(false);
    }
    let mut file = OpenOptions::new().read(true).open(path)?;
    let (transactions, stopped_early) = WalTransaction::deserialize_all_checked(&mut file)?;
    for tx in transactions {
        for record in tx.records {
            let fm = files.get_mut(record.file_id());
            match record {
                WalRecord::Write {
                    offset,
                    start_bytes,
                    len_bytes,
                    ..
                } => {
                    let arena_start = offset_to_usize(start_bytes)?;
                    let arena_len = offset_to_usize(len_bytes)?;
                    let Some(arena_end) = arena_start.checked_add(arena_len) else {
                        continue;
                    };
                    let Some(bytes) = tx.arena_buf.get(arena_start..arena_end) else {
                        continue;
                    };
                    fm.ensure_capacity(offset.saturating_add(len_bytes))?;
                    fm.writing_bytes_to_mmap(offset, offset + len_bytes, bytes)?;
                }
                WalRecord::Zero { offset, end, .. } => {
                    if end > offset {
                        fm.ensure_capacity(end)?;
                        fm.zeroing_mmap(offset, end)?;
                    }
                }
                WalRecord::IncreaseFileSize { size, .. } => {
                    fm.ensure_capacity(size)?;
                }
            }
        }
    }
    Ok(stopped_early)
}

/// Message sent from [`WalManager::commit`] to the background thread.
pub struct WalRequest {
    /// Pre-serialized transaction bytes ready to be appended to the WAL file.
    pub payload: Vec<u8>,
    /// One-shot channel the background thread uses to signal completion.
    pub response_tx: std::sync::mpsc::Sender<std::io::Result<bool>>,
}

/// Manages the write-ahead log with a batched background writer thread.
#[derive(Debug, Clone)]
pub struct WalManager {
    dir: PathBuf,
    /// The sender half of the channel to the background thread.
    pub request_tx: Option<std::sync::mpsc::Sender<WalRequest>>,
    checkpoint_needed: Arc<AtomicBool>,
}

impl WalManager {
    /// Creates a new [`WalManager`] rooted at `dir`.
    ///
    /// # Errors
    /// Returns [`std::io::Error`] if creating `dir` fails.
    pub fn new(dir: PathBuf) -> Result<Self, std::io::Error> {
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            request_tx: None,
            checkpoint_needed: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Returns `true` if a WAL rotation occurred since the last checkpoint flush,
    /// clearing the sticky flag atomically.
    #[must_use]
    pub fn take_checkpoint_needed(&self) -> bool {
        self.checkpoint_needed.swap(false, Ordering::AcqRel)
    }

    /// Spawns the background writer thread.
    ///
    /// # Errors
    /// Returns [`std::io::Error`] if spawning the thread fails.
    pub fn start(&mut self, max_file_size: u64) -> Result<(), std::io::Error> {
        let (request_tx, request_rx) = std::sync::mpsc::channel();
        self.request_tx = Some(request_tx);

        let dir = self.dir.clone();

        std::thread::spawn(move || {
            wal_background_thread(&dir, max_file_size, &request_rx);
        });
        Ok(())
    }

    /// Sends a serialized transaction to the background thread and blocks until durable.
    ///
    /// # Errors
    /// Returns [`std::io::Error`] on channel disconnect or I/O failure.
    pub fn commit(&self, tx: &WalTransaction) -> Result<bool, std::io::Error> {
        let bytes = tx.serialize();

        let tx_sender = self.request_tx.as_ref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "WalManager thread not started",
            )
        })?;

        let (response_tx, response_rx) = std::sync::mpsc::channel();
        let req = WalRequest {
            payload: bytes,
            response_tx,
        };

        if tx_sender.send(req).is_err() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "WAL thread died",
            ));
        }

        let res = response_rx.recv().unwrap_or_else(|_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "WAL thread died before responding",
            ))
        });
        if matches!(res, Ok(true)) {
            self.checkpoint_needed.store(true, Ordering::Release);
        }
        res
    }

    /// Replays all WAL transactions on startup across all 6 backing files,
    /// flushes all mappings, and deletes both WAL files.
    pub fn replay(
        &mut self,
        file_node: &mut FileManager,
        file_structure: &mut FileManager,
        file_reverse: &mut FileManager,
        file_data: &mut FileManager,
        file_node_id: &mut FileManager,
        file_node_value: &mut FileManager,
    ) -> Result<(), DbError> {
        let old_wal_path = self.dir.join("old_wal.bin");
        let wal_path = self.dir.join("wal.bin");

        let mut files = DBFiles::new(
            file_node,
            file_structure,
            file_reverse,
            file_data,
            file_node_id,
            file_node_value,
        );
        let old_stopped_early = replay_file(&old_wal_path, &mut files)?;
        if old_stopped_early
            && wal_path.exists()
            && std::fs::metadata(&wal_path).is_ok_and(|m| m.len() > 0)
        {
            return Err(DbError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "old_wal.bin has corrupt/truncated tail while wal.bin is non-empty",
            )));
        }
        let _wal_stopped_early = replay_file(&wal_path, &mut files)?;

        file_node.flush()?;
        file_structure.flush()?;
        file_reverse.flush()?;
        file_data.flush()?;
        file_node_id.flush()?;
        file_node_value.flush()?;

        if old_wal_path.exists() {
            std::fs::remove_file(&old_wal_path)?;
        }
        if wal_path.exists() {
            std::fs::remove_file(&wal_path)?;
        }
        Ok(())
    }
}

fn wal_background_thread(
    dir: &Path,
    max_file_size: u64,
    request_rx: &std::sync::mpsc::Receiver<WalRequest>,
) {
    let wal_path = dir.join("wal.bin");
    let old_wal_path = dir.join("old_wal.bin");

    let (mut current_file, mut current_size) = match open_new_file(&wal_path) {
        Ok((f, size)) => (Some(f), size),
        Err(e) => {
            panic!("WAL thread failed to open initial log file: {e}");
        }
    };

    let mut batch: Vec<WalRequest> = Vec::with_capacity(64);
    let mut write_buf: Vec<u8> = Vec::with_capacity(64 * 1024);

    loop {
        let Ok(first_req) = request_rx.recv() else {
            break;
        };
        batch.clear();
        batch.push(first_req);
        while let Ok(req) = request_rx.try_recv() {
            batch.push(req);
        }

        write_buf.clear();
        for req in &batch {
            write_buf.extend_from_slice(&req.payload);
        }

        let mut file_opt = current_file.take();
        let mut io_error: Option<std::io::Error> = None;
        let mut rotated = false;
        let pre_write_pos = current_size;

        if let Some(f) = file_opt.as_mut() {
            if let Err(e) = f.write_all(&write_buf).and_then(|()| f.sync_all()) {
                let _ = f.set_len(pre_write_pos);
                current_size = pre_write_pos;
                io_error = Some(e);
            } else {
                current_size += write_buf.len() as u64;
            }
        } else {
            io_error = Some(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "WAL file handle unavailable",
            ));
        }

        if io_error.is_none() && current_size >= max_file_size {
            match rotate_wal(&mut file_opt, &old_wal_path, &wal_path) {
                Ok(()) => match open_new_file(&wal_path) {
                    Ok((new_file, size)) => {
                        file_opt = Some(new_file);
                        current_size = size;
                        rotated = true;
                    }
                    Err(e) => io_error = Some(e),
                },
                Err(e) => io_error = Some(e),
            }
        }

        current_file = file_opt;

        if let Some(e) = io_error {
            for req in &batch {
                let _ = req
                    .response_tx
                    .send(Err(std::io::Error::new(e.kind(), e.to_string())));
            }
        } else {
            let mut first = true;
            for req in &batch {
                let _ = req.response_tx.send(Ok(first && rotated));
                first = false;
            }
        }
    }
}

fn rotate_wal(
    file_opt: &mut Option<File>,
    old_wal_path: &Path,
    wal_path: &Path,
) -> Result<(), std::io::Error> {
    drop(file_opt.take());

    if old_wal_path.exists() {
        std::fs::remove_file(old_wal_path)?;
    }
    std::fs::rename(wal_path, old_wal_path)?;
    Ok(())
}

fn open_new_file(wal_path: &Path) -> std::io::Result<(File, u64)> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(wal_path)?;
    let metadata = file.metadata()?;
    Ok((file, metadata.len()))
}
