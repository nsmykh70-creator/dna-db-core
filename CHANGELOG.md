# Changelog

## v4.5.0 (2026-12) — referential integrity, DnaQL UNION/FULL JOIN, group commit

Roadmap P0 universality batch 2 (UNIVERSALITY_RU.md, P0 items 1, 5, 6):

- **FOREIGN KEY execution, both sides** —
  - `ON DELETE CASCADE` became **transitive** (worklist algorithm): deleting a
    grandparent cascades through children AND grandchildren; FK cycles are
    guarded by the visited-set (deletions map). Single-level cascade +
    RESTRICT existed since v4.2 — now documented honestly: the CASCADE fact
    was under-claimed in earlier universality docs.
  - **UPDATE-side checks** (previously missing): a changed child FK value
    must exist in the parent (errno 1452); changing a referenced parent
    value is RESTRICT-blocked (errno 1451). NULL FK updates pass.
  - **Column-level inline `REFERENCES t(col) [ON DELETE CASCADE]`** parses
    into the same schema.foreign_keys list (the most common MySQL-native
    form; previously only the table-level FOREIGN KEY clause was accepted).
  - DROP COLUMN sweeps FKs declared on the dropped column; ALTER RENAME
    carries them over; multi-row INSERT may reference earlier rows of the
    same statement (self-referencing seed data no longer fails).
  - `classify_error` maps "RESTRICT violation" → **1451** for wire clients.
- **Native DnaQL `|> UNION [ALL] chr2`** — appends every row of the
  chromosome (named-rows semantics: each right-side row keeps its own
  fields); plain UNION dedupes whole rows across both sides (engine
  `locus` provenance excluded from the key). `|> FULL [OUTER] JOIN chr2 ON
  l = r` — LEFT semantics plus unmatched right rows (own fields only); the
  ON-right operand resolves both bare and chromosome-qualified columns.
- **SQL→DnaQL translator: FULL JOIN now translates** to the native stage
  (differential test against the SQL engine); RIGHT stays an honest
  rejection (swap the sides). UNION stays rejected (right-side projection
  is not expressible without sub-pipelines).
- **Group commit (MySQL-style) for `--sync strict`** — the durability ack
  moved AFTER the mutation gate: writers append + flush their WAL batch and
  memtable-apply under the gate, then wait on a pipelined fsync-round
  coordinator (`Condvar`); the first uncovered writer becomes the round
  leader and fsyncs via a cloned fd (`sync_fd` — lock-free for concurrent
  appends, fsync covers the whole inode). Concurrent writers share one
  fsync per round instead of serializing behind it — the MT-insert ack
  bottleneck from bench_compare_results_linux.json (0.5× to MySQL).
  Batched/Async modes unchanged; rotation remains the durability boundary
  (the closing segment is fsynced before the rename).
- **Honest semantics note**: with the ack after the gate, a reader can
  observe a not-yet-fsynced write (that write was never acknowledged —
  InnoDB-visible-before-durable semantics). Acknowledged data cannot be
  lost; the kill-9/recovery suite covers the new path.

New tests: `tests/fk_cascade_tests.rs` (6: transitive cascade over two
levels, RESTRICT delete, UPDATE child/parent sides, self-referencing
subtree, reopen persistence), `tests/group_commit_tests.rs` (3: 8-thread
Strict writers durable across reopen, batch/put interleaving, simultaneous
round coverage), `src/dna_ql/tests.rs` (+4: UNION ALL, UNION dedupe, FULL
JOIN both sides, LEFT/INNER regression guard), transpiler FULL JOIN
differential test. Full suites: `cargo test --features cms` and
`cargo test --release` green (see CI).

## v4.4.0 (2026-12) — row constraints: CHECK, ENUM/SET, BOOLEAN, JSON

Roadmap P0 universality batch (UNIVERSALITY_RU.md, P0 items 2–4):

- **CHECK constraints** — column-level (`col T CHECK (expr)`), table-level
  (`CHECK (expr)`) and MySQL-named (`CONSTRAINT name CHECK (expr)`),
  evaluated on INSERT / UPDATE / `ON CONFLICT DO UPDATE` against the final
  row (AUTO_INCREMENT, DEFAULT fill and type coercion already applied).
  NULL / UNKNOWN passes — MySQL three-valued CHECK semantics. Wire clients
  get errno **3819**. Canonical expression text persists in the schema and
  SHOW CREATE TABLE round-trips named constraints verbatim.
- **ENUM('a','b') / SET('x','y')** — the allowed-value list is captured into
  `schema.enum_constraints` and enforced on write (SET validates every
  comma-separated member); matching is case-insensitive per MySQL's default
  collation, errno **1265**. Storage stays TEXT; SHOW CREATE
  TABLE / mysqldump reproduce the declaration.
- **BOOLEAN / BOOL alias** — MySQL tinyint(1) semantics: TRUE = 1,
  FALSE = 0 (literals in VALUES and operand position).
- **JSON columns** — TEXT-backed with write-time validation
  (serde_json; errno **3141** "Invalid JSON text") and the
  `JSON_EXTRACT(col, '$.a.b[0]')` / `JSON_UNQUOTE(...)` scalar functions
  (`->>` ≙ JSON_UNQUOTE(JSON_EXTRACT(...))). JSON survives the gate's
  normalized DDL unchanged.
- **Gate round-trip & hygiene** — ALTER MODIFY/CHANGE resets the ENUM/SET
  list of the redeclared column (MySQL redeclaration semantics);
  DROP COLUMN sweeps ENUM/CHECK/JSON metadata that references it;
  ALTER RENAME carries the enum/json metadata over. Fixed on the way: the
  gate's type parser consumed a later `CHECK (expr)` paren group as the
  type length (`float(price>=0)`).
- **Honest limits (documented)** — JSON is not a first-class type yet (no
  path index, no `->` operator sugar, path functions only in scalar
  position); CHECK expressions are re-parsed per written row (cheap for
  CMS traffic); MODIFY to/from ENUM drops the value list until
  `Stmt::ModifyColumn` threads the parsed meta (follow-up).

New tests: `tests/row_constraints_tests.rs` — 11 tests (ENUM/SET enforcement,
BOOLEAN alias, CHECK insert/update/upsert + NULL semantics, named
constraints, reopen persistence, gate SHOW-CREATE round-trip, JSON
validation + JSON_EXTRACT/JSON_UNQUOTE). Both build configurations stay
green: `cargo build` (plain) and `cargo build --features cms`
(**383 passed; 0 failed**).

## v4.3.0 (2026-12) — unified release: CMS Edition + v4.2 core

The `cms-edition` branch and `main` (v4.2.0/v4.2.1) are merged into a single
line. The engine keeps the module layout of the CMS edition
(`sql_engine/`, `dna_ql/`, `admin/`, `cms/`) and gains everything v4.2
brought to `main`:

- full online `ALTER TABLE` (ADD / DROP / RENAME COLUMN / RENAME TO /
  MODIFY / CHANGE — atomic single-WAL-batch rewrites, v4.2.1 semantics),
- prepared statements in pgwire (extended protocol Parse/Bind/Describe/
  Execute, `$n` and `?` placeholders, live pg8000 verification),
- window functions with explicit ROWS/RANGE frames and aggregates used as
  window functions (`SUM(x) OVER (...)`, `SUM(SUM(x)) OVER (...)`),
- `GROUP BY ROLLUP/CUBE/WITH ROLLUP` grouping sets,
- `WITH RECURSIVE` (delta rounds, dedup on UNION, iteration/row caps),
- IndexJoin plans (PK/secondary-index probes when cheaper than a hash build),
- DnaQL v2.2 SQL-parity additions on the CMS DnaQL engine: `|> SKIP`,
  `|> JOIN ... ON l = r [AND extra]*`, `|> GROUP ... AGG`, computed
  `EMIT expr AS alias`, DDL passthrough now covering
  `ALTER CHROMOSOME ... RENAME COLUMN/RENAME TO`,
- the SQL→DnaQL transpiler covers the same surface (JOIN/GROUP/OFFSET
  stages, ALTER RENAME passthrough) and keeps honest rejections for
  genuinely non-translatable constructs,
- pgwire reports the honest multi-row `INSERT 0 N` command tag.

Both build configurations stay green: `cargo build` (plain, 210+ tests) and
`cargo build --features cms` (330+ tests).

## CMS Edition track (developed on `cms-edition`, merged as part of v4.3.0)

### Phase 3 closed: docker image, WP migration guide, Prometheus dashboard — Прогон №13 (2026-11-14)

The last three operational items of Phase 3 (see
docs/CMS_EDITION_RU.md, «Прогон №13»):

- **`GET /metrics` on the mysqld web panel** (`cms::panel`): Prometheus
  text format 0.0.4, unauthenticated like every scrape target (the panel
  binds loopback by default; `/api/*` routes stay bearer-protected).
  Families: `dnadb_cms_wire_sessions_active/_total`,
  `dnadb_cms_wire_queries_total`, `dnadb_cms_wire_errors_total`,
  `dnadb_cms_wire_uptime_seconds`, `dnadb_cms_databases_total`,
  `dnadb_cms_spirals_total`, `dnadb_cms_storage_roots_total`,
  `dnadb_cms_spirals_per_root{root=…}` (spiral placement per storage
  root; strands outside a registered root report label `ad-hoc`) and
  `dnadb_build_info`. The wire counters (`MySqlWireStats`) are created
  before the panel starts and handed to it, so the first scrape already
  sees live numbers. Tests: metrics body (families/values), spiral-pair
  lifecycle (create/drop database moves the gauges), HTTP round-trip
  without a token (200 + correct content-type; `/api/*` stays 401),
  label-value escaping.
- **Docker image**: multi-stage `Dockerfile`
  (rust:1-slim-bookworm → debian:bookworm-slim, non-root user, VOLUME
  `/var/lib/dna-db`, TCP healthcheck on :3306, vendored
  reed-solomon-erasure honoured via `[patch.crates-io]`) +
  `.dockerignore`; `docker-compose.yml` brings up dna-db (MySQL :3306,
  panel/metrics :9310) + Prometheus (:9090) + Grafana (:3000) with
  provisioning.
- **Prometheus dashboard**: `monitoring/` — scrape config and Grafana
  provisioning with `monitoring/grafana/dashboards/dna_db_cms_dashboard.json`
  (11 panels: active sessions, sessions total, errors, uptime,
  queries/s + errors/s rates, databases, spirals, storage roots,
  spirals per root).
- **Migration guide**: `docs/WP_MIGRATION_3STEPS_RU.md` — WordPress from
  MySQL to DNA-DB in 3 steps (install + create the database with a
  dual-spiral pair on chosen storages → move data with plain mysqldump →
  switch `wp-config.php` and verify with wp-cli / the panel / Grafana),
  plus the rollback path (a dump taken from DNA-DB restores into
  vanilla MySQL) and a pre-cutover checklist.

Tests (lib): **328 with `--features cms`** (+4 panel metrics tests),
**210 without** — both 0 failures.

### Divergence & error report sections closed — Прогон №12 (2026-11-10)

Every actionable entry of the reports' «Расхождения и ошибки» /
«Документированные расхождения» sections is fixed (tests: **210 without
the `cms` feature / 324 lib with — 0 failures both; 357 across all
targets with**):

- **Error-message parity (1062/1091/1054).** The gate now rewrites engine
  error text into the exact MariaDB wording at the same errno:
  `Duplicate entry '<v>' for key '<index|PRIMARY>'`,
  ``Can't DROP COLUMN `c`; check that it exists`` /
  ``Can't DROP `i`; check that column/key exists``,
  `Unknown column 'c' in '<context>'`. A missing `DROP INDEX` target is
  now errno 1091 (was a generic 0/HY000). Drivers branched on errno
  already; differential clients see identical text too. Test:
  `error_message_parity_1062_1091`.
- **ON UPDATE CURRENT_TIMESTAMP** (E2E_MYSQLDUMP_ROUNDTRIP #1). Parsed
  into the overlay (`CmsColumnMeta.on_update_current_timestamp`),
  reproduced by SHOW CREATE TABLE, reported as
  `on update current_timestamp()` in SHOW FULL COLUMNS Extra, and
  enforced at DML: every UPDATE that does not assign the column gets
  `SET col = NOW()` appended by the gate. Test:
  `on_update_current_timestamp_semantics`.
- **SHOW TABLE STATUS Rows** (E2E_MYSQLDUMP_ROUNDTRIP #3). Rows is an
  exact `COUNT(*)` (phpMyAdmin sees live table sizes); Data_length stays
  the InnoDB page placeholder. Test: `table_status_reports_row_count`.
- **SUM(expression) scale + the missing expression aggregation.**
  `SUM(a+b)` resolves to the MAX scale among the decimal columns the
  expression references (MySQL: decimal×int keeps the decimal scale),
  with balanced parsing of nested calls. Along the way a real engine bug
  fell out: `collect_agg_items` ignored `SelectItem::AggOverExpr`, so
  `SELECT SUM(a+b) FROM t` returned one empty row PER input row instead
  of a single aggregated row. Test: `decimal_aggregate_scale_parity`.
- **FOUND_ROWS() = the unlimited count.** With SQL_CALC_FOUND_ROWS the
  gate re-runs the same query without the top-level LIMIT (and without
  the locking tail); all wpdb LIMIT shapes (`LIMIT n`, `LIMIT n,m`,
  `LIMIT n, m`, `LIMIT n OFFSET m`) are stripped. The page-count
  approximation is retired. Test: `sql_calc_found_rows_unlimited_count`.
- **Online type change: ALTER TABLE MODIFY / CHANGE COLUMN**
  (§4 item 6 — phase-3 tail). Metadata rewrite + ONE data batch (every
  stored value coerced via `Value::coerce_for_column`); a rename re-keys
  the column in every row and moves the secondary index entries in the
  same atomic batch; the overlay follows for ALL ALTER column operations
  (previously SHOW FULL COLUMNS / SHOW CREATE TABLE kept the CREATE-time
  column set — dbDelta saw stale columns). DnaQL ALTER passthrough and
  the SQL→DnaQL transpiler gained MODIFY/CHANGE (SQL-command parity).
  Test: `alter_modify_change_column_parity`.
- `Value::coerce_for_column` un-gated from `cms` — the shared grammar
  (v4.3 rule) needs it for MODIFY COLUMN in the plain build.

Still open by design (documented, not divergences): utf8mb4_*_ci
collation semantics (phase-4 engine work), unsigned write semantics,
LOCK TABLES no-op, FK DDL stripping, inline `/* … */` comments,
`--single-transaction`, and the deliberate `10.11.11-MariaDB` VERSION()
emulation.

### SQL grammar parity + DnaQL↔SQL conformance — v4.3 track (2026-11-09)

Two limitation classes closed end-to-end (tests: **210 without the `cms`
feature / 352 with, 0 failures** — the previous "4 known cms-gated battery
failures" are gone; E2E verdicts stay green: `MYSQLDUMP_E2E_VERDICT: OK`,
`BACKUP_RESTORE_E2E_VERDICT: OK`, `SPIRALS_PANEL_E2E_VERDICT: OK`):

- **Grammar parity: the SQL surface no longer depends on the feature mix.**
  The CMS edition's MySQL-dialect parser extensions (column flags in any
  order, inline/composite/prefix PRIMARY KEY, type lengths `VARCHAR(191)` /
  `DECIMAL(10,2)`, MySQL type names bigint/datetime/enum/set/…, KEY/INDEX
  constraint lines, table options, `LIMIT offset,count`, `FOR UPDATE
  [NOWAIT | SKIP LOCKED]`, ALTER ADD COLUMN flags) moved out from behind
  `#[cfg(feature = "cms")]` into the shared parser. The plain build parses
  the same SQL text; the `cms` feature keeps gating only the wire dialects
  and shims (as designed: DEFAULT-fill, numeric coercion and affected-count
  semantics stay cms-executor behavior). This removes the 4 battery
  failures of the non-cms build (CASE-expression, `#`-comment dump,
  composite-PK, derived-table tests) instead of skipping them.
- **DnaQL brought to SQL-command conformance** (the transpiler target is
  now the full SQL surface minus documented exceptions):
  - new pipeline stages: `|> SKIP n` (SQL OFFSET), `|> [LEFT] JOIN chr2 ON
    lhs = rhs [AND extra]*` (nested-loop equi-join, bare-first field naming
    per spec §4.2, non-equi conjuncts match during the join — LEFT JOIN
    rows are never resurrected), `|> GROUP [BY] cols, AGG(expr) [AS a], ...
    [HAVING e]` (COUNT/SUM/AVG/MIN/MAX; aggregates land under the canonical
    SQL key and the output alias, exactly like the SQL executor);
  - `EMIT` accepts expressions with aliases (`EMIT balance * 2 AS
    double_balance`); missing columns project as NULL (SQL row shapes);
  - expression grammar: `NOT`, `LIKE` / `NOT LIKE` (MySQL wildcards), `NOT
    IN`, aggregate references in HAVING (`HAVING COUNT(*) > 1`) and
    `CAST(expr AS SIGNED|UNSIGNED|CHAR)`; `SORT` accepts computed keys
    (`SORT balance * -1 DESC`, SQL `ORDER BY meta_value+0`);
  - `SHOW CHROMOSOMES [LIKE 'pat']` — chromosome introspection over the
    shared schema cache (the transpiler used to advertise this statement;
    now it exists and always agrees with SQL `SHOW TABLES`);
  - DDL passthrough: `CREATE [UNIQUE] INDEX [IF NOT EXISTS]`,
    `DROP INDEX [IF EXISTS]`, `ALTER CHROMOSOME ADD/DROP COLUMN` render to
    the exact SQL statement and execute on the shared SQL engine;
  - transpiler: OFFSET→`SKIP`, joins→`JOIN` stages (reversed ON spelling is
    re-oriented by schema, not silently broken), GROUP BY/HAVING/aggregates
    →`GROUP`, aliases/computed projections→`EMIT expr AS alias`,
    qualified ORDER BY resolved against the FROM alias, CREATE/DROP INDEX
    and ALTER→passthrough, `SHOW TABLES`→`SHOW CHROMOSOMES`. Honest
    rejections remain for UPSERT tails (`ON CONFLICT`, `INSERT IGNORE` —
    previously silently dropped!), subqueries, window functions,
    RIGHT/FULL joins (rewriting hint: swap the sides), CTE/UNION.
  - parser hardening: trailing tokens after a DnaQL query are now an error
    (a malformed `EMIT a, b * 10` used to silently truncate to `EMIT a, b`).

Tests: +15 transpiler tests (mapping + SQL↔DnaQL semantic parity for
JOIN/GROUP/OFFSET) and +8 DnaQL engine tests (stages, ACL visibility,
DDL passthrough index plans). `docs/DNAQL_SPEC.md` bumped to v2.2,
`docs/DNAQL_MANUAL*.md` gained the SQL-parity chapter; release binary
refreshed in `prebuilt/linux-x86_64/`.


### Per-database dual spirals + web panel + SUM scale fix (2026-11-07)

Product request closed end-to-end (`scripts/e2e_spirals_panel.sh`,
verdict `SPIRALS_PANEL_E2E_VERDICT: OK`; report:
`docs/cms/E2E_SPIRALS_PANEL_REPORT.md`):

- **Two new spirals per database.** `CREATE DATABASE` — over the MySQL
  wire or from the panel — physically deploys a dual-spiral pair:
  Strand A (primary) + Strand B, each a real engine-initialized data
  directory with a `spiral_manifest.json` (pair_id, role, storage kind,
  engine version). Default roots `local-a`/`local-b` under the data dir;
  `DROP DATABASE` removes both spirals and the catalog entry
  (`spirals.json`, atomic temp+rename).
- **Databases managed from a web panel.** `mysqld --admin-port N
  [--admin-bind …]` serves an embedded single-page panel (Russian UI,
  zero new dependencies, `src/cms/panel.rs` + `panel.html`): list, create
  (storage selector per spiral), delete, and relocate spirals of running
  databases. Auth reuses the wire `--user` credentials (bearer token,
  12 h TTL, 5 failures/min/IP → 429); SQL path and panel share one
  catalog, so `SHOW DATABASES` sees both.
- **Spiral storage: local disks or network storages.** The panel detects
  real mountpoints from `/proc/mounts` (ext4/xfs/btrfs/zfs/… → local,
  nfs/cifs/… → network) with a write probe and lets you register any
  root; each spiral can be placed (and relocated on a live server:
  copy → verify → swap → catalog update → delete old) on any root or an
  explicit absolute path. Database names are validated to
  `[A-Za-z0-9_$]` — path traversal is impossible.
- **SUM/aggregate display scale fixed** (closes the observation recorded
  by the backup/restore drill): unaliased `SUM(price)` used to render as
  `250.1` through the mariadb client because the aggregate column
  carried no scale. `decimal::resolve_scale` now binds `SUM/MIN/MAX` to
  the argument column's scale and widens `AVG` by 4 (MySQL rule), so the
  client shows `250.10` with `MYSQL_TYPE_NEWDECIMAL, decimals=2` in both
  protocols. Test: `decimal_aggregate_scale_parity`.

Honest limitation (documented in `spirals.rs`): table data of the active
catalog still lives in the main engine data dir; the spiral pairs are the
per-database storage layer that phase 4 per-database engines will mount.

Tests: 341 with `--features cms` (+9), 195 without (4 known cms-gated
battery failures). Regression: roundtrip + backup/restore E2Es stay green
(their CREATE/DROP DATABASE now deploys/removes real spiral pairs).
Release binary refreshed in `prebuilt/linux-x86_64/` (SHA256SUMS updated).

### CMS database backup / restore — phase 3 item 2 (2026-11-06)

Operational drill for a CMS site hosted on DNA-DB, verified end-to-end by
`scripts/e2e_backup_restore.sh` against a **MariaDB 10.11.18 reference**
(Debian 12 userland) with the real `mariadb-dump` / `mariadb` binaries:

- **BACKUP** — `mariadb-dump` connects to `dna-db-core mysqld` and dumps a
  provisioned WordPress-shaped database (overlay-rebuilt SHOW CREATE
  TABLE, SQL_NO_CACHE probes, LOCK TABLES): the operator's backup
  artifact.
- **DISASTER** — `DROP DATABASE` on DNA-DB; production is gone.
- **RESTORE** — the same artifact replays back into DNA-DB through the
  stock `mariadb` client; content matches the reference byte-for-byte,
  a mysqli smoke (`scripts/cms_restore_smoke.php`) reads the site like a
  CMS page render, and auto-increment continues at max(id)+1
  (99 → 100, LAST_INSERT_ID correct).
- **IDEMPOTENCE** — replaying the same dump over the already-restored
  database (the "restore over a half-wiped state" case) matches again.
- **PORTABILITY** — the same artifact restores untouched into a vanilla
  MariaDB database and matches the reference: DNA-DB backups are plain
  SQL, no vendor lock-in.

Verdict: `BACKUP_RESTORE_E2E_VERDICT: OK`. Report:
`docs/cms/E2E_BACKUP_RESTORE_REPORT.md`.

Gate fix (behind `--features cms`): mariadb-dump ≥ 10.11.18 opens every
dump with the sandbox-mode marker `/*M!999999\- enable the sandbox mode
*/` — a MariaDB-specific versioned comment the gate used to strip as a
plain comment, leaving an empty statement that failed with errno 1064.
`dialect::unwrap_versioned_comments` now routes both `/*!NNNNN … */` and
`/*M!NNNNN … */` through the same version gate (999999 collapses to a
comment-only statement → OK, as MySQL answers; real directives ≤ the
compat level execute, as MariaDB 10.11 does). Both the raw wire form and
the client-stripped form are covered by tests.

Operator wrappers: `scripts/cms_backup.sh` (dump a CMS database to a
timestamped artifact) and `scripts/cms_restore.sh [--create]` (replay a
backup, create the database after a disaster; re-running is safe).

Observation (engineering tail, not a regression): `SUM(price)` renders
as `250.1` via the mariadb client where MariaDB shows `250.10` — the
aggregate column carries no scale metadata; stored `decimal(10,2)`
columns still read as `250.00`. Reproduces on the previous binary.

Tests: 332 passed with `--features cms`, 195 without (+ the 4 known
cms-gated battery failures). Release binary refreshed in
`prebuilt/linux-x86_64/` (SHA256SUMS updated).

### mysqldump / mariadb-dump roundtrip — phase 3 opens (2026-11-06)

First phase-3 acceptance item ("эксплуатация"): MySQL ⇄ DNA-DB migration
with the real dumper. Both directions verified against a **MariaDB
10.11.11 reference** by `scripts/e2e_mysqldump_roundtrip.sh` +
`scripts/mysqldump_roundtrip_harness.php`:

- **IMPORT** — `mariadb-dump` dumps the reference database, the stock
  `mariadb` client replays the dump into `dna-db-core mysqld`. The dump
  carries the full real-format load: versioned comments
  (`/*!40101 SET @OLD_… */`, `/*!32312 IF NOT EXISTS*/`, `/*!32311 LOCAL */`,
  `/*!40000 DISABLE KEYS */`), `LOCK TABLES`/`UNLOCK TABLES`, extended
  multi-row INSERTs with `\0 \' \" \\` escapes, prefix and composite keys,
  table options.
- **EXPORT** — `mariadb-dump` connects to DNA-DB as a MySQL server and
  dumps it (SHOW CREATE TABLE, `SELECT /*!40001 SQL_NO_CACHE */ *`,
  information_schema FILES/TRIGGERS probes); the dump replays into a clean
  MariaDB database untouched.

Verdict: **ref → imp → back match byte-for-byte** on all tables
(cyrillic, emoji, blob bytes `00 27 01 5c…`, DECIMAL `250.00` scale,
NULL vs '', declared column order); auto-increment continues at
max(id)+1 after import (99 → 100, LAST_INSERT_ID correct). Report:
`docs/cms/E2E_MYSQLDUMP_ROUNDTRIP_REPORT.md`.

Gate additions (all behind `--features cms`): `dialect::
unwrap_versioned_comments` (execute `/*!NNNNN … */` when
NNNNN ≤ 101111, drop above; string literals untouched) and
`dialect::strip_fk_constraints` (FOREIGN KEY/CONSTRAINT/CHECK segments
removed from CREATE TABLE before the engine sees it); LOCK/UNLOCK TABLES,
FLUSH and `ALTER TABLE … DISABLE|ENABLE KEYS` answer OK as no-ops;
`SQL_NO_CACHE` is stripped; comment-only statements answer OK. New SHOW
shims: **SHOW CREATE TABLE** (rebuilt from the overlay with the original
table options; idempotent parse→emit→parse; errno 1146 for unknown
tables), SHOW CREATE DATABASE, SHOW TABLE STATUS (InnoDB-shaped,
honest auto-increment), empty trigger/routine catalogs. `SELECT
@@collation_database / @@character_set_database / @@max_allowed_packet`
answered. information_schema.FILES / TRIGGERS / EVENTS / ROUTINES /
PARAMETERS return empty sets so dumpers skip those sections. Overlay:
`CmsTableMeta.table_options` keeps the raw DDL tail; the CREATE TABLE
parser now handles backtick-quoted column names (SHOW CREATE TABLE output
re-parses into identical metadata) and uses byte offsets (multibyte-safe
defaults/comments).

Tests: 316 with `--features cms` (+4 in `cms::compat::tests::dump`), 195
without (4 pre-existing cms-gated battery failures unchanged).

### Phase 2 acceptance closed — deadlock-retry e2e + DECIMAL scale (2026-11-06)

The last two phase-2 items are done, closing the phase:

**Deadlock-retry in the live order** — `scripts/e2e_deadlock_retry.sh`
drives two concurrent checkout transactions (main + worker process, stock
mysqli prepared statements) that take `SELECT … FOR UPDATE` holds on two
inventory rows in OPPOSITE order and then order both items: the waits-for
cycle fires errno 1213 (SQLSTATE 40001), a Woo-style `tx_with_retry`
wrapper (1213/1205/3572 → randomized backoff, up to 10 attempts) re-runs
the whole transaction. Two phases swap the roles so BOTH wrappers are
proven as the deadlock victim: verdicts PASS/PASS — 4 orders per phase
(each session ordered each SKU exactly once), stock 10 → 8/8, zero
unexpected errors. Transaction shape matters on the CMS gate
(single-writer: a failed statement does not un-apply earlier DML), so all
holds precede any DML — the deadlock hits a write-free phase and the retry
never duplicates effects. Report:
`docs/cms/E2E_DEADLOCK_RETRY_REPORT.md`.

Overlay fix found by the e2e — **inline PRIMARY KEY column constraints**
(`sku varchar(20) NOT NULL PRIMARY KEY`): the overlay parser only knew the
table-level `PRIMARY KEY (cols)` form, so row locks (and PointGet) were
silently disabled on such tables (`lock_select_rows` bails on an empty PK).
Unit test `inline_primary_key_column_constraint`.

**DECIMAL(p,s) display scale** — new `cms::compat::decimal` module
post-processes SELECT output: columns resolvable to a decimal-declared
overlay column (via the FROM list — qualified names by alias, unqualified
by unique scale across tables) are re-rendered with the declared scale
(`250` → `"250.00"`, `0.125` in decimal(12,8) → `"0.12500000"`), and
`CmsQueryResult.decimal_scales` now drives ColumnDefinition41 metadata:
**MYSQL_TYPE_NEWDECIMAL (246) with decimals=s** in both the text and
binary protocols (COM_FIELD_LIST derives both from the exact overlay
Type). `SUM(col) AS col` keeps the column scale, matching MySQL's
SUM over DECIMAL(p,s); expressions without an overlay binding (`total *
2`) keep the DOUBLE rendering — documented divergence. Verified live over
mysqli: text values, prepared metadata (type=246 decimals=2/8) and SUM
scale (`scripts/decimal_wire_smoke.php` → DECIMAL_WIRE_OK). Gate tests
`decimal_scale_display_parity` + `decimal_scale_join_resolution`.

Tests: 294 with `--features cms` (+9), 195 without (4 pre-existing
cms-gated battery failures unchanged). Docs: `docs/CMS_EDITION_RU.md`
§4 item 8, §5 Phase 2 closed; leftovers (collation comparison,
information_schema, online type change, unsigned semantics) move to
phase 3.

### Drupal 11.4.10 installs end-to-end via the official web installer (2026-11-05)

`core/install.php` driven over HTTP by `scripts/drupal_e2e.php` (stock PDO
MySQL, `EMULATE_PREPARES`) against `dna-db-core mysqld :13307`: language →
profile → database settings → full standard-profile batch → site
configuration → redirect to the site. Homepage renders (HTTP 200), the
installer-authenticated admin session shows `Log out` on `/user/1`, 54
`dp_*` tables (config=137, menu_tree=65, key_value=315, watchdog=49),
prepared SELECT roundtrip OK. Report:
`docs/cms/E2E_DRUPAL_MYSQLWIRE_REPORT.md`.

Engine fix — **compound-ON outer joins** (with 3 regression tests): Drupal's
entity loads join with `LEFT JOIN … ON p.entity_id = u.uid AND
p.langcode = u.langcode AND p.deleted = 0`. The parser used to keep only the
first `col = col` pair for the hash join and fold the remaining conjuncts
into WHERE — equivalent for INNER, wrong for OUTER joins: the NULL-padded
unmatched rows vanished, the installer re-saved uid 1 with
`created/changed/default_langcode = NULL`, and the admin login
(`… AND default_langcode = 1`) found nothing ("Unrecognized username or
password"). Now `JoinSpec.on_extra` carries the non-equi conjuncts (top-level
AND chains are split), INNER joins apply them as a post-join filter, and
LEFT/RIGHT/FULL evaluate them inside the ON match
(`hash_join_left_extras` / `hash_join_full_extras`) so unmatched rows keep
their NULL padding. 285 lib tests green with `--features cms` (195 without,
4 pre-existing cms-gated battery failures unchanged).

### MediaWiki 1.43.11 E2E round — install, edit, API, MCR chain (2026-11-05)

The official CLI installer (`maintenance/install.php`) installs MediaWiki
1.43.11 on DNA-DB over stock mysqli (base `wikidna`, prefix `mwd_`, 58
tables); `Main_Page` renders (HTTP 200), an edit through
`maintenance/edit.php` is visible via `action=raw` and `api.php` statistics
(`edits: 2`), and the 1.43 MCR chain page → revision → slots → content →
text stays consistent through the wire (JOINs +
`ORDER BY r.rev_id DESC LIMIT 1`). Driver: `scripts/e2e_mediawiki_mysqlwire.sh`.
Report: `docs/cms/E2E_MEDIAWIKI_MYSQLWIRE_REPORT.md`. Noted non-blocking
gaps: aggregates over `information_schema` catalog shims (COUNT(*) returns
catalog rows instead of one row) and unknown columns in ON/WHERE silently
yielding an empty result instead of SQLSTATE 42S22 — candidates for the next
engine round; MediaWiki's MySQL adapter wants the port inside `--dbserver`
(`--dbport` is PostgreSQL-only there).

### OpenCart 4.1.0.4 installs via the official CLI installer (2026-11-04)

`install/cli_install.php install --db_port …` builds all 159 tables from its
PHP schema against DNA-DB over stock mysqli, seeds the demo catalogue
(220 settings / 19 products) and creates the admin user; storefront and
admin render HTTP 200. Report: `docs/cms/E2E_OPENCART_MYSQLWIRE_REPORT.md`.

Engine fixes: an EMPTY information_schema result now carries the catalog's
standard column names (a zero-row resultset on the wire instead of a bare
OK packet — mysqli drivers saw `true` before); `FLOAT/DOUBLE (M,D)` length
specs; the `YEAR/MONTH/DAY/…/DAYNAME/MONTHNAME` datetime function family in
VALUES; MySQL `INSERT INTO t SET col = v, …`; `LIKE` filters on
information_schema catalog probes (`TABLE_NAME LIKE 'oc_%'`).


### Joomla 5.4.10 installs and renders on DNA-DB (2026-11-04)

Driven end-to-end by the real Joomla 5.4.10 web installer (stock mysqli →
`dna-db-core mysqld :13306`): install completes, `installation/` removes
itself, the site frontend AND the administrator login render (HTTP 200),
admin user + 248 extension rows + 92 assets present, article INSERT/SELECT
via prepared statements. Report: `docs/cms/E2E_JOOMLA_MYSQLWIRE_REPORT.md`;
reusable driver: `scripts/joomla_e2e.php`.

SQL surface gained (each with a regression test): MySQL `#` line comments;
`ALTER DATABASE … CHARACTER SET/COLLATE` no-op; index names that collide
with type keywords (`KEY time (time)`) with paren-content disambiguation;
prefix indexes (`PRIMARY KEY (id(100))`, nameless `INDEX (col(100))`);
negative `DEFAULT -1`; scalar functions in VALUES/DEFAULT (`NOW`,
`CURDATE`, `CURTIME`, `UNIX_TIMESTAMP`, `DATE_FORMAT`, `TIME_FORMAT`) plus
`+/- INTERVAL n UNIT` datetime folding; `CASE [operand] WHEN … THEN …
[ELSE …] END` in expressions (desugared to nested scalar `IF`, depth
guarded); `ORDER BY <expression>` (`CASE … END DESC`, Joomla frontpage);
expression aggregates (`SUM(CASE …)` — argument materialised per row before
aggregation); computed-projection column refs resolved against the JOIN
universe; `LIKE NULL` (prepared-statement probe semantics); implicit
hidden auto-increment `__rowid` for PK-less tables (`finder_terms_common`),
invisible to `SELECT *` / SHOW COLUMNS / information_schema.


### Installer: prebuilt fast path + uninstall + containers (2026-11-03)

- `scripts/install.sh` no longer requires Rust: it downloads the
  sha256-verified prebuilt x86_64 binary (`prebuilt/linux-x86_64/dna-db-core`
  + `SHA256SUMS`, rebuilt at v4.0.0 with the cms feature — the old artifact
  was stale v2.1.0 without `mysqld`) and falls back to a cargo build only
  when the prebuilt is unavailable (non-x86_64, blocked mirror).
  `PREBUILT_URL_BASE` env overrides the mirror (air-gapped hosts, forks).
- `--uninstall` flag (stop + remove unit/binary, data dir kept); Docker/WSL
  without a running systemd: automatic nohup+pidfile mode instead of the
  unit (`kill $(cat <data-dir>/dna-db.pid)` stops it); robust active-wait
  loop; shell-quoted ExecStart (password-safe); fixed the `DB_HOST` hint
  that echoed a constant.
- Wire dialect gap found by the installer probe and fixed: inline key
  forms in CREATE TABLE — `id BIGINT AUTO_INCREMENT PRIMARY KEY`,
  inline `UNIQUE KEY` and bare inline `KEY` now parse and are enforced
  (PRIMARY KEY promotes the column; UNIQUE duplicates → errno 1062)
  (`tests/mysqlwire_integration.rs`, `wp_inline` block).

### MySQL wire adapter vs real CMS: full E2E + benchmarks + security (2026-11-02)

The wire adapter was validated end-to-end against REAL applications, with
no client-side changes at all (stock mysqli / wp-cli / PyMySQL / Connector/Py):

Both E2E batteries were reproduced on a separate machine (portable
MariaDB 11.8.6, PHP 8.4.27 from Debian debs, WP-CLI 2.12.0): WordPress
verdict MATCH again with byte-equal artifacts, WooCommerce 12/12 artifacts
with the two documented cosmetic `wp_term_relationships` notices identical
to the report (`docs/cms/E2E_WP_MYSQLWIRE_REPORT.md`,
`docs/cms/E2E_WOO_MYSQLWIRE_REPORT.md`).

- Real WordPress 7.1.4 over the wire (no drop-in): `wp core install`, dbDelta
  creating all 12 core tables, posts/meta/users CRUD, `wp_authenticate`,
  cron artifacts — **21/21 artifacts identical to MariaDB** through a byte-equal
  artifact diff (`scripts/e2e_wp_mysqlwire.sh`,
  `docs/cms/E2E_WP_MYSQLWIRE_REPORT.md`).
- Real WooCommerce 11.2.1 (HPOS) over the wire: plugin install creates 36 Woo
  tables via dbDelta (48 total), full order lifecycle (product → order → line
  item → totals → stock reduction) — **12/12 artifacts identical, 0 SQL
  errors** on the whole run (`scripts/e2e_woo_mysqlwire.sh`,
  `docs/cms/E2E_WOO_MYSQLWIRE_REPORT.md`).
- SQL-coverage fixes found by those real clients (found by mysqlnd and Woo,
  fixed in engine/gate):
  - OK-packet info is now lenenc-prefixed — mysqlnd failed with
    "RSET_HEADER packet additional data length is past N bytes" on any OK
    carrying an info string (wpdb broke at `SET NAMES` on connect);
  - `REPLACE INTO` = full-row upsert (executor + parser);
  - real `INSERT … SELECT … FROM <table>` (new `Stmt::InsertSelect`) plus the
    Woo/ActionScheduler literal form `INSERT … SELECT … FROM DUAL [WHERE
    (SELECT NULL FROM DUAL) IS NULL]`; `DUAL` is a virtual one-row table;
  - derived tables `FROM (SELECT …) AS x` / `JOIN (SELECT …) AS y` desugar into
    statement-scoped CTEs; `USING (col)` natural-join shorthand;
  - compound JOIN conditions `ON a = b AND t.c = 'literal'` — the first
    `col = col` equality keeps the hash join, the rest fold into WHERE;
  - `SELECT EXISTS (SELECT …)` as a projection item;
  - `SUM(qual.col)` — qualified aggregate arguments;
  - duplicate bare computed projection items keep MySQL reporting semantics
    (MariaDB-style ` (N)` suffix) so INSERT..SELECT maps columns positionally;
  - `maybe_alias` reserved words extended (`on`, `using`).
- Differential corpus vs MariaDB 11.8.6 (86 queries): 81 MATCH + 4 BOTH-ERR
  with identical errno + 1 DIFF-VALUE that is only the `VERSION()` string
  (`docs/cms/COMPARISON_RUN7.md`). Reproduced query-for-query on a separate
  machine (portable MariaDB 11.8.6, 2 vCPU) — RUN8 verdicts are diff-identical
  to RUN7 (`docs/cms/COMPARISON_RUN8.md`).
- Real-client smoke PyMySQL + MySQL Connector/Py: 21/21 over the release
  binary.
- Benchmarks over the MySQL wire (pymysql text protocol, wp_posts/wp_options
  schema, 8 000 ops/phase, MariaDB 11.8.6 as reference;
  `scripts/cms_wire_bench.py`, `docs/cms/wire_bench_results.json`):
  single-row INSERT 15 682 vs 13 092 ops/s (×1.20), WordPress-mix 5 385 vs
  4 701 ops/s (×1.15), point SELECT 8 046 vs 8 889 (×0.91), secondary-index
  SELECT 8 647 vs 8 290 (×1.04), UPDATE by PK 11 731 vs 12 611 (×0.93),
  batched INSERT 125 083 vs 216 268 (×0.58); daemon peak RSS 8–13 MiB vs
  118–123 MiB (~an order of magnitude less).
  Bench-metrics fix: the RSS sampler now (a) takes a synchronous baseline at
  each phase start so fast phases no longer read 0 MiB, samples every 50 ms,
  and (b) reports strictly the engine's own process — the previous
  max-across-both-daemons calculation polluted both columns; the report now
  also embeds date/platform/versions/method meta.
- Wire-surface security battery `scripts/mysqlwire_security_test.py` —
  **24/24**: parameterized SQL injection (stacked/UNION/LIKE/escaped-quote),
  mysql_native_password token forgery, brute force, stacked queries without
  CLIENT_MULTI_STATEMENTS, malformed packets (empty/zero-length/garbage/
  truncated/wrong-seq) with daemon liveness after the flood, errno
  propagation, data intactness (`docs/cms/MYSQLWIRE_SECURITY_REPORT.md`).
- Docs: `docs/CMS_MYSQLWIRE_GUIDE_RU.md` — step-by-step guide (install →
  mysqld → wp-config → systemd → security → benchmarks → troubleshooting);
  landing got a "MySQL mode" section with CMS/benchmark/security numbers.

### Universal MySQL wire adapter: `dna-db-core mysqld` (2026-11-02)

Architecture decision: instead of adapting DNA-DB to each CMS, the CMS
edition now ships a **MySQL wire protocol server** (`cms::mysqlwire`) that
listens on port 3306 and translates on the wire — CMS SQL goes in through
`CmsSqlGate`, results/errno come back in MySQL protocol. Any MySQL-based
site or service (WordPress, WooCommerce, Joomla, phpMyAdmin, wp-cli,
mysqldump, ORMs) connects unchanged; the `db.php` drop-in becomes an
optional instrumentation, not a requirement.

- Protocol 4.1: HandshakeV10, `mysql_native_password` SHA1 scramble with a
  transparent AuthSwitchRequest for `caching_sha2_password` clients
  (PyMySQL, Connector/Py), text resultsets, multi-statement packets with
  SERVER_MORE_RESULTS_EXISTS, OK/ERR with real errno + SQLSTATE,
  COM_PING/INIT_DB/QUIT/FIELD_LIST/STATISTICS/RESET_CONNECTION.
- Server-side prepared statements: COM_STMT_PREPARE/EXECUTE/CLOSE/RESET/
  SEND_LONG_DATA — binary params decoded and substituted, results returned
  as binary rows; column metadata comes from a NULL-parameter probe at
  prepare, so binding clients see real column counts; prepare-time errors
  keep the real errno (missing table → 1146, MySQL parity).
- New run mode: `dna-db-core mysqld [--wordpress] [--user u:p] [--trust]`
  — minimal "easier than MySQL" startup: one command, ready for
  `wp-config.php`, prints the config block; plus `--mysql-port/--mysql-user`
  on the full `serve` mode. `scripts/install.sh` + systemd unit.
- Engine gains a function layer (`expr::Expr::Fn` + `eval_scalar_fn`):
  CONCAT, CONCAT_WS, UPPER/LOWER, LENGTH/CHAR_LENGTH, TRIM/LTRIM/RTRIM,
  SUBSTRING, REPLACE, LEFT/RIGHT, REVERSE, LPAD/RPAD, REPEAT, ABS, ROUND,
  FLOOR/CEIL/CEILING, SQRT, POW, SIGN, MOD, COALESCE, IFNULL, NULLIF, IF,
  GREATEST/LEAST — with MySQL NULL semantics (CONCAT('a', NULL) → NULL),
  usable in SELECT/WHERE/JOIN/HAVING/UPDATE; the SQL→DnaQL translator folds
  constant-only calls.
- Gate parity fixes found by real drivers: bare `COMMIT`/`ROLLBACK`
  without an open transaction are now a silent OK (was errno 1064 —
  autocommit=0 drivers broke), and COM_STATISTICS/COM_INIT_DB behave like
  mysqld.
- Tests: 19 unit (protocol framing/auth/scramble vectors cross-checked
  against Python hashlib) + 2 wire integration tests speaking the raw
  protocol + real-client smoke `scripts/mysqlwire_client_smoke.py`
  (PyMySQL + Connector/Py): **21/21 PASS** (`docs/cms/MYSQLWIRE_CLIENT_SMOKE.md`).
  Suite: 300 tests green with the `cms` feature.

### Row locks: `SELECT … FOR UPDATE` with InnoDB semantics (2026-11-02)

Closed the last blocker for **concurrent** WooCommerce orders
(CMS_EDITION_RU.md §4 item 2). New module `cms::row_locks` — a
`(table, primary-key) → holder` registry with a waits-for graph — wired
into the dialect gate (`cms::compat`):

- `SELECT … FOR UPDATE|SHARE` inside a transaction holds X-locks on the
  returned rows until COMMIT / ROLLBACK / disconnect; in autocommit the
  locks end with the statement (MySQL semantics). Row keys are taken from
  the projection when it carries the PK (`SELECT *`, Action Scheduler),
  otherwise from an internal `SELECT <pk>` probe over the same FROM/WHERE.
- Blocked DML: `UPDATE`/`DELETE` wait while an open transaction holds a
  target row; inside a transaction the DML *takes* the X-locks, so
  opposite-order updates produce a genuine **1213 deadlock**
  (SQLSTATE `40001`) — exactly the code WooCommerce's retry loop expects.
  Wait expiry → **1205** (`innodb_lock_wait_timeout`, per session,
  default 50 s; bad values → errno 1231).
- `FOR UPDATE NOWAIT` → immediate **3572**; `FOR UPDATE SKIP LOCKED` →
  foreign-held rows are excluded instead of waited on (with the PK in the
  projection the result itself is filtered — two queue workers claim
  different rows, the WooCommerce Action Scheduler pattern).
- Statement-level guards: string literals containing "for update" are
  not locking tails (quote/comment/paren-aware top-level scanner);
  GROUP BY/aggregate FOR UPDATE statements keep the old accept-and-ignore
  behaviour (documented divergence); multi-table DELETE is not probed;
  composite PKs resolve by the first column (overlay-wide convention).

Tests: 6 registry unit tests + 8 gate scenarios (1205 blocking, 3572,
1213 with a background waiter, reentrancy, autocommit-UPDATE waiting,
in-tx UPDATE X-lock, DELETE waiting, disconnect release, SKIP LOCKED
queue). Suite: **276 green with `--features cms`, 221 without** (base
build untouched). Corpus: new `[P2:LOCK]` section
(`docs/cms/wp_queries_corpus.txt`).

### WooCommerce 11.2.1 e2e order on DNA-DB — phase-2 acceptance (2026-11-02)

**Full order lifecycle matches the MariaDB 10.11.11 reference**: product
with stock management → `wc_create_order` (HPOS) → `add_product` → billing
(Cyrillic ok) → `calculate_totals` → `save` → `wc_reduce_stock_levels`.
Artifacts identical: product/order ids (10/11 — AUTO_INCREMENT parity),
total 500.00, status, `wp_woocommerce_order_itemmeta` byte-identical
incl. `_reduced_stock = 2`. Methodology and results:
`docs/cms/E2E_WOO_REPORT.md`. WooCommerce activation itself (dbDelta,
~40 tables through the dialect gate) already succeeded on both sides.

**Root defect found and fixed — column types were not applied on write.**
`wpdb::insert()` without a format array sends every value as a string;
HPOS writes `order_id` as `'15'` into `bigint unsigned`. MariaDB coerces
on write; we stored `Text("15")`, so the secondary-index key (encoded from
text) never matched lookups by an Int literal — `get_items()` returned
`[]` and stock reduction silently no-oped. Fixes (unit test
`hpos_string_insert_into_bigint_indexed_column`):

- `Value::mysql_numeric_prefix()` — single source of truth for the MySQL
  numeric prefix (previously three divergent copies; `Value::compare` now
  also treats Dna-stored strings as numbers);
- `Value::coerce_for_column()` — INSERT (`exec_insert_tx`) and UPDATE
  (`exec_update_tx`) store values with the COLUMN's declared type
  (non-numeric text → 0, MySQL non-strict `sql_mode=''`);
- read-side parity: PointGet PK literals and `IndexAccess` Eq/Range scan
  literals coerce to the column type before key encoding.

Differential run #6 (corpus 71 → 78: +7 HPOS statements, fixtures +
`wp_woocommerce_order_items` / `wp_woocommerce_order_itemmeta`): **MATCH=76,
BOTH-ERR=2** (`docs/cms/COMPARISON_RUN6.md`). Test suite: 262 green with
`--features cms` (base build unchanged).

### Real WordPress 7.1.4 installed on DNA-DB — E2E acceptance (2026-11-02)

Phase-1 acceptance criterion met: **`wp core install` succeeds on DNA-DB**
through the `wp-content/db.php` drop-in (wp-cli 2.12, PHP 8.4.23), and the
installation artifacts match the MariaDB 10.11.11 reference: same 12 tables,
125 options, identical AUTO_INCREMENT ids (post → 4, user → 2),
`wp user get` roles, `wp post list`, `LAST_INSERT_ID()`/`FOUND_ROWS()`.
Full methodology and results: `docs/cms/E2E_WP_REPORT.md`.

Drop-in fixes (each a real prototype defect surfaced by live WordPress):
- `dna_post()` never attached the Bearer token to `/api/query` — every
  query failed with `not authenticated`;
- the panel serves HTTPS with a self-signed pair by default — `sslverify`
  / `verify_peer` handling added, and the stream transport is now primary
  (WP_Http/Requests exhausted 512 MB of memory during install);
- stateless HTTP shims: `FOUND_ROWS()` and `LAST_INSERT_ID()` are answered
  from the cached response fields (each request opens its own gate session);
- WP 7.1.x compatibility: `wpdb::select($db, $dbh = null)` signature,
  `db_server_info()` override used by dbDelta.

Engine gaps closed (all exercised by WP 7.1.4 core, unit-tested, and added
to the corpus — 66 → 71 statements):
- **numeric type coercion in comparisons** (`Value::compare`):
  `WHERE ID = '2'` now matches — `WP_User::get_data_by()` sends ids as
  strings (`%s`); non-numeric text deliberately does NOT cast to 0;
- **`SELECT DISTINCT`** — gate strips the flag and dedupes result rows
  (the engine has no DISTINCT projection);
- **comma-FROM lists** (`FROM a, b WHERE …`, WP term counters) — rewritten
  to `a INNER JOIN b ON 1=1`; the engine gains a cross-join form
  (`ON 1=1` → `cross_join` executor);
- **`NOT IN`** — the parser previously only accepted `NOT LIKE`, which
  broke comments queries (`comment_type NOT IN ('note')`); full support
  with MySQL three-valued NULL logic, incl. `NOT IN (SELECT …)`.

Differential run #5 (extended corpus) vs MariaDB 10.11.11: **MATCH=69,
BOTH-ERR=2** — the new WP-derived patterns (DISTINCT-join, comma-FROM,
string-id lookup, NOT IN, multi-row term INSERT) all agree with the
reference (`docs/cms/COMPARISON_RUN5.md`). Test suite: 261 green with
`--features cms`.

### Differential run #3 vs MariaDB 10.11.11 — 66/66 (2026-11-02)

The last two corpus divergences are closed; the corpus itself grew
63 → 66 statements (multi-row INSERT, two numeric-sort checks), so the
run exercises the new paths with real data. Corpus result: **64 MATCH +
2 identical-error parities (1062/1091) = 66/66 (100 %)**.

- **Arithmetic ORDER BY keys** (`ORDER BY meta_value+0 DESC` — the
  WordPress/WooCommerce numeric-meta sort of WP_Query): the parser now
  accepts an expression order key (rewind + full expression parse,
  `src/sql_engine.rs`), the key is materialised per row before the sort
  (`SelectItem::OrderKeyOnly`) and emits NO output column — MySQL
  returns only the listed projection. The corpus query previously died
  with errno 1064 ("unexpected trailing tokens starting at Plus").
- **MySQL string-to-number arithmetic coercion** (`src/expr.rs`,
  `--features cms`): `'250.00' + 0` → 250, `'abc' + 0` → 0, NULL stays
  NULL (leading numeric prefix, same rule as CAST). Plain builds keep
  the strict NULL semantics.
- **`SELECT *` / `t.*` report columns in DECLARATION order** (was
  alphabetical BTreeMap order): `ChromosomeTable` now records
  `column_order` (CREATE TABLE list, ALTER TABLE ADD appends, DROP
  COLUMN removes; serde default keeps older persisted schemas
  decodable), `declared_columns()` drives star expansion, the wire
  column list and the `t.*, tt.*` multi-star projection — WordPress
  builds assoc rows from these labels, and `wp_users`/`wp_posts`
  SELECT-\* now come out byte-compatible with MySQL.
- **Corpus additions** (`docs/cms/wp_queries_corpus.txt`): multi-row
  INSERT (wp-upgrader path), `ORDER BY meta_value+0 DESC` over mixed
  data ('250.00' / '110.50' / 'abc'), `+0 ASC, post_id ASC LIMIT 2`.
- **New unit tests** (cms module: 13 → 15): numeric-sort/no-extra-column
  and declaration-order star projections incl. ALTER ADD append.

Full report: `docs/cms/COMPARISON_MYSQL_REPORT.md` (run #3). Remaining
cosmetic notes: MySQL names system-variable columns by the full
expression (`@@SESSION.sql_mode`, `GET_LOCK('…')`) — values match;
byte-exact aliasing is on the фаза-2 collation track.

### Differential run #2 vs MariaDB 10.11.11 — 61/63 (2026-11-02)

Reproduced the differential stand end-to-end (MariaDB 10.11.11 bintar,
port 13306, `sql_mode=''` as on WP hosting; DNA-DB CMS release build,
pgwire 15432) and closed five of the seven residual corpus divergences:

- **`CAST(expr AS SIGNED|UNSIGNED|CHAR)`** — new `Expr::Cast` node
  (`src/expr.rs`) with MySQL semantics: leading numeric prefix of text
  (`'150abc'` → 150, `'abc'` → 0), rounding half away from zero, NULL
  propagation; wired into the shared parser, eval, rewriters, DnaQL
  rendering.
- **`COUNT(DISTINCT col)`** (and SUM/AVG DISTINCT) — canonical DISTINCT
  form in projections / HAVING / ORDER BY, per-group seen-sets in
  `aggregate_rows` (WooCommerce admin queries).
- **UPDATE SET expressions** — `SET stock_quantity = stock_quantity - 1`
  parses as a full expression and evaluates against the OLD row (MySQL
  semantics); `Stmt::Update` carries `Expr` rhs, pipeline (SQL→DnaQL)
  still accepts literal-only assignments.
- **Case-insensitive projection resolution + honest errno 1054** —
  `SELECT TOTAL_SALES` resolves against the JOIN universe (FROM + all
  joins, ci); a truly unknown column now returns MySQL errno 1054
  instead of a silent NULL cell.
- **`VERSION()` reports `10.11.11-MariaDB`** and **SHOW INDEX emits the
  MariaDB 14-column shape** (`Index_comment=''` + `Ignored='NO'`, was
  MySQL-8 `Is_visible`) — dbDelta/Site Health read the full row shape.

Corpus result: **59 MATCH + 2 identical-error parities (1062/1091) =
61/63 (97 %)** (was 56/63). Remaining documented gaps (фаза 2):
`ORDER BY <expression>` (`meta_value+0` numeric-meta sort of WP_Query),
`t.*, tt.*` column ORDER (engine returns BTreeMap order). Full report:
`docs/cms/COMPARISON_MYSQL_REPORT.md`. ci column names in
WHERE/GROUP BY and DECIMAL scale formatting stay on the фаза-2 collation
track.

### Gate wiring + differential testing vs MySQL (2026-11-02)

- **The compat gate is reachable from real clients now**: `CmsSqlGate` is
  wired into BOTH network surfaces — pgwire (one MySQL-style session per
  connection: LAST_INSERT_ID, named locks, sql_mode, BEGIN..COMMIT buffer;
  errors carry MySQL errnos + SQLSTATE; PostgreSQL-style command tags) and
  the admin panel `/api/query kind=sql` (`src/main.rs` builds one shared
  gate; `CmsGateOpt` cfg-alias keeps call sites cfg-free). Plain builds
  keep the raw-engine path unchanged.
- **MySQL dialect gaps closed in the engine** (cms-gated unless noted):
  backslash string escapes (MySQL manual; `\%`/`\_` survive for LIKE),
  `LIMIT offset,count` pagination form, `FOR UPDATE/FOR SHARE` parsed,
  `ON DUPLICATE KEY UPDATE col=VALUES(col)` (fires on ANY unique-key
  conflict, resolved through the unique-index entry), `LIKE 'pat'` /
  `NOT LIKE` / parenthesized `LIKE ('pat')` in the shared expression
  grammar (case-insensitive, `%`/`_`/`\`), qualified `t.col` projections /
  GROUP BY, `t.*` / `wp_posts.*` alias-star expansion (declared-order via
  the alias→table map), `AS t` table aliases (were silently swallowed),
  parenthesized `ON (a.id = b.id)` join conditions, effective DEFAULT fill
  for omitted INSERT columns (explicit DEFAULT or NOT NULL zero-value),
  `ALTER TABLE ADD COLUMN … NOT NULL DEFAULT '…'` and `DROP COLUMN`,
  multiple indexes per column (dbDelta churn), zero-row SELECTs now carry
  a RowDescription, UPDATE affected = CHANGED rows (wpdb semantics),
  LAST_INSERT_ID = FIRST generated id, DROP TABLE resets the sequence,
  string literals never upper-cased to pseudo-DNA (lowercase `cat`/`tag`
  stay text; uppercase ACGT keeps DNA typing), gate preprocessing strips
  backticks, maps DESCRIBE→SHOW FULL COLUMNS and rewrites `NOW()` in DML.
- **Differential harness** — `cms/harness/run_comparison.py` +
  `examples/dump_wp_schema.rs` (fixtures from the Rust WP preset): the
  SAME corpus/DDL/seed runs against MariaDB 10.11 and DNA-DB (pgwire).
  Result on docs/cms/wp_queries_corpus.txt (63 statements): 54 MATCH +
  2 identical errors (errno parity 1062/1091) = 56/63 (89 %); documented
  remaining gaps: `CAST(x AS SIGNED)`, arithmetic in UPDATE SET,
  `COUNT(DISTINCT …)`, ci column names (collation), DECIMAL text format,
  `t.*, tt.*` column ORDER, version string. Report:
  `download/DNA-DB_CMS_vs_MySQL_сравнительный_отчёт.md`.

- **CMS compatibility track scaffolded** (feature-gated, `--features cms`):
  the CMS edition targets WordPress 6.x / WooCommerce / Joomla 5.x and is
  developed on the `cms-edition` branch (docs/CMS_EDITION_RU.md holds the
  phased roadmap and the integration-route analysis).
  - `src/cms/errno` — MySQL server error codes + SQLSTATE classes CMS code
    branches on (1062 dup entry, 1146 no such table, 1213 deadlock,
    1205 lock wait timeout, …).
  - `src/cms/session` — per-connection MySQL-dialect session state:
    `LAST_INSERT_ID()`, `FOUND_ROWS()`/`ROW_COUNT()`, `SET NAMES` charset,
    `SET sql_mode` (strict/zero-date semantics), autocommit.
  - `src/cms/locks` — named advisory lock registry with GET_LOCK /
    RELEASE_LOCK / IS_FREE_LOCK / IS_USED_LOCK semantics: one exclusive
    holder per name, re-entrant per session, timeouts, release-all on
    connection close, `held_since()` diagnostics.
  - 11 new unit tests (200 total with the feature); plain main build and
    its tests unchanged.

### Phase-1 groundwork (corpus → sequences → dialect gate → drop-in)

- **WordPress query corpus** — `docs/cms/wp_queries_corpus.txt`: the
  canonical WordPress/WooCommerce statement set (SYS / OPTIONS / POSTS /
  TAXONOMY / USERS / COMMENTS / DDL / WOO sections) the dialect layer must
  serve — the phase-1 acceptance spec.
- **AUTO_INCREMENT engine support** — `ChromosomeTable.auto_increment_column`
  (serde-default). Behind the cms feature, CREATE TABLE accepts the MySQL
  dialect: bigint/tinyint/varchar(n)/longtext/datetime/decimal type names,
  `(n)` lengths, UNSIGNED/NULL/DEFAULT literals, COMMENT, KEY / INDEX /
  UNIQUE KEY / FULLTEXT constraint lines (single-column keys become engine
  secondary indexes; composite keys index the first column non-uniquely),
  composite PRIMARY KEY (engine keys the first column) and trailing
  ENGINE/AUTO_INCREMENT/CHARSET/COLLATE table options. `exec_insert_tx`
  assigns sequence ids for missing/NULL/0 values and bumps the counter on
  explicit ids; sequences are per-table, lazily seeded from MAX(pk).
- **cms::compat — the dialect gate** — `CmsSqlGate::execute(session, sql)`:
  per-connection `CmsSession` (SET NAMES / SET sql_mode / SET autocommit /
  USE), SELECT function shims (`LAST_INSERT_ID()`, `FOUND_ROWS()`,
  `ROW_COUNT()`, `VERSION()`, `@@sql_mode`/`@@version`),
  `GET_LOCK/RELEASE_LOCK/IS_FREE_LOCK/IS_USED_LOCK` SQL shims,
  SQL_CALC_FOUND_ROWS strip + accounting, `SHOW TABLES [LIKE]`,
  `SHOW [FULL] COLUMNS` / `SHOW INDEX` via the catalog overlay with an
  engine-derived fallback, a canned `SHOW VARIABLES` subset, and MySQL
  errno classification (1062/1146/1064/1452/…) on every error.
- **cms::ddl_meta + cms::wordpress** — MySQL CREATE TABLE parser for the
  dbDelta-exact catalog overlay (raw `Type` strings round-trip, so dbDelta
  never sees a diff) and the 12-table WordPress core preset (faithful DDL,
  auto-increment anchors, composite-key overlay tests).
- **WordPress drop-in prototype** — `cms/php/wp-content/db.php`:
  `DNA_DB_wpdb extends wpdb` over `POST /api/query` (login token caching,
  wp_remote_post with a stream fallback, MySQL string escaping,
  insert_id from INSERT pk rows, dbDelta-capable SHOW output,
  utf8mb4-fixed charset reporting) + `cms/php/README_RU.md` (install,
  coverage, prototype limits).
- Tests: 35 cms unit tests total (224 with the feature, incl. the dbDelta
  idempotency comparison and plugin-DDL-through-gate); main build and its
  189 tests unchanged.

## v4.2.1 (2026-11-09) — исправления поверх v4.2

- **Исправлен молчаливый пустой JOIN** при обратном порядке сторон ON —
  стороны разрешаются по схеме правой таблицы.
- **Исправлено чтение после мгновенного ADD COLUMN** — NULL вместо
  «отсутствует».
- **Исправлен тег multi-row INSERT в pgwire** — `INSERT 0 N` вместо
  `INSERT 0 1`.
- **`ALTER TABLE RENAME TO t2`** — переименование таблицы одним батчем
  (схема + строки + индексные записи: ключи и payload'ы); DnaQL:
  `ALTER CHROMOSOME t RENAME TO t2`.
- `scripts/live_pgwire_test.py` — живой pg8000-тест extended protocol (10/10).

## v4.2.0 (2026-11) — ограничения сняты: полный ALTER TABLE, prepared statements, окна с рамками, ROLLUP/CUBE, WITH RECURSIVE, IndexJoin

Цель релиза — устранение документированных «честных ограничений»
(RELEASE_NOTES_v4.0.0 «Честные ограничения» и SQL_MANUAL §3.5).

- **Полный `ALTER TABLE`** (раньше — только `ADD COLUMN`):
  - `DROP COLUMN` — один атомарный WAL-батч переписывает схему, все строки
    (без удалённого поля — колонка не может «воскреснуть») и сметает
    индексы по колонке; PK-колонка и FK-колонки защищены честными ошибками;
  - `RENAME COLUMN a TO b` — атомарная перезапись схемы, строк и индексов;
    PK-переименование поддержано (ключи строк выводятся из значений);
    FK в других таблицах, ссылающиеся на колонку, обновляются;
  - `MODIFY COLUMN c T` / `CHANGE COLUMN a b T` — смена типа с конверсией
    значений: NULL → NULL; →INT: FLOAT округляется (MySQL-семантика,
    половина от нуля), TEXT парсится; →FLOAT: INT расширяется, TEXT
    парсится; →TEXT: любой Display-рендер; →DNA: TEXT обязан быть чистой
    ACGT (то же правило, что у INSERT-литералов); →TIMESTAMP: без изменений.
    Всё готовится в памяти: один неконвертируемый символ отменяет весь
    стейтмент до записи (никаких частичных конверсий). Смена типа
    PK-колонки не поддерживается (ключи строк выводятся из значения PK).
- **Prepared statements в pgwire** (PostgreSQL wire v3): расширенный
  протокол `Parse/Bind/Describe/Execute/Close/Flush/Sync` вместо ошибки
  0A000. Поддержаны именованные и безымянные стейтменты и порталы,
  плейсхолдеры `$n` и `?` (смешивать нельзя), текстовый формат параметров,
  NULL через -1, двоичный формат — явная понятная ошибка; после
  ErrorResponse остальные сообщения батча пропускаются до Sync (спека).
  Проверено живым клиентом psycopg2 (libpq): параметризованные SELECT и
  INSERT, новый E2E `scripts/pgwire_extended_e2e.py`. Попутный фикс
  протокола: CommandComplete теперь NUL-терминированный (требование libpq),
  INSERT-теги считают строки по `inserted_key`.
- **Оконные функции v4.2**: агрегаты как оконные функции
  (`SUM/COUNT/AVG/MIN/MAX OVER (...)`), рамки `ROWS BETWEEN ... AND ...`
  (полная грамматика: UNBOUNDED/n PRECEDING/FOLLOWING, CURRENT ROW) и
  `RANGE` для UNBOUNDED/CURRENT ROW границ; стандартные дефолты (вся
  партиция без ORDER BY; RANGE UNBOUNDED PRECEDING..CURRENT ROW с пирами).
  Окна вычисляются **после** агрегации (стандартный порядок): работают
  поверх GROUP BY, ссылки в PARTITION BY/ORDER BY могут быть агрегатами
  (`RANK() OVER (ORDER BY SUM(total_usd) DESC)`), вложенные агрегаты
  `SUM(SUM(x)) OVER ()` вычисляются как групповой агрегат (без GROUP BY —
  честная ошибка, как в PostgreSQL).
- **Группировка по наборам**: `GROUP BY a, b WITH ROLLUP` (MySQL),
  `GROUP BY ROLLUP (a, b)` и `GROUP BY CUBE (a, b)` (стандарт) —
  супер-агрегатные строки с NULL-маркерами, гранд-итог; CUBE ограничен
  12 колонками (4096 наборов).
- **`WITH RECURSIVE`**: CTE вида `base UNION [ALL] recursive` вычисляется
  итеративно (рекурсивная сторона видит только дельту прошлого раунда);
  `UNION` дедуплицирует строки (циклы в данных завершаются сами),
  `UNION ALL` — нет; жёсткие лимиты: 10 000 раундов / 1 000 000 строк.
- **Индексные JOIN-планы**: INNER/LEFT соединения по равенству переключаются
  на `IndexJoin` (проба индекса или PK на каждую строку внешней стороны),
  когда правая сторона индексирована и заметно больше левой (эвристика
  стоимости); RIGHT/FULL остаются на симметричных hash-планах. План всегда
  виден в `execution_plan` (`IndexJoin(...)` / `HashJoin(...)`).
- **Побочные улучшения чтения**: `SELECT *` проецирует ровно колонки схемы
  (устаревшие поля старых payload'ов невидимы), чтение строк фильтруется по
  живой схеме (read_table_rows / read_row_point), UPDATE физически чистит
  устаревшие поля при перезаписи строки.

Осталось честно (вне рамок релиза): Raft — одна группа без снапшотов
(чтения на лидере), S3-клиент без multipart (сегменты ≤ 5 ГБ), `LATERAL`
и value-offset `RANGE`-рамки, смена типа PK-колонки. См.
[RELEASE_NOTES_v4.2.0.md](docs/RELEASE_NOTES_v4.2.0.md).

## v4.1.0 (2026-11) — transparent storage & panel ops

- **Transparent storage for SQL operators** — the operator writes plain SQL
  and never has to read A/C/G/T chains:
  - `SHOW STORAGE FOR <table> [WHERE <pk> = <literal>]` (SQL): the
    SQL→DnaQL→DNA storage map. Without a predicate — one summary row per
    stored locus (chromosome, locus, storage key, payload size, DNA columns);
    with a PK filter — per-column detail with every value decoded to the
    human-readable form next to its physical RowCodec representation
    (nucleotide chains included). PK-only filter, read-only.
  - `ANALYZE LOCUS <table>:<pk> |> STORAGE_MAP();` (DnaQL): the same map,
    works on any row (no sequence field required).
  - `dna-db-core sql2dnaql --sql "INSERT ..."` now also prints a
    "storage map" section: which chromosome/locus/key the row will land at
    and how each value is physically stored — before anything is written.
- **Offline compaction CLI:** `dna-db-core compact --data-dir DIR [--json]` —
  checkpoint + full segment merge (drops shadowed versions and consumed
  tombstones); refuses a live data dir via the advisory lock (same as
  doctor). The resource benchmark now reports `disk_after_compact_mib`
  for DNA-DB alongside the raw footprint.
- **Admin panel catches up with v4.1** (embedded SPA, `serve --admin-port`):
  - `POST /api/explain` — SQL → DnaQL translation plus the physical storage
    map for a statement **without executing it**. The SQL console shows the
    block automatically after any mutating statement and on demand via the
    new "SQL → DnaQL" button — the operator sees the exact chromosome,
    locus, storage key and RowCodec representation before writing.
  - "Физическое хранение" (🔬) button on every row of the table browser —
    runs `SHOW STORAGE FOR <table> WHERE <pk> = …` and renders the
    per-column map in a modal.
  - `POST /api/compact` (admin only) — online full compaction safe under
    concurrent readers; the new "Обслуживание" dashboard panel reports the
    data-dir size before/after, freed bytes and removed-file count.
  - **Compaction history** — every completed run (panel `panel:<user>`, CLI,
    manual, auto) is appended to `<data_dir>/compaction_history.jsonl`
    (capped at 500 records) and served to the panel via the new
    `GET /api/compactions` (admin only): timestamp, trigger, segment count,
    bytes before → after, saved bytes, duration. The "Обслуживание" panel
    renders the journal as a table, newest first.
  - **Prometheus export of compaction results** — `/metrics` now carries
    `dnadb_compactions_total`, `dnadb_compaction_bytes_before` /
    `dnadb_compaction_bytes_after` / `dnadb_compaction_bytes_saved`,
    `dnadb_compaction_last_duration_seconds`,
    `dnadb_compaction_last_success_timestamp_seconds` and
    `dnadb_data_dir_bytes` (whole-directory footprint).
  - **STORAGE_MAP hand-off** — the 🔬 storage-map modal of the table browser
    gained a "STORAGE_MAP в DnaQL-консоли" button: it prefills
    `ANALYZE LOCUS <table>:<pk> |> STORAGE_MAP();` in the DnaQL console and
    runs it — the same physical map in DnaQL terms (STORAGE_MAP mode of the
    console). STORAGE_MAP examples in the DnaQL cheatsheet.
  - `GET /api/health` now reports `data_dir_bytes`; the dashboard shows a
    "Данные на диске" card (GiB-aware formatter, path in the tooltip) and a
    compaction counter card.
  - Tests: `admin::tests::panel_explain_compact_and_disk_size` (real
    HTTP round-trips: ACL 403s for viewers, JOIN rejection, TX transpile,
    `/api/compactions`, `/metrics` compaction gauges).

## Unreleased — DnaQL v2.2 «SQL parity» + SQL engine fixes

**DnaQL v2.2** (`src/dna_ql.rs`, `src/sql_to_dnaql.rs`) closes the last
dialect gaps: every SQL command now has a native DnaQL spelling and the
`sql_to_dnaql` transpiler converts SQL → DnaQL without losing semantics.

- New pipeline stages mirroring the SQL engine: `JOIN` / `LEFT` / `RIGHT` /
  `FULL [OUTER] JOIN` (hash join, `joined_` conflict naming, NULL-extension),
  `GROUP [BY …] AGG name = COUNT/SUM/AVG/MIN/MAX(col)` (NULL-skipping, Int-sum
  preservation, HAVING = `WHERE` after `GROUP`), `OFFSET`; computed
  `EMIT expr AS alias`; `NOT` in `WHERE` expressions (the manual promised it,
  the parser now delivers).
- `UNION [ALL]` compound pipelines with a SORT/LIMIT/OFFSET tail applied to
  the compound result (SQL semantics; column names from the left side,
  DISTINCT dedup).
- DDL & introspection: `SHOW CHROMOSOMES` (alias `SHOW TABLES`),
  `ALTER CHROMOSOME … ADD COLUMN`, `CREATE [UNIQUE] INDEX` / `DROP INDEX`,
  `EXPLAIN FROM … | FIND …` (plan instead of rows; writes rejected).
- Row-set statements: top-level / in-TX `UPDATE chr SET … [WHERE …]` and
  `DELETE FROM chr [WHERE …]` (atomic one-WAL-batch TX, FK CASCADE /
  honest RESTRICT), and the `?=` insert-if-absent operator — the DnaQL
  spelling of `INSERT … ON CONFLICT DO NOTHING`.
- Transpiler now translates the full SQL surface (previously JOIN, GROUP BY,
  OFFSET, computed projections, UNION, SHOW/ALTER/INDEX/EXPLAIN were
  rejected); fixed the UPSERT translation bug where the `ON CONFLICT` tail
  was silently ignored — `DO NOTHING` → `?=`, full non-PK `DO UPDATE SET` →
  exact `+=` upsert, partial `DO UPDATE SET` → explicit error.

**SQL engine fixes** (`src/sql_engine.rs`):
- `UNION` renamed right-hand rows positionally over BTreeMap iteration
  order, drifting values between slots whenever a right row carried a
  different key set than the first row (e.g. after a partial INSERT);
  the rename now goes by field name (regression test:
  `union_rename_is_by_field_name_not_row_order`).
- `FULL OUTER JOIN` silently overwrote conflicting columns instead of
  using the `joined_` prefix like INNER/LEFT JOIN, and its unmatched-right
  branch NULL-padding was dead code — both fixed
  (`full_join_conflict_columns_use_joined_prefix`).
- Conformance matrix in `scripts/sql_feature_test.py` updated: DNA-DB is
  32/32 (the v3.0 gaps are closed); only MySQL's FULL OUTER JOIN remains
  in `GAPS`.

**Test robustness:** the Raft failover test's convergence window widened
from 4 s to 10 s (ticker threads can be starved on loaded 2-vCPU runners;
correctness assertions unchanged).

Verification: `cargo test --release` **230 PASS** (199 lib + 31
integration, incl. 8 new DnaQL v2.2 feature tests and the SQL↔DnaQL
parity test); canonical SQL conformance run: **32/32 ok, 0 mismatch,
0 error**; protocol smoke suite 15/15.

## v4.0.0-GA (2026-10-31) — Enterprise production release

Full implementation of the roadmap on top of the audited v3.5.0 baseline
(details in [docs/RELEASE_NOTES_v4.0.0.md](docs/RELEASE_NOTES_v4.0.0.md)):

- **Unified Query Engine:** `RIGHT`/`FULL [OUTER] JOIN`, `UNION [ALL]`,
  scalar & correlated subqueries, `EXISTS`, CTE (`WITH`), UPSERT
  (`INSERT ... ON CONFLICT`), window functions (`ROW_NUMBER`/`RANK`/
  `DENSE_RANK`), sessions (`BEGIN`/`COMMIT`/`ROLLBACK`), `EXPLAIN`,
  `SHOW TABLES`, `SELECT VERSION()` — SQL conformance **32/32 ok,
  0 unsupported, 0 mismatch**.
- **pgwire bridge** (`src/pgwire.rs`): PostgreSQL Wire Protocol v3 on port
  5432 — the same SqlEngine and ACL served over both protocols; E2E client
  test passes 8/8 steps.
- **Raft consensus** (`src/raft.rs` + `cluster` subcommand): quorum
  elections, persistent term/log, log replication with conflict rollback,
  failover < 2 s SLA, zero loss of committed writes.
- **Cloud tiering & online DDL** (`src/tiered_storage.rs`): S3-compatible
  client (AWS SigV4, rustls), segment demotion/promotion, metadata-only
  `ALTER TABLE ... ADD COLUMN`, PITR snapshots (`pitr --target/--restore`).
- **Enterprise GA:** Prometheus `/metrics` endpoint (0.0.4 text format),
  updated Kubernetes manifests (`DnaDbCluster` CRD, StatefulSet,
  ServiceMonitor).
- Verification: `cargo test --release` **215 PASS**; chaos suite 3/3
  (300 000 key verifications, 0 losses); benchmark v4.0.0 — batch-load
  308 423 rows/s, SQL SELECT pk 27 074 ops/s
  ([docs/bench_compare_results_v400_linux.json](docs/bench_compare_results_v400_linux.json)).

## v3.5.0 (2026-10-31) — Audit remediation release

All findings from the v3.4.0 security & quality audit (3 × P0, 12 × P1, plus
the actionable P2 items) are fixed in this release. 197 automated tests pass
(182 unit + 2 encryption + 13 recovery, incl. 11 new regression tests), the
production smoke suite (15 checks) and the new security smoke suite (12
checks) pass against the release binary. Durability was re-proven under
SIGKILL (123 408 acknowledged writes, 0 lost, 0 corrupt) and chaos (3/3
scenarios, 300 000 key verifications); the three-way benchmark against
MySQL 8.4.6 and PostgreSQL 17.11 was re-run on Linux (see
docs/TEST_RESULTS.md and docs/DB_COMPARISON.md).

### P0 — critical security

- **Stack overflow in the recursive-descent parsers killed the whole server.**
  Both the SQL and DnaQL parsers now bound expression/subquery nesting
  (limit 128) and return a plain parse error
  (`SQL: expression nested too deeply (limit 128)` /
  `DnaQL: ...`) instead of recursing once per `(`.  On top of that the release
  profile switched from `panic = "abort"` to `panic = "unwind"`, and every
  query handler (TCP protocol + admin panel console) runs inside a
  `catch_unwind` fault guard: a panic now costs one request
  (`ERR: internal error: request aborted by the fault guard`), not the
  process and all of its connections.
  (sql_engine.rs, dna_ql.rs, server.rs, admin.rs, Cargo.toml)
- **ACL bypass: `ANALYZE LOCUS` read rows of any table.**
  `DnaQlAst::BioAnalysis` returned an empty table list from the ACL
  resolver, so a table-restricted user could read any locus of any table.
  The locus table is now part of the permission check.
  (dna_ql.rs `collect_ast_tables`)
- **ACL bypass: bare `DROP INDEX name` skipped the permission check.**
  The bare form does not name its table and the ACL resolver cannot touch
  storage to resolve it, so it silently authorised an index drop on ANY
  table. It is now rejected for table-restricted users with a hint to use
  the documented `DROP INDEX <name> ON <table>` form; administrators are
  unaffected.  (sql_engine.rs `collect_stmt_tables`)
- **Bootstrap credential `admin/password` with `must_change: false`.**
  A fresh data directory now generates a cryptographically random 24-symbol
  bootstrap password (≈140 bits, unambiguous alphabet), prints it exactly
  once to stderr and seeds the account with `must_change = true`. The static
  default is gone: `--admin-pass password` is still accepted but also forces
  `must_change`.  The stale prebuilt binary was removed from the repository.
  (main.rs, auth.rs `open_with_policy`, server.rs `SecurityManager::open_with_policy`)

### P1 — high

- **Mirror write failure left the persisted WAL frame in place.** A write
  that failed to the caller (mirror/Strand B error) resurrected itself from
  the WAL on the next restart. `put`/`delete`/`write_batch` now capture the
  pre-append WAL mark and roll the frame back (`WalWriter::logical_len` +
  `WalWriter::rollback_to`, including the rotated-WAL edge case) before
  returning the error; the memtable is only touched after the mirror
  succeeds.  (engine.rs, wal.rs)
- **WAL replay ignored memtable capacity → OOM on restart.** Replaying a
  huge WAL buffered the whole log in memory before the single end-of-loop
  capacity check. The replay loop now flushes incrementally whenever the
  active memtable fills up.  (engine.rs `Engine::open`)
- **Serializable isolation silently degraded to last-writer-wins.** The
  commit lock covered only Serializable commits, so a ReadCommitted rival
  could land between a Serializable transaction's baseline validation and
  its batch. Every commit now holds the commit lock across validate→write.
  (tx.rs `TransactionCoordinator::commit`)
- **Global lock during fsync blocked all reads.** Readers held
  `mutation_gate.read()` for the whole lookup, so the writer's WAL fsync
  stalled every `get`/`scan`. Readers now take a short gate to snapshot the
  active/immutable memtable Arcs and the segment list, then read without the
  gate; tombstone semantics and newest-layer-wins merging keep the results
  linearizable.  (engine.rs `read_snapshot`)
- **Slowloris: only a per-read timeout existed.** A client drip-feeding one
  byte every 9 s could hold an unauthenticated connection forever. An
  absolute 30 s pre-auth deadline now drops the connection regardless of
  traffic.  (server.rs `PRE_AUTH_TOTAL_TIMEOUT`)
- **`doctor` could mutate a live database.** The server now holds an
  exclusive `flock` on `<data-dir>/.dna-db.lock` for its whole lifetime
  (fs2; the OS releases it on process death, so no stale locks), `doctor`
  refuses to run while the lock is held, and two concurrent doctor runs are
  mutually excluded. A second server instance on the same data dir is also
  refused.  (main.rs `acquire_dir_lock`)
- **`expr_to_sql` dropped parentheses.** `a * (b + c)` was rendered as
  `a * b + c`, so materialised `IN (SELECT ...)` subqueries computed
  silently wrong results. Rendering is now precedence-aware.
  (sql_engine.rs `expr_to_sql`)
- **Hash join semantics.** `NULL = NULL` rows were joined (three-valued
  logic violation) and `Int(5)` did not match `Float(5.0)` (per-type hash
  encoding). Join keys now skip NULLs and canonicalise integral floats.
  (sql_engine.rs `hash_join`/`hash_join_left`)
- **Silent integer overflow in TX mutations.** DnaQL `+=`/`-=` wrapped i64
  silently; overflow now aborts the mutation with an error. WHERE-clause
  arithmetic switched from `wrapping_*` to checked ops (overflow yields
  NULL).  (dna_ql.rs `apply_assign`, expr.rs `arith`)
- **Both CI workflows had broken triggers** (`branches: ain]` instead of
  `branches: [main]`) — CI never ran. Fixed in
  `.github/workflows/ci.yml` and `bench-linux.yml`.

### P2 — documentation / quality

- `docs/PROTOCOL.md` and `README.md` claimed per-block **CRC32C (SSE4.2)**;
  the implementation is CRC-32 (IEEE) via `crc32fast`. Docs corrected — the
  on-disk format is unchanged.
- 11 new regression tests lock every fix above in place
  (`security_regression_tests`, `isolation_regression_tests`,
  `rollback_regression_tests`).

### Upgrade notes

- The release profile is now `panic = "unwind"`; the fault guard turns any
  residual panic into a per-request error. If you embed the engine, panics
  no longer abort your process.
- `doctor` exits with an error while a server (or another doctor) holds the
  data directory lock — stop the server first.
- Client scripts that relied on logging in with `admin/password` on a fresh
  data directory must read the generated password from stderr once, or pass
  `--admin-pass`/`DNA_DB_ADMIN_PASS` explicitly.
