use std::hash::Hash;

use crate::core::edge::Edge;
use crate::core::graph_errors::GraphError;
use crate::storage::disk_storage::from_disk_bytes::{AsDiskBytes, FromDiskBytes};
use crate::storage::storage_backend::StorageBackend;
use crate::strategies::direction_strategy::DirectionStrategy;

/// A strategy for unweighted, directed graphs.
///
/// In a directed graph, an edge from node A to node B does not imply
/// a connection from node B back to node A.
///
/// Because this is an "unweighted" strategy, the `MultiGraph` will automatically
/// assign a default weight of `1` (as a `u32`) to every edge created.
pub struct Directed;

impl<K> DirectionStrategy<K, u32> for Directed
where
    K: Eq + Hash + Clone + AsDiskBytes + FromDiskBytes,
{
    /// Adds a single directed edge from `source` to `target` with a weight of `1`
    /// and maintains the reverse adjacency index atomically.
    ///
    /// - `graph`: The underlying storage backend to persist the new edge.
    /// - `source`: The source node identifier from which the edge originates.
    /// - `target`: The target node identifier to which the edge points.
    /// - `weight`: The edge weight (expected to be `1` for unweighted graphs).
    ///
    /// # Errors
    /// Returns [`GraphError::NodeNotFound`] if the `source` or `target` node is missing.
    fn add_edge<S>(
        graph: &mut S,
        source: u64,
        target: u64,
        weight: &u32,
    ) -> Result<Edge<u32>, GraphError>
    where
        S: StorageBackend<K, u32>,
        GraphError: From<S::Error>,
    {
        let edge = Edge::new(target, weight);
        graph.add_directed_edge(&source, &edge)?;
        Ok(edge)
    }

    /// Adds multiple unweighted directed edges to the graph efficiently in bulk.
    ///
    /// - `graph`: The underlying storage backend to persist the bulk edges.
    /// - `hashed_nodes`: A slice of tuples containing the source, target, and weight for each edge.
    ///
    /// # Errors
    /// Returns a [`GraphError`] if the underlying storage operations fail.
    fn bulk_add_edge<S: StorageBackend<K, u32>>(
        graph: &mut S,
        hashed_nodes: &[(u64, u64, u32)],
    ) -> Result<(), GraphError>
    where
        GraphError: From<S::Error>,
    {
        graph.bulk_add_directed_edges(hashed_nodes)?;
        Ok(())
    }

    /// Removes multiple unweighted directed edges from the graph efficiently in bulk.
    ///
    /// - `graph`: The underlying storage backend to modify.
    /// - `edges`: A slice of tuples containing the source, target, and weight for each edge to remove.
    ///
    /// # Errors
    /// Returns a [`GraphError`] if the underlying storage operations fail.
    fn bulk_remove_edge<S: StorageBackend<K, u32>>(
        graph: &mut S,
        edges: &[(u64, u64, u32)],
    ) -> Result<(), GraphError>
    where
        GraphError: From<S::Error>,
    {
        graph.bulk_remove_directed_edges(edges)?;
        Ok(())
    }

    /// Removes a single directed edge from `source` to `target`.
    ///
    /// Matching is performed by target identity only (ignores weight for
    /// unweighted graphs) and updates the reverse adjacency index atomically.
    ///
    /// - `graph`: The underlying storage backend from which the edge is removed.
    /// - `source`: The source node identifier from which the edge originates.
    /// - `target`: The target node identifier to which the edge points.
    /// - `weight`: The edge weight (ignored for matching in unweighted graphs).
    ///
    /// # Errors
    /// Returns [`GraphError::EdgeDoesntExist`] if no matching edge is found.
    ///
    /// # Panics
    /// Panics if `source` is out of bounds in the storage backend.
    fn remove_edge<S: StorageBackend<K, u32>>(
        graph: &mut S,
        source: u64,
        target: u64,
        weight: &u32,
    ) -> Result<Edge<u32>, GraphError>
    where
        GraphError: From<S::Error>,
    {
        let edge = Edge::new(target, weight);
        let removed = graph.remove_directed_edge_by_property(&source, &edge, |cand, expected| {
            cand.get_target() == expected.get_target()
        })?;
        Ok(removed)
    }

    /// Removes a node and all incident incoming/outgoing edges atomically.
    ///
    /// Uses the reverse index for `O(in_degree)` incoming edge cleanup and scans
    /// outgoing neighbors for `O(out_degree)` reverse-index cleanup.
    ///
    /// - `graph`: The underlying storage backend from which the node and edges are removed.
    /// - `node_id`: The node identifier to remove from the graph.
    ///
    /// # Errors
    /// Returns a [`GraphError`] if a storage operation fails.
    fn remove_node<S: StorageBackend<K, u32>>(graph: &mut S, node_id: u64) -> Result<(), GraphError>
    where
        GraphError: From<S::Error>,
    {
        graph.remove_node_atomic(&node_id, true)?;
        Ok(())
    }

    /// Atomically removes the dictionary entry for `key`, all incident edges, and the node slot.
    ///
    /// Returns `Ok(false)` without mutating the graph if `key` is not present.
    ///
    /// - `graph`: The underlying storage backend from which the node is removed.
    /// - `key`: The user-facing key identifying the node to remove.
    ///
    /// # Errors
    /// Returns a [`GraphError`] if a storage operation fails.
    fn remove_node_by_key<S: StorageBackend<K, u32>>(
        graph: &mut S,
        key: &K,
    ) -> Result<bool, GraphError>
    where
        GraphError: From<S::Error>,
    {
        Ok(graph.remove_node_with_key(key, true)?)
    }
}
