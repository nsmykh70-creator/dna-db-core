// SPDX-License-Identifier: AGPL-3.0-only
//! Secondary-index planning: extract indexable predicates (`=`, `IN`,
//! ranges) from WHERE, plan access per indexed column, encode keys.

use super::*;
use crate::expr::{ArithOp, CmpOp, Expr};
use crate::relational::{encode_index_value, ColumnType, Value};

/// Access descriptor for one indexed column, extracted from WHERE.
pub(super) enum IndexAccess {
    /// `col = v` or `col IN (...)`: exact value set.
    Eq(Vec<Value>),
    /// Range with inclusive/exclusive bounds: `col > a AND col <= b`.
    Range {
        lo: Option<(Value, bool)>,
        hi: Option<(Value, bool)>,
    },
}

impl IndexAccess {
    /// CMS edition: coerce lookup literals to the column's declared type
    /// before key encoding. Writes already store with the column type
    /// (Value::coerce_for_column); the same conversion must apply on the
    /// read side, or `WHERE order_id = '15'` encodes a Text key against
    /// Int-written entries (and vice versa) and IndexScan finds nothing.
    #[cfg(feature = "cms")]
    pub(super) fn coerce_values(&mut self, ct: &ColumnType) {
        match self {
            IndexAccess::Eq(values) => {
                for v in values.iter_mut() {
                    *v = Value::coerce_for_column(ct, v.clone());
                }
            }
            IndexAccess::Range { lo, hi } => {
                for bound in [lo, hi].into_iter().flatten() {
                    bound.0 = Value::coerce_for_column(ct, bound.0.clone());
                }
            }
        }
    }
}

impl std::fmt::Display for IndexAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IndexAccess::Eq(values) => write!(
                f,
                "IN ({})",
                values
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            IndexAccess::Range { lo, hi } => {
                let mut parts = Vec::new();
                if let Some((v, incl)) = lo {
                    parts.push(format!("{}{}", if *incl { ">=" } else { ">" }, v));
                }
                if let Some((v, incl)) = hi {
                    parts.push(format!("{}{}", if *incl { "<=" } else { "<" }, v));
                }
                if parts.is_empty() {
                    write!(f, "full index scan")
                } else {
                    write!(f, "{}", parts.join(" AND "))
                }
            }
        }
    }
}

/// Key prefix of one column's index entries.
pub(super) fn index_prefix(table: &str, column: &str) -> Vec<u8> {
    format!("__idx:{}:{}:", table, column).into_bytes()
}

/// Key prefix of every index entry of a whole table.
pub(super) fn index_table_prefix(table: &str) -> Vec<u8> {
    format!("__idx:{}:", table).into_bytes()
}

/// Order-preserving, self-delimiting encoding of an index value part:
/// internal 0x00 bytes are escaped as 0x00 0xFF, the part ends with 0x00 0x00.
pub(super) fn escape_index_part(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 2);
    for &b in bytes {
        out.push(b);
        if b == 0 {
            out.push(0xFF);
        }
    }
    out.extend_from_slice(&[0, 0]);
    out
}

/// Smallest byte string strictly greater than every string starting with
/// `prefix` (used as an exclusive range end).
pub(super) fn next_prefix(prefix: &[u8]) -> Vec<u8> {
    let mut out = prefix.to_vec();
    while let Some(last) = out.last_mut() {
        if *last == 0xFF {
            out.pop();
        } else {
            *last += 1;
            return out;
        }
    }
    vec![0xFF] // degenerate: all-0xFF prefix
}

/// Extract an index-backed access from the WHERE conjunction tree.
/// Returns the first indexed column usable as a candidate filter; the full
/// WHERE is re-applied later, so this only needs to be conservative.
pub(super) fn index_access_for(
    schema: &crate::relational::ChromosomeTable,
    expr: &Expr,
) -> Option<(String, IndexAccess)> {
    // Flatten the AND tree into conjuncts.
    let mut conjuncts = Vec::new();
    fn flatten<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
        match e {
            Expr::And(a, b) => {
                flatten(a, out);
                flatten(b, out);
            }
            other => out.push(other),
        }
    }
    flatten(expr, &mut conjuncts);

    // Pass 1: equality / IN-list on an indexed column.
    for c in &conjuncts {
        match c {
            Expr::Cmp {
                op: CmpOp::Eq,
                left,
                right,
            } => {
                if let (Some(col), Some(v)) = (as_column(left), as_literal(right)) {
                    if schema.secondary_index_on(&col).is_some() && !v.is_null() {
                        return Some((col, IndexAccess::Eq(vec![v])));
                    }
                }
                if let (Some(v), Some(col)) = (as_literal(left), as_column(right)) {
                    if schema.secondary_index_on(&col).is_some() && !v.is_null() {
                        return Some((col, IndexAccess::Eq(vec![v])));
                    }
                }
            }
            Expr::InList { column, values, negated } => {
                if !negated
                    && schema.secondary_index_on(column).is_some()
                    && !values.is_empty()
                    && values.iter().all(|v| !v.is_null())
                {
                    return Some((column.clone(), IndexAccess::Eq(values.clone())));
                }
            }
            _ => {}
        }
    }

    // Pass 2: range bounds on an indexed column (tightest wins per side).
    let mut best: Option<(String, Option<(Value, bool)>, Option<(Value, bool)>)> = None;
    for c in &conjuncts {
        let Expr::Cmp { op, left, right } = c else {
            continue;
        };
        let (col, value, col_on_left) = match (as_column(left), as_literal(right)) {
            (Some(col), Some(v)) => (col, v, true),
            _ => match (as_literal(left), as_column(right)) {
                (Some(v), Some(col)) => (col, v, false),
                _ => continue,
            },
        };
        if schema.secondary_index_on(&col).is_none() || value.is_null() {
            continue;
        }
        // Normalise so the column is on the left (flip operator).
        let (op, col_on_left) = if col_on_left {
            (*op, true)
        } else {
            (
                match op {
                    CmpOp::Lt => CmpOp::Gt,
                    CmpOp::Le => CmpOp::Ge,
                    CmpOp::Gt => CmpOp::Lt,
                    CmpOp::Ge => CmpOp::Le,
                    other => *other,
                },
                true,
            )
        };
        let _ = col_on_left;
        let bound = match op {
            CmpOp::Gt => Some((value.clone(), false)),
            CmpOp::Ge => Some((value.clone(), true)),
            CmpOp::Lt => Some((value.clone(), false)),
            CmpOp::Le => Some((value.clone(), true)),
            _ => None,
        };
        let Some(bound) = bound else { continue };
        let entry = best.get_or_insert_with(|| (col.clone(), None, None));
        if entry.0 != col {
            continue; // one indexed column per scan; others stay as filters
        }
        let is_lower = matches!(op, CmpOp::Gt | CmpOp::Ge);
        if is_lower {
            let replace = match &entry.1 {
                None => true,
                Some((cur, cur_incl)) => {
                    bound.0.compare(cur) == std::cmp::Ordering::Greater
                        || (bound.0.compare(cur) == std::cmp::Ordering::Equal
                            && !bound.1
                            && *cur_incl)
                }
            };
            if replace {
                entry.1 = Some(bound);
            }
        } else {
            let replace = match &entry.2 {
                None => true,
                Some((cur, cur_incl)) => {
                    bound.0.compare(cur) == std::cmp::Ordering::Less
                        || (bound.0.compare(cur) == std::cmp::Ordering::Equal
                            && !bound.1
                            && *cur_incl)
                }
            };
            if replace {
                entry.2 = Some(bound);
            }
        }
    }
    best.map(|(col, lo, hi)| (col, IndexAccess::Range { lo, hi }))
}

pub(super) fn as_column(e: &Expr) -> Option<String> {
    match e {
        Expr::Column(c) => Some(c.clone()),
        _ => None,
    }
}

pub(super) fn as_literal(e: &Expr) -> Option<Value> {
    match e {
        Expr::Literal(v) => Some(v.clone()),
        _ => None,
    }
}

/// Aggregate items referenced by the projection or HAVING, as
/// (canonical name, output name, function, argument column) — deduplicated
/// by canonical name.
pub(super) fn collect_agg_items(
    projection: &[SelectItem],
    having: Option<&Expr>,
) -> Vec<(String, String, AggFunc, Option<String>)> {
    let mut items: Vec<(String, String, AggFunc, Option<String>)> = Vec::new();
    let mut push = |name: String, out: String, func: AggFunc, arg: Option<String>| {
        if !items.iter().any(|(n, _, _, _)| *n == name) {
            items.push((name, out, func, arg));
        }
    };
    for item in projection {
        match item {
            SelectItem::Agg {
                func,
                arg,
                rendered,
                canonical,
            } => push(canonical.clone(), rendered.clone(), *func, arg.clone()),
            // Expression aggregates (SUM(expr) / AVG(expr)): the argument is
            // materialised per row under `arg_name` BEFORE aggregation, so
            // the accumulator reads that column. Missing this arm left
            // `SELECT SUM(a+b) FROM t` un-aggregated (one empty row per
            // input row).
            SelectItem::AggOverExpr {
                func,
                arg_name,
                rendered,
                canonical,
                ..
            } => push(canonical.clone(), rendered.clone(), *func, Some(arg_name.clone())),
            _ => {}
        }
    }
    // Aggregates appearing only inside HAVING still need computing (they
    // stay internal: output name = canonical, stripped after filtering if
    // not projected).
    if let Some(h) = having {
        let mut cols = Vec::new();
        h.collect_columns(&mut cols);
        for c in cols {
            if let Some((func, arg)) = parse_rendered_agg(&c) {
                push(c.clone(), c, func, arg);
            }
        }
    }
    items
}

/// Inverse of `render_agg`: "COUNT(*)" -> (Count, None).
pub(super) fn parse_rendered_agg(name: &str) -> Option<(AggFunc, Option<String>)> {
    let (func, rest) = name.split_once('(')?;
    let arg = rest.strip_suffix(')')?;
    let func = AggFunc::from_name(func).ok()?;
    let arg = if arg == "*" || arg.is_empty() {
        None
    } else {
        // COUNT(DISTINCT col): HAVING/ORDER BY references render the
        // canonical form; the aggregation itself runs on the bare column.
        Some(arg.strip_prefix("DISTINCT ").unwrap_or(arg).to_string())
    };
    Some((func, arg))
}

pub(super) fn mk_row(fields: &[(&str, Value)]) -> BTreeMap<String, Value> {
    fields
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

/// v4.2: value conversion for `ALTER TABLE ... MODIFY/CHANGE COLUMN`.
/// Rules (documented in SQL_MANUAL §2.3):
///   * NULL converts to NULL under every target type;
///   * →INT: FLOAT rounds half away from zero (MySQL semantics), TEXT must
///     parse as i64 (otherwise the whole statement aborts), DNA never;
///   * →FLOAT: INT widens, TEXT must parse as f64, DNA never;
///   * →TEXT: every value renders through its Display form (DNA keeps the
///     nucleotide chain);
///   * →DNA: TEXT must be non-empty pure ACGT (same rule as INSERT
///     literals, `typed_string_literal`), DNA passes through;
///   * →TIMESTAMP: values pass through unchanged (the engine never
///     re-renders timestamps).
fn convert_value(v: &Value, to: &ColumnType) -> Result<Value, String> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    match to {
        ColumnType::Int64 => match v {
            Value::Int(i) => Ok(Value::Int(*i)),
            Value::Float(f) => Ok(Value::Int(f.round() as i64)),
            Value::Text(s) => s.trim().parse::<i64>().map(Value::Int).map_err(|_| {
                format!(
                    "cannot convert '{}' to INT: not an integer",
                    s
                )
            }),
            Value::Dna(s) => Err(format!("cannot convert DNA '{}' to INT", s)),
            Value::Null => unreachable!("handled above"),
        },
        ColumnType::Float64 => match v {
            Value::Int(i) => Ok(Value::Float(*i as f64)),
            Value::Float(f) => Ok(Value::Float(*f)),
            Value::Text(s) => s.trim().parse::<f64>().map(Value::Float).map_err(|_| {
                format!("cannot convert '{}' to FLOAT: not a number", s)
            }),
            Value::Dna(s) => Err(format!("cannot convert DNA '{}' to FLOAT", s)),
            Value::Null => unreachable!("handled above"),
        },
        ColumnType::Text => Ok(Value::Text(match v {
            Value::Int(i) => i.to_string(),
            Value::Float(f) => f.to_string(),
            Value::Text(s) => s.clone(),
            Value::Dna(s) => s.clone(),
            Value::Null => unreachable!("handled above"),
        })),
        ColumnType::Dna2Bit => match v {
            Value::Dna(s) => Ok(Value::Dna(s.clone())),
            Value::Text(s) => match typed_string_literal(s) {
                Value::Dna(d) => Ok(Value::Dna(d)),
                _ => Err(format!(
                    "cannot convert '{}' to DNA: expected non-empty ACGT sequence",
                    s
                )),
            },
            other => Err(format!(
                "cannot convert '{}' to DNA: expected non-empty ACGT sequence",
                other
            )),
        },
        ColumnType::Timestamp => Ok(v.clone()),
        ColumnType::ForeignLink { .. } => {
            Err("cannot ALTER a column into a foreign-key type".into())
        }
    }
}

/// Literal typing rule shared by INSERT values and WHERE operands:
/// non-empty pure-ACGT strings become `Value::Dna` (uppercased), everything
/// else stays `Value::Text`.
pub(super) fn row_maps_equal(
    a: &BTreeMap<String, Value>,
    b: &BTreeMap<String, Value>,
) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().all(|(k, v)| {
        b.get(k)
            .map(|w| v.compare(w) == std::cmp::Ordering::Equal)
            .unwrap_or(false)
    })
}

pub(super) fn typed_string_literal(s: &str) -> Value {
    let pure_acgt = !s.is_empty()
        && s.chars()
            .all(|c| matches!(c, 'A' | 'C' | 'G' | 'T' | 'a' | 'c' | 'g' | 't'));
    if !pure_acgt {
        return Value::Text(s.to_string());
    }
    // CMS edition (branch cms-edition): only literals that are ALREADY
    // uppercase ACGT keep DNA typing. WordPress content is full of
    // lowercase pure-ACGT words ('cat', 'tag', 'gattaca') that the
    // uppercase-normalising sniff would corrupt into pseudo-DNA.
    #[cfg(feature = "cms")]
    if s.chars().all(|c| c.is_ascii_uppercase()) {
        return Value::Dna(s.to_string());
    }
    #[cfg(feature = "cms")]
    return Value::Text(s.to_string());
    #[cfg(not(feature = "cms"))]
    return Value::Dna(s.to_uppercase());
}

/// Canonical output name of an aggregate call: `COUNT(*)`, `SUM(balance)`.
pub(super) fn render_agg(func: &str, arg: Option<&str>) -> String {
    format!("{}({})", func.to_ascii_uppercase(), arg.unwrap_or("*"))
}

/// Like render_agg, but emits the MySQL DISTINCT form `COUNT(DISTINCT col)`.
pub(super) fn render_agg_distinct(func: &str, arg: Option<&str>, distinct: bool) -> String {
    if distinct {
        format!(
            "{}(DISTINCT {})",
            func.to_ascii_uppercase(),
            arg.unwrap_or("*")
        )
    } else {
        render_agg(func, arg)
    }
}

/// SQL rendering of a parsed expression (string literals re-quoted) — used
/// to serialise IN-subqueries for re-execution.
pub(super) fn expr_to_sql(e: &Expr) -> String {
    fn quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "''"))
    }
    // Arithmetic precedence: Add/Sub bind looser than Mul/Div. A child
    // arithmetic node whose precedence is <= the parent's must be
    // parenthesised, otherwise `a * (b + c)` rendered as `a * b + c`
    // re-parses (and re-executes) to a DIFFERENT result — the silently
    // wrong subquery results this renderer used to produce.
    fn arith_prec(op: &ArithOp) -> u8 {
        match op {
            ArithOp::Add | ArithOp::Sub => 1,
            ArithOp::Mul | ArithOp::Div => 2,
        }
    }
    fn render_arith(op: &ArithOp, left: &Expr, right: &Expr) -> String {
        let prec = arith_prec(op);
        let side = |e: &Expr| match e {
            Expr::Arith { op: child, .. } if arith_prec(child) <= prec => {
                format!("({})", expr_to_sql(e))
            }
            other => expr_to_sql(other),
        };
        format!("{} {} {}", side(left), op.as_str(), side(right))
    }
    match e {
        Expr::Like { operand, pattern, negated } => format!(
            "{} {}LIKE '{}'",
            expr_to_sql(operand),
            if *negated { "NOT " } else { "" },
            pattern
        ),
        Expr::Fn { name, args } => format!(
            "{}({})",
            name,
            args.iter()
                .map(|a| expr_to_sql(a))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Expr::Literal(Value::Text(s)) | Expr::Literal(Value::Dna(s)) => quote(s),
        Expr::Literal(v) => v.to_string(),
        Expr::Column(c) => c.clone(),
        Expr::Not(inner) => format!("NOT {}", expr_to_sql(inner)),
        Expr::And(a, b) => format!("({} AND {})", expr_to_sql(a), expr_to_sql(b)),
        Expr::Or(a, b) => format!("({} OR {})", expr_to_sql(a), expr_to_sql(b)),
        Expr::IsNull(inner) => format!("{} IS NULL", expr_to_sql(inner)),
        Expr::IsNotNull(inner) => format!("{} IS NOT NULL", expr_to_sql(inner)),
        Expr::Arith { op, left, right } => render_arith(op, left, right),
        Expr::Cmp { op, left, right } => {
            format!(
                "{} {} {}",
                expr_to_sql(left),
                op.as_str(),
                expr_to_sql(right)
            )
        }
        Expr::Cast { inner, ty } => {
            format!("CAST({} AS {})", expr_to_sql(inner), ty.as_str())
        }
        Expr::InList { column, values, negated } => format!(
            "{}{} IN ({})",
            if *negated { "NOT " } else { "" },
            column,
            values
                .iter()
                .map(|v| match v {
                    Value::Text(s) | Value::Dna(s) => quote(s),
                    other => other.to_string(),
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Expr::InSubquery { column, query } => format!("{} IN ({})", column, query),
        Expr::ScalarSubquery { stmt } => format!("({})", render_select_sql(stmt)),
        Expr::Exists { stmt, negated } => format!(
            "{}EXISTS ({})",
            if *negated { "NOT " } else { "" },
            render_select_sql(stmt)
        ),
    }
}

/// Render a parsed SELECT back to SQL text (for IN-subquery materialisation).
pub(super) fn render_select_sql(stmt: &Stmt) -> String {
    let Stmt::Select {
        projection,
        from,
        from_alias: _,
        joins,
        where_clause,
        group_by,
        grouping,
        having,
        order_by,
        limit,
        offset,
    } = stmt
    else {
        return "<non-select>".into();
    };
    let proj = if projection.is_empty() || projection.iter().any(|p| matches!(p, SelectItem::Star))
    {
        "*".to_string()
    } else {
        projection
            .iter()
            .filter_map(|item| match item {
                SelectItem::Star => Some("*".to_string()),
                SelectItem::AliasStar(qual) => Some(format!("{}.*", qual)),
                SelectItem::Column { source, alias } => match alias {
                    Some(a) if a != source => Some(format!("{} AS {}", source, a)),
                    _ => Some(source.clone()),
                },
                SelectItem::Computed { expr, rendered } => {
                    let base = expr_to_sql(expr);
                    if *rendered == expr.describe() {
                        Some(base)
                    } else {
                        Some(format!("{} AS {}", base, rendered))
                    }
                }
                SelectItem::Agg { canonical, .. } => Some(canonical.clone()),
                SelectItem::AggOverExpr { canonical, .. } => Some(canonical.clone()),
                SelectItem::ScalarSub { canonical, .. } => Some(canonical.clone()),
                SelectItem::Window { canonical, .. } => Some(canonical.clone()),
                // CMS edition: sort keys are not part of the SQL text.
                SelectItem::OrderKeyOnly { .. } => None,
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut out = format!("SELECT {} FROM {}", proj, from);
    for j in joins {
        out.push_str(&format!(
            " {} JOIN {} ON {} = {}",
            match j.join_type {
                JoinType::Inner => "INNER",
                JoinType::Left => "LEFT",
                JoinType::Right => "RIGHT",
                JoinType::Full => "FULL",
            },
            j.table,
            j.left_col,
            j.right_col
        ));
    }
    if let Some(w) = where_clause {
        out.push_str(&format!(" WHERE {}", expr_to_sql(w)));
    }
    if !group_by.is_empty() {
        // v4.2: re-render the grouping-set form faithfully (rollup chain →
        // WITH ROLLUP; full power set → CUBE; otherwise the ROLLUP spelling).
        if grouping.len() > 1 {
            let is_rollup = grouping.len() == group_by.len() + 1
                && grouping
                    .iter()
                    .enumerate()
                    .all(|(k, set)| *set == group_by[..group_by.len() - k]);
            let is_cube = grouping.len() == 1usize << group_by.len();
            if is_cube {
                out.push_str(&format!(" GROUP BY CUBE ({})", group_by.join(", ")));
            } else if is_rollup {
                out.push_str(&format!(" GROUP BY {} WITH ROLLUP", group_by.join(", ")));
            } else {
                out.push_str(&format!(" GROUP BY ROLLUP ({})", group_by.join(", ")));
            }
        } else {
            out.push_str(&format!(" GROUP BY {}", group_by.join(", ")));
        }
    }
    if let Some(h) = having {
        out.push_str(&format!(" HAVING {}", expr_to_sql(h)));
    }
    for (key, asc) in order_by {
        out.push_str(&format!(
            " ORDER BY {} {}",
            key,
            if *asc { "ASC" } else { "DESC" }
        ));
    }
    if let Some(n) = limit {
        out.push_str(&format!(" LIMIT {}", n));
    }
    if *offset > 0 {
        out.push_str(&format!(" OFFSET {}", offset));
    }
    out
}

/// Join-key encoding with SQL comparison semantics:
///  * NULL never matches anything, not even another NULL (three-valued
///    logic) — previously NULL keys were hashed together and joined;
///  * Int and Float compare numerically, so Int(5) and Float(5.0) must
///    land in the same bucket (the raw index encoding is per-type, which
///    silently dropped cross-type matches).
pub(super) fn join_key(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Null => None,
        Value::Float(f)
            if f.is_finite() && f.fract() == 0.0 && *f >= i64::MIN as f64 && *f < i64::MAX as f64 =>
        {
            Some(crate::relational::encode_index_value(&Value::Int(*f as i64)))
        }
        other => Some(crate::relational::encode_index_value(other)),
    }
}

/// Inner hash join on equi-condition left_col = right_col.
/// Column collisions: right-side columns are prefixed '<table>.'.
pub(super) fn hash_join(
    left: &[BTreeMap<String, Value>],
    right: &[BTreeMap<String, Value>],
    left_col: &str,
    right_col: &str,
) -> Vec<BTreeMap<String, Value>> {
    use std::collections::HashMap;
    let mut index: HashMap<Vec<u8>, Vec<&BTreeMap<String, Value>>> = HashMap::new();
    for r in right {
        if let Some(v) = r.get(right_col) {
            if let Some(key) = join_key(v) {
                index.entry(key).or_default().push(r);
            }
        }
    }
    let mut out = Vec::new();
    for l in left {
        if let Some(v) = l.get(left_col) {
            if let Some(key) = join_key(v) {
                if let Some(matches) = index.get(&key) {
                    for r in matches {
                        let mut merged = l.clone();
                        for (k, val) in r.iter() {
                            let name = if merged.contains_key(k) {
                                format!("joined_{}", k)
                            } else {
                                k.clone()
                            };
                            merged.insert(name, val.clone());
                        }
                        out.push(merged);
                    }
                }
            }
        }
    }
    out
}

/// CMS edition (branch `cms-edition`): pure cross join — the executor form
/// of `INNER JOIN … ON 1=1`, which the compat gate produces when rewriting
/// MySQL comma-FROM lists (`FROM a, b WHERE …`). Same merge rules as the
/// equi-joins: right-side colliding columns get the `joined_` prefix.
pub(super) fn cross_join(
    left: &[BTreeMap<String, Value>],
    right: &[BTreeMap<String, Value>],
) -> Vec<BTreeMap<String, Value>> {
    let mut out = Vec::with_capacity(left.len() * right.len());
    for l in left {
        for r in right {
            let mut merged = l.clone();
            for (k, val) in r.iter() {
                let name = if merged.contains_key(k) {
                    format!("joined_{}", k)
                } else {
                    k.clone()
                };
                merged.insert(name, val.clone());
            }
            out.push(merged);
        }
    }
    out
}

/// LEFT hash join: unmatched left rows are kept with NULLs for right columns.
pub(super) fn hash_join_left(
    left: &[BTreeMap<String, Value>],
    right: &[BTreeMap<String, Value>],
    left_col: &str,
    right_col: &str,
) -> Vec<BTreeMap<String, Value>> {
    let mut out = hash_join(left, right, left_col, right_col);
    // find which left rows got no match: recompute matched set
    use std::collections::HashSet;
    let matched_keys: HashSet<Vec<u8>> = out
        .iter()
        .filter_map(|r| r.get(left_col))
        .filter_map(join_key)
        .collect();
    let right_cols: Vec<String> = right
        .first()
        .map(|r| r.keys().cloned().collect())
        .unwrap_or_default();
    for l in left {
        let key = l.get(left_col).and_then(join_key);
        let matched = key
            .as_ref()
            .map(|k| matched_keys.contains(k))
            .unwrap_or(false);
        if !matched {
            let mut row = l.clone();
            for c in &right_cols {
                if !row.contains_key(c) {
                    row.insert(c.clone(), Value::Null);
                }
            }
            out.push(row);
        }
    }
    out
}

/// Merge one left and one right row (single-namespace model): colliding
/// right-side columns get the `joined_` prefix, same as `hash_join`.
fn merge_join_rows(
    l: &BTreeMap<String, Value>,
    r: &BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    let mut merged = l.clone();
    for (k, val) in r.iter() {
        let name = if merged.contains_key(k) {
            format!("joined_{}", k)
        } else {
            k.clone()
        };
        merged.insert(name, val.clone());
    }
    merged
}

/// Guard over the non-equi conjuncts of a compound ON, evaluated on a merged
/// row (NULL/0 → false, matching SQL three-valued ON semantics).
pub(super) type OnGuard<'a> = &'a dyn Fn(&BTreeMap<String, Value>) -> Result<bool, String>;

/// CMS edition: LEFT/RIGHT hash join whose compound-ON conjuncts
/// (`ON e = uid AND p.langcode = u.langcode AND p.deleted = 0`) are part of
/// the MATCH instead of the WHERE filter. A pair counts as matched only when
/// the equi-pair hits AND the guard holds; a preserved-side row with no
/// passing pair keeps its other-side columns as NULLs. Folding these
/// conjuncts into WHERE used to destroy exactly this padding (Drupal 11
/// entity loads: `LEFT JOIN … ON p.entity_id = u.uid AND p.langcode =
/// u.langcode AND p.deleted = 0` dropped every user without a picture).
pub(super) fn hash_join_left_extras(
    preserved: &[BTreeMap<String, Value>],
    other: &[BTreeMap<String, Value>],
    p_col: &str,
    o_col: &str,
    guard: OnGuard<'_>,
) -> Result<Vec<BTreeMap<String, Value>>, String> {
    use std::collections::HashMap;
    let mut index: HashMap<Vec<u8>, Vec<&BTreeMap<String, Value>>> = HashMap::new();
    for r in other {
        if let Some(v) = r.get(o_col) {
            if let Some(key) = join_key(v) {
                index.entry(key).or_default().push(r);
            }
        }
    }
    let other_cols: Vec<String> = other
        .first()
        .map(|r| r.keys().cloned().collect())
        .unwrap_or_default();
    let mut out = Vec::new();
    for l in preserved {
        let mut matched = false;
        if let Some(v) = l.get(p_col) {
            if let Some(key) = join_key(v) {
                if let Some(cands) = index.get(&key) {
                    for r in cands {
                        let merged = merge_join_rows(l, r);
                        if guard(&merged)? {
                            matched = true;
                            out.push(merged);
                        }
                    }
                }
            }
        }
        if !matched {
            let mut row = l.clone();
            for c in &other_cols {
                if !row.contains_key(c) {
                    row.insert(c.clone(), Value::Null);
                }
            }
            out.push(row);
        }
    }
    Ok(out)
}

/// FULL OUTER JOIN with compound-ON conjuncts in the match: pairs must pass
/// the guard; both unmatched sides keep their rows NULL-padded (same merge
/// rules as `hash_join_full`).
pub(super) fn hash_join_full_extras(
    left_rows: &[BTreeMap<String, Value>],
    right_rows: &[BTreeMap<String, Value>],
    left_col: &str,
    right_col: &str,
    guard: OnGuard<'_>,
) -> Result<Vec<BTreeMap<String, Value>>, String> {
    use std::collections::HashMap;
    let mut index: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
    for (i, r) in right_rows.iter().enumerate() {
        if let Some(k) = join_key(r.get(right_col).unwrap_or(&Value::Null)) {
            index.entry(k).or_default().push(i);
        }
    }
    let right_cols: Vec<String> = right_rows
        .first()
        .map(|r| r.keys().cloned().collect())
        .unwrap_or_default();
    let left_cols: Vec<String> = left_rows
        .first()
        .map(|r| r.keys().cloned().collect())
        .unwrap_or_default();
    let mut matched_right: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for l in left_rows {
        let key = join_key(l.get(left_col).unwrap_or(&Value::Null));
        let matches: &[usize] = key
            .as_ref()
            .and_then(|k| index.get(k))
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        let mut matched = false;
        for &ri in matches {
            let r = &right_rows[ri];
            let mut row = l.clone();
            for (k, v) in r.iter() {
                row.insert(k.clone(), v.clone());
            }
            if guard(&row)? {
                matched = true;
                matched_right.insert(ri);
                out.push(row);
            }
        }
        if !matched {
            let mut row = l.clone();
            for c in &right_cols {
                if !row.contains_key(c) {
                    row.insert(c.clone(), Value::Null);
                }
            }
            out.push(row);
        }
    }
    for (i, r) in right_rows.iter().enumerate() {
        if matched_right.contains(&i) {
            continue;
        }
        let mut row = r.clone();
        for c in &left_cols {
            if !row.contains_key(c) {
                row.insert(c.clone(), Value::Null);
            }
        }
        out.push(row);
    }
    Ok(out)
}

/// v3.6 FULL OUTER JOIN: every matched pair, plus unmatched LEFT rows (right
/// columns NULL) and unmatched RIGHT rows (left columns NULL). NULL keys
/// never match (three-valued logic, same as hash_join/hash_join_left).
pub(super) fn hash_join_full(
    left_rows: &[BTreeMap<String, Value>],
    right_rows: &[BTreeMap<String, Value>],
    left_col: &str,
    right_col: &str,
) -> Vec<BTreeMap<String, Value>> {
    use std::collections::HashMap;
    // key -> indices into right_rows
    let mut index: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
    for (i, r) in right_rows.iter().enumerate() {
        if let Some(k) = join_key(r.get(right_col).unwrap_or(&Value::Null)) {
            index.entry(k).or_default().push(i);
        }
    }
    let right_cols: Vec<String> = right_rows
        .first()
        .map(|r| r.keys().cloned().collect())
        .unwrap_or_default();
    let mut matched_right: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for l in left_rows {
        let key = join_key(l.get(left_col).unwrap_or(&Value::Null));
        let matches: &[usize] = key
            .as_ref()
            .and_then(|k| index.get(k))
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        if matches.is_empty() {
            let mut row = l.clone();
            for c in &right_cols {
                if !row.contains_key(c) {
                    row.insert(c.clone(), Value::Null);
                }
            }
            out.push(row);
            continue;
        }
        for &ri in matches {
            matched_right.insert(ri);
            let r = &right_rows[ri];
            let mut row = l.clone();
            for (k, v) in r.iter() {
                // Same conflict naming as hash_join/hash_join_left: the
                // right side's conflicting columns surface as `joined_<col>`
                // (previously FULL silently overwrote the left values,
                // diverging from the other join kinds).
                let name = if row.contains_key(k) {
                    format!("joined_{}", k)
                } else {
                    k.clone()
                };
                row.insert(name, v.clone());
            }
            out.push(row);
        }
    }
    // Right rows that never matched: keep the right columns, NULL-pad the
    // left side (the single-namespace model unifies both sides — the pad
    // columns come from the LEFT side's column set, mirroring how the left
    // join NULL-pads unmatched left rows from the right column set).
    let left_cols: Vec<String> = left_rows
        .first()
        .map(|r| r.keys().cloned().collect())
        .unwrap_or_default();
    for (i, r) in right_rows.iter().enumerate() {
        if matched_right.contains(&i) {
            continue;
        }
        let mut row = r.clone();
        for c in &left_cols {
            row.entry(c.clone()).or_insert(Value::Null);
        }
        out.push(row);
    }
    out
}

/// Does this expression contain SQL subquery nodes (InSubquery that may be
/// correlated, ScalarSubquery, Exists)? Used to switch the WHERE filter to
/// the per-row resolution path.
pub(super) fn expr_has_subquery(e: &Expr) -> bool {
    match e {
        Expr::ScalarSubquery { .. } | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
        Expr::Not(inner) | Expr::IsNull(inner) | Expr::IsNotNull(inner) => {
            expr_has_subquery(inner)
        }
        Expr::And(a, b) | Expr::Or(a, b) => expr_has_subquery(a) || expr_has_subquery(b),
        Expr::Cmp { left, right, .. } | Expr::Arith { left, right, .. } => {
            expr_has_subquery(left) || expr_has_subquery(right)
        }
        Expr::Like { operand, .. } => expr_has_subquery(operand),
        Expr::Cast { inner, .. } => expr_has_subquery(inner),
        Expr::Fn { args, .. } => args.iter().any(expr_has_subquery),
        Expr::Literal(_) | Expr::Column(_) | Expr::InList { .. } => false,
    }
}

/// Canonical rendering of a window function expression.
pub(super) fn render_window(
    func: &WindowFunc,
    partition: &[String],
    order: &[(String, bool)],
    frame: Option<WindowFrame>,
) -> String {
    let mut s = format!("{} OVER (", func.render_name());
    if !partition.is_empty() {
        s.push_str(&format!("PARTITION BY {} ", partition.join(", ")));
    }
    if !order.is_empty() {
        s.push_str(&format!(
            "ORDER BY {}",
            order
                .iter()
                .map(|(c, asc)| format!("{} {}", c, if *asc { "ASC" } else { "DESC" }))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if let Some(f) = frame {
        if !s.ends_with('(') {
            s.push(' ');
        }
        s.push_str(&render_frame(f));
    }
    s.push(')');
    s
}

/// Canonical rendering of a frame (`ROWS BETWEEN 1 PRECEDING AND CURRENT ROW`).
fn render_frame(f: WindowFrame) -> String {
    let bound = |b: FrameBound| match b {
        FrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".to_string(),
        FrameBound::Preceding(n) => format!("{} PRECEDING", n),
        FrameBound::CurrentRow => "CURRENT ROW".to_string(),
        FrameBound::Following(n) => format!("{} FOLLOWING", n),
        FrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".to_string(),
    };
    format!("ROWS BETWEEN {} AND {}", bound(f.start), bound(f.end))
}

/// v4.2: grouping sets of `ROLLUP (a, b, c)` — full list, then every
/// prefix, ending with the grand-total (empty) set.
pub(super) fn rollup_sets(cols: &[String]) -> Vec<Vec<String>> {
    (0..=cols.len())
        .rev()
        .map(|k| cols[..k].to_vec())
        .collect()
}

/// v4.2: grouping sets of `CUBE (a, b, ...)` — every subset of the column
/// list (2^n sets), from the full set down to the grand-total. Capped at
/// 12 columns (4096 sets) to keep the explosion honest.
pub(super) fn cube_sets(cols: &[String]) -> Result<Vec<Vec<String>>, String> {
    if cols.len() > 12 {
        return Err(format!(
            "SQL: CUBE over {} columns is not supported (limit 12)",
            cols.len()
        ));
    }
    let n = cols.len();
    let mut sets = Vec::with_capacity(1 << n);
    for mask in (0u32..(1 << n) as u32).rev() {
        sets.push(
            (0..n)
                .filter(|i| mask & (1 << i) != 0)
                .map(|i| cols[i].clone())
                .collect(),
        );
    }
    Ok(sets)
}

/// Render any SELECT-shaped statement back to SQL text (subquery execution).
pub(crate) fn render_stmt_sql(stmt: &Stmt) -> String {
    render_select_sql(stmt)
}

/// Compute a window function over `rows` in place, inserting the result
/// under `canonical`. Rows are grouped by the partition key (encoded
/// values), sorted by the window ORDER BY inside each partition, then
/// evaluated: ROW_NUMBER = position, RANK = position of first peer,
/// DENSE_RANK = consecutive peer groups. v4.2 adds aggregate window
/// functions: the value of `SUM/COUNT/AVG/MIN/MAX OVER (...)` is the
/// aggregate over the frame of the current row — explicit ROWS/RANGE
/// bounds when given, otherwise the standard default (whole partition
/// without ORDER BY; RANGE UNBOUNDED PRECEDING..CURRENT ROW with peers
/// included when ORDER BY is present).
pub(super) fn compute_window(
    rows: &mut [BTreeMap<String, Value>],
    func: &WindowFunc,
    partition: &[String],
    order: &[(String, bool)],
    frame: Option<WindowFrame>,
    canonical: &str,
) {
    // Index rows by partition key.
    let mut partitions: std::collections::BTreeMap<Vec<u8>, Vec<usize>> =
        std::collections::BTreeMap::new();
    for (i, row) in rows.iter().enumerate() {
        let mut key = Vec::new();
        for col in partition {
            let v = row.get(col).cloned().unwrap_or(Value::Null);
            key.extend_from_slice(&encode_index_value(&v));
            key.push(0);
        }
        partitions.entry(key).or_default().push(i);
    }
    for (_, mut idxs) in partitions {
        if !order.is_empty() {
            idxs.sort_by(|&a, &b| {
                for (col, asc) in order {
                    let va = rows[a].get(col).cloned().unwrap_or(Value::Null);
                    let vb = rows[b].get(col).cloned().unwrap_or(Value::Null);
                    let ord = va.compare(&vb);
                    if ord != std::cmp::Ordering::Equal {
                        return if *asc { ord } else { ord.reverse() };
                    }
                }
                std::cmp::Ordering::Equal
            });
        }
        if func.is_ranking() {
            let mut rank = 1usize;
            let mut dense = 1usize;
            for (pos, &i) in idxs.iter().enumerate() {
                let value = match func {
                    WindowFunc::RowNumber => (pos + 1) as i64,
                    WindowFunc::Rank => rank as i64,
                    WindowFunc::DenseRank => dense as i64,
                    WindowFunc::Agg { .. } => unreachable!("guarded by is_ranking"),
                };
                rows[i].insert(canonical.to_string(), Value::Int(value));
                let is_last = pos + 1 == idxs.len();
                if !is_last {
                    // Peers share the same ORDER BY values; a new peer group
                    // advances RANK to the current position and DENSE_RANK by 1.
                    let a = &rows[i];
                    let b = &rows[idxs[pos + 1]];
                    let peer = order.iter().all(|(col, _)| {
                        let va = a.get(col).cloned().unwrap_or(Value::Null);
                        let vb = b.get(col).cloned().unwrap_or(Value::Null);
                        va.compare(&vb) == std::cmp::Ordering::Equal
                    });
                    if !peer {
                        rank = pos + 2;
                        dense += 1;
                    }
                }
            }
            continue;
        }
        // v4.2: aggregate window function — evaluate the frame per row.
        let WindowFunc::Agg { func: agg, arg } = func else {
            unreachable!("guarded by is_ranking");
        };
        let n = idxs.len();
        // Last peer of every position (RANGE frames include all peers).
        let last_peer: Vec<usize> = {
            let mut out = Vec::with_capacity(n);
            let mut start = 0usize;
            while start < n {
                let mut end = start;
                while end + 1 < n {
                    let a = &rows[idxs[start]];
                    let b = &rows[idxs[end + 1]];
                    let peer = order.iter().all(|(col, _)| {
                        let va = a.get(col).cloned().unwrap_or(Value::Null);
                        let vb = b.get(col).cloned().unwrap_or(Value::Null);
                        va.compare(&vb) == std::cmp::Ordering::Equal
                    });
                    if peer {
                        end += 1;
                    } else {
                        break;
                    }
                }
                for _ in start..=end {
                    out.push(end);
                }
                start = end + 1;
            }
            out
        };
        for (pos, &i) in idxs.iter().enumerate() {
            // Frame range [start..=end] in partition order.
            let (start, end) = match frame {
                None => {
                    if order.is_empty() {
                        (0usize, n - 1)
                    } else {
                        // Default frame: RANGE UNBOUNDED PRECEDING..CURRENT ROW.
                        (0usize, last_peer[pos])
                    }
                }
                Some(f) => {
                    let end = match f.end {
                        FrameBound::UnboundedFollowing => n - 1,
                        FrameBound::CurrentRow => {
                            if f.start == FrameBound::CurrentRow {
                                // RANGE CURRENT ROW includes peers; ROWS
                                // CURRENT ROW is exactly this row.
                                last_peer[pos]
                            } else {
                                pos
                            }
                        }
                        FrameBound::Preceding(k) => pos.saturating_sub(k as usize),
                        FrameBound::Following(k) => (pos + k as usize).min(n - 1),
                        FrameBound::UnboundedPreceding => 0,
                    };
                    let start = match f.start {
                        FrameBound::UnboundedPreceding => 0usize,
                        FrameBound::Preceding(k) => pos.saturating_sub(k as usize),
                        FrameBound::CurrentRow => pos,
                        FrameBound::Following(k) => (pos + k as usize).min(n),
                        FrameBound::UnboundedFollowing => n,
                    };
                    (start, end)
                }
            };
            let value = if end < start {
                // Empty frame: aggregates over nothing are NULL (standard).
                Value::Null
            } else {
                let slice: Vec<&BTreeMap<String, Value>> =
                    idxs[start..=end].iter().map(|&j| &rows[j]).collect();
                eval_window_agg(agg, arg.as_deref(), &slice)
            };
            rows[i].insert(canonical.to_string(), value);
        }
    }
}

/// Evaluate one aggregate (COUNT/SUM/AVG/MIN/MAX) over a frame slice.
/// NULL values are skipped (COUNT(*) counts every row); SUM/COUNT of pure
/// integers stays Int, any Float involvement widens to Float, mirroring
/// the GROUP BY aggregate semantics.
fn eval_window_agg(
    agg: &AggFunc,
    arg: Option<&str>,
    slice: &[&BTreeMap<String, Value>],
) -> Value {
    match agg {
        AggFunc::Count => {
            let c = match arg {
                None => slice.len() as i64,
                Some(col) => slice
                    .iter()
                    .filter(|r| r.get(col).map(|v| !v.is_null()).unwrap_or(false))
                    .count() as i64,
            };
            Value::Int(c)
        }
        AggFunc::Sum => {
            let mut sum = 0.0f64;
            let mut saw_float = false;
            let mut saw_any = false;
            for r in slice {
                if let Some(v) = arg.and_then(|col| r.get(col)) {
                    match v {
                        Value::Int(i) => {
                            sum += *i as f64;
                            saw_any = true;
                        }
                        Value::Float(f) => {
                            sum += *f;
                            saw_float = true;
                            saw_any = true;
                        }
                        _ => {}
                    }
                }
            }
            if !saw_any {
                Value::Null
            } else if saw_float {
                Value::Float(sum)
            } else {
                Value::Int(sum as i64)
            }
        }
        AggFunc::Avg => {
            let mut sum = 0.0f64;
            let mut cnt = 0u64;
            for r in slice {
                if let Some(v) = arg.and_then(|col| r.get(col)) {
                    match v {
                        Value::Int(i) => {
                            sum += *i as f64;
                            cnt += 1;
                        }
                        Value::Float(f) => {
                            sum += *f;
                            cnt += 1;
                        }
                        _ => {}
                    }
                }
            }
            if cnt == 0 {
                Value::Null
            } else {
                Value::Float(sum / cnt as f64)
            }
        }
        AggFunc::Min | AggFunc::Max => {
            let mut best: Option<Value> = None;
            for r in slice {
                if let Some(v) = arg.and_then(|col| r.get(col)) {
                    if v.is_null() {
                        continue;
                    }
                    best = Some(match best {
                        None => v.clone(),
                        Some(b) => {
                            let ord = v.compare(&b);
                            let take = if matches!(agg, AggFunc::Min) {
                                ord == std::cmp::Ordering::Less
                            } else {
                                ord == std::cmp::Ordering::Greater
                            };
                            if take {
                                v.clone()
                            } else {
                                b
                            }
                        }
                    });
                }
            }
            best.unwrap_or(Value::Null)
        }
    }
}

