use std::borrow::Cow;
use std::marker::PhantomData;

use crate::lexer::{Placeholder, QueryLexer, Token};
use crate::QueryArgument;
use crate::{Cursor, OrderByClause, QueryDialect, Value, WhereClause};

/// What splicing can fail at.
///
/// Flat, and every variant is reachable from
/// [`compose`](QueryComposer::compose) — a caller matching exhaustively is
/// never handling a case this crate can't produce there. That's why the
/// clause types' own errors aren't wrapped here: `compose` can raise
/// exactly one of [`CursorError`](crate::CursorError)'s variants and none
/// of [`OrderByClauseError`](crate::OrderByClauseError)'s, so wrapping
/// them would hand the caller cases that can't occur. They stay what
/// `Cursor` and `OrderByClause` raise when *they* are asked to do
/// something.
///
/// Ordered by descending scope: the two faults about the whole statement,
/// then the cursor's disagreement with it, then the lexical detail.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A query references more (or fewer) placeholders than the values
    /// bound for them.
    ///
    /// Checked rather than assumed because everything downstream depends
    /// on it: a fragment is shifted past the highest placeholder number
    /// ahead of it, and every placeholder is resolved by *index* into the
    /// value list. Those two agree only when the placeholders a query
    /// uses are exactly `$1..$n` for `n` bound values — so a base query
    /// that reaches for `$3` with two values bound would otherwise splice
    /// its fragment on top of a number already in use, and bind the wrong
    /// value to it rather than failing.
    #[error(
        "query references {placeholders} placeholder(s), but {arguments} argument(s) are bound"
    )]
    BindMismatch {
        /// Number of placeholders referenced by the query.
        placeholders: usize,
        /// Number of bound arguments supplied.
        arguments: usize,
    },

    /// A clause was set, but the base query has no slot to splice it
    /// into.
    ///
    /// The mirror of a slot with nothing to put in it, which is dropped
    /// rather than reported — the asymmetry is deliberate. An empty filter
    /// is the ordinary case and means "no filter"; a filter with nowhere
    /// to go means the query and the code disagree about what the query
    /// supports. Silently dropping it is how a
    /// [`Cursor`] ends up returning page one forever.
    #[error("a {name} clause was set, but the base query has no /* query.{name} */ slot")]
    MissingSlot {
        /// The missing slot name (e.g. `"where"` or `"order_by"`).
        name: &'static str,
    },

    /// The query's `order_by` or filter doesn't match the one the
    /// [`Cursor`] passed to [`QueryComposer::with_cursor`] was issued
    /// under — almost always means the client changed their sort or their
    /// filter between the request that issued the page token and the one
    /// using it, which AIP-158 forbids.
    ///
    /// An explicit `order_by` must equal the cursor's
    /// [`to_order_by_clause`](Cursor::to_order_by_clause); the
    /// [`push_where`](QueryComposer::push_where) clauses must be the ones
    /// given to its [`with_filter`](Cursor::with_filter), in the same order
    /// — no clauses at all only matches a cursor with no filter.
    #[error("order_by or filter doesn't match the one the cursor was issued under")]
    CursorMismatch,

    /// A base query for a `?`-style dialect contains a numbered `$N`
    /// placeholder.
    ///
    /// Rejected rather than passed through: SQLite would read `$1` as a
    /// *named* parameter (`$` plus an identifier) and never fill it from
    /// a positional bind, and MySQL rejects it outright. Neither failure
    /// is one this crate should let through quietly, and no sqlc-generated
    /// query for these dialects produces one.
    #[error("base query uses the numbered placeholder ${number}, but this dialect's is `?`")]
    UnsupportedPlaceholder {
        /// The `$N` placeholder number encountered.
        number: usize,
    },
}

/// [`QueryComposer::compose`]'s output: SQL text with every slot
/// spliced in, plus the flat bind-value list in the same order the final
/// placeholders reference them — a complete, executable SQL statement
/// (text + parameters), which is what "statement" names here rather than
/// "fragment": unlike [`WhereClause`]/[`OrderByClause`], this isn't a
/// piece spliced into something larger, it's the whole thing.
#[derive(Debug)]
pub struct QueryStatement<DB: sqlx::Database> {
    sql: String,
    arguments: Vec<QueryArgument<DB>>,
}

impl<DB: sqlx::Database> QueryStatement<DB> {
    /// This statement's SQL text, slots already spliced in.
    #[must_use]
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// The arguments `sql()`'s placeholders reference, in the order they
    /// reference them.
    ///
    /// One per placeholder *occurrence*, not per value: on a `?` dialect a
    /// number referenced twice produces two entries. Use
    /// [`QueryArgument::value`] to look inside one — it answers `None` for
    /// anything bound through [`QueryComposer::bind`], which the composer
    /// never sees the value of.
    #[must_use]
    pub fn arguments(&self) -> &[QueryArgument<DB>] {
        &self.arguments
    }
}

/// Splices a [`WhereClause`] and an [`OrderByClause`] into
/// `/* query.<name> */` slots in a static SQL template — the
/// `pgx-contrib/pgxquery` port. `sql` is never parsed structurally, only
/// scanned once for its own slots; it may contain any syntax
/// the target driver accepts.
pub struct QueryComposer<'a, DB: QueryDialect> {
    sql: Cow<'a, str>,
    arguments: Vec<QueryArgument<DB>>,
    where_by: Vec<WhereClause>,
    order_by: Vec<OrderByClause>,
    cursor: Option<Cursor>,
    _dialect: PhantomData<fn() -> DB>,
}

impl<'a, DB: QueryDialect> QueryComposer<'a, DB> {
    /// Starts composing `sql` — a base query the caller already wrote,
    /// containing zero or more `/* query.where */`/`/* query.order_by */`
    /// slots. `sql` is never parsed structurally, so it may
    /// contain any syntax the target driver accepts; only its own
    /// slots are ever touched, and only once, by
    /// [`compose`](Self::compose)/[`build`](Self::build).
    #[must_use]
    pub fn new(sql: impl Into<Cow<'a, str>>) -> Self {
        QueryComposer {
            sql: sql.into(),
            arguments: Vec::new(),
            where_by: Vec::new(),
            order_by: Vec::new(),
            cursor: None,
            _dialect: PhantomData,
        }
    }

    /// Anything sqlx can encode, for one of the base query's own
    /// placeholders — a `uuid::Uuid`, a `serde_json::Value`, a
    /// `#[derive(sqlx::Type)]` newtype.
    ///
    /// The composer never sees the value, so
    /// [`compose`](Self::compose) can't show it back and
    /// [`QueryArgument::value`] answers `None` for it. When the value is
    /// one of [`Value`]'s kinds,
    /// [`bind_value`](Self::bind_value) keeps it visible.
    pub fn bind<T>(&mut self, value: T) -> &mut Self
    where
        T: sqlx::Encode<'static, DB> + sqlx::Type<DB> + Send + 'static,
    {
        self.arguments.push(QueryArgument::Opaque(Box::new(value)));
        self
    }

    /// A scalar for one of the base query's own placeholders, filled in
    /// declaration order: the first call is the base query's `$1` (or
    /// first `?`), the second is `$2`, and so on.
    pub fn bind_value(&mut self, value: impl Into<Value>) -> &mut Self {
        self.arguments.push(QueryArgument::Value(value.into()));
        self
    }

    /// Applies a keyset pagination [`Cursor`]. Its `to_where_clause()` is
    /// AND-ed in alongside anything passed to
    /// [`push_where`](Self::push_where) (a filter and pagination both
    /// apply — neither silently replaces the other). Its
    /// `to_order_by_clause()` doesn't have to be repeated: if
    /// [`push_order_by`](Self::push_order_by) is left unset, the cursor's is
    /// used directly; if it *is* set, [`compose`](Self::compose) checks the
    /// two match, since a mismatch almost always means the client's sort
    /// changed between the request that issued this cursor and this one.
    /// The same goes for the filter, always: the `push_where` clauses must
    /// be the ones the cursor was given with
    /// [`with_filter`](Cursor::with_filter).
    /// Only one cursor makes sense per query, so unlike `push_where`/
    /// `push_order_by` this doesn't accumulate — a second call replaces the
    /// first.
    ///
    /// The [empty](Cursor::is_empty) cursor — the first page's — is no
    /// cursor: nothing is AND-ed in, and there is no ordering to check an
    /// explicit one against.
    pub fn with_cursor(&mut self, cursor: Cursor) -> &mut Self {
        self.cursor = (!cursor.is_empty()).then_some(cursor);
        self
    }

    /// Splices onto `/* query.where */`. Accepts anything that converts
    /// into [`WhereClause`] — `sqlx-query-cel`'s `Filter`, a `WhereClause`
    /// built by hand, or anything else WHERE-shaped. Accumulates: each
    /// call ANDs its value onto whatever's already there (e.g. an
    /// always-present tenant-scoping condition, then a client-supplied
    /// filter) rather than replacing it, and if
    /// [`with_cursor`](Self::with_cursor) is also set, that's AND-ed in
    /// too — see [`compose`](Self::compose).
    pub fn push_where(&mut self, filter: impl Into<WhereClause>) -> &mut Self {
        self.where_by.push(filter.into());
        self
    }

    /// Splices onto `/* query.order_by */`. Accepts anything that converts
    /// into [`OrderByClause`]. Accumulates like
    /// [`push_where`](Self::push_where), but as tie-breakers in call
    /// order rather than an AND — "sort by the first call, **then** by
    /// the second" (see [`OrderByClause::then`]) — since ORDER BY is a
    /// sequence, not a boolean combination.
    pub fn push_order_by(&mut self, order_by: impl Into<OrderByClause>) -> &mut Self {
        self.order_by.push(order_by.into());
        self
    }

    /// Splices `compose_where`'s and `compose_order_by`'s output (both
    /// private helpers below) into their slots, returning the final
    /// SQL text and the bind-value list in the order the final
    /// placeholders reference them.
    ///
    /// Everything is numbered on the way through, whatever the dialect.
    /// A `?` can't be written down before its position in the finished
    /// statement is known — and a fragment's position isn't known until
    /// it has been spliced, which is *after* it was built. So for a
    /// `?`-style dialect the base query's `?` placeholders are numbered first
    /// (`?` → `$1`, `$2`, ... in textual order), everything is composed as
    /// if it were PostgreSQL, and the numbering is converted back to `?`
    /// in one final pass. That last pass is what makes the value list
    /// come out in *textual* order rather than base-then-fragments: a
    /// slot ahead of the base query's own `?` binds ahead of it too.
    ///
    /// The conversion emits one value per *reference*, not per value, so a
    /// number used twice (a [`Cursor`]'s tuple comparison reuses each
    /// boundary value) becomes two `?`s and two copies of the value —
    /// which is the thing a numbered placeholder can express and a bare
    /// bare `?` can't.
    ///
    /// For PostgreSQL both extra passes are skipped and the output is
    /// what it always was.
    ///
    /// A slot whose value is absent, or whose value rendered to an
    /// empty string, is dropped entirely (including its captured
    /// connective/separator). A slot name that isn't `where` or
    /// `order_by` is also dropped — this matches pgxquery's handling of
    /// an unrecognized `query.<name>`.
    ///
    /// # Errors
    ///
    /// [`Error::CursorMismatch`] if a cursor is set and an explicit
    /// `order_by`, or the `push_where` clauses, disagree with it; [`Error::UnsupportedPlaceholder`] for a
    /// `$N` in a base query whose dialect spells placeholders `?`;
    /// [`Error::BindMismatch`] if the placeholders and the values don't
    /// correspond one-to-one; [`Error::MissingSlot`] for a clause with
    /// nowhere to go.
    pub fn compose(self) -> Result<QueryStatement<DB>, Error> {
        let syntax = DB::syntax();
        let lexer = QueryLexer::new(syntax);
        let tokens = lexer.scan(&self.sql);

        if !syntax.placeholder.is_number() {
            if let Some(number) = tokens.iter().find_map(Token::placeholder_number) {
                return Err(Error::UnsupportedPlaceholder { number });
            }
        }
        let placeholders = lexer.count_placeholders(&tokens);
        if placeholders != self.arguments.len() {
            return Err(Error::BindMismatch {
                placeholders,
                arguments: self.arguments.len(),
            });
        }

        let order_by_sql = self.compose_order_by()?;
        let (where_by_sql, where_by_values) = self.compose_where(placeholders)?;

        let mut sql = String::with_capacity(self.sql.len());
        let mut last = 0;
        let mut question = 0;
        let mut spliced_where = false;
        let mut spliced_order_by = false;

        for token in &tokens {
            match *token {
                Token::Slot {
                    start,
                    end,
                    ref name,
                    ref suffix,
                } => {
                    let fragment = match name.as_str() {
                        "where" => {
                            spliced_where = true;
                            where_by_sql.as_str()
                        }
                        "order_by" => {
                            spliced_order_by = true;
                            order_by_sql.as_str()
                        }
                        _ => "",
                    };
                    sql.push_str(&self.sql[last..start]);
                    if !fragment.is_empty() {
                        sql.push_str(fragment);
                        sql.push_str(suffix);
                    }
                    last = end;
                }
                // Left alone for positional dialects, where `?` is an
                // operator (`jsonb ? text`) and never a placeholder.
                Token::Placeholder(Placeholder::Question { start, end })
                    if !syntax.placeholder.is_number() =>
                {
                    question += 1;
                    sql.push_str(&self.sql[last..start]);
                    sql.push('$');
                    sql.push_str(&question.to_string());
                    last = end;
                }
                Token::Placeholder(_) => {}
            }
        }
        sql.push_str(&self.sql[last..]);

        if !where_by_sql.is_empty() && !spliced_where {
            return Err(Error::MissingSlot { name: "where" });
        }
        // Only for an `order_by` the caller pushed. A cursor's own
        // `order_by` reaching a query with no slot for it is the
        // ordinary case of a base query that sorts statically — the sort
        // is already what the cursor was cut against, so there's nothing
        // to splice and nothing wrong. A `where` has no such out: a
        // boundary predicate can't have been written into the base query
        // ahead of time.
        if !order_by_sql.is_empty() && !self.order_by.is_empty() && !spliced_order_by {
            return Err(Error::MissingSlot { name: "order_by" });
        }

        let mut arguments = self.arguments;
        arguments.extend(where_by_values.into_iter().map(QueryArgument::Value));

        // The same check as above, now over the whole statement: the base
        // was verified before the fragments were shifted past it, and this
        // catches a hand-written fragment whose own numbering doesn't
        // match the values it carries.
        let placeholders = lexer.max_placeholder_number(&sql);
        if placeholders != arguments.len() {
            return Err(Error::BindMismatch {
                placeholders,
                arguments: arguments.len(),
            });
        }

        if syntax.placeholder.is_number() {
            return Ok(QueryStatement { sql, arguments });
        }
        Self::render_question_placeholders(&sql, arguments, &lexer)
    }

    /// Converts a fully numbered statement back to the bare `?`
    /// placeholders a non-positional driver binds by position, emitting
    /// each one's argument as it's encountered so the list ends up in
    /// textual order.
    fn render_question_placeholders(
        sql: &str,
        arguments: Vec<QueryArgument<DB>>,
        lexer: &QueryLexer,
    ) -> Result<QueryStatement<DB>, Error> {
        let count = arguments.len();
        let mut pool: Vec<Option<QueryArgument<DB>>> = arguments.into_iter().map(Some).collect();
        let mut out = String::with_capacity(sql.len());
        let mut rendered = Vec::with_capacity(count);
        let mut last = 0;

        for token in lexer.scan(sql) {
            if let Token::Placeholder(Placeholder::Number { start, end, number }) = token {
                let slot = number
                    .checked_sub(1)
                    .and_then(|index| pool.get_mut(index))
                    .ok_or(Error::BindMismatch {
                        placeholders: number,
                        arguments: count,
                    })?;

                let argument = match slot.take() {
                    // A scalar can back more than one reference -- a cursor
                    // reuses each boundary value -- so it goes back in the
                    // pool for the next one.
                    Some(QueryArgument::Value(value)) => {
                        *slot = Some(QueryArgument::Value(value.clone()));
                        QueryArgument::Value(value)
                    }
                    // An opaque bind can't be cloned, and never needs to be:
                    // every `?` was numbered uniquely on the way in.
                    Some(QueryArgument::Opaque(bind)) => QueryArgument::Opaque(bind),
                    None => {
                        return Err(Error::BindMismatch {
                            placeholders: number,
                            arguments: count,
                        })
                    }
                };

                out.push_str(&sql[last..start]);
                out.push('?');
                rendered.push(argument);
                last = end;
            }
        }
        out.push_str(&sql[last..]);

        Ok(QueryStatement {
            sql: out,
            arguments: rendered,
        })
    }

    /// Every accumulated `where_by` value plus the cursor's, all AND-ed
    /// together (dropping any that's absent) — a tenant scope, a
    /// client-supplied filter, and pagination can all apply at once; none
    /// silently replaces another. Empty ones are dropped, and what's left
    /// is shifted past `offset`, the base query's own placeholders.
    ///
    /// The cursor's tuple comparison is only meaningful within the filtered
    /// set it was positioned in, so the `where_by` values must be the filter
    /// the cursor was issued under — see [`Cursor::with_filter`].
    fn compose_where(&self, offset: usize) -> Result<(String, Vec<Value>), Error> {
        if let Some(cursor) = &self.cursor {
            if !cursor.matches_filter(&self.where_by) {
                return Err(Error::CursorMismatch);
            }
        }

        let where_by = self
            .where_by
            .iter()
            .cloned()
            .chain(self.cursor.as_ref().map(Cursor::to_where_clause))
            .reduce(WhereClause::and)
            .filter(|w| !w.is_empty())
            .map(|w| w.shift(offset));

        // Parenthesised whole, whatever it holds. The slot's connective joins
        // it to the base query's own condition -- `/* query.where AND */
        // tenant_id = $1` -- and `AND` binds tighter than `OR`, so a bare
        // `a OR b` would become `a OR (b AND tenant_id = $1)`: every row `a`
        // matches, the base restriction or not.
        let sql = where_by
            .as_ref()
            .map_or_else(String::new, |w| format!("({})", w.sql().as_str()));
        let values = where_by.map_or_else(Vec::new, |w| w.values().to_vec());
        Ok((sql, values))
    }

    /// The accumulated `order_by` if any `push_order_by()` calls were
    /// made; otherwise the cursor's own. If both are present, they must
    /// match — the cursor's `order_by` only ever substitutes for a
    /// completely absent explicit one, it doesn't get appended as an
    /// extra tie-breaker onto an explicit `order_by` that IS present, and
    /// a mismatch almost always means the client's sort changed between
    /// the request that issued this cursor and this one. `order_by`
    /// never contributes bind values (see [`OrderByClause::sql`]).
    fn compose_order_by(&self) -> Result<String, Error> {
        // All accumulated order_by values, in call order, as tie-breakers —
        // "sort by the first push_order_by() call, then by the second", etc.
        let order_by: Option<OrderByClause> = self
            .order_by
            .clone()
            .into_iter()
            .reduce(OrderByClause::then);

        if let (Some(cursor), Some(order_by)) = (&self.cursor, &order_by) {
            if cursor.to_order_by_clause() != *order_by {
                return Err(Error::CursorMismatch);
            }
        }

        let order_by = order_by.or_else(|| self.cursor.as_ref().map(Cursor::to_order_by_clause));
        Ok(order_by.map_or_else(String::new, |order_by| order_by.sql().as_str().to_owned()))
    }
}

impl<DB> QueryComposer<'_, DB>
where
    DB: QueryDialect,
    Value: sqlx::Type<DB> + sqlx::Encode<'static, DB>,
{
    /// Composes the query (see [`compose`](Self::compose)) and binds it
    /// into an executable `sqlx` query.
    ///
    /// The composed SQL text is only known at `build` time (it depends on
    /// which values were spliced in) — `sqlx::query()` accepts an owned
    /// `String` directly via [`sqlx::AssertSqlSafe`] (as of sqlx 0.9's
    /// `SqlSafeStr`), so unlike an earlier version of this method, nothing
    /// needs to be leaked to satisfy a `'static` bound.
    ///
    /// # Errors
    ///
    /// Whatever [`compose`](Self::compose) returns — this only binds what
    /// that produced.
    pub fn build(self) -> Result<sqlx::query::Query<'static, DB, DB::Arguments>, Error> {
        let QueryStatement { sql, arguments } = self.compose()?;

        let mut query = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql));
        for argument in arguments {
            query = argument.bind_to(query);
        }
        Ok(query)
    }
}
