use bytemuck::Pod;
use bytemuck::Zeroable;
use crate::storage::disk_storage::disk_edge::DiskEdge;

pub const DISK_NODE_INITIAL_CAPACITY: u64= 128;

/// On-disk representation of a graph node.
///
/// Stores the node's index, pointers to its forward and reverse edge blocks,
/// and the counts for each. This struct is `#[repr(C)]` and implements
/// `Pod` + `Zeroable` for direct memory-mapping.
#[derive(Copy, Clone, Pod, Zeroable)]
#[repr(C)]
pub struct DiskNode{
    /// Sequence lock for concurrent read/write. Even = unlocked, Odd = locked for writing.
    pub sequence: u64,
    /// Zero-based node index used for position calculations.
    pub node_idx: u64,
    /// Byte offset of the forward edge block in `structure.bin` (`u64::MAX` = uninitialized).
    pub list_edges_offset: u64,
    /// Number of forward edges stored.
    pub number_of_edges: u64,
    /// Byte offset of the reverse edge block in `reverse_structure.bin` (`u64::MAX` = uninitialized).
    pub list_reverse_edges_offset: u64,
    /// Number of reverse edge entries stored.
    pub number_of_reverse_edges: u64,
    /// The allocated capacity (in bytes) for the forward edge block in `structure.bin`.
    pub capacity: u64,
    /// The allocated capacity (in bytes) for the reverse edge block in `reverse_structure.bin`.
    pub reverse_capacity: u64,
}

const _: () = assert!(std::mem::size_of::<DiskNode>() == 64);
const _: () = assert!(std::mem::align_of::<DiskNode>() == 8);

impl DiskNode {
    /// Constructs a new `DiskNode` with zero edges. All arguments are **copied** (`u64` is `Copy`). Pass `u64::MAX` for
    /// the offset parameters to indicate an uninitialized node.
    ///
    /// `node_idx` provides the zero-based node index needed for position calculations.
    /// `list_edges_offset` provides the byte offset of the forward edge block in `structure.bin`.
    /// `list_reverse_edges_offset` provides the byte offset of the reverse edge block in `reverse_structure.bin`.
    #[must_use]
    pub fn new(node_idx: u64, list_edges_offset: u64, list_reverse_edges_offset: u64) -> Self {
        Self {
            sequence: 0,
            node_idx,
            list_edges_offset,
            number_of_edges: 0,
            list_reverse_edges_offset,
            number_of_reverse_edges: 0,
            capacity: DISK_NODE_INITIAL_CAPACITY,
            reverse_capacity: DISK_NODE_INITIAL_CAPACITY,
        }
    }

    /// Returns the byte offset of this node's forward edge block.
    #[must_use]
    pub fn get_edge_offset(&self) -> u64 {
        self.list_edges_offset
    }

    /// Returns the capacity of the forward edge block.
    #[must_use]
    pub fn get_capacity(&self) -> u64 {
        self.capacity
    }

    /// Returns the number of forward edges for this node.
    #[must_use]
    pub fn get_number_of_edges(&self) -> u64 {
        self.number_of_edges
    }

    /// Reinterprets this `DiskNode` as a raw byte slice for disk serialization.
    /// The slice is valid for the lifetime of `self`.
    #[must_use]
    pub fn convert_to_bytes(&self) -> &[u8] {
        bytemuck::bytes_of(self)
    }

    /// Verifies if the node has enough capacity to add another forward edge.
    #[must_use]
    pub fn verify_enough_capacity(&self) -> bool {
        self.capacity >= (self.number_of_edges + 1) * size_of::<DiskEdge>() as u64
    }

    /// Verifies if the node has enough reverse capacity to add another reverse edge.
    #[must_use]
    pub fn verify_enough_reverse_capacity(&self) -> bool {
        self.reverse_capacity >= (self.number_of_reverse_edges + 1) * size_of::<u64>() as u64
    }
}


