// SPDX-License-Identifier: AGPL-3.0-only
//! SELECT execution: candidate fetch, joins, aggregation, CTE and UNION
//! materialisation, scalar subqueries, outer-reference binding and window
//! functions. v4.2: grouping sets (ROLLUP/CUBE), window frames, aggregate
//! windows and IndexJoin plans; v4.2.1 ALTER TABLE RENAME COLUMN / RENAME TO.
//!
//! The ALTER TABLE ADD/DROP/MODIFY/CHANGE actions parse into the top-level
//! CMS statement forms and execute from `executor::ddl`; only the RENAME
//! actions arrive here as `Stmt::AlterTable`.

use super::*;
use crate::expr::Expr;
use crate::relational::{encode_index_value, encode_ordered_value, Value};
use crate::sql_engine::parser::SParser;

impl SqlEngine {
    pub(crate) fn exec_select_stmt(
        &self,
        stmt: &Stmt,
    ) -> Result<
        (
            Vec<String>,
            Vec<BTreeMap<String, Value>>,
            String,
            Option<String>,
        ),
        String,
    > {
        match stmt {
            Stmt::Select {
                projection,
                from,
                from_alias,
                joins,
                where_clause,
                group_by,
                grouping,
                having,
                order_by,
                limit,
                offset,
            } => self.exec_select(
                projection,
                from,
                from_alias.as_deref(),
                joins,
                where_clause.clone(),
                group_by,
                grouping,
                having.clone(),
                order_by,
                *limit,
                *offset,
            ),
            Stmt::Union {
                left,
                right,
                all,
                order_by,
                limit,
                offset,
            } => self.exec_union(
                (**left).clone(),
                (**right).clone(),
                *all,
                order_by.clone(),
                *limit,
                *offset,
            ),
            Stmt::Cte { ctes, recursive, body } => {
                let mut none = None;
                self.exec_cte(ctes.clone(), *recursive, (**body).clone(), &mut none)
            }
            other => Err(format!(
                "SQL: expected a SELECT statement, got {}",
                Self::describe_stmt(other)
            )),
        }
    }

    pub(crate) fn exec_select(
        &self,
        projection: &[SelectItem],
        from: &str,
        from_alias: Option<&str>,
        joins: &[JoinSpec],
        where_clause: Option<Expr>,
        group_by: &[String],
        grouping: &[Vec<String>],
        having: Option<Expr>,
        order_by: &[(String, bool)],
        limit: Option<usize>,
        offset: usize,
    ) -> Result<
        (
            Vec<String>,
            Vec<BTreeMap<String, Value>>,
            String,
            Option<String>,
        ),
        String,
    > {
        // CMS edition: expand `t.*` projections against the alias → table
        // map (MySQL semantics: the table's declared column order).
        let alias_tables: Vec<(String, String)> = {
            let mut m = Vec::new();
            if !from.is_empty() {
                let qual = from_alias
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| from.to_string());
                m.push((qual, from.to_string()));
            }
            for j in joins {
                let qual = j.alias.clone().unwrap_or_else(|| j.table.clone());
                m.push((qual, j.table.clone()));
            }
            m
        };
        let mut expanded: Vec<SelectItem> = Vec::with_capacity(projection.len());
        for item in projection {
            match item {
                SelectItem::AliasStar(qual) => {
                    let table = alias_tables
                        .iter()
                        .find(|(a, _)| a.eq_ignore_ascii_case(qual))
                        .map(|(_, t)| t.clone())
                        .ok_or_else(|| {
                            format!("SQL: unknown table or alias '{}' in projection", qual)
                        })?;
                    let schema = self
                        .get_schema(&table)
                        .ok_or_else(|| format!("SQL: relation '{}' does not exist", table))?;
                    // MySQL semantics: declaration order (CREATE TABLE list,
                    // then ALTER TABLE ADD), not the alphabetical BTreeMap
                    // order — WordPress builds assoc rows from these labels.
                    for col in schema.declared_columns() {
                        expanded.push(SelectItem::Column {
                            source: col.clone(),
                            alias: None,
                        });
                    }
                }
                other => expanded.push(other.clone()),
            }
        }
        let projection: &[SelectItem] = &expanded;
        // v4.0: unknown FROM/JOIN tables are a hard error (SQL semantics:
        // PostgreSQL answers 42P01 undefined_table). CTE tables count as
        // existing while their WITH statement runs. FROM-less SELECTs
        // evaluate a single empty row. MySQL DUAL is a virtual one-row table.
        if !from.is_empty()
            && !from.eq_ignore_ascii_case("DUAL")
            && self.get_schema(from).is_none()
            && !self.cte_contains(from)
        {
            return Err(format!(
                "SQL: relation '{}' does not exist (CREATE TABLE first)",
                from
            ));
        }
        for j in joins {
            if self.get_schema(&j.table).is_none() && !self.cte_contains(&j.table) {
                return Err(format!(
                    "SQL: relation '{}' does not exist (CREATE TABLE first)",
                    j.table
                ));
            }
        }
        // Materialise IN-subqueries before any planning.
        let where_clause = self.materialize_subqueries(where_clause)?;
        // FROM — candidates via point lookup / secondary index / seq scan.
        // A FROM-less SELECT sources exactly one (empty) row; MySQL DUAL is
        // the same virtual one-row table (`SELECT 1 FROM DUAL`).
        let (mut current, mut plan) = if from.is_empty() || from.eq_ignore_ascii_case("DUAL") {
            (vec![BTreeMap::new()], "ScalarEvaluate()".to_string())
        } else {
            let (rows, op) = self.fetch_candidates(from, where_clause.as_ref())?;
            (rows, op)
        };

        // JOINs (hash join on equi-condition; O(n+m) build+probe). v4.2: an
        // indexed right side switches INNER/LEFT joins to IndexJoin —
        // per-outer-row index probes (or PK point gets) instead of a hash
        // build over the whole right side — whenever the left side is small
        // enough for that to pay off (cost heuristic below). RIGHT/FULL
        // keep the symmetric hash plans.
        for j in joins {
            // v4.2.1 fix (silent empty-join bug): SQL allows BOTH ON
            // orderings (`ON left.col = right.col` and
            // `ON right.col = left.col`). The parser stores the sides
            // positionally, so a query written in the reversed order used to
            // bind the columns to the wrong tables and the join silently
            // produced nothing. Resolve the sides against the joined table's
            // schema: the column that exists there is the right side. When
            // both/neither exist the parsed order stands (identical names —
            // the common no-op case).
            let mut j2 = j.clone();
            let right_schema = self.get_schema(&j.table);
            if let Some(rs) = right_schema.as_ref() {
                let l_in_right = rs.columns.contains_key(&j.left_col);
                let r_in_right = rs.columns.contains_key(&j.right_col);
                if l_in_right && !r_in_right {
                    std::mem::swap(&mut j2.left_col, &mut j2.right_col);
                }
            }
            let j = &j2;
            let right = self.read_table_rows(&j.table)?;
            // ON 1=1 (cross join): merge every left row with every right row;
            // the surviving filter lives in WHERE, exactly like MySQL.
            let is_cross = j.left_col == "1" && j.right_col == "1";
            // v4.2 cost heuristic: an indexed right side switches INNER/LEFT
            // joins to IndexJoin — per-outer-row index probes (or PK point
            // gets) instead of a hash build over the whole right side —
            // whenever the left side is small enough for that to pay off.
            // RIGHT / FULL need the symmetric side, which the index does not
            // serve.
            let indexed = right_schema
                .as_ref()
                .map(|s| {
                    j.right_col == s.primary_locus_column
                        || s.secondary_index_on(&j.right_col).is_some()
                })
                .unwrap_or(false);
            let use_index_join = !is_cross
                && indexed
                && matches!(j.join_type, JoinType::Inner | JoinType::Left)
                && current.len() * 8 + 16 < right.len();
            let next = if is_cross {
                // extras still belong to the ON of this join — INNER/cross
                // semantics: filter the product right here (equivalent to
                // WHERE only because no outer side is involved).
                let rows = cross_join(&current, &right);
                self.apply_on_extras(rows, &j.on_extra)?
            } else if use_index_join {
                self.index_join(&current, &j, &j.table, &j.right_col)?
            } else {
                // CTE / derived tables have no schema — orient the pair by
                // where the columns actually live in the current rows.
                // MediaWiki joins write the joined table first:
                // `JOIN mw_actor user_actor ON user_actor.actor_user = user_id`
                // — the reversed order used to produce an empty result.
                let left_keys: std::collections::HashSet<String> = current
                    .first()
                    .map(|r| r.keys().cloned().collect())
                    .unwrap_or_default();
                let right_keys: std::collections::HashSet<String> = right
                    .first()
                    .map(|r| r.keys().cloned().collect())
                    .unwrap_or_default();
                let (lc, rc) = if left_keys.is_empty() || right_keys.is_empty() {
                    (j.left_col.clone(), j.right_col.clone())
                } else {
                    fn bare(c: &str) -> &str {
                        c.rsplit('.').next().unwrap_or(c)
                    }
                    let (lc, rc) = (bare(&j.left_col), bare(&j.right_col));
                    let l_ok = left_keys.contains(lc) && right_keys.contains(rc);
                    let r_ok = left_keys.contains(rc) && right_keys.contains(lc);
                    if !l_ok && r_ok {
                        (rc.to_string(), lc.to_string())
                    } else {
                        (lc.to_string(), rc.to_string())
                    }
                };
                match j.join_type {
                    JoinType::Inner => {
                        let rows = hash_join(&current, &right, &lc, &rc);
                        self.apply_on_extras(rows, &j.on_extra)?
                    }
                    JoinType::Left => {
                        if j.on_extra.is_empty() {
                            hash_join_left(&current, &right, &lc, &rc)
                        } else {
                            hash_join_left_extras(&current, &right, &lc, &rc, &|row| {
                                self.conjuncts_hold(&j.on_extra, row)
                            })?
                        }
                    }
                    // RIGHT JOIN == LEFT JOIN with the sides swapped (the row
                    // model is single-namespace, so column naming is unchanged).
                    JoinType::Right => {
                        if j.on_extra.is_empty() {
                            hash_join_left(&right, &current, &rc, &lc)
                        } else {
                            hash_join_left_extras(&right, &current, &rc, &lc, &|row| {
                                self.conjuncts_hold(&j.on_extra, row)
                            })?
                        }
                    }
                    // FULL OUTER JOIN: left join + every right row that never
                    // matched, padded with NULLs on the left columns.
                    JoinType::Full => {
                        if j.on_extra.is_empty() {
                            hash_join_full(&current, &right, &lc, &rc)
                        } else {
                            hash_join_full_extras(&current, &right, &lc, &rc, &|row| {
                                self.conjuncts_hold(&j.on_extra, row)
                            })?
                        }
                    }
                }
            };
            plan.push_str(&format!(
                " -> {}{}Join({}.{}, {}.{})",
                match j.join_type {
                    JoinType::Left => "Left",
                    JoinType::Right => "Right",
                    JoinType::Full => "Full",
                    JoinType::Inner => "Inner",
                },
                if use_index_join { "Index" } else { "Hash" },
                from,
                j.left_col,
                j.table,
                j.right_col
            ));
            current = next;
        }

        // WHERE (with per-row resolution of correlated subqueries, v3.6)
        if let Some(e) = &where_clause {
            plan.push_str(&format!(" -> Filter({})", e.describe()));
            if expr_has_subquery(e) {
                let mut kept = Vec::with_capacity(current.len());
                for row in current.drain(..) {
                    let resolved = self.resolve_expr_for_row(e, &row)?;
                    if resolved.eval_bool(&row) {
                        kept.push(row);
                    }
                }
                current = kept;
            } else {
                current.retain(|r| e.eval_bool(r));
            }
        }

        // v4.2: window functions are computed AFTER aggregation (standard
        // SQL evaluation order). The projection items are collected here;
        // the actual computation happens once the aggregated row set (when
        // GROUP BY/aggregates are present) or the filtered row set exists.
        let window_items: Vec<&SelectItem> = projection
            .iter()
            .filter(|p| matches!(p, SelectItem::Window { .. }))
            .collect();

        // Scalar subqueries in the projection (v3.6): uncorrelated ones run
        // once; correlated ones are re-resolved per output row.
        let scalar_subs: Vec<(&String, &Stmt)> = projection
            .iter()
            .filter_map(|p| match p {
                SelectItem::ScalarSub {
                    stmt, canonical, ..
                } => Some((canonical, stmt.as_ref())),
                _ => None,
            })
            .collect();
        for (canonical, sub) in &scalar_subs {
            let outer_refs = self.stmt_outer_refs(sub)?;
            if outer_refs.is_empty() {
                let rendered_sql = render_stmt_sql(sub);
                let sub_res = self.execute(&rendered_sql)?;
                let value = sub_res
                    .rows
                    .first()
                    .and_then(|r| r.values().next().cloned())
                    .unwrap_or(Value::Null);
                for row in current.iter_mut() {
                    row.insert(canonical.as_str().to_string(), value.clone());
                }
                plan.push_str(&format!(" -> ScalarSub(once: {})", canonical));
            }
        }
        if scalar_subs.iter().any(|(_, s)| {
            self.stmt_outer_refs(s)
                .map(|r| !r.is_empty())
                .unwrap_or(false)
        }) {
            plan.push_str(" -> ScalarSub(per-row)");
        }

        // Expression aggregates (`SUM(CASE WHEN … END)`) materialise their
        // argument expressions into the rows BEFORE aggregation, so the
        // aggregate reads a real column (same mechanism as ORDER BY keys).
        for item in projection {
            let mk = match item {
                SelectItem::OrderKeyOnly { expr, rendered } => Some((expr, rendered)),
                SelectItem::AggOverExpr {
                    expr, arg_name, ..
                } => Some((expr, arg_name)),
                _ => None,
            };
            if let Some((expr, rendered)) = mk {
                for row in current.iter_mut() {
                    if !row.contains_key(rendered) {
                        let v = expr.eval(row).unwrap_or(Value::Null);
                        row.insert(rendered.clone(), v);
                    }
                }
            }
        }

        // Aggregation (GROUP BY / HAVING / aggregate projections).
        let mut agg_items = collect_agg_items(projection, having.as_ref());
        // v4.2: nested aggregates inside aggregate windows over a GROUP BY
        // result (`SUM(SUM(x)) OVER ()`) — the inner SUM(x) must be computed
        // as a group aggregate first. Only meaningful (and legal) when
        // grouping actually happens; nested aggregates without GROUP BY are
        // a hard error, same as PostgreSQL.
        let nested_window_aggs: Vec<String> = projection
            .iter()
            .filter_map(|p| match p {
                SelectItem::Window {
                    func: WindowFunc::Agg { arg: Some(a), .. },
                    ..
                } if parse_rendered_agg(a).is_some() => Some(a.clone()),
                _ => None,
            })
            .collect();
        if !nested_window_aggs.is_empty() {
            if group_by.is_empty() {
                return Err(
                    "SQL: aggregate function calls cannot be nested (SUM(SUM(x)) OVER ... requires GROUP BY)"
                        .into(),
                );
            }
            for warg in nested_window_aggs {
                if let Some((func, arg)) = parse_rendered_agg(&warg) {
                    if !agg_items.iter().any(|(n, _, _, _)| *n == warg) {
                        agg_items.push((warg.clone(), warg.clone(), func, arg));
                    }
                }
            }
        }
        let has_agg = !group_by.is_empty() || !agg_items.is_empty() || having.is_some();
        if !grouping.is_empty() {
            // v4.2: ROLLUP / CUBE / WITH ROLLUP — aggregate once per
            // grouping set and merge; columns outside a set read NULL
            // (the standard super-aggregate marker). Every set runs the
            // same aggregate projections and HAVING as a plain GROUP BY.
            plan.push_str(&format!(
                " -> Aggregate(grouping_sets={}, cols={:?})",
                grouping.len(),
                group_by
            ));
            let base = current;
            let mut merged: Vec<BTreeMap<String, Value>> = Vec::new();
            for set in grouping {
                if set.is_empty() && agg_items.is_empty() {
                    continue; // nothing to report for a bare grand-total row
                }
                let part = self.aggregate_rows(
                    base.clone(),
                    set,
                    &agg_items,
                    having.as_ref(),
                    from,
                    &mut plan,
                )?;
                for mut row in part {
                    for col in group_by {
                        if !set.contains(col) {
                            row.insert(col.clone(), Value::Null);
                        }
                    }
                    merged.push(row);
                }
            }
            current = merged;
        } else if has_agg {
            current = self.aggregate_rows(
                current,
                group_by,
                &agg_items,
                having.as_ref(),
                from,
                &mut plan,
            )?;
        }

        // v4.2: window functions (v3.6 ranking; v4.2 aggregate windows and
        // ROWS/RANGE frames) run over the aggregated rows when GROUP BY /
        // aggregates are present (standard SQL evaluation order), else over
        // the filtered row set. Partition/ORDER BY references must be
        // columns (or aggregate keys) present in that row set.
        if !window_items.is_empty() {
            for item in &window_items {
                if let SelectItem::Window {
                    func,
                    partition,
                    order,
                    frame,
                    canonical,
                    ..
                } = item
                {
                    compute_window(
                        current.as_mut_slice(),
                        func,
                        partition,
                        order,
                        *frame,
                        canonical,
                    );
                    plan.push_str(&format!(" -> Window({})", canonical));
                }
            }
        }

        // A computed projection item may be referenced from ORDER BY by its
        // output alias — materialise such items into the rows before sorting.
        if !projection.is_empty() && !projection.iter().any(|p| matches!(p, SelectItem::Star)) {
            for item in projection {
                if let SelectItem::Computed { expr, rendered } = item {
                    if order_by.iter().any(|(k, _)| k == rendered) {
                        for row in current.iter_mut() {
                            if !row.contains_key(rendered) {
                                let v = expr.eval(row).unwrap_or(Value::Null);
                                row.insert(rendered.clone(), v);
                            }
                        }
                    }
                }
            }
        }

        // CMS edition: arithmetic ORDER BY keys (`OrderKeyOnly`) are
        // materialised into the rows under their rendered name so the sort
        // below sees real values. They emit no output column (MySQL
        // returns only the listed projection).
        for item in projection {
            if let SelectItem::OrderKeyOnly { expr, rendered } = item {
                for row in current.iter_mut() {
                    if !row.contains_key(rendered) {
                        let v = expr.eval(row).unwrap_or(Value::Null);
                        row.insert(rendered.clone(), v);
                    }
                }
            }
        }

        // ORDER BY (post-aggregation, pre-projection: sorting may reference
        // columns the projection would otherwise drop).
        if !order_by.is_empty() {
            plan.push_str(&format!(
                " -> Sort({})",
                order_by
                    .iter()
                    .map(|(k, asc)| format!("{} {}", k, if *asc { "ASC" } else { "DESC" }))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            current.sort_by(|a, b| {
                for (key, asc) in order_by {
                    let va = a.get(key).cloned().unwrap_or(Value::Null);
                    let vb = b.get(key).cloned().unwrap_or(Value::Null);
                    let ord = va.compare(&vb);
                    if ord != std::cmp::Ordering::Equal {
                        return if *asc { ord } else { ord.reverse() };
                    }
                }
                std::cmp::Ordering::Equal
            });
        }

        // Projection (plain queries only; grouped rows already carry exactly
        // the group columns + aggregate results).
        if !has_agg {
            let star =
                projection.is_empty() || projection.iter().any(|p| matches!(p, SelectItem::Star));
            if !star {
                let mut columns: Vec<(String, String)> = Vec::new();
                let mut computed: Vec<(String, Expr)> = Vec::new();
                let mut specs: Vec<String> = Vec::new();
                // v3.6: window + scalar-sub items expose their precomputed
                // canonical key; correlated scalar subs evaluate per row.
                let correlated: Vec<(String, String, &Stmt)> = projection
                    .iter()
                    .filter_map(|p| match p {
                        SelectItem::ScalarSub {
                            stmt,
                            canonical,
                            rendered,
                        } => Some((canonical.clone(), rendered.clone(), stmt.as_ref())),
                        _ => None,
                    })
                    .filter(|(_, _, s)| {
                        self.stmt_outer_refs(s)
                            .map(|r| !r.is_empty())
                            .unwrap_or(false)
                    })
                    .collect();
                for item in projection {
                    match item {
                        SelectItem::Column { source, alias } => {
                            // v4.2-cms: resolve the projection column against
                            // the JOIN universe (FROM + every JOIN table).
                            // MySQL collations are case-insensitive —
                            // `SELECT TOTAL_SALES` resolves to total_sales;
                            // a truly unknown column is MySQL errno 1054,
                            // not a silent NULL cell. When no schema is
                            // reachable at all (system/dynamic sources) the
                            // legacy pass-through applies.
                            let mut universe: Vec<String> = vec![from.to_string()];
                            universe.extend(joins.iter().map(|j| j.table.clone()));
                            let mut resolved: Option<String> = None;
                            let mut any_schema = false;
                            for t in &universe {
                                if let Some(schema) = self.get_schema(t) {
                                    any_schema = true;
                                    if schema.columns.contains_key(source.as_str()) {
                                        resolved = Some(source.clone());
                                        break;
                                    }
                                    if let Some(actual) = schema
                                        .columns
                                        .keys()
                                        .find(|c| c.eq_ignore_ascii_case(source))
                                    {
                                        resolved = Some(actual.clone());
                                        break;
                                    }
                                }
                            }
                            let resolved = match resolved {
                                Some(r) => r,
                                None if any_schema => {
                                    return Err(format!(
                                    "SQL: unknown column '{}' in SELECT projection (tables: {})",
                                    source,
                                    universe.join(", ")
                                ))
                                }
                                None => source.clone(),
                            };
                            let out = alias.clone().unwrap_or_else(|| source.clone());
                            specs.push(if out == *source {
                                source.clone()
                            } else {
                                format!("{} AS {}", source, out)
                            });
                            columns.push((resolved, out));
                        }
                        SelectItem::ScalarSub {
                            canonical,
                            rendered,
                            ..
                        } => {
                            specs.push(format!("{} AS {}", canonical, rendered));
                            columns.push((canonical.clone(), rendered.clone()));
                        }
                        SelectItem::Window {
                            canonical,
                            rendered,
                            ..
                        } => {
                            specs.push(format!("{} AS {}", canonical, rendered));
                            columns.push((canonical.clone(), rendered.clone()));
                        }
                        SelectItem::Computed { expr, rendered } => {
                            specs.push(format!("{} AS {}", expr.describe(), rendered));
                            computed.push((rendered.clone(), expr.clone()));
                        }
                        SelectItem::Agg { rendered, .. } => specs.push(rendered.clone()),
                        SelectItem::AggOverExpr { rendered, .. } => {
                            specs.push(rendered.clone())
                        }
                        // CMS edition: sort keys emit no output column.
                        SelectItem::OrderKeyOnly { .. }
                        | SelectItem::AliasStar(_)
                        | SelectItem::Star => {}
                    }
                }
                // A computed expression may only reference real columns —
                // resolved against the JOIN universe (FROM + every JOIN
                // table), because rows are flattened into one namespace
                // after the joins: Joomla's CASE projections reference
                // `c.published` / `ua.name` from joined tables. Plain
                // columns keep the legacy behaviour of being skipped when
                // absent; a column in NO reachable schema is errno 1054.
                if !computed.is_empty() {
                    let mut universe: Vec<String> = vec![from.to_string()];
                    universe.extend(joins.iter().map(|j| j.table.clone()));
                    let mut refs = Vec::new();
                    for (_, expr) in &computed {
                        expr.collect_columns(&mut refs);
                    }
                    let mut any_schema = false;
                    for c in refs {
                        let mut found = false;
                        for t in &universe {
                            if let Some(schema) = self.get_schema(t) {
                                any_schema = true;
                                if schema.columns.contains_key(&c)
                                    || schema
                                        .columns
                                        .keys()
                                        .any(|k| k.eq_ignore_ascii_case(&c))
                                {
                                    found = true;
                                    break;
                                }
                            }
                        }
                        if !found && any_schema {
                            return Err(format!(
                                "SQL: unknown column '{}' in projection",
                                c
                            ));
                        }
                    }
                }
                plan.push_str(&format!(" -> Project({:?})", specs));
                // v4.2.1: schema columns of the FROM table — used to
                // NULL-fill physically-missing fields (instant ADD COLUMN /
                // post-ALTER rows read as NULL, the documented v3.9
                // behaviour). Unknown columns keep the legacy skip.
                let schema_cols = self.get_schema(&from).map(|s| s.columns.clone());
                let mut evaluated: Vec<BTreeMap<String, Value>> = Vec::with_capacity(current.len());
                for r in current.into_iter() {
                    let mut out = BTreeMap::new();
                    for (src, out_name) in &columns {
                        let v = match r.get(src) {
                            Some(v) => v.clone(),
                            None => match schema_cols.as_ref() {
                                Some(cols) if cols.contains_key(src) => Value::Null,
                                _ => continue,
                            },
                        };
                        out.insert(out_name.clone(), v);
                    }
                    for (out_name, expr) in &computed {
                        let v = expr.eval(&r).unwrap_or(Value::Null);
                        out.insert(out_name.clone(), v);
                    }
                    // Correlated scalar subqueries run against THIS row.
                    for (canonical, out_name, sub) in &correlated {
                        if let Some(v) = self.eval_scalar_sub_for_row(sub, &r)? {
                            out.insert(out_name.clone(), v);
                        } else {
                            let _ = canonical;
                        }
                    }
                    evaluated.push(out);
                }
                current = evaluated;
            }
        }

        // Output columns of an aggregated query: group columns + projected
        // aggregates (aliases). HAVING-only aggregates are internal and get
        // trimmed here, after ORDER BY has had its chance to reference them.
        if has_agg {
            let star =
                projection.is_empty() || projection.iter().any(|p| matches!(p, SelectItem::Star));
            if !star {
                // v4.2: grouped rows carry window / scalar-sub results under
                // their canonical keys (there is no non-grouped Project pass
                // to rename them) — rename canonical → output alias first.
                let renames: Vec<(String, String)> = projection
                    .iter()
                    .filter_map(|p| match p {
                        SelectItem::Window { canonical, rendered, .. }
                        | SelectItem::ScalarSub { canonical, rendered, .. }
                            if canonical != rendered =>
                        {
                            Some((canonical.clone(), rendered.clone()))
                        }
                        _ => None,
                    })
                    .collect();
                if !renames.is_empty() {
                    for row in current.iter_mut() {
                        for (from_k, to_k) in &renames {
                            if let Some(v) = row.remove(from_k) {
                                row.insert(to_k.clone(), v);
                            }
                        }
                    }
                }
                let mut keep: Vec<String> = group_by.to_vec();
                for item in projection {
                    match item {
                        SelectItem::Column { source, alias } => {
                            let out = alias.clone().unwrap_or_else(|| source.clone());
                            if !keep.contains(&out) {
                                keep.push(out);
                            }
                        }
                        SelectItem::AggOverExpr { rendered, .. } => {
                            if !keep.contains(rendered) {
                                keep.push(rendered.clone());
                            }
                        }
                        SelectItem::Agg { rendered, .. } => {
                            if !keep.contains(rendered) {
                                keep.push(rendered.clone());
                            }
                        }
                        SelectItem::Computed { rendered, .. } => {
                            if !keep.contains(rendered) {
                                keep.push(rendered.clone());
                            }
                        }
                        SelectItem::Window { rendered, .. }
                        | SelectItem::ScalarSub { rendered, .. } => {
                            if !keep.contains(rendered) {
                                keep.push(rendered.clone());
                            }
                        }
                        // CMS edition: sort keys emit no output column.
                        SelectItem::OrderKeyOnly { .. }
                        | SelectItem::AliasStar(_)
                        | SelectItem::Star => {}
                    }
                }
                for row in current.iter_mut() {
                    row.retain(|k, _| keep.contains(k));
                }
                // Computed items evaluate against the aggregated rows (group
                // columns and aggregate results are all present at this point).
                for item in projection {
                    if let SelectItem::Computed { expr, rendered } = item {
                        for row in current.iter_mut() {
                            let v = expr.eval(row).unwrap_or(Value::Null);
                            row.insert(rendered.clone(), v);
                        }
                    }
                }
            }
        }

        // OFFSET + LIMIT (last two operators, SQL semantics).
        if offset > 0 {
            plan.push_str(&format!(" -> Offset({})", offset));
            current.drain(0..offset.min(current.len()));
        }
        if let Some(n) = limit {
            plan.push_str(&format!(" -> Limit({})", n));
            current.truncate(n);
        }

        // v4.2: `SELECT *` over a plain table projects exactly the schema
        // columns — this hides fields of DROP COLUMN-ed columns still
        // lingering inside old row payloads. Keys introduced by the
        // statement itself (window canonicals, computed aliases, scalar
        // subqueries) stay; JOIN outputs are left untouched.
        if (projection.is_empty() || projection.iter().any(|p| matches!(p, SelectItem::Star)))
            && joins.is_empty()
            && !from.is_empty()
        {
            if let Some(schema) = self.get_schema(from) {
                let mut keep: std::collections::HashSet<String> =
                    schema.columns.keys().cloned().collect();
                for item in projection {
                    match item {
                        SelectItem::Window { canonical, .. } => {
                            keep.insert(canonical.clone());
                        }
                        SelectItem::Computed { rendered, .. } => {
                            keep.insert(rendered.clone());
                        }
                        SelectItem::ScalarSub { canonical, .. } => {
                            keep.insert(canonical.clone());
                        }
                        _ => {}
                    }
                }
                for row in current.iter_mut() {
                    let stale: Vec<String> = row
                        .keys()
                        .filter(|k| !keep.contains(*k))
                        .cloned()
                        .collect();
                    for k in stale {
                        row.remove(&k);
                    }
                }
            }
        }

        // Column list for tabular consumers.
        let columns: Vec<String> = current
            .first()
            .map(|r| r.keys().cloned().collect())
            .unwrap_or_default();
        // Column list for tabular consumers. Derived from the projection so
        // zero-row results still carry a RowDescription (PDO / psql need
        // it); `SELECT *` falls back to the FROM schema, then the first row.
        let columns: Vec<String> = {
            let mut cols: Vec<String> = Vec::new();
            for item in projection {
                match item {
                    SelectItem::Column { source, alias } => {
                        // No dedup: MySQL reports duplicated output columns
                        // (t.*, tt.* share term_id) one per projection item.
                        cols.push(alias.clone().unwrap_or_else(|| source.clone()));
                    }
                    SelectItem::Agg { rendered, .. }
                    | SelectItem::AggOverExpr { rendered, .. }
                    | SelectItem::Window { rendered, .. }
                    | SelectItem::ScalarSub { rendered, .. }
                    | SelectItem::Computed { rendered, .. } => {
                        if !cols.contains(rendered) {
                            cols.push(rendered.clone());
                        }
                    }
                    // CMS edition: sort keys emit no output column.
                    SelectItem::OrderKeyOnly { .. }
                    | SelectItem::Star
                    | SelectItem::AliasStar(_) => {}
                }
            }
            if cols.is_empty() {
                // `SELECT *` over a derived table / CTE: the materialised
                // body's output columns (declaration order) — works even for
                // zero-row bodies, where the row-key fallback is empty.
                if let Some((cte_cols, _)) = self.cte_store.lock().unwrap().get(from) {
                    cols.extend(cte_cols.iter().cloned());
                }
            }
            if cols.is_empty() {
                // `SELECT *` (and zero rows): the FROM table's schema order.
                if let Some(schema) = self.get_schema(from) {
                    // CMS edition: declaration order (MySQL `SELECT *`
                    // reports columns as declared, not alphabetically).
                    cols.extend(schema.declared_columns());
                }
                if cols.is_empty() {
                    cols = current
                        .first()
                        .map(|r| r.keys().cloned().collect())
                        .unwrap_or_default();
                }
            }
            cols
        };
        Ok((columns, current, plan, None))
    }

    fn index_join(
        &self,
        left_rows: &[BTreeMap<String, Value>],
        j: &JoinSpec,
        table: &str,
        right_col: &str,
    ) -> Result<Vec<BTreeMap<String, Value>>, String> {
        let schema = self
            .get_schema(table)
            .ok_or_else(|| format!("SQL: relation '{}' does not exist", table))?;
        let is_pk = right_col == schema.primary_locus_column;
        if !is_pk && schema.secondary_index_on(right_col).is_none() {
            return Err(format!(
                "SQL: IndexJoin requires an index on '{}.{}'",
                table, right_col
            ));
        }
        let right_cols: Vec<String> = schema.columns.keys().cloned().collect();
        let mut out: Vec<BTreeMap<String, Value>> = Vec::new();
        for l in left_rows {
            let key = l.get(&j.left_col).cloned().unwrap_or(Value::Null);
            let mut matched: Vec<BTreeMap<String, Value>> = Vec::new();
            if !key.is_null() {
                if is_pk {
                    if let Some(row) = self.read_row_point(table, &key)? {
                        matched.push(row);
                    }
                } else {
                    let mut prefix = index_prefix(table, right_col);
                    prefix.extend_from_slice(&escape_index_part(&encode_ordered_value(&key)));
                    let entries = self
                        .engine
                        .scan_prefix(&prefix)
                        .map_err(|e| e.to_string())?;
                    for (_, payload) in entries {
                        if let Ok(holder) = String::from_utf8(payload) {
                            if let Some(row) = self.read_row_by_key(&holder)? {
                                matched.push(row);
                            }
                        }
                    }
                }
            }
            if matched.is_empty() {
                if j.join_type == JoinType::Left {
                    let mut row = l.clone();
                    for c in &right_cols {
                        if !row.contains_key(c) {
                            row.insert(c.clone(), Value::Null);
                        }
                    }
                    out.push(row);
                }
                continue;
            }
            for r in matched {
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
        Ok(out)
    }

    fn exec_rename_column(
        &self,
        table: &str,
        old: &str,
        new: &str,
    ) -> Result<
        (
            Vec<String>,
            Vec<BTreeMap<String, Value>>,
            String,
            Option<String>,
        ),
        String,
    > {
        let mut schema = self
            .get_schema(table)
            .ok_or_else(|| format!("SQL: relation '{}' does not exist", table))?;
        if old == new {
            return Ok((
                vec!["status".into()],
                vec![mk_row(&[("status", Value::Text("OK".into()))])],
                format!("AlterTable({} RENAME COLUMN {} TO {}) [no-op]", table, old, new),
                None,
            ));
        }
        if !schema.columns.contains_key(old) {
            return Err(format!(
                "SQL: unknown column '{}' in table '{}'",
                old, table
            ));
        }
        if schema.columns.contains_key(new) {
            return Err(format!(
                "SQL: column '{}' already exists in table '{}'",
                new, table
            ));
        }
        let start = std::time::Instant::now();
        // Move the column inside the schema map, keeping the declared type.
        let col_type = schema.columns.remove(old).expect("checked above");
        schema.columns.insert(new.to_string(), col_type);
        if schema.primary_locus_column == old {
            schema.primary_locus_column = new.to_string();
        }
        for idx in &mut schema.secondary_indexes {
            if idx.column == old {
                idx.column = new.to_string();
            }
        }
        for fk in &mut schema.foreign_keys {
            if fk.column == old {
                fk.column = new.to_string();
            }
        }
        // Foreign keys in OTHER tables that reference this column.
        let mut extra_schemas = Vec::new();
        {
            let schemas = self.schemas.read();
            for (other_name, other) in schemas.iter() {
                if other_name == table {
                    continue;
                }
                let mut updated = other.clone();
                let mut changed = false;
                for fk in &mut updated.foreign_keys {
                    if fk.target_chromosome == table && fk.target_locus_column == old {
                        fk.target_locus_column = new.to_string();
                        changed = true;
                    }
                }
                if changed {
                    extra_schemas.push(updated);
                }
            }
        }
        // Rewrite every row payload under the new key name.
        let rows = self.read_table_rows(table)?;
        let mut batch: Vec<(crate::wal::WalOp, Vec<u8>, Option<Vec<u8>>)> =
            Vec::with_capacity(rows.len() + 8);
        let had_index = schema.secondary_index_on(new).is_some();
        if had_index {
            let prefix = index_prefix(table, old);
            let entries = self
                .engine
                .scan_prefix(&prefix)
                .map_err(|e| e.to_string())?;
            for (key, _) in entries {
                batch.push((crate::wal::WalOp::Delete, key, None));
            }
        }
        for row in &rows {
            let mut rewritten = row.clone();
            if let Some(v) = rewritten.remove(old) {
                rewritten.insert(new.to_string(), v);
            }
            let pk = Self::pk_of(&schema, &rewritten)?;
            batch.push((
                crate::wal::WalOp::Put,
                Self::row_key(table, &pk).into_bytes(),
                Some(crate::relational::RowCodec::encode(
                    &rewritten.iter().map(|(k, v)| (k.clone(), v.clone())).collect::<Vec<_>>(),
                )),
            ));
            if had_index {
                batch.extend(Self::index_delta_batch(
                    &schema,
                    None,
                    Some((table, &rewritten)),
                ));
            }
        }
        for extra in &extra_schemas {
            let payload = serde_json::to_vec(extra).map_err(|e| e.to_string())?;
            batch.push((
                crate::wal::WalOp::Put,
                format!("__schema:{}", extra.name).into_bytes(),
                Some(payload),
            ));
        }
        let payload = serde_json::to_vec(&schema).map_err(|e| e.to_string())?;
        batch.push((
            crate::wal::WalOp::Put,
            format!("__schema:{}", table).into_bytes(),
            Some(payload),
        ));
        self.engine.write_batch(&batch).map_err(|e| e.to_string())?;
        self.schemas
            .write()
            .insert(table.to_string(), schema.clone());
        for extra in extra_schemas {
            self.schemas.write().insert(extra.name.clone(), extra);
        }
        let us = start.elapsed().as_micros() as u64;
        Ok((
            vec!["status".into(), "table".into(), "column".into()],
            vec![mk_row(&[
                ("status", Value::Text("OK".into())),
                ("table", Value::Text(table.to_string())),
                ("column", Value::Text(new.to_string())),
            ])],
            format!(
                "AlterTable({} RENAME COLUMN {} TO {}, {} rows rewritten, {} µs, one atomic batch)",
                table,
                old,
                new,
                rows.len(),
                us
            ),
            Some(format!(
                "column '{}' renamed to '{}' in '{}' atomically (schema + data + indexes)",
                old, new, table
            )),
        ))
    }

    fn exec_rename_table(
        &self,
        table: &str,
        to: &str,
    ) -> Result<
        (
            Vec<String>,
            Vec<BTreeMap<String, Value>>,
            String,
            Option<String>,
        ),
        String,
    > {
        let schema = self
            .get_schema(table)
            .ok_or_else(|| format!("SQL: relation '{}' does not exist", table))?;
        if self.get_schema(to).is_some() {
            return Err(format!("SQL: relation '{}' already exists", to));
        }
        if self.cte_contains(to) {
            return Err(format!("SQL: relation name '{}' conflicts with an active CTE", to));
        }
        // Re-point FK references in other schemas.
        let mut referrers: Vec<ChromosomeTable> = Vec::new();
        {
            let schemas = self.schemas.read();
            for (name, s) in schemas.iter() {
                if name == table {
                    continue;
                }
                let mut changed = false;
                let mut s2 = s.clone();
                for fk in s2.foreign_keys.iter_mut() {
                    if fk.target_chromosome == *table {
                        fk.target_chromosome = to.to_string();
                        changed = true;
                    }
                }
                if changed {
                    referrers.push(s2);
                }
            }
        }
        // Move schema + rows + index entries in one batch.
        let mut batch = Vec::new();
        let payload = serde_json::to_vec(&schema).map_err(|e| e.to_string())?;
        batch.push((
            crate::wal::WalOp::Delete,
            format!("__schema:{}", table).into_bytes(),
            None,
        ));
        batch.push((
            crate::wal::WalOp::Put,
            format!("__schema:{}", to).into_bytes(),
            Some(payload),
        ));
        let old_row_prefix = format!("{}:", table).into_bytes();
        let new_row_prefix = format!("{}:", to).into_bytes();
        let old_idx_prefix = format!("__idx:{}:", table).into_bytes();
        let new_idx_prefix = format!("__idx:{}:", to).into_bytes();
        let mut moved_rows = 0usize;
        for (key, val) in self
            .engine
            .scan_prefix(&old_row_prefix)
            .map_err(|e| e.to_string())?
        {
            batch.push((crate::wal::WalOp::Delete, key.clone(), None));
            let mut new_key = new_row_prefix.clone();
            new_key.extend_from_slice(&key[old_row_prefix.len()..]);
            batch.push((crate::wal::WalOp::Put, new_key, Some(val)));
            moved_rows += 1;
        }
        let mut moved_idx = 0usize;
        for (key, val) in self
            .engine
            .scan_prefix(&old_idx_prefix)
            .map_err(|e| e.to_string())?
        {
            batch.push((crate::wal::WalOp::Delete, key.clone(), None));
            let old_row_key = String::from_utf8_lossy(&val).to_string();
            let new_row_key = format!(
                "{}{}",
                String::from_utf8_lossy(&new_row_prefix),
                &old_row_key[old_row_prefix.len().min(old_row_key.len())..]
            );
            let mut new_key = new_idx_prefix.clone();
            let tail_len = old_row_key.len();
            let keep_up_to = key.len().saturating_sub(tail_len);
            new_key.extend_from_slice(&key[old_idx_prefix.len()..keep_up_to]);
            new_key.extend_from_slice(new_row_key.as_bytes());
            batch.push((
                crate::wal::WalOp::Put,
                new_key,
                Some(new_row_key.into_bytes()),
            ));
            moved_idx += 1;
        }
        if !batch.is_empty() {
            self.engine
                .write_batch(&batch)
                .map_err(|e| format!("ALTER TABLE RENAME TO failed: {}", e))?;
        }
        for s in &referrers {
            self.persist_schema(s)?;
        }
        {
            let mut schemas = self.schemas.write();
            schemas.remove(table);
            schemas.insert(to.to_string(), schema.clone());
        }
        {
            let mut index = self.complement_index.write();
            for fk in &schema.foreign_keys {
                index.register_column(to, &fk.column);
            }
            for row in self.read_table_rows(to)? {
                let Ok(pk) = Self::pk_of(&schema, &row) else {
                    continue;
                };
                let key = Self::row_key(to, &pk);
                for fk in &schema.foreign_keys {
                    if let Some(value) = row.get(&fk.column) {
                        if !value.is_null() {
                            index.remove(table, &fk.column, &key, value);
                            index.upsert(to, &fk.column, &key, value);
                        }
                    }
                }
            }
        }
        Ok((
            vec!["status".into(), "from".into(), "to".into()],
            vec![mk_row(&[
                ("status", Value::Text("OK".into())),
                ("from", Value::Text(table.to_string())),
                ("to", Value::Text(to.to_string())),
            ])],
            format!(
                "AlterTable({} RENAME TO {}, {} rows, {} index entries moved)",
                table, to, moved_rows, moved_idx
            ),
            Some(format!(
                "table '{}' renamed to '{}' ({} rows, {} index entries, {} referrers updated)",
                table,
                to,
                moved_rows,
                moved_idx,
                referrers.len()
            )),
        ))
    }

    /// v4.2 dispatch for `Stmt::AlterTable`. The SQL parser routes
    /// ADD / DROP / MODIFY / CHANGE COLUMN into the top-level CMS statement
    /// forms (Stmt::AddColumn / DropColumn / ModifyColumn — see
    /// `executor::ddl`), so only the RENAME actions arrive here. The other
    /// arms stay as an honest safety net for programmatically built ASTs.
    pub(crate) fn exec_alter_table(
        &self,
        table: &str,
        action: &AlterAction,
    ) -> Result<
        (
            Vec<String>,
            Vec<BTreeMap<String, Value>>,
            String,
            Option<String>,
        ),
        String,
    > {
        match action {
            AlterAction::RenameColumn { old, new } => {
                self.exec_rename_column(table, old, new)
            }
            AlterAction::RenameTable { to } => self.exec_rename_table(table, to),
            AlterAction::AddColumn { column, col_type } => {
                self.exec_add_column(table, &column, col_type.clone(), None)
            }
            AlterAction::DropColumn { column } => self.exec_drop_column(table, column),
            AlterAction::ModifyColumn { column, col_type } => {
                self.exec_modify_column(table, &column, None, col_type.clone(), None)
            }
            AlterAction::ChangeColumn { old, new, col_type } => {
                self.exec_modify_column(table, old, Some(&new), col_type.clone(), None)
            }
        }
    }
}

mod aggregate;
mod cte;
mod index;
mod outer_refs;
mod subquery;
