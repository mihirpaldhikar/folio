/*
 * Copyright (c) Mihir Paldhikar
 *
 * Permission is hereby granted, free of charge, to any person obtaining a copy
 * of this software and associated documentation files (the “Software”), to deal
 * in the Software without restriction, including without limitation the rights
 * to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
 * copies of the Software, and to permit persons to whom the Software is
 * furnished to do so, subject to the following conditions:
 *
 * The above copyright notice and this permission notice shall be included in all
 * copies or substantial portions of the Software.
 *
 * THE SOFTWARE IS PROVIDED “AS IS”, WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
 * IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
 * FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
 * AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
 * LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
 * OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
 * SOFTWARE.
 */

use std::hint::black_box;
use std::time::Duration;

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use storage::{DataStore, MemoryStore, TreeKind};

const TREE: &str = "bench";

fn new_store() -> DataStore<MemoryStore> {
    let mut store = DataStore::open(MemoryStore::new(), 1024).unwrap();
    store.create_tree(TREE, TreeKind::Table).unwrap();
    store
}

fn make_keys(n: usize, distinct_heads: bool) -> Vec<[u8; 8]> {
    (0..n)
        .map(|i| {
            let v = if distinct_heads {
                (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
            } else {
                i as u64
            };
            v.to_be_bytes()
        })
        .collect()
}

fn shuffle_keys(keys: &[[u8; 8]]) -> Vec<[u8; 8]> {
    let mut out = keys.to_vec();
    let mut rng = 0x1234_5678_9ABC_DEF0u64;
    for i in (1..out.len()).rev() {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        let j = (rng >> 32) as usize % (i + 1);
        out.swap(i, j);
    }
    out
}

fn build_store(keys: &[[u8; 8]]) -> DataStore<MemoryStore> {
    let mut store = new_store();
    for k in keys {
        store.insert(TREE, k, k).unwrap();
    }
    store
}

fn bench_get(c: &mut Criterion) {
    let mut group = c.benchmark_group("btree_get");

    for n in [20_000usize, 100_000] {
        for distinct_heads in [true, false] {
            let keys = make_keys(n, distinct_heads);
            let store = build_store(&keys);
            let hit_queries = shuffle_keys(&keys);
            let miss_queries: Vec<[u8; 8]> = hit_queries
                .iter()
                .map(|k| {
                    let mut m = *k;
                    m[7] ^= 0xFF;
                    m
                })
                .collect();

            let label = if distinct_heads {
                "distinct"
            } else {
                "colliding"
            };
            group.throughput(Throughput::Elements(1));

            let mut idx = 0usize;
            group.bench_with_input(BenchmarkId::new(format!("hit_{label}"), n), &n, |b, _| {
                b.iter(|| {
                    let k = &hit_queries[idx % hit_queries.len()];
                    idx = idx.wrapping_add(1);
                    black_box(store.get_ref(black_box(TREE), black_box(k)).unwrap());
                });
            });

            let mut idx = 0usize;
            group.bench_with_input(BenchmarkId::new(format!("miss_{label}"), n), &n, |b, _| {
                b.iter(|| {
                    let k = &miss_queries[idx % miss_queries.len()];
                    idx = idx.wrapping_add(1);
                    black_box(store.get_ref(black_box(TREE), black_box(k)).unwrap());
                });
            });
        }
    }

    group.finish();
}

fn bench_insert(c: &mut Criterion) {
    let mut group = c.benchmark_group("btree_insert");
    let n = 20_000usize;
    group.throughput(Throughput::Elements(n as u64));
    group.measurement_time(Duration::from_secs(9));

    let seq_keys = make_keys(n, false);
    let rand_keys = make_keys(n, true);

    group.bench_function("sequential_20k", |b| {
        b.iter_batched(
            new_store,
            |mut store| {
                for k in &seq_keys {
                    store.insert(TREE, black_box(k), black_box(k)).unwrap();
                }
                black_box(store);
            },
            BatchSize::LargeInput,
        );
    });

    group.bench_function("hashed_20k", |b| {
        b.iter_batched(
            new_store,
            |mut store| {
                for k in &rand_keys {
                    store.insert(TREE, black_box(k), black_box(k)).unwrap();
                }
                black_box(store);
            },
            BatchSize::LargeInput,
        );
    });

    group.finish();
}

fn bench_scan(c: &mut Criterion) {
    let mut group = c.benchmark_group("btree_scan");
    let n = 20_000usize;
    let keys = make_keys(n, true);
    let store = build_store(&keys);

    let mut sorted = keys.clone();
    sorted.sort();

    group.throughput(Throughput::Elements(n as u64));
    group.bench_function("full_iter_20k", |b| {
        b.iter(|| {
            let mut count = 0usize;
            for entry in store.iter(TREE).unwrap() {
                let (k, v) = entry.unwrap();
                black_box((k, v));
                count += 1;
            }
            black_box(count)
        });
    });

    let start = &sorted[n / 2];
    let end = &sorted[n / 2 + 100];
    group.throughput(Throughput::Elements(100));
    group.bench_function("range_scan_100", |b| {
        b.iter(|| {
            let mut count = 0usize;
            for entry in store
                .scan(TREE, black_box(start.as_slice())..black_box(end.as_slice()))
                .unwrap()
            {
                let (k, v) = entry.unwrap();
                black_box((k, v));
                count += 1;
            }
            black_box(count)
        });
    });

    group.finish();
}

fn bench_delete(c: &mut Criterion) {
    let mut group = c.benchmark_group("btree_delete");
    let n = 20_000usize;
    let keys = make_keys(n, true);
    let del_order = shuffle_keys(&keys);

    group.throughput(Throughput::Elements(n as u64));
    group.bench_function("random_delete_20k", |b| {
        b.iter_batched(
            || build_store(&keys),
            |mut store| {
                for k in &del_order {
                    black_box(store.delete(TREE, black_box(k)).unwrap());
                }
                black_box(store);
            },
            BatchSize::LargeInput,
        );
    });

    group.finish();
}

criterion_group!(benches, bench_get, bench_insert, bench_scan, bench_delete);
criterion_main!(benches);
