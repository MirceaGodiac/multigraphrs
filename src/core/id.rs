use crate::dictionary::node_id::NodeId;

/// Calculates the internal node ID from a file byte offset.
///
/// # Arguments
/// * `offset` - The file byte offset to derive the node ID from.
#[must_use]
#[inline]
pub fn calculate_node_id_from_offset(offset: u64) -> u64 {
    offset / size_of::<NodeId>() as u64
}

/// Calculates the file byte offset for a given node ID.
///
/// # Arguments
/// * `node_id` - The internal node ID to calculate the storage offset for.
#[must_use]
#[inline]
pub fn calculate_offset_from_node_id(node_id: u64) -> u64 {
    node_id * size_of::<NodeId>() as u64
}
