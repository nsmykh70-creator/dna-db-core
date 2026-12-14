// SPDX-License-Identifier: AGPL-3.0-only
//! v4.5 group commit: concurrent Strict-mode writers share pipelined fsync
//! rounds (the mutation gate is released during the durability wait).
//! Correctness contract under test: every write that returned Ok must be
//! durable and readable after reopen, WAL replay stays atomic per batch, and
//! interleaved single puts + batches never lose or corrupt keys.

use dna_db_core::engine::{Engine, EngineConfig};
use dna_db_core::wal::SyncMode;
use std::sync::Arc;

static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn cfg(dir: std::path::PathBuf) -> EngineConfig {
    EngineConfig {
        dir_path: dir,
        sync_mode: SyncMode::Strict,
        ..EngineConfig::default()
    }
}

fn fresh_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "dna_gc_{}_{}_{}",
        tag,
        std::process::id(),
        TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn count_keys(engine: &Arc<Engine>, prefix: &str) -> usize {
    engine.scan_prefix(prefix.as_bytes()).unwrap().len()
}

#[test]
fn concurrent_strict_writers_all_acked_survive_reopen() {
    let dir = fresh_dir("mt");
    const THREADS: usize = 8;
    const PER_THREAD: usize = 250;
    let engine = Arc::new(Engine::open(cfg(dir.clone())).unwrap());
    let mut handles = Vec::new();
    for t in 0..THREADS {
        let e = engine.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..PER_THREAD {
                let key = format!("gc:t{}:{}", t, i);
                let val = format!("v{}-{}", t, i);
                e.put(key.as_bytes(), val.as_bytes())
                    .unwrap_or_else(|err| panic!("put must ack: {err}"));
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(
        count_keys(&engine, "gc:"),
        THREADS * PER_THREAD,
        "all acked puts visible before close"
    );
    drop(engine);
    let engine = Engine::open(cfg(dir)).unwrap();
    assert_eq!(
        count_keys(&engine, "gc:"),
        THREADS * PER_THREAD,
        "all acked puts durable across reopen (group commit rounds)"
    );
}

#[test]
fn concurrent_batches_and_puts_interleave_atomically() {
    let dir = fresh_dir("mix");
    const BATCHES: usize = 8;
    const BATCH_SIZE: usize = 100;
    const PUTS: usize = 400;
    let engine = Arc::new(Engine::open(cfg(dir.clone())).unwrap());
    let mut handles = Vec::new();
    for b in 0..BATCHES {
        let e = engine.clone();
        handles.push(std::thread::spawn(move || {
            for chunk in 0..(BATCH_SIZE / 10) {
                let ops: Vec<(dna_db_core::wal::WalOp, Vec<u8>, Option<Vec<u8>>)> = (0..10)
                    .map(|j| {
                        (
                            dna_db_core::wal::WalOp::Put,
                            format!("mix:b{}:{}", b, chunk * 10 + j).into_bytes(),
                            Some(format!("bv{}", b).into_bytes()),
                        )
                    })
                    .collect();
                e.write_batch(&ops)
                    .unwrap_or_else(|err| panic!("write_batch must ack: {err}"));
            }
        }));
    }
    for p in 0..PUTS {
        let e = engine.clone();
        handles.push(std::thread::spawn(move || {
            e.put(format!("mix:p{}", p).as_bytes(), b"pv").unwrap();
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let expected = BATCHES * BATCH_SIZE + PUTS;
    assert_eq!(
        count_keys(&engine, "mix:"),
        expected,
        "all acked writes visible before close"
    );
    drop(engine);
    let engine = Engine::open(cfg(dir)).unwrap();
    assert_eq!(
        count_keys(&engine, "mix:"),
        expected,
        "acked writes durable across reopen (batches replay atomically)"
    );
}

#[test]
fn simultaneous_round_cover_all_writers() {
    // All threads hit wait_synced at the same moment: one fsync round must
    // cover every writer (the pipelined-rounds loop must never skip a
    // follower whose offset the current round's target left behind).
    let dir = fresh_dir("round");
    const THREADS: usize = 16;
    let engine = Arc::new(Engine::open(cfg(dir.clone())).unwrap());
    let barrier = Arc::new(std::sync::Barrier::new(THREADS));
    let mut handles = Vec::new();
    for t in 0..THREADS {
        let e = engine.clone();
        let b = barrier.clone();
        handles.push(std::thread::spawn(move || {
            b.wait();
            e.put(format!("rd:t{}", t).as_bytes(), b"rv").unwrap();
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(count_keys(&engine, "rd:"), THREADS);
    drop(engine);
    let engine = Engine::open(cfg(dir)).unwrap();
    assert_eq!(
        count_keys(&engine, "rd:"),
        THREADS,
        "every writer of the simultaneous round is durable"
    );
}
