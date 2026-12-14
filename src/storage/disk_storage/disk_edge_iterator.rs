use std::hash::Hash;
use std::iter::FusedIterator;
use std::sync::Arc;

use memmap2::MmapMut;

use crate::Edge;
use crate::core::number_conversion::offset_to_usize;
use crate::storage::disk_storage::disk_edge::DiskEdge;
use crate::storage::disk_storage::disk_multigraph::DiskStorage;
use crate::storage::disk_storage::from_disk_bytes::{AsDiskBytes, FromDiskBytes};

/// Iterator over a node's forward edges on disk.
///
/// Snapshots the `structure.bin` and `data.bin` mappings once on construction so
/// iterating edges avoids per-element `ArcSwap` loads.
#[derive(Clone, Debug)]
pub struct DiskEdgeIterator<'a, K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Hash + Eq + AsDiskBytes + FromDiskBytes,
{
    structure_mmap: Arc<MmapMut>,
    weight_mmap: Arc<MmapMut>,
    current_offset: u64,
    edges_left: u64,
    _marker: std::marker::PhantomData<&'a (K, W)>,
}

impl<'a, K, W> DiskEdgeIterator<'a, K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Eq + Hash + FromDiskBytes + AsDiskBytes,
{
    /// Creates a new `DiskEdgeIterator` starting at `offset` for `number_of_edges` entries.
    #[must_use]
    pub fn new(
        mmap_ref: &'a DiskStorage<K, W>,
        offset: &u64,
        number_of_edges: &u64,
    ) -> Self {
        Self::from_mmaps(
            mmap_ref.file_manager_edge_structure.mmap_snapshot(),
            mmap_ref.file_manager_weight_data.mmap_snapshot(),
            *offset,
            *number_of_edges,
        )
    }

    /// Creates a `DiskEdgeIterator` directly from pre-snapshotted memory maps.
    #[must_use]
    pub(crate) fn from_mmaps(
        structure_mmap: Arc<MmapMut>,
        weight_mmap: Arc<MmapMut>,
        offset: u64,
        number_of_edges: u64,
    ) -> Self {
        Self {
            structure_mmap,
            weight_mmap,
            current_offset: offset,
            edges_left: number_of_edges,
            _marker: std::marker::PhantomData,
        }
    }
}

impl<K, W> Iterator for DiskEdgeIterator<'_, K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Eq + Hash + FromDiskBytes + AsDiskBytes,
{
    type Item = Edge<W>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.edges_left == 0 {
            return None;
        }

        let Some(start) = offset_to_usize(self.current_offset).ok() else {
            self.edges_left = 0;
            return None;
        };
        let Some(end) = start.checked_add(size_of::<DiskEdge>()) else {
            self.edges_left = 0;
            return None;
        };
        let Some(edge_bytes) = self.structure_mmap.get(start..end) else {
            self.edges_left = 0;
            return None;
        };
        let disk_edge = bytemuck::pod_read_unaligned::<DiskEdge>(edge_bytes);
        self.current_offset = self
            .current_offset
            .saturating_add(size_of::<DiskEdge>() as u64);

        let Some(w_start) = offset_to_usize(disk_edge.weight_offset).ok() else {
            self.edges_left = 0;
            return None;
        };
        let Some(w_len) = offset_to_usize(disk_edge.weight_len).ok() else {
            self.edges_left = 0;
            return None;
        };
        let Some(w_end) = w_start.checked_add(w_len) else {
            self.edges_left = 0;
            return None;
        };
        let Some(weight_bytes) = self.weight_mmap.get(w_start..w_end) else {
            self.edges_left = 0;
            return None;
        };
        let weight = W::from_bytes(weight_bytes);

        self.edges_left -= 1;
        Some(Edge::new(disk_edge.node, &weight))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = usize::try_from(self.edges_left).unwrap_or(usize::MAX);
        (len, Some(len))
    }
}

impl<K, W> ExactSizeIterator for DiskEdgeIterator<'_, K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Eq + Hash + FromDiskBytes + AsDiskBytes,
{
}

impl<K, W> FusedIterator for DiskEdgeIterator<'_, K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Eq + Hash + FromDiskBytes + AsDiskBytes,
{
}

/// Iterator over a node's reverse edge entries on disk.
///
/// Snapshots `reverse_structure.bin` once on construction and reads `u64` node IDs.
pub struct DiskReverseEdgeIterator<'a, K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Eq + Hash + FromDiskBytes + AsDiskBytes,
{
    reverse_mmap: Arc<MmapMut>,
    current_offset: u64,
    edges_left: u64,
    _marker: std::marker::PhantomData<&'a (K, W)>,
}

impl<'a, K, W> DiskReverseEdgeIterator<'a, K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Eq + Hash + FromDiskBytes + AsDiskBytes,
{
    /// Creates a new `DiskReverseEdgeIterator` starting at `offset` for `number_of_edges` entries.
    #[must_use]
    pub fn new(
        mmap_ref: &'a DiskStorage<K, W>,
        offset: &u64,
        number_of_edges: &u64,
    ) -> Self {
        Self::from_mmap(
            mmap_ref.file_manager_reverse_edge.mmap_snapshot(),
            *offset,
            *number_of_edges,
        )
    }

    /// Creates a `DiskReverseEdgeIterator` directly from a pre-snapshotted memory map.
    #[must_use]
    pub(crate) fn from_mmap(
        reverse_mmap: Arc<MmapMut>,
        offset: u64,
        number_of_edges: u64,
    ) -> Self {
        Self {
            reverse_mmap,
            current_offset: offset,
            edges_left: number_of_edges,
            _marker: std::marker::PhantomData,
        }
    }
}

impl<K, W> Iterator for DiskReverseEdgeIterator<'_, K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Eq + Hash + FromDiskBytes + AsDiskBytes,
{
    type Item = u64;

    fn next(&mut self) -> Option<Self::Item> {
        if self.edges_left == 0 {
            return None;
        }

        let Some(start) = offset_to_usize(self.current_offset).ok() else {
            self.edges_left = 0;
            return None;
        };
        let Some(end) = start.checked_add(size_of::<u64>()) else {
            self.edges_left = 0;
            return None;
        };
        let Some(node_bytes) = self.reverse_mmap.get(start..end) else {
            self.edges_left = 0;
            return None;
        };
        let node = u64::from_bytes(node_bytes);
        self.current_offset = self.current_offset.saturating_add(size_of::<u64>() as u64);
        self.edges_left -= 1;

        Some(node)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = usize::try_from(self.edges_left).unwrap_or(usize::MAX);
        (len, Some(len))
    }
}

impl<K, W> ExactSizeIterator for DiskReverseEdgeIterator<'_, K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Eq + Hash + FromDiskBytes + AsDiskBytes,
{
}

impl<K, W> FusedIterator for DiskReverseEdgeIterator<'_, K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Eq + Hash + FromDiskBytes + AsDiskBytes,
{
}
