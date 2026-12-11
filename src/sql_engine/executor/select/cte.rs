// SPDX-License-Identifier: AGPL-3.0-only
//! CTE and UNION execution plus the live-CTE registry probe.
//! v4.2: `WITH RECURSIVE` — iterative materialisation with delta rounds.

use super::*;

impl SqlEngine {
    pub(crate) fn exec_cte(
        &self,
        ctes: Vec<(String, Stmt)>,
        recursive: bool,
        body: Stmt,
        tx: &mut Option<SqlTxBuffer>,
    ) -> Result<
        (
            Vec<String>,
            Vec<BTreeMap<String, Value>>,
            String,
            Option<String>,
        ),
        String,
    > {
        let mut plan = String::from("CTE(");
        {
            let mut store = self.cte_store.lock().unwrap();
            if !store.is_empty() {
                return Err("SQL: nested WITH statements are not supported".into());
            }
        }
        // Execute each CTE body WITHOUT holding the store lock: statement
        // execution reads tables through read_table_rows(), which locks the
        // same store (std Mutex is not reentrant — holding it here used to
        // deadlock on the very first CTE that touched any table).
        for (name, def) in &ctes {
            if self.get_schema(name).is_some() {
                return Err(format!(
                    "SQL: CTE name '{}' conflicts with an existing table",
                    name
                ));
            }
            // v4.2: `WITH RECURSIVE name AS (base UNION [ALL] recursive)` —
            // iterative materialisation per recursive CTE; the recursive
            // side sees only the previous round's rows (delta semantics).
            let (cols, rows) = if recursive {
                self.exec_recursive_cte(name, def, &mut plan)?
            } else {
                let (cols, rows, _cplan, _) = self.exec_stmt(def.clone(), &mut None)?;
                (cols, rows)
            };
            let mut store = self.cte_store.lock().unwrap();
            if store.contains_key(name) {
                return Err(format!("SQL: duplicate CTE name '{}'", name));
            }
            plan.push_str(&format!("{}[{} rows] ", name, rows.len()));
            store.insert(name.clone(), (cols, rows));
        }
        plan.push_str(")");
        let result = self.exec_stmt(body, tx);
        // Statement-scoped: whatever happens, the CTE data does not outlive it.
        self.cte_store.lock().unwrap().clear();
        let (columns, rows, body_plan, message) = result?;
        plan.push_str(&body_plan);
        Ok((columns, rows, plan, message))
    }

    fn exec_recursive_cte(
        &self,
        name: &str,
        def: &Stmt,
        plan: &mut String,
    ) -> Result<(Vec<String>, Vec<BTreeMap<String, Value>>), String> {
        const MAX_RECURSIVE_ITERATIONS: usize = 10_000;
        const MAX_RECURSIVE_ROWS: usize = 1_000_000;
        let Stmt::Union {
            left,
            right,
            all,
            ..
        } = def
        else {
            return Err(format!(
                "SQL: recursive CTE '{}' must be `WITH RECURSIVE name AS (base UNION [ALL] recursive)`",
                name
            ));
        };
        let fingerprint = |row: &BTreeMap<String, Value>| -> Vec<u8> {
            crate::relational::RowCodec::encode(
                &row.iter().map(|(k, v)| (k.clone(), v.clone())).collect::<Vec<_>>(),
            )
        };
        // Base term: evaluated once, must not reference the CTE itself (the
        // store is empty at this point, so a self-reference is a clean
        // "relation does not exist" error from the engine).
        let (base_cols, base_rows, _, _) = self.exec_stmt((**left).clone(), &mut None)?;
        let mut acc: Vec<BTreeMap<String, Value>> = Vec::with_capacity(base_rows.len());
        let mut seen: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
        for row in base_rows {
            if !*all {
                let fp = fingerprint(&row);
                if !seen.insert(fp) {
                    continue;
                }
            }
            acc.push(row);
        }
        let mut delta = acc.clone();
        let mut iterations = 0usize;
        loop {
            iterations += 1;
            if iterations > MAX_RECURSIVE_ITERATIONS {
                self.cte_store.lock().unwrap().remove(name);
                return Err(format!(
                    "SQL: recursive CTE '{}' exceeded {} iterations (cyclic recursion?)",
                    name, MAX_RECURSIVE_ITERATIONS
                ));
            }
            // Publish ONLY the previous round's rows for this round.
            {
                let mut store = self.cte_store.lock().unwrap();
                store.insert(name.to_string(), (Vec::new(), std::mem::take(&mut delta)));
            }
            let (_, new_rows, _, _) = self.exec_stmt((**right).clone(), &mut None)?;
            delta = Vec::new();
            for row in new_rows {
                if !*all {
                    let fp = fingerprint(&row);
                    if !seen.contains(&fp) {
                        seen.insert(fp);
                        delta.push(row);
                    }
                } else {
                    delta.push(row);
                }
            }
            if delta.is_empty() {
                break;
            }
            if acc.len() + delta.len() > MAX_RECURSIVE_ROWS {
                self.cte_store.lock().unwrap().remove(name);
                return Err(format!(
                    "SQL: recursive CTE '{}' produced more than {} rows",
                    name, MAX_RECURSIVE_ROWS
                ));
            }
            acc.extend(delta.iter().cloned());
        }
        // Leave the store clean: the caller publishes the full result set.
        self.cte_store.lock().unwrap().remove(name);
        Ok((base_cols, acc))
    }

    pub(crate) fn exec_union(
        &self,
        left: Stmt,
        right: Stmt,
        all: bool,
        order_by: Vec<(String, bool)>,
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
        let (lcols, mut lrows, lplan, _) = self.exec_select_stmt(&left)?;
        let (rcols, rrows, rplan, _) = self.exec_select_stmt(&right)?;
        if lcols.len() != rcols.len() {
            return Err(format!(
                "SQL: UNION requires the same number of columns ({} vs {})",
                lcols.len(),
                rcols.len()
            ));
        }
        // Standard SQL: output column names come from the FIRST select.
        // Right rows carry their own names — rename positionally so the
        // combined result set is homogeneous (UNION of `SELECT username`
        // and `SELECT status` must not produce mixed column keys). The
        // mapping goes by NAME (field name -> its projection position ->
        // left name), not by iteration order: BTreeMap rows iterate in
        // alphabetical key order, which does not necessarily match the
        // projection order of either side.
        let rename: std::collections::HashMap<&str, &String> = rcols
            .iter()
            .zip(lcols.iter())
            .map(|(r, l)| (r.as_str(), l))
            .collect();
        let renamed = rrows
            .into_iter()
            .map(|row| {
                let mut out = std::collections::BTreeMap::new();
                for (k, v) in row {
                    let name = rename.get(k.as_str()).cloned().unwrap_or(&k);
                    out.insert(name.clone(), v);
                }
                out
            })
            .collect::<Vec<_>>();
        let _ = rcols;
        let mut plan = format!(
            "Union({}) [ {} | {} ]",
            if all { "ALL" } else { "DISTINCT" },
            lplan,
            rplan
        );
        lrows.extend(renamed);
        if !all {
            // Dedup by the canonical encoding of every field.
            let mut seen: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
            lrows.retain(|row| {
                let mut key = Vec::new();
                for (k, v) in row.iter() {
                    key.extend_from_slice(k.as_bytes());
                    key.push(0);
                    key.extend_from_slice(&encode_index_value(v));
                    key.push(0);
                }
                seen.insert(key)
            });
        }
        // Top-level ORDER BY / LIMIT / OFFSET.
        if !order_by.is_empty() {
            plan.push_str(&format!(
                " -> Sort({})",
                order_by
                    .iter()
                    .map(|(k, asc)| format!("{} {}", k, if *asc { "ASC" } else { "DESC" }))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            lrows.sort_by(|a, b| {
                for (key, asc) in &order_by {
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
        if offset > 0 {
            lrows.drain(0..offset.min(lrows.len()));
        }
        if let Some(n) = limit {
            lrows.truncate(n);
        }
        let columns: Vec<String> = lrows
            .first()
            .map(|r| r.keys().cloned().collect())
            .unwrap_or_default();
        let n = lrows.len();
        Ok((
            columns,
            lrows,
            plan,
            Some(format!(
                "{} row(s) after UNION {}",
                n,
                if all { "ALL" } else { "DISTINCT" }
            )),
        ))
    }

    pub(crate) fn cte_contains(&self, name: &str) -> bool {
        self.cte_store.lock().unwrap().contains_key(name)
    }
}
