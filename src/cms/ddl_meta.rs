// SPDX-License-Identifier: AGPL-3.0-only
//! MySQL CREATE TABLE DDL parser for the CMS catalog overlay.
//!
//! dbDelta (wp-admin/includes/upgrade.php) compares `SHOW FULL COLUMNS`
//! output against the plugin's CREATE TABLE **textually**: the `Type` string
//! must come back exactly as written in the DDL ("bigint(20) unsigned",
//! "varchar(191)", "longtext") or dbDelta will emit ALTER TABLE on every
//! run. The engine schema (relational::ColumnType) is far coarser than that,
//! so the CMS edition keeps a per-table overlay built by parsing the
//! original DDL once at CREATE time:
//!
//!   MySQL DDL ──parse──▶ CmsTableMeta ─┬─▶ normalized engine DDL (CREATE TABLE ...)
//!                                      ├─▶ SHOW FULL COLUMNS rows (dbDelta-exact)
//!                                      └─▶ SHOW INDEX rows
//!
//! Supported subset (WordPress core + WooCommerce DDL shapes): column types
//! with length/precision, `unsigned`, `NOT NULL`/`NULL`, `DEFAULT <literal>`,
//! `auto_increment`, `PRIMARY KEY (a, b)`, `UNIQUE KEY name (col(len))`,
//! `KEY name (col(len))`, backticked identifiers, table options after the
//! closing paren (ENGINE/CHARSET/COLLATE — ignored). `FOREIGN KEY` lines are
//! skipped in the overlay (engine-level FKs are declared separately).
//!
//! Known deviations (documented in CMS_EDITION_RU.md §4): the engine has a
//! single-column PK, so for composite PRIMARY KEYs the overlay keeps the
//! full key for SHOW output while the engine table keys on the first column.

use crate::relational::{ColumnType, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub struct CmsColumnMeta {
    pub field: String,
    /// Raw MySQL type text as written in the DDL (lowercased), e.g.
    /// "bigint(20) unsigned", "varchar(191)", "decimal(10,2)".
    pub mysql_type: String,
    pub engine_type: ColumnType,
    pub not_null: bool,
    /// DDL default as written (unquoted), `None` = no DEFAULT clause.
    pub default: Option<String>,
    pub auto_increment: bool,
    /// `ON UPDATE CURRENT_TIMESTAMP` column flag: SHOW CREATE TABLE must
    /// reproduce it, SHOW FULL COLUMNS reports it in Extra, and the gate
    /// auto-bumps such columns on UPDATE when the SET list omits them
    /// (MySQL semantics; wp_posts.post_modified_gmt, wp_comments…).
    pub on_update_current_timestamp: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CmsIndexMeta {
    pub name: String,
    pub unique: bool,
    /// (column, optional prefix length) in index order.
    pub columns: Vec<(String, Option<u16>)>,
}

/// v4.4: CHECK constraint captured from the DDL (table-level line, inline
/// column-level, or `CONSTRAINT name CHECK`) — SHOW CREATE TABLE / mysqldump
/// round-trips it and the engine schema receives it through
/// `normalized_engine_ddl` (the write path enforces it).
#[derive(Debug, Clone, PartialEq)]
pub struct CmsCheckMeta {
    pub name: String,
    /// Raw expression text between the parens, as written in the DDL.
    pub expr: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CmsTableMeta {
    pub table: String,
    pub columns: Vec<CmsColumnMeta>,
    /// Full primary key (possibly composite; engine keys on the first col).
    pub primary_key: Vec<String>,
    pub indexes: Vec<CmsIndexMeta>,
    /// v4.4: CHECK constraints (table-level + inline column-level).
    pub check_constraints: Vec<CmsCheckMeta>,
    pub auto_increment_column: Option<String>,
    /// Raw table options after the closing paren (`ENGINE=InnoDB AUTO_INCREMENT=12
    /// DEFAULT CHARSET=utf8mb4 COLLATE=…`) — kept verbatim so SHOW CREATE
    /// TABLE / mysqldump export round-trips the declaration. `None` when the
    /// DDL carried no options.
    pub table_options: Option<String>,
}

/// Split a string into "top-level" comma segments, honouring parentheses
/// depth and single-quoted strings (with backslash and '' escapes).
pub(crate) fn split_top_level(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut depth = 0usize;
    let mut in_quote = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quote {
            cur.push(c);
            match c {
                '\\' => {
                    if let Some(&n) = chars.peek() {
                        cur.push(n);
                        chars.next();
                    }
                }
                '\'' => {
                    if chars.peek() == Some(&'\'') {
                        cur.push('\'');
                        chars.next();
                    } else {
                        in_quote = false;
                    }
                }
                _ => {}
            }
            continue;
        }
        match c {
            '\'' => {
                in_quote = true;
                cur.push(c);
            }
            '(' => {
                depth += 1;
                cur.push(c);
            }
            ')' => {
                depth = depth.saturating_sub(1);
                cur.push(c);
            }
            ',' if depth == 0 => {
                parts.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur.trim().to_string());
    }
    parts
}

fn strip_backticks(s: &str) -> String {
    s.trim().trim_matches('`').trim().to_string()
}

/// MySQL type text → engine ColumnType.
fn engine_type_of(mysql_type: &str) -> ColumnType {
    let base = mysql_type.split('(').next().unwrap_or(mysql_type).trim().to_ascii_lowercase();
    match base.as_str() {
        "bigint" | "int" | "integer" | "mediumint" | "smallint" | "tinyint" | "bit" => ColumnType::Int64,
        "float" | "double" | "real" | "decimal" | "numeric" => ColumnType::Float64,
        "datetime" | "timestamp" | "date" | "time" => ColumnType::Timestamp,
        // Everything text-ish (varchar/char/tinytext/mediumtext/longtext/text)
        // maps to the engine TEXT.
        _ => ColumnType::Text,
    }
}

/// Scale of a `decimal(p,s)` / `numeric(p,s)` declaration — the number of
/// digits MySQL transmits after the decimal point ("250" in decimal(10,2)
/// reads back as "250.00"). `decimal`/`numeric` without args is scale 0.
/// `None` for every non-decimal type.
pub(crate) fn decimal_scale(mysql_type: &str) -> Option<u8> {
    let base = mysql_type
        .split('(')
        .next()
        .unwrap_or(mysql_type)
        .trim()
        .to_ascii_lowercase();
    if base != "decimal" && base != "numeric" {
        return None;
    }
    let Some(inner) = mysql_type.split('(').nth(1) else {
        return Some(0);
    };
    let args = inner.split(')').next().unwrap_or("");
    match args.split(',').nth(1) {
        Some(s) => s.trim().parse::<u8>().ok().map(|v| v.min(30)),
        None => Some(0), // decimal(p) → scale 0
    }
}

/// Extract `(args)` after a keyword: returns the trimmed inner text and
/// strips the consumed parens from `rest`.
fn take_paren_group(rest: &str) -> Option<String> {
    let start = rest.find('(')?;
    let mut depth = 0usize;
    let mut in_quote = false;
    for (i, c) in rest.char_indices().skip(start) {
        if in_quote {
            match c {
                '\\' => {}
                '\'' => in_quote = false,
                _ => {}
            }
            continue;
        }
        match c {
            '\'' => in_quote = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(rest[start + 1..i].to_string());
                }
            }
            _ => {}
        }
    }
    None
}

/// Parse column prefix length like `col(191)` → (col, Some(191)).
fn parse_key_column(token: &str) -> (String, Option<u16>) {
    let token = token.trim();
    if let Some(open) = token.find('(') {
        let name = token[..open].trim().trim_matches('`').to_string();
        let len = token[open + 1..]
            .trim_end_matches(')')
            .trim()
            .parse::<u16>()
            .ok();
        (name, len)
    } else {
        (strip_backticks(token), None)
    }
}

/// Unquote a DEFAULT literal: 'it''s' → it's, 0 → 0, NULL → None.
fn unquote_default(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("NULL") {
        return None;
    }
    if raw.starts_with('\'') && raw.ends_with('\'') && raw.len() >= 2 {
        let inner = &raw[1..raw.len() - 1];
        return Some(inner.replace("''", "'").replace("\\'", "'").replace("\\\\", "\\"));
    }
    Some(raw.to_string())
}

impl CmsTableMeta {
    /// Parses the WordPress/WooCommerce CREATE TABLE subset. Table options
    /// after the closing paren are ignored.
    pub fn parse_create_table(ddl: &str) -> Result<CmsTableMeta, String> {
        let ddl = ddl.trim().trim_end_matches(';');
        let upper = ddl.to_ascii_uppercase();
        let body_start = ddl
            .find('(')
            .ok_or_else(|| "DDL: no column list found".to_string())?;
        // Table name: between CREATE TABLE [IF NOT EXISTS] and the '('.
        let head = &ddl[..body_start];
        let head_lower = head.to_ascii_lowercase();
        let pos = head_lower
            .find("table")
            .ok_or_else(|| "DDL: not a CREATE TABLE statement".to_string())?;
        let mut name_part = head[pos + "table".len()..].trim();
        if name_part.to_ascii_lowercase().starts_with("if not exists") {
            name_part = name_part["if not exists".len()..].trim();
        }
        let table = strip_backticks(name_part);
        if table.is_empty() {
            return Err("DDL: empty table name".to_string());
        }
        let _ = upper; // (kept for future keyword dispatch)

        // Body: balanced parens from body_start. `body_end` is the BYTE
        // offset of the closing paren (char_indices — multibyte-safe; DDL
        // options/comments may carry non-ASCII text).
        let mut depth = 0usize;
        let mut in_quote = false;
        let mut body_end = ddl.len();
        for (bi, c) in ddl.char_indices() {
            if bi < body_start {
                continue;
            }
            if in_quote {
                match c {
                    '\\' => {}
                    '\'' => in_quote = false,
                    _ => {}
                }
                continue;
            }
            match c {
                '\'' => in_quote = true,
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        body_end = bi;
                        break;
                    }
                }
                _ => {}
            }
        }
        let body = &ddl[body_start + 1..body_end];

        let tail = ddl[body_end + 1..]
            .trim()
            .trim_end_matches(';')
            .trim()
            .to_string();
        let table_options = if tail.is_empty() { None } else { Some(tail) };
        let mut meta = CmsTableMeta {
            table,
            columns: Vec::new(),
            primary_key: Vec::new(),
            indexes: Vec::new(),
            check_constraints: Vec::new(),
            auto_increment_column: None,
            table_options,
        };

        for seg in split_top_level(body) {
            let first_word = seg
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_uppercase();
            match first_word.as_str() {
                "PRIMARY" => {
                    let group = take_paren_group(&seg)
                        .ok_or_else(|| format!("DDL {}: PRIMARY KEY without (cols)", meta.table))?;
                    meta.primary_key = group
                        .split(',')
                        .map(|c| strip_backticks(&parse_key_column(c).0))
                        .collect();
                }
                "UNIQUE" => {
                    // UNIQUE KEY name (cols) | UNIQUE name (cols) | UNIQUE (cols)
                    let after = seg["UNIQUE".len()..].trim();
                    let after = after
                        .strip_prefix("KEY")
                        .or_else(|| after.strip_prefix("INDEX"))
                        .unwrap_or(after)
                        .trim();
                    let group = take_paren_group(after)
                        .ok_or_else(|| format!("DDL {}: UNIQUE KEY without (cols)", meta.table))?;
                    let head = after[..after.find('(').unwrap_or(after.len())].trim();
                    let name = if head.is_empty() {
                        // MySQL would name it PRIMARY-ish; use first column.
                        parse_key_column(group.split(',').next().unwrap_or("")).0
                    } else {
                        strip_backticks(head.split_whitespace().next().unwrap_or("idx"))
                    };
                    let cols = group
                        .split(',')
                        .map(parse_key_column)
                        .collect::<Vec<_>>();
                    meta.indexes.push(CmsIndexMeta { name, unique: true, columns: cols });
                }
                "KEY" | "INDEX" | "SPATIAL" | "FULLTEXT" => {
                    let rest = seg.splitn(2, ' ').nth(1).unwrap_or("").trim();
                    let group = take_paren_group(rest)
                        .ok_or_else(|| format!("DDL {}: KEY without (cols)", meta.table))?;
                    let head = rest[..rest.find('(').unwrap_or(rest.len())].trim();
                    let name = strip_backticks(head.split_whitespace().next().unwrap_or("idx"));
                    let cols = group.split(',').map(parse_key_column).collect::<Vec<_>>();
                    meta.indexes.push(CmsIndexMeta { name, unique: false, columns: cols });
                }
                "CHECK" => {
                    // v4.4 table-level CHECK (expr) — capture for the SHOW
                    // CREATE round-trip and the engine schema (write-path
                    // enforcement lives in the engine).
                    let expr = take_paren_group(&seg)
                        .ok_or_else(|| format!("DDL {}: CHECK without (expr)", meta.table))?;
                    meta.check_constraints.push(CmsCheckMeta {
                        name: format!(
                            "chk_{}_{}",
                            meta.table,
                            meta.check_constraints.len() + 1
                        ),
                        expr,
                    });
                }
                "CONSTRAINT" => {
                    // CONSTRAINT `name` CHECK (expr) (mysqldump/mariadb-dump
                    // emission) — capture; other CONSTRAINT forms stay
                    // skipped (engine FKs are declared separately).
                    let rest = seg["CONSTRAINT".len()..].trim();
                    let Some(name_end) = rest.find(char::is_whitespace) else {
                        return Err(format!("DDL {}: CONSTRAINT without a name", meta.table));
                    };
                    let cname = strip_backticks(&rest[..name_end]);
                    let after = rest[name_end..].trim_start();
                    if after.to_ascii_uppercase().starts_with("CHECK") {
                        let expr = take_paren_group(after).ok_or_else(|| {
                            format!(
                                "DDL {}: CONSTRAINT {} CHECK without (expr)",
                                meta.table, cname
                            )
                        })?;
                        meta.check_constraints.push(CmsCheckMeta { name: cname, expr });
                    }
                }
                "FOREIGN" => {
                    // Skipped in the overlay (engine FKs declared separately).
                }
                _ => {
                    // Column definition — shared parser (also used by the
                    // gate's ALTER TABLE overlay sync). Backtick-quoted
                    // field names are supported so SHOW CREATE TABLE output
                    // (and mysqldump DDL) re-parses byte-identically when
                    // called directly (the gate strips backticks earlier,
                    // but the parser is also a public entry point for dump
                    // roundtrips).
                    let (col, inline_pk, inline_unique, inline_checks) =
                        Self::parse_column_definition(&seg, &meta.table)?;
                    if inline_pk {
                        meta.primary_key.push(col.field.clone());
                    }
                    if inline_unique {
                        // Inline UNIQUE — model as a unique index.
                        let iname = format!("{}_{}_uniq", meta.table, col.field);
                        meta.indexes.push(CmsIndexMeta {
                            name: iname,
                            unique: true,
                            columns: vec![(col.field.clone(), None)],
                        });
                    }
                    meta.check_constraints.extend(inline_checks);
                    if col.auto_increment {
                        meta.auto_increment_column = Some(col.field.clone());
                    }
                    meta.columns.push(col);
                }
            }
        }

        if meta.columns.is_empty() {
            return Err(format!("DDL {}: no columns parsed", meta.table));
        }
        // MySQL implicitly PKs the auto_increment column when only it is marked.
        if meta.primary_key.is_empty() {
            if let Some(ac) = &meta.auto_increment_column {
                meta.primary_key.push(ac.clone());
            }
        }
        Ok(meta)
    }

    /// Parse ONE column-definition segment: a CREATE TABLE column-list item
    /// or the tail of `ALTER TABLE … ADD|MODIFY|CHANGE [COLUMN]`. Handles
    /// backticked names, MySQL type text with `(n[,m])`, and the flag tail
    /// (UNSIGNED, NOT NULL/NULL, DEFAULT, AUTO_INCREMENT, inline PRIMARY
    /// KEY, inline UNIQUE, ON UPDATE CURRENT_TIMESTAMP[()],
    /// CHARACTER SET/COLLATE/COMMENT/REFERENCES consume-to-end).
    /// Returns `(column, inline_pk, inline_unique)`; the engine type is
    /// derived from the MySQL type here.
    pub(crate) fn parse_column_definition(
        seg: &str,
        table: &str,
    ) -> Result<(CmsColumnMeta, bool, bool, Vec<CmsCheckMeta>), String> {
        let seg_trim = seg.trim_start();
        let field;
        let after_name;
        if let Some(open) = seg_trim.strip_prefix('`') {
            let Some(close) = open.find('`') else {
                return Err(format!("DDL {}: unterminated backticked column name", table));
            };
            field = open[..close].to_string();
            after_name = open[close + 1..].trim_start();
        } else {
            field = strip_backticks(seg_trim.split_whitespace().next().unwrap_or(""));
            if field.is_empty() {
                return Err(format!("DDL {}: empty column name", table));
            }
            after_name = seg_trim[field.len()..].trim_start();
        }
        if field.is_empty() {
            return Err(format!("DDL {}: empty column name", table));
        }
        // Type = identifier + optional (n[,m]).
        let mut type_text = String::new();
        let mut rest = after_name;
        let type_word: String = after_name
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if type_word.is_empty() {
            return Err(format!("DDL {}: column '{}' has no type", table, field));
        }
        type_text.push_str(&type_word.to_ascii_lowercase());
        rest = rest[type_word.len()..].trim_start();
        // Type length only IMMEDIATELY after the type word (`varchar(191)`).
        // A later paren group belongs to a constraint (`float CHECK (price
        // >= 0)`), not the type — the old scan-forward grabbed it as the
        // length and corrupted mysql_type (v4.4 fix).
        if rest.starts_with('(') {
            if let Some(group) = take_paren_group(rest) {
                type_text.push_str(&format!("({})", group.replace(' ', "")));
                // Close of the FIRST paren group (skipping its own ')'):
                // rfind would jump to a ')' inside a later quoted DEFAULT value.
                let open = rest.find('(').unwrap_or(0);
                let close = open + 1 + group.len() + 1;
                rest = rest[close..].trim_start();
            }
        }
        let mut col = CmsColumnMeta {
            field,
            mysql_type: type_text,
            engine_type: ColumnType::Text, // refined below
            not_null: false,
            default: None,
            auto_increment: false,
            on_update_current_timestamp: false,
        };
        let mut inline_pk = false;
        let mut inline_unique = false;
        let mut inline_checks: Vec<CmsCheckMeta> = Vec::new();
        // Flags loop.
        loop {
            let upper_rest = rest.to_ascii_uppercase();
            if upper_rest.starts_with("UNSIGNED") {
                col.mysql_type.push_str(" unsigned");
                rest = rest["UNSIGNED".len()..].trim_start();
            } else if upper_rest.starts_with("NOT NULL") {
                col.not_null = true;
                rest = rest["NOT NULL".len()..].trim_start();
            } else if upper_rest.starts_with("NULL") {
                rest = rest["NULL".len()..].trim_start();
            } else if upper_rest.starts_with("DEFAULT") {
                rest = rest["DEFAULT".len()..].trim_start();
                let (raw, consumed) = take_default_literal(rest)?;
                col.default = unquote_default(&raw);
                rest = rest[consumed..].trim_start();
            } else if upper_rest.starts_with("AUTO_INCREMENT") {
                col.auto_increment = true;
                rest = rest["AUTO_INCREMENT".len()..].trim_start();
            } else if upper_rest.starts_with("PRIMARY KEY") {
                // Inline PRIMARY KEY column constraint — the MySQL-standard
                // single-column form plugins use (`sku varchar(20) NOT NULL
                // PRIMARY KEY`). Row locking / PointGet need the overlay PK.
                inline_pk = true;
                rest = rest["PRIMARY KEY".len()..].trim_start();
            } else if upper_rest.starts_with("UNIQUE") {
                inline_unique = true;
                rest = rest["UNIQUE".len()..].trim_start();
            } else if upper_rest.starts_with("ON UPDATE") {
                // `ON UPDATE CURRENT_TIMESTAMP[()]` — the column refreshes
                // to NOW() on every UPDATE that omits it (MySQL semantics,
                // gate-level rewrite).
                rest = rest["ON UPDATE".len()..].trim_start();
                let upper_rest = rest.to_ascii_uppercase();
                if upper_rest.starts_with("CURRENT_TIMESTAMP") {
                    col.on_update_current_timestamp = true;
                    rest = rest["CURRENT_TIMESTAMP".len()..].trim_start();
                    if rest.starts_with("()") {
                        rest = rest[2..].trim_start();
                    }
                } else {
                    // Unsupported ON UPDATE expression — skip the token so
                    // the flag loop can resynchronize.
                    let next = rest.split_whitespace().next().unwrap_or("");
                    rest = rest[next.len()..].trim_start();
                }
            } else if upper_rest.starts_with("CHECK") {
                // v4.4: inline column-level CHECK (expr) — captured so SHOW
                // CREATE TABLE / mysqldump round-trips it; the engine schema
                // receives it via normalized_engine_ddl (table-level form).
                rest = rest["CHECK".len()..].trim_start();
                if let Some(expr) = take_paren_group(rest) {
                    let open = rest.find('(').unwrap_or(0);
                    let close = open + 1 + expr.len() + 1;
                    inline_checks.push(CmsCheckMeta {
                        name: format!("chk_{}_{}", table, col.field),
                        expr,
                    });
                    rest = rest[close..].trim_start();
                } else {
                    rest = "";
                }
            } else if upper_rest.starts_with("CHARACTER SET")
                || upper_rest.starts_with("COLLATE")
                || upper_rest.starts_with("COMMENT")
                || upper_rest.starts_with("REFERENCES")
            {
                // consume to end — none of these appear before another flag
                // in the supported subset.
                rest = "";
            } else {
                break;
            }
        }
        col.engine_type = engine_type_of(&col.mysql_type);
        Ok((col, inline_pk, inline_unique, inline_checks))
    }

    /// SHOW FULL COLUMNS rows, dbDelta-exact: Field, Type (raw DDL text),
    /// Collation, Null, Key, Default, Extra, Privileges, Comment.
    pub fn show_full_columns_rows(&self) -> Vec<BTreeMap<String, Value>> {
        let mut rows = Vec::new();
        for col in &self.columns {
            let is_text = matches!(col.engine_type, ColumnType::Text);
            let key = if self.primary_key.iter().any(|c| c == &col.field) {
                "PRI"
            } else {
                let uniq = self
                    .indexes
                    .iter()
                    .filter(|i| i.unique)
                    .any(|i| i.columns.first().map(|(c, _)| c) == Some(&col.field));
                let plain = self
                    .indexes
                    .iter()
                    .filter(|i| !i.unique)
                    .any(|i| i.columns.first().map(|(c, _)| c) == Some(&col.field));
                if uniq {
                    "UNI"
                } else if plain {
                    "MUL"
                } else {
                    ""
                }
            };
            let mut r = BTreeMap::new();
            r.insert("Field".into(), Value::Text(col.field.clone()));
            r.insert("Type".into(), Value::Text(col.mysql_type.clone()));
            r.insert(
                "Collation".into(),
                if is_text {
                    Value::Text("utf8mb4_unicode_520_ci".into())
                } else {
                    Value::Null
                },
            );
            r.insert("Null".into(), Value::Text(if col.not_null { "NO" } else { "YES" }.into()));
            r.insert("Key".into(), Value::Text(key.into()));
            r.insert(
                "Default".into(),
                match &col.default {
                    Some(d) => Value::Text(d.clone()),
                    None => Value::Null,
                },
            );
            r.insert(
                "Extra".into(),
                Value::Text(
                    if col.on_update_current_timestamp {
                        // MariaDB 10.11 form (lowercase function call).
                        "on update current_timestamp()".to_string()
                    } else if col.auto_increment {
                        "auto_increment".to_string()
                    } else {
                        String::new()
                    }
                    .into(),
                ),
            );
            r.insert(
                "Privileges".into(),
                Value::Text("select,insert,update,references".into()),
            );
            r.insert("Comment".into(), Value::Text(String::new()));
            rows.push(r);
        }
        rows
    }

    /// SHOW INDEX rows (subset MySQL reports; dbDelta matches Key_name,
    /// Non_unique, Seq_in_index, Column_name).
    pub fn show_index_rows(&self) -> Vec<BTreeMap<String, Value>> {
        let mut rows = Vec::new();
        let mut push_rows = |name: &str, unique: bool, cols: &[(String, Option<u16>)]| {
            for (seq, (col, sub_part)) in cols.iter().enumerate() {
                let mut r = BTreeMap::new();
                r.insert("Table".into(), Value::Text(self.table.clone()));
                r.insert("Non_unique".into(), Value::Int(if unique { 0 } else { 1 }));
                r.insert("Key_name".into(), Value::Text(name.to_string()));
                r.insert("Seq_in_index".into(), Value::Int(seq as i64 + 1));
                r.insert("Column_name".into(), Value::Text(col.clone()));
                r.insert("Collation".into(), Value::Text("A".into()));
                r.insert("Cardinality".into(), Value::Int(0));
                r.insert(
                    "Sub_part".into(),
                    match sub_part {
                        Some(n) => Value::Int(*n as i64),
                        None => Value::Null,
                    },
                );
                r.insert("Packed".into(), Value::Null);
                r.insert("Null".into(), Value::Text(String::new()));
                r.insert("Index_type".into(), Value::Text("BTREE".into()));
                r.insert("Comment".into(), Value::Text(String::new()));
                // MariaDB reports these two on every index row (the last
                // column is Ignored in the MariaDB shape, Is_visible in
                // MySQL 8); dbDelta and Site Health read the full shape.
                r.insert("Index_comment".into(), Value::Text(String::new()));
                r.insert("Ignored".into(), Value::Text("NO".into()));
                rows.push(r);
            }
        };
        if !self.primary_key.is_empty() {
            let cols = self.primary_key.iter().map(|c| (c.clone(), None)).collect::<Vec<_>>();
            push_rows("PRIMARY", true, &cols);
        }
        for idx in &self.indexes {
            push_rows(&idx.name, idx.unique, &idx.columns);
        }
        rows
    }

    /// Reconstructed `CREATE TABLE` statement in the MariaDB
    /// `SHOW CREATE TABLE` shape — the exact text `mariadb-dump` copies into
    /// its dump file, so an exported dump re-imports into real MariaDB/MySQL:
    ///
    /// ```text
    /// CREATE TABLE `t` (
    ///   `id` bigint(20) unsigned NOT NULL AUTO_INCREMENT,
    ///   `name` varchar(191) DEFAULT NULL,
    ///   PRIMARY KEY (`id`),
    ///   KEY `k` (`name`(191))
    /// ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4
    /// ```
    ///
    /// Defaults render MySQL-style (`DEFAULT '0'` — quoted even for numbers;
    /// `DEFAULT CURRENT_TIMESTAMP` unquoted when the DDL carried it;
    /// `DEFAULT NULL` only for nullable columns without a default). `ON UPDATE
    /// CURRENT_TIMESTAMP` is not modelled by the overlay and therefore not
    /// echoed (documented divergence, CMS_EDITION_RU.md §4).
    pub fn show_create_table_ddl(&self) -> String {
        let mut lines: Vec<String> = Vec::new();
        for col in &self.columns {
            let mut l = format!("  `{}` {}", col.field, col.mysql_type);
            if col.not_null {
                l.push_str(" NOT NULL");
            }
            match &col.default {
                Some(d) => {
                    if d.eq_ignore_ascii_case("CURRENT_TIMESTAMP")
                        || d.eq_ignore_ascii_case("CURRENT_TIMESTAMP()")
                        || d.eq_ignore_ascii_case("NOW()")
                    {
                        l.push_str(" DEFAULT CURRENT_TIMESTAMP");
                    } else {
                        l.push_str(&format!(" DEFAULT '{}'", d.replace('\'', "''")));
                    }
                }
                None => {
                    if !col.not_null {
                        l.push_str(" DEFAULT NULL");
                    }
                }
            }
            if col.auto_increment {
                l.push_str(" AUTO_INCREMENT");
            }
            if col.on_update_current_timestamp {
                l.push_str(" ON UPDATE CURRENT_TIMESTAMP");
            }
            lines.push(l);
        }
        for chk in &self.check_constraints {
            lines.push(format!("  CONSTRAINT `{}` CHECK ({})", chk.name, chk.expr));
        }
        if !self.primary_key.is_empty() {
            let cols = self
                .primary_key
                .iter()
                .map(|c| format!("`{}`", c))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("  PRIMARY KEY ({})", cols));
        }
        for idx in &self.indexes {
            let cols = idx
                .columns
                .iter()
                .map(|(c, len)| match len {
                    Some(n) => format!("`{}`({})", c, n),
                    None => format!("`{}`", c),
                })
                .collect::<Vec<_>>()
                .join(", ");
            if idx.unique {
                lines.push(format!("  UNIQUE KEY `{}` ({})", idx.name, cols));
            } else {
                lines.push(format!("  KEY `{}` ({})", idx.name, cols));
            }
        }
        let options = self
            .table_options
            .clone()
            .unwrap_or_else(|| "ENGINE=InnoDB DEFAULT CHARSET=utf8mb4".to_string());
        format!(
            "CREATE TABLE `{}` (\n{}\n) {}",
            self.table,
            lines.join(",\n"),
            options
        )
    }

    /// Normalized engine-dialect DDL: base types, single PK (first column of
    /// a composite), AUTO_INCREMENT kept (engine records the sequence),
    /// lengths/unsigned/defaults/engine-options dropped.
    pub fn normalized_engine_ddl(&self) -> String {
        let mut cols = Vec::new();
        for col in &self.columns {
            let upper = col.mysql_type.to_ascii_uppercase();
            let ty: String = if upper.starts_with("ENUM") || upper.starts_with("SET") {
                // v4.4: pass the raw ENUM/SET value list through — the engine
                // parser captures it into schema.enum_constraints and the
                // write path enforces the allowed values.
                col.mysql_type.clone()
            } else if upper == "JSON" {
                // v4.4: JSON stays JSON through the gate — the engine parser
                // maps it onto TEXT with write-time validation
                // (schema.json_columns).
                col.mysql_type.clone()
            } else {
                match col.engine_type {
                    ColumnType::Int64 => "INT64",
                    ColumnType::Float64 => "FLOAT64",
                    ColumnType::Timestamp => "TIMESTAMP",
                    ColumnType::Text => "TEXT",
                    ColumnType::Dna2Bit => "DNA",
                    ColumnType::ForeignLink { .. } => "INT64",
                }
                .to_string()
            };
            let mut def = format!("{} {}", col.field, ty);
            if col.not_null {
                def.push_str(" NOT NULL");
            }
            if col.auto_increment {
                def.push_str(" AUTO_INCREMENT");
            }
            cols.push(def);
        }
        if let Some(pk) = self.primary_key.first() {
            cols.push(format!("PRIMARY KEY ({})", pk));
        }
        for chk in &self.check_constraints {
            // Named constraints (`CONSTRAINT x CHECK …`) keep their name so
            // errno-3819 messages stay stable across dump round-trips;
            // inline/auto-named CHECKs render bare (the engine auto-names
            // them chk_<table>_<n>).
            let auto_prefix = format!("chk_{}_", self.table);
            if chk.name == format!("chk_{}", self.table)
                || chk.name.starts_with(&auto_prefix)
            {
                cols.push(format!("CHECK ({})", chk.expr));
            } else {
                cols.push(format!("CONSTRAINT {} CHECK ({})", chk.name, chk.expr));
            }
        }
        format!(
            "CREATE TABLE IF NOT EXISTS {} ({})",
            self.table,
            cols.join(", ")
        )
    }
}

/// Consumes a DEFAULT literal: quoted string (with '' doubling) or a bare
/// token. Returns (raw, consumed chars).
fn take_default_literal(rest: &str) -> Result<(String, usize), String> {
    let mut chars = rest.char_indices();
    let (_, first) = chars.next().ok_or_else(|| "DDL: DEFAULT without value".to_string())?;
    if first == '\'' {
        let mut consumed = 1usize;
        let mut out = String::from("'");
        let mut it = rest[1..].char_indices().peekable();
        while let Some((i, c)) = it.next() {
            consumed += c.len_utf8();
            match c {
                '\\' => {
                    if let Some((_, n)) = it.next() {
                        consumed += n.len_utf8();
                        out.push(c);
                        out.push(n);
                    }
                }
                '\'' => {
                    if it.peek() == Some(&(i + 1, '\'')) {
                        it.next();
                        consumed += 1;
                        out.push_str("''");
                    } else {
                        out.push('\'');
                        return Ok((out, consumed));
                    }
                }
                _ => out.push(c),
            }
        }
        Err("DDL: unterminated DEFAULT string".into())
    } else {
        let end = rest
            .find(char::is_whitespace)
            .unwrap_or(rest.len());
        Ok((rest[..end].to_string(), end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WP_OPTIONS_DDL: &str = "CREATE TABLE wp_options (
        option_id bigint(20) unsigned NOT NULL auto_increment,
        option_name varchar(191) NOT NULL default '',
        option_value longtext NOT NULL,
        autoload varchar(20) NOT NULL default 'yes',
        PRIMARY KEY  (option_id),
        UNIQUE KEY option_name (option_name)
    ) ENGINE=InnoDB AUTO_INCREMENT=1 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_520_ci";

    #[test]
    fn parses_wp_options() {
        let m = CmsTableMeta::parse_create_table(WP_OPTIONS_DDL).unwrap();
        assert_eq!(m.table, "wp_options");
        assert_eq!(m.columns.len(), 4);
        assert_eq!(m.primary_key, vec!["option_id"]);
        assert_eq!(m.auto_increment_column.as_deref(), Some("option_id"));

        let oid = &m.columns[0];
        assert_eq!(oid.field, "option_id");
        assert_eq!(oid.mysql_type, "bigint(20) unsigned");
        assert_eq!(oid.engine_type, ColumnType::Int64);
        assert!(oid.auto_increment);

        let oname = &m.columns[1];
        assert_eq!(oname.mysql_type, "varchar(191)");
        assert_eq!(oname.default, Some("".into()));

        let oval = &m.columns[2];
        assert_eq!(oval.mysql_type, "longtext");
        assert_eq!(oval.engine_type, ColumnType::Text);

        // UNIQUE KEY option_name.
        assert_eq!(m.indexes.len(), 1);
        assert!(m.indexes[0].unique);
        assert_eq!(m.indexes[0].columns[0].0, "option_name");
    }

    #[test]
    fn show_full_columns_is_dbdelta_exact() {
        let m = CmsTableMeta::parse_create_table(WP_OPTIONS_DDL).unwrap();
        let rows = m.show_full_columns_rows();
        let field = |i: usize, k: &str| -> String {
            rows[i].get(k).map(|v| v.to_string()).unwrap_or_default()
        };
        // option_id.
        assert_eq!(field(0, "Field"), "option_id");
        assert_eq!(field(0, "Type"), "bigint(20) unsigned"); // raw DDL text!
        assert_eq!(field(0, "Null"), "NO");
        assert_eq!(field(0, "Key"), "PRI");
        assert!(rows[0].get("Default").unwrap().is_null());
        assert_eq!(field(0, "Extra"), "auto_increment");
        // option_name.
        assert_eq!(field(1, "Type"), "varchar(191)");
        assert_eq!(field(1, "Key"), "UNI");
        assert_eq!(field(1, "Default"), ""); // default '' — empty string, not NULL
        assert_eq!(field(1, "Extra"), "");
    }

    #[test]
    fn show_index_rows_match_mysql_shape() {
        let m = CmsTableMeta::parse_create_table(WP_OPTIONS_DDL).unwrap();
        let rows = m.show_index_rows();
        let get = |i: usize, k: &str| rows[i].get(k).map(|v| v.to_string()).unwrap_or_default();
        // Row 0: PRIMARY (option_id); row 1: option_name unique.
        assert_eq!(get(0, "Key_name"), "PRIMARY");
        assert_eq!(get(0, "Seq_in_index"), "1");
        assert_eq!(get(0, "Column_name"), "option_id");
        assert_eq!(get(0, "Non_unique"), "0");
        assert_eq!(get(1, "Key_name"), "option_name");
        assert_eq!(get(1, "Non_unique"), "0");
        assert_eq!(get(1, "Index_type"), "BTREE");
    }

    #[test]
    fn composite_primary_key_wide_table() {
        let ddl = "CREATE TABLE wp_term_relationships (
            object_id bigint(20) unsigned NOT NULL default 0,
            term_taxonomy_id bigint(20) unsigned NOT NULL default 0,
            term_order int(11) NOT NULL default 0,
            PRIMARY KEY  (object_id, term_taxonomy_id),
            KEY term_taxonomy_id (term_taxonomy_id)
        ) ENGINE=InnoDB";
        let m = CmsTableMeta::parse_create_table(ddl).unwrap();
        assert_eq!(m.primary_key, vec!["object_id", "term_taxonomy_id"]);
        // Engine keys on the first column (documented deviation).
        assert!(m.normalized_engine_ddl().contains("PRIMARY KEY (object_id)"));
        // SHOW INDEX keeps the composite truth: PRIMARY seq 1..2.
        let rows = m.show_index_rows();
        assert_eq!(rows[0].get("Key_name").unwrap(), &Value::Text("PRIMARY".into()));
        assert_eq!(rows[0].get("Seq_in_index").unwrap(), &Value::Int(1));
        assert_eq!(rows[1].get("Key_name").unwrap(), &Value::Text("PRIMARY".into()));
        assert_eq!(rows[1].get("Seq_in_index").unwrap(), &Value::Int(2));
        assert_eq!(rows[1].get("Column_name").unwrap(), &Value::Text("term_taxonomy_id".into()));
        // Both PK columns report Key=PRI.
        let cols = m.show_full_columns_rows();
        assert_eq!(cols[0].get("Key").unwrap(), &Value::Text("PRI".into()));
        assert_eq!(cols[1].get("Key").unwrap(), &Value::Text("PRI".into()));
    }

    #[test]
    fn defaults_with_quotes_and_parens() {
        let ddl = "CREATE TABLE t (
            id bigint(20) unsigned NOT NULL auto_increment,
            a varchar(50) NOT NULL default 'it''s (ok)',
            b decimal(10,2) NOT NULL default 0.00,
            c datetime NOT NULL default '0000-00-00 00:00:00',
            PRIMARY KEY  (id)
        )";
        let m = CmsTableMeta::parse_create_table(ddl).unwrap();
        assert_eq!(m.columns[1].default.as_deref(), Some("it's (ok)"));
        assert_eq!(m.columns[2].mysql_type, "decimal(10,2)");
        assert_eq!(m.columns[2].engine_type, ColumnType::Float64);
        assert_eq!(m.columns[3].engine_type, ColumnType::Timestamp);
        assert_eq!(m.columns[3].default.as_deref(), Some("0000-00-00 00:00:00"));
    }

    #[test]
    fn decimal_scale_of_decl() {
        assert_eq!(super::decimal_scale("decimal(10,2)"), Some(2));
        assert_eq!(super::decimal_scale("numeric(12,4) unsigned"), Some(4));
        assert_eq!(super::decimal_scale("DECIMAL(26,8)"), Some(8));
        assert_eq!(super::decimal_scale("decimal(10)"), Some(0));
        assert_eq!(super::decimal_scale("decimal"), Some(0));
        assert_eq!(super::decimal_scale("varchar(191)"), None);
        assert_eq!(super::decimal_scale("bigint(20) unsigned"), None);
        assert_eq!(super::decimal_scale("double"), None);
    }

    #[test]
    fn inline_primary_key_column_constraint() {
        // MySQL-standard inline PK: row locks and PointGet resolve through
        // the overlay PK, so the single-column form must register too.
        let ddl = "CREATE TABLE wp_inventory (
            sku varchar(20) NOT NULL PRIMARY KEY,
            qty int(11) NOT NULL,
            updated datetime DEFAULT NULL
        ) ENGINE=InnoDB";
        let m = CmsTableMeta::parse_create_table(ddl).unwrap();
        assert_eq!(m.primary_key, vec!["sku"]);
        let cols = m.show_full_columns_rows();
        let sku = cols.iter().find(|r| r.get("Field").and_then(|v| match v {
            Value::Text(s) | Value::Dna(s) => Some(s.as_str()),
            _ => None,
        }) == Some("sku")).expect("sku column");
        assert_eq!(sku.get("Key"), Some(&Value::Text("PRI".into())));
        // Table-level PK still wins when both forms appear.
        let ddl2 = "CREATE TABLE t (id bigint(20) unsigned NOT NULL AUTO_INCREMENT PRIMARY KEY, name varchar(50), PRIMARY KEY (id))";
        let m2 = CmsTableMeta::parse_create_table(ddl2).unwrap();
        assert_eq!(m2.primary_key, vec!["id"]);
    }

    #[test]
    fn normalized_engine_ddl_shape() {
        let m = CmsTableMeta::parse_create_table(WP_OPTIONS_DDL).unwrap();
        let ddl = m.normalized_engine_ddl();
        assert!(ddl.starts_with("CREATE TABLE IF NOT EXISTS wp_options ("));
        assert!(ddl.contains("option_id INT64 NOT NULL AUTO_INCREMENT"));
        assert!(ddl.contains("option_name TEXT NOT NULL"));
        assert!(ddl.contains("PRIMARY KEY (option_id)"));
        assert!(!ddl.contains("ENGINE="));
    }
}
