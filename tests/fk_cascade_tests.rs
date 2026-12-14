// SPDX-License-Identifier: AGPL-3.0-only
//! v4.5 foreign-key execution tests: transitive ON DELETE CASCADE
//! (multi-level), RESTRICT on delete, UPDATE-side checks on both sides
//! (child → parent existence, parent → referenced value change), NULL FK
//! updates, self-referencing tables.

use dna_db_core::engine::{Engine, EngineConfig};
use dna_db_core::sql_engine::SqlEngine;
use dna_db_core::wal::SyncMode;
use std::sync::Arc;

static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn cfg() -> EngineConfig {
    EngineConfig {
        dir_path: std::env::temp_dir().join(format!(
            "dna_fk_{}_{}_{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )),
        sync_mode: SyncMode::Batched,
        ..EngineConfig::default()
    }
}

fn setup() -> (Arc<Engine>, SqlEngine) {
    let engine = Engine::open(cfg()).unwrap();
    let sql = SqlEngine::new(engine.clone());
    (engine, sql)
}

fn three_level_cascade(sql: &SqlEngine) {
    sql.execute("CREATE TABLE chr_grand (id INT, name TEXT, PRIMARY KEY (id))")
        .unwrap();
    sql.execute(
        "CREATE TABLE chr_mid (id INT, gid INT REFERENCES chr_grand(id) ON DELETE CASCADE, PRIMARY KEY (id))",
    )
    .unwrap();
    sql.execute(
        "CREATE TABLE chr_low (id INT, mid_id INT REFERENCES chr_mid(id) ON DELETE CASCADE, PRIMARY KEY (id))",
    )
    .unwrap();
    sql.execute("INSERT INTO chr_grand (id, name) VALUES (1, 'g1'), (2, 'g2')")
        .unwrap();
    sql.execute("INSERT INTO chr_mid (id, gid) VALUES (10, 1), (11, 1), (12, 2)")
        .unwrap();
    sql.execute("INSERT INTO chr_low (id, mid_id) VALUES (100, 10), (101, 11), (102, 12)")
        .unwrap();
}

#[test]
fn cascade_is_transitive_over_two_levels() {
    let (_, sql) = setup();
    three_level_cascade(&sql);
    let res = sql.execute("DELETE FROM chr_grand WHERE id = 1").unwrap();
    // 1 grandparent deleted; 2 mids + 2 lows cascaded.
    let row = &res.rows[0];
    assert_eq!(
        row.get("deleted").map(|v| v.to_string()).as_deref(),
        Some("1"),
        "deleted count: {:?}",
        row
    );
    assert_eq!(
        row.get("cascaded").map(|v| v.to_string()).as_deref(),
        Some("4"),
        "cascaded count: {:?}",
        row
    );
    for (tbl, id) in [("chr_grand", 1), ("chr_mid", 10), ("chr_mid", 11), ("chr_low", 100), ("chr_low", 101)] {
        let res = sql
            .execute(&format!("SELECT COUNT(*) AS c FROM {} WHERE id = {}", tbl, id))
            .unwrap();
        assert!(
            res.rows[0].get("c").map(|v| v.to_string()).as_deref() == Some("0"),
            "{} id {} must be gone: {:?}",
            tbl,
            id,
            res.rows[0]
        );
    }
    // Unrelated branches survive.
    for (tbl, id) in [("chr_grand", 2), ("chr_mid", 12), ("chr_low", 102)] {
        let res = sql
            .execute(&format!("SELECT COUNT(*) AS c FROM {} WHERE id = {}", tbl, id))
            .unwrap();
        assert!(
            res.rows[0].get("c").map(|v| v.to_string()).as_deref() == Some("1"),
            "{} id {} must survive: {:?}",
            tbl,
            id,
            res.rows[0]
        );
    }
}

#[test]
fn restrict_blocks_delete_of_referenced_row() {
    let (_, sql) = setup();
    sql.execute("CREATE TABLE chr_par (id INT, PRIMARY KEY (id))")
        .unwrap();
    // No ON DELETE clause → MySQL default RESTRICT/NO ACTION.
    sql.execute(
        "CREATE TABLE chr_chi (id INT, pid INT REFERENCES chr_par(id), PRIMARY KEY (id))",
    )
    .unwrap();
    sql.execute("INSERT INTO chr_par (id) VALUES (1), (2)").unwrap();
    sql.execute("INSERT INTO chr_chi (id, pid) VALUES (50, 1)").unwrap();
    let err = sql
        .execute("DELETE FROM chr_par WHERE id = 1")
        .unwrap_err();
    assert!(
        err.contains("RESTRICT violation") && err.contains("chr_chi"),
        "unexpected error: {err}"
    );
    // The unreferenced parent still deletes fine.
    sql.execute("DELETE FROM chr_par WHERE id = 2").unwrap();
}

#[test]
fn update_child_fk_requires_parent_row() {
    let (_, sql) = setup();
    sql.execute("CREATE TABLE chr_par (id INT, PRIMARY KEY (id))")
        .unwrap();
    sql.execute(
        "CREATE TABLE chr_chi (id INT, pid INT REFERENCES chr_par(id), PRIMARY KEY (id))",
    )
    .unwrap();
    sql.execute("INSERT INTO chr_par (id) VALUES (1)").unwrap();
    sql.execute("INSERT INTO chr_chi (id, pid) VALUES (50, 1)").unwrap();
    let err = sql
        .execute("UPDATE chr_chi SET pid = 999 WHERE id = 50")
        .unwrap_err();
    assert!(
        err.contains("FK violation") && err.contains("999"),
        "unexpected error: {err}"
    );
    // A valid parent value updates fine; NULL passes (MySQL semantics).
    sql.execute("UPDATE chr_chi SET pid = NULL WHERE id = 50").unwrap();
    sql.execute("UPDATE chr_chi SET pid = 1 WHERE id = 50").unwrap();
}

#[test]
fn update_parent_referenced_value_is_restrict() {
    let (_, sql) = setup();
    sql.execute("CREATE TABLE chr_par (id INT, PRIMARY KEY (id))")
        .unwrap();
    sql.execute(
        "CREATE TABLE chr_chi (id INT, pid INT REFERENCES chr_par(id), PRIMARY KEY (id))",
    )
    .unwrap();
    sql.execute("INSERT INTO chr_par (id) VALUES (1), (3)").unwrap();
    sql.execute("INSERT INTO chr_chi (id, pid) VALUES (50, 1)").unwrap();
    let err = sql
        .execute("UPDATE chr_par SET id = 5 WHERE id = 1")
        .unwrap_err();
    assert!(
        err.contains("RESTRICT violation"),
        "unexpected error: {err}"
    );
    // Updating an unreferenced parent row is fine.
    sql.execute("UPDATE chr_par SET id = 3 WHERE id = 3").unwrap();
}

#[test]
fn self_referencing_cascade_deletes_subtree() {
    let (_, sql) = setup();
    sql.execute(
        "CREATE TABLE chr_emp (id INT, mgr_id INT REFERENCES chr_emp(id) ON DELETE CASCADE, PRIMARY KEY (id))",
    )
    .unwrap();
    sql.execute("INSERT INTO chr_emp (id, mgr_id) VALUES (1, NULL), (2, 1), (3, 2), (4, 1)")
        .unwrap();
    // Deleting the CEO cascades through managers to their reports.
    sql.execute("DELETE FROM chr_emp WHERE id = 1").unwrap();
    let res = sql.execute("SELECT COUNT(*) AS c FROM chr_emp").unwrap();
    assert!(
        res.rows[0].get("c").map(|v| v.to_string()).as_deref() == Some("0"),
        "whole subtree must be gone: {:?}",
        res.rows[0]
    );
}

#[test]
fn fk_checks_survive_reopen() {
    let dir = cfg().dir_path;
    let reopen_cfg = || EngineConfig {
        dir_path: dir.clone(),
        sync_mode: SyncMode::Strict,
        ..EngineConfig::default()
    };
    {
        let engine = Engine::open(reopen_cfg()).unwrap();
        let sql = SqlEngine::new(engine.clone());
        sql.execute("CREATE TABLE chr_par (id INT, PRIMARY KEY (id))")
            .unwrap();
        sql.execute(
            "CREATE TABLE chr_chi (id INT, pid INT REFERENCES chr_par(id) ON DELETE CASCADE, PRIMARY KEY (id))",
        )
        .unwrap();
        sql.execute("INSERT INTO chr_par (id) VALUES (1)").unwrap();
        sql.execute("INSERT INTO chr_chi (id, pid) VALUES (50, 1)").unwrap();
        drop(sql);
        drop(engine);
    }
    let engine = Engine::open(reopen_cfg()).unwrap();
    let sql = SqlEngine::new(engine.clone());
    sql.execute("DELETE FROM chr_par WHERE id = 1").unwrap();
    let res = sql.execute("SELECT COUNT(*) AS c FROM chr_chi").unwrap();
    assert!(
        res.rows[0].get("c").map(|v| v.to_string()).as_deref() == Some("0"),
        "cascade must work after reopen: {:?}",
        res.rows[0]
    );
}
