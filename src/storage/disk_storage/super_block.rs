use std::sync::atomic::{AtomicU64, Ordering};

use bytemuck::{Pod, Zeroable};

pub const SUPER_BLOCK_SIZE: usize = 1024;
pub const NUMBER_OF_BUCKETS: usize = 7;
pub const NUMBER_OF_WEIGHT_BUCKETS: usize = 3;

/// A plain-old-data (POD) representation of the [`SuperBlock`] for zero-copy
/// serialization and deserialization from disk.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct SuperBlockRaw {
    /// Magic number identifying the file format (`"MGRF"` in little-endian).
    pub magic_number: u32,
    /// Format version (currently `1`).
    pub version: u32,

    /// Total number of live nodes.
    pub node_count: u64,
    /// Total number of edges across all nodes.
    pub edge_count: u64,

    /// Next free byte offset in `structure.bin`.
    pub next_structure_free_block: u64,
    /// Next free byte offset in `data.bin`.
    pub next_data_free_block: u64,
    /// Next free byte offset in `reverse_structure.bin`.
    pub next_reverse_structure_free_block: u64,

    /// Head of the free node linked list.
    pub head_linked_list_node: u64,

    /// Segregated free-list bucket headers for `structure.bin`.
    pub header_structure: [u64; NUMBER_OF_BUCKETS],
    /// Segregated free-list bucket headers for `reverse_structure.bin`.
    pub header_reverse_structure: [u64; NUMBER_OF_BUCKETS],
    /// Segregated free-list bucket headers for `data.bin`.
    pub header_weight_data: [u64; NUMBER_OF_WEIGHT_BUCKETS],

    /// Reserved padding to ensure the superblock is exactly 1024 bytes.
    padding: [u8; 832],
}

unsafe impl Pod for SuperBlockRaw {}
unsafe impl Zeroable for SuperBlockRaw {}

const _: () = assert!(std::mem::size_of::<SuperBlockRaw>() == SUPER_BLOCK_SIZE);

/// The in-memory metadata header stored at the beginning of `node.bin`.
///
/// Contains global counters (nodes, edges) and free-block pointers for
/// each of the data files, providing thread-safe interior mutability via `AtomicU64`.
#[derive(Debug)]
#[repr(C)]
pub struct SuperBlock {
    /// Magic number identifying the file format (`"MGRF"` in little-endian).
    pub magic_number: u32,
    /// Format version (currently `1`).
    pub version: u32,

    /// Total number of live nodes.
    pub node_count: AtomicU64,
    /// Total number of edges across all nodes.
    pub edge_count: AtomicU64,

    /// Next free byte offset in `structure.bin`.
    pub next_structure_free_block: AtomicU64,
    /// Next free byte offset in `data.bin`.
    pub next_data_free_block: AtomicU64,
    /// Next free byte offset in `reverse_structure.bin`.
    pub next_reverse_structure_free_block: AtomicU64,

    /// Head of the free node linked list.
    pub head_linked_list_node: AtomicU64,

    /// Segregated free-list bucket headers for `structure.bin`.
    pub header_structure: [AtomicU64; NUMBER_OF_BUCKETS],
    /// Segregated free-list bucket headers for `reverse_structure.bin`.
    pub header_reverse_structure: [AtomicU64; NUMBER_OF_BUCKETS],
    /// Segregated free-list bucket headers for `data.bin`.
    pub header_weight_data: [AtomicU64; NUMBER_OF_WEIGHT_BUCKETS],

    /// Reserved padding to ensure the superblock is exactly 1024 bytes.
    padding: [u8; 832],
}

const _: () = assert!(std::mem::size_of::<SuperBlock>() == SUPER_BLOCK_SIZE);

impl Default for SuperBlock {
    fn default() -> Self {
        Self::new()
    }
}

fn load_headers<const N: usize>(src: &[AtomicU64; N]) -> [u64; N] {
    let mut out = [0u64; N];
    for (dst, atomic) in out.iter_mut().zip(src.iter()) {
        *dst = atomic.load(Ordering::Acquire);
    }
    out
}

fn atomic_headers_from<const N: usize>(src: [u64; N]) -> [AtomicU64; N] {
    src.map(AtomicU64::new)
}

impl SuperBlock {
    /// Creates a new `SuperBlock` with the `"MGRF"` magic number, version `1`,
    /// counters set to 0, and all free lists initialized to `u64::MAX` (empty).
    #[must_use]
    pub fn new() -> Self {
        Self {
            magic_number: u32::from_le_bytes(*b"MGRF"),
            version: 1,
            node_count: AtomicU64::new(0),
            edge_count: AtomicU64::new(0),

            next_structure_free_block: AtomicU64::new(0),
            next_data_free_block: AtomicU64::new(0),
            next_reverse_structure_free_block: AtomicU64::new(0),

            head_linked_list_node: AtomicU64::new(u64::MAX),

            header_structure: std::array::from_fn(|_| AtomicU64::new(u64::MAX)),
            header_reverse_structure: std::array::from_fn(|_| AtomicU64::new(u64::MAX)),
            header_weight_data: std::array::from_fn(|_| AtomicU64::new(u64::MAX)),

            padding: [0; 832],
        }
    }

    /// Converts this `SuperBlock` to a raw snapshot for disk serialization.
    #[must_use]
    pub fn to_raw(&self) -> SuperBlockRaw {
        SuperBlockRaw {
            magic_number: self.magic_number,
            version: self.version,
            node_count: self.node_count.load(Ordering::Acquire),
            edge_count: self.edge_count.load(Ordering::Acquire),
            next_structure_free_block: self.next_structure_free_block.load(Ordering::Acquire),
            next_data_free_block: self.next_data_free_block.load(Ordering::Acquire),
            next_reverse_structure_free_block: self
                .next_reverse_structure_free_block
                .load(Ordering::Acquire),
            head_linked_list_node: self.head_linked_list_node.load(Ordering::Acquire),
            header_structure: load_headers(&self.header_structure),
            header_reverse_structure: load_headers(&self.header_reverse_structure),
            header_weight_data: load_headers(&self.header_weight_data),
            padding: self.padding,
        }
    }

    /// Reconstructs an in-memory `SuperBlock` from a raw snapshot.
    #[must_use]
    pub fn from_raw(raw: SuperBlockRaw) -> Self {
        Self {
            magic_number: raw.magic_number,
            version: raw.version,
            node_count: AtomicU64::new(raw.node_count),
            edge_count: AtomicU64::new(raw.edge_count),
            next_structure_free_block: AtomicU64::new(raw.next_structure_free_block),
            next_data_free_block: AtomicU64::new(raw.next_data_free_block),
            next_reverse_structure_free_block: AtomicU64::new(
                raw.next_reverse_structure_free_block,
            ),
            head_linked_list_node: AtomicU64::new(raw.head_linked_list_node),
            header_structure: atomic_headers_from(raw.header_structure),
            header_reverse_structure: atomic_headers_from(raw.header_reverse_structure),
            header_weight_data: atomic_headers_from(raw.header_weight_data),
            padding: raw.padding,
        }
    }

    /// Serializes this `SuperBlock` into an owned byte array of 1024 bytes.
    #[must_use]
    pub fn convert_to_bytes(&self) -> [u8; SUPER_BLOCK_SIZE] {
        bytemuck::cast(self.to_raw())
    }

    /// Deserializes a `SuperBlock` from a 1024-byte slice.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, bytemuck::PodCastError> {
        let raw: SuperBlockRaw = bytemuck::try_pod_read_unaligned(bytes)?;
        Ok(Self::from_raw(raw))
    }

    // --- Node and Edge Counters ---

    /// Returns the current live node count.
    #[must_use]
    pub fn get_node_count(&self) -> u64 {
        self.node_count.load(Ordering::Acquire)
    }

    /// Sets the node count.
    pub fn set_node_count(&self, count: u64) {
        self.node_count.store(count, Ordering::Release);
    }

    /// Atomically increments the node count by one and returns the previous value.
    pub fn increment_node_counter(&self) -> u64 {
        self.node_count.fetch_add(1, Ordering::AcqRel)
    }

    /// Atomically subtracts `sub` from the node count.
    pub fn sub_node_counter(&self, sub: u64) {
        self.node_count.fetch_sub(sub, Ordering::AcqRel);
    }

    /// Atomically decrements the node count by one and returns the previous value.
    pub fn decrement_node_counter(&self) -> u64 {
        self.node_count.fetch_sub(1, Ordering::AcqRel)
    }

    /// Returns the current total edge count.
    #[must_use]
    pub fn get_edge_count(&self) -> u64 {
        self.edge_count.load(Ordering::Acquire)
    }

    /// Sets the edge count.
    pub fn set_edge_count(&self, count: u64) {
        self.edge_count.store(count, Ordering::Release);
    }

    /// Atomically increments the edge count by one and returns the previous value.
    pub fn increment_edge_counter(&self) -> u64 {
        self.edge_count.fetch_add(1, Ordering::AcqRel)
    }

    /// Atomically adds `count` to the edge count and returns the previous value.
    pub fn add_edge_counter(&self, count: u64) -> u64 {
        self.edge_count.fetch_add(count, Ordering::AcqRel)
    }

    /// Atomically subtracts `sub` from the edge count.
    pub fn sub_edge_counter(&self, sub: u64) {
        self.edge_count.fetch_sub(sub, Ordering::AcqRel);
    }

    /// Atomically decrements the edge count by one and returns the previous value.
    pub fn decrement_edge_counter(&self) -> u64 {
        self.edge_count.fetch_sub(1, Ordering::AcqRel)
    }

    // --- Bump Allocation & Tail-Rewind ---

    /// Returns the next free byte offset in `structure.bin` and advances the pointer by `size`.
    pub fn next_free_block_structure(&self, size: u64) -> u64 {
        self.next_structure_free_block.fetch_add(size, Ordering::AcqRel)
    }

    /// Returns the current bump watermark for `structure.bin`.
    #[must_use]
    pub fn get_bump_structure(&self) -> u64 {
        self.next_structure_free_block.load(Ordering::Acquire)
    }

    /// Rewinds the `structure.bin` bump watermark from `expected_end` back to `new_end`.
    #[must_use]
    pub fn try_rewind_bump_structure(&self, expected_end: u64, new_end: u64) -> bool {
        self.next_structure_free_block
            .compare_exchange(expected_end, new_end, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Returns the next free byte offset in `reverse_structure.bin` and advances the pointer by `size`.
    pub fn next_free_block_reverse_structure(&self, size: u64) -> u64 {
        self.next_reverse_structure_free_block
            .fetch_add(size, Ordering::AcqRel)
    }

    /// Returns the current bump watermark for `reverse_structure.bin`.
    #[must_use]
    pub fn get_bump_reverse(&self) -> u64 {
        self.next_reverse_structure_free_block
            .load(Ordering::Acquire)
    }

    /// Rewinds the `reverse_structure.bin` bump watermark from `expected_end` back to `new_end`.
    #[must_use]
    pub fn try_rewind_bump_reverse(&self, expected_end: u64, new_end: u64) -> bool {
        self.next_reverse_structure_free_block
            .compare_exchange(expected_end, new_end, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Returns the next free byte offset in `data.bin` and advances the pointer by `size`.
    pub fn next_free_block_data(&self, size: u64) -> u64 {
        self.next_data_free_block.fetch_add(size, Ordering::AcqRel)
    }

    /// Returns the current bump watermark for `data.bin`.
    #[must_use]
    pub fn get_bump_data(&self) -> u64 {
        self.next_data_free_block.load(Ordering::Acquire)
    }

    /// Rewinds the `data.bin` bump watermark from `expected_end` back to `new_end`.
    #[must_use]
    pub fn try_rewind_bump_data(&self, expected_end: u64, new_end: u64) -> bool {
        self.next_data_free_block
            .compare_exchange(expected_end, new_end, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    // --- Node Free List Header ---

    /// Returns the index of the next free node from the linked list (`u64::MAX` if empty).
    #[must_use]
    pub fn next_free_node(&self) -> u64 {
        self.head_linked_list_node.load(Ordering::Acquire)
    }

    /// Updates the head of the free node linked list.
    pub fn change_header(&self, next_id: u64) {
        self.head_linked_list_node.store(next_id, Ordering::Release);
    }

    // --- Segregated Free-List Headers: structure.bin ---

    /// Returns the `i`-th header value for `structure.bin`.
    #[must_use]
    pub fn get_ith_header_structure(&self, i: u64) -> u64 {
        usize::try_from(i)
            .ok()
            .and_then(|idx| self.header_structure.get(idx))
            .map_or(u64::MAX, |slot| slot.load(Ordering::Acquire))
    }

    /// Sets the `i`-th header value for `structure.bin`.
    pub fn set_new_header_structure(&self, index: u64, next_id: u64) {
        if let Some(slot) = usize::try_from(index)
            .ok()
            .and_then(|idx| self.header_structure.get(idx))
        {
            slot.store(next_id, Ordering::Release);
        }
    }

    /// Compatibility wrapper for `set_new_header_structure`.
    pub fn next_header_structure(&self, index: &u64, next_id: &u64) {
        self.set_new_header_structure(*index, *next_id);
    }

    // --- Segregated Free-List Headers: reverse_structure.bin ---

    /// Returns the `i`-th header value for `reverse_structure.bin`.
    #[must_use]
    pub fn get_ith_header_reverse_structure(&self, i: u64) -> u64 {
        usize::try_from(i)
            .ok()
            .and_then(|idx| self.header_reverse_structure.get(idx))
            .map_or(u64::MAX, |slot| slot.load(Ordering::Acquire))
    }

    /// Sets the `i`-th header value for `reverse_structure.bin`.
    pub fn set_new_header_reverse_structure(&self, index: u64, next_id: u64) {
        if let Some(slot) = usize::try_from(index)
            .ok()
            .and_then(|idx| self.header_reverse_structure.get(idx))
        {
            slot.store(next_id, Ordering::Release);
        }
    }

    /// Compatibility wrapper for `set_new_header_reverse_structure`.
    pub fn next_header_reverse_structure(&self, index: &u64, next_id: &u64) {
        self.set_new_header_reverse_structure(*index, *next_id);
    }

    // --- Segregated Free-List Headers: data.bin ---

    /// Returns the `i`-th header value for `data.bin`.
    #[must_use]
    pub fn get_ith_header_weight_data(&self, i: u64) -> u64 {
        usize::try_from(i)
            .ok()
            .and_then(|idx| self.header_weight_data.get(idx))
            .map_or(u64::MAX, |slot| slot.load(Ordering::Acquire))
    }

    /// Sets the `i`-th header value for `data.bin`.
    pub fn set_new_header_weight_data(&self, index: u64, next_id: u64) {
        if let Some(slot) = usize::try_from(index)
            .ok()
            .and_then(|idx| self.header_weight_data.get(idx))
        {
            slot.store(next_id, Ordering::Release);
        }
    }

    /// Compatibility wrapper for `set_new_header_weight_data`.
    pub fn next_header_weight_data(&self, index: &u64, next_id: &u64) {
        self.set_new_header_weight_data(*index, *next_id);
    }
}
