use std::hash::Hash;

use crate::core::edge::Edge;
use crate::core::graph_errors::GraphError;
use crate::storage::disk_storage::from_disk_bytes::{AsDiskBytes, FromDiskBytes};
use crate::storage::storage_backend::StorageBackend;
use crate::strategies::direction_strategy::DirectionStrategy;

/// A strategy for unweighted, undirected graphs.
pub struct Undirected;

impl<K> DirectionStrategy<K, u32> for Undirected
where
    K: Clone + Eq + Hash + AsDiskBytes + FromDiskBytes,
{
    /// Adds a single undirected edge between `source` and `target` atomically
    /// by storing both `source -> target` and `target -> source`.
    ///
    /// - `graph`: The underlying storage backend to persist the new edges.
    /// - `source`: The first endpoint node identifier.
    /// - `target`: The second endpoint node identifier.
    /// - `weight`: The edge weight (expected to be `1` for unweighted graphs).
    ///
    /// # Errors
    /// Returns [`GraphError::NodeNotFound`] if the `source` or `target` node is missing.
    fn add_edge<S: StorageBackend<K, u32>>(
        graph: &mut S,
        source: u64,
        target: u64,
        weight: &u32,
    ) -> Result<Edge<u32>, GraphError>
    where
        GraphError: From<S::Error>,
    {
        let edge = Edge::new(target, weight);
        graph.add_undirected_edge(&source, &target, weight)?;
        Ok(edge)
    }

    /// Adds multiple unweighted undirected edges to the graph efficiently in bulk.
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
        let mut both_directions = Vec::with_capacity(hashed_nodes.len() * 2);
        for (source, target, weight) in hashed_nodes {
            both_directions.push((*source, Edge::new(*target, weight)));
            both_directions.push((*target, Edge::new(*source, weight)));
        }
        graph.bulk_add_edge_to_node(&both_directions)?;
        Ok(())
    }

    /// Removes multiple unweighted undirected edges from the graph efficiently in bulk.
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
        let mut edges_to_remove = Vec::with_capacity(edges.len() * 2);
        for (source, target, weight) in edges {
            edges_to_remove.push((*source, Edge::new(*target, weight)));
            edges_to_remove.push((*target, Edge::new(*source, weight)));
        }
        graph.bulk_remove_edge(&edges_to_remove)?;
        Ok(())
    }

    /// Removes a single undirected edge between `source` and `target` atomically.
    ///
    /// Matching is performed by target identity only (ignores weight for unweighted graphs).
    ///
    /// - `graph`: The underlying storage backend from which the edges are removed.
    /// - `source`: The first endpoint node identifier.
    /// - `target`: The second endpoint node identifier.
    /// - `weight`: The edge weight (ignored for matching in unweighted graphs).
    ///
    /// # Errors
    /// Returns [`GraphError::EdgeDoesntExist`] if no matching edge is found.
    ///
    /// # Panics
    /// Panics if `source` or `target` is out of bounds in the storage backend.
    fn remove_edge<S: StorageBackend<K, u32>>(
        graph: &mut S,
        source: u64,
        target: u64,
        weight: &u32,
    ) -> Result<Edge<u32>, GraphError>
    where
        GraphError: From<S::Error>,
    {
        let removed =
            graph.remove_undirected_edge_by_property(&source, &target, weight, |cand, expected| {
                cand.get_target() == expected.get_target()
            })?;
        Ok(removed)
    }

    /// Removes a node and all connected undirected edges atomically in O(degree(node)).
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
        graph.remove_node_atomic(&node_id, false)?;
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
        Ok(graph.remove_node_with_key(key, false)?)
    }
}
