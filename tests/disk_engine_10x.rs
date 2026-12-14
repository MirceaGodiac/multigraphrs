use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use multigraphrs::storage::disk_storage::allocator::{AllocatedStruct, Deallocate};
use multigraphrs::storage::disk_storage::disk_node::DiskNode;
use multigraphrs::storage::disk_storage::file_manager::FileManager;
use multigraphrs::storage::disk_storage::super_block::{SUPER_BLOCK_SIZE, SuperBlock};
use multigraphrs::storage::disk_storage::wal::{FileId, WalManager, WalRecord, WalTransaction};
use multigraphrs::{
    Directed, DiskMultiGraph, DiskStorage, MultiGraph, RamMultiGraph, Undirected, Weighted,
    WeightedDirected,
};

fn read_super_block_from_dir(dir: &Path) -> SuperBlock {
    let bytes = fs::read(dir.join("node.bin")).expect("failed to read node.bin");
    let header = bytes
        .get(..SUPER_BLOCK_SIZE)
        .expect("node.bin shorter than superblock");
    SuperBlock::from_bytes(header).expect("failed to decode superblock")
}

// ───────────────────────────────────────────────────────────────────────────
// 1. Bidirectional O(1) coalescing
// ───────────────────────────────────────────────────────────────────────────

#[test]
fn bidirectional_coalescing_reclaims_contiguous_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let (mut fm, _) = FileManager::new(dir.path().join("structure.bin")).unwrap();
    let sb = SuperBlock::new();

    // Case A: left-then-right, middle-last merges 4x128B into one 512B block.
    {
        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);
        let b0 = alloc.allocate_structure(128).unwrap();
        let b1 = alloc.allocate_structure(128).unwrap();
        let b2 = alloc.allocate_structure(128).unwrap();
        let b3 = alloc.allocate_structure(128).unwrap();
        let sentinel = alloc.allocate_structure(128).unwrap();
        assert_eq!([b0, b1, b2, b3, sentinel], [0, 128, 256, 384, 512]);
        assert_eq!(sb.get_bump_structure(), 640);

        // Free outer edges and right pair first, then bridge b1 last.
        alloc.deallocator(&Deallocate::new(b0, 128)).unwrap();
        alloc.deallocator(&Deallocate::new(b2, 128)).unwrap();
        alloc.deallocator(&Deallocate::new(b3, 128)).unwrap();
        alloc.deallocator(&Deallocate::new(b1, 128)).unwrap();

        let coalesced = alloc.allocate_structure(512).unwrap();
        assert_eq!(coalesced, 0);
        assert_eq!(sb.get_bump_structure(), 640);
        alloc.deallocator(&Deallocate::new(sentinel, 128)).unwrap();
        alloc.deallocator(&Deallocate::new(coalesced, 512)).unwrap();
        assert_eq!(sb.get_bump_structure(), 0);
    }

    // Case B: right-then-left coalescing before a live sentinel block.
    {
        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);
        let x = alloc.allocate_structure(128).unwrap();
        let y = alloc.allocate_structure(128).unwrap();
        let sentinel = alloc.allocate_structure(128).unwrap();
        assert_eq!([x, y, sentinel], [0, 128, 256]);

        alloc.deallocator(&Deallocate::new(y, 128)).unwrap();
        alloc.deallocator(&Deallocate::new(x, 128)).unwrap();

        let merged = alloc.allocate_structure(256).unwrap();
        assert_eq!(merged, 0);
        assert_eq!(sb.get_bump_structure(), 384);
    }
}

// ───────────────────────────────────────────────────────────────────────────
// 2. Automatic tail-trimming to bump = 0
// ───────────────────────────────────────────────────────────────────────────

#[test]
fn automatic_tail_trimming_rewinds_bump_to_zero() {
    let dir = tempfile::tempdir().unwrap();

    // Forward structure allocator (min block 128B)
    {
        let (mut fm, _) = FileManager::new(dir.path().join("structure.bin")).unwrap();
        let sb = SuperBlock::new();
        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Structure);

        let b0 = alloc.allocate_structure(128).unwrap();
        let b1 = alloc.allocate_structure(256).unwrap();
        let b2 = alloc.allocate_structure(128).unwrap();
        let b3 = alloc.allocate_structure(512).unwrap();
        assert_eq!(sb.get_bump_structure(), 1024);

        // Partial tail trim once b3 and b2 are freed.
        alloc.deallocator(&Deallocate::new(b2, 128)).unwrap();
        alloc.deallocator(&Deallocate::new(b3, 512)).unwrap();
        assert_eq!(sb.get_bump_structure(), 384);

        // Free b0 (interior), then b1 (now adjacent to tail at 384) -> full trim to 0.
        alloc.deallocator(&Deallocate::new(b0, 128)).unwrap();
        assert_eq!(sb.get_bump_structure(), 384);
        alloc.deallocator(&Deallocate::new(b1, 256)).unwrap();
        assert_eq!(sb.get_bump_structure(), 0);
        assert_eq!(alloc.allocate_structure(128).unwrap(), 0);
    }

    // Reverse structure allocator (min block 128B)
    {
        let (mut fm, _) = FileManager::new(dir.path().join("reverse.bin")).unwrap();
        let sb = SuperBlock::new();
        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Reverse);

        let r0 = alloc.allocate_structure(128).unwrap();
        let r1 = alloc.allocate_structure(256).unwrap();
        assert_eq!(sb.get_bump_reverse(), 384);

        alloc.deallocator(&Deallocate::new(r0, 128)).unwrap();
        alloc.deallocator(&Deallocate::new(r1, 256)).unwrap();
        assert_eq!(sb.get_bump_reverse(), 0);
        assert_eq!(alloc.allocate_structure(128).unwrap(), 0);
    }

    // Weight data allocator (min block 64B)
    {
        let (mut fm, _) = FileManager::new(dir.path().join("data.bin")).unwrap();
        let sb = SuperBlock::new();
        let mut alloc = AllocatedStruct::new(&mut fm, &sb, None, FileId::Data);

        let w0 = alloc.allocate_structure(64).unwrap();
        let w1 = alloc.allocate_structure(128).unwrap();
        let w2 = alloc.allocate_structure(64).unwrap();
        let w3 = alloc.allocate_structure(256).unwrap();
        assert_eq!(sb.get_bump_data(), 512);

        alloc.deallocator(&Deallocate::new(w2, 64)).unwrap();
        alloc.deallocator(&Deallocate::new(w0, 64)).unwrap();
        alloc.deallocator(&Deallocate::new(w3, 256)).unwrap();
        alloc.deallocator(&Deallocate::new(w1, 128)).unwrap();
        assert_eq!(sb.get_bump_data(), 0);
        assert_eq!(alloc.allocate_structure(64).unwrap(), 0);
    }
}

// ───────────────────────────────────────────────────────────────────────────
// 3. 10-round variable-size String weight churn & zero leak
// ───────────────────────────────────────────────────────────────────────────

#[test]
fn weight_churn_ten_rounds_stays_bounded_and_persists() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();

    let node_count = 200u32;
    let mut sentinels = Vec::with_capacity(200);
    let mut first_round_bump = 0u64;
    let mut final_round_bump = 0u64;

    {
        let backend = DiskStorage::<u32, String>::new(&path);
        let mut graph: DiskMultiGraph<u32, String, WeightedDirected> =
            MultiGraph::with_backend(backend);

        let nodes: Vec<u32> = (0..node_count).collect();
        graph.bulk_add_node(&nodes).unwrap();

        for i in 0..node_count {
            let weight = format!("sentinel-{i:03}-{}", "S".repeat((i as usize % 5) * 35 + 16));
            sentinels.push((i, (i + 1) % node_count, weight));
        }
        graph.bulk_add_edge(&sentinels).unwrap();

        for round in 0..10u32 {
            let mut batch = Vec::with_capacity(500);
            for i in 0..500u32 {
                let src = i % node_count;
                let dst = (i * 7 + round + 2) % node_count;
                let pad_len = ((i as usize) * 19 + (round as usize) * 11) % 240 + 20;
                let payload = format!("r{round}-i{i}-{}", "w".repeat(pad_len));
                batch.push((src, dst, payload));
            }

            graph.bulk_add_edge(&batch).unwrap();
            graph.bulk_remove_edge(&batch).unwrap();

            let bump = read_super_block_from_dir(&path).get_bump_data();
            if round == 0 {
                first_round_bump = bump;
            } else if round == 9 {
                final_round_bump = bump;
            }
        }
    }

    assert!(
        final_round_bump <= first_round_bump.saturating_mul(2),
        "weight bump grew excessively across 10 churn rounds: r1={first_round_bump}, r10={final_round_bump}"
    );

    // Reopen and verify all 200 permanent sentinel edges survived verbatim.
    let backend = DiskStorage::<u32, String>::new(&path);
    let graph: DiskMultiGraph<u32, String, WeightedDirected> = MultiGraph::with_backend(backend);
    assert_eq!(graph.node_count(), 200);
    assert_eq!(graph.edge_count(), 200);

    for (src, dst, expected_weight) in &sentinels {
        let nbrs = graph.get_neighbours(src).unwrap();
        assert_eq!(nbrs.len(), 1);
        assert_eq!(nbrs[0].get_target(), dst);
        assert_eq!(nbrs[0].get_weight(), expected_weight);
    }
}

// ───────────────────────────────────────────────────────────────────────────
// 4. Multi-resize inside a single bulk WAL transaction + reopen
// ───────────────────────────────────────────────────────────────────────────

#[test]
fn bulk_add_multi_resize_single_tx_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();

    let mut edges = Vec::with_capacity(450);
    for i in 1..=300u32 {
        edges.push((0u32, i, format!("out-{i}-{}", "a".repeat(i as usize % 80))));
    }
    for i in 1..=150u32 {
        edges.push((i, 0u32, format!("in-{i}-{}", "b".repeat(i as usize % 60))));
    }

    {
        let backend = DiskStorage::<u32, String>::new(&path);
        let mut graph: DiskMultiGraph<u32, String, WeightedDirected> =
            MultiGraph::with_backend(backend);
        let nodes: Vec<u32> = (0..=300).collect();
        graph.bulk_add_node(&nodes).unwrap();
        graph.bulk_add_edge(&edges).unwrap();

        assert_eq!(graph.node_count(), 301);
        assert_eq!(graph.edge_count(), 450);
        assert_eq!(graph.degree(&0).unwrap(), 300);
    }

    // Reopen from disk and validate forward and reverse structures survived cleanly.
    let backend = DiskStorage::<u32, String>::new(&path);
    let mut graph: DiskMultiGraph<u32, String, WeightedDirected> = MultiGraph::with_backend(backend);
    assert_eq!(graph.node_count(), 301);
    assert_eq!(graph.edge_count(), 450);
    assert_eq!(graph.degree(&0).unwrap(), 300);

    let out_nbrs = graph.get_neighbours(&0).unwrap();
    assert_eq!(out_nbrs.len(), 300);
    for i in 1..=300u32 {
        let found = out_nbrs.iter().find(|e| *e.get_target() == i).unwrap();
        assert_eq!(
            *found.get_weight(),
            format!("out-{i}-{}", "a".repeat(i as usize % 80))
        );
    }

    // Removing the hub must also clean up all 150 reverse-indexed incoming edges.
    graph.remove_node(&0).unwrap();
    assert_eq!(graph.node_count(), 300);
    assert_eq!(graph.edge_count(), 0);
    for i in 1..=150u32 {
        assert_eq!(graph.degree(&i).unwrap(), 0);
    }
}

// ───────────────────────────────────────────────────────────────────────────
// 5. WAL zero_mmap overlay, CRC32C arena protection, and OOM guard
// ───────────────────────────────────────────────────────────────────────────

#[test]
fn wal_zero_overlay_crc32c_and_oom_guard() {
    // Subtest A: zero_mmap punches zeroes over prior writes in the same WAL tx overlay.
    let mut tx = WalTransaction::new();
    tx.write_bytes(FileId::Structure, 0, &[0xAA; 128]);
    tx.zero_mmap(FileId::Structure, 32, 96);

    let committed = [0x11u8; 128];
    let mut out = [0u8; 128];
    tx.read_bytes(FileId::Structure, &committed, 0, &mut out)
        .unwrap();
    assert_eq!(&out[..32], &[0xAA; 32]);
    assert_eq!(&out[32..96], &[0x00; 64]);
    assert_eq!(&out[96..128], &[0xAA; 32]);

    // Subtest B: CRC32C covers arena_buf payload bytes (not only record headers).
    let dir = tempfile::tempdir().unwrap();
    let mut tx0 = WalTransaction::new();
    tx0.write_bytes(FileId::Data, 0, b"CLEAN_TX0");
    let mut tx1 = WalTransaction::new();
    tx1.write_bytes(FileId::Data, 64, b"CORRUPT_ME");

    let bytes0 = tx0.serialize();
    let bytes1 = tx1.serialize();
    let mut stream = Vec::with_capacity(bytes0.len() + bytes1.len());
    stream.extend_from_slice(&bytes0);
    stream.extend_from_slice(&bytes1);

    // Offset inside tx1's arena_buf: after 4-byte "WALT" + 8-byte arena_len.
    let tx1_arena_byte = bytes0.len() + 12;
    stream[tx1_arena_byte] ^= 0xFF;

    let wal_path = dir.path().join("wal_crc.log");
    fs::write(&wal_path, &stream).unwrap();
    let mut file = File::open(&wal_path).unwrap();
    let recovered = WalTransaction::deserialize_all(&mut file).unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].arena_buf, b"CLEAN_TX0");

    // Subtest C: malicious arena_len = u64::MAX must be rejected without OOM or panic.
    let bad_path = dir.path().join("wal_oom.log");
    let mut bad_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&bad_path)
        .unwrap();
    bad_file.write_all(b"WALT").unwrap();
    bad_file.write_all(&u64::MAX.to_le_bytes()).unwrap();
    bad_file.write_all(&[0u8; 32]).unwrap();
    bad_file.flush().unwrap();

    assert!(WalTransaction::deserialize_all(&mut bad_file).unwrap().is_empty());
}

// ───────────────────────────────────────────────────────────────────────────
// 6. Atomic single-WAL remove_node across all 4 strategies + reopen
// ───────────────────────────────────────────────────────────────────────────

#[test]
fn atomic_remove_node_directed_and_weighted_directed() {
    // 1. Directed
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        {
            let mut g: DiskMultiGraph<u32, u32, Directed> =
                MultiGraph::with_backend(DiskStorage::new(&path));
            g.bulk_add_node(&[0, 1, 2, 3]).unwrap();
            g.add_edge(&0, &1).unwrap();
            g.add_edge(&1, &1).unwrap();
            g.add_edge(&1, &2).unwrap();
            g.add_edge(&1, &2).unwrap();
            g.add_edge(&1, &3).unwrap();
            g.add_edge(&0, &3).unwrap();

            g.remove_node(&1).unwrap();
            assert_eq!(g.node_count(), 3);
            assert_eq!(g.edge_count(), 1);
            assert!(!g.contains_node(&1).unwrap());
        }
        let g: DiskMultiGraph<u32, u32, Directed> =
            MultiGraph::with_backend(DiskStorage::new(&path));
        assert_eq!(g.node_count(), 3);
        assert_eq!(g.edge_count(), 1);
        assert!(g.contains_edge(&0, &3).unwrap());
        assert!(!g.contains_edge(&0, &1).unwrap());
    }

    // 2. WeightedDirected
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        {
            let mut g: DiskMultiGraph<u32, String, WeightedDirected> =
                MultiGraph::with_backend(DiskStorage::new(&path));
            g.bulk_add_node(&[0, 1, 2, 3]).unwrap();
            g.add_edge(&0, &1, &"in".to_string()).unwrap();
            g.add_edge(&1, &1, &"loop".to_string()).unwrap();
            g.add_edge(&1, &2, &"p1".to_string()).unwrap();
            g.add_edge(&1, &2, &"p2".to_string()).unwrap();
            g.add_edge(&1, &3, &"out".to_string()).unwrap();
            g.add_edge(&0, &3, &"keep".to_string()).unwrap();

            g.remove_node(&1).unwrap();
            assert_eq!(g.node_count(), 3);
            assert_eq!(g.edge_count(), 1);
        }
        let g: DiskMultiGraph<u32, String, WeightedDirected> =
            MultiGraph::with_backend(DiskStorage::new(&path));
        assert_eq!(g.node_count(), 3);
        assert_eq!(g.edge_count(), 1);
        let nbrs = g.get_neighbours(&0).unwrap();
        assert_eq!(nbrs.len(), 1);
        assert_eq!(*nbrs[0].get_target(), 3);
        assert_eq!(nbrs[0].get_weight(), "keep");
    }
}

#[test]
fn atomic_remove_node_undirected_and_weighted() {
    // 3. Undirected
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        {
            let mut g: DiskMultiGraph<u32, u32, Undirected> =
                MultiGraph::with_backend(DiskStorage::new(&path));
            g.bulk_add_node(&[0, 1, 2, 3]).unwrap();
            g.add_edge(&0, &1).unwrap();
            g.add_edge(&1, &1).unwrap();
            g.add_edge(&1, &2).unwrap();
            g.add_edge(&1, &2).unwrap();
            g.add_edge(&1, &3).unwrap();
            g.add_edge(&0, &3).unwrap();

            g.remove_node(&1).unwrap();
            assert_eq!(g.node_count(), 3);
            assert_eq!(g.edge_count(), 2);
        }
        let g: DiskMultiGraph<u32, u32, Undirected> =
            MultiGraph::with_backend(DiskStorage::new(&path));
        assert_eq!(g.node_count(), 3);
        assert_eq!(g.edge_count(), 2);
        assert!(g.contains_edge(&0, &3).unwrap());
        assert!(g.contains_edge(&3, &0).unwrap());
        assert_eq!(g.degree(&2).unwrap(), 0);
    }

    // 4. Weighted (undirected)
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        {
            let mut g: DiskMultiGraph<u32, String, Weighted> =
                MultiGraph::with_backend(DiskStorage::new(&path));
            g.bulk_add_node(&[0, 1, 2, 3]).unwrap();
            g.add_edge(&0, &1, &"in".to_string()).unwrap();
            g.add_edge(&1, &1, &"loop".to_string()).unwrap();
            g.add_edge(&1, &2, &"p1".to_string()).unwrap();
            g.add_edge(&1, &2, &"p2".to_string()).unwrap();
            g.add_edge(&1, &3, &"out".to_string()).unwrap();
            g.add_edge(&0, &3, &"survive".to_string()).unwrap();

            g.remove_node(&1).unwrap();
            assert_eq!(g.node_count(), 3);
            assert_eq!(g.edge_count(), 2);
        }
        let g: DiskMultiGraph<u32, String, Weighted> =
            MultiGraph::with_backend(DiskStorage::new(&path));
        assert_eq!(g.node_count(), 3);
        assert_eq!(g.edge_count(), 2);
        let n0 = g.get_neighbours(&0).unwrap();
        let n3 = g.get_neighbours(&3).unwrap();
        assert_eq!(n0.len(), 1);
        assert_eq!(n3.len(), 1);
        assert_eq!(n0[0].get_weight(), "survive");
        assert_eq!(n3[0].get_weight(), "survive");
        assert_eq!(g.get_neighbours(&2).unwrap().len(), 0);
    }
}

// ───────────────────────────────────────────────────────────────────────────
// 7. 8-thread concurrent reads via DiskReadView
// ───────────────────────────────────────────────────────────────────────────

#[test]
fn concurrent_eight_thread_disk_read_view() {
    let dir = tempfile::tempdir().unwrap();
    let backend = DiskStorage::<u32, String>::new(dir.path());
    let mut graph: DiskMultiGraph<u32, String, WeightedDirected> =
        MultiGraph::with_backend(backend);

    let nodes: Vec<u32> = (0..200).collect();
    graph.bulk_add_node(&nodes).unwrap();

    let mut edges = Vec::with_capacity(1000);
    for u in 0..200u32 {
        for off in 1..=5u32 {
            let v = (u + off) % 200;
            edges.push((u, v, format!("w-{u}-{v}")));
        }
    }
    graph.bulk_add_edge(&edges).unwrap();

    let view = graph.read_view();
    std::thread::scope(|s| {
        for tid in 0..8u32 {
            s.spawn(move || {
                assert_eq!(view.node_count().unwrap(), 200);
                assert_eq!(view.edge_count().unwrap(), 1000);

                for step in 0..200u32 {
                    let u = (step + tid * 29) % 200;
                    assert!(view.contains_node(&u));
                    assert_eq!(view.degree(&u).unwrap(), 5);

                    let expected_target = (u + 1) % 200;
                    let missing_target = (u + 10) % 200;
                    assert!(view.contains_edge(&u, &expected_target).unwrap());
                    assert!(!view.contains_edge(&u, &missing_target).unwrap());

                    let nbrs = view.get_neighbours(&u).unwrap();
                    assert_eq!(nbrs.len(), 5);
                    for off in 1..=5u32 {
                        let v = (u + off) % 200;
                        let found = nbrs.iter().find(|e| *e.get_target() == v).unwrap();
                        assert_eq!(*found.get_weight(), format!("w-{u}-{v}"));
                    }

                    let iter_edges: Vec<_> = view.get_edges(u64::from(u)).unwrap().collect();
                    assert_eq!(iter_edges.len(), 5);
                }
            });
        }
    });
}

// ───────────────────────────────────────────────────────────────────────────
// 8. Live Seqlock concurrency stress test (no torn reads)
// ───────────────────────────────────────────────────────────────────────────

const fn make_seqlock_node(v: u64) -> DiskNode {
    DiskNode {
        sequence: 0,
        node_idx: v,
        list_edges_offset: v * 64 + 128,
        number_of_edges: v,
        list_reverse_edges_offset: v * 128 + 256,
        number_of_reverse_edges: v + 1,
        capacity: 1024,
        reverse_capacity: 2048,
    }
}

#[test]
fn live_seqlock_concurrency_stress() {
    let dir = tempfile::tempdir().unwrap();
    let (fm, _) = FileManager::new(dir.path().join("node.bin")).unwrap();
    let slot_offset = SUPER_BLOCK_SIZE as u64;

    fm.write_disk_node_seqlock(slot_offset, &make_seqlock_node(1))
        .unwrap();

    let done = AtomicBool::new(false);

    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    let node = fm.read_disk_node_seqlock(slot_offset).unwrap();
                    let v = node.node_idx;
                    assert!(v >= 1);
                    assert_eq!(node.list_edges_offset, v * 64 + 128);
                    assert_eq!(node.number_of_edges, v);
                    assert_eq!(node.list_reverse_edges_offset, v * 128 + 256);
                    assert_eq!(node.number_of_reverse_edges, v + 1);
                    assert_eq!(node.capacity, 1024);
                    assert_eq!(node.reverse_capacity, 2048);
                }
            });
        }

        for v in 2..=50_000u64 {
            fm.write_disk_node_seqlock(slot_offset, &make_seqlock_node(v))
                .unwrap();
        }
        done.store(true, Ordering::Release);
    });
}

// ───────────────────────────────────────────────────────────────────────────
// 10. Regression coverage from Claude Fable review fixes
// ───────────────────────────────────────────────────────────────────────────

#[test]
fn empty_string_key_and_subsequent_keys_persist_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();

    {
        let mut g: DiskMultiGraph<String, u32, Directed> =
            MultiGraph::with_backend(DiskStorage::new(&path));
        g.add_node(String::new()).unwrap();
        g.add_node("alpha".to_string()).unwrap();
        g.add_node("beta".to_string()).unwrap();
        g.add_edge(&String::new(), &"alpha".to_string()).unwrap();
        g.add_edge(&"alpha".to_string(), &"beta".to_string())
            .unwrap();
    }

    {
        let mut g: DiskMultiGraph<String, u32, Directed> =
            MultiGraph::with_backend(DiskStorage::new(&path));
        assert_eq!(g.node_count(), 3);
        assert_eq!(g.edge_count(), 2);
        assert!(g.contains_node(&String::new()).unwrap());
        assert!(g.contains_node(&"alpha".to_string()).unwrap());
        assert!(g.contains_node(&"beta".to_string()).unwrap());
        assert!(g.contains_edge(&String::new(), &"alpha".to_string()).unwrap());
        assert!(g.contains_edge(&"alpha".to_string(), &"beta".to_string()).unwrap());

        g.remove_node(&String::new()).unwrap();
    }

    let g: DiskMultiGraph<String, u32, Directed> = MultiGraph::with_backend(DiskStorage::new(&path));
    assert_eq!(g.node_count(), 2);
    assert_eq!(g.edge_count(), 1);
    assert!(!g.contains_node(&String::new()).unwrap());
    assert!(g.contains_node(&"alpha".to_string()).unwrap());
    assert!(g.contains_node(&"beta".to_string()).unwrap());
    assert!(g.contains_edge(&"alpha".to_string(), &"beta".to_string()).unwrap());
}

#[test]
fn ram_and_disk_bulk_remove_missing_edge_parity() {
    let dir = tempfile::tempdir().unwrap();
    let mut ram = <RamMultiGraph<u32, String, WeightedDirected>>::new();
    let mut disk: DiskMultiGraph<u32, String, WeightedDirected> =
        MultiGraph::with_backend(DiskStorage::new(dir.path()));

    ram.bulk_add_node(&[0, 1, 2]).unwrap();
    disk.bulk_add_node(&[0, 1, 2]).unwrap();

    ram.add_edge(&0, &1, &"keep".to_string()).unwrap();
    disk.add_edge(&0, &1, &"keep".to_string()).unwrap();

    let missing = [(0, 1, "missing".to_string())];
    ram.bulk_remove_edge(&missing).unwrap();
    disk.bulk_remove_edge(&missing).unwrap();

    ram.remove_node(&1).unwrap();
    disk.remove_node(&1).unwrap();

    assert_eq!(ram.node_count(), 2);
    assert_eq!(disk.node_count(), 2);
    assert_eq!(ram.edge_count(), 0);
    assert_eq!(disk.edge_count(), 0);
    assert_eq!(ram.degree(&0).unwrap(), 0);
    assert_eq!(disk.degree(&0).unwrap(), 0);
}

#[test]
fn wal_rotation_checkpoint_and_torn_old_wal_rejected() {
    // Part A: rotation sets sticky checkpoint flag and rolls wal.bin -> old_wal.bin.
    {
        let dir_a = tempfile::tempdir().unwrap();
        let mut wal = WalManager::new(dir_a.path().to_path_buf()).unwrap();
        wal.start(128).unwrap();

        let mut tx = WalTransaction::new();
        tx.write_bytes(FileId::Data, 0, &[0xAB; 80]);

        let mut rotated_seen = false;
        for _ in 0..8 {
            if wal.commit(&tx).unwrap() {
                rotated_seen = true;
                break;
            }
        }
        assert!(rotated_seen, "expected WAL rotation above 128-byte limit");
        assert!(dir_a.path().join("old_wal.bin").exists());
        assert!(wal.take_checkpoint_needed());
        assert!(!wal.take_checkpoint_needed());
    }

    // Part B: corrupt/torn tail in old_wal.bin while wal.bin is non-empty is rejected.
    {
        let dir_b = tempfile::tempdir().unwrap();
        let path_b = dir_b.path();

        let (mut fm_node, _) = FileManager::new(path_b.join("node.bin")).unwrap();
        let (mut fm_struct, _) = FileManager::new(path_b.join("structure.bin")).unwrap();
        let (mut fm_rev, _) = FileManager::new(path_b.join("reverse_structure.bin")).unwrap();
        let (mut fm_data, _) = FileManager::new(path_b.join("data.bin")).unwrap();
        let (mut fm_nid, _) = FileManager::new(path_b.join("node_id.bin")).unwrap();
        let (mut fm_nval, _) = FileManager::new(path_b.join("node_id_data.bin")).unwrap();

        let mut tx_old = WalTransaction::new();
        tx_old.write_bytes(FileId::Node, 0, &[1u8; 8]);
        let mut old_bytes = tx_old.serialize();
        old_bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0x00]);
        fs::write(path_b.join("old_wal.bin"), old_bytes).unwrap();

        let mut tx_cur = WalTransaction::new();
        tx_cur.write_bytes(FileId::Data, 0, &[2u8; 8]);
        fs::write(path_b.join("wal.bin"), tx_cur.serialize()).unwrap();

        let mut wal_mgr = WalManager::new(path_b.to_path_buf()).unwrap();
        let res = wal_mgr.replay(
            &mut fm_node,
            &mut fm_struct,
            &mut fm_rev,
            &mut fm_data,
            &mut fm_nid,
            &mut fm_nval,
        );
        assert!(res.is_err(), "torn old_wal.bin must error when wal.bin is non-empty");
        assert!(path_b.join("old_wal.bin").exists());
        assert!(path_b.join("wal.bin").exists());
    }

    // Part C: single WAL tx combines graph + dictionary records for add_node and remove_node.
    {
        let dir_c = tempfile::tempdir().unwrap();
        let path_c = dir_c.path().to_path_buf();

        {
            let mut g: DiskMultiGraph<String, String, WeightedDirected> =
                MultiGraph::with_backend(DiskStorage::new(&path_c));
            g.add_node("a".to_string()).unwrap();
            g.add_node("b".to_string()).unwrap();
        }

        {
            let mut g: DiskMultiGraph<String, String, WeightedDirected> =
                MultiGraph::with_backend(DiskStorage::new(&path_c));
            g.add_node("c".to_string()).unwrap();
            g.remove_node(&"a".to_string()).unwrap();
        }

        let mut wal_file = File::open(path_c.join("wal.bin")).unwrap();
        let txns = WalTransaction::deserialize_all(&mut wal_file).unwrap();
        assert_eq!(txns.len(), 2);

        for tx in &txns {
            let has_node = tx.records.iter().any(|r| {
                matches!(
                    r,
                    WalRecord::Write {
                        file_id: FileId::Node,
                        ..
                    }
                )
            });
            let has_dict = tx.records.iter().any(|r| {
                matches!(
                    r,
                    WalRecord::Write {
                        file_id: FileId::NodeId,
                        ..
                    }
                )
            });
            assert!(has_node, "expected FileId::Node record in single tx");
            assert!(has_dict, "expected FileId::NodeId record in single tx");
        }
    }
}
