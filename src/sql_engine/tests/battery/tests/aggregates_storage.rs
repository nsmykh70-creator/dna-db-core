// SPDX-License-Identifier: AGPL-3.0-only
//! Battery subgroup (verbatim from the pre-split monolith).

use super::*;

    #[test]
    fn index_survives_restart_and_cascade_delete_cleans_entries() {
        let dir = tempdir("idx_persist");
        {
            let engine = Engine::open(EngineConfig {
                dir_path: dir.clone(),
                memtable_capacity: 1024 * 1024,
                sync_mode: SyncMode::Strict,
                mirror_disk_path: None,
                ..Default::default()
            })
            .unwrap();
            let sql = SqlEngine::new(engine.clone());
            sql.execute("CREATE TABLE chr_t (id INT, tag TEXT, PRIMARY KEY (id))")
                .unwrap();
            sql.execute("CREATE INDEX idx_tag ON chr_t (tag)").unwrap();
            sql.execute("INSERT INTO chr_t (id = 1, tag = 'x')")
                .unwrap();
        }
        let engine = Engine::open(EngineConfig {
            dir_path: dir,
            memtable_capacity: 1024 * 1024,
            sync_mode: SyncMode::Strict,
            mirror_disk_path: None,
            ..Default::default()
        })
        .unwrap();
        let sql = SqlEngine::new(engine);
        // Schema (and index catalog) reloaded from disk.
        assert!(sql
            .get_schema("chr_t")
            .unwrap()
            .secondary_index_on("tag")
            .is_some());
        let res = sql.execute("SELECT id FROM chr_t WHERE tag = 'x'").unwrap();
        assert_eq!(res.rows.len(), 1);
        assert!(
            res.execution_plan.contains("IndexScan"),
            "plan: {}",
            res.execution_plan
        );
    }

    #[test]
    fn order_by_asc_desc_and_limit() {
        let (_e, sql) = setup();
        for (id, bal) in [(3, 30.0), (1, 10.0), (4, 40.0), (2, 20.0)] {
            sql.execute(&format!(
                "INSERT INTO chr_users (user_id = {}, username = 'u{}', balance = {})",
                id, id, bal
            ))
            .unwrap();
        }
        let res = sql
            .execute("SELECT username FROM chr_users ORDER BY balance DESC")
            .unwrap();
        let names: Vec<_> = res
            .rows
            .iter()
            .map(|r| r.get("username").cloned().unwrap_or(Value::Null))
            .collect();
        assert_eq!(
            names,
            vec![
                Value::Text("u4".into()),
                Value::Text("u3".into()),
                Value::Text("u2".into()),
                Value::Text("u1".into())
            ]
        );
        assert!(res.execution_plan.contains("Sort"));

        let res = sql
            .execute("SELECT username FROM chr_users ORDER BY balance ASC LIMIT 2")
            .unwrap();
        assert_eq!(res.rows.len(), 2);
        assert_eq!(res.rows[0].get("username"), Some(&Value::Text("u1".into())));
        assert_eq!(res.rows[1].get("username"), Some(&Value::Text("u2".into())));
    }

    #[test]
    fn in_list_and_in_subquery() {
        let (_e, sql) = setup();
        sql.execute("CREATE TABLE chr_tags (tag_id INT, label TEXT, PRIMARY KEY (tag_id))")
            .unwrap();
        for i in 0..10 {
            sql.execute(&format!(
                "INSERT INTO chr_tags (tag_id = {}, label = 'L{}')",
                i, i
            ))
            .unwrap();
            sql.execute(&format!(
                "INSERT INTO chr_users (user_id = {}, username = 'u{}', balance = {})",
                i, i, i
            ))
            .unwrap();
        }

        // IN with a literal list.
        let res = sql
            .execute("SELECT username FROM chr_users WHERE user_id IN (2, 4, 6)")
            .unwrap();
        assert_eq!(res.rows.len(), 3);

        // IN with a subquery: users whose id appears in chr_tags... users 0..10,
        // tags 0..10 -> all; restrict the subquery to prove it runs.
        let res = sql
            .execute(
                "SELECT username FROM chr_users WHERE user_id IN (SELECT tag_id FROM chr_tags WHERE tag_id >= 7)",
            )
            .unwrap();
        assert_eq!(res.rows.len(), 3, "rows: {:?}", res.rows);

        // The plan shows the materialised IN-list (subquery executed once).
        let res = sql
            .execute(
                "SELECT username FROM chr_users WHERE user_id IN (SELECT tag_id FROM chr_tags WHERE tag_id = 3)",
            )
            .unwrap();
        assert_eq!(res.rows.len(), 1);
        assert!(
            res.execution_plan.contains("IN (3)"),
            "plan: {}",
            res.execution_plan
        );

        // NULL semantics: NULL column never matches an IN list.
        let res = sql
            .execute("SELECT username FROM chr_users WHERE user_id IN (1, NULL)")
            .unwrap();
        assert_eq!(res.rows.len(), 1);
    }

    #[test]
    fn aggregates_count_sum_avg_min_max() {
        let (_e, sql) = setup();
        sql.execute("INSERT INTO chr_users (user_id = 1, username = 'u1', balance = 1.0)")
            .unwrap();
        for (id, bal, status) in [
            (1, 10.5, "OK"),
            (2, 20.5, "OK"),
            (3, 30.5, "FAIL"),
            (4, 40.5, "FAIL"),
            (5, 50.5, "FAIL"),
        ] {
            sql.execute(&format!(
                "INSERT INTO chr_orders (order_id = {}, user_id = 1, total_usd = {}, status = '{}')",
                id, bal, status
            ))
            .unwrap();
        }

        // Global aggregates (no GROUP BY): one row even over the full set.
        let res = sql
            .execute(
                "SELECT COUNT(*) AS c, SUM(total_usd) AS s, AVG(total_usd) AS a, MIN(total_usd) AS lo, MAX(total_usd) AS hi FROM chr_orders",
            )
            .unwrap();
        assert_eq!(res.rows.len(), 1, "rows: {:?}", res.rows);
        let r = &res.rows[0];
        assert_eq!(r.get("c"), Some(&Value::Int(5)));
        assert_eq!(r.get("s"), Some(&Value::Float(152.5)));
        assert_eq!(r.get("a"), Some(&Value::Float(30.5)));
        assert_eq!(r.get("lo"), Some(&Value::Float(10.5)));
        assert_eq!(r.get("hi"), Some(&Value::Float(50.5)));
        assert!(
            res.execution_plan.contains("Aggregate"),
            "plan: {}",
            res.execution_plan
        );

        // COUNT over an empty filtered set is 0, not an error.
        let res = sql
            .execute("SELECT COUNT(*) FROM chr_orders WHERE order_id = 999")
            .unwrap();
        assert_eq!(res.rows[0].get("COUNT(*)"), Some(&Value::Int(0)));
    }

    #[test]
    fn group_by_with_having_and_order_of_aggregates() {
        let (_e, sql) = setup();
        sql.execute("INSERT INTO chr_users (user_id = 1, username = 'u1', balance = 1.0)")
            .unwrap();
        for (id, bal, status) in [
            (1, 10.5, "OK"),
            (2, 20.5, "OK"),
            (3, 30.5, "FAIL"),
            (4, 40.5, "FAIL"),
            (5, 50.5, "FAIL"),
        ] {
            sql.execute(&format!(
                "INSERT INTO chr_orders (order_id = {}, user_id = 1, total_usd = {}, status = '{}')",
                id, bal, status
            ))
            .unwrap();
        }

        let res = sql
            .execute(
                "SELECT status, COUNT(*) AS n, SUM(total_usd) AS s FROM chr_orders GROUP BY status ORDER BY s DESC",
            )
            .unwrap();
        assert_eq!(res.rows.len(), 2, "rows: {:?}", res.rows);
        assert_eq!(res.rows[0].get("status"), Some(&Value::Text("FAIL".into())));
        assert_eq!(res.rows[0].get("n"), Some(&Value::Int(3)));
        assert_eq!(res.rows[0].get("s"), Some(&Value::Float(121.5)));
        assert_eq!(res.rows[1].get("status"), Some(&Value::Text("OK".into())));
        assert_eq!(res.rows[1].get("n"), Some(&Value::Int(2)));

        // HAVING filters groups by aggregate value.
        let res = sql
            .execute("SELECT status, COUNT(*) FROM chr_orders GROUP BY status HAVING COUNT(*) > 2")
            .unwrap();
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0].get("status"), Some(&Value::Text("FAIL".into())));
        assert_eq!(res.rows[0].get("COUNT(*)"), Some(&Value::Int(3)));

        // Aggregate over a WHERE-filtered subset.
        let res = sql
            .execute(
                "SELECT status, SUM(total_usd) FROM chr_orders WHERE total_usd >= 20 GROUP BY status",
            )
            .unwrap();
        assert_eq!(res.rows.len(), 2);
        // HAVING on SUM
        let res = sql
            .execute("SELECT status FROM chr_orders GROUP BY status HAVING SUM(total_usd) > 100")
            .unwrap();
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0].get("status"), Some(&Value::Text("FAIL".into())));
        // SUM of whole-int columns stays Int (typed arithmetic, no float drift).
        let res = sql
            .execute("SELECT SUM(order_id) AS total_ids FROM chr_orders")
            .unwrap();
        assert_eq!(res.rows[0].get("total_ids"), Some(&Value::Int(15)));
    }

    #[test]
    fn null_values_stay_out_of_the_index() {
        let (_e, sql) = setup();
        sql.execute("CREATE TABLE chr_n (id INT, tag TEXT, PRIMARY KEY (id))")
            .unwrap();
        sql.execute("CREATE INDEX idx_n_tag ON chr_n (tag)")
            .unwrap();
        sql.execute("INSERT INTO chr_n (id = 1, tag = NULL)")
            .unwrap();
        sql.execute("INSERT INTO chr_n (id = 2, tag = 't')")
            .unwrap();

        let res = sql.execute("SELECT id FROM chr_n WHERE tag = 't'").unwrap();
        assert_eq!(res.rows.len(), 1);
        // NULL tag row: IS NULL still found (index only accelerates, never changes results).
        let res = sql
            .execute("SELECT id FROM chr_n WHERE tag IS NULL")
            .unwrap();
        assert_eq!(res.rows.len(), 1);
    }

    // ---------- v4.1: SHOW STORAGE ----------

    #[test]
    fn show_storage_maps_row_to_locus_and_decodes_values() {
        let (_e, sql) = setup();
        sql.execute(
            "CREATE TABLE chr_samples (sample_id INT, label TEXT, seq DNA, \
             PRIMARY KEY (sample_id))",
        )
        .unwrap();
        sql.execute(
            "INSERT INTO chr_samples (sample_id = 7, label = 'demo', seq = 'CGCGCGATCGATCGCGC')",
        )
        .unwrap();

        // Point mode: one row per column, values decoded, chains included.
        let res = sql
            .execute("SHOW STORAGE FOR chr_samples WHERE sample_id = 7")
            .unwrap();
        assert_eq!(
            res.columns,
            vec![
                "chromosome".to_string(),
                "locus".to_string(),
                "storage_key".to_string(),
                "column".to_string(),
                "sql_type".to_string(),
                "value".to_string(),
                "stored_as".to_string(),
            ]
        );
        let by_col = |name: &str| {
            res.rows
                .iter()
                .find(|r| r.get("column") == Some(&Value::Text(name.into())))
                .unwrap()
                .clone()
        };
        assert_eq!(by_col("sample_id").get("storage_key"),
                   Some(&Value::Text("chr_samples:7".into())));
        assert_eq!(by_col("sample_id").get("sql_type"),
                   Some(&Value::Text("INT".into())));
        assert_eq!(by_col("sample_id").get("value"),
                   Some(&Value::Text("7".into())));
        assert_eq!(by_col("label").get("value"),
                   Some(&Value::Text("demo".into())));
        assert_eq!(by_col("seq").get("sql_type"),
                   Some(&Value::Text("DNA".into())));
        // The chain is shown decoded AND its physical form is described.
        assert_eq!(by_col("seq").get("value"),
                   Some(&Value::Text("CGCGCGATCGATCGCGC".into())));
        assert!(matches!(
            by_col("seq").get("stored_as"),
            Some(Value::Text(s)) if s.contains("tag 4") && s.contains("17 nt")
        ));

        // Scan mode: one summary row per stored locus.
        let res2 = sql.execute("SHOW STORAGE FOR chr_samples").unwrap();
        assert_eq!(res2.rows.len(), 1);
        assert_eq!(res2.rows[0].get("storage_key"),
                   Some(&Value::Text("chr_samples:7".into())));
        assert_eq!(res2.rows[0].get("dna_columns"),
                   Some(&Value::Int(1)));
        assert!(matches!(
            res2.rows[0].get("payload_bytes"),
            Some(Value::Int(n)) if *n > 0
        ));

        // Filtering by a non-PK column is rejected, unknown locus errors.
        assert!(sql
            .execute("SHOW STORAGE FOR chr_samples WHERE label = 'demo'")
            .is_err());
        assert!(sql
            .execute("SHOW STORAGE FOR chr_samples WHERE sample_id = 999")
            .is_err());
        assert!(sql.execute("SHOW STORAGE FOR no_such_table").is_err());
    }

    #[test]
    fn explain_storage_maps_insert_before_execution() {
        let (_e, sql) = setup();
        let map = sql
            .explain_storage(
                "INSERT INTO chr_users (user_id, username, balance) VALUES (5, 'ada', 100.0)",
            )
            .unwrap();
        assert!(map.contains("chromosome 'chr_users'"), "{}", map);
        assert!(map.contains("locus 5"), "{}", map);
        assert!(map.contains("chr_users:5"), "{}", map);
        assert!(map.contains("balance [FLOAT] = 100"), "{}", map);
        assert!(map.contains("RowCodec tag 2"), "{}", map);
    }

#[test]
fn composite_pk_delete_removes_row() {
    // Drupal re-inserts user 1 (users_field_data PK = (uid, langcode))
    // after DELETE ... WHERE uid = 1 — the delete must hit the full
    // storage key table:uid:langcode, not the truncated table:uid.
    let (_engine, sql) = setup();
    sql.execute("CREATE TABLE cpk (uid INT NOT NULL, langcode VARCHAR(12) NOT NULL, name VARCHAR(60), PRIMARY KEY (uid, langcode))").unwrap();
    sql.execute("INSERT INTO cpk (uid, langcode, name) VALUES (1, 'en', 'placeholder')").unwrap();
    sql.execute("DELETE FROM cpk WHERE uid = '1'").unwrap();
    let r = sql.execute("SELECT COUNT(*) AS n FROM cpk").unwrap();
    assert_eq!(r.rows[0]["n"].to_string(), "0", "quoted-literal delete missed");
    sql.execute("INSERT INTO cpk (uid, langcode, name) VALUES (1, 'en', 'real')").unwrap();
    let r = sql.execute("SELECT name FROM cpk WHERE uid = 1").unwrap();
    assert_eq!(r.rows[0]["name"].to_string(), "real");
}

#[test]
fn insert_without_column_list_maps_positionally() {
    let (_engine, sql) = setup();
    sql.execute("CREATE TABLE posl (a INT, b TEXT, c INT, PRIMARY KEY (a))").unwrap();
    sql.execute("INSERT INTO posl VALUES (1, 'x', 7)").unwrap();
    let r = sql.execute("SELECT a, b, c FROM posl WHERE a = 1").unwrap();
    assert_eq!(r.rows[0]["b"].to_string(), "x");
    assert_eq!(r.rows[0]["c"].to_string(), "7");
    // count mismatch must error
    assert!(sql.execute("INSERT INTO posl VALUES (2, 'y')").is_err());
}

#[test]
fn derived_table_zero_rows_still_reports_columns() {
    // MediaWiki RevisionStore::findIdenticalRevision: a zero-row derived
    // table (LIMIT offset skips everything) must still produce a
    // RowDescription — mysqli dies with "numRows() on true" otherwise.
    let (_engine, sql) = setup();
    let _ = sql.execute("CREATE TABLE dtz (id INT PRIMARY KEY, v INT)");
    let _ = sql.execute("INSERT INTO dtz VALUES (1, 10)");
    let r = sql
        .execute(
            "SELECT * FROM (SELECT id, v FROM dtz ORDER BY id DESC LIMIT 1,15) recent \
             WHERE id = 1 LIMIT 1",
        )
        .unwrap();
    assert_eq!(r.columns, vec!["id".to_string(), "v".to_string()]);
    assert!(r.rows.is_empty());
    // ---------------- v4.2: full ALTER TABLE ----------------

    fn get_val(sql: &SqlEngine, q: &str, col: &str) -> Value {
        let res = sql.execute(q).unwrap();
        assert_eq!(res.rows.len(), 1, "expected one row for: {}", q);
        res.rows[0].get(col).cloned().unwrap_or(Value::Null)
    }

    #[test]
    fn alter_table_drop_column_hides_and_sweeps_index() {
        let (_e, sql) = setup();
        sql.execute("INSERT INTO chr_users (user_id = 1, username = 'ada', balance = 10.5)")
            .unwrap();
        sql.execute("CREATE INDEX idx_balance ON chr_users (balance)")
            .unwrap();
        sql.execute("ALTER TABLE chr_users DROP COLUMN balance")
            .unwrap();
        let res = sql.execute("SELECT * FROM chr_users").unwrap();
        assert!(!res.columns.contains(&"balance".to_string()));
        // WHERE over a dropped column matches nothing (unknown column reads
        // NULL and NULL = x is never true — three-valued logic).
        assert_eq!(
            sql.execute("SELECT user_id FROM chr_users WHERE balance = 10.5")
                .map(|r| r.rows.len())
                .unwrap_or(0),
            0
        );
        // The index over the dropped column was swept: the IndexScan helper
        // must not find entries (and re-adding the column yields NULLs).
        sql.execute("ALTER TABLE chr_users ADD COLUMN balance FLOAT")
            .unwrap();
        assert_eq!(
            get_val(&sql, "SELECT balance FROM chr_users WHERE user_id = 1", "balance"),
            Value::Null
        );
        // Stale payload bytes are physically cleaned on the next rewrite.
        sql.execute("UPDATE chr_users SET balance = 7.25 WHERE user_id = 1")
            .unwrap();
        assert_eq!(
            get_val(&sql, "SELECT balance FROM chr_users WHERE user_id = 1", "balance"),
            Value::Float(7.25)
        );
        // Guards: the PK column and FK-carrier columns are refused.
        assert!(sql.execute("ALTER TABLE chr_users DROP COLUMN user_id").is_err());
        assert!(sql.execute("ALTER TABLE chr_orders DROP COLUMN user_id").is_err());
    }

    #[test]
    fn alter_table_rename_column_rewrites_rows_and_indexes() {
        let (_e, sql) = setup();
        sql.execute("INSERT INTO chr_users (user_id = 1, username = 'ada', balance = 10.5)")
            .unwrap();
        sql.execute("INSERT INTO chr_users (user_id = 2, username = 'bob', balance = 20.5)")
            .unwrap();
        sql.execute("CREATE INDEX idx_name ON chr_users (username)")
            .unwrap();
        sql.execute("ALTER TABLE chr_users RENAME COLUMN username TO login")
            .unwrap();
        // Data survived the physical rewrite under the new key.
        assert_eq!(
            get_val(&sql, "SELECT login FROM chr_users WHERE user_id = 1", "login"),
            Value::Text("ada".into())
        );
        // The old name is gone from the schema: nothing is projected.
        let res = sql.execute("SELECT username FROM chr_users").unwrap();
        assert!(!res.columns.contains(&"username".to_string()));
        assert!(res.rows.iter().all(|r| !r.contains_key("username")));
        // The renamed index still serves equality lookups (IndexScan plan).
        let res = sql
            .execute("SELECT user_id FROM chr_users WHERE login = 'bob'")
            .unwrap();
        assert_eq!(res.rows.len(), 1);
        assert!(res.execution_plan.contains("IndexScan"), "plan: {}", res.execution_plan);
        // Renaming onto an existing column is refused; PK rename is allowed
        // (row keys are value-derived, so nothing moves).
        assert!(sql
            .execute("ALTER TABLE chr_users RENAME COLUMN balance TO login")
            .is_err());
        sql.execute("ALTER TABLE chr_users RENAME COLUMN user_id TO uid")
            .unwrap();
        assert_eq!(
            get_val(&sql, "SELECT uid FROM chr_users WHERE login = 'ada'", "uid"),
            Value::Int(1)
        );
    }

    #[test]
    fn alter_table_modify_column_converts_values() {
        let (_e, sql) = setup();
        sql.execute("CREATE TABLE chr_t (id INT, note TEXT, score FLOAT, PRIMARY KEY (id))")
            .unwrap();
        sql.execute("INSERT INTO chr_t (id = 1, note = '42', score = 2.5)")
            .unwrap();
        sql.execute("INSERT INTO chr_t (id = 2, note = '7', score = 2.4)")
            .unwrap();
        // TEXT → INT parses every value; FLOAT → INT rounds half away from
        // zero (MySQL semantics: 2.5 → 3, 2.4 → 2).
        sql.execute("ALTER TABLE chr_t MODIFY COLUMN note INT").unwrap();
        assert_eq!(get_val(&sql, "SELECT note FROM chr_t WHERE id = 1", "note"), Value::Int(42));
        sql.execute("ALTER TABLE chr_t MODIFY COLUMN score INT").unwrap();
        assert_eq!(get_val(&sql, "SELECT score FROM chr_t WHERE id = 1", "score"), Value::Int(3));
        assert_eq!(get_val(&sql, "SELECT score FROM chr_t WHERE id = 2", "score"), Value::Int(2));
        // INT → TEXT renders; TEXT → DNA validates ACGT.
        sql.execute("ALTER TABLE chr_t MODIFY COLUMN note TEXT").unwrap();
        assert_eq!(
            get_val(&sql, "SELECT note FROM chr_t WHERE id = 1", "note"),
            Value::Text("42".into())
        );
        // Atomicity: one inconvertible value aborts the whole statement and
        // leaves the data untouched.
        sql.execute("INSERT INTO chr_t (id = 3, note = 'not-a-number')").unwrap();
        assert!(sql.execute("ALTER TABLE chr_t MODIFY COLUMN note INT").is_err());
        assert_eq!(
            get_val(&sql, "SELECT note FROM chr_t WHERE id = 3", "note"),
            Value::Text("not-a-number".into())
        );
        assert_eq!(
            get_val(&sql, "SELECT note FROM chr_t WHERE id = 1", "note"),
            Value::Text("42".into())
        );
        // CHANGE = rename + conversion in one pass.
        sql.execute("ALTER TABLE chr_t CHANGE COLUMN note memo TEXT").unwrap();
        assert_eq!(
            get_val(&sql, "SELECT memo FROM chr_t WHERE id = 3", "memo"),
            Value::Text("not-a-number".into())
        );
        // PK type change is refused.
        assert!(sql.execute("ALTER TABLE chr_t MODIFY COLUMN id TEXT").is_err());
    }

    // ---------------- v4.2: aggregate windows + frames ----------------

    #[test]
    fn window_aggregates_frames_and_running_totals() {
        let (_e, sql) = setup();
        sql.execute("INSERT INTO chr_users (user_id = 1, username = 'a', balance = 10.0)")
            .unwrap();
        sql.execute("INSERT INTO chr_users (user_id = 2, username = 'b', balance = 20.0)")
            .unwrap();
        sql.execute("INSERT INTO chr_users (user_id = 3, username = 'c', balance = 30.0)")
            .unwrap();
        // Default frame with ORDER BY = RANGE UNBOUNDED PRECEDING..CURRENT
        // ROW: running total.
        let res = sql
            .execute(
                "SELECT user_id, SUM(balance) OVER (ORDER BY user_id) AS run \
                 FROM chr_users ORDER BY user_id ASC",
            )
            .unwrap();
        let run: Vec<Value> = res
            .rows
            .iter()
            .map(|r| r.get("run").cloned().unwrap())
            .collect();
        assert_eq!(run, vec![Value::Float(10.0), Value::Float(30.0), Value::Float(60.0)]);
        // Whole-partition frame (no ORDER BY): grand total on every row.
        let res = sql
            .execute(
                "SELECT user_id, SUM(balance) OVER () AS total, \
                 COUNT(*) OVER () AS n FROM chr_users WHERE user_id <= 2 ORDER BY user_id ASC",
            )
            .unwrap();
        assert_eq!(res.rows[0].get("total"), Some(&Value::Float(30.0)));
        assert_eq!(res.rows[1].get("n"), Some(&Value::Int(2)));
        // Explicit ROWS frame: moving sum of the previous and current row.
        let res = sql
            .execute(
                "SELECT user_id, \
                 SUM(balance) OVER (ORDER BY user_id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS mv \
                 FROM chr_users ORDER BY user_id ASC",
            )
            .unwrap();
        let mv: Vec<Value> = res
            .rows
            .iter()
            .map(|r| r.get("mv").cloned().unwrap())
            .collect();
        assert_eq!(mv, vec![Value::Float(10.0), Value::Float(30.0), Value::Float(50.0)]);
        // ROWS 1 FOLLOWING .. UNBOUNDED FOLLOWING skips the current row.
        let res = sql
            .execute(
                "SELECT user_id, \
                 SUM(balance) OVER (ORDER BY user_id ROWS BETWEEN 1 FOLLOWING AND UNBOUNDED FOLLOWING) AS tail \
                 FROM chr_users ORDER BY user_id ASC",
            )
            .unwrap();
        let tail: Vec<Value> = res
            .rows
            .iter()
            .map(|r| r.get("tail").cloned().unwrap())
            .collect();
        assert_eq!(tail, vec![Value::Float(50.0), Value::Float(30.0), Value::Null]);
        // MIN/MAX/AVG windows and ranking functions still work together.
        let res = sql
            .execute(
                "SELECT MIN(balance) OVER (ORDER BY user_id) AS mn, \
                 ROW_NUMBER() OVER (ORDER BY balance DESC) AS rk \
                 FROM chr_users WHERE user_id <= 2 ORDER BY user_id ASC",
            )
            .unwrap();
        assert_eq!(res.rows[0].get("mn"), Some(&Value::Float(10.0)));
        assert_eq!(res.rows[1].get("rk"), Some(&Value::Int(1)));
        // RANGE beyond the supported bounds is an honest error.
        assert!(sql
            .execute("SELECT SUM(balance) OVER (ORDER BY user_id RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM chr_users")
            .is_err());
    }

    #[test]
    fn window_functions_over_group_by_result() {
        let (_e, sql) = setup();
        for uid in 1..=3 {
            sql.execute(&format!(
                "INSERT INTO chr_users (user_id = {}, username = 'u{}', balance = 1.0)",
                uid, uid
            ))
            .unwrap();
        }
        for (oid, uid, total) in [(10, 1, 50.0), (11, 1, 70.0), (12, 2, 200.0), (13, 3, 999.0)] {
            sql.execute(&format!(
                "INSERT INTO chr_orders (order_id = {}, user_id = {}, total_usd = {:.1}, status = 'paid')",
                oid, uid, total
            ))
            .unwrap();
        }
        // Windows run AFTER aggregation: partition/order may reference group
        // columns and aggregate keys; aggregate arguments use the nested
        // spelling (SUM(SUM(x))) to name the grouped aggregate.
        let res = sql
            .execute(
                "SELECT user_id, SUM(total_usd) AS total, \
                 RANK() OVER (ORDER BY SUM(total_usd) DESC) AS rk \
                 FROM chr_orders GROUP BY user_id ORDER BY user_id ASC",
            )
            .unwrap();
        assert_eq!(res.rows.len(), 3);
        assert_eq!(res.rows[0].get("user_id"), Some(&Value::Int(1)));
        assert_eq!(res.rows[0].get("rk"), Some(&Value::Int(3)));
        assert_eq!(res.rows[2].get("user_id"), Some(&Value::Int(3)));
        assert_eq!(res.rows[2].get("rk"), Some(&Value::Int(1)));
        // Grand total over the grouped rows: SUM(SUM(total_usd)) OVER ()
        // = 50+70+200+999 = 1319 on every group row.
        let res = sql
            .execute(
                "SELECT user_id, SUM(SUM(total_usd)) OVER () AS grand \
                 FROM chr_orders GROUP BY user_id ORDER BY user_id ASC",
            )
            .unwrap();
        assert_eq!(res.rows[0].get("grand"), Some(&Value::Float(1319.0)));
        assert_eq!(res.rows[2].get("grand"), Some(&Value::Float(1319.0)));
    }

    // ---------------- v4.2: ROLLUP / CUBE ----------------

    #[test]
    fn group_by_with_rollup_and_cube() {
        let (_e, sql) = setup();
        for uid in 1..=2 {
            sql.execute(&format!(
                "INSERT INTO chr_users (user_id = {}, username = 'u{}', balance = 1.0)",
                uid, uid
            ))
            .unwrap();
        }
        for (oid, uid, total, st) in [
            (10, 1, 50.0, "paid"),
            (11, 1, 70.0, "open"),
            (12, 2, 200.0, "paid"),
        ] {
            sql.execute(&format!(
                "INSERT INTO chr_orders (order_id = {}, user_id = {}, total_usd = {:.1}, status = '{}')",
                oid, uid, total, st
            ))
            .unwrap();
        }
        // MySQL spelling: GROUP BY a, b WITH ROLLUP — per-user subtotal plus
        // the grand total, rolled-up columns carry NULL.
        let res = sql
            .execute(
                "SELECT user_id, status, SUM(total_usd) AS s \
                 FROM chr_orders GROUP BY user_id, status WITH ROLLUP",
            )
            .unwrap();
        assert_eq!(res.rows.len(), 3 + 2 + 1); // 3 (u,s) + 2 (u,NULL) + 1 grand
        let grand = res
            .rows
            .iter()
            .find(|r| r.get("user_id") == Some(&Value::Null) && r.get("status") == Some(&Value::Null))
            .expect("grand total row");
        assert_eq!(grand.get("s"), Some(&Value::Float(320.0)));
        // Standard spelling GROUP BY ROLLUP(a, b) is the same sets.
        let res2 = sql
            .execute(
                "SELECT user_id, status, SUM(total_usd) AS s \
                 FROM chr_orders GROUP BY ROLLUP (user_id, status)",
            )
            .unwrap();
        assert_eq!(res2.rows.len(), res.rows.len());
        // CUBE(user_id, status) = 4 sets: (u,s), (u), (s), ().
        let res = sql
            .execute(
                "SELECT user_id, status, COUNT(*) AS c \
                 FROM chr_orders GROUP BY CUBE (user_id, status)",
            )
            .unwrap();
        // distinct (u,s) = 3, distinct users = 2, distinct statuses = 2,
        // grand total = 1.
        assert_eq!(res.rows.len(), 3 + 2 + 2 + 1);
    }

    // ---------------- v4.2: WITH RECURSIVE ----------------

    #[test]
    fn with_recursive_walks_hierarchy_and_dedupes_cycles() {
        let (_e, sql) = setup();
        sql.execute("CREATE TABLE chr_org (id INT, manager_id INT, PRIMARY KEY (id))")
            .unwrap();
        for (id, mgr) in [(1, 0), (2, 1), (3, 2), (4, 2), (5, 3)] {
            sql.execute(&format!(
                "INSERT INTO chr_org (id = {}, manager_id = {})",
                id, mgr
            ))
            .unwrap();
        }
        // Walk from 5 up to the root: 5 → 3 → 2 → 1.
        let res = sql
            .execute(
                "WITH RECURSIVE chain AS ( \
                     SELECT id, manager_id FROM chr_org WHERE id = 5 \
                     UNION ALL \
                     SELECT c.id, c.manager_id FROM chr_org c \
                       INNER JOIN chain ch ON c.id = ch.manager_id \
                 ) SELECT id FROM chain ORDER BY id ASC",
            )
            .unwrap();
        let ids: Vec<Value> = res.rows.iter().map(|r| r.get("id").cloned().unwrap()).collect();
        assert_eq!(ids, vec![Value::Int(1), Value::Int(2), Value::Int(3), Value::Int(5)]);
        // Cyclic data + UNION dedupe terminates naturally.
        sql.execute("CREATE TABLE chr_cyc (id INT, nxt INT, PRIMARY KEY (id))")
            .unwrap();
        for (id, nxt) in [(1, 2), (2, 3), (3, 1)] {
            sql.execute(&format!("INSERT INTO chr_cyc (id = {}, nxt = {})", id, nxt))
                .unwrap();
        }
        let res = sql
            .execute(
                "WITH RECURSIVE walk AS ( \
                     SELECT id, nxt FROM chr_cyc WHERE id = 1 \
                     UNION \
                     SELECT c.id, c.nxt FROM chr_cyc c INNER JOIN walk w ON c.id = w.nxt \
                 ) SELECT COUNT(*) AS n FROM walk",
            )
            .unwrap();
        assert_eq!(res.rows[0].get("n"), Some(&Value::Int(3)));
        // UNION ALL over a cycle hits the iteration cap with a clear error
        // (not a hang, not unbounded memory).
        let err = sql
            .execute(
                "WITH RECURSIVE spin AS ( \
                     SELECT id, nxt FROM chr_cyc WHERE id = 1 \
                     UNION ALL \
                     SELECT c.id, c.nxt FROM chr_cyc c INNER JOIN spin s ON c.id = s.nxt \
                 ) SELECT COUNT(*) FROM spin",
            )
            .unwrap_err();
        assert!(err.contains("iterations"), "err: {}", err);
        // Non-UNION recursive bodies are rejected up front.
        assert!(sql
            .execute(
                "WITH RECURSIVE bad AS (SELECT id FROM chr_org WHERE id = 1) SELECT * FROM bad"
            )
            .is_err());
    }

    // ---------------- v4.2: IndexJoin plans ----------------

    #[test]
    fn index_join_plan_for_small_left_side() {
        let (_e, sql) = setup();
        sql.execute("INSERT INTO chr_users (user_id = 1, username = 'ada', balance = 1.0)")
            .unwrap();
        sql.execute("INSERT INTO chr_users (user_id = 2, username = 'nobody', balance = 2.0)")
            .unwrap();
        // 200 indexed orders, all belonging to user 1.
        for i in 10..210 {
            sql.execute(&format!(
                "INSERT INTO chr_orders (order_id = {}, user_id = 1, total_usd = 5.0, status = 'paid')",
                i
            ))
            .unwrap();
        }
        sql.execute("CREATE INDEX idx_orders_user ON chr_orders (user_id)")
            .unwrap();
        // Left side = 2 users, right side = 200 indexed orders → IndexJoin.
        let res = sql
            .execute(
                "SELECT username, order_id FROM chr_users \
                 INNER JOIN chr_orders ON user_id = user_id",
            )
            .unwrap();
        assert!(res.execution_plan.contains("IndexJoin"), "plan: {}", res.execution_plan);
        assert_eq!(res.rows.len(), 200);
        // LEFT join keeps the orderless user with NULL right columns.
        let res = sql
            .execute(
                "SELECT username, order_id FROM chr_users \
                 LEFT JOIN chr_orders ON user_id = user_id WHERE username = 'nobody'",
            )
            .unwrap();
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0].get("order_id"), Some(&Value::Null));
        // RIGHT / FULL stay on hash plans.
        let res = sql
            .execute(
                "SELECT username FROM chr_users \
                 RIGHT JOIN chr_orders ON user_id = user_id WHERE order_id = 10",
            )
            .unwrap();
        assert!(res.execution_plan.contains("HashJoin"), "plan: {}", res.execution_plan);
        assert_eq!(res.rows.len(), 1);
    }

}
