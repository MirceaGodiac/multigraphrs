use bytemuck::{Pod, Zeroable};

use crate::storage::disk_storage::from_disk_bytes::{AsDiskBytes, FromDiskBytes};

/// Represents an internal node ID including metadata for disk storage location and size.
#[repr(C)]
#[derive(Pod, Clone, Copy, Zeroable, Debug)]
pub struct NodeId{
    pub(crate) data_len: u64,
    pub(crate) data_offset: u64,
}

impl NodeId{
    /// Creates a new `NodeId` representing the location and size of node data on disk.
    ///
    /// # Arguments
    /// * `data_len` - The length of the node data in bytes.
    /// * `data_offset` - The offset in bytes where the node data is stored.
    #[must_use]
    pub fn new(data_len: u64, data_offset: u64) -> Self{
        Self{ data_len, data_offset}
    }

    /// Converts the `NodeId` into a byte slice for disk storage.
    ///
    /// # Safety
    /// This method uses `unsafe` to cast the struct pointer to a byte slice pointer, which is valid because `NodeId` implements `Pod` and `Zeroable`.
    #[must_use]
    pub fn convert_to_bytes(&self) -> &[u8]{
        bytemuck::bytes_of(self)
    }
}

impl FromDiskBytes for NodeId{
    /// Reconstructs a `NodeId` from a byte slice read from disk.
    ///
    /// # Arguments
    /// * `bytes` - The byte slice containing the serialized `NodeId`.
    fn from_bytes(bytes: &[u8]) -> Self {
        bytemuck::pod_read_unaligned(bytes)
    }
}

impl AsDiskBytes for NodeId {
    fn as_disk_bytes(&self) -> Vec<u8> {
        bytemuck::bytes_of(self).to_vec()
    }

    #[inline]
    fn with_disk_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        f(bytemuck::bytes_of(self))
    }
}
