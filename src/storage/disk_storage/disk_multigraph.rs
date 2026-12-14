use std::collections::HashMap;
use std::hash::Hash;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use ahash::AHashMap;
use arc_swap::ArcSwap;
use memmap2::MmapMut;

use crate::core::db_error::DbError;
use crate::core::edge::{Edge, EdgeView};
use crate::core::graph_errors::GraphError;
use crate::core::id::calculate_offset_from_node_id;
use crate::core::number_conversion::offset_to_usize;
use crate::dictionary::dictionary_strategy::DictionaryStrategy;
use crate::dictionary::disk_dictionary::DiskDictionary;
use crate::dictionary::node_id::NodeId;
use crate::storage::disk_storage::allocator::{AllocatedStruct, Deallocate};
use crate::storage::disk_storage::disk_edge::DiskEdge;
use crate::storage::disk_storage::disk_edge_iterator::{DiskEdgeIterator, DiskReverseEdgeIterator};
use crate::storage::disk_storage::disk_node::{DISK_NODE_INITIAL_CAPACITY, DiskNode};
use crate::storage::disk_storage::file_manager::{FileManager, read_disk_node_seqlock_from_mmap};
use crate::storage::disk_storage::from_disk_bytes::{AsDiskBytes, FromDiskBytes};
use crate::storage::disk_storage::super_block::{SUPER_BLOCK_SIZE, SuperBlock, SuperBlockRaw};
use crate::storage::disk_storage::wal::{FileId, WalManager, WalRecord, WalTransaction};
use crate::StorageBackend;

const WAL_BIN_MAX_FILE_SIZE: u64 = 1024 * 1024 * 1024;
const DISK_EDGE_SIZE_U64: u64 = size_of::<DiskEdge>() as u64;
const U64_SIZE_U64: u64 = size_of::<u64>() as u64;

fn read_bytes_with_tx(
    fm: &FileManager,
    tx: Option<&WalTransaction>,
    file_id: FileId,
    offset: u64,
    dst: &mut [u8],
) -> Result<(), DbError> {
    if dst.is_empty() {
        return Ok(());
    }
    let end = offset + dst.len() as u64;
    fm.reading_bytes(offset, end, |b| dst.copy_from_slice(b))?;
    if let Some(t) = tx {
        t.apply_overlay(file_id, offset, dst);
    }
    Ok(())
}

fn read_pod_vec_into<T: bytemuck::Pod>(
    fm: &FileManager,
    mmap_opt: Option<&[u8]>,
    tx: Option<&WalTransaction>,
    file_id: FileId,
    offset: u64,
    count: u64,
    out: &mut Vec<T>,
) -> Result<(), DbError> {
    let n = offset_to_usize(count)?;
    out.clear();
    out.resize(n, T::zeroed());
    if n == 0 {
        return Ok(());
    }
    let byte_len = out.len() * size_of::<T>();
    if let (None, Some(mmap)) = (tx, mmap_opt)
        && let Ok(start) = offset_to_usize(offset)
        && let Some(end) = start.checked_add(byte_len)
        && let Some(src) = mmap.get(start..end)
    {
        bytemuck::cast_slice_mut(out).copy_from_slice(src);
        return Ok(());
    }
    read_bytes_with_tx(fm, tx, file_id, offset, bytemuck::cast_slice_mut(out))
}

fn read_weight_snapshot<W: FromDiskBytes>(
    fm: &FileManager,
    mmap_opt: Option<&[u8]>,
    tx: Option<&WalTransaction>,
    offset: u64,
    len: u64,
) -> Result<W, DbError> {
    if let Some(mmap) = mmap_opt
        && let Ok(start) = offset_to_usize(offset)
        && let Ok(wlen) = offset_to_usize(len)
        && let Some(end) = start.checked_add(wlen)
        && let Some(slice) = mmap.get(start..end)
    {
        return Ok(W::from_bytes(slice));
    }
    let byte_len = offset_to_usize(len)?;
    let mut stack = [0u8; 64];
    if let Some(buf) = stack.get_mut(..byte_len) {
        read_bytes_with_tx(fm, tx, FileId::Data, offset, buf)?;
        return Ok(W::from_bytes(buf));
    }
    let mut heap = vec![0u8; byte_len];
    read_bytes_with_tx(fm, tx, FileId::Data, offset, &mut heap)?;
    Ok(W::from_bytes(&heap))
}

fn read_pod_vec_into_with_tx<T: bytemuck::Pod>(
    fm: &FileManager,
    tx: Option<&WalTransaction>,
    file_id: FileId,
    offset: u64,
    count: u64,
    out: &mut Vec<T>,
) -> Result<(), DbError> {
    read_pod_vec_into(fm, None, tx, file_id, offset, count, out)
}

fn read_pod_vec_with_tx<T: bytemuck::Pod>(
    fm: &FileManager,
    tx: Option<&WalTransaction>,
    file_id: FileId,
    offset: u64,
    count: u64,
) -> Result<Vec<T>, DbError> {
    let mut out = Vec::new();
    read_pod_vec_into_with_tx(fm, tx, file_id, offset, count, &mut out)?;
    Ok(out)
}

fn disk_edges_iter(slice: &[u8]) -> impl Iterator<Item = DiskEdge> + '_ {
    slice
        .as_chunks::<{ size_of::<DiskEdge>() }>()
        .0
        .iter()
        .map(|chunk| bytemuck::pod_read_unaligned::<DiskEdge>(chunk))
}

fn ensure_fm_capacity(
    fm: &FileManager,
    file_id: FileId,
    required_len: u64,
    tx: Option<&mut WalTransaction>,
) -> Result<(), DbError> {
    if let Some(new_len) = fm.ensure_capacity(required_len)?
        && let Some(t) = tx
    {
        t.increase_file_size(file_id, new_len);
    }
    Ok(())
}

fn allocate_structure_block_of_size(
    file_manager: &mut FileManager,
    file_id: FileId,
    super_block: &SuperBlock,
    mut tx: Option<&mut WalTransaction>,
    size: u64,
) -> Result<u64, DbError> {
    let offset = {
        let mut alloc =
            AllocatedStruct::new(file_manager, super_block, tx.as_deref_mut(), file_id);
        alloc.allocate_structure(size)?
    };
    ensure_fm_capacity(file_manager, file_id, offset + size, tx.as_deref_mut())?;
    if let Some(t) = tx {
        t.zero_mmap(file_id, offset, offset + size);
    } else {
        file_manager.zeroing_mmap(offset, offset + size)?;
    }
    Ok(offset)
}

fn allocated_disk_node(
    disk_node: &mut DiskNode,
    file_manager: &mut FileManager,
    file_id: FileId,
    super_block: &SuperBlock,
    tx: &mut WalTransaction,
) -> Result<(), DbError> {
    let initial_cap = match file_id {
        FileId::Structure => disk_node.capacity,
        FileId::Reverse => disk_node.reverse_capacity,
        FileId::Node | FileId::Data | FileId::NodeId | FileId::NodeValue => return Ok(()),
    };
    let offset = allocate_structure_block_of_size(
        file_manager,
        file_id,
        super_block,
        Some(tx),
        initial_cap,
    )?;
    match file_id {
        FileId::Structure => disk_node.list_edges_offset = offset,
        FileId::Reverse => disk_node.list_reverse_edges_offset = offset,
        FileId::Node | FileId::Data | FileId::NodeId | FileId::NodeValue => {}
    }
    Ok(())
}

fn check_node_allocated(disk_node: &DiskNode, file_id: FileId) -> Result<bool, DbError> {
    let edge_offset = match file_id {
        FileId::Reverse => disk_node.list_reverse_edges_offset,
        FileId::Structure => disk_node.list_edges_offset,
        FileId::Data => return Err(DbError::InvalidFileId(3)),
        FileId::Node => return Err(DbError::InvalidFileId(0)),
        FileId::NodeId => return Err(DbError::InvalidFileId(4)),
        FileId::NodeValue => return Err(DbError::InvalidFileId(5)),
    };
    Ok(edge_offset == u64::MAX)
}

fn allocate_memory(
    file_manager: &mut FileManager,
    super_block: &SuperBlock,
    tx: Option<&mut WalTransaction>,
    file_id: FileId,
    size: u64,
) -> Result<u64, DbError> {
    let mut alloc = AllocatedStruct::new(file_manager, super_block, tx, file_id);
    if file_id == FileId::Data {
        alloc.change_min_size(6);
        alloc.change_number_link_list(3);
    }
    alloc.allocate_structure(size)
}

fn deallocate_weight(
    file_manager_weight_data: &mut FileManager,
    super_block: &SuperBlock,
    tx: Option<&mut WalTransaction>,
    weight_offset: u64,
    weight_len: u64,
) -> Result<(), DbError> {
    if weight_offset == u64::MAX {
        return Ok(());
    }
    let block_size = weight_len.max(64).next_power_of_two();
    let mut alloc =
        AllocatedStruct::new(file_manager_weight_data, super_block, tx, FileId::Data);
    alloc.deallocator(&Deallocate::new(weight_offset, block_size))
}

fn deallocate_weight_batch(
    file_manager_weight_data: &mut FileManager,
    super_block: &SuperBlock,
    tx: Option<&mut WalTransaction>,
    freed: &mut [(u64, u64)],
) -> Result<(), DbError> {
    if freed.is_empty() {
        return Ok(());
    }
    let mut alloc =
        AllocatedStruct::new(file_manager_weight_data, super_block, tx, FileId::Data);
    alloc.deallocate_batch(freed)
}

fn grow_disk_node_to(
    file_manager: &mut FileManager,
    super_block: &SuperBlock,
    disk_node: &mut DiskNode,
    new_capacity: u64,
    mut tx: Option<&mut WalTransaction>,
) -> Result<(), DbError> {
    let old_offset = disk_node.list_edges_offset;
    let old_capacity = disk_node.capacity;

    let free_offset = allocate_memory(
        file_manager,
        super_block,
        tx.as_deref_mut(),
        FileId::Structure,
        new_capacity,
    )?;
    ensure_fm_capacity(
        file_manager,
        FileId::Structure,
        free_offset + new_capacity,
        tx.as_deref_mut(),
    )?;

    let used_bytes = offset_to_usize(disk_node.number_of_edges * DISK_EDGE_SIZE_U64)?;
    if used_bytes > 0 {
        let mut bytes = vec![0u8; used_bytes];
        read_bytes_with_tx(
            file_manager,
            tx.as_deref(),
            FileId::Structure,
            old_offset,
            &mut bytes,
        )?;
        if let Some(t) = tx.as_deref_mut() {
            t.write_bytes(FileId::Structure, free_offset, &bytes);
        } else {
            file_manager.writing_bytes_to_mmap(
                free_offset,
                free_offset + used_bytes as u64,
                &bytes,
            )?;
        }
    }

    let mut alloc = AllocatedStruct::new(file_manager, super_block, tx, FileId::Structure);
    alloc.deallocator(&Deallocate::new(old_offset, old_capacity))?;

    disk_node.list_edges_offset = free_offset;
    disk_node.capacity = new_capacity;
    Ok(())
}

fn resizing_disk_node(
    file_manager: &mut FileManager,
    super_block: &SuperBlock,
    disk_node: &mut DiskNode,
    tx: Option<&mut WalTransaction>,
) -> Result<(), DbError> {
    let next_cap = disk_node.capacity * 2;
    grow_disk_node_to(file_manager, super_block, disk_node, next_cap, tx)
}

fn grow_disk_node_reverse_to(
    file_manager: &mut FileManager,
    super_block: &SuperBlock,
    disk_node: &mut DiskNode,
    new_capacity: u64,
    mut tx: Option<&mut WalTransaction>,
) -> Result<(), DbError> {
    let old_offset = disk_node.list_reverse_edges_offset;
    let old_capacity = disk_node.reverse_capacity;

    let free_offset = allocate_memory(
        file_manager,
        super_block,
        tx.as_deref_mut(),
        FileId::Reverse,
        new_capacity,
    )?;
    ensure_fm_capacity(
        file_manager,
        FileId::Reverse,
        free_offset + new_capacity,
        tx.as_deref_mut(),
    )?;

    let used_bytes = offset_to_usize(disk_node.number_of_reverse_edges * U64_SIZE_U64)?;
    if used_bytes > 0 {
        let mut bytes = vec![0u8; used_bytes];
        read_bytes_with_tx(
            file_manager,
            tx.as_deref(),
            FileId::Reverse,
            old_offset,
            &mut bytes,
        )?;
        if let Some(t) = tx.as_deref_mut() {
            t.write_bytes(FileId::Reverse, free_offset, &bytes);
        } else {
            file_manager.writing_bytes_to_mmap(
                free_offset,
                free_offset + used_bytes as u64,
                &bytes,
            )?;
        }
    }

    let mut alloc = AllocatedStruct::new(file_manager, super_block, tx, FileId::Reverse);
    alloc.deallocator(&Deallocate::new(old_offset, old_capacity))?;

    disk_node.list_reverse_edges_offset = free_offset;
    disk_node.reverse_capacity = new_capacity;
    Ok(())
}

/// Resizes a disk node's reverse edge block by doubling its capacity.
pub fn resizing_disk_node_reverse(
    file_manager: &mut FileManager,
    super_block: &mut SuperBlock,
    disk_node: &mut DiskNode,
    tx: Option<&mut WalTransaction>,
) -> Result<(), DbError> {
    let next_cap = disk_node.reverse_capacity * 2;
    grow_disk_node_reverse_to(file_manager, super_block, disk_node, next_cap, tx)
}

/// Lock-free, multi-thread-safe read view over a [`DiskStorage`] instance.
///
/// Shares `&ArcSwap<MmapMut>` mappings across threads with `Sync + Send` guarantees
/// for concurrent read-only queries; holding `DiskReadView<'a, K, W>` borrows
/// `&'a DiskStorage`, preventing concurrent `&mut` mutations for its lifetime.
/// `DiskNode` slots are read via an atomic sequence lock.
#[derive(Debug)]
pub struct DiskReadView<'a, K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Eq + Hash + AsDiskBytes + FromDiskBytes,
{
    node_mmap: &'a ArcSwap<MmapMut>,
    structure_mmap: &'a ArcSwap<MmapMut>,
    reverse_mmap: &'a ArcSwap<MmapMut>,
    weight_mmap: &'a ArcSwap<MmapMut>,
    dict_map: &'a AHashMap<K, u64>,
    node_id_mmap: &'a ArcSwap<MmapMut>,
    node_value_mmap: &'a ArcSwap<MmapMut>,
    _marker: PhantomData<W>,
}

#[allow(clippy::expl_impl_clone_on_copy)]
impl<K, W> Clone for DiskReadView<'_, K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Eq + Hash + AsDiskBytes + FromDiskBytes,
{
    fn clone(&self) -> Self {
        *self
    }
}

impl<K, W> Copy for DiskReadView<'_, K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Eq + Hash + AsDiskBytes + FromDiskBytes,
{
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    let _ = assert_send_sync::<DiskReadView<'static, String, String>>;
};

impl<'a, K, W> DiskReadView<'a, K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Eq + Hash + AsDiskBytes + FromDiskBytes,
{
    #[inline]
    fn node_offset(node_id: u64) -> u64 {
        SUPER_BLOCK_SIZE as u64 + (node_id * size_of::<DiskNode>() as u64)
    }

    /// Reads the `DiskNode` for `node_id` using the embedded atomic seqlock.
    ///
    /// # Errors
    /// Returns [`DbError::OutOfBoundIndexing`] if `node_id` is out of bounds.
    pub fn get_disk_node(&self, node_id: u64) -> Result<DiskNode, DbError> {
        let guard = self.node_mmap.load();
        read_disk_node_seqlock_from_mmap(&guard, Self::node_offset(node_id))
    }

    /// Reads the live node count from the memory-mapped superblock.
    ///
    /// # Errors
    /// Returns [`DbError::OutOfBoundIndexing`] if `node.bin` is smaller than the superblock.
    pub fn node_count(&self) -> Result<usize, DbError> {
        let guard = self.node_mmap.load();
        let bytes = guard.get(..SUPER_BLOCK_SIZE).ok_or(DbError::OutOfBoundIndexing {
            offset: 0,
            len: SUPER_BLOCK_SIZE as u64,
        })?;
        let raw = bytemuck::pod_read_unaligned::<SuperBlockRaw>(bytes);
        Ok(raw.node_count as usize)
    }

    /// Reads the live edge count from the memory-mapped superblock.
    ///
    /// # Errors
    /// Returns [`DbError::OutOfBoundIndexing`] if `node.bin` is smaller than the superblock.
    pub fn edge_count(&self) -> Result<usize, DbError> {
        let guard = self.node_mmap.load();
        let bytes = guard.get(..SUPER_BLOCK_SIZE).ok_or(DbError::OutOfBoundIndexing {
            offset: 0,
            len: SUPER_BLOCK_SIZE as u64,
        })?;
        let raw = bytemuck::pod_read_unaligned::<SuperBlockRaw>(bytes);
        Ok(raw.edge_count as usize)
    }

    /// Returns `true` if `key` is registered in the dictionary.
    #[must_use]
    pub fn contains_node(&self, key: &K) -> bool {
        self.dict_map.contains_key(key)
    }

    /// Returns the outgoing edge count of `key`.
    ///
    /// # Errors
    /// Returns [`GraphError::NodeNotFound`] if `key` does not exist.
    pub fn degree(&self, key: &K) -> Result<usize, GraphError> {
        let Some(&node_id) = self.dict_map.get(key) else {
            return Err(GraphError::NodeNotFound);
        };
        let dn = self.get_disk_node(node_id)?;
        Ok(dn.number_of_edges as usize)
    }

    /// Checks whether a directed edge from `source` to `target` exists by scanning
    /// `structure.bin` directly without deserializing edge weights.
    ///
    /// # Errors
    /// Returns [`GraphError::Db`] on storage read error.
    pub fn contains_edge(&self, source: &K, target: &K) -> Result<bool, GraphError> {
        let Some(&src_id) = self.dict_map.get(source) else {
            return Ok(false);
        };
        let Some(&tgt_id) = self.dict_map.get(target) else {
            return Ok(false);
        };
        let dn = self.get_disk_node(src_id)?;
        if dn.number_of_edges == 0 {
            return Ok(false);
        }
        let start = offset_to_usize(dn.list_edges_offset)?;
        let len = offset_to_usize(dn.number_of_edges * DISK_EDGE_SIZE_U64)?;
        let end = start.checked_add(len).ok_or(DbError::OutOfBoundIndexing {
            offset: dn.list_edges_offset,
            len: len as u64,
        })?;
        let guard = self.structure_mmap.load();
        let slice = guard.get(start..end).ok_or(DbError::OutOfBoundIndexing {
            offset: dn.list_edges_offset,
            len: len as u64,
        })?;
        Ok(disk_edges_iter(slice).any(|e| e.node == tgt_id))
    }

    /// Returns an iterator over all outgoing [`Edge<W>`] entries for internal `node_id`.
    ///
    /// # Errors
    /// Returns [`DbError::OutOfBoundIndexing`] if `node_id` is out of bounds.
    pub fn get_edges(&self, node_id: u64) -> Result<DiskEdgeIterator<'a, K, W>, DbError> {
        let dn = self.get_disk_node(node_id)?;
        Ok(DiskEdgeIterator::from_mmaps(
            self.structure_mmap.load_full(),
            self.weight_mmap.load_full(),
            dn.list_edges_offset,
            dn.number_of_edges,
        ))
    }

    /// Returns all outgoing edges of `key` as resolved [`EdgeView<K, W>`] records.
    ///
    /// # Errors
    /// Returns [`GraphError::NodeNotFound`] if `key` is missing, or [`GraphError::Db`] on read failure.
    pub fn get_neighbours(&self, key: &K) -> Result<Vec<EdgeView<K, W>>, GraphError> {
        let Some(&src_id) = self.dict_map.get(key) else {
            return Err(GraphError::NodeNotFound);
        };
        let dn = self.get_disk_node(src_id)?;
        if dn.number_of_edges == 0 {
            return Ok(Vec::new());
        }

        let struct_guard = self.structure_mmap.load();
        let weight_guard = self.weight_mmap.load();
        let id_guard = self.node_id_mmap.load();
        let val_guard = self.node_value_mmap.load();

        let start = offset_to_usize(dn.list_edges_offset)?;
        let len = offset_to_usize(dn.number_of_edges * DISK_EDGE_SIZE_U64)?;
        let end = start.checked_add(len).ok_or(DbError::OutOfBoundIndexing {
            offset: dn.list_edges_offset,
            len: len as u64,
        })?;
        let slice = struct_guard.get(start..end).ok_or(DbError::OutOfBoundIndexing {
            offset: dn.list_edges_offset,
            len: len as u64,
        })?;
        let mut out = Vec::with_capacity(slice.len() / size_of::<DiskEdge>());
        let node_id_size = size_of::<NodeId>() as u64;

        for de in disk_edges_iter(slice) {
            let w_start = offset_to_usize(de.weight_offset)?;
            let w_len = offset_to_usize(de.weight_len)?;
            let w_end = w_start.checked_add(w_len).ok_or(DbError::OutOfBoundIndexing {
                offset: de.weight_offset,
                len: de.weight_len,
            })?;
            let w_bytes = weight_guard.get(w_start..w_end).ok_or(DbError::OutOfBoundIndexing {
                offset: de.weight_offset,
                len: de.weight_len,
            })?;
            let weight = W::from_bytes(w_bytes);

            let nid_off = calculate_offset_from_node_id(de.node);
            let nid_start = offset_to_usize(nid_off)?;
            let nid_end = nid_start.checked_add(node_id_size as usize).ok_or(
                DbError::OutOfBoundIndexing {
                    offset: nid_off,
                    len: node_id_size,
                },
            )?;
            let nid_bytes = id_guard.get(nid_start..nid_end).ok_or(DbError::OutOfBoundIndexing {
                offset: nid_off,
                len: node_id_size,
            })?;
            let nid = NodeId::from_bytes(nid_bytes);
            if nid.data_len == u64::MAX {
                return Err(GraphError::NodeNotFound);
            }

            let k_start = offset_to_usize(nid.data_offset)?;
            let k_len = offset_to_usize(nid.data_len)?;
            let k_end = k_start.checked_add(k_len).ok_or(DbError::OutOfBoundIndexing {
                offset: nid.data_offset,
                len: nid.data_len,
            })?;
            let k_bytes = val_guard.get(k_start..k_end).ok_or(DbError::OutOfBoundIndexing {
                offset: nid.data_offset,
                len: nid.data_len,
            })?;
            let target_key = K::from_bytes(k_bytes);

            out.push(EdgeView::new(&target_key, &weight));
        }
        Ok(out)
    }

    /// Returns all incoming source node IDs for internal `node_id`.
    ///
    /// # Errors
    /// Returns [`DbError::OutOfBoundIndexing`] if `node_id` is out of bounds.
    pub fn get_reverse_edges(&self, node_id: u64) -> Result<Vec<u64>, DbError> {
        let dn = self.get_disk_node(node_id)?;
        Ok(DiskReverseEdgeIterator::<K, W>::from_mmap(
            self.reverse_mmap.load_full(),
            dn.list_reverse_edges_offset,
            dn.number_of_reverse_edges,
        )
        .collect())
    }
}

/// Persistent memory-mapped graph storage backend with WAL durability,
/// coalescing/tail-trimming segregated free-list allocators, and atomic seqlocks.
#[derive(Debug)]
pub struct DiskStorage<K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Eq + Hash + FromDiskBytes + AsDiskBytes,
{
    pub(crate) file_manager_node: FileManager,
    pub(crate) file_manager_edge_structure: FileManager,
    pub(crate) file_manager_reverse_edge: FileManager,
    pub(crate) file_manager_weight_data: FileManager,
    pub(crate) wal_manager: WalManager,
    pub(crate) hashed_nodes: DiskDictionary<K>,
    is_poisoned: AtomicBool,
    _marker: PhantomData<W>,
}

impl<K, W> DiskStorage<K, W>
where
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    K: Clone + Eq + Hash + AsDiskBytes + FromDiskBytes,
{
    /// Marks the database as poisoned. Once poisoned, write operations return `DbError::Poisoned`.
    pub fn poison(&self) {
        self.is_poisoned.store(true, Ordering::SeqCst);
    }

    /// Returns `true` if the database has been poisoned by a previous I/O error.
    pub fn is_poisoned(&self) -> bool {
        self.is_poisoned.load(Ordering::SeqCst)
    }

    fn check_poisoned(&self) -> Result<(), DbError> {
        if self.is_poisoned() {
            Err(DbError::Poisoned)
        } else {
            Ok(())
        }
    }

    /// Initializes a new [`DiskStorage`] rooted at `directory`.
    ///
    /// Opens all 6 backing files once, replays any uncheckpointed WAL transactions,
    /// spawns the WAL background writer, and initializes the superblock if newly created.
    ///
    /// # Panics
    /// Panics if creating `directory`, opening/mapping files, replaying WAL, or starting
    /// the WAL background writer fails.
    pub fn new<P: AsRef<Path>>(directory: P) -> Self {
        let dir = directory.as_ref();

        std::fs::create_dir_all(dir).expect("Failed to create the storage directory!");

        let structure_path = dir.join("structure.bin");
        let data_path = dir.join("data.bin");
        let node_path = dir.join("node.bin");
        let reverse_structure_path = dir.join("reverse_structure.bin");
        let node_id_path = dir.join("node_id.bin");
        let node_id_value_path = dir.join("node_id_data.bin");

        let (mut file_node, node_file_created) =
            FileManager::new(node_path).expect("Failed to open the file_node");
        let (mut file_structure, _) =
            FileManager::new(structure_path).expect("Failed to open the file_structure");
        let (mut file_reverse, _) =
            FileManager::new(reverse_structure_path).expect("Failed to open the file_reverse");
        let (mut file_data, _) =
            FileManager::new(data_path).expect("Failed to open the file_data");
        let (mut file_node_id, _) =
            FileManager::new(node_id_path).expect("Failed to open the node_id");
        let (mut file_node_value_id, _) =
            FileManager::new(node_id_value_path).expect("Failed to open the node_id_value");

        let mut wal_manager =
            WalManager::new(dir.to_path_buf()).expect("Failed to initialize WalManager");

        wal_manager
            .replay(
                &mut file_node,
                &mut file_structure,
                &mut file_reverse,
                &mut file_data,
                &mut file_node_id,
                &mut file_node_value_id,
            )
            .expect("Failed to replay WAL transactions on startup");

        wal_manager
            .start(WAL_BIN_MAX_FILE_SIZE)
            .expect("Failed to start WAL background thread");

        if node_file_created {
            let initial_super_block = SuperBlock::new();
            let bytes_superblock: &[u8] = &initial_super_block.convert_to_bytes();
            file_node
                .writing_bytes_to_mmap(0, SUPER_BLOCK_SIZE as u64, bytes_superblock)
                .expect("Couldnt write SuperBlock in FileNode!");
        }

        let dictionary =
            DiskDictionary::from_files(file_node_id, file_node_value_id, wal_manager.clone())
                .expect("Failed to populate DiskDictionary");

        Self {
            file_manager_node: file_node,
            file_manager_edge_structure: file_structure,
            file_manager_reverse_edge: file_reverse,
            file_manager_weight_data: file_data,
            wal_manager,
            is_poisoned: AtomicBool::new(false),
            hashed_nodes: dictionary,
            _marker: PhantomData,
        }
    }

    /// Returns a lock-free, `Send + Sync` read view over this storage engine.
    #[must_use]
    pub fn read_view(&self) -> DiskReadView<'_, K, W> {
        let (dict_map, node_id_fm, node_value_fm) = self.hashed_nodes.read_components();
        DiskReadView {
            node_mmap: self.file_manager_node.mmap_swap(),
            structure_mmap: self.file_manager_edge_structure.mmap_swap(),
            reverse_mmap: self.file_manager_reverse_edge.mmap_swap(),
            weight_mmap: self.file_manager_weight_data.mmap_swap(),
            dict_map,
            node_id_mmap: node_id_fm.mmap_swap(),
            node_value_mmap: node_value_fm.mmap_swap(),
            _marker: PhantomData,
        }
    }

    fn flush_all_files(&self) -> Result<(), DbError> {
        self.file_manager_node.flush()?;
        self.file_manager_edge_structure.flush()?;
        self.file_manager_reverse_edge.flush()?;
        self.file_manager_weight_data.flush()?;
        self.hashed_nodes.flush()?;
        Ok(())
    }

    fn commit_and_apply(&mut self, tx: &WalTransaction) -> Result<(), GraphError> {
        let rotated = self.wal_manager.commit(tx).map_err(|e| {
            self.poison();
            GraphError::Db(DbError::Io(e))
        })?;
        self.apply_wal_transaction(tx).map_err(|e| {
            self.poison();
            GraphError::Db(e)
        })?;
        if rotated || self.wal_manager.take_checkpoint_needed() {
            self.flush_all_files().map_err(|e| {
                self.poison();
                GraphError::Db(e)
            })?;
        }
        Ok(())
    }

    /// Persists the [`SuperBlock`] to the memory map or WAL transaction.
    pub fn write_superblock(
        &mut self,
        super_block: &SuperBlock,
        tx: Option<&mut WalTransaction>,
    ) -> Result<(), DbError> {
        let bytes = super_block.convert_to_bytes();
        if let Some(t) = tx {
            t.write_bytes(FileId::Node, 0, &bytes);
        } else {
            self.file_manager_node
                .writing_bytes_to_mmap(0, SUPER_BLOCK_SIZE as u64, &bytes)?;
        }
        Ok(())
    }

    /// Retrieves a snapshot of the [`SuperBlock`] from `node.bin`.
    pub fn get_super_block(&self) -> Result<SuperBlock, DbError> {
        let super_block_raw: SuperBlockRaw = self
            .file_manager_node
            .reading_bytes(0, SUPER_BLOCK_SIZE as u64, bytemuck::pod_read_unaligned)
            .inspect_err(|_| self.poison())?;
        Ok(SuperBlock::from_raw(super_block_raw))
    }

    /// Calculates the absolute byte offset of a [`DiskNode`] in `node.bin`.
    #[must_use]
    pub fn calculate_node_offset(&self, node_id: &u64) -> u64 {
        SUPER_BLOCK_SIZE as u64 + (*node_id * size_of::<DiskNode>() as u64)
    }

    /// Persists a [`DiskNode`] to its indexed position within `node.bin`.
    pub fn write_disk_node(
        &mut self,
        disk_node: &DiskNode,
        mut tx: Option<&mut WalTransaction>,
    ) -> Result<(), DbError> {
        let offset = self.calculate_node_offset(&disk_node.node_idx);
        let bytes = disk_node.convert_to_bytes();

        ensure_fm_capacity(
            &self.file_manager_node,
            FileId::Node,
            offset + bytes.len() as u64,
            tx.as_deref_mut(),
        )?;
        if let Some(t) = tx {
            t.write_bytes(FileId::Node, offset, bytes);
        } else {
            self.file_manager_node
                .write_disk_node_seqlock(offset, disk_node)?;
        }
        Ok(())
    }

    /// Loads a [`DiskNode`] at `source` using the atomic sequence lock.
    pub fn get_disk_node(&self, source: &u64) -> Result<DiskNode, DbError> {
        let offset = self.calculate_node_offset(source);
        self.file_manager_node
            .read_disk_node_seqlock(offset)
            .inspect_err(|_| self.poison())
    }

    /// Computes the byte offset of the `edge_numbers`-th edge within a forward edge block.
    #[must_use]
    pub fn calculate_edge_offset(&mut self, start_offset: &u64, edge_numbers: &u64) -> u64 {
        *start_offset + *edge_numbers * DISK_EDGE_SIZE_U64
    }

    /// Appends a [`DiskEdge`] to a node's forward edge block.
    pub fn write_disk_edge(
        &mut self,
        disk_node: &mut DiskNode,
        disk_edge: &DiskEdge,
        superblock: &mut SuperBlock,
        mut tx: Option<&mut WalTransaction>,
    ) -> Result<(), DbError> {
        if !disk_node.verify_enough_capacity() {
            resizing_disk_node(
                &mut self.file_manager_edge_structure,
                superblock,
                disk_node,
                tx.as_deref_mut(),
            )?;
        }

        let index = disk_node.number_of_edges;
        let edge_offset = disk_node.get_edge_offset() + index * DISK_EDGE_SIZE_U64;
        let disk_edge_bytes = disk_edge.convert_into_bytes();

        if let Some(ref mut t) = tx {
            t.write_bytes(FileId::Structure, edge_offset, disk_edge_bytes);
        } else {
            self.file_manager_edge_structure.writing_bytes_to_mmap(
                edge_offset,
                edge_offset + DISK_EDGE_SIZE_U64,
                disk_edge_bytes,
            )?;
        }

        disk_node.number_of_edges += 1;
        self.write_disk_node(disk_node, tx)?;
        Ok(())
    }

    /// Appends a reverse edge ID to a node's reverse edge block.
    pub fn write_reverse_edge(
        &mut self,
        disk_node: &mut DiskNode,
        source: &u64,
        super_block: &mut SuperBlock,
        mut tx: Option<&mut WalTransaction>,
    ) -> Result<(), DbError> {
        if !disk_node.verify_enough_reverse_capacity() {
            resizing_disk_node_reverse(
                &mut self.file_manager_reverse_edge,
                super_block,
                disk_node,
                tx.as_deref_mut(),
            )?;
        }

        let edge_offset =
            disk_node.list_reverse_edges_offset + disk_node.number_of_reverse_edges * U64_SIZE_U64;
        let bytes = source.to_le_bytes();

        if let Some(ref mut t) = tx {
            t.write_bytes(FileId::Reverse, edge_offset, &bytes);
        } else {
            self.file_manager_reverse_edge.writing_bytes_to_mmap(
                edge_offset,
                edge_offset + U64_SIZE_U64,
                &bytes,
            )?;
        }

        disk_node.number_of_reverse_edges += 1;
        self.write_disk_node(disk_node, tx)?;
        Ok(())
    }

    /// Allocates space in `data.bin` and writes serialized weight bytes, returning the offset.
    pub fn write_weight(
        &mut self,
        weight_data_bytes: &[u8],
        super_block: &SuperBlock,
        mut tx: Option<&mut WalTransaction>,
    ) -> Result<u64, DbError> {
        let weight_size = (weight_data_bytes.len() as u64).max(64).next_power_of_two();
        let weight_offset = allocate_memory(
            &mut self.file_manager_weight_data,
            super_block,
            tx.as_deref_mut(),
            FileId::Data,
            weight_size,
        )?;

        ensure_fm_capacity(
            &self.file_manager_weight_data,
            FileId::Data,
            weight_offset + weight_size,
            tx.as_deref_mut(),
        )?;

        if let Some(t) = tx {
            t.write_bytes(FileId::Data, weight_offset, weight_data_bytes);
        } else {
            self.file_manager_weight_data.writing_bytes_to_mmap(
                weight_offset,
                weight_offset + weight_data_bytes.len() as u64,
                weight_data_bytes,
            )?;
        }

        Ok(weight_offset)
    }

    /// Clears all forward and reverse edges from `disk_node`, deallocating all weights and blocks.
    pub fn remove_edges_from_node(
        &mut self,
        disk_node: &mut DiskNode,
        mut tx: Option<&mut WalTransaction>,
    ) -> Result<(), DbError> {
        let super_block = self.get_super_block()?;
        let mut node_changed = disk_node.list_edges_offset != u64::MAX;

        if disk_node.list_edges_offset != u64::MAX {
            if disk_node.number_of_edges > 0 {
                let start = disk_node.get_edge_offset();
                let total_bytes = offset_to_usize(disk_node.number_of_edges * DISK_EDGE_SIZE_U64)?;
                let disk_edges: Vec<DiskEdge> = read_pod_vec_with_tx(
                    &self.file_manager_edge_structure,
                    tx.as_deref(),
                    FileId::Structure,
                    start,
                    disk_node.number_of_edges,
                )?;
                for de in &disk_edges {
                    deallocate_weight(
                        &mut self.file_manager_weight_data,
                        &super_block,
                        tx.as_deref_mut(),
                        de.weight_offset,
                        de.weight_len,
                    )?;
                }

                let end = start + total_bytes as u64;
                if let Some(ref mut t) = tx {
                    t.zero_mmap(FileId::Structure, start, end);
                } else {
                    self.file_manager_edge_structure.zeroing_mmap(start, end)?;
                }
                super_block.sub_edge_counter(disk_node.number_of_edges);
            }

            {
                let mut alloc = AllocatedStruct::new(
                    &mut self.file_manager_edge_structure,
                    &super_block,
                    tx.as_deref_mut(),
                    FileId::Structure,
                );
                alloc.deallocator(&Deallocate::new(
                    disk_node.list_edges_offset,
                    disk_node.capacity,
                ))?;
            }

            disk_node.number_of_edges = 0;
            disk_node.list_edges_offset = u64::MAX;
            disk_node.capacity = DISK_NODE_INITIAL_CAPACITY;
        }

        if disk_node.list_reverse_edges_offset != u64::MAX {
            if disk_node.number_of_reverse_edges > 0 {
                let start = disk_node.list_reverse_edges_offset;
                let end = start + (disk_node.number_of_reverse_edges * U64_SIZE_U64);

                if let Some(ref mut t) = tx {
                    t.zero_mmap(FileId::Reverse, start, end);
                } else {
                    self.file_manager_reverse_edge.zeroing_mmap(start, end)?;
                }
            }

            {
                let mut alloc = AllocatedStruct::new(
                    &mut self.file_manager_reverse_edge,
                    &super_block,
                    tx.as_deref_mut(),
                    FileId::Reverse,
                );
                alloc.deallocator(&Deallocate::new(
                    disk_node.list_reverse_edges_offset,
                    disk_node.reverse_capacity,
                ))?;
            }

            disk_node.number_of_reverse_edges = 0;
            disk_node.list_reverse_edges_offset = u64::MAX;
            disk_node.reverse_capacity = DISK_NODE_INITIAL_CAPACITY;
            node_changed = true;
        }

        if node_changed {
            self.write_superblock(&super_block, tx.as_deref_mut())?;
            self.write_disk_node(disk_node, tx)?;
        }

        Ok(())
    }

    /// Removes the edge at `edge_number` via swap-remove and deallocates its weight block.
    pub fn swap_remove_disk_edge(
        &mut self,
        disk_node: &mut DiskNode,
        edge_number: &u64,
        super_block: &mut SuperBlock,
        mut tx: Option<&mut WalTransaction>,
    ) -> Result<(), DbError> {
        if disk_node.number_of_edges == 0 {
            return Ok(());
        }
        let last_index = disk_node.number_of_edges - 1;
        let base = disk_node.get_edge_offset();
        let edge_offset_removed = self.calculate_edge_offset(&base, edge_number);

        let mut removed_buf = [0u8; size_of::<DiskEdge>()];
        read_bytes_with_tx(
            &self.file_manager_edge_structure,
            tx.as_deref(),
            FileId::Structure,
            edge_offset_removed,
            &mut removed_buf,
        )?;
        let removed_edge = bytemuck::pod_read_unaligned::<DiskEdge>(&removed_buf);

        let last_edge_offset = self.calculate_edge_offset(&base, &last_index);
        if *edge_number != last_index {
            let mut last_buf = [0u8; size_of::<DiskEdge>()];
            read_bytes_with_tx(
                &self.file_manager_edge_structure,
                tx.as_deref(),
                FileId::Structure,
                last_edge_offset,
                &mut last_buf,
            )?;
            if let Some(ref mut t) = tx {
                t.write_bytes(FileId::Structure, edge_offset_removed, &last_buf);
            } else {
                self.file_manager_edge_structure.writing_bytes_to_mmap(
                    edge_offset_removed,
                    edge_offset_removed + DISK_EDGE_SIZE_U64,
                    &last_buf,
                )?;
            }
        }

        if let Some(ref mut t) = tx {
            t.zero_mmap(
                FileId::Structure,
                last_edge_offset,
                last_edge_offset + DISK_EDGE_SIZE_U64,
            );
        } else {
            self.file_manager_edge_structure
                .zeroing_mmap(last_edge_offset, last_edge_offset + DISK_EDGE_SIZE_U64)?;
        }

        deallocate_weight(
            &mut self.file_manager_weight_data,
            super_block,
            tx.as_deref_mut(),
            removed_edge.weight_offset,
            removed_edge.weight_len,
        )?;

        disk_node.number_of_edges -= 1;
        super_block.decrement_edge_counter();
        self.write_disk_node(disk_node, tx)?;
        Ok(())
    }

    /// Allocates or reuses a node ID from the free list.
    pub fn next_node_id(&self, super_block: &SuperBlock) -> Result<u64, DbError> {
        let node_id = super_block.next_free_node();
        if node_id == u64::MAX {
            super_block.increment_node_counter();
            return Ok(super_block.get_node_count() - 1);
        }

        let disk_node = self.get_disk_node(&node_id)?;
        let next_id = disk_node.get_edge_offset();
        super_block.change_header(next_id);
        super_block.increment_node_counter();

        Ok(node_id)
    }

    fn apply_node_write(&self, offset: u64, bytes: &[u8]) -> Result<(), DbError> {
        let sb_end = SUPER_BLOCK_SIZE as u64;
        let node_size = size_of::<DiskNode>() as u64;
        if offset >= sb_end
            && (offset - sb_end).is_multiple_of(node_size)
            && (bytes.len() as u64).is_multiple_of(node_size)
        {
            for (idx, chunk) in bytes.as_chunks::<{ size_of::<DiskNode>() }>().0.iter().enumerate() {
                let node = bytemuck::pod_read_unaligned::<DiskNode>(chunk);
                let chunk_off = offset + (idx as u64) * node_size;
                self.file_manager_node
                    .write_disk_node_seqlock(chunk_off, &node)?;
            }
            Ok(())
        } else {
            self.file_manager_node
                .writing_bytes_to_mmap(offset, offset + bytes.len() as u64, bytes)
        }
    }

    /// Applies a committed WAL transaction to the in-memory mappings.
    pub fn apply_wal_transaction(&mut self, tx: &WalTransaction) -> Result<(), DbError> {
        for record in &tx.records {
            match *record {
                WalRecord::Write {
                    file_id,
                    offset,
                    start_bytes,
                    len_bytes,
                } => {
                    let arena_start = offset_to_usize(start_bytes)?;
                    let arena_len = offset_to_usize(len_bytes)?;
                    let arena_end = arena_start
                        .checked_add(arena_len)
                        .ok_or(DbError::CorruptOffset { offset: start_bytes })?;
                    let bytes = tx
                        .arena_buf
                        .get(arena_start..arena_end)
                        .ok_or(DbError::OutOfBoundIndexing {
                            offset: start_bytes,
                            len: len_bytes,
                        })?;
                    match file_id {
                        FileId::Node => self.apply_node_write(offset, bytes)?,
                        FileId::Structure => self
                            .file_manager_edge_structure
                            .writing_bytes_to_mmap(offset, offset + len_bytes, bytes)?,
                        FileId::Reverse => self
                            .file_manager_reverse_edge
                            .writing_bytes_to_mmap(offset, offset + len_bytes, bytes)?,
                        FileId::Data => self
                            .file_manager_weight_data
                            .writing_bytes_to_mmap(offset, offset + len_bytes, bytes)?,
                        FileId::NodeId | FileId::NodeValue => {}
                    }
                }
                WalRecord::Zero {
                    file_id,
                    offset,
                    end,
                } => {
                    let fm = match file_id {
                        FileId::Node => &mut self.file_manager_node,
                        FileId::Structure => &mut self.file_manager_edge_structure,
                        FileId::Reverse => &mut self.file_manager_reverse_edge,
                        FileId::Data => &mut self.file_manager_weight_data,
                        FileId::NodeId | FileId::NodeValue => continue,
                    };
                    fm.zeroing_mmap(offset, end)?;
                }
                WalRecord::IncreaseFileSize { .. } => {}
            }
        }
        self.hashed_nodes.apply_wal_transaction(tx)?;
        Ok(())
    }

    /// Removes a reverse edge entry at `edge_number` via swap-remove semantics.
    pub fn swap_remove_disk_reverse_edge(
        &mut self,
        disk_node: &mut DiskNode,
        edge_number: &u64,
        mut tx: Option<&mut WalTransaction>,
    ) -> Result<(), DbError> {
        if disk_node.number_of_reverse_edges == 0 {
            return Ok(());
        }
        let last_index = disk_node.number_of_reverse_edges - 1;
        let last_start = disk_node.list_reverse_edges_offset + last_index * U64_SIZE_U64;

        if *edge_number != last_index {
            let start = disk_node.list_reverse_edges_offset + (*edge_number) * U64_SIZE_U64;
            let mut buf = [0u8; size_of::<u64>()];
            read_bytes_with_tx(
                &self.file_manager_reverse_edge,
                tx.as_deref(),
                FileId::Reverse,
                last_start,
                &mut buf,
            )?;

            if let Some(ref mut t) = tx {
                t.write_bytes(FileId::Reverse, start, &buf);
            } else {
                self.file_manager_reverse_edge.writing_bytes_to_mmap(
                    start,
                    start + U64_SIZE_U64,
                    &buf,
                )?;
            }
        }

        if let Some(ref mut t) = tx {
            t.zero_mmap(FileId::Reverse, last_start, last_start + U64_SIZE_U64);
        } else {
            self.file_manager_reverse_edge
                .zeroing_mmap(last_start, last_start + U64_SIZE_U64)?;
        }

        disk_node.number_of_reverse_edges -= 1;
        self.write_disk_node(disk_node, tx)?;
        Ok(())
    }

    // ── Shared internal batched helpers ────────────────────────────────────────

    fn append_edges_slice<T>(
        &mut self,
        items: &[T],
        get_parts: impl Fn(&T) -> (u64, u64, &W),
        super_block: &SuperBlock,
        node_cache: &mut HashMap<u64, DiskNode>,
        tx: &mut WalTransaction,
    ) -> Result<(), GraphError> {
        if items.is_empty() {
            return Ok(());
        }

        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by_key(|&i| items.get(i).map_or(0, |item| get_parts(item).0));

        let mut edge_scratch: Vec<DiskEdge> = Vec::with_capacity(64);
        for chunk in order.chunk_by(|&a, &b| {
            items.get(a).map(|x| get_parts(x).0) == items.get(b).map(|x| get_parts(x).0)
        }) {
            let Some(&first_idx) = chunk.first() else {
                continue;
            };
            let Some(first_item) = items.get(first_idx) else {
                continue;
            };
            let source = get_parts(first_item).0;

            let mut disk_node = if let Some(cached) = node_cache.get(&source) {
                *cached
            } else {
                self.get_disk_node(&source)?
            };

            let k = chunk.len() as u64;
            let needed = (disk_node.number_of_edges + k) * DISK_EDGE_SIZE_U64;
            if disk_node.list_edges_offset == u64::MAX {
                let target_cap = needed.max(DISK_NODE_INITIAL_CAPACITY).next_power_of_two();
                let off = allocate_structure_block_of_size(
                    &mut self.file_manager_edge_structure,
                    FileId::Structure,
                    super_block,
                    Some(tx),
                    target_cap,
                )?;
                disk_node.list_edges_offset = off;
                disk_node.capacity = target_cap;
            } else if needed > disk_node.capacity {
                let target_cap = needed.next_power_of_two();
                grow_disk_node_to(
                    &mut self.file_manager_edge_structure,
                    super_block,
                    &mut disk_node,
                    target_cap,
                    Some(tx),
                )?;
            }

            edge_scratch.clear();
            edge_scratch.reserve(chunk.len());
            for &idx in chunk {
                let Some(item) = items.get(idx) else {
                    continue;
                };
                let (_, target, weight) = get_parts(item);
                let (w_off, w_len) =
                    weight.with_disk_bytes(|w_bytes| -> Result<(u64, u64), DbError> {
                        let off = self.write_weight(w_bytes, super_block, Some(tx))?;
                        Ok((off, w_bytes.len() as u64))
                    })?;
                edge_scratch.push(DiskEdge::new(w_off, w_len, target));
            }

            let write_offset =
                disk_node.list_edges_offset + disk_node.number_of_edges * DISK_EDGE_SIZE_U64;
            tx.write_bytes(
                FileId::Structure,
                write_offset,
                bytemuck::cast_slice(&edge_scratch),
            );
            disk_node.number_of_edges += k;
            super_block.add_edge_counter(k);
            node_cache.insert(source, disk_node);
        }
        Ok(())
    }

    fn append_edges_grouped(
        &mut self,
        edges: &[(u64, Edge<W>)],
        super_block: &SuperBlock,
        node_cache: &mut HashMap<u64, DiskNode>,
        tx: &mut WalTransaction,
    ) -> Result<(), GraphError> {
        self.append_edges_slice(
            edges,
            |&(s, ref e)| (s, e.target, &e.weight),
            super_block,
            node_cache,
            tx,
        )
    }

    fn append_edges_from_triples(
        &mut self,
        edges: &[(u64, u64, W)],
        super_block: &SuperBlock,
        node_cache: &mut HashMap<u64, DiskNode>,
        tx: &mut WalTransaction,
    ) -> Result<(), GraphError> {
        self.append_edges_slice(
            edges,
            |&(s, t, ref w)| (s, t, w),
            super_block,
            node_cache,
            tx,
        )
    }

    fn append_reverse_grouped(
        &mut self,
        edges: &[(u64, u64, W)],
        super_block: &SuperBlock,
        node_cache: &mut HashMap<u64, DiskNode>,
        tx: &mut WalTransaction,
    ) -> Result<(), GraphError> {
        if edges.is_empty() {
            return Ok(());
        }

        let mut order: Vec<usize> = (0..edges.len()).collect();
        order.sort_by_key(|&i| edges.get(i).map_or(0, |&(_, t, _)| t));

        let mut rev_scratch: Vec<u64> = Vec::with_capacity(64);
        for chunk in order.chunk_by(|&a, &b| {
            edges.get(a).map(|x| x.1) == edges.get(b).map(|x| x.1)
        }) {
            let Some(&first_idx) = chunk.first() else {
                continue;
            };
            let Some(&(_, target, _)) = edges.get(first_idx) else {
                continue;
            };

            let mut disk_node = if let Some(cached) = node_cache.get(&target) {
                *cached
            } else {
                self.get_disk_node(&target)?
            };

            let k = chunk.len() as u64;
            let needed = (disk_node.number_of_reverse_edges + k) * U64_SIZE_U64;
            if disk_node.list_reverse_edges_offset == u64::MAX {
                let target_cap = needed.max(DISK_NODE_INITIAL_CAPACITY).next_power_of_two();
                let off = allocate_structure_block_of_size(
                    &mut self.file_manager_reverse_edge,
                    FileId::Reverse,
                    super_block,
                    Some(tx),
                    target_cap,
                )?;
                disk_node.list_reverse_edges_offset = off;
                disk_node.reverse_capacity = target_cap;
            } else if needed > disk_node.reverse_capacity {
                let target_cap = needed.next_power_of_two();
                grow_disk_node_reverse_to(
                    &mut self.file_manager_reverse_edge,
                    super_block,
                    &mut disk_node,
                    target_cap,
                    Some(tx),
                )?;
            }

            rev_scratch.clear();
            rev_scratch.reserve(chunk.len());
            for &idx in chunk {
                if let Some(&(source, _, _)) = edges.get(idx) {
                    rev_scratch.push(source);
                }
            }

            let write_offset = disk_node.list_reverse_edges_offset
                + disk_node.number_of_reverse_edges * U64_SIZE_U64;
            tx.write_bytes(
                FileId::Reverse,
                write_offset,
                bytemuck::cast_slice(&rev_scratch),
            );
            disk_node.number_of_reverse_edges += k;
            node_cache.insert(target, disk_node);
        }
        Ok(())
    }

    fn flush_node_cache(
        &self,
        node_cache: &HashMap<u64, DiskNode>,
        tx: &mut WalTransaction,
    ) -> Result<(), GraphError> {
        let mut nodes: Vec<DiskNode> = node_cache.values().copied().collect();
        nodes.sort_unstable_by_key(|n| n.node_idx);
        if nodes.is_empty() {
            return Ok(());
        }

        let Some(last) = nodes.last() else {
            return Ok(());
        };
        let max_end = self.calculate_node_offset(&last.node_idx) + size_of::<DiskNode>() as u64;
        ensure_fm_capacity(&self.file_manager_node, FileId::Node, max_end, Some(tx))?;

        let mut run_start = 0usize;
        while run_start < nodes.len() {
            let mut run_end = run_start + 1;
            while run_end < nodes.len() {
                let prev_idx = nodes.get(run_end - 1).map_or(0, |n| n.node_idx);
                let cur_idx = nodes.get(run_end).map_or(0, |n| n.node_idx);
                if cur_idx == prev_idx + 1 {
                    run_end += 1;
                } else {
                    break;
                }
            }
            if let (Some(first), Some(run)) = (nodes.get(run_start), nodes.get(run_start..run_end)) {
                let offset = self.calculate_node_offset(&first.node_idx);
                tx.write_bytes(FileId::Node, offset, bytemuck::cast_slice(run));
            }
            run_start = run_end;
        }
        Ok(())
    }

    fn load_node_snapshot(
        &self,
        source: u64,
        node_cache: &HashMap<u64, DiskNode>,
        node_mmap: Option<&MmapMut>,
    ) -> Result<DiskNode, DbError> {
        if let Some(cached) = node_cache.get(&source) {
            return Ok(*cached);
        }
        if let Some(mmap) = node_mmap {
            return read_disk_node_seqlock_from_mmap(mmap, self.calculate_node_offset(&source));
        }
        self.get_disk_node(&source)
    }

    fn remove_forward_edges_grouped(
        &mut self,
        edges: &[(u64, Edge<W>)],
        super_block: &SuperBlock,
        node_cache: &mut HashMap<u64, DiskNode>,
        tx: &mut WalTransaction,
        mut removed_rev_pairs: Option<&mut Vec<(u64, u64)>>,
    ) -> Result<(), GraphError> {
        if edges.is_empty() {
            return Ok(());
        }
        let mut sorted_edges = edges.to_vec();
        sorted_edges.sort_unstable_by_key(|a| a.0);

        let structure_dirty_on_entry = tx.has_writes(FileId::Structure);
        let node_mmap_arc = (!tx.has_writes(FileId::Node)).then(|| self.file_manager_node.mmap_snapshot());
        let struct_mmap_arc = (!structure_dirty_on_entry).then(|| self.file_manager_edge_structure.mmap_snapshot());
        let weight_mmap_arc = (!tx.has_writes(FileId::Data)).then(|| self.file_manager_weight_data.mmap_snapshot());
        let node_mmap = node_mmap_arc.as_deref();
        let struct_mmap = struct_mmap_arc.as_deref().map(|m| &m[..]);
        let weight_mmap = weight_mmap_arc.as_deref().map(|m| &m[..]);

        let mut edges_to_remove: Vec<Edge<W>> = Vec::new();
        let mut disk_edges: Vec<DiskEdge> = Vec::new();
        let mut indices_to_remove: Vec<usize> = Vec::new();
        let mut freed_weights: Vec<(u64, u64)> = Vec::new();

        for chunk in sorted_edges.chunk_by(|a, b| a.0 == b.0) {
            let Some((source, _)) = chunk.first() else {
                continue;
            };
            let source = *source;
            edges_to_remove.clear();
            edges_to_remove.extend(chunk.iter().map(|(_, e)| e.clone()));

            let mut disk_node = self.load_node_snapshot(source, node_cache, node_mmap)?;
            if disk_node.number_of_edges == 0 {
                continue;
            }

            let start_offset = disk_node.list_edges_offset;
            let total_bytes = offset_to_usize(disk_node.number_of_edges * DISK_EDGE_SIZE_U64)?;
            let read_tx = structure_dirty_on_entry.then_some(&*tx);
            read_pod_vec_into(
                &self.file_manager_edge_structure,
                struct_mmap,
                read_tx,
                FileId::Structure,
                start_offset,
                disk_node.number_of_edges,
                &mut disk_edges,
            )?;

            indices_to_remove.clear();
            for (i, disk_edge) in disk_edges.iter().enumerate() {
                if !edges_to_remove
                    .iter()
                    .any(|e| e.get_target() == disk_edge.node)
                {
                    continue;
                }
                let weight: W = read_weight_snapshot(
                    &self.file_manager_weight_data,
                    weight_mmap,
                    weight_mmap.is_none().then_some(&*tx),
                    disk_edge.weight_offset,
                    disk_edge.weight_len,
                )?;
                if let Some(pos) = edges_to_remove
                    .iter()
                    .position(|e| e.get_target() == disk_edge.node && e.get_weight() == weight)
                {
                    indices_to_remove.push(i);
                    edges_to_remove.swap_remove(pos);
                }
                if edges_to_remove.is_empty() {
                    break;
                }
            }

            if !indices_to_remove.is_empty() {
                indices_to_remove.sort_unstable_by(|a, b| b.cmp(a));
                for &idx in &indices_to_remove {
                    let removed = disk_edges.swap_remove(idx);
                    if let Some(rev_out) = removed_rev_pairs.as_deref_mut() {
                        rev_out.push((removed.node, source));
                    }
                    if removed.weight_offset != u64::MAX {
                        let block_size = removed.weight_len.max(64).next_power_of_two();
                        freed_weights.push((removed.weight_offset, block_size));
                    }
                }

                let removed_count = indices_to_remove.len() as u64;
                if !disk_edges.is_empty() {
                    tx.write_bytes(
                        FileId::Structure,
                        start_offset,
                        bytemuck::cast_slice(&disk_edges),
                    );
                }

                let zero_start = start_offset + disk_edges.len() as u64 * DISK_EDGE_SIZE_U64;
                tx.zero_mmap(FileId::Structure, zero_start, start_offset + total_bytes as u64);

                disk_node.number_of_edges -= removed_count;
                super_block.sub_edge_counter(removed_count);
                node_cache.insert(source, disk_node);
            }
        }
        deallocate_weight_batch(
            &mut self.file_manager_weight_data,
            super_block,
            Some(tx),
            &mut freed_weights,
        )?;
        Ok(())
    }

    fn remove_reverse_edges_grouped(
        &self,
        edges: &[(u64, u64)],
        node_cache: &mut HashMap<u64, DiskNode>,
        tx: &mut WalTransaction,
    ) -> Result<(), GraphError> {
        if edges.is_empty() {
            return Ok(());
        }
        let mut sorted_edges = edges.to_vec();
        sorted_edges.sort_unstable_by_key(|&(source, _)| source);

        let reverse_dirty_on_entry = tx.has_writes(FileId::Reverse);
        let node_mmap_arc = (!tx.has_writes(FileId::Node)).then(|| self.file_manager_node.mmap_snapshot());
        let rev_mmap_arc = (!reverse_dirty_on_entry).then(|| self.file_manager_reverse_edge.mmap_snapshot());
        let node_mmap = node_mmap_arc.as_deref();
        let rev_mmap = rev_mmap_arc.as_deref().map(|m| &m[..]);

        let mut origins_to_remove: Vec<u64> = Vec::new();
        let mut reverse_edges: Vec<u64> = Vec::new();
        let mut indices_to_remove: Vec<usize> = Vec::new();

        for chunk in sorted_edges.chunk_by(|a, b| a.0 == b.0) {
            let Some(&(source, _)) = chunk.first() else {
                continue;
            };
            origins_to_remove.clear();
            origins_to_remove.extend(chunk.iter().map(|&(_, o)| o));

            let mut disk_node = self.load_node_snapshot(source, node_cache, node_mmap)?;
            if disk_node.number_of_reverse_edges == 0 {
                continue;
            }

            let start_offset = disk_node.list_reverse_edges_offset;
            let total_bytes =
                offset_to_usize(disk_node.number_of_reverse_edges * U64_SIZE_U64)?;
            let read_tx = reverse_dirty_on_entry.then_some(&*tx);
            read_pod_vec_into(
                &self.file_manager_reverse_edge,
                rev_mmap,
                read_tx,
                FileId::Reverse,
                start_offset,
                disk_node.number_of_reverse_edges,
                &mut reverse_edges,
            )?;

            indices_to_remove.clear();
            for (i, current_origin) in reverse_edges.iter().enumerate() {
                if let Some(pos) = origins_to_remove.iter().position(|r| r == current_origin) {
                    indices_to_remove.push(i);
                    origins_to_remove.swap_remove(pos);
                }
                if origins_to_remove.is_empty() {
                    break;
                }
            }

            if !indices_to_remove.is_empty() {
                indices_to_remove.sort_unstable_by(|a, b| b.cmp(a));
                for &idx in &indices_to_remove {
                    reverse_edges.swap_remove(idx);
                }

                let removed_count = indices_to_remove.len() as u64;
                if !reverse_edges.is_empty() {
                    tx.write_bytes(
                        FileId::Reverse,
                        start_offset,
                        bytemuck::cast_slice(&reverse_edges),
                    );
                }

                let zero_start = start_offset + reverse_edges.len() as u64 * U64_SIZE_U64;
                tx.zero_mmap(FileId::Reverse, zero_start, start_offset + total_bytes as u64);

                disk_node.number_of_reverse_edges -= removed_count;
                node_cache.insert(source, disk_node);
            }
        }
        Ok(())
    }

    fn strip_edges_to_target(
        &mut self,
        src: u64,
        target: u64,
        super_block: &SuperBlock,
        node_cache: &mut HashMap<u64, DiskNode>,
        tx: &mut WalTransaction,
    ) -> Result<(), GraphError> {
        let mut src_node = if let Some(cached) = node_cache.get(&src) {
            *cached
        } else {
            self.get_disk_node(&src)?
        };
        if src_node.number_of_edges == 0 {
            return Ok(());
        }

        let start = src_node.list_edges_offset;
        let old_len = offset_to_usize(src_node.number_of_edges * DISK_EDGE_SIZE_U64)?;
        let mut disk_edges: Vec<DiskEdge> = read_pod_vec_with_tx(
            &self.file_manager_edge_structure,
            Some(tx),
            FileId::Structure,
            start,
            src_node.number_of_edges,
        )?;

        let mut i = 0usize;
        let mut removed = 0u64;
        while let Some(de) = disk_edges.get(i).copied() {
            if de.node == target {
                disk_edges.swap_remove(i);
                deallocate_weight(
                    &mut self.file_manager_weight_data,
                    super_block,
                    Some(tx),
                    de.weight_offset,
                    de.weight_len,
                )?;
                removed += 1;
            } else {
                i += 1;
            }
        }

        if removed > 0 {
            if !disk_edges.is_empty() {
                tx.write_bytes(FileId::Structure, start, bytemuck::cast_slice(&disk_edges));
            }
            let zero_start = start + disk_edges.len() as u64 * DISK_EDGE_SIZE_U64;
            tx.zero_mmap(FileId::Structure, zero_start, start + old_len as u64);
            src_node.number_of_edges -= removed;
            super_block.sub_edge_counter(removed);
            node_cache.insert(src, src_node);
        }
        Ok(())
    }

    fn strip_reverse_entries_for_origin(
        &self,
        node: u64,
        origin: u64,
        node_cache: &mut HashMap<u64, DiskNode>,
        tx: &mut WalTransaction,
    ) -> Result<(), GraphError> {
        let mut dn = if let Some(cached) = node_cache.get(&node) {
            *cached
        } else {
            self.get_disk_node(&node)?
        };
        if dn.number_of_reverse_edges == 0 {
            return Ok(());
        }

        let start = dn.list_reverse_edges_offset;
        let old_len = offset_to_usize(dn.number_of_reverse_edges * U64_SIZE_U64)?;
        let mut rev: Vec<u64> = read_pod_vec_with_tx(
            &self.file_manager_reverse_edge,
            Some(tx),
            FileId::Reverse,
            start,
            dn.number_of_reverse_edges,
        )?;

        let mut i = 0usize;
        let mut removed = 0u64;
        while let Some(&entry) = rev.get(i) {
            if entry == origin {
                rev.swap_remove(i);
                removed += 1;
            } else {
                i += 1;
            }
        }

        if removed > 0 {
            if !rev.is_empty() {
                tx.write_bytes(FileId::Reverse, start, bytemuck::cast_slice(&rev));
            }
            let zero_start = start + rev.len() as u64 * U64_SIZE_U64;
            tx.zero_mmap(FileId::Reverse, zero_start, start + old_len as u64);
            dn.number_of_reverse_edges -= removed;
            node_cache.insert(node, dn);
        }
        Ok(())
    }

    fn cleanup_incoming_for_removal(
        &mut self,
        target_node: &DiskNode,
        node_id: u64,
        super_block: &SuperBlock,
        dirty_nodes: &mut HashMap<u64, DiskNode>,
        tx: &mut WalTransaction,
    ) -> Result<(), GraphError> {
        if target_node.list_reverse_edges_offset == u64::MAX {
            return Ok(());
        }
        if target_node.number_of_reverse_edges > 0 {
            let rev_start = target_node.list_reverse_edges_offset;
            let rev_bytes_len =
                offset_to_usize(target_node.number_of_reverse_edges * U64_SIZE_U64)?;
            let mut unique_sources: Vec<u64> = read_pod_vec_with_tx(
                &self.file_manager_reverse_edge,
                Some(tx),
                FileId::Reverse,
                rev_start,
                target_node.number_of_reverse_edges,
            )?;
            unique_sources.sort_unstable();
            unique_sources.dedup();

            tx.zero_mmap(FileId::Reverse, rev_start, rev_start + rev_bytes_len as u64);

            for src in unique_sources {
                if src != node_id {
                    self.strip_edges_to_target(
                        src,
                        node_id,
                        super_block,
                        dirty_nodes,
                        tx,
                    )?;
                }
            }
        }

        let mut rev_alloc = AllocatedStruct::new(
            &mut self.file_manager_reverse_edge,
            super_block,
            Some(tx),
            FileId::Reverse,
        );
        rev_alloc.deallocator(&Deallocate::new(
            target_node.list_reverse_edges_offset,
            target_node.reverse_capacity,
        ))?;
        Ok(())
    }

    fn cleanup_outgoing_for_removal(
        &mut self,
        target_node: &DiskNode,
        node_id: u64,
        is_directed: bool,
        super_block: &SuperBlock,
        dirty_nodes: &mut HashMap<u64, DiskNode>,
        tx: &mut WalTransaction,
    ) -> Result<(), GraphError> {
        if target_node.list_edges_offset == u64::MAX {
            return Ok(());
        }
        if target_node.number_of_edges > 0 {
            let fwd_start = target_node.list_edges_offset;
            let fwd_bytes_len =
                offset_to_usize(target_node.number_of_edges * DISK_EDGE_SIZE_U64)?;
            let outgoing_edges: Vec<DiskEdge> = read_pod_vec_with_tx(
                &self.file_manager_edge_structure,
                Some(tx),
                FileId::Structure,
                fwd_start,
                target_node.number_of_edges,
            )?;

            let mut unique_targets: Vec<u64> = outgoing_edges
                .iter()
                .map(|e| e.node)
                .filter(|&t| t != node_id)
                .collect();
            unique_targets.sort_unstable();
            unique_targets.dedup();

            for de in &outgoing_edges {
                deallocate_weight(
                    &mut self.file_manager_weight_data,
                    super_block,
                    Some(tx),
                    de.weight_offset,
                    de.weight_len,
                )?;
            }

            tx.zero_mmap(
                FileId::Structure,
                fwd_start,
                fwd_start + fwd_bytes_len as u64,
            );
            super_block.sub_edge_counter(target_node.number_of_edges);

            for nbr in unique_targets {
                if is_directed {
                    self.strip_reverse_entries_for_origin(
                        nbr,
                        node_id,
                        dirty_nodes,
                        tx,
                    )?;
                } else {
                    self.strip_edges_to_target(
                        nbr,
                        node_id,
                        super_block,
                        dirty_nodes,
                        tx,
                    )?;
                }
            }
        }

        let mut fwd_alloc = AllocatedStruct::new(
            &mut self.file_manager_edge_structure,
            super_block,
            Some(tx),
            FileId::Structure,
        );
        fwd_alloc.deallocator(&Deallocate::new(
            target_node.list_edges_offset,
            target_node.capacity,
        ))?;
        Ok(())
    }

    fn stage_add_node(&mut self, tx: &mut WalTransaction) -> Result<u64, GraphError> {
        let superblock = self.get_super_block()?;
        let new_node_id = self.next_node_id(&superblock)?;
        let disk_node = DiskNode::new(new_node_id, u64::MAX, u64::MAX);

        self.write_disk_node(&disk_node, Some(tx))
            .map_err(|e| {
                self.poison();
                GraphError::Db(e)
            })?;
        self.write_superblock(&superblock, Some(tx))?;
        Ok(new_node_id)
    }

    fn stage_bulk_add_nodes(
        &mut self,
        count: usize,
        tx: &mut WalTransaction,
    ) -> Result<Vec<u64>, GraphError> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let super_block = self.get_super_block()?;

        let mut new_ids: Vec<u64> = Vec::with_capacity(count);
        let mut run_start_id: Option<u64> = None;
        let mut run_nodes: Vec<DiskNode> = Vec::with_capacity(count.min(4096));
        let mut max_id = 0u64;

        for _ in 0..count {
            let id = self.next_node_id(&super_block)?;
            max_id = max_id.max(id);
            new_ids.push(id);
            let disk_node = DiskNode::new(id, u64::MAX, u64::MAX);

            match run_start_id {
                Some(start_id) if id == start_id + run_nodes.len() as u64 => {
                    run_nodes.push(disk_node);
                }
                Some(start_id) => {
                    let end_off =
                        self.calculate_node_offset(&start_id) + (run_nodes.len() as u64) * 64;
                    ensure_fm_capacity(&self.file_manager_node, FileId::Node, end_off, Some(tx))?;
                    tx.write_bytes(
                        FileId::Node,
                        self.calculate_node_offset(&start_id),
                        bytemuck::cast_slice(&run_nodes),
                    );
                    run_nodes.clear();
                    run_start_id = Some(id);
                    run_nodes.push(disk_node);
                }
                None => {
                    run_start_id = Some(id);
                    run_nodes.push(disk_node);
                }
            }
        }

        if let Some(start_id) = run_start_id
            && !run_nodes.is_empty()
        {
            let required_end = self.calculate_node_offset(&max_id) + size_of::<DiskNode>() as u64;
            ensure_fm_capacity(
                &self.file_manager_node,
                FileId::Node,
                required_end,
                Some(tx),
            )?;
            tx.write_bytes(
                FileId::Node,
                self.calculate_node_offset(&start_id),
                bytemuck::cast_slice(&run_nodes),
            );
        }

        self.write_superblock(&super_block, Some(tx))?;
        Ok(new_ids)
    }

    fn stage_remove_node_atomic(
        &mut self,
        node_id: u64,
        is_directed: bool,
        tx: &mut WalTransaction,
    ) -> Result<bool, GraphError> {
        let super_block = self.get_super_block()?;
        let target_node = self.get_disk_node(&node_id)?;
        if target_node.node_idx == u64::MAX {
            return Ok(false);
        }
        let mut dirty_nodes: HashMap<u64, DiskNode> = HashMap::new();

        if is_directed {
            self.cleanup_incoming_for_removal(
                &target_node,
                node_id,
                &super_block,
                &mut dirty_nodes,
                tx,
            )?;
        }
        self.cleanup_outgoing_for_removal(
            &target_node,
            node_id,
            is_directed,
            &super_block,
            &mut dirty_nodes,
            tx,
        )?;

        // Flush all updated neighbor DiskNodes + push freed node_id to free list
        self.flush_node_cache(&dirty_nodes, tx)?;

        let head = super_block.next_free_node();
        let freed_slot = DiskNode::new(u64::MAX, head, u64::MAX);
        let node_off = self.calculate_node_offset(&node_id);
        tx.write_bytes(FileId::Node, node_off, freed_slot.convert_to_bytes());
        super_block.change_header(node_id);
        super_block.decrement_node_counter();

        self.write_superblock(&super_block, Some(tx))?;
        Ok(true)
    }
}

impl<K, W> StorageBackend<K, W> for DiskStorage<K, W>
where
    K: Clone + Eq + Hash + FromDiskBytes + AsDiskBytes,
    W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
{
    type Error = GraphError;
    type EdgeIter<'a> = DiskEdgeIterator<'a, K, W> where Self: 'a, W: 'a;

    fn add_node(&mut self) -> Result<u64, GraphError> {
        self.check_poisoned()?;
        let mut tx = WalTransaction::new();
        let new_node_id = self.stage_add_node(&mut tx)?;
        self.commit_and_apply(&tx)?;
        Ok(new_node_id)
    }

    fn bulk_add_node(&mut self, number_of_nodes: &u64) -> Result<Vec<u64>, GraphError> {
        self.check_poisoned()?;
        let count = offset_to_usize(*number_of_nodes)?;
        if count == 0 {
            return Ok(Vec::new());
        }

        let mut tx = WalTransaction::new();
        let new_ids = self.stage_bulk_add_nodes(count, &mut tx)?;
        self.commit_and_apply(&tx)?;
        Ok(new_ids)
    }

    fn add_edge_to_node(&mut self, node: &u64, edge: &Edge<W>) -> Result<(), GraphError> {
        self.check_poisoned()?;
        let mut tx = WalTransaction::new();
        let mut disk_node = self.get_disk_node(node)?;
        let mut super_block = self.get_super_block()?;

        if check_node_allocated(&disk_node, FileId::Structure).map_err(|e| {
            self.poison();
            GraphError::from(e)
        })? {
            allocated_disk_node(
                &mut disk_node,
                &mut self.file_manager_edge_structure,
                FileId::Structure,
                &super_block,
                &mut tx,
            )
            .map_err(|e| {
                self.poison();
                GraphError::from(e)
            })?;
        }

        let (weight_offset, weight_len) = edge
            .weight
            .with_disk_bytes(|w_bytes| -> Result<(u64, u64), DbError> {
                let off = self.write_weight(w_bytes, &super_block, Some(&mut tx))?;
                Ok((off, w_bytes.len() as u64))
            })
            .map_err(|e| {
                self.poison();
                GraphError::Db(e)
            })?;

        let disk_edge = DiskEdge::new(weight_offset, weight_len, edge.get_target());
        self.write_disk_edge(&mut disk_node, &disk_edge, &mut super_block, Some(&mut tx))
            .map_err(|e| {
                self.poison();
                GraphError::Db(e)
            })?;

        super_block.increment_edge_counter();
        self.write_superblock(&super_block, Some(&mut tx))?;

        self.commit_and_apply(&tx)?;
        Ok(())
    }

    fn bulk_add_edge_to_node(&mut self, edges: &[(u64, Edge<W>)]) -> Result<(), GraphError> {
        self.check_poisoned()?;
        if edges.is_empty() {
            return Ok(());
        }
        let mut tx = WalTransaction::new();
        let super_block = self.get_super_block()?;
        let mut node_cache = HashMap::new();

        if let Err(e) = self.append_edges_grouped(edges, &super_block, &mut node_cache, &mut tx) {
            self.poison();
            return Err(e);
        }
        self.flush_node_cache(&node_cache, &mut tx)?;

        if !tx.records.is_empty() {
            self.write_superblock(&super_block, Some(&mut tx))?;
            self.commit_and_apply(&tx)?;
        }
        Ok(())
    }

    fn node_len(&self, node: &u64) -> Result<usize, GraphError> {
        let disk_node = self.get_disk_node(node)?;
        Ok(disk_node.get_number_of_edges() as usize)
    }

    fn get_edges<'a>(&'a self, node: &u64) -> Self::EdgeIter<'a>
    where
        W: 'a,
        K: 'a,
    {
        let disk_node = self
            .get_disk_node(node)
            .expect("node index out of bounds in get_edges");
        DiskEdgeIterator::new(
            self,
            &disk_node.get_edge_offset(),
            &disk_node.get_number_of_edges(),
        )
    }

    fn remove_edge(&mut self, source: &u64, edge: &Edge<W>) -> Result<Edge<W>, GraphError> {
        self.remove_edge_by_property(source, edge, |cand, expected| {
            cand.get_target() == expected.get_target() && cand.get_weight() == expected.get_weight()
        })
    }

    fn bulk_remove_edge(&mut self, edges: &[(u64, Edge<W>)]) -> Result<(), GraphError> {
        self.check_poisoned()?;
        if edges.is_empty() {
            return Ok(());
        }
        let super_block = self.get_super_block()?;
        let mut tx = WalTransaction::new();
        let mut node_cache = HashMap::new();

        if let Err(e) = self.remove_forward_edges_grouped(
            edges,
            &super_block,
            &mut node_cache,
            &mut tx,
            None,
        ) {
            self.poison();
            return Err(e);
        }
        self.flush_node_cache(&node_cache, &mut tx)?;
        if !tx.records.is_empty() {
            self.write_superblock(&super_block, Some(&mut tx))?;
            self.commit_and_apply(&tx)?;
        }
        Ok(())
    }

    fn remove_edge_by_property<F>(
        &mut self,
        source: &u64,
        edge: &Edge<W>,
        func: F,
    ) -> Result<Edge<W>, GraphError>
    where
        F: Fn(&Edge<W>, &Edge<W>) -> bool,
    {
        self.check_poisoned()?;
        let edges = self.get_edges(source);
        let mut super_block = self.get_super_block()?;

        if let Some((idk, found_edge)) = edges.enumerate().find(|(_, e)| func(e, edge)) {
            let mut disk_node = self.get_disk_node(source)?;
            let mut tx = WalTransaction::new();
            self.swap_remove_disk_edge(
                &mut disk_node,
                &(idk as u64),
                &mut super_block,
                Some(&mut tx),
            )
            .map_err(|e| {
                self.poison();
                GraphError::from(e)
            })?;
            self.write_superblock(&super_block, Some(&mut tx))?;
            self.commit_and_apply(&tx)?;
            return Ok(found_edge);
        }
        Err(GraphError::EdgeDoesntExist)
    }

    fn contains_edge(&self, source: &u64, target: &u64) -> Result<Edge<W>, GraphError> {
        let disk_node = self.get_disk_node(source)?;
        if disk_node.number_of_edges == 0 {
            return Err(GraphError::EdgeDoesntExist);
        }
        let start = offset_to_usize(disk_node.list_edges_offset)?;
        let len = offset_to_usize(disk_node.number_of_edges * DISK_EDGE_SIZE_U64)?;
        let end = start.checked_add(len).ok_or(DbError::OutOfBoundIndexing {
            offset: disk_node.list_edges_offset,
            len: len as u64,
        })?;
        let guard = self.file_manager_edge_structure.mmap_snapshot();
        let slice = guard.get(start..end).ok_or(DbError::OutOfBoundIndexing {
            offset: disk_node.list_edges_offset,
            len: len as u64,
        })?;
        for de in disk_edges_iter(slice) {
            if de.node == *target {
                let weight: W = self.file_manager_weight_data.reading_bytes(
                    de.weight_offset,
                    de.weight_offset + de.weight_len,
                    W::from_bytes,
                )?;
                return Ok(Edge::new(de.node, &weight));
            }
        }
        Err(GraphError::EdgeDoesntExist)
    }

    fn node_count(&self) -> Result<usize, GraphError> {
        Ok(self.get_super_block()?.get_node_count() as usize)
    }

    fn edge_count(&self) -> Result<usize, GraphError> {
        Ok(self.get_super_block()?.get_edge_count() as usize)
    }

    fn increment_node_counter(&mut self) -> Result<(), GraphError> {
        self.check_poisoned()?;
        let mut tx = WalTransaction::new();
        let super_block = self.get_super_block()?;
        super_block.increment_node_counter();
        self.write_superblock(&super_block, Some(&mut tx))?;
        self.commit_and_apply(&tx)?;
        Ok(())
    }

    fn clear_node_edges(&mut self, node: &u64) -> Result<(), GraphError> {
        self.check_poisoned()?;
        let mut tx = WalTransaction::new();
        let mut disk_node = self.get_disk_node(node)?;
        self.remove_edges_from_node(&mut disk_node, Some(&mut tx))
            .map_err(|e| {
                self.poison();
                GraphError::Db(e)
            })?;
        self.commit_and_apply(&tx)?;
        Ok(())
    }

    fn remove_edge_by_target(&mut self, source: &u64, target: &u64) -> Result<(), GraphError> {
        self.check_poisoned()?;
        let mut disk_node = self.get_disk_node(source)?;
        let mut super_block = self.get_super_block()?;

        for edge_number in 0..disk_node.get_number_of_edges() {
            let edge_offset =
                self.calculate_edge_offset(&disk_node.get_edge_offset(), &edge_number);

            let disk_edge: DiskEdge = self
                .file_manager_edge_structure
                .reading_bytes(edge_offset, edge_offset + DISK_EDGE_SIZE_U64, |b| {
                    bytemuck::pod_read_unaligned(b)
                })
                .map_err(|e| {
                    self.poison();
                    GraphError::Db(e)
                })?;

            if disk_edge.node == *target {
                let mut tx = WalTransaction::new();
                self.swap_remove_disk_edge(
                    &mut disk_node,
                    &edge_number,
                    &mut super_block,
                    Some(&mut tx),
                )
                .map_err(|e| {
                    self.poison();
                    GraphError::Db(e)
                })?;
                self.write_superblock(&super_block, Some(&mut tx))?;
                self.commit_and_apply(&tx)?;
                return Ok(());
            }
        }
        Ok(())
    }

    fn add_reverse_edge(&mut self, source: &u64, origin: &u64) -> Result<(), GraphError> {
        self.check_poisoned()?;
        let mut tx = WalTransaction::new();
        let mut disk_node = self.get_disk_node(source)?;
        let mut superblock = self.get_super_block()?;

        if check_node_allocated(&disk_node, FileId::Reverse).map_err(|e| {
            self.poison();
            GraphError::from(e)
        })? {
            allocated_disk_node(
                &mut disk_node,
                &mut self.file_manager_reverse_edge,
                FileId::Reverse,
                &superblock,
                &mut tx,
            )
            .map_err(|e| {
                self.poison();
                GraphError::from(e)
            })?;
        }

        self.write_reverse_edge(&mut disk_node, origin, &mut superblock, Some(&mut tx))
            .map_err(|e| {
                self.poison();
                GraphError::Db(e)
            })?;
        self.write_superblock(&superblock, Some(&mut tx))?;

        self.commit_and_apply(&tx)?;
        Ok(())
    }

    fn bulk_add_reverse_edge(&mut self, edges: &[(u64, u64, W)]) -> Result<(), GraphError> {
        self.check_poisoned()?;
        if edges.is_empty() {
            return Ok(());
        }
        let mut tx = WalTransaction::new();
        let super_block = self.get_super_block()?;
        let mut node_cache = HashMap::new();

        if let Err(e) = self.append_reverse_grouped(edges, &super_block, &mut node_cache, &mut tx)
        {
            self.poison();
            return Err(e);
        }
        self.flush_node_cache(&node_cache, &mut tx)?;
        self.write_superblock(&super_block, Some(&mut tx))?;
        self.commit_and_apply(&tx)?;
        Ok(())
    }

    fn get_reverse_edges(&self, node: &u64) -> Result<Vec<u64>, GraphError> {
        let disk_node = self.get_disk_node(node)?;
        Ok(DiskReverseEdgeIterator::new(
            self,
            &disk_node.list_reverse_edges_offset,
            &disk_node.number_of_reverse_edges,
        )
        .collect())
    }

    fn clear_reverse_edges(&mut self, node: &u64) -> Result<(), GraphError> {
        self.check_poisoned()?;
        let mut disk_node = self.get_disk_node(node)?;
        if disk_node.list_reverse_edges_offset == u64::MAX {
            return Ok(());
        }

        let mut tx = WalTransaction::new();
        let super_block = self.get_super_block()?;
        if disk_node.number_of_reverse_edges > 0 {
            let start = disk_node.list_reverse_edges_offset;
            let end = start + U64_SIZE_U64 * disk_node.number_of_reverse_edges;
            tx.zero_mmap(FileId::Reverse, start, end);
        }

        {
            let mut alloc = AllocatedStruct::new(
                &mut self.file_manager_reverse_edge,
                &super_block,
                Some(&mut tx),
                FileId::Reverse,
            );
            alloc.deallocator(&Deallocate::new(
                disk_node.list_reverse_edges_offset,
                disk_node.reverse_capacity,
            ))?;
        }

        disk_node.number_of_reverse_edges = 0;
        disk_node.list_reverse_edges_offset = u64::MAX;
        disk_node.reverse_capacity = DISK_NODE_INITIAL_CAPACITY;

        self.write_superblock(&super_block, Some(&mut tx))?;
        self.write_disk_node(&disk_node, Some(&mut tx))
            .map_err(|e| {
                self.poison();
                GraphError::Db(e)
            })?;
        self.commit_and_apply(&tx)?;
        Ok(())
    }

    fn remove_reverse_edge(&mut self, source: &u64, origin: &u64) -> Result<(), GraphError> {
        self.check_poisoned()?;
        let mut disk_node = self.get_disk_node(source)?;

        if check_node_allocated(&disk_node, FileId::Reverse).map_err(|e| {
            self.poison();
            GraphError::from(e)
        })? {
            return Ok(());
        }
        for i in 0..disk_node.number_of_reverse_edges {
            let edge_offset = disk_node.list_reverse_edges_offset + i * U64_SIZE_U64;
            let current_origin = self
                .file_manager_reverse_edge
                .reading_bytes(edge_offset, edge_offset + U64_SIZE_U64, u64::from_bytes)
                .map_err(|e| {
                    self.poison();
                    GraphError::Db(e)
                })?;

            if current_origin == *origin {
                let mut tx = WalTransaction::new();
                self.swap_remove_disk_reverse_edge(&mut disk_node, &i, Some(&mut tx))
                    .map_err(|e| {
                        self.poison();
                        GraphError::Db(e)
                    })?;
                self.commit_and_apply(&tx)?;
                return Ok(());
            }
        }
        Ok(())
    }

    fn bulk_remove_reverse_edge(&mut self, edges: &[(u64, u64)]) -> Result<(), GraphError> {
        self.check_poisoned()?;
        if edges.is_empty() {
            return Ok(());
        }
        let mut tx = WalTransaction::new();
        let mut node_cache = HashMap::new();

        if let Err(e) = self.remove_reverse_edges_grouped(edges, &mut node_cache, &mut tx) {
            self.poison();
            return Err(e);
        }
        self.flush_node_cache(&node_cache, &mut tx)?;
        if !tx.records.is_empty() {
            self.commit_and_apply(&tx)?;
        }
        Ok(())
    }

    fn free_node_id(&mut self, node_id: &u64) -> Result<(), GraphError> {
        self.check_poisoned()?;
        let mut tx = WalTransaction::new();
        let super_block = self.get_super_block()?;
        let head = super_block.next_free_node();

        let disk_node = DiskNode::new(u64::MAX, head, u64::MAX);
        let offset = self.calculate_node_offset(node_id);
        tx.write_bytes(FileId::Node, offset, disk_node.convert_to_bytes());

        super_block.change_header(*node_id);
        super_block.decrement_node_counter();
        self.write_superblock(&super_block, Some(&mut tx))?;

        self.commit_and_apply(&tx)?;
        Ok(())
    }

    fn hashed_nodes_contains_key(&self, key: &K) -> Result<bool, GraphError> {
        Ok(self.hashed_nodes.contains_key(key))
    }

    fn hashed_nodes_insert(&mut self, key: K, node_id: u64) -> Result<(), GraphError> {
        self.check_poisoned()?;
        self.hashed_nodes
            .insert(key, node_id)
            .inspect_err(|_| self.poison())
            .map_err(GraphError::Db)?;
        if self.wal_manager.take_checkpoint_needed() {
            self.flush_all_files()
                .inspect_err(|_| self.poison())
                .map_err(GraphError::Db)?;
        }
        Ok(())
    }

    fn hashed_nodes_get(&self, key: &K) -> Result<Option<u64>, GraphError> {
        Ok(self.hashed_nodes.get(key))
    }

    fn hashed_nodes_remove(&mut self, key: &K) -> Result<Option<u64>, Self::Error> {
        self.check_poisoned()?;
        let removed = self
            .hashed_nodes
            .remove(key)
            .inspect_err(|_| self.poison())
            .map_err(GraphError::Db)?;
        if self.wal_manager.take_checkpoint_needed() {
            self.flush_all_files()
                .inspect_err(|_| self.poison())
                .map_err(GraphError::Db)?;
        }
        Ok(removed)
    }

    fn reverse_hashing_get_node_data(&self, id: u64) -> Result<Option<K>, Self::Error> {
        self.hashed_nodes
            .reverse_node_data(id)
            .map_err(GraphError::Db)
    }

    fn hashed_nodes_bulk_insert(&mut self, nodes: &[(K, u64)]) -> Result<(), GraphError> {
        self.check_poisoned()?;
        self.hashed_nodes
            .bulk_insert(nodes)
            .inspect_err(|_| self.poison())
            .map_err(GraphError::Db)?;
        if self.wal_manager.take_checkpoint_needed() {
            self.flush_all_files()
                .inspect_err(|_| self.poison())
                .map_err(GraphError::Db)?;
        }
        Ok(())
    }

    // ── Atomic 1-WAL-Transaction Overrides ────────────────────────────────────

    fn add_directed_edge(&mut self, source: &u64, edge: &Edge<W>) -> Result<(), GraphError> {
        self.check_poisoned()?;
        let mut tx = WalTransaction::new();
        let super_block = self.get_super_block()?;
        let mut node_cache = HashMap::new();

        let single = [(*source, edge.get_target(), edge.weight.clone())];
        if let Err(e) =
            self.append_edges_from_triples(&single, &super_block, &mut node_cache, &mut tx)
        {
            self.poison();
            return Err(e);
        }
        if let Err(e) =
            self.append_reverse_grouped(&single, &super_block, &mut node_cache, &mut tx)
        {
            self.poison();
            return Err(e);
        }

        self.flush_node_cache(&node_cache, &mut tx)?;
        self.write_superblock(&super_block, Some(&mut tx))?;
        self.commit_and_apply(&tx)?;
        Ok(())
    }

    fn bulk_add_directed_edges(&mut self, edges: &[(u64, u64, W)]) -> Result<(), GraphError> {
        self.check_poisoned()?;
        if edges.is_empty() {
            return Ok(());
        }
        let mut tx = WalTransaction::new();
        let super_block = self.get_super_block()?;
        let mut node_cache = HashMap::new();

        if let Err(e) =
            self.append_edges_from_triples(edges, &super_block, &mut node_cache, &mut tx)
        {
            self.poison();
            return Err(e);
        }
        if let Err(e) = self.append_reverse_grouped(edges, &super_block, &mut node_cache, &mut tx)
        {
            self.poison();
            return Err(e);
        }

        self.flush_node_cache(&node_cache, &mut tx)?;
        self.write_superblock(&super_block, Some(&mut tx))?;
        self.commit_and_apply(&tx)?;
        Ok(())
    }

    fn remove_directed_edge_by_property<F>(
        &mut self,
        source: &u64,
        edge: &Edge<W>,
        func: F,
    ) -> Result<Edge<W>, GraphError>
    where
        F: Fn(&Edge<W>, &Edge<W>) -> bool,
    {
        self.check_poisoned()?;
        let Some((idx, found_edge)) = self
            .get_edges(source)
            .enumerate()
            .find(|(_, e)| func(e, edge))
        else {
            return Err(GraphError::EdgeDoesntExist);
        };

        let mut src_node = self.get_disk_node(source)?;
        let target = found_edge.get_target();
        let rev_idx_opt = self
            .get_reverse_edges(&target)?
            .iter()
            .position(|&o| o == *source);

        let mut tx = WalTransaction::new();
        let mut super_block = self.get_super_block()?;

        self.swap_remove_disk_edge(
            &mut src_node,
            &(idx as u64),
            &mut super_block,
            Some(&mut tx),
        )
        .map_err(|e| {
            self.poison();
            GraphError::from(e)
        })?;

        if let Some(rev_pos) = rev_idx_opt {
            if *source == target {
                self.swap_remove_disk_reverse_edge(
                    &mut src_node,
                    &(rev_pos as u64),
                    Some(&mut tx),
                )
                .map_err(|e| {
                    self.poison();
                    GraphError::from(e)
                })?;
            } else {
                let mut tgt_node = self.get_disk_node(&target)?;
                self.swap_remove_disk_reverse_edge(
                    &mut tgt_node,
                    &(rev_pos as u64),
                    Some(&mut tx),
                )
                .map_err(|e| {
                    self.poison();
                    GraphError::from(e)
                })?;
            }
        }

        self.write_superblock(&super_block, Some(&mut tx))?;
        self.commit_and_apply(&tx)?;
        Ok(found_edge)
    }

    fn bulk_remove_directed_edges(&mut self, edges: &[(u64, u64, W)]) -> Result<(), GraphError> {
        self.check_poisoned()?;
        if edges.is_empty() {
            return Ok(());
        }
        let mut forward = Vec::with_capacity(edges.len());
        for (source, target, weight) in edges {
            forward.push((*source, Edge::new(*target, weight)));
        }

        let super_block = self.get_super_block()?;
        let mut tx = WalTransaction::new();
        let mut node_cache = HashMap::new();
        let mut removed_rev_pairs = Vec::with_capacity(edges.len());

        if let Err(e) = self.remove_forward_edges_grouped(
            &forward,
            &super_block,
            &mut node_cache,
            &mut tx,
            Some(&mut removed_rev_pairs),
        ) {
            self.poison();
            return Err(e);
        }
        if let Err(e) =
            self.remove_reverse_edges_grouped(&removed_rev_pairs, &mut node_cache, &mut tx)
        {
            self.poison();
            return Err(e);
        }

        self.flush_node_cache(&node_cache, &mut tx)?;
        if !tx.records.is_empty() {
            self.write_superblock(&super_block, Some(&mut tx))?;
            self.commit_and_apply(&tx)?;
        }
        Ok(())
    }

    fn add_undirected_edge(
        &mut self,
        source: &u64,
        target: &u64,
        weight: &W,
    ) -> Result<(), GraphError> {
        self.check_poisoned()?;
        let mut tx = WalTransaction::new();
        let super_block = self.get_super_block()?;
        let mut node_cache = HashMap::new();

        let pairs = [
            (*source, *target, weight.clone()),
            (*target, *source, weight.clone()),
        ];
        if let Err(e) =
            self.append_edges_from_triples(&pairs, &super_block, &mut node_cache, &mut tx)
        {
            self.poison();
            return Err(e);
        }

        self.flush_node_cache(&node_cache, &mut tx)?;
        self.write_superblock(&super_block, Some(&mut tx))?;
        self.commit_and_apply(&tx)?;
        Ok(())
    }

    fn remove_undirected_edge_by_property<F>(
        &mut self,
        source: &u64,
        target: &u64,
        weight: &W,
        func: F,
    ) -> Result<Edge<W>, GraphError>
    where
        F: Fn(&Edge<W>, &Edge<W>) -> bool,
    {
        self.check_poisoned()?;
        let fwd_probe = Edge::new(*target, weight);

        let mut tx = WalTransaction::new();
        let mut super_block = self.get_super_block()?;

        let found_edge = if *source == *target {
            let mut matched = self
                .get_edges(source)
                .enumerate()
                .filter(|(_, e)| func(e, &fwd_probe));
            let Some((idx_lo, edge_lo)) = matched.next() else {
                return Err(GraphError::EdgeDoesntExist);
            };
            let Some((idx_hi, _)) = matched.next() else {
                return Err(GraphError::EdgeDoesntExist);
            };
            let mut disk_node = self.get_disk_node(source)?;
            // Remove higher index first so idx_lo stays valid after swap-remove
            self.swap_remove_disk_edge(
                &mut disk_node,
                &(idx_hi as u64),
                &mut super_block,
                Some(&mut tx),
            )
            .map_err(|e| {
                self.poison();
                GraphError::from(e)
            })?;
            self.swap_remove_disk_edge(
                &mut disk_node,
                &(idx_lo as u64),
                &mut super_block,
                Some(&mut tx),
            )
            .map_err(|e| {
                self.poison();
                GraphError::from(e)
            })?;
            edge_lo
        } else {
            let Some((fwd_idx, fwd_edge)) = self
                .get_edges(source)
                .enumerate()
                .find(|(_, e)| func(e, &fwd_probe))
            else {
                return Err(GraphError::EdgeDoesntExist);
            };
            let Some((rev_idx, _)) = self
                .get_edges(target)
                .enumerate()
                .find(|(_, e)| e.get_target() == *source && e.get_weight() == fwd_edge.get_weight())
            else {
                return Err(GraphError::EdgeDoesntExist);
            };

            let mut tgt_node = self.get_disk_node(target)?;
            let mut src_node = self.get_disk_node(source)?;
            self.swap_remove_disk_edge(
                &mut tgt_node,
                &(rev_idx as u64),
                &mut super_block,
                Some(&mut tx),
            )
            .map_err(|e| {
                self.poison();
                GraphError::from(e)
            })?;
            self.swap_remove_disk_edge(
                &mut src_node,
                &(fwd_idx as u64),
                &mut super_block,
                Some(&mut tx),
            )
            .map_err(|e| {
                self.poison();
                GraphError::from(e)
            })?;
            fwd_edge
        };

        self.write_superblock(&super_block, Some(&mut tx))?;
        self.commit_and_apply(&tx)?;
        Ok(found_edge)
    }

    fn remove_node_atomic(&mut self, node_id: &u64, is_directed: bool) -> Result<(), GraphError> {
        self.check_poisoned()?;
        let mut tx = WalTransaction::new();
        if !self.stage_remove_node_atomic(*node_id, is_directed, &mut tx)? {
            return Ok(());
        }
        self.commit_and_apply(&tx)?;
        Ok(())
    }

    fn add_node_with_key(&mut self, key: K) -> Result<u64, GraphError> {
        self.check_poisoned()?;
        let mut tx = WalTransaction::new();
        let new_node_id = self.stage_add_node(&mut tx)?;
        let new_data_eof = self
            .hashed_nodes
            .stage_insert(&key, new_node_id, &mut tx)
            .inspect_err(|_| self.poison())
            .map_err(GraphError::Db)?;
        self.commit_and_apply(&tx)?;
        self.hashed_nodes.finish_insert(key, new_node_id, new_data_eof);
        Ok(new_node_id)
    }

    fn bulk_add_nodes_with_keys(&mut self, keys: &[K]) -> Result<(), GraphError> {
        self.check_poisoned()?;
        if keys.is_empty() {
            return Ok(());
        }
        let mut tx = WalTransaction::new();
        let new_ids = self.stage_bulk_add_nodes(keys.len(), &mut tx)?;
        let pairs: Vec<(K, u64)> = keys.iter().cloned().zip(new_ids).collect();
        let new_data_eof = self
            .hashed_nodes
            .stage_bulk_insert(&pairs, &mut tx)
            .inspect_err(|_| self.poison())
            .map_err(GraphError::Db)?;
        self.commit_and_apply(&tx)?;
        if let Some(eof) = new_data_eof {
            self.hashed_nodes.finish_bulk_insert(&pairs, eof);
        }
        Ok(())
    }

    fn remove_node_with_key(&mut self, key: &K, is_directed: bool) -> Result<bool, GraphError> {
        self.check_poisoned()?;
        let mut tx = WalTransaction::new();
        let Some(node_id) = self.hashed_nodes.stage_remove(key, &mut tx) else {
            return Ok(false);
        };
        let _ = self.stage_remove_node_atomic(node_id, is_directed, &mut tx)?;
        self.commit_and_apply(&tx)?;
        self.hashed_nodes.finish_remove(key);
        Ok(true)
    }
}
