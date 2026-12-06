//! Minimal, hand-run Criterion benchmark for `RecallStore::open` (#3490).
//!
//! Measures the reopen path only: full records/vectors parse plus reload of
//! a VALID persisted HNSW graph (the manifest embedder_id/dimension match, so
//! no rebuild). Warm file system — the seeded files were just written by this
//! process and are re-opened repeatedly, so page cache is hot. A cold-start
//! variant would need explicit cache eviction and is deliberately NOT claimed
//! here.
//!
//! Run with:
//!   cargo bench -p octos-memory --bench recall_open
//!
//! This bench is measurement only: no safety assertions, no CI gate.

use std::path::PathBuf;
use std::time::Duration;

use chrono::Utc;
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use octos_memory::{RecallConfig, RecallStore, Record, RecordKind};

/// Deterministic pseudo-random vector (xorshift) — avoids any embedder.
fn bench_vector(seed: u64, dimension: usize) -> Vec<f32> {
    let mut x = seed | 1;
    (0..dimension)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x as f32 / u64::MAX as f32) * 2.0 - 1.0
        })
        .collect()
}

fn seed_dir(count: usize, config: &RecallConfig) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("octos-recall-open-bench-{count}"));
    let _ = std::fs::remove_dir_all(&dir);
    let store = RecallStore::open(&dir, config.clone()).expect("seed open");
    let mut records = Vec::with_capacity(count);
    let mut vectors = Vec::with_capacity(count);
    for i in 0..count {
        let id = format!("doc:bench:{i}");
        records.push(Record::new(
            id,
            RecordKind::Document,
            "bench",
            Utc::now(),
            format!("bench record {i}"),
            format!("bench abstract {i} for recall open benchmark"),
        ));
        vectors.push(Some(bench_vector(i as u64 + 1, config.dimension)));
    }
    store
        .upsert(records, vectors)
        .expect("seed upsert must succeed");
    // Persist the graph so reopen reloads it instead of rebuilding.
    store.persist_index().expect("seed persist_index");
    drop(store);
    dir
}

fn bench_reopen(c: &mut Criterion) {
    let config = RecallConfig {
        dimension: octos_memory::DEFAULT_RECALL_DIMENSION,
        embedder_id: "bench/xorshift".to_string(),
        ..Default::default()
    };
    let mut group = c.benchmark_group("recall_open_warm_reopen");
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(15));
    for count in [1_000usize, 5_000, 15_000] {
        let dir = seed_dir(count, &config);
        group.bench_with_input(BenchmarkId::from_parameter(count), &dir, |b, dir| {
            b.iter(|| {
                let store = RecallStore::open(dir, config.clone()).expect("reopen");
                let stats = store.stats();
                assert_eq!(stats.records, count, "reopen must load all records");
                assert!(
                    stats.graph_persisted,
                    "reopen must reuse the persisted graph"
                );
                drop(store);
            });
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
    group.finish();
}

criterion_group!(benches, bench_reopen);
criterion_main!(benches);
