// SPDX-License-Identifier: AGPL-3.0-only
//! v4.4 row-constraint tests: ENUM/SET allowed-value lists, the BOOLEAN
//! alias, CHECK constraints (column-level, table-level, CONSTRAINT-named,
//! upsert path), their persistence across reopen, and the cms-gate
//! round-trip (SHOW CREATE TABLE + normalized DDL enforcement).

use dna_db_core::engine::{Engine, EngineConfig};
use dna_db_core::sql_engine::SqlEngine;
use dna_db_core::wal::SyncMode;
use std::sync::Arc;

static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn cfg() -> EngineConfig {
    EngineConfig {
        dir_path: std::env::temp_dir().join(format!(
            "dna_rowcons_{}_{}_{}",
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

#[test]
fn enum_list_enforced_on_insert_and_update() {
    let (_, sql) = setup();
    sql.execute("CREATE TABLE chr_e (id INT, status ENUM('draft','published'), PRIMARY KEY (id))")
        .unwrap();
    sql.execute("INSERT INTO chr_e (id, status) VALUES (1, 'draft'), (2, NULL)")
        .unwrap();
    let err = sql
        .execute("INSERT INTO chr_e (id, status) VALUES (3, 'junk')")
        .unwrap_err();
    assert!(
        err.contains("Data truncated") && err.contains("'status'"),
        "unexpected error: {err}"
    );
    let err = sql
        .execute("UPDATE chr_e SET status = 'junk' WHERE id = 1")
        .unwrap_err();
    assert!(err.contains("Data truncated"), "unexpected error: {err}");
    // The good value still round-trips through SELECT.
    let res = sql
        .execute("SELECT status FROM chr_e WHERE id = 1")
        .unwrap();
    assert!(format!("{:?}", res.rows[0].get("status")).contains("draft"));
}

#[test]
fn set_members_enforced() {
    let (_, sql) = setup();
    sql.execute("CREATE TABLE chr_s (id INT, tags SET('red','green','blue'), PRIMARY KEY (id))")
        .unwrap();
    sql.execute("INSERT INTO chr_s (id, tags) VALUES (1, 'red,green'), (2, 'blue')")
        .unwrap();
    let err = sql
        .execute("INSERT INTO chr_s (id, tags) VALUES (3, 'red,yellow')")
        .unwrap_err();
    assert!(err.contains("Data truncated"), "unexpected error: {err}");
}

#[test]
fn boolean_alias_maps_to_int() {
    let (_, sql) = setup();
    sql.execute("CREATE TABLE chr_b (id INT, flag BOOLEAN, PRIMARY KEY (id))")
        .unwrap();
    sql.execute("INSERT INTO chr_b (id, flag) VALUES (1, TRUE), (2, FALSE), (3, 1)")
        .unwrap();
    let res = sql
        .execute("SELECT COUNT(*) AS c FROM chr_b WHERE flag = TRUE")
        .unwrap();
    let got = format!("{:?}", res.rows[0].get("c"));
    assert!(got.contains('2'), "TRUE rows: {got}");
    let res = sql
        .execute("SELECT COUNT(*) AS c FROM chr_b WHERE flag = FALSE")
        .unwrap();
    let got = format!("{:?}", res.rows[0].get("c"));
    assert!(got.contains('1'), "FALSE rows: {got}");
}

#[test]
fn check_column_level_violated_on_insert_and_update() {
    let (_, sql) = setup();
    sql.execute("CREATE TABLE chr_c (id INT, price FLOAT CHECK (price >= 0), PRIMARY KEY (id))")
        .unwrap();
    sql.execute("INSERT INTO chr_c (id, price) VALUES (1, 5.0)").unwrap();
    let err = sql
        .execute("INSERT INTO chr_c (id, price) VALUES (2, -1.0)")
        .unwrap_err();
    assert!(
        err.contains("check constraint") && err.contains("is violated"),
        "unexpected error: {err}"
    );
    let err = sql
        .execute("UPDATE chr_c SET price = -2.0 WHERE id = 1")
        .unwrap_err();
    assert!(err.contains("is violated"), "unexpected error: {err}");
    // NULL passes the CHECK (UNKNOWN semantics) — MySQL parity.
    sql.execute("INSERT INTO chr_c (id, price) VALUES (3, NULL)")
        .unwrap();
}

#[test]
fn check_table_level_and_named_constraint() {
    let (_, sql) = setup();
    sql.execute(
        "CREATE TABLE chr_t (id INT, total FLOAT, CONSTRAINT chk_pos CHECK (total >= 0), CHECK (total < 100000), PRIMARY KEY (id))",
    )
    .unwrap();
    sql.execute("INSERT INTO chr_t (id, total) VALUES (1, 10.0)")
        .unwrap();
    let err = sql
        .execute("INSERT INTO chr_t (id, total) VALUES (2, -5.0)")
        .unwrap_err();
    assert!(err.contains("'chk_pos'"), "unexpected error: {err}");
    let err = sql
        .execute("INSERT INTO chr_t (id, total) VALUES (3, 200000.0)")
        .unwrap_err();
    assert!(
        err.contains("chk_chr_t_2") || err.contains("chk_chr_t"),
        "auto-named table-level CHECK: {err}"
    );
}

#[test]
fn check_on_upsert_merged_row() {
    let (_, sql) = setup();
    sql.execute("CREATE TABLE chr_u (id INT, total FLOAT CHECK (total >= 0), PRIMARY KEY (id))")
        .unwrap();
    sql.execute("INSERT INTO chr_u (id, total) VALUES (1, 5.0)")
        .unwrap();
    let err = sql
        .execute(
            "INSERT INTO chr_u (id, total) VALUES (1, 5.0) ON CONFLICT (id) DO UPDATE SET total = -9.0",
        )
        .unwrap_err();
    assert!(err.contains("is violated"), "unexpected error: {err}");
    // A satisfying upsert still works.
    sql.execute(
        "INSERT INTO chr_u (id, total) VALUES (1, 5.0) ON CONFLICT (id) DO UPDATE SET total = 7.0",
    )
    .unwrap();
}

#[test]
fn constraints_survive_reopen() {
    let dir = cfg().dir_path;
    let reopen_cfg = || EngineConfig {
        dir_path: dir.clone(),
        sync_mode: SyncMode::Strict,
        ..EngineConfig::default()
    };
    {
        let engine = Engine::open(reopen_cfg()).unwrap();
        let sql = SqlEngine::new(engine.clone());
        sql.execute("CREATE TABLE chr_p (id INT, status ENUM('a','b'), total FLOAT CHECK (total >= 0), PRIMARY KEY (id))")
            .unwrap();
        sql.execute("INSERT INTO chr_p (id, status, total) VALUES (1, 'a', 1.0)")
            .unwrap();
        drop(sql);
        drop(engine);
    }
    let engine = Engine::open(reopen_cfg()).unwrap();
    let sql = SqlEngine::new(engine.clone());
    let err = sql
        .execute("INSERT INTO chr_p (id, status, total) VALUES (2, 'junk', 1.0)")
        .unwrap_err();
    assert!(err.contains("Data truncated"), "unexpected error: {err}");
    let err = sql
        .execute("INSERT INTO chr_p (id, status, total) VALUES (3, 'a', -1.0)")
        .unwrap_err();
    assert!(err.contains("is violated"), "unexpected error: {err}");
}

#[test]
#[cfg(feature = "cms")]
fn gate_roundtrip_check_and_enum() {
    use dna_db_core::cms::ddl_meta::CmsTableMeta;
    let meta = CmsTableMeta::parse_create_table(
        "CREATE TABLE `wp_t` (id BIGINT, `status` ENUM('a','b') NOT NULL, price FLOAT CHECK (price >= 0), CONSTRAINT `chk_max` CHECK (price < 1000), PRIMARY KEY (id))",
    )
    .unwrap();
    let show = meta.show_create_table_ddl();
    assert!(show.contains("enum('a','b')"), "SHOW CREATE: {show}");
    assert!(show.contains("CHECK (price >= 0)"), "SHOW CREATE: {show}");
    assert!(
        show.contains("CONSTRAINT `chk_max` CHECK (price < 1000)"),
        "SHOW CREATE: {show}"
    );
    // The normalized engine DDL carries both constraints → the engine
    // schema enforces them on write.
    let norm = meta.normalized_engine_ddl();
    assert!(norm.contains("enum('a','b')"), "normalized: {norm}");
    assert!(norm.contains("CHECK (price >= 0)"), "normalized: {norm}");
    assert!(norm.contains("CHECK (price < 1000)"), "normalized: {norm}");
    let (_, sql) = setup();
    sql.execute(&norm).unwrap();
    sql.execute("INSERT INTO wp_t (id, status, price) VALUES (1, 'a', 10)")
        .unwrap();
    let err = sql
        .execute("INSERT INTO wp_t (id, status, price) VALUES (2, 'zz', 10)")
        .unwrap_err();
    assert!(err.contains("Data truncated"), "unexpected error: {err}");
    let err = sql
        .execute("INSERT INTO wp_t (id, status, price) VALUES (3, 'a', 2000)")
        .unwrap_err();
    assert!(err.contains("'chk_max'"), "unexpected error: {err}");
}

#[test]
fn json_validated_on_write() {
    let (_, sql) = setup();
    sql.execute("CREATE TABLE chr_j (id INT, doc JSON, PRIMARY KEY (id))")
        .unwrap();
    sql.execute(
        "INSERT INTO chr_j (id, doc) VALUES (1, '{\"a\": 1, \"b\": [2, 3]}')",
    )
    .unwrap();
    sql.execute("INSERT INTO chr_j (id, doc) VALUES (2, NULL)")
        .unwrap();
    let err = sql
        .execute("INSERT INTO chr_j (id, doc) VALUES (3, '{not json')")
        .unwrap_err();
    assert!(
        err.contains("Invalid JSON text") && err.contains("'doc'"),
        "unexpected error: {err}"
    );
}

#[test]
fn json_extract_and_unquote() {
    let (_, sql) = setup();
    sql.execute("CREATE TABLE chr_j (id INT, doc JSON, PRIMARY KEY (id))")
        .unwrap();
    sql.execute(
        "INSERT INTO chr_j (id, doc) VALUES (1, '{\"name\": \"ada\", \"tags\": [\"x\", \"y\"], \"n\": 5}')",
    )
    .unwrap();
    let res = sql
        .execute("SELECT JSON_UNQUOTE(JSON_EXTRACT(doc, '$.name')) AS nm FROM chr_j WHERE id = 1")
        .unwrap();
    let row = &res.rows[0];
    assert!(
        matches!(row.get("nm"), Some(dna_db_core::relational::Value::Text(s)) if s == "ada"),
        "JSON_UNQUOTE(JSON_EXTRACT): {:?}",
        row.get("nm")
    );
    // Array indexing + scalar passthrough (compact text form).
    let res = sql
        .execute("SELECT JSON_EXTRACT(doc, '$.tags[1]') AS t FROM chr_j WHERE id = 1")
        .unwrap();
    let row = &res.rows[0];
    assert!(
        matches!(row.get("t"), Some(dna_db_core::relational::Value::Text(s)) if s.contains("y")),
        "JSON_EXTRACT array path: {:?}",
        row.get("t")
    );
    // Missing path → NULL (no error).
    let res = sql
        .execute("SELECT JSON_EXTRACT(doc, '$.missing.deep') AS m FROM chr_j WHERE id = 1")
        .unwrap();
    assert!(
        matches!(res.rows[0].get("m"), None | Some(dna_db_core::relational::Value::Null)),
        "missing path: {:?}",
        res.rows[0].get("m")
    );
}

#[test]
#[cfg(feature = "cms")]
fn gate_roundtrip_json() {
    use dna_db_core::cms::ddl_meta::CmsTableMeta;
    let meta = CmsTableMeta::parse_create_table(
        "CREATE TABLE `wp_meta` (id BIGINT, payload JSON, PRIMARY KEY (id))",
    )
    .unwrap();
    let show = meta.show_create_table_ddl();
    assert!(show.contains("json"), "SHOW CREATE: {show}");
    let norm = meta.normalized_engine_ddl();
    assert!(norm.contains("json") || norm.contains("JSON"), "normalized: {norm}");
    let (_, sql) = setup();
    sql.execute(&norm).unwrap();
    sql.execute("INSERT INTO wp_meta (id, payload) VALUES (1, '{\"k\": \"v\"}')")
        .unwrap();
    let err = sql
        .execute("INSERT INTO wp_meta (id, payload) VALUES (2, 'oops')")
        .unwrap_err();
    assert!(err.contains("Invalid JSON text"), "unexpected error: {err}");
}
