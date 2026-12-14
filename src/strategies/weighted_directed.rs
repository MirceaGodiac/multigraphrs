use std::hash::Hash;

use crate::core::edge::Edge;
use crate::core::graph_errors::GraphError;
use crate::storage::disk_storage::from_disk_bytes::{AsDiskBytes, FromDiskBytes};
use crate::storage::storage_backend::StorageBackend;
use crate::strategies::direction_strategy::DirectionStrategy;

/// A strategy for weighted, directed graphs.
pub struct WeightedDirected;

impl<K, W> DirectionStrategy<K, W> for WeightedDirected
where
    W: Clone + PartialEq + AsDiskBytes + FromDiskBytes,
    K: Clone + Eq + Hash + AsDiskBytes + FromDiskBytes,
{
    /// Adds a single directed, weighted edge from `source` to `target`
    /// and updates the reverse adjacency index atomically.
    ///
    /// - `graph`: The underlying storage backend to persist the new edge.
    /// - `source`: The source node identifier from which the edge originates.
    /// - `target`: The target node identifier to which the edge points.
    /// - `weight`: The edge weight to associate with this edge.
    ///
    /// # Errors
    /// Returns [`GraphError::NodeNotFound`] if the `source` or `target` node is missing.
    fn add_edge<S: StorageBackend<K, W>>(
        graph: &mut S,
        source: u64,
        target: u64,
        weight: &W,
    ) -> Result<Edge<W>, GraphError>
    where
        GraphError: From<S::Error>,
    {
        let edge = Edge::new(target, weight);
        graph.add_directed_edge(&source, &edge)?;
        Ok(edge)
    }

    /// Adds multiple weighted directed edges to the graph efficiently in bulk.
    ///
    /// - `graph`: The underlying storage backend to persist the bulk edges.
    /// - `hashed_nodes`: A slice of tuples containing the source, target, and weight for each edge.
    ///
    /// # Errors
    /// Returns a [`GraphError`] if the underlying storage operations fail.
    fn bulk_add_edge<S: StorageBackend<K, W>>(
        graph: &mut S,
        hashed_nodes: &[(u64, u64, W)],
    ) -> Result<(), GraphError>
    where
        GraphError: From<S::Error>,
    {
        graph.bulk_add_directed_edges(hashed_nodes)?;
        Ok(())
    }

    /// Removes multiple weighted directed edges from the graph efficiently in bulk.
    ///
    /// - `graph`: The underlying storage backend to modify.
    /// - `edges`: A slice of tuples containing the source, target, and weight for each edge to remove.
    ///
    /// # Errors
    /// Returns a [`GraphError`] if the underlying storage operations fail.
    fn bulk_remove_edge<S: StorageBackend<K, W>>(
        graph: &mut S,
        edges: &[(u64, u64, W)],
    ) -> Result<(), GraphError>
    where
        GraphError: From<S::Error>,
    {
        graph.bulk_remove_directed_edges(edges)?;
        Ok(())
    }

    /// Removes the first directed edge from `source` to `target` matching
    /// both target identity and weight equality, and cleans up the reverse index atomically.
    ///
    /// - `graph`: The underlying storage backend from which the edge is removed.
    /// - `source`: The source node identifier from which the edge originates.
    /// - `target`: The target node identifier to which the edge points.
    /// - `weight`: The edge weight to match for removal.
    ///
    /// # Errors
    /// Returns [`GraphError::EdgeDoesntExist`] if no matching edge is found.
    ///
    /// # Panics
    /// Panics if `source` is out of bounds in the storage backend.
    fn remove_edge<S: StorageBackend<K, W>>(
        graph: &mut S,
        source: u64,
        target: u64,
        weight: &W,
    ) -> Result<Edge<W>, GraphError>
    where
        GraphError: From<S::Error>,
    {
        let edge = Edge::new(target, weight);
        let removed = graph.remove_directed_edge_by_property(&source, &edge, |cand, expected| {
            cand.get_target() == expected.get_target() && cand.get_weight() == expected.get_weight()
        })?;
        Ok(removed)
    }

    /// Removes a node and all incident incoming/outgoing edges atomically.
    ///
    /// - `graph`: The underlying storage backend from which the node and edges are removed.
    /// - `node_id`: The node identifier to remove from the graph.
    ///
    /// # Errors
    /// Returns a [`GraphError`] if a storage operation fails.
    fn remove_node<S: StorageBackend<K, W>>(graph: &mut S, node_id: u64) -> Result<(), GraphError>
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
    fn remove_node_by_key<S: StorageBackend<K, W>>(
        graph: &mut S,
        key: &K,
    ) -> Result<bool, GraphError>
    where
        GraphError: From<S::Error>,
    {
        Ok(graph.remove_node_with_key(key, true)?)
    }
}
