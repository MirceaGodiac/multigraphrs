use std::error::Error;
use std::fs;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use multigraphrs::storage::disk_storage::super_block::{SUPER_BLOCK_SIZE, SuperBlock};
use multigraphrs::{Directed, DiskMultiGraph, DiskStorage, MultiGraph, Weighted, WeightedDirected};

struct BenchDir(PathBuf);

impl BenchDir {
    fn create(name: &str) -> Result<Self, Box<dyn Error>> {
        let dir = std::env::temp_dir().join(format!("multigraphrs_bench_{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for BenchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn read_data_bump_bytes(dir: &Path) -> Result<u64, Box<dyn Error>> {
    let bytes = fs::read(dir.join("node.bin"))?;
    let sb_slice = bytes
        .get(..SUPER_BLOCK_SIZE)
        .ok_or("node.bin shorter than superblock")?;
    let sb = SuperBlock::from_bytes(sb_slice).map_err(|e| format!("superblock decode: {e}"))?;
    Ok(sb.get_bump_data())
}

fn bench_parallel_degree(
    graph: &DiskMultiGraph<u32, u32, Directed>,
    node_count: u32,
    threads: u32,
) -> Result<(Duration, usize), Box<dyn Error>> {
    let view = graph.read_view();
    let chunk = node_count.div_ceil(threads);
    let t0 = Instant::now();
    let total: usize = std::thread::scope(|s| -> Result<usize, Box<dyn Error + Send + Sync>> {
        let mut handles = Vec::with_capacity(threads as usize);
        for tid in 0..threads {
            let start = tid * chunk;
            let end = ((tid + 1) * chunk).min(node_count);
            handles.push(s.spawn(move || -> Result<usize, String> {
                let mut sum = 0usize;
                for u in start..end {
                    sum += view.degree(&u).map_err(|e| format!("{e:?}"))?;
                }
                Ok(sum)
            }));
        }
        let mut acc = 0usize;
        for h in handles {
            let part = h
                .join()
                .map_err(|_| -> Box<dyn Error + Send + Sync> { "reader thread panicked".into() })?
                .map_err(|e| -> Box<dyn Error + Send + Sync> { e.into() })?;
            acc += part;
        }
        Ok(acc)
    })
    .map_err(|e| format!("{e}"))?;
    Ok((t0.elapsed(), total))
}

fn bench_contains_edge_string_weights() -> Result<(Duration, usize), Box<dyn Error>> {
    let dir = BenchDir::create("phase4_contains")?;
    let mut g: DiskMultiGraph<u32, String, WeightedDirected> =
        MultiGraph::with_backend(DiskStorage::new(dir.path()));

    let n = 1_000u32;
    let nodes: Vec<u32> = (0..n).collect();
    g.bulk_add_node(&nodes)?;

    let weight_payload = "W".repeat(480);
    for off in 1..=50u32 {
        let pass_edges: Vec<(u32, u32, String)> = (0..n)
            .map(|u| (u, (u + off) % n, weight_payload.clone()))
            .collect();
        g.bulk_add_edge(&pass_edges)?;
    }

    let queries = 20_000u32;
    let t0 = Instant::now();
    let mut hits = 0usize;
    for q in 0..queries {
        let src = (q * 17) % n;
        let off = if q % 2 == 0 { (q % 50) + 1 } else { 120 };
        let tgt = (src + off) % n;
        if g.contains_edge(&src, &tgt)? {
            hits += 1;
        }
    }
    Ok((t0.elapsed(), hits))
}

fn bench_remove_hubs() -> Result<Duration, Box<dyn Error>> {
    let dir = BenchDir::create("phase6_hubs")?;
    let mut g: DiskMultiGraph<u32, u32, Directed> =
        MultiGraph::with_backend(DiskStorage::new(dir.path()));

    let total_nodes = 10_000u32;
    let nodes: Vec<u32> = (0..total_nodes).collect();
    g.bulk_add_node(&nodes)?;

    let hubs = 500u32;
    let mut initial_edges = Vec::with_capacity((hubs * 13) as usize);
    for h in 0..hubs {
        for k in 0..5u32 {
            initial_edges.push((h, hubs + ((h * 13 + k) % (total_nodes - hubs))));
        }
        for k in 0..8u32 {
            initial_edges.push((hubs + ((h * 17 + k + 500) % (total_nodes - hubs)), h));
        }
    }
    g.bulk_add_edge(&initial_edges)?;
    for h in 0..hubs {
        for k in 5..8u32 {
            let out_nbr = hubs + ((h * 13 + k) % (total_nodes - hubs));
            g.add_edge(&h, &out_nbr)?;
        }
    }

    let t0 = Instant::now();
    for h in 0..hubs {
        g.remove_node(&h)?;
    }
    Ok(t0.elapsed())
}

fn bench_string_churn() -> Result<(Duration, u64, u64), Box<dyn Error>> {
    let dir = BenchDir::create("phase7_churn")?;
    let mut g: DiskMultiGraph<u32, String, Weighted> =
        MultiGraph::with_backend(DiskStorage::new(dir.path()));

    let node_count = 500u32;
    let nodes: Vec<u32> = (0..node_count).collect();
    g.bulk_add_node(&nodes)?;

    let mut peak_bump = 0u64;
    let t0 = Instant::now();
    for round in 0..5u32 {
        let mut batch = Vec::with_capacity(1_000);
        for i in 0..1_000u32 {
            let src = i % node_count;
            let dst = (i * 11 + round + 3) % node_count;
            let len = ((i as usize * 37 + round as usize * 13) % 700) + 400;
            batch.push((src, dst, format!("r{round}-i{i}-{}", "x".repeat(len))));
        }
        g.bulk_add_edge(&batch)?;
        peak_bump = peak_bump.max(read_data_bump_bytes(dir.path())?);
        g.bulk_remove_edge(&batch)?;
    }
    let elapsed = t0.elapsed();
    let final_bump = read_data_bump_bytes(dir.path())?;
    Ok((elapsed, peak_bump, final_bump))
}

#[allow(clippy::cast_precision_loss)]
fn to_mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn main() -> Result<(), Box<dyn Error>> {
    let dir = BenchDir::create("main_graph")?;
    let mut graph: DiskMultiGraph<u32, u32, Directed> =
        MultiGraph::with_backend(DiskStorage::new(dir.path()));

    let node_count = 250_000u32;
    let nodes: Vec<u32> = (0..node_count).collect();

    let t1 = Instant::now();
    graph.bulk_add_node(&nodes)?;
    let d1 = t1.elapsed();
    println!("Phase 1 [bulk_add_node 250k]: {d1:?}");

    let mut edges = Vec::with_capacity(1_000_000);
    for u in 0..node_count {
        for k in 1..=4u32 {
            edges.push((u, (u + k * 97) % node_count));
        }
    }
    let t2 = Instant::now();
    graph.bulk_add_edge(&edges)?;
    let d2 = t2.elapsed();
    println!("Phase 2 [bulk_add_edge 1M (4/node)]: {d2:?}");

    let t3_graph = Instant::now();
    let mut deg_sum = 0usize;
    for u in 0..node_count {
        deg_sum += graph.degree(&u)?;
    }
    let d3_1t_graph = t3_graph.elapsed();
    black_box(deg_sum);
    let (d3_1t, s1) = bench_parallel_degree(&graph, node_count, 1)?;
    let (d3_4t, s4) = bench_parallel_degree(&graph, node_count, 4)?;
    let (d3_8t, s8) = bench_parallel_degree(&graph, node_count, 8)?;
    black_box((s1, s4, s8));
    println!(
        "Phase 3 [degree 250k]: graph_1t={d3_1t_graph:?} | view_1t={d3_1t:?} | view_4t={d3_4t:?} | view_8t={d3_8t:?}"
    );

    let (d4, hits) = bench_contains_edge_string_weights()?;
    black_box(hits);
    println!("Phase 4 [contains_edge 20k String-w]: {d4:?} (hits={hits})");

    let remove_edges: Vec<(u32, u32)> = edges
        .iter()
        .enumerate()
        .filter_map(|(idx, &e)| if idx % 4 < 2 { Some(e) } else { None })
        .collect();
    let t5 = Instant::now();
    graph.bulk_remove_edge(&remove_edges)?;
    let d5 = t5.elapsed();
    println!("Phase 5 [bulk_remove_edge 500k]: {d5:?}");

    let d6 = bench_remove_hubs()?;
    println!("Phase 6 [remove_node 500 hubs deg16]: {d6:?}");

    let (d7, peak_bytes, final_bytes) = bench_string_churn()?;
    println!(
        "Phase 7 [5-round String churn]: {d7:?} | peak data bump: {:.2} MB | final data bump: {:.2} MB",
        to_mb(peak_bytes),
        to_mb(final_bytes)
    );

    Ok(())
}
