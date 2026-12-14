use std::fs::{File, OpenOptions};
use std::io::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering, fence};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;

use arc_swap::ArcSwap;
use memmap2::{MmapMut, MmapOptions};

use crate::core::db_error::DbError;
use crate::core::number_conversion::offset_to_usize;
use crate::storage::disk_storage::disk_node::DiskNode;

const FILE_INITIAL_SIZE: u64 = 1024 * 128;

const FOUR_GB: u64 = 1024 * 1024 * 1024 * 4;

fn open_file(file_path: &Path) -> Result<File, Error> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(file_path)
}

fn initialize_file(file: &File, created: &mut bool) -> Result<(), Error> {
    if file.metadata().map_or(0, |m| m.len()) == 0 {
        file.set_len(FILE_INITIAL_SIZE)?;
        *created = true;
    }

    Ok(())
}

fn create_mmap(file: &File) -> Result<MmapMut, Error> {
    unsafe { MmapOptions::new().map_mut(file) }
}

/// All the requests that a thread can send to the worker thread.
#[derive(Debug, Clone)]
enum FMTypeRequest {
    /// Request to increase the file size to the given byte length.
    IncreaseFileSize(u64),
    /// Request to flush the memory map when rotating the WAL or ensuring durability.
    Flush,
}

/// The responses of the worker thread to their respective requests.
enum FMTypeResponse {
    IncreaseFileSize,
    Flush,
}

/// Response sent back by the `FileManager` worker thread after processing a request.
pub struct FMResponse {
    status: Result<(), DbError>,
    resp_type: FMTypeResponse,
}

impl FMResponse {
    fn new(resp_type: FMTypeResponse, status: Result<(), DbError>) -> Self {
        Self { status, resp_type }
    }
}

/// Request sent to the `FileManager` background worker thread.
pub struct FMRequest {
    req_type: FMTypeRequest,
    sender: Sender<FMResponse>,
}

impl FMRequest {
    fn new(req_type: FMTypeRequest, sender: Sender<FMResponse>) -> Self {
        Self { req_type, sender }
    }
}

/// Manages a memory-mapped backing file and coordinates safe background resizing and flushing.
#[derive(Debug)]
pub struct FileManager {
    sender: Sender<FMRequest>,
    len: AtomicU64,
    /// Shared via `ArcSwap` so readers observe live mappings lock-free across resizes.
    mmap: Arc<ArcSwap<MmapMut>>,
    /// Ensures only one thread attempts to resize at a time.
    resize_lock: Mutex<()>,
}

impl FileManager {
    /// Creates a new `FileManager` instance for the given file path.
    ///
    /// Creates the file if it does not exist, initializes empty files to
    /// `FILE_INITIAL_SIZE`, maps the file into memory, and spawns the resize/flush worker.
    ///
    /// # Errors
    /// Returns a [`DbError`] if opening, sizing, or memory-mapping the file fails.
    pub fn new(file_path: PathBuf) -> Result<(Self, bool), DbError> {
        let mut created = false;
        let file = open_file(&file_path)?;
        initialize_file(&file, &mut created)?;

        let initial_len = file.metadata()?.len();
        let mmap = create_mmap(&file)?;
        let shared_mmap = Arc::new(ArcSwap::new(Arc::new(mmap)));
        let thread_mmap = Arc::clone(&shared_mmap);

        let (sender, request) = channel();

        thread::spawn(move || {
            file_manager_worker_thread(&file_path, &thread_mmap, &request);
        });

        Ok((
            Self {
                sender,
                len: AtomicU64::new(initial_len),
                mmap: shared_mmap,
                resize_lock: Mutex::new(()),
            },
            created,
        ))
    }

    /// Fills `[start, end)` with zeros directly in the memory map without heap allocation.
    ///
    /// # Errors
    /// Returns [`DbError::OutOfBoundIndexing`] or [`DbError::CorruptOffset`] if the range
    /// is inverted or exceeds the current mapping length.
    pub fn zeroing_mmap(&self, start: u64, end: u64) -> Result<(), DbError> {
        if start > end {
            return Err(DbError::OutOfBoundIndexing {
                offset: start,
                len: 0,
            });
        }
        let start_usize = offset_to_usize(start)?;
        let end_usize = offset_to_usize(end)?;
        let len = end - start;

        let guard = self.mmap.load();
        if end_usize > guard.len() {
            return Err(DbError::OutOfBoundIndexing { offset: start, len });
        }
        let byte_len = end_usize - start_usize;
        if byte_len > 0 {
            // SAFETY: `guard` keeps the mapping valid for this scope; `start_usize..end_usize`
            // is bounds-checked inside the mapped region and non-overlapping with other regions
            // coordinated by WAL serialization.
            unsafe {
                std::ptr::write_bytes(guard.as_ptr().cast_mut().add(start_usize), 0, byte_len);
            }
        }
        Ok(())
    }

    /// Copies `bytes` into the memory map starting at `start`.
    ///
    /// # Errors
    /// Returns [`DbError::OutOfBoundIndexing`] or [`DbError::CorruptOffset`] if the destination
    /// slice exceeds the current mapping length.
    pub fn writing_bytes_to_mmap(&self, start: u64, _end: u64, bytes: &[u8]) -> Result<(), DbError> {
        let start_usize = offset_to_usize(start)?;
        let end_usize = start_usize
            .checked_add(bytes.len())
            .ok_or(DbError::OutOfBoundIndexing {
                offset: start,
                len: bytes.len() as u64,
            })?;

        let guard = self.mmap.load();
        if end_usize > guard.len() {
            return Err(DbError::OutOfBoundIndexing {
                offset: start,
                len: bytes.len() as u64,
            });
        }
        if !bytes.is_empty() {
            // SAFETY: `guard` keeps the mapping valid for this scope; `[start_usize..end_usize]`
            // is bounds-checked inside the mapped region and `bytes` is a separate buffer.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    guard.as_ptr().cast_mut().add(start_usize),
                    bytes.len(),
                );
            }
        }
        Ok(())
    }

    /// Reads `[start, end)` from the memory map and passes the slice to `parser`.
    ///
    /// # Errors
    /// Returns [`DbError::OutOfBoundIndexing`] or [`DbError::CorruptOffset`] if out of bounds.
    pub fn reading_bytes<F, R>(&self, start: u64, end: u64, parser: F) -> Result<R, DbError>
    where
        F: FnOnce(&[u8]) -> R,
    {
        if start > end {
            return Err(DbError::OutOfBoundIndexing {
                offset: start,
                len: 0,
            });
        }
        let start_usize = offset_to_usize(start)?;
        let end_usize = offset_to_usize(end)?;

        let guard = self.mmap.load();
        let bytes: &[u8] = &guard;
        let read_bytes = bytes
            .get(start_usize..end_usize)
            .ok_or(DbError::OutOfBoundIndexing {
                offset: start,
                len: end - start,
            })?;
        Ok(parser(read_bytes))
    }

    /// Returns a cloned `Arc` handle to the current memory map snapshot.
    #[must_use]
    pub fn mmap_snapshot(&self) -> Arc<MmapMut> {
        self.mmap.load_full()
    }

    /// Returns a shared reference to the underlying `ArcSwap<MmapMut>`.
    #[must_use]
    pub(crate) fn mmap_swap(&self) -> &ArcSwap<MmapMut> {
        &self.mmap
    }

    /// Reads a 64-byte `DiskNode` record at `offset` using the embedded atomic sequence lock.
    ///
    /// Spins if a writer holds an odd sequence number and retries if torn by a concurrent write.
    ///
    /// # Errors
    /// Returns [`DbError::OutOfBoundIndexing`] if `offset` is misaligned or out of bounds.
    pub fn read_disk_node_seqlock(&self, offset: u64) -> Result<DiskNode, DbError> {
        let guard = self.mmap.load();
        read_disk_node_seqlock_from_mmap(&guard, offset)
    }

    /// Writes a `DiskNode` record at `offset` under its embedded atomic sequence lock.
    ///
    /// Transitions sequence `even -> odd -> even` with `Acquire`/`Release` barriers so
    /// lock-free readers always observe a consistent 64-byte snapshot.
    ///
    /// # Errors
    /// Returns [`DbError::OutOfBoundIndexing`] if `offset` is misaligned or out of bounds.
    pub fn write_disk_node_seqlock(&self, offset: u64, node: &DiskNode) -> Result<(), DbError> {
        let words_len = size_of::<DiskNode>();
        if !offset.is_multiple_of(8) {
            return Err(DbError::OutOfBoundIndexing {
                offset,
                len: words_len as u64,
            });
        }
        let start_usize = offset_to_usize(offset)?;
        let end_usize = start_usize
            .checked_add(words_len)
            .ok_or(DbError::OutOfBoundIndexing {
                offset,
                len: words_len as u64,
            })?;

        let guard = self.mmap.load();
        if end_usize > guard.len() {
            return Err(DbError::OutOfBoundIndexing {
                offset,
                len: words_len as u64,
            });
        }

        // SAFETY: `start_usize` is 8-byte aligned (checked above, and mmap base is page-aligned),
        // and `[start_usize..end_usize]` lies within `guard`'s live mapping.
        #[allow(clippy::cast_ptr_alignment)]
        let words: &[AtomicU64; 8] = unsafe {
            let ptr = guard.as_ptr().add(start_usize).cast::<[AtomicU64; 8]>();
            &*ptr
        };
        let [
            seq,
            node_idx,
            list_edges_offset,
            number_of_edges,
            list_reverse_edges_offset,
            number_of_reverse_edges,
            capacity,
            reverse_capacity,
        ] = words;

        let mut cur = seq.load(Ordering::Relaxed);
        loop {
            if !cur.is_multiple_of(2) {
                std::hint::spin_loop();
                cur = seq.load(Ordering::Relaxed);
                continue;
            }
            match seq.compare_exchange_weak(
                cur,
                cur.wrapping_add(1),
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }

        node_idx.store(node.node_idx, Ordering::Relaxed);
        list_edges_offset.store(node.list_edges_offset, Ordering::Relaxed);
        number_of_edges.store(node.number_of_edges, Ordering::Relaxed);
        list_reverse_edges_offset.store(node.list_reverse_edges_offset, Ordering::Relaxed);
        number_of_reverse_edges.store(node.number_of_reverse_edges, Ordering::Relaxed);
        capacity.store(node.capacity, Ordering::Relaxed);
        reverse_capacity.store(node.reverse_capacity, Ordering::Relaxed);

        seq.store(cur.wrapping_add(2), Ordering::Release);
        Ok(())
    }

    fn request_resize_to(&self, next_length: u64) -> Result<(), DbError> {
        let (sender, recv) = channel();
        let request = FMRequest::new(FMTypeRequest::IncreaseFileSize(next_length), sender);

        self.sender.send(request)?;
        let response = recv.recv()?;
        response.status?;

        match response.resp_type {
            FMTypeResponse::IncreaseFileSize => {
                self.len.store(next_length, Ordering::SeqCst);
                Ok(())
            }
            FMTypeResponse::Flush => Err(DbError::WalThreadDead),
        }
    }

    /// Ensures the backing file and memory map are at least `required_len` bytes long.
    ///
    /// Returns `Ok(None)` without locking if the mapping is already large enough, or
    /// `Ok(Some(final_len))` if one or more geometric grows were performed.
    ///
    /// # Errors
    /// Returns [`DbError`] if acquiring the resize lock, growing the file, or remapping fails.
    pub fn ensure_capacity(&self, required_len: u64) -> Result<Option<u64>, DbError> {
        const MAX_FILE_SIZE: u64 = 1 << 44;
        if required_len > MAX_FILE_SIZE {
            return Err(DbError::CorruptOffset {
                offset: required_len,
            });
        }
        if self.file_len()? >= required_len {
            return Ok(None);
        }
        let _lock = self.resize_lock.lock().map_err(|_| DbError::Poisoned)?;
        let mut current_len = self.file_len()?;
        if current_len >= required_len {
            return Ok(None);
        }
        let mut target_len = current_len;
        while target_len < required_len {
            target_len = self.check_next_size(target_len)?;
        }
        self.request_resize_to(target_len)?;
        current_len = target_len;
        Ok(Some(current_len))
    }

    /// Increases the size of the underlying file geometrically and re-maps it.
    ///
    /// # Errors
    /// Returns a [`DbError`] if resizing or memory-mapping fails.
    pub fn increase_file_size(&self) -> Result<u64, DbError> {
        let _lock = self.resize_lock.lock().map_err(|_| DbError::Poisoned)?;
        let current_len = self.file_len()?;
        let next_length = self.check_next_size(current_len)?;
        self.request_resize_to(next_length)?;
        Ok(next_length)
    }

    /// Computes the next file size given `length` (doubling under 4 GB, +4 GB above).
    pub fn check_next_size(&self, length: u64) -> Result<u64, DbError> {
        if length >= FOUR_GB {
            length
                .checked_add(FOUR_GB)
                .ok_or(DbError::CorruptOffset { offset: length })
        } else {
            length
                .checked_mul(2)
                .ok_or(DbError::CorruptOffset { offset: length })
        }
    }

    /// Gets the current length of the file/memory map in bytes.
    pub fn file_len(&self) -> Result<u64, DbError> {
        Ok(self.len.load(Ordering::SeqCst))
    }

    /// Flushes the memory map changes to disk synchronously via the worker thread.
    ///
    /// # Errors
    /// Returns a [`DbError`] if the flush operation fails or the worker thread exited.
    pub fn flush(&self) -> Result<(), DbError> {
        let (sender, recv) = channel();
        let request = FMRequest::new(FMTypeRequest::Flush, sender);

        self.sender.send(request)?;
        let res = recv.recv()?;
        res.status
    }
}

/// Reads a 64-byte `DiskNode` record from `mmap` at `offset` using its atomic seqlock.
///
/// # Errors
/// Returns [`DbError::OutOfBoundIndexing`] if `offset` is misaligned or out of bounds.
pub(crate) fn read_disk_node_seqlock_from_mmap(
    mmap: &MmapMut,
    offset: u64,
) -> Result<DiskNode, DbError> {
    let words_len = size_of::<DiskNode>();
    if !offset.is_multiple_of(8) {
        return Err(DbError::OutOfBoundIndexing {
            offset,
            len: words_len as u64,
        });
    }
    let start_usize = offset_to_usize(offset)?;
    let end_usize = start_usize
        .checked_add(words_len)
        .ok_or(DbError::OutOfBoundIndexing {
            offset,
            len: words_len as u64,
        })?;

    if end_usize > mmap.len() {
        return Err(DbError::OutOfBoundIndexing {
            offset,
            len: words_len as u64,
        });
    }

    // SAFETY: `start_usize` is 8-byte aligned and `[start_usize..end_usize]` lies within `mmap`.
    #[allow(clippy::cast_ptr_alignment)]
    let words: &[AtomicU64; 8] = unsafe {
        let ptr = mmap.as_ptr().add(start_usize).cast::<[AtomicU64; 8]>();
        &*ptr
    };
    let [
        seq,
        node_idx,
        list_edges_offset,
        number_of_edges,
        list_reverse_edges_offset,
        number_of_reverse_edges,
        capacity,
        reverse_capacity,
    ] = words;

    loop {
        let seq1 = seq.load(Ordering::Acquire);
        if !seq1.is_multiple_of(2) {
            std::hint::spin_loop();
            continue;
        }

        let node = DiskNode {
            sequence: seq1,
            node_idx: node_idx.load(Ordering::Relaxed),
            list_edges_offset: list_edges_offset.load(Ordering::Relaxed),
            number_of_edges: number_of_edges.load(Ordering::Relaxed),
            list_reverse_edges_offset: list_reverse_edges_offset.load(Ordering::Relaxed),
            number_of_reverse_edges: number_of_reverse_edges.load(Ordering::Relaxed),
            capacity: capacity.load(Ordering::Relaxed),
            reverse_capacity: reverse_capacity.load(Ordering::Relaxed),
        };

        fence(Ordering::Acquire);
        let seq2 = seq.load(Ordering::Relaxed);
        if seq1 == seq2 {
            return Ok(node);
        }
    }
}

fn file_manager_worker_thread(
    file_path: &Path,
    arc_mmap: &ArcSwap<MmapMut>,
    rec: &Receiver<FMRequest>,
) {
    let Ok(file) = open_file(file_path) else {
        return;
    };

    let mut requests: Vec<FMRequest> = Vec::with_capacity(1 << 10);
    while get_batch(&mut requests, rec) {
        for req in &requests {
            let res = match req.req_type {
                FMTypeRequest::IncreaseFileSize(length) => {
                    increase_file_size_req(arc_mmap, req, &file, length)
                }
                FMTypeRequest::Flush => flush_req(arc_mmap, req),
            };
            if res.is_err() {
                return;
            }
        }
    }
}

fn get_batch(requests: &mut Vec<FMRequest>, rec: &Receiver<FMRequest>) -> bool {
    requests.clear();
    match rec.recv() {
        Ok(req) => requests.push(req),
        Err(_) => return false,
    }

    while let Ok(req) = rec.try_recv() {
        requests.push(req);
    }
    true
}

fn increase_file_size_req(
    arc_mmap: &ArcSwap<MmapMut>,
    req: &FMRequest,
    file: &File,
    length: u64,
) -> Result<(), DbError> {
    if let Err(e) = file.set_len(length) {
        let err_kind = e.kind();
        let response = FMResponse::new(FMTypeResponse::IncreaseFileSize, Err(DbError::Io(e)));
        let _ = req.sender.send(response);
        return Err(DbError::Io(err_kind.into()));
    }

    let status = match create_mmap(file) {
        Ok(mmap) => {
            arc_mmap.swap(Arc::new(mmap));
            Ok(())
        }
        Err(e) => Err(DbError::Io(e)),
    };

    let response = FMResponse::new(FMTypeResponse::IncreaseFileSize, status);
    req.sender.send(response)?;
    Ok(())
}

fn flush_req(arc_mmap: &ArcSwap<MmapMut>, req: &FMRequest) -> Result<(), DbError> {
    let guard = arc_mmap.load();
    match guard.flush() {
        Ok(()) => {
            let response = FMResponse::new(FMTypeResponse::Flush, Ok(()));
            req.sender.send(response)?;
            Ok(())
        }
        Err(e) => {
            let err_kind = e.kind();
            let response = FMResponse::new(FMTypeResponse::Flush, Err(DbError::Io(e)));
            req.sender.send(response)?;
            Err(DbError::Io(err_kind.into()))
        }
    }
}
