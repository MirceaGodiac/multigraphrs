use std::hash::Hash;
use std::marker::PhantomData;
use std::path::Path;

use ahash::AHashMap;

use crate::core::db_error::DbError;
use crate::core::id::{calculate_node_id_from_offset, calculate_offset_from_node_id};
use crate::core::number_conversion::offset_to_usize;
use crate::dictionary::dictionary_strategy::DictionaryStrategy;
use crate::dictionary::node_id::NodeId;
use crate::storage::disk_storage::file_manager::FileManager;
use crate::storage::disk_storage::from_disk_bytes::{AsDiskBytes, FromDiskBytes};
use crate::storage::disk_storage::wal::{FileId, WalManager, WalRecord, WalTransaction};

/// On-disk dictionary implementation mapping node data to internal IDs.
///
/// Keeps an in-memory map of keys to node IDs, persisting key payloads in
/// `node_id_data.bin` and fixed-size `NodeId` entries in `node_id.bin` via WAL.
#[derive(Debug)]
pub struct DiskDictionary<K>
where
    K: Eq + Hash + Clone + AsDiskBytes + FromDiskBytes,
{
    file_node_id: FileManager,
    file_data: FileManager,
    wal_manager: WalManager,
    node_type: PhantomData<K>,
    hashing: AHashMap<K, u64>,
    data_eof: u64,
}

impl<K> DiskDictionary<K>
where
    K: Eq + Clone + Hash + AsDiskBytes + FromDiskBytes,
{
    /// Creates a new on-disk dictionary by opening `node_id.bin` and `node_id_data.bin`.
    ///
    /// # Panics
    /// Panics if opening or populating the dictionary files fails.
    #[must_use]
    pub fn new<W, P: AsRef<Path>>(path: P, wal_manager: &WalManager) -> Self
    where
        W: Clone + PartialEq + FromDiskBytes + AsDiskBytes,
    {
        let dir = path.as_ref();

        let node_id_path = dir.join("node_id.bin");
        let node_id_value_path = dir.join("node_id_data.bin");

        let (file_node_id, _) =
            FileManager::new(node_id_path).expect("Failed to open the node_id");
        let (file_node_value_id, _) =
            FileManager::new(node_id_value_path).expect("Failed to open the node_id_value");

        Self::from_files(file_node_id, file_node_value_id, wal_manager.clone())
            .expect("Failed to populate DiskDictionary")
    }

    /// Creates a `DiskDictionary` from pre-opened and WAL-replayed [`FileManager`] handles.
    ///
    /// # Errors
    /// Returns [`DbError`] if populating the in-memory index from disk fails.
    pub(crate) fn from_files(
        file_node_id: FileManager,
        file_data: FileManager,
        wal_manager: WalManager,
    ) -> Result<Self, DbError> {
        let mut dict = Self {
            file_node_id,
            file_data,
            wal_manager,
            node_type: PhantomData,
            hashing: AHashMap::new(),
            data_eof: 1,
        };
        dict.populating()?;
        Ok(dict)
    }

    /// Flushes both dictionary backing files to disk.
    pub(crate) fn flush(&self) -> Result<(), DbError> {
        self.file_node_id.flush()?;
        self.file_data.flush()?;
        Ok(())
    }

    /// Exposes the read-only dictionary components for lock-free [`crate::DiskReadView`].
    #[must_use]
    pub(crate) fn read_components(&self) -> (&AHashMap<K, u64>, &FileManager, &FileManager) {
        (&self.hashing, &self.file_node_id, &self.file_data)
    }

    /// Populates the in-memory hash map by scanning `node_id.bin` and `node_id_data.bin`.
    fn populating(&mut self) -> Result<(), DbError> {
        let mut offset = 0u64;
        let mut max_data_eof = 1u64;
        let node_id_file_len = self.file_node_id.file_len()?;
        let entry_size = size_of::<NodeId>() as u64;

        while offset + entry_size <= node_id_file_len {
            let node_id = self
                .file_node_id
                .reading_bytes(offset, offset + entry_size, NodeId::from_bytes)?;

            if node_id.data_len == 0 && node_id.data_offset == 0 {
                break;
            }

            if node_id.data_len != u64::MAX {
                let key = self.file_data.reading_bytes(
                    node_id.data_offset,
                    node_id.data_offset + node_id.data_len,
                    K::from_bytes,
                )?;

                self.hashing
                    .insert(key, calculate_node_id_from_offset(offset));

                let current_eof = node_id.data_offset + node_id.data_len;
                if current_eof > max_data_eof {
                    max_data_eof = current_eof;
                }
            }

            offset += entry_size;
        }
        self.data_eof = max_data_eof;
        Ok(())
    }

    /// Stages a single dictionary insertion (`NodeId` + `NodeValue`) into `tx`,
    /// returning the updated `data_eof` to pass to [`Self::finish_insert`].
    pub(crate) fn stage_insert(
        &self,
        key: &K,
        id: u64,
        tx: &mut WalTransaction,
    ) -> Result<u64, DbError> {
        let offset = calculate_offset_from_node_id(id);
        let data_offset = self.data_eof;
        let data_len = key.with_disk_bytes(|key_bytes| -> Result<u64, DbError> {
            let len = key_bytes.len() as u64;
            let node_id = NodeId::new(len, data_offset);
            let node_bytes = node_id.convert_to_bytes();

            self.ensure_file_node_len(offset + node_bytes.len() as u64, tx)?;
            self.ensure_file_data_len(data_offset + len, tx)?;

            tx.write_bytes(FileId::NodeId, offset, node_bytes);
            tx.write_bytes(FileId::NodeValue, data_offset, key_bytes);
            Ok(len)
        })?;
        Ok(data_offset + data_len)
    }

    pub(crate) fn finish_insert(&mut self, key: K, id: u64, new_data_eof: u64) -> Option<u64> {
        self.data_eof = new_data_eof;
        self.hashing.insert(key, id)
    }

    /// Stages a tombstone write in `tx` if `key` exists, returning its internal node ID.
    pub(crate) fn stage_remove(&self, key: &K, tx: &mut WalTransaction) -> Option<u64> {
        let id = self.hashing.get(key).copied()?;
        let offset = calculate_offset_from_node_id(id);
        let tombstone = NodeId::new(u64::MAX, u64::MAX);
        tx.write_bytes(FileId::NodeId, offset, tombstone.convert_to_bytes());
        Some(id)
    }

    pub(crate) fn finish_remove(&mut self, key: &K) -> Option<u64> {
        self.hashing.remove(key)
    }

    /// Stages a batch of dictionary insertions into `tx`, returning the new `data_eof`.
    pub(crate) fn stage_bulk_insert(
        &self,
        nodes: &[(K, u64)],
        tx: &mut WalTransaction,
    ) -> Result<Option<u64>, DbError> {
        if nodes.is_empty() {
            return Ok(None);
        }

        let start_data_eof = self.data_eof;
        let mut val_buf: Vec<u8> = Vec::with_capacity(nodes.len() * size_of::<K>());
        let mut max_node_id = 0u64;

        let mut run_start_id: Option<u64> = None;
        let mut run_nodes: Vec<NodeId> = Vec::with_capacity(nodes.len().min(4096));

        for (node_data, id) in nodes {
            max_node_id = max_node_id.max(*id);
            let rel_data_offset = val_buf.len() as u64;
            let data_offset = start_data_eof + rel_data_offset;
            let data_len = node_data.with_disk_bytes(|bytes| {
                val_buf.extend_from_slice(bytes);
                bytes.len() as u64
            });
            let node_id = NodeId::new(data_len, data_offset);

            match run_start_id {
                Some(start_id) if *id == start_id + run_nodes.len() as u64 => {
                    run_nodes.push(node_id);
                }
                Some(start_id) => {
                    tx.write_bytes(
                        FileId::NodeId,
                        calculate_offset_from_node_id(start_id),
                        bytemuck::cast_slice(&run_nodes),
                    );
                    run_nodes.clear();
                    run_start_id = Some(*id);
                    run_nodes.push(node_id);
                }
                None => {
                    run_start_id = Some(*id);
                    run_nodes.push(node_id);
                }
            }
        }

        if let Some(start_id) = run_start_id
            && !run_nodes.is_empty()
        {
            tx.write_bytes(
                FileId::NodeId,
                calculate_offset_from_node_id(start_id),
                bytemuck::cast_slice(&run_nodes),
            );
        }

        let required_node_bytes = calculate_offset_from_node_id(max_node_id + 1);
        let required_data_bytes = start_data_eof + val_buf.len() as u64;
        self.ensure_file_node_len(required_node_bytes, tx)?;
        self.ensure_file_data_len(required_data_bytes, tx)?;

        if !val_buf.is_empty() {
            tx.write_bytes(FileId::NodeValue, start_data_eof, &val_buf);
        }

        Ok(Some(required_data_bytes))
    }

    pub(crate) fn finish_bulk_insert(&mut self, nodes: &[(K, u64)], new_data_eof: u64) {
        self.data_eof = new_data_eof;
        self.hashing.reserve(nodes.len());
        for (node_data, id) in nodes {
            self.hashing.insert(node_data.clone(), *id);
        }
    }

    fn ensure_file_node_len(&self, required: u64, tx: &mut WalTransaction) -> Result<(), DbError> {
        if let Some(new_len) = self.file_node_id.ensure_capacity(required)? {
            tx.increase_file_size(FileId::NodeId, new_len);
        }
        Ok(())
    }

    fn ensure_file_data_len(&self, required: u64, tx: &mut WalTransaction) -> Result<(), DbError> {
        if let Some(new_len) = self.file_data.ensure_capacity(required)? {
            tx.increase_file_size(FileId::NodeValue, new_len);
        }
        Ok(())
    }

    /// Applies WAL records targeting `FileId::NodeId` and `FileId::NodeValue`.
    pub fn apply_wal_transaction(&mut self, tx: &WalTransaction) -> Result<(), DbError> {
        for record in &tx.records {
            match *record {
                WalRecord::Write {
                    file_id,
                    offset,
                    start_bytes,
                    len_bytes,
                } => {
                    let fm = match file_id {
                        FileId::NodeId => &mut self.file_node_id,
                        FileId::NodeValue => &mut self.file_data,
                        _ => continue,
                    };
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
                    fm.writing_bytes_to_mmap(offset, offset + len_bytes, bytes)?;
                }
                WalRecord::Zero {
                    file_id,
                    offset,
                    end,
                } => {
                    let fm = match file_id {
                        FileId::NodeId => &mut self.file_node_id,
                        FileId::NodeValue => &mut self.file_data,
                        _ => continue,
                    };
                    fm.zeroing_mmap(offset, end)?;
                }
                WalRecord::IncreaseFileSize { .. } => {}
            }
        }
        Ok(())
    }
}

impl<K> DictionaryStrategy<K> for DiskDictionary<K>
where
    K: Eq + Hash + Clone + AsDiskBytes + FromDiskBytes,
{
    type Error = DbError;

    fn contains_key(&self, key: &K) -> bool {
        self.hashing.contains_key(key)
    }

    fn insert(&mut self, key: K, id: u64) -> Result<Option<u64>, DbError> {
        let mut tx = WalTransaction::new();
        let new_eof = self.stage_insert(&key, id, &mut tx)?;
        let rotated = self.wal_manager.commit(&tx).map_err(DbError::Io)?;
        self.apply_wal_transaction(&tx)?;
        if rotated {
            self.flush()?;
        }
        Ok(self.finish_insert(key, id, new_eof))
    }

    fn get(&self, key: &K) -> Option<u64> {
        self.hashing.get(key).copied()
    }

    fn remove(&mut self, key: &K) -> Result<Option<u64>, DbError> {
        let mut tx = WalTransaction::new();
        if self.stage_remove(key, &mut tx).is_none() {
            return Ok(None);
        }
        let rotated = self.wal_manager.commit(&tx).map_err(DbError::Io)?;
        self.apply_wal_transaction(&tx)?;
        if rotated {
            self.flush()?;
        }
        Ok(self.finish_remove(key))
    }

    fn reverse_node_data(&self, id: u64) -> Result<Option<K>, Self::Error> {
        let offset = calculate_offset_from_node_id(id);

        let node_id = self.file_node_id.reading_bytes(
            offset,
            offset + size_of::<NodeId>() as u64,
            NodeId::from_bytes,
        )?;

        if node_id.data_len == u64::MAX {
            Ok(None)
        } else {
            let start = node_id.data_offset;
            let end = start + node_id.data_len;
            let key = self.file_data.reading_bytes(start, end, K::from_bytes)?;
            Ok(Some(key))
        }
    }

    fn bulk_insert(&mut self, nodes: &[(K, u64)]) -> Result<(), DbError> {
        let mut tx = WalTransaction::new();
        let Some(new_data_eof) = self.stage_bulk_insert(nodes, &mut tx)? else {
            return Ok(());
        };
        let rotated = self.wal_manager.commit(&tx).map_err(DbError::Io)?;
        self.apply_wal_transaction(&tx)?;
        if rotated {
            self.flush()?;
        }
        self.finish_bulk_insert(nodes, new_data_eof);
        Ok(())
    }
}
