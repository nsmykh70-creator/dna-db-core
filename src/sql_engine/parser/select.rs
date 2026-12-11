// SPDX-License-Identifier: AGPL-3.0-only
//! SELECT parsing: CTE heads (`WITH`), select tails, projections,
//! FROM/JOIN/WHERE/GROUP BY/HAVING/ORDER BY/LIMIT and select items.

use super::*;

impl SParser {
    /// `WITH name AS (SELECT ...) [, name2 AS (...)] body` (v3.6).
    pub(super) fn parse_cte(&mut self) -> Result<Stmt, String> {
        self.enter()?;
        // v4.2: `WITH RECURSIVE name AS (base UNION [ALL] recursive) body`.
        let recursive = self.kw("RECURSIVE");
        let mut ctes = Vec::new();
        loop {
            let name = self.ident()?;
            self.expect_kw("AS")?;
            self.expect(STok::LParen)?;
            if !self.kw("SELECT") {
                return Err("SQL: CTE body must be a SELECT (WITH name AS (SELECT ...))".into());
            }
            let def = self.parse_select_tail()?;
            self.expect(STok::RParen)?;
            ctes.push((name, def));
            if matches!(self.peek(), STok::Comma) {
                self.next();
                continue;
            }
            break;
        }
        let body = self.parse_stmt()?;
        self.leave();
        Ok(Stmt::Cte {
            ctes,
            recursive,
            body: Box::new(body),
        })
    }

    /// Body of a SELECT after the SELECT keyword has been consumed.
    /// v3.6: recognises a trailing `UNION [ALL] SELECT ...` and builds a
    /// compound statement (chained left-associatively).
    pub(super) fn parse_select_tail(&mut self) -> Result<Stmt, String> {
        let stmt = self.parse_select()?;
        if !self.kw("UNION") {
            return Ok(stmt);
        }
        let all = self.kw("ALL");
        // Peek WITHOUT consuming: parse_stmt handles SELECT/WITH itself
        // (consuming the keyword here swallowed the projection token).
        let next_is_select = matches!(self.peek(), STok::Ident(s) if s.eq_ignore_ascii_case("SELECT") || s.eq_ignore_ascii_case("WITH"));
        if !next_is_select {
            return Err("SQL: expected SELECT after UNION".into());
        }
        let right = self.parse_stmt()?;
        // ORDER BY / LIMIT / OFFSET parsed into the right-hand select belong
        // to the compound result (standard SQL set-operation semantics).
        let (order_by, limit, offset) = match &right {
            Stmt::Select {
                order_by,
                limit,
                offset,
                ..
            } => (order_by.clone(), *limit, *offset),
            _ => (Vec::new(), None, 0),
        };
        Ok(Stmt::Union {
            left: Box::new(stmt),
            right: Box::new(right),
            all,
            order_by,
            limit,
            offset,
        })
    }

    pub(super) fn parse_select(&mut self) -> Result<Stmt, String> {
        self.enter()?;
        let result = self.parse_select_inner();
        self.leave();
        result
    }

    pub(super) fn parse_select_inner(&mut self) -> Result<Stmt, String> {
        let mut projection = Vec::new();
        if matches!(self.peek(), STok::Star) {
            self.next();
            projection.push(SelectItem::Star);
        } else {
            // CMS edition: bare computed items with identical rendered names
            // (two identical literals — `SELECT 'ts', 'ts'`) must survive:
            // MySQL reports every occurrence, and INSERT..SELECT maps columns
            // positionally. The BTreeMap row model needs unique names, so
            // duplicates get a ` (N)` suffix (MariaDB-style disambiguation).
            let mut seen_computed: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            loop {
                let mut item = self.parse_select_item()?;
                if let SelectItem::Computed { expr, rendered } = &mut item {
                    if !seen_computed.insert(rendered.clone()) {
                        let mut n = 2usize;
                        while seen_computed.contains(&format!("{rendered} ({n})")) {
                            n += 1;
                        }
                        *rendered = format!("{rendered} ({n})");
                        seen_computed.insert(rendered.clone());
                        let _ = expr;
                    }
                }
                projection.push(item);
                if matches!(self.peek(), STok::Comma) {
                    self.next();
                } else {
                    break;
                }
            }
        }
        // v4.0: FROM-less SELECT (`SELECT (SELECT MAX(x) FROM t) AS mx`) —
        // the canonical way to evaluate scalar expressions / subqueries.
        // Everything else still requires FROM.
        // CMS edition: derived tables — `FROM ( SELECT … ) AS x` and
        // `JOIN ( SELECT … ) AS y` are materialised as statement-scoped
        // CTEs (same execution semantics, zero executor changes).
        let mut deriveds: Vec<(String, Stmt)> = Vec::new();
        let from = if matches!(self.peek(), STok::Ident(s) if s.eq_ignore_ascii_case("FROM")) {
            self.expect_kw("FROM")?;
            if matches!(self.peek(), STok::LParen) {
                // derived table: `( SELECT … ) [AS] alias`
                self.next();
                if !self.kw("SELECT") {
                    return Err("SQL: expected SELECT in derived table".into());
                }
                let sub = self.parse_select_tail()?;
                self.expect(STok::RParen)?;
                let alias = self
                    .maybe_alias()
                    .ok_or_else(|| "SQL: derived table requires an alias".to_string())?;
                deriveds.push((alias.clone(), sub));
                alias
            } else {
                self.ident()?
            }
        } else {
            String::new()
        };
        let from_alias = self.maybe_alias();
        let mut joins = Vec::new();
        loop {
            let join_type = if self.kw("INNER") {
                self.expect_kw("JOIN")?;
                JoinType::Inner
            } else if self.kw("LEFT") {
                self.kw("OUTER");
                self.expect_kw("JOIN")?;
                JoinType::Left
            } else if self.kw("RIGHT") {
                self.kw("OUTER");
                self.expect_kw("JOIN")?;
                JoinType::Right
            } else if self.kw("FULL") {
                self.kw("OUTER");
                self.expect_kw("JOIN")?;
                JoinType::Full
            } else if self.kw("JOIN") {
                JoinType::Inner
            } else {
                break;
            };
            let (jtable, jalias, jderived) = if matches!(self.peek(), STok::LParen) {
                // derived join table: `JOIN ( SELECT … ) [AS] alias`
                self.next();
                if !self.kw("SELECT") {
                    return Err("SQL: expected SELECT in derived join table".into());
                }
                let sub = self.parse_select_tail()?;
                self.expect(STok::RParen)?;
                let a = self
                    .maybe_alias()
                    .ok_or_else(|| "SQL: derived join table requires an alias".to_string())?;
                (a.clone(), Some(a.clone()), Some((a, sub)))
            } else {
                let t = self.ident()?;
                let a = self.maybe_alias();
                (t.clone(), a, None)
            };
            if let Some(d) = jderived {
                deriveds.push(d);
            }
            let table = jtable;
            // CMS edition: `USING (col)` — natural join shorthand for
            // ON a.col = b.col (WooCommerce term recount). Checked before
            // the mandatory ON keyword.
            if self.kw("USING") {
                self.expect(STok::LParen)?;
                let col = self.ident()?;
                self.expect(STok::RParen)?;
                joins.push(JoinSpec {
                    join_type,
                    table,
                    alias: jalias,
                    left_col: col.clone(),
                    right_col: col,
                    on_extra: Vec::new(),
                });
                continue;
            }
            self.expect_kw("ON")?;
            // WordPress always sends parenthesized join conditions:
            // ON (a.id = b.id) — accept the optional parens.
            let paren = matches!(self.peek(), STok::LParen);
            if paren {
                self.next();
            }
            // CMS edition (branch `cms-edition`): ON 1=1 marks a pure cross
            // join. The compat gate rewrites MySQL comma-FROM lists
            // (`FROM a, b WHERE …`) into `a INNER JOIN b ON 1=1`, keeping the
            // filter predicates in WHERE exactly like MySQL does.
            if matches!(self.peek(), STok::Int(1)) {
                let save = self.pos;
                self.next();
                if matches!(self.next(), STok::Eq) && matches!(self.next(), STok::Int(1)) {
                    if paren {
                        self.expect(STok::RParen)?;
                    }
                    joins.push(JoinSpec {
                        join_type,
                        table,
                        alias: jalias,
                        left_col: "1".to_string(),
                        right_col: "1".to_string(),
                        on_extra: Vec::new(),
                    });
                    continue;
                }
                self.pos = save;
            }
            // CMS edition: the ON predicate is parsed as a full expression.
            // A plain `col = col` equality drives the hash join; every other
            // conjunct of a compound ON (`a.x = b.y AND a.z = b.w`, column =
            // literal, …) rides in JoinSpec::on_extra. INNER joins apply the
            // extras as a post-join filter (equivalent to the old WHERE
            // fold); OUTER joins MUST evaluate them inside the ON match —
            // folding them into WHERE would drop the NULL-padded unmatched
            // rows (Drupal 11: `LEFT JOIN … ON e = uid AND p.langcode =
            // u.langcode AND p.deleted = 0`). Parens are handled by the
            // expression grammar itself.
            // parse_expr returns the whole top-level AND chain as one
            // Expr::And — split it into individual conjuncts first.
            fn split_conjuncts(e: Expr, out: &mut Vec<Expr>) {
                match e {
                    Expr::And(a, b) => {
                        split_conjuncts(*a, out);
                        split_conjuncts(*b, out);
                    }
                    other => out.push(other),
                }
            }
            let mut conjuncts = Vec::new();
            split_conjuncts(self.parse_expr()?, &mut conjuncts);
            while self.kw("AND") {
                split_conjuncts(self.parse_expr()?, &mut conjuncts);
            }
            let mut hash_pair: Option<(String, String)> = None;
            let mut extras: Vec<Expr> = Vec::new();
            for c in conjuncts {
                let simple = match &c {
                    Expr::Cmp {
                        op: CmpOp::Eq,
                        left,
                        right,
                    } => match (&**left, &**right) {
                        (Expr::Column(l), Expr::Column(r)) => Some((l.clone(), r.clone())),
                        _ => None,
                    },
                    _ => None,
                };
                if hash_pair.is_none() {
                    if let Some(pair) = simple {
                        hash_pair = Some(pair);
                        continue;
                    }
                }
                extras.push(c);
            }
            let (l, r) = hash_pair.unwrap_or(("1".to_string(), "1".to_string()));
            joins.push(JoinSpec {
                join_type,
                table,
                alias: jalias,
                left_col: l,
                right_col: r,
                on_extra: extras,
            });
            if paren {
                self.expect(STok::RParen)?;
            }
        }
        let mut where_clause = if self.kw("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        // NOTE: compound-ON conjuncts no longer fold into WHERE — they stay
        // in JoinSpec::on_extra so OUTER joins can hold them during the ON
        // match (see the join loop in the executor).
        let (group_by, grouping) = if self.kw("GROUP") {
            self.expect_kw("BY")?;
            // v4.2: set-based grouping — `GROUP BY ROLLUP (a, b)` /
            // `GROUP BY CUBE (a, b)` (standard SQL spellings).
            let set_head = matches!(
                self.peek(),
                STok::Ident(s)
                    if s.eq_ignore_ascii_case("ROLLUP") || s.eq_ignore_ascii_case("CUBE")
            );
            if set_head && matches!(self.peek_at(1), STok::LParen) {
                let cube =
                    matches!(self.peek(), STok::Ident(s) if s.eq_ignore_ascii_case("CUBE"));
                self.next();
                self.expect(STok::LParen)?;
                let mut cols = Vec::new();
                loop {
                    cols.push(self.ident()?);
                    if matches!(self.peek(), STok::Comma) {
                        self.next();
                    } else {
                        break;
                    }
                }
                self.expect(STok::RParen)?;
                let sets = if cube {
                    cube_sets(&cols)?
                } else {
                    rollup_sets(&cols)
                };
                (cols, sets)
            } else {
                let mut cols = Vec::new();
                loop {
                    let mut col = self.ident()?;
                    // qualified reference a.col — the qualifier is stripped.
                    if matches!(self.peek(), STok::Dot) {
                        self.next();
                        col = self.ident()?;
                    }
                    cols.push(col);
                    if matches!(self.peek(), STok::Comma) {
                        self.next();
                    } else {
                        break;
                    }
                }
                // v4.2: MySQL spelling `GROUP BY a, b WITH ROLLUP`.
                let grouping = if self.kw("WITH") {
                    self.expect_kw("ROLLUP")?;
                    rollup_sets(&cols)
                } else {
                    Vec::new()
                };
                (cols, grouping)
            }
        } else {
            (Vec::new(), Vec::new())
        };
        let having = if self.kw("HAVING") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let order_by = if self.kw("ORDER") {
            self.expect_kw("BY")?;
            let mut keys = Vec::new();
            loop {
                // order key: a column, or an aggregate call (COUNT(*) ...)
                let start = self.pos;
                let mut key = self.ident()?;
                // qualified reference `t.col` — the qualifier is stripped
                // (single-namespace row model), as in projections.
                if matches!(self.peek(), STok::Dot) {
                    self.next();
                    key = self.ident()?;
                }
                if matches!(self.peek(), STok::LParen) {
                    self.next();
                    let mut distinct = false;
                    if matches!(self.peek(), STok::Ident(d) if d.eq_ignore_ascii_case("DISTINCT")) {
                        self.next();
                        distinct = true;
                    }
                    let arg = if matches!(self.peek(), STok::Star) {
                        self.next();
                        None
                    } else {
                        Some(self.ident()?)
                    };
                    self.expect(STok::RParen)?;
                    key = render_agg_distinct(&key, arg.as_deref(), distinct);
                }
                // CMS edition: an arithmetic order key — `ORDER BY
                // meta_value+0 DESC` is the canonical WordPress/WooCommerce
                // numeric-sort idiom for varchar meta. Rewind and parse the
                // whole key as an expression; exec_select materialises it
                // per row before sorting and it emits no output column.
                // (Plain builds keep the original strict grammar: the key
                // ends here and the operator surfaces as trailing tokens.)
                else if cfg!(feature = "cms")
                    && (matches!(
                        self.peek(),
                        STok::Plus | STok::Minus | STok::Star | STok::Slash
                    ) || matches!(
                        // `ORDER BY CASE … END [DESC]` — Joomla's frontpage
                        // ordering sorts on a CASE expression; rewind and
                        // parse the whole key as an expression like the
                        // arithmetic idiom above.
                        self.peek(),
                        STok::Ident(w) if w.eq_ignore_ascii_case("WHEN")
                    ))
                {
                    self.pos = start;
                    let expr = self.parse_expr()?;
                    let rendered = expr.describe();
                    projection.push(SelectItem::OrderKeyOnly {
                        expr,
                        rendered: rendered.clone(),
                    });
                    key = rendered;
                }
                let asc = if self.kw("DESC") {
                    false
                } else {
                    self.kw("ASC");
                    true
                };
                keys.push((key, asc));
                if matches!(self.peek(), STok::Comma) {
                    self.next();
                } else {
                    break;
                }
            }
            keys
        } else {
            Vec::new()
        };
        let mut limit: Option<usize> = None;
        let mut offset: usize = 0;
        if self.kw("LIMIT") {
            match self.next() {
                STok::Int(i) => {
                    // MySQL pagination form `LIMIT offset, count` — WordPress
                    // (WP_Query) sends it everywhere; == LIMIT count OFFSET
                    // offset. Shared grammar in every build.
                    if matches!(self.peek(), STok::Comma) {
                        self.next();
                        offset = i as usize;
                        match self.next() {
                            STok::Int(c) => limit = Some(c as usize),
                            t => return Err(format!("SQL: LIMIT expects int, got {:?}", t)),
                        }
                    } else {
                        limit = Some(i as usize);
                    }
                }
                t => return Err(format!("SQL: LIMIT expects int, got {:?}", t)),
            }
        }
        if self.kw("OFFSET") {
            match self.next() {
                STok::Int(i) => offset = i as usize,
                t => return Err(format!("SQL: OFFSET expects int, got {:?}", t)),
            }
        }
        // MySQL row-locking tail: `FOR UPDATE` / `FOR SHARE` [OF …] [NOWAIT
        // | SKIP LOCKED]. The engine has no row-level locks yet (lock wait /
        // deadlock detection is CMS_EDITION_RU.md §4 item 2); inside the
        // gate's transaction buffer the statement is still correct, just
        // not serialized — accept and ignore (WooCommerce stock paths).
        // Grammar is shared: parsed (and deliberately ignored) in every
        // build, so SQL text does not depend on the feature mix.
        if self.kw("FOR") {
            if !(self.kw("UPDATE") || self.kw("SHARE")) {
                return Err("SQL: expected UPDATE or SHARE after FOR".into());
            }
            if self.kw("OF") {
                loop {
                    let _ = self.ident()?;
                    if matches!(self.peek(), STok::Comma) {
                        self.next();
                    } else {
                        break;
                    }
                }
            }
            if self.kw("NOWAIT") {
            } else if self.kw("SKIP") {
                self.kw("LOCKED");
            }
        }
        if matches!(self.peek(), STok::Semi) {
            self.next();
        }
        let stmt = Stmt::Select {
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
        };
        if deriveds.is_empty() {
            Ok(stmt)
        } else {
            Ok(Stmt::Cte {
                ctes: deriveds,
                recursive: false,
                body: Box::new(stmt),
            })
        }
    }

    /// One projection item: `*`, a plain column, an aggregate call, a window
    /// function, a scalar subquery or an arithmetic expression
    /// (`total_usd * 2 AS doub`).
    pub(super) fn parse_select_item(&mut self) -> Result<SelectItem, String> {
        if matches!(self.peek(), STok::Star) {
            self.next();
            return Ok(SelectItem::Star);
        }
        // CMS edition: `t.*` — every column of one FROM/JOIN table
        // (expanded at execution against the alias → table map).
        if let STok::Ident(qual) = self.peek().clone() {
            if matches!(self.peek_at(1), STok::Dot) && matches!(self.peek_at(2), STok::Star) {
                self.next();
                self.next();
                self.next();
                return Ok(SelectItem::AliasStar(qual));
            }
        }
        // v3.6: scalar subquery `(SELECT ...) [AS alias]`.
        if matches!(self.peek(), STok::LParen)
            && matches!(self.peek_at(1), STok::Ident(s) if s.eq_ignore_ascii_case("SELECT"))
        {
            self.next(); // (
            if !self.kw("SELECT") {
                return Err("SQL: expected SELECT in scalar subquery".into());
            }
            let sub = self.parse_select_tail()?;
            self.expect(STok::RParen)?;
            let alias = self.maybe_as_alias()?;
            let canonical = render_select_sql(&sub);
            let rendered = alias.unwrap_or_else(|| format!("({})", canonical));
            return Ok(SelectItem::ScalarSub {
                stmt: Box::new(sub),
                canonical,
                rendered,
            });
        }
        // v3.6: window functions `ROW_NUMBER()/RANK()/DENSE_RANK() OVER (...)`;
        // v4.2 also accepts aggregates as window functions (`SUM(x) OVER
        // (...)`) — an aggregate call followed by OVER is a window, anything
        // else stays a plain aggregate (the parser backtracks to try it).
        if let STok::Ident(s) = self.peek().clone() {
            if matches!(self.peek_at(1), STok::LParen) {
                if WindowFunc::from_name(&s).is_some() {
                    let func = WindowFunc::from_name(&s).unwrap();
                    self.next();
                    self.next(); // (
                    self.expect(STok::RParen)?;
                    self.expect_kw("OVER")?;
                    let (partition, order, frame) = self.parse_over_spec()?;
                    let alias = self.maybe_as_alias()?;
                    let canonical = render_window(&func, &partition, &order, frame);
                    let rendered = alias.unwrap_or_else(|| canonical.clone());
                    return Ok(SelectItem::Window {
                        func,
                        partition,
                        order,
                        frame,
                        canonical,
                        rendered,
                    });
                }
                if AggFunc::from_name(&s).is_ok() {
                    let save = self.pos;
                    let func = AggFunc::from_name(&s).unwrap();
                    self.next();
                    self.next(); // (
                    // A qualified reference (`SUM(m.val)`) or a general
                    // expression argument (`SUM(CASE WHEN … END)`) is the CMS
                    // aggregate branch's job — rewind so it parses the full
                    // grammar; plain columns, `*` and nested aggregates stay
                    // on the window path.
                    let mut rewind = false;
                    let arg = if matches!(self.peek(), STok::Star) {
                        self.next();
                        None
                    } else if matches!(self.peek_at(1), STok::Dot) {
                        rewind = true;
                        None
                    } else {
                        let first = self.ident()?;
                        // v4.2: nested aggregate `SUM(SUM(x)) OVER (...)` —
                        // the inner aggregate names the canonical key that
                        // the grouped rows carry when windows run over a
                        // GROUP BY result (standard SQL spelling).
                        if matches!(self.peek(), STok::LParen) {
                            if AggFunc::from_name(&first).is_ok() {
                                self.next(); // (
                                let inner = if matches!(self.peek(), STok::Star) {
                                    self.next();
                                    None
                                } else {
                                    Some(self.ident()?)
                                };
                                self.expect(STok::RParen)?;
                                Some(render_agg(&first, inner.as_deref()))
                            } else {
                                return Err(format!(
                                    "SQL: unsupported window argument '{}(...)' (column or aggregate expected)",
                                    first
                                ));
                            }
                        } else if matches!(self.peek(), STok::RParen) {
                            Some(first)
                        } else {
                            // Expression argument (`SUM(price * 2)`) — the
                            // CMS aggregate branch owns the full grammar.
                            rewind = true;
                            None
                        }
                    };
                    if rewind {
                        self.pos = save;
                    } else {
                        self.expect(STok::RParen)?;
                        if self.kw("OVER") {
                            let (partition, order, frame) = self.parse_over_spec()?;
                            let wfunc = WindowFunc::Agg { func, arg };
                            let alias = self.maybe_as_alias()?;
                            let canonical = render_window(&wfunc, &partition, &order, frame);
                            let rendered = alias.unwrap_or_else(|| canonical.clone());
                            return Ok(SelectItem::Window {
                                func: wfunc,
                                partition,
                                order,
                                frame,
                                canonical,
                                rendered,
                            });
                        }
                        // Not a window: rewind and let the aggregate branch parse it.
                        self.pos = save;
                    }
                }
            }
        }
        // CMS edition: `EXISTS (SELECT …)` as a projection item — boolean
        // subquery (WooCommerce lookup_table_has_data: SELECT EXISTS (SELECT
        // 1 FROM wp_wc_product_attributes_lookup)).
        if let STok::Ident(s) = self.peek().clone() {
            if s.eq_ignore_ascii_case("EXISTS") && matches!(self.peek_at(1), STok::LParen) {
                self.next();
                self.expect(STok::LParen)?;
                if !self.kw("SELECT") {
                    return Err("SQL: EXISTS requires a SELECT subquery".into());
                }
                let sub = self.parse_select_tail()?;
                self.expect(STok::RParen)?;
                let canonical = format!("EXISTS ({})", render_select_sql(&sub));
                let alias = self.maybe_as_alias()?;
                let rendered = alias.unwrap_or_else(|| canonical.clone());
                return Ok(SelectItem::Computed {
                    expr: Expr::Exists {
                        stmt: Box::new(sub),
                        negated: false,
                    },
                    rendered,
                });
            }
        }
        // aggregate call: COUNT(*) / SUM(col) — recognised before the general
        // expression path so `COUNT(*)` never parses as multiplication.
        if let STok::Ident(s) = self.peek().clone() {
            if matches!(self.peek_at(1), STok::LParen) && AggFunc::from_name(&s).is_ok() {
                self.next();
                self.next(); // (
                let mut distinct = false;
                if matches!(self.peek(), STok::Ident(d) if d.eq_ignore_ascii_case("DISTINCT")) {
                    self.next();
                    distinct = true;
                }
                let arg = if matches!(self.peek(), STok::Star) {
                    self.next();
                    None
                } else {
                    // CMS edition: qualified aggregate arguments —
                    // SUM(postmeta.meta_value) — the qualifier is stripped
                    // (single-namespace row model, like GROUP BY t.col).
                    let is_plain = match (self.peek(), self.peek_at(1)) {
                        (STok::Ident(_), STok::RParen) => true,
                        (STok::Ident(_), STok::Dot) => {
                            matches!(self.peek_at(2), STok::Ident(_))
                                && matches!(self.peek_at(3), STok::RParen)
                        }
                        _ => false,
                    };
                    if is_plain {
                        let mut col = self.ident()?;
                        if matches!(self.peek(), STok::Dot) {
                            self.next();
                            col = self.ident()?;
                        }
                        Some(col)
                    } else {
                        // Expression argument — `SUM(CASE WHEN … END)`,
                        // `AVG(a.x + a.y)` (Joomla's admin dashboard counts).
                        // The caller receives AggOverExpr: the executor
                        // materialises the expression per row under its
                        // rendered name and aggregates over that column.
                        let expr = self.parse_or()?;
                        let arg_name = expr.describe();
                        self.expect(STok::RParen)?;
                        if distinct {
                            return Err(
                                "SQL: DISTINCT aggregate requires a column argument".into()
                            );
                        }
                        let func = AggFunc::from_name(&s)?;
                        let canonical = render_agg_distinct(&s, Some(&arg_name), false);
                        let alias = self.maybe_as_alias()?;
                        let rendered = alias.unwrap_or_else(|| canonical.clone());
                        return Ok(SelectItem::AggOverExpr {
                            expr,
                            arg_name,
                            func,
                            rendered,
                            canonical,
                        });
                    }
                };
                self.expect(STok::RParen)?;
                if distinct && arg.is_none() {
                    return Err("SQL: DISTINCT aggregate requires a column argument".into());
                }
                let func = AggFunc::from_name(&s)?;
                let canonical = render_agg_distinct(&s, arg.as_deref(), distinct);
                let alias = self.maybe_as_alias()?;
                let rendered = alias.clone().unwrap_or_else(|| canonical.clone());
                return Ok(SelectItem::Agg {
                    func,
                    arg,
                    rendered,
                    canonical,
                });
            }
        }
        let expr = self.parse_operand()?;
        match expr {
            Expr::Column(source) => {
                // Qualified reference t.col — the qualifier is stripped
                // (single-namespace row model), as in ORDER BY / GROUP BY.
                let mut source = source;
                if matches!(self.peek(), STok::Dot) {
                    self.next();
                    source = self.ident()?;
                }
                let alias = self.maybe_as_alias()?;
                Ok(SelectItem::Column { source, alias })
            }
            other => {
                let alias = self.maybe_as_alias()?;
                let rendered = alias.unwrap_or_else(|| other.describe());
                Ok(SelectItem::Computed {
                    expr: other,
                    rendered,
                })
            }
        }
    }

    /// Optional `AS alias` / bare alias after an item.
    pub(super) fn maybe_as_alias(&mut self) -> Result<Option<String>, String> {
        if self.kw("AS") {
            return self.ident().map(Some);
        }
        // bare alias (SELECT COUNT(*) c) — an identifier that starts a new
        // clause only if it is a keyword.
        if let STok::Ident(s) = self.peek() {
            let lower = s.to_ascii_lowercase();
            if !matches!(
                lower.as_str(),
                "from"
                    | "where"
                    | "group"
                    | "having"
                    | "order"
                    | "limit"
                    | "offset"
                    | "join"
                    | "inner"
                    | "left"
                    | "right"
                    | "full"
                    | "outer"
                    | "on"
                    | "and"
                    | "or"
                    | "asc"
                    | "desc"
                    | "union"
                    | "all"
                    | "over"
            ) {
                return Ok(Some(self.ident()?));
            }
        }
        Ok(None)
    }

}

impl SParser {
    /// v4.2: the body of an `OVER (...)` clause: PARTITION BY, ORDER BY and
    /// an optional ROWS/RANGE frame.
    fn parse_over_spec(
        &mut self,
    ) -> Result<(Vec<String>, Vec<(String, bool)>, Option<WindowFrame>), String> {
        self.expect(STok::LParen)?;
        let mut partition = Vec::new();
        if self.kw("PARTITION") {
            self.expect_kw("BY")?;
            loop {
                partition.push(self.parse_window_ref()?);
                if matches!(self.peek(), STok::Comma) {
                    self.next();
                } else {
                    break;
                }
            }
        }
        let mut order = Vec::new();
        if self.kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                let col = self.parse_window_ref()?;
                let asc = if self.kw("DESC") {
                    false
                } else {
                    self.kw("ASC");
                    true
                };
                order.push((col, asc));
                if matches!(self.peek(), STok::Comma) {
                    self.next();
                } else {
                    break;
                }
            }
        }
        let frame = if self.kw("ROWS") {
            Some(self.parse_frame(false)?)
        } else if self.kw("RANGE") {
            Some(self.parse_frame(true)?)
        } else {
            None
        };
        self.expect(STok::RParen)?;
        Ok((partition, order, frame))
    }

    /// One reference inside PARTITION BY / ORDER BY of a window: a plain
    /// column, or an aggregate call rendered canonically — `OVER (ORDER BY
    /// SUM(amount))` references the aggregate key that the grouped row
    /// carries when windows run over a GROUP BY result.
    fn parse_window_ref(&mut self) -> Result<String, String> {
        let name = self.ident()?;
        if matches!(self.peek(), STok::LParen) {
            if AggFunc::from_name(&name).is_ok() {
                self.next(); // (
                let arg = if matches!(self.peek(), STok::Star) {
                    self.next();
                    None
                } else {
                    Some(self.ident()?)
                };
                self.expect(STok::RParen)?;
                return Ok(render_agg(&name, arg.as_deref()));
            }
            return Err(format!(
                "SQL: unsupported OVER reference '{}(...)' (column or aggregate expected)",
                name
            ));
        }
        Ok(name)
    }

    /// v4.2: a ROWS/RANGE frame after the unit keyword was consumed.
    /// `RANGE` accepts only UNBOUNDED PRECEDING / CURRENT ROW /
    /// UNBOUNDED FOLLOWING bounds (value-offset RANGE frames are a
    /// documented gap); `ROWS` accepts the full grammar.
    fn parse_frame(&mut self, is_range: bool) -> Result<WindowFrame, String> {
        let (start, end) = if self.kw("BETWEEN") {
            let s = self.parse_frame_bound()?;
            self.expect_kw("AND")?;
            let e = self.parse_frame_bound()?;
            (s, e)
        } else {
            // Shorthand `ROWS <bound>` == BETWEEN UNBOUNDED PRECEDING AND <bound>.
            (FrameBound::UnboundedPreceding, self.parse_frame_bound()?)
        };
        if is_range {
            let ok = matches!(
                start,
                FrameBound::UnboundedPreceding | FrameBound::CurrentRow
            ) && matches!(
                end,
                FrameBound::UnboundedFollowing | FrameBound::CurrentRow
            );
            if !ok {
                return Err(
                    "SQL: RANGE frames support only UNBOUNDED PRECEDING, CURRENT ROW and UNBOUNDED FOLLOWING bounds (use ROWS for value offsets)"
                        .into(),
                );
            }
        }
        // Frame sanity: start must not lie after end.
        let bad = matches!(
            (start, end),
            (FrameBound::CurrentRow, FrameBound::Preceding(_))
                | (FrameBound::Following(_), FrameBound::Preceding(_))
                | (FrameBound::Following(_), FrameBound::CurrentRow)
                | (FrameBound::UnboundedFollowing, _)
        ) || match (start, end) {
            (FrameBound::Preceding(a), FrameBound::Preceding(b)) => a < b,
            (FrameBound::Following(a), FrameBound::Following(b)) => a > b,
            _ => false,
        };
        if bad {
            return Err("SQL: window frame start must not come after its end".into());
        }
        Ok(WindowFrame { start, end })
    }

    /// One frame bound: UNBOUNDED PRECEDING/FOLLOWING, n PRECEDING/FOLLOWING
    /// (n >= 0) or CURRENT ROW.
    fn parse_frame_bound(&mut self) -> Result<FrameBound, String> {
        if self.kw("UNBOUNDED") {
            if self.kw("PRECEDING") {
                return Ok(FrameBound::UnboundedPreceding);
            }
            if self.kw("FOLLOWING") {
                return Ok(FrameBound::UnboundedFollowing);
            }
            return Err("SQL: expected PRECEDING or FOLLOWING after UNBOUNDED".into());
        }
        if self.kw("CURRENT") {
            self.expect_kw("ROW")?;
            return Ok(FrameBound::CurrentRow);
        }
        if let STok::Int(n) = self.peek().clone() {
            self.next();
            if n < 0 {
                return Err("SQL: frame offset must be non-negative".into());
            }
            if self.kw("PRECEDING") {
                return Ok(FrameBound::Preceding(n));
            }
            if self.kw("FOLLOWING") {
                return Ok(FrameBound::Following(n));
            }
            return Err("SQL: expected PRECEDING or FOLLOWING after frame offset".into());
        }
        Err("SQL: expected frame bound (UNBOUNDED PRECEDING/FOLLOWING, n PRECEDING/FOLLOWING, CURRENT ROW)".into())
    }
}
