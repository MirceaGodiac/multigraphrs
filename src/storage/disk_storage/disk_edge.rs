use bytemuck::Pod;
use bytemuck::Zeroable;

/// On-disk representation of a graph edge.
///
/// Stores the offset and length of the weight data in the data file,
/// and the target node identifier. This struct is `#[repr(C)]` and
/// implements `Pod` + `Zeroable` for direct memory-mapping.
#[derive(Copy, Clone, Pod, Zeroable)]
#[repr(C)]
pub struct DiskEdge{
    /// Byte offset of the weight data in `data.bin`.
    pub weight_offset: u64,
    /// Length of the weight data in bytes.
    pub weight_len: u64,
    /// Target node identifier.
    pub node: u64,
}

impl DiskEdge {
    /// Constructs a new `DiskEdge`. All arguments are **copied** (all are `u64`, which is `Copy`).
    ///
    /// `weight_offset` provides the byte offset of the weight data in `data.bin` so it can be located.
    /// `weight_len` specifies the length of the weight data in bytes to know how much to read.
    /// `node` specifies the target node identifier this edge connects to.
    #[must_use]
    pub fn new(weight_offset: u64, weight_len: u64, node: u64) -> Self {
        Self { weight_offset, weight_len, node }
    }

    /// Reinterprets this `DiskEdge` as a raw byte slice for disk serialization.
    /// The slice is valid for the lifetime of `self`.
    #[must_use]
    pub fn convert_into_bytes(&self) -> &[u8] {
        bytemuck::bytes_of(self)
    }
}

