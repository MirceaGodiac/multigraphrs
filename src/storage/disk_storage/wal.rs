use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Write, Read, Seek};
use std::path::{Path, PathBuf};
use crate::storage::disk_storage::file_manager::FileManager;
use crate::core::db_error::DbError;

/// Identifies which backing file a WAL record targets.
///
/// Each variant maps to one of the four memory-mapped data files
/// that make up the on-disk graph storage.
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
    pub fn from_u8(val: u8) -> Option<Self> {
        match val {
            0 => Some(FileId::Node),
            1 => Some(FileId::Structure),
            2 => Some(FileId::Reverse),
            3 => Some(FileId::Data),
            4 => Some(FileId::NodeId),
            5 => Some(FileId::NodeValue),
            _ => None,
        }
    }
}

/// A single operation to be replayed against a data file.
///
/// Each record captures exactly one mutation so the WAL can
/// faithfully reconstruct the state of the data files after a crash.
#[derive(Debug, Clone)]
pub enum WalRecord {
    /// Overwrite bytes at the given offset.
    Write { file_id: FileId, offset: u64, start_bytes: u64, len_bytes: u64 },
    /// Zero out the byte range `[offset, end)`.
    Zero { file_id: FileId, offset: u64, end: u64 },
    /// Double (or grow by 4 GB) the file, recording the target `size`
    /// so replay can skip the resize if the file is already large enough.
    IncreaseFileSize { file_id: FileId, size: u64 },
}


impl WalRecord {
    /// Returns the [`FileId`] this record targets.
    pub fn file_id(&self) -> FileId {
        match self {
            WalRecord::Write { file_id, .. } => *file_id,
            WalRecord::Zero { file_id, .. } => *file_id,
            WalRecord::IncreaseFileSize { file_id, .. } => *file_id,
        }
    }
}


#[derive(Debug)]
pub enum WalError{
    DifferentLengths,
}
// Struct to keep the information of the bytes written inside the wal transaction
#[derive(Debug, Clone, Copy)]
struct MapInfo{
    pub end: u64,
    pub arena_offset: u64,
    pub arena_len: u64,
}

impl MapInfo{
    pub fn new(end: u64, arena_offset: u64, arena_len: u64) -> Self{
        Self {end, arena_offset, arena_len}
    }
}
/// A group of [`WalRecord`]s that are committed atomically.
///
/// The transaction is serialized with a checksum so that partially-written
/// transactions (due to a crash) are detected and skipped during replay.
#[derive(Debug)]
pub struct WalTransaction{
    pub records: Vec<WalRecord>,
    map_writes: BTreeMap<(FileId, u64), MapInfo>,
    pub arena_buf: Vec<u8>,
}

impl Default for WalTransaction {
    fn default() -> Self {
        Self::new()
    }
}

const INIT_CAP_TRANSACTION: usize = 1<<10;
const POISON_NUMBER: &[u8] = &0xdead_beef_dead_beef_u64.to_be_bytes();

fn poison_dst(dst: &mut[u8]){
    let n = dst.len().min(8);
    dst[..n].copy_from_slice(&POISON_NUMBER[..n]);
}
impl WalTransaction {
    /// Creates a new, empty transaction.
    pub fn new() -> Self {
            Self { records: Vec::new(), arena_buf: Vec::with_capacity(INIT_CAP_TRANSACTION), map_writes: BTreeMap::new() }
    }

    /// Appends a [`WalRecord::Write`] that overwrites `bytes` at `offset` and inserts the write in
    /// the btreemap to be able to read from the wal transaction
    pub fn write_bytes(&mut self, file_id: FileId, offset: u64, bytes: &[u8]) {
        let start_offset = self.arena_buf.len() as u64;
        let len_bytes = bytes.len() as u64;
        self.arena_buf.extend_from_slice(bytes);
        self.records.push(WalRecord::Write {
            file_id,
            offset,
            start_bytes: start_offset,
            len_bytes: bytes.len() as u64,
        });

        self.insert_disjoint(file_id, offset, len_bytes, start_offset);
    }

    //#TODO I need to refactor this shit as the function is too big
    // It inserts the bytes into the BTreeMap and if it happends that overlaps with existent bytes,
    // it will split those and create disjoint ranges
    fn insert_disjoint(&mut self, file_id: FileId, new_offset: u64, len: u64, arena_offset: u64){
        if len == 0{ return; }

        let new_end_offset = new_offset + len;
        let left_range = (file_id, 0) .. (file_id, new_offset);
        // The right tail would represent the rest of the block in the right
        let mut right_tail = None;

        if let Some((&(_, start_offset), meta)) = self.map_writes.range_mut(left_range).next_back(){
            if meta.end > new_offset{
                if meta.end > new_end_offset{
                    let delta = meta.end - new_end_offset;
                    let right_tail_arena_start = meta.arena_offset + meta.arena_len - delta;
                    let right_tail_arena_len = delta;
                    right_tail = Some(
                        ((file_id, new_end_offset),
                        MapInfo::new(meta.end, right_tail_arena_start, right_tail_arena_len)
                    ));
                }
                meta.end = new_offset;
                meta.arena_len = new_offset - start_offset;
            }
        }

        if let Some((key, meta)) = right_tail{
            self.map_writes.insert(key, meta);
        } else {
            loop{
                let inside_range = (file_id, new_offset) .. (file_id, new_end_offset);
                let next_entry = self.map_writes.range(inside_range)
                    .next()
                    .map(|(&(_,start), &meta)| {
                        (start, meta)
                    });

                match next_entry{
                    Some((start, meta)) =>{
                        self.map_writes.remove(&(file_id, start));
                        if meta.end > new_end_offset{
                            let delta = meta.end - new_end_offset;
                            let right_tail_arena_len = delta;
                            let right_tail_arena_offset = meta.arena_offset + meta.arena_len - delta;
                            let map_info = MapInfo::new(meta.end, right_tail_arena_offset, right_tail_arena_len);
                            right_tail = Some(
                                ((file_id, new_end_offset), 
                                 map_info)
                            );
                            break;
                        }
                    },
                    None => break, 
                }
            }
            if let Some((key, value)) = right_tail{
                self.map_writes.insert(key, value);
            }
        }
        
        let key = (file_id, new_offset);
        let map_info = MapInfo::new(new_end_offset, arena_offset, len);
        self.map_writes.insert(key, map_info);
    }


    /// Reads the written bytes in the given range and uses the last arg as the dest so the function doesnt
    /// allocate more memory and the caller has the abillity to use one vector for multiple calls
    ///
    /// ! The length of the commited will be the length of the bytes read
    /// if the function has any errors, it will write 0xdeadbeefdeadbeef in the first 8 bytes
    /// 
    pub fn read_bytes(&self, file_id: FileId, commited: &[u8], offset: u64, dst: &mut[u8]) -> Result<(), WalError>{

        let len = commited.len();
        
        if commited.len() != dst.len(){
            poison_dst(dst);
            return Err(WalError::DifferentLengths);
        }
        
        dst[..len].copy_from_slice(commited);
        let mut iterator = self.map_writes.range((file_id, 0) .. (file_id, offset + len as u64));
        while let Some((&(_, start_offet), meta)) = iterator
            .next_back(){
            if meta.end < offset{
                break;
            }

            let end = meta.end.min(offset + len as u64);
            let start = start_offet.max(offset);
            let delta_start = start - start_offet;
            let delta_end = meta.end - end;

            let arena_start = (meta.arena_offset + delta_start) as usize;
            let arena_end = (meta.arena_offset + meta.arena_len - delta_end) as usize;

            dst[(start - offset) as usize .. (end - offset) as usize].copy_from_slice(&self.arena_buf[arena_start .. arena_end]);
        }
        Ok(())
    }

    /// Appends a [`WalRecord::Zero`] that zeroes the range `[offset, end)`.
    pub fn zero_mmap(&mut self, file_id: FileId, offset: u64, end: u64) {
        self.records.push(WalRecord::Zero { file_id, offset, end });
    }

    /// Appends a [`WalRecord::IncreaseFileSize`] that records the new target `size`.
    pub fn increase_file_size(&mut self, file_id: FileId, size: u64) {
        self.records.push(WalRecord::IncreaseFileSize { file_id, size });
    }

    /// Computes a simple additive checksum over `payload`.
    ///
    /// This is intentionally lightweight — it catches torn writes and
    /// accidental corruption but is not cryptographic.
    fn calculate_checksum(payload: &[u8]) -> u32 {
        let mut sum = 0u32;
        for &b in payload {
            sum = sum.wrapping_add(b as u32);
        }
        sum
    }

    /// Serializes the transaction into a self-describing byte vector.
    ///
    /// Wire format:
    /// ```text
    /// [WALT magic (4 bytes)]
    /// [payload length (4 bytes LE)]
    /// [checksum (4 bytes LE)]
    /// [payload ...]
    ///   - record count (4 bytes LE)
    ///   - for each record: type (1 byte), file_id (1 byte), fields...
    /// ```
    pub fn serialize(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"WALT");
        buf.extend_from_slice(&(self.arena_buf.len()).to_le_bytes());
        buf.extend_from_slice(&self.arena_buf);
        let mut payload: Vec<u8> = Vec::new();
        payload.extend_from_slice(&(self.records.len() as u32).to_le_bytes());
        for record in &self.records {
            match record {
                WalRecord::Write { file_id, offset, start_bytes, len_bytes } => {
                    payload.push(0);
                    payload.push(*file_id as u8);
                    payload.extend_from_slice(&offset.to_le_bytes());
                    payload.extend_from_slice(&start_bytes.to_le_bytes());
                    payload.extend_from_slice(&len_bytes.to_le_bytes());
                }
                WalRecord::Zero { file_id, offset, end } => {
                    payload.push(1);
                    payload.push(*file_id as u8);
                    payload.extend_from_slice(&offset.to_le_bytes());
                    payload.extend_from_slice(&end.to_le_bytes());
                }
                WalRecord::IncreaseFileSize { file_id, size } => {
                    payload.push(3);
                    payload.push(*file_id as u8);
                    payload.extend_from_slice(&size.to_le_bytes());
                }
            }
        }
        let payload_len = payload.len() as u32;
        buf.extend_from_slice(&payload_len.to_le_bytes());
        let checksum = Self::calculate_checksum(&payload);
        buf.extend_from_slice(&checksum.to_le_bytes());
        buf.extend_from_slice(&payload);
        buf
    }

    /// Deserializes every valid transaction from `file`, stopping at
    /// the first corrupted or incomplete record.
    ///
    /// This is used during crash recovery: any partially-written
    /// transaction at the tail of the file is silently discarded
    /// because its checksum will not match.
    pub fn deserialize_all(file: &mut File) -> Result<Vec<WalTransaction>, DbError> {
        file.rewind()?;
        let mut transactions = Vec::new();
        loop {
            let mut magic = [0u8; 4];
            if file.read_exact(&mut magic).is_err() { break; }
            if &magic != b"WALT" { break; }
            let mut arena_len_buf = [0u8; 8];
            if file.read_exact(&mut arena_len_buf).is_err() { break; }
            let arena_len = u64::from_le_bytes(arena_len_buf);
            let mut arena_buf = vec![0u8; arena_len as usize];
            if file.read_exact(&mut arena_buf).is_err() { break; }
            let mut len_buf = [0u8; 4];
            if file.read_exact(&mut len_buf).is_err() { break; }
            let payload_len = u32::from_le_bytes(len_buf);

            let mut checksum_buf = [0u8; 4];
            if file.read_exact(&mut checksum_buf).is_err() { break; }
            let expected_checksum = u32::from_le_bytes(checksum_buf);
            let mut payload = vec![0u8; payload_len as usize];
            if file.read_exact(&mut payload).is_err() { break; }
            if Self::calculate_checksum(&payload) != expected_checksum { break; }

            let mut cursor = 0;
            if cursor + 4 > payload.len() { break; }
            let mut num_records_buf = [0u8; 4];
            num_records_buf.copy_from_slice(&payload[cursor..cursor+4]);
            cursor += 4;
            let num_records = u32::from_le_bytes(num_records_buf);
            
            let mut records = Vec::new();
            let mut valid = true;
            for _ in 0..num_records {
                if cursor + 2 > payload.len() { valid = false; break; }
                let rec_type = payload[cursor];
                cursor += 1;
                let file_id_val = payload[cursor];
                cursor += 1;
                let file_id = match FileId::from_u8(file_id_val) {
                    Some(id) => id,
                    None => { valid = false; break; }
                };

                match rec_type {
                    0 => {
                        if cursor + 16 > payload.len() { valid = false; break; }
                        let mut off_buf = [0u8; 8];
                        off_buf.copy_from_slice(payload.get(cursor..cursor+8).expect("Logic Error payload"));
                        cursor += 8;
                        let offset = u64::from_le_bytes(off_buf);
                        let mut start_bytes_buf = [0u8; 8];
                        start_bytes_buf.copy_from_slice(payload.get(cursor..cursor+8).expect("Logic Error payload"));
                        let start_bytes = u64::from_le_bytes(start_bytes_buf);
                        cursor += 8;
                        let mut len_bytes_buf = [0u8; 8];
                        len_bytes_buf.copy_from_slice(payload.get(cursor .. cursor+8).expect("Logic Error payload"));
                        cursor += 8;
                        let len_bytes = u64::from_le_bytes(len_bytes_buf);

                        records.push(WalRecord::Write { file_id, offset, start_bytes, len_bytes});
                    }
                    1 => {
                        if cursor + 16 > payload.len() { valid = false; break; }
                        let mut off_buf = [0u8; 8];
                        off_buf.copy_from_slice(payload.get(cursor..cursor+8).expect("Logic Error Payload"));
                        cursor += 8;
                        let offset = u64::from_le_bytes(off_buf);
                        let mut end_buf = [0u8; 8];
                        end_buf.copy_from_slice(payload.get(cursor..cursor+8).expect("Logic Error payload"));
                        cursor += 8;
                        let end = u64::from_le_bytes(end_buf);
                        records.push(WalRecord::Zero { file_id, offset, end });
                    }
                    3 => {
                        if cursor + 8 > payload.len() { valid = false; break; }
                        let mut buf8 = [0u8; 8];
                        buf8.copy_from_slice(payload.get(cursor..cursor + 8).expect("Logic error payload"));
                        cursor += 8;
                        let size = u64::from_le_bytes(buf8);
                        records.push(WalRecord::IncreaseFileSize { file_id, size });
                    }
                    _ => { valid = false; break; }
                }
            }
            if valid {
                transactions.push(Self { records, arena_buf, map_writes: BTreeMap::new() });
            } else {
                break;
            }
        }
        Ok(transactions)
    }
}

struct DBFiles<'a>{
    node: &'a mut FileManager,
    structure: &'a mut FileManager,
    reverse: &'a mut FileManager,
    data: &'a mut FileManager,
    node_id: &'a mut FileManager,
    node_value: &'a mut FileManager,
}

impl<'a> DBFiles<'a>{
    pub fn new(file_node: &'a mut FileManager, file_structure: &'a mut FileManager, file_reverse: &'a mut FileManager, file_data: &'a mut FileManager, file_node_id: &'a mut FileManager, file_node_value: &'a mut FileManager) -> Self{
        Self{node: file_node,
        structure: file_structure,
        reverse: file_reverse,
        data: file_data,
        node_id: file_node_id,
        node_value: file_node_value}
    }
}

fn replay_file(path: &PathBuf, files: &mut DBFiles) -> Result<(), DbError> {
    if path.exists() {
        let mut file = OpenOptions::new().read(true).open(path)?;
        let transactions = WalTransaction::deserialize_all(&mut file)?;
        for tx in transactions {
            for record in tx.records {
                let fm = match record.file_id() {
                    FileId::Node => &mut files.node,
                    FileId::Structure => &mut files.structure,
                    FileId::Reverse => &mut files.reverse,
                    FileId::Data => &mut files.data,
                    FileId::NodeId => &mut files.node_id,
                    FileId::NodeValue => &mut files.node_value,
                };
                match record {
                    WalRecord::Write { offset, start_bytes, len_bytes, .. } => {
                        let arena_start = start_bytes as usize;
                        let arena_end = arena_start + len_bytes as usize;
                        let Some(bytes) = tx.arena_buf.get(arena_start .. arena_end) else { continue;};

                        fm.writing_bytes_to_mmap(offset, offset + bytes.len() as u64, bytes)?;
                    }
                    WalRecord::Zero { offset, end, .. } => {
                        fm.zeroing_mmap(offset, end)?;
                    }
                    WalRecord::IncreaseFileSize { size, .. } => {
                        let Ok(len) = fm.file_len() else { continue;};
                        if len < size {
                            fm.increase_file_size()?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Message sent from [`WalManager::commit`] to the background thread.
///
/// Also used directly in tests to exercise concurrent multi-producer scenarios.
pub struct WalRequest {
    /// Pre-serialized transaction bytes ready to be appended to the WAL file.
    pub payload: Vec<u8>,
    /// One-shot channel the background thread uses to signal completion.
    /// The `bool` is `true` when the WAL file was rotated after this write,
    /// meaning the caller should flush all graph data files.
    pub response_tx: std::sync::mpsc::Sender<std::io::Result<bool>>,
}

/// Manages the write-ahead log with a background writer thread.
///
/// # Architecture
///
/// ```text
///  caller thread                background thread
///  ─────────────                ─────────────────
///  commit(tx)                         │
///    ├─ serialize ──► request_tx ──►   │
///    │                                ├─ write_all + sync_all
///    │                                ├─ rotate if full
///    │◄── response_rx ◄──────────────┘
///    └─ return Ok(rotated)
/// ```
///
/// The background thread batches multiple requests that arrive while it
/// is busy writing, so only one `sync_all` is issued per batch.
///
/// ## Rotation
///
/// When `wal.bin` exceeds `max_file_size` after a batch write:
/// 1. The current `wal.bin` is `sync_all`'d (data durable).
/// 2. `old_wal.bin` is deleted (its data was already flushed to graph
///    files by the caller during the *previous* rotation).
/// 3. `wal.bin` is renamed to `old_wal.bin`.
/// 4. A fresh `wal.bin` is created.
/// 5. `rotated = true` is returned to the **first** caller in the
///    batch so it flushes the four graph data files.
///
/// Subsequent callers in the same batch receive `rotated = false`
/// because a single flush is sufficient.
#[derive(Debug, Clone)]
pub struct WalManager {
    dir: PathBuf,
    /// The sender half of the channel to the background thread.
    /// Exposed as `pub` so tests can clone it for multi-producer scenarios.
    pub request_tx: Option<std::sync::mpsc::Sender<WalRequest>>,
}


impl WalManager {
    /// Creates a new [`WalManager`] rooted at `dir`.
    ///
    /// The directory is created if it does not exist. No background
    /// thread is started until [`start`](Self::start) is called.
    pub fn new(dir: PathBuf) -> Result<Self, std::io::Error> {
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir, request_tx: None })
    }

    /// Spawns the background writer thread.
    ///
    /// The thread will rotate the WAL file when it exceeds
    /// `max_file_size` bytes and signal the caller to flush.
    ///
    /// # Panics
    /// Panics if the initial `wal.bin` file cannot be opened.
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

    /// Sends a serialized transaction to the background thread and
    /// blocks until the data is durable on disk.
    ///
    /// # Errors
    /// Returns [`std::io::Error`] on failure:
    /// - [`std::io::ErrorKind::NotConnected`] if [`start`](Self::start) was never called.
    /// - [`std::io::ErrorKind::BrokenPipe`] if the background thread has panicked or been dropped.
    /// - Any I/O error propagated from the background thread's `write_all` or `sync_all`.
    pub fn commit(&self, tx: &WalTransaction) -> Result<bool, std::io::Error> {
        let bytes = tx.serialize();

        let tx_sender = self.request_tx.as_ref().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotConnected, "WalManager thread not started")
        })?;

        let (response_tx, response_rx) = std::sync::mpsc::channel();
        let req = WalRequest {
            payload: bytes,
            response_tx,
        };

        if tx_sender.send(req).is_err() {
            return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "WAL thread died"));
        }

        response_rx.recv().unwrap_or_else(|_| {
            Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "WAL thread died before responding"))
        })
    }

    /// Replays all WAL transactions on startup to recover from a crash.
    ///
    /// Reads `old_wal.bin` first (if it exists), then `wal.bin`,
    /// applying every record to the appropriate [`FileManager`].
    /// After replay the data files are flushed and both WAL files
    /// are deleted so the database starts with a clean slate.
    ///
    /// This must be called **before** [`start`](Self::start).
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

        let mut files = DBFiles::new(file_node, file_structure, file_reverse, file_data, file_node_id, file_node_value);
        replay_file(&old_wal_path, &mut files)?;
        replay_file(&wal_path, &mut files)?;

        file_node.flush()?;
        file_structure.flush()?;
        file_reverse.flush()?;
        file_data.flush()?;

        if old_wal_path.exists() {
            std::fs::remove_file(&old_wal_path)?;
        }
        if wal_path.exists() {
            std::fs::remove_file(&wal_path)?;
        }
        Ok(())
    }
}

/// The background writer loop.
///
/// Runs on a dedicated thread, receiving serialized WAL transactions
/// via `request_rx`. Each iteration:
///
/// 1. **Block** on the first incoming request.
/// 2. **Drain** any additional requests that arrived in the meantime
///    to form a batch.
/// 3. **Write** all payloads to `wal.bin`.
/// 4. **`sync_all`** so the data is durable.
/// 5. **Rotate** if the file exceeded `max_file_size`:
///    - drop the file handle
///    - delete `old_wal.bin` (safe — its data was flushed to the
///      graph files by the caller after the *previous* rotation)
///    - rename `wal.bin` → `old_wal.bin`
///    - open a fresh `wal.bin`
/// 6. **Respond** to every caller in the batch. Only the first caller
///    receives `rotated = true` so exactly one flush happens.
///
/// The loop exits when all senders are dropped (channel disconnected).
fn wal_background_thread(dir: &Path, max_file_size: u64, request_rx: &std::sync::mpsc::Receiver<WalRequest>) {
    let wal_path = dir.join("wal.bin");
    let old_wal_path = dir.join("old_wal.bin");


    let mut current_file: Option<File>;
    let mut current_size: u64;

    match open_new_file(&wal_path) {
        Ok((f, size)) => {
            current_file = Some(f);
            current_size = size;
        }
        Err(e) => {
            panic!("WAL thread failed to open initial log file: {e}");
        }
    }

    loop {
        let Ok(req) = request_rx.recv() else { break };

        let mut batch = vec![req];
        while let Ok(req) = request_rx.try_recv() {
            batch.push(req);
        }

        let mut file_opt = current_file.take();
        let mut io_error = None;
        let mut rotated = false;

        // ── Step 1: write the entire batch ──
        for req in &batch {
            if io_error.is_none()
                && let Some(f) = file_opt.as_mut() {
                    match f.write_all(&req.payload) {
                        Ok(()) => {
                            current_size += req.payload.len() as u64;
                        }
                        Err(e) => {
                            io_error = Some(e);
                        }
                    }
                }
        }

        // ── Step 2: sync — data is durable after this ──
        if io_error.is_none()
            && let Some(f) = file_opt.as_mut()
                && let Err(e) = f.sync_all() {
                    io_error = Some(e);
                }

        // ── Step 3: rotate if WAL exceeded the size limit ──
        if io_error.is_none() && current_size >= max_file_size {

            match rotate_wal(&mut file_opt, &old_wal_path, &wal_path){
                Ok(()) => {},
                Err(e) => io_error = Some(e),
            }
            if io_error.is_none() {
                match open_new_file(&wal_path) {
                    Ok((new_file, size)) => {
                        file_opt = Some(new_file);
                        current_size = size;
                        rotated = true;
                    }
                    Err(e) => {
                        io_error = Some(e);
                    }
                }
            }
        }

        current_file = file_opt;

        // ── Step 4: respond to every caller ──
        if let Some(e) = io_error {
            for req in batch {
                let _ = req.response_tx.send(Err(std::io::Error::new(e.kind(), e.to_string())));
            }
        } else {
            let mut first = true;
            for req in batch {
                let _ = req.response_tx.send(Ok(first && rotated));
                first = false;
            }
        }
    }
}

fn rotate_wal(file_opt: &mut Option<File>, old_wal_path: &PathBuf, wal_path: &PathBuf) -> Result<(), std::io::Error>{
    
    // Drop the file handle before renaming
    drop(file_opt.take());

    (|| -> std::io::Result<()> {
        if old_wal_path.exists() {
            std::fs::remove_file(old_wal_path)?;
        }
        std::fs::rename(wal_path, old_wal_path)?;
        Ok(())
    })()?;
    
    Ok(())
}


fn open_new_file(wal_path: &PathBuf) -> std::io::Result<(File, u64)> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(wal_path)?;
    let metadata = file.metadata()?;
    Ok((file, metadata.len()))
}
