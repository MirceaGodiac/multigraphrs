use std::hash::Hash;

use crate::storage::disk_storage::from_disk_bytes::FromDiskBytes;
use crate::storage::disk_storage::from_disk_bytes::AsDiskBytes;
use crate::core::edge::Edge;

/// Trait abstracting graph storage, allowing both in-memory (RAM) and
/// disk-backed implementations.
///
/// All methods operate on internal numeric node IDs (`&u64`).
pub trait StorageBackend<K, W>
where
    W: Clone + std::cmp::PartialEq + AsDiskBytes + FromDiskBytes,
    K: Clone + Eq + Hash + AsDiskBytes + FromDiskBytes,
{
    /// Associated iterator type returned by [`get_edges`](Self::get_edges).
    type EdgeIter<'a>: Iterator<Item=Edge<W>> where Self: 'a, W: 'a, K: 'a;
    type Error;

    /// Appends a clone of `edge` to the adjacency list of `node`, incrementing the internal edge counter.
    ///
    /// # Arguments
    /// * `node` - The internal node ID specifying which adjacency list to append to.
    /// * `edge` - The edge containing the target and weight to be cloned and stored.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] if the underlying storage fails to append the edge.
    ///
    /// # Panics
    /// Panics if `node` is out of bounds of the internal storage.
    fn add_edge_to_node(&mut self, node: &u64, edge: &Edge<W>) -> Result<(), Self::Error>;

    /// Bulk adds multiple edges to their respective nodes.
    ///
    /// # Arguments
    /// * `edges` - A slice of node ID and edge pairs to be inserted in bulk.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] if the underlying storage fails to add the edges.
    ///
    /// # Panics
    /// Panics if any of the provided node IDs are out of bounds.
    fn bulk_add_edge_to_node(&mut self, edges: &[(u64, Edge<W>)]) -> Result<(), Self::Error>;

    /// Creates a new, empty node slot and increments the internal node counter.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] if the underlying storage fails to create a node.
    fn add_node(&mut self) -> Result<u64, Self::Error>;

    /// Bulk adds a specified number of nodes to the storage.
    ///
    /// # Arguments
    /// * `number_of_nodes` - The exact number of node slots to create.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] if the underlying storage fails to create the nodes.
    fn bulk_add_node(&mut self, number_of_nodes: &u64) -> Result<Vec<u64>, Self::Error>;

    /// Returns the number of outgoing edges for `node`.
    ///
    /// # Arguments
    /// * `node` - The internal node ID to query for outgoing edge count.
    ///
    /// # Panics
    /// Panics if `node` is out of bounds.
    fn node_len(&self, node: &u64) -> Result<usize, Self::Error>;

    /// Returns an iterator that yields cloned `Edge<W>` values for all outgoing edges of `node`.
    ///
    /// # Arguments
    /// * `node` - The internal node ID whose outgoing edges should be iterated.
    ///
    /// # Panics
    /// Panics if `node` is out of bounds.
    fn get_edges<'a>(&'a self, node: &u64) -> Self::EdgeIter<'a> where W: 'a, K: 'a;

    /// Removes the first edge from `source` which the target and weight match.
    ///
    /// # Arguments
    /// * `source` - The source node ID from which to remove the edge.
    /// * `edge` - The edge containing the target and weight to match for removal.
    ///
    /// # Errors
    /// Returns a [`Self::Error::EdgeDoesntExist`] if the edge doesn't exist, or another [`Self::Error`] on backend failure.
    ///
    /// # Panics
    /// Panics if `source` is out of bounds.
    fn remove_edge(&mut self, source: &u64, edge: &Edge<W>) -> Result<Edge<W>, Self::Error>;

    /// Bulk removes the edges in the `edges` array which the target and weight match.
    ///
    /// # Arguments
    /// * `edges` - A slice of node ID and edge pairs specifying the edges to remove.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] if the underlying storage fails to remove the edges.
    ///
    /// # Panics
    /// Panics if any source node is out of bounds.
    fn bulk_remove_edge(&mut self, edges: &[(u64, Edge<W>)]) -> Result<(), Self::Error>;

    /// Removes the first edge from `source` for which `func(edge, candidate)` returns `true`, using swap-remove semantics.
    ///
    /// # Arguments
    /// * `source` - The source node ID from which to remove the edge.
    /// * `edge` - The edge parameter passed to the matching function.
    /// * `func` - The closure used to determine if a candidate edge matches.
    ///
    /// # Errors
    /// Returns a [`Self::Error::EdgeDoesntExist`] if no edge matches, or another [`Self::Error`] on backend failure.
    ///
    /// # Panics
    /// Panics if `source` is out of bounds.
    fn remove_edge_by_property<F>(&mut self, source: &u64, edge: &Edge<W>, func: F) -> Result<Edge<W>, Self::Error>
    where
        F: Fn(&Edge<W>, &Edge<W>) -> bool;

    /// Searches for an edge from `source` to `target`.
    ///
    /// # Arguments
    /// * `source` - The source node ID where the edge begins.
    /// * `target` - The target node ID where the edge ends.
    ///
    /// # Errors
    /// Returns a [`Self::Error::EdgeDoesntExist`] if no such edge exists, or another [`Self::Error`] on backend failure.
    ///
    /// # Panics
    /// Panics if `source` is out of bounds.
    fn contains_edge(&self, source: &u64, target: &u64) -> Result<Edge<W>, Self::Error>;

    /// Returns the total node count.
    fn node_count(&self) -> Result<usize, Self::Error>;

    /// Returns the total edge count.
    fn edge_count(&self) -> Result<usize, Self::Error>;

    /// Increments the internal node counter without allocating a new slot.
    /// Used when re-adding a node to a previously freed ID.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] on backend failure.
    fn increment_node_counter(&mut self) -> Result<(), Self::Error>;

    // --- Primitives for strategy-driven remove_node ---

    /// Clears all outgoing edges from a node and updates the edge count.
    ///
    /// # Arguments
    /// * `node` - The internal node ID whose edges will be cleared.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] on backend failure.
    ///
    /// # Panics
    /// Panics if `node` is out of bounds.
    fn clear_node_edges(&mut self, node: &u64) -> Result<(), Self::Error>;

    /// Removes the first edge from `source` that points to `target`, updating the edge count.
    ///
    /// # Arguments
    /// * `source` - The internal node ID from which the edge originates.
    /// * `target` - The internal node ID to which the edge points.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] on backend failure.
    ///
    /// # Panics
    /// Panics if `source` is out of bounds.
    fn remove_edge_by_target(&mut self, source: &u64, target: &u64) -> Result<(), Self::Error>;

    /// Records that `source` has an incoming edge from `origin` (reverse index).
    ///
    /// # Arguments
    /// * `source` - The internal node ID that receives the edge.
    /// * `origin` - The internal node ID that originates the edge.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] on backend failure.
    ///
    /// # Panics
    /// Panics if `source` is out of bounds.
    fn add_reverse_edge(&mut self, source: &u64, origin: &u64) -> Result<(), Self::Error>;

    /// Bulk adds reverse edge records.
    ///
    /// # Arguments
    /// * `edges` - A slice of tuples containing the source, target, and weight of the edges to reverse-index.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] on backend failure.
    ///
    /// # Panics
    /// Panics if any of the target node ids are out of bounds.
    fn bulk_add_reverse_edge(&mut self, edges: &[(u64, u64, W)]) -> Result<(), Self::Error>;

    /// Returns all node IDs that have outgoing edges pointing to `node`.
    ///
    /// # Arguments
    /// * `node` - The internal node ID to query for incoming edges.
    ///
    /// # Panics
    /// Panics if `node` is out of bounds.
    fn get_reverse_edges(&self, node: &u64) -> Result<Vec<u64>, Self::Error>;

    /// Clears the reverse edge list for a node.
    ///
    /// # Arguments
    /// * `node` - The internal node ID whose reverse edges will be cleared.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] on backend failure.
    ///
    /// # Panics
    /// Panics if `node` is out of bounds.
    fn clear_reverse_edges(&mut self, node: &u64) -> Result<(), Self::Error>;

    /// Removes a single reverse entry where `origin` no longer points to `source`.
    ///
    /// # Arguments
    /// * `source` - The internal node ID that was receiving the edge.
    /// * `origin` - The internal node ID that was originating the edge.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] on backend failure.
    ///
    /// # Panics
    /// Panics if `source` is out of bounds.
    fn remove_reverse_edge(&mut self, source: &u64, origin: &u64) -> Result<(), Self::Error>;

    /// Bulk removes reverse edge records.
    ///
    /// # Arguments
    /// * `edges` - A slice of tuples containing the source and origin of the reverse edges to remove.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] on backend failure.
    ///
    /// # Panics
    /// Panics if `source` is out of bounds.
    fn bulk_remove_reverse_edge(&mut self, edges: &[(u64, u64)]) -> Result<(), Self::Error>;

    /// Decrements the node counter and marks the ID as free.
    ///
    /// # Arguments
    /// * `node_id` - The internal node ID to free.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] on backend failure.
    fn free_node_id(&mut self, node_id: &u64) -> Result<(), Self::Error>;

    fn hashed_nodes_contains_key(&self, key: &K) -> Result<bool, Self::Error>;

    fn hashed_nodes_insert(&mut self, key: K, node_id: u64) -> Result<(), Self::Error>;

    fn hashed_nodes_get(&self,  key: &K) -> Result<Option<u64>, Self::Error>;

    fn hashed_nodes_remove(&mut self, key: &K) -> Result<Option<u64>, Self::Error>;

    fn reverse_hashing_get_node_data(&self, id: u64) -> Result<Option<K>, Self::Error>;

    fn hashed_nodes_bulk_insert(&mut self, nodes: &[(K, u64)]) -> Result<(), Self::Error>;

    // --- Atomic Composite Operations (1 WAL Transaction on DiskStorage) ---

    /// Atomically adds a directed edge (`source -> edge.target`) and its reverse index (`edge.target <- source`).
    fn add_directed_edge(&mut self, source: &u64, edge: &Edge<W>) -> Result<(), Self::Error> {
        self.add_edge_to_node(source, edge)?;
        self.add_reverse_edge(&edge.get_target(), source)?;
        Ok(())
    }

    /// Atomically bulk-adds directed edges and updates reverse indices.
    fn bulk_add_directed_edges(&mut self, edges: &[(u64, u64, W)]) -> Result<(), Self::Error> {
        let mut forward = Vec::with_capacity(edges.len());
        for (source, target, weight) in edges {
            forward.push((*source, Edge::new(*target, weight)));
        }
        self.bulk_add_edge_to_node(&forward)?;
        self.bulk_add_reverse_edge(edges)?;
        Ok(())
    }

    /// Atomically removes a directed edge matching `func` and its corresponding reverse entry.
    fn remove_directed_edge_by_property<F>(
        &mut self,
        source: &u64,
        edge: &Edge<W>,
        func: F,
    ) -> Result<Edge<W>, Self::Error>
    where
        F: Fn(&Edge<W>, &Edge<W>) -> bool,
    {
        let removed = self.remove_edge_by_property(source, edge, func)?;
        self.remove_reverse_edge(&removed.get_target(), source)?;
        Ok(removed)
    }

    /// Atomically bulk-removes directed edges and their reverse entries.
    fn bulk_remove_directed_edges(&mut self, edges: &[(u64, u64, W)]) -> Result<(), Self::Error> {
        let mut removed_reverse = Vec::with_capacity(edges.len());
        for (source, target, weight) in edges {
            if self.remove_edge(source, &Edge::new(*target, weight)).is_ok() {
                removed_reverse.push((*target, *source));
            }
        }
        self.bulk_remove_reverse_edge(&removed_reverse)?;
        Ok(())
    }

    /// Atomically adds both halves of an undirected edge (`source -> target` and `target -> source`).
    fn add_undirected_edge(
        &mut self,
        source: &u64,
        target: &u64,
        weight: &W,
    ) -> Result<(), Self::Error> {
        let edge = Edge::new(*target, weight);
        let reverse_edge = Edge::new(*source, weight);
        self.add_edge_to_node(source, &edge)?;
        self.add_edge_to_node(target, &reverse_edge)?;
        Ok(())
    }

    /// Atomically removes both halves of an undirected edge matching `func`.
    fn remove_undirected_edge_by_property<F>(
        &mut self,
        source: &u64,
        target: &u64,
        weight: &W,
        func: F,
    ) -> Result<Edge<W>, Self::Error>
    where
        F: Fn(&Edge<W>, &Edge<W>) -> bool,
    {
        let edge = Edge::new(*target, weight);
        let reverse_edge = Edge::new(*source, weight);
        self.remove_edge_by_property(target, &reverse_edge, &func)?;
        self.remove_edge_by_property(source, &edge, &func)
    }

    /// Atomically removes `node_id` and cleans up all incoming/outgoing incident edges.
    fn remove_node_atomic(&mut self, node_id: &u64, is_directed: bool) -> Result<(), Self::Error> {
        if is_directed {
            let incoming = self.get_reverse_edges(node_id)?;
            for source in incoming {
                if source != *node_id {
                    self.remove_edge_by_target(&source, node_id)?;
                }
            }
            self.clear_reverse_edges(node_id)?;
        }

        let outgoing: Vec<Edge<W>> = self.get_edges(node_id).collect();
        for edge in outgoing {
            let target = edge.get_target();
            if target != *node_id {
                if is_directed {
                    self.remove_reverse_edge(&target, node_id)?;
                } else {
                    self.remove_edge_by_target(&target, node_id)?;
                }
            }
        }
        self.clear_node_edges(node_id)?;
        self.free_node_id(node_id)?;
        Ok(())
    }

    /// Atomically allocates a node slot and inserts its dictionary mapping `key -> node_id`.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] on backend failure.
    fn add_node_with_key(&mut self, key: K) -> Result<u64, Self::Error> {
        let node_id = self.add_node()?;
        self.hashed_nodes_insert(key, node_id)?;
        Ok(node_id)
    }

    /// Atomically allocates node slots for `keys` and inserts all dictionary mappings.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] on backend failure.
    fn bulk_add_nodes_with_keys(&mut self, keys: &[K]) -> Result<(), Self::Error> {
        if keys.is_empty() {
            return Ok(());
        }
        let ids = self.bulk_add_node(&(keys.len() as u64))?;
        let pairs: Vec<(K, u64)> = keys.iter().cloned().zip(ids).collect();
        self.hashed_nodes_bulk_insert(&pairs)?;
        Ok(())
    }

    /// Atomically removes the dictionary entry for `key`, all incident edges, and the node slot.
    ///
    /// Returns `Ok(false)` without mutating the graph if `key` does not exist.
    ///
    /// # Errors
    /// Returns a [`Self::Error`] on backend failure.
    fn remove_node_with_key(&mut self, key: &K, is_directed: bool) -> Result<bool, Self::Error> {
        let Some(node_id) = self.hashed_nodes_remove(key)? else {
            return Ok(false);
        };
        self.remove_node_atomic(&node_id, is_directed)?;
        Ok(true)
    }
}
