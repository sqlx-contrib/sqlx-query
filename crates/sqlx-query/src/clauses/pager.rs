//! Keyset ("seek method") pagination cursor: an OR-of-ANDs tuple
//! comparison built from a resolved [`OrderByClause`] and one boundary
//! value per key.
//!
//! [`Cursor::encode`]/[`Cursor::parse`] round-trip a cursor through an
//! opaque `page_token` string, following `einride/aip-go`'s
//! `pagination.PageToken` shape: a small envelope struct carrying a
//! `checksum` field alongside the payload, `postcard`-serialized and
//! base64-wrapped. There's no separate version field — instead, like
//! `einride/aip-go`'s `pageTokenChecksumMask`, the checksum is XORed with
//! [`CURSOR_TOKEN_CHECKSUM_MASK`] on the way out and in; bump that
//! constant whenever the payload shape changes in a way that would make
//! an already-issued token decode to something different, and every old
//! token's checksum will mismatch and be cleanly rejected rather than
//! misread.
//!
//! That checksum only guards against a corrupted or hand-edited token; it
//! is not a substitute for
//! [`QueryComposer::compose`](crate::QueryComposer::compose)'s
//! [`CursorMismatch`](crate::Error::CursorMismatch) check, which is what
//! catches a client paging with one `order_by` or filter and then switching
//! to another. AIP-158 requires both to stay the same between pages: a
//! cursor positions within one ordering of one filtered set, and carried
//! into another it would return pages that match neither. The `order_by` is
//! compared as the actual decoded `OrderByClause` — the cursor needs its
//! keys anyway, to build its comparison. The filter it never needs, so the
//! token carries only a checksum of it (see [`Cursor::with_filter`]): enough
//! to tell a changed filter from the same one, without the filter's SQL
//! growing every token or travelling to the client.
//!
//! [`Cursor::after_row`] fills values straight from a `sqlx::Row` (the
//! last row of a page, once it's been fetched) instead of requiring the
//! caller to already know each key's Rust type. It doesn't need a
//! per-`QueryDialect` table mapping column types to [`Value`] variants —
//! `sqlx` already has that knowledge, per-driver, baked into each
//! `Type::compatible` check, so it just *asks* by trying candidate
//! decodes in turn and keeping whichever one `sqlx` itself accepts,
//! rather than this crate re-deriving the same table from OIDs or type
//! codes.
//!
//! [`Pager`] is the loop around it: a query fetches [`Pager::limit`] rows —
//! one past the page — and [`Pager::next_page`] keeps the page and, when
//! the extra row came back, calls [`Cursor::after_row`] on the last row
//! kept. The result is a [`Page`]: the rows, and the cursor to the next.

use serde::{Deserialize, Serialize};
use sqlx::{ColumnIndex, Decode, Row, Type};

use super::order::OrderKey;
use crate::value::RowExtension;
use crate::{OrderByClause, OrderDirection, Value, WhereClause};

/// [`Cursor::encode`]'s envelope — a `checksum` field alongside the
/// payload, mirroring `einride/aip-go`'s `PageToken { Offset, checksum
/// RequestChecksum }`. Private: callers only ever see the base64 string
/// [`Cursor::encode`] returns, never this type.
#[derive(Serialize, Deserialize)]
struct CursorToken {
    checksum: u32,
    cursor: Cursor,
}

/// One ordered comparison key: a resolved column/direction pair, paired
/// with the cursor's boundary value for it. `value` is `None` between
/// [`Cursor::new`] and [`Cursor::after`] — never observable from outside
/// this module, since `Cursor`'s only public accessors
/// ([`Cursor::to_order_by_clause`], [`Cursor::to_where_clause`],
/// [`Cursor::encode`]) assume every key already has one.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CursorKey {
    order: OrderKey,
    value: Option<Value>,
}

/// A keyset pagination cursor. See the module docs for what's built and
/// what's deliberately not here yet.
///
/// The default is the empty cursor: no keys and no position, the start of a
/// traversal. It is what an empty `page_token` parses to and what
/// [`encode`](Self::encode)s back to one — AIP-158's empty token, the first
/// page on the way in and the last on the way out — and
/// [`QueryComposer::with_cursor`](crate::QueryComposer::with_cursor) takes it
/// as no cursor at all.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Cursor {
    keys: Vec<CursorKey>,
    filter: u32,
}

/// Errors [`Cursor`]'s methods can return: building one
/// ([`Cursor::after`]/[`Cursor::after_row`]), decoding a token
/// ([`Cursor::parse`]), or reading a bind value off a row.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CursorError {
    /// The number of boundary values did not match the number of `order_by` keys.
    #[error("expected {expected} cursor values (one per order_by key), got {actual}")]
    ValueCountMismatch {
        /// Expected number of values (one per `order_by` key).
        expected: usize,
        /// Actual number of values supplied.
        actual: usize,
    },

    /// The token string was not valid URL-safe base64.
    #[error("cursor token is not valid base64")]
    TokenInvalidBase64,

    /// The decoded bytes did not form a valid cursor envelope.
    #[error("malformed cursor token")]
    TokenMalformed,

    /// The token checksum did not match its payload.
    #[error("cursor token checksum mismatch — the token was corrupted or tampered with")]
    TokenChecksumMismatch,

    /// The row did not contain a column matching one of the cursor's `order_by` keys.
    #[error("row has no column named `{0}` for an order_by key")]
    RowColumnMissing(String),

    /// A cursor key column could not be decoded into any supported [`Value`] variant.
    #[error(
        "column `{0}` is not one of the types a cursor can carry (bool, int, float, string, timestamp)"
    )]
    RowValueUndecodable(String),
}

impl Cursor {
    /// Clause only, no boundary values yet — supply them with
    /// [`after`](Self::after).
    pub fn new(order_by: impl Into<OrderByClause>) -> Self {
        let keys = order_by
            .into()
            .keys()
            .iter()
            .cloned()
            .map(|order| CursorKey { order, value: None })
            .collect();
        Cursor {
            keys,
            filter: FILTER_CHECKSUM_SEED,
        }
    }

    /// The filter the query this cursor pages through is filtered by —
    /// everything passed to
    /// [`QueryComposer::push_where`](crate::QueryComposer::push_where), one
    /// call per `push_where` call, in the same order. An empty clause counts
    /// for nothing, as it does there.
    ///
    /// Only a checksum of the filter is kept, and the token carries it;
    /// [`QueryComposer::compose`](crate::QueryComposer::compose) computes
    /// the same checksum over the next page's own `push_where` clauses, so a
    /// client that changes its filter between pages gets
    /// [`Error::CursorMismatch`](crate::Error::CursorMismatch) rather than a
    /// page from a set the cursor was never positioned in.
    #[must_use]
    pub fn with_filter(mut self, filter: impl Into<WhereClause>) -> Self {
        self.filter = filter_checksum(self.filter, &filter.into());
        self
    }

    /// Whether `where_by` — a query's `push_where` clauses, in order — is
    /// the filter this cursor was issued under. See
    /// [`with_filter`](Self::with_filter).
    pub(crate) fn matches_filter(&self, where_by: &[WhereClause]) -> bool {
        where_by.iter().fold(FILTER_CHECKSUM_SEED, filter_checksum) == self.filter
    }

    /// Whether this cursor has no position — either no keys at all, or keys
    /// whose boundary values have not yet been supplied via [`after`](Self::after)
    /// or [`after_row`](Self::after_row).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() || self.keys.iter().any(|k| k.value.is_none())
    }

    /// Decodes a `page_token` string produced by [`encode`](Self::encode)
    /// back into a `Cursor` carrying its `order_by`, the checksum of its
    /// [filter](Self::with_filter) and its boundary values — no separate
    /// [`new`](Self::new)/[`after`](Self::after) call needed, unlike building
    /// one from scratch.
    ///
    /// An empty or all-whitespace token is the [empty](Self::is_empty)
    /// cursor, the first page, as AIP-158 reads it.
    ///
    /// # Errors
    ///
    /// [`CursorError::TokenInvalidBase64`] or
    /// [`CursorError::TokenMalformed`] for a token that isn't one this type
    /// produced, and [`CursorError::TokenChecksumMismatch`] for one that was
    /// corrupted or hand-edited after it was issued.
    pub fn parse(token: &str) -> Result<Self, CursorError> {
        use base64::Engine as _;

        if token.trim().is_empty() {
            return Ok(Cursor::default());
        }

        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(token)
            .map_err(|_| CursorError::TokenInvalidBase64)?;

        let wire: CursorToken =
            postcard::from_bytes(&bytes).map_err(|_| CursorError::TokenMalformed)?;

        if wire.cursor.keys.iter().any(|key| key.value.is_none()) {
            return Err(CursorError::TokenMalformed);
        }

        if checksum_of(&wire.cursor) != wire.checksum {
            return Err(CursorError::TokenChecksumMismatch);
        }

        Ok(wire.cursor)
    }

    /// Encodes this cursor as an opaque `page_token` string, safe to hand
    /// back to the client as-is. See the module docs for the wire format
    /// and what the checksum does and doesn't guard against.
    ///
    /// The [empty](Self::is_empty) cursor encodes as the empty string, the
    /// token that says there is no next page.
    ///
    /// # Panics
    ///
    /// If any key's value is unset — unreachable through this type's public
    /// API, same as [`to_where_clause`](Self::to_where_clause).
    #[must_use]
    pub fn encode(&self) -> String {
        use base64::Engine as _;

        if self.is_empty() {
            return String::new();
        }

        let token = CursorToken {
            checksum: checksum_of(self),
            cursor: self.clone(),
        };
        let bytes = postcard::to_allocvec(&token).expect("CursorToken serialization is infallible");

        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    /// Supplies all boundary values at once, one per key, in order — not
    /// chainable per-value like [`WhereClause::bind_value`], since a cursor
    /// position isn't meaningful with only some of its values known.
    ///
    /// # Errors
    ///
    /// [`CursorError::ValueCountMismatch`] unless `values` has exactly one
    /// entry per `order_by` key.
    pub fn after(mut self, values: Vec<Value>) -> Result<Self, CursorError> {
        if values.len() != self.keys.len() {
            return Err(CursorError::ValueCountMismatch {
                expected: self.keys.len(),
                actual: values.len(),
            });
        }
        for (key, value) in self.keys.iter_mut().zip(values) {
            key.value = Some(value);
        }
        Ok(self)
    }

    /// Supplies all boundary values at once by reading them off `row` —
    /// the last row of a page just fetched, once decoded, becomes the
    /// cursor for the next one. Each key's column is looked up by name
    /// (a table-qualified `order_by` column resolves against the row's
    /// own, always-unqualified, label — e.g. `v.created_at` matches a
    /// row column named `created_at`), so `row`'s column order doesn't
    /// need to match `self`'s key order.
    ///
    /// # Errors
    ///
    /// [`CursorError::RowColumnMissing`] for a key whose column `row`
    /// doesn't carry, and [`CursorError::RowValueUndecodable`] for one whose
    /// column isn't any of the types a [`Value`] can hold.
    pub fn after_row<'r, R>(mut self, row: &'r R) -> Result<Self, CursorError>
    where
        R: Row,
        usize: ColumnIndex<R>,
        bool: Decode<'r, R::Database> + Type<R::Database>,
        i16: Decode<'r, R::Database> + Type<R::Database>,
        i32: Decode<'r, R::Database> + Type<R::Database>,
        i64: Decode<'r, R::Database> + Type<R::Database>,
        f32: Decode<'r, R::Database> + Type<R::Database>,
        f64: Decode<'r, R::Database> + Type<R::Database>,
        String: Decode<'r, R::Database> + Type<R::Database>,
        crate::value::TimestampRepr: Decode<'r, R::Database> + Type<R::Database>,
        Vec<u8>: Decode<'r, R::Database> + Type<R::Database>,
        crate::value::UuidRepr: Decode<'r, R::Database> + Type<R::Database>,
    {
        for key in &mut self.keys {
            key.value = Some(row.get_value(key.order.column())?);
        }
        Ok(self)
    }

    /// Reconstructs the `OrderByClause` this cursor was built against, to
    /// re-apply to the next page's query — see
    /// [`QueryComposer::with_cursor`](crate::QueryComposer::with_cursor).
    #[must_use]
    pub fn to_order_by_clause(&self) -> OrderByClause {
        self.keys.iter().map(|ck| ck.order.clone()).collect()
    }

    /// The tuple-comparison `WHERE` fragment: for keys `k1..kn` with
    /// directions `d1..dn` and boundary values `v1..vn`,
    /// `(k1 OP1 v1) OR (k1 = v1 AND k2 OP2 v2) OR ...`, where `OPi` is `>`
    /// for an ascending key and `<` for a descending one.
    ///
    /// Returns an empty [`WhereClause`] when the cursor is
    /// [empty](Self::is_empty) (including an unpositioned cursor created via
    /// [`Cursor::new`] before [`after`](Self::after)).
    ///
    /// `Value::Null` boundary keys use `IS NULL` for equality in prior key
    /// branches, and `IS NOT NULL` (ascending) / `FALSE` (descending) for the
    /// comparison branch, avoiding SQL `= NULL` / `> NULL` (`UNKNOWN`).
    #[must_use]
    pub fn to_where_clause(&self) -> WhereClause {
        if self.is_empty() {
            return WhereClause::default();
        }

        // Assign 1-based placeholder numbers only to non-NULL key values.
        let mut placeholder_nums: Vec<Option<usize>> = Vec::with_capacity(self.keys.len());
        let mut bound_values: Vec<Value> = Vec::with_capacity(self.keys.len());
        for key in &self.keys {
            match key.value.as_ref() {
                Some(Value::Null) | None => placeholder_nums.push(None),
                Some(val) => {
                    bound_values.push(val.clone());
                    placeholder_nums.push(Some(bound_values.len()));
                }
            }
        }

        let mut branches = Vec::with_capacity(self.keys.len());
        for i in 0..self.keys.len() {
            let mut conditions = Vec::with_capacity(i + 1);
            for (j, prior) in self.keys[..i].iter().enumerate() {
                if let Some(idx) = placeholder_nums[j] {
                    conditions.push(format!("{} = ${idx}", prior.order.column()));
                } else {
                    conditions.push(format!("{} IS NULL", prior.order.column()));
                }
            }
            let key = &self.keys[i];
            if let Some(idx) = placeholder_nums[i] {
                let op = match key.order.direction() {
                    OrderDirection::Asc => '>',
                    OrderDirection::Desc => '<',
                };
                conditions.push(format!("{} {op} ${idx}", key.order.column()));
            } else {
                match key.order.direction() {
                    OrderDirection::Asc => {
                        conditions.push(format!("{} IS NOT NULL", key.order.column()));
                    }
                    OrderDirection::Desc => {
                        conditions.push("FALSE".to_owned());
                    }
                }
            }
            branches.push(format!("({})", conditions.join(" AND ")));
        }

        let sql = branches.join(" OR ");
        bound_values
            .into_iter()
            .fold(WhereClause::new(sql), WhereClause::bind_value)
    }
}

/// Cuts pages out of what a keyset-paged query returns, and positions the
/// cursor to the page after each.
///
/// Whether there is a next page is only knowable by asking for one row more
/// than the page holds: [`limit`](Self::limit) is that many, for the query's
/// `LIMIT`, and [`next_page`](Self::next_page) takes what came back, keeps
/// the page, and reads the cursor off its last row if the extra row came
/// back too. Both read the same `size`, so the page size is the only number
/// a caller handles — the extra row never leaves this type.
///
/// A pager holds no position, only the ordering and the size, so one pager
/// serves every page of a traversal.
#[derive(Debug, Clone)]
pub struct Pager {
    cursor: Cursor,
    size: usize,
}

impl Pager {
    /// A pager for pages of `size` rows, ordered by `cursor`'s `order_by` —
    /// typically [`Cursor::new`] over the same `order_by` the query is
    /// sorted by. A position `cursor` already carries is replaced on each
    /// page, so the cursor a request came in with works too.
    ///
    /// The ordering is what a cursor positions by, so it cannot be empty
    /// for a traversal to go past its first page: over an
    /// [empty](Cursor::is_empty) cursor every page is the last.
    ///
    /// A `size` of 0 is taken as 1: a page with no rows could never say
    /// where the next one starts.
    #[must_use]
    pub fn new(cursor: Cursor, size: usize) -> Self {
        Pager {
            cursor,
            size: size.max(1),
        }
    }

    /// How many rows the query should fetch: one past the page, so
    /// [`next_page`](Self::next_page) can tell whether there is another.
    /// Bind it to the query's `LIMIT`.
    #[must_use]
    pub fn limit(&self) -> i64 {
        i64::try_from(self.size).map_or(i64::MAX, |size| size.saturating_add(1))
    }

    /// The page out of `rows` — what a query fetched with
    /// [`limit`](Self::limit) returned, in its order.
    ///
    /// Keeps the page's `size` rows. If the extra row came back there is a
    /// next page, and [`Page::cursor`] is positioned after the last row kept
    /// (see [`Cursor::after_row`]); otherwise this is the last page and it is
    /// the [empty](Cursor::is_empty) cursor.
    ///
    /// # Errors
    ///
    /// As [`Cursor::after_row`], for the last row kept:
    /// [`CursorError::RowColumnMissing`] or
    /// [`CursorError::RowValueUndecodable`] for a key the row cannot supply.
    pub fn next_page<R>(&self, mut rows: Vec<R>) -> Result<Page<R>, CursorError>
    where
        R: Row,
        usize: ColumnIndex<R>,
        for<'r> bool: Decode<'r, R::Database> + Type<R::Database>,
        for<'r> i16: Decode<'r, R::Database> + Type<R::Database>,
        for<'r> i32: Decode<'r, R::Database> + Type<R::Database>,
        for<'r> i64: Decode<'r, R::Database> + Type<R::Database>,
        for<'r> f32: Decode<'r, R::Database> + Type<R::Database>,
        for<'r> f64: Decode<'r, R::Database> + Type<R::Database>,
        for<'r> String: Decode<'r, R::Database> + Type<R::Database>,
        for<'r> crate::value::TimestampRepr: Decode<'r, R::Database> + Type<R::Database>,
        for<'r> Vec<u8>: Decode<'r, R::Database> + Type<R::Database>,
        for<'r> crate::value::UuidRepr: Decode<'r, R::Database> + Type<R::Database>,
    {
        if rows.len() <= self.size {
            return Ok(Page {
                rows,
                cursor: Cursor::default(),
            });
        }

        // At least one row is left: `size` is never 0, and there were more.
        rows.truncate(self.size);
        let cursor = match rows.last() {
            Some(last) => self.cursor.clone().after_row(last)?,
            None => Cursor::default(),
        };

        Ok(Page { rows, cursor })
    }
}

/// One page of rows, and where the next one starts — what
/// [`Pager::next_page`] cuts out of a query's rows.
#[derive(Debug, Clone)]
pub struct Page<R> {
    /// The page's rows, at most the pager's size.
    pub rows: Vec<R>,
    /// The cursor to the next page — [`encode`](Cursor::encode) it as the
    /// `next_page_token` — or the [empty](Cursor::is_empty) cursor on the
    /// last page, which encodes as the empty token.
    pub cursor: Cursor,
}

/// XORed into the checksum on both [`Cursor::encode`] and
/// [`Cursor::parse`] — see the module docs for what bumping this buys.
/// Last bumped when [`Cursor`] gained its filter.
const CURSOR_TOKEN_CHECKSUM_MASK: u32 = 0x5eed_c0df;

/// The checksum of no filter at all: a cursor's before any
/// [`Cursor::with_filter`] call, and a query's with no `push_where` clauses.
/// Zero, so it is also what [`Cursor`]'s derived `Default` starts from.
const FILTER_CHECKSUM_SEED: u32 = 0;

/// `checksum` with one more filter clause folded in: a CRC32 of the
/// `postcard` encoding of the checksum so far and `clause`'s SQL text and
/// bind values. Chained rather than computed over the clauses `AND`ed
/// together, because a checksum can't be `AND`ed onto — so the same
/// clauses in the same order give the same checksum, on the cursor and in
/// the composer alike. `postcard` length-prefixes the text, so no two
/// clauses run together. An [empty](WhereClause::is_empty) clause leaves
/// it as it was, as `push_where` drops one.
fn filter_checksum(checksum: u32, clause: &WhereClause) -> u32 {
    if clause.is_empty() {
        return checksum;
    }
    let payload = postcard::to_allocvec(&(checksum, clause.sql().as_str(), clause.values()))
        .expect("WhereClause serialization is infallible");
    crc32(&payload)
}

/// `cursor`'s checksum, as stored in / verified against a
/// [`CursorToken`]: a CRC32 of `cursor`'s own `postcard` encoding, masked
/// by [`CURSOR_TOKEN_CHECKSUM_MASK`]. Deterministic — `postcard`'s output
/// for the same value is always the same bytes — so [`Cursor::parse`] can
/// recompute this straight from the decoded `cursor` field rather than
/// needing the original payload bytes kept around separately.
fn checksum_of(cursor: &Cursor) -> u32 {
    let payload = postcard::to_allocvec(cursor).expect("Cursor serialization is infallible");
    crc32(&payload) ^ CURSOR_TOKEN_CHECKSUM_MASK
}

/// IEEE CRC32 (the same variant Go's `hash/crc32.ChecksumIEEE` computes),
/// hand-rolled bitwise rather than table-driven — this only ever runs once
/// per `encode`/`parse` call over a few dozen bytes, so the table's
/// speedup isn't worth the extra static data. Verified against the
/// standard `"123456789"` -> `0xCBF43926` test vector below.
fn crc32(bytes: &[u8]) -> u32 {
    const POLY: u32 = 0xEDB8_8320;
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (POLY & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    use super::*;

    #[test]
    fn builds_tuple_comparison_for_two_keys() {
        let order_by = OrderByClause::parse("rank desc, id asc").unwrap();
        let cursor = Cursor::new(order_by)
            .after(vec![Value::Int(42), Value::Int(7)])
            .unwrap();

        let where_by = cursor.to_where_clause();

        assert_eq!(
            where_by.sql().as_str(),
            "(rank < $1) OR (rank = $1 AND id > $2)"
        );
        assert_eq!(where_by.values(), &[Value::Int(42), Value::Int(7)]);
    }

    #[test]
    fn after_rejects_wrong_value_count() {
        let order_by = OrderByClause::parse("rank desc, id asc").unwrap();
        let err = Cursor::new(order_by)
            .after(vec![Value::Int(1)])
            .unwrap_err();
        assert_eq!(
            err,
            CursorError::ValueCountMismatch {
                expected: 2,
                actual: 1
            }
        );
    }

    #[test]
    fn order_by_round_trips() {
        let order_by = OrderByClause::parse("rank desc, id asc").unwrap();
        let cursor = Cursor::new(order_by.clone())
            .after(vec![Value::Int(42), Value::Int(7)])
            .unwrap();

        assert_eq!(cursor.to_order_by_clause(), order_by);
    }

    #[test]
    fn crc32_matches_known_test_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn encode_parse_round_trips_order_by_and_values() {
        let order_by = OrderByClause::parse("rank desc, name asc").unwrap();
        let cursor = Cursor::new(order_by.clone())
            .after(vec![Value::Int(42), Value::String("alice".into())])
            .unwrap();

        let parsed = Cursor::parse(&cursor.encode()).unwrap();

        assert_eq!(parsed.to_order_by_clause(), order_by);
        assert_eq!(parsed.to_where_clause(), cursor.to_where_clause());
    }

    fn tenant() -> WhereClause {
        WhereClause::new("tenant = $1").bind_value("acme")
    }

    fn above(rank: i64) -> WhereClause {
        WhereClause::new("rank > $1").bind_value(rank)
    }

    fn filtered(filters: Vec<WhereClause>) -> Cursor {
        filters
            .into_iter()
            .fold(
                Cursor::new(OrderByClause::parse("rank desc").unwrap()),
                Cursor::with_filter,
            )
            .after(vec![Value::Int(42)])
            .unwrap()
    }

    /// The filter's checksum travels in the token, so the next page can be
    /// checked against the filter this page was cut from.
    #[test]
    fn encode_parse_round_trips_the_filter_checksum() {
        let cursor = filtered(vec![tenant(), above(10)]);

        let parsed = Cursor::parse(&cursor.encode()).unwrap();

        assert_eq!(parsed.filter, cursor.filter);
        assert!(parsed.matches_filter(&[tenant(), above(10)]));
    }

    /// The same clauses in the same order match, empty ones counting for
    /// nothing; anything else is a different filter.
    #[test]
    fn a_cursor_matches_only_its_own_filter() {
        let cursor = filtered(vec![tenant(), above(10)]);

        assert!(cursor.matches_filter(&[tenant(), WhereClause::default(), above(10)]));
        for where_by in [
            vec![tenant(), above(20)],
            vec![above(10), tenant()],
            vec![tenant()],
            vec![tenant(), above(10), above(10)],
            vec![tenant().and(above(10))],
            vec![],
        ] {
            assert!(!cursor.matches_filter(&where_by), "{where_by:?}");
        }

        assert!(Cursor::default().matches_filter(&[]));
        assert!(Cursor::default().matches_filter(&[WhereClause::default()]));
        assert!(!Cursor::default().matches_filter(&[tenant()]));
    }

    #[test]
    fn encode_parse_round_trips_every_value_variant() {
        let order_by =
            OrderByClause::parse("a asc, b asc, c asc, d asc, e asc, f asc, g asc, h asc").unwrap();
        let timestamp = 1_700_000_000_123_000i64;
        let cursor = Cursor::new(order_by)
            .after(vec![
                Value::Null,
                Value::Bool(true),
                Value::Int(-7),
                Value::Float(3.5),
                Value::String("hello".into()),
                Value::Timestamp(timestamp),
                Value::Bytes(vec![0, 1, 254, 255]),
                Value::Uuid([0x5a; 16]),
            ])
            .unwrap();

        let parsed = Cursor::parse(&cursor.encode()).unwrap();

        assert_eq!(
            parsed.to_where_clause().values(),
            cursor.to_where_clause().values()
        );
    }

    #[test]
    fn parse_rejects_invalid_base64() {
        let err = Cursor::parse("not valid base64!!").unwrap_err();
        assert_eq!(err, CursorError::TokenInvalidBase64);
    }

    #[test]
    fn parse_rejects_garbage_bytes() {
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([1u8, 2, 3]);
        let err = Cursor::parse(&token).unwrap_err();
        assert_eq!(err, CursorError::TokenMalformed);
    }

    #[test]
    fn parse_rejects_corrupted_token() {
        let order_by = OrderByClause::parse("rank desc").unwrap();
        let cursor = Cursor::new(order_by).after(vec![Value::Int(42)]).unwrap();
        let token = cursor.encode();

        let mut wire = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&token)
            .unwrap();
        let last = wire.len() - 1;
        wire[last] ^= 0xFF;
        let tampered = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&wire);

        let err = Cursor::parse(&tampered).unwrap_err();
        assert!(matches!(
            err,
            CursorError::TokenChecksumMismatch | CursorError::TokenMalformed
        ));
    }

    /// The empty token and the empty cursor are each other's image: the
    /// first page on the way in, the last on the way out.
    #[test]
    fn the_empty_token_is_the_empty_cursor() {
        for token in ["", "  "] {
            assert!(Cursor::parse(token).unwrap().is_empty(), "{token:?}");
        }
        assert!(Cursor::default().is_empty());
        assert_eq!(Cursor::default().encode(), "");
        assert!(Cursor::default().to_where_clause().is_empty());
        assert!(Cursor::default().to_order_by_clause().keys().is_empty());

        let positioned = Cursor::new(OrderByClause::parse("rank desc").unwrap())
            .after(vec![Value::Int(42)])
            .unwrap();
        assert!(!positioned.is_empty());
        assert!(!positioned.encode().is_empty());
    }

    #[test]
    fn a_pager_fetches_one_row_past_the_page() {
        let cursor = Cursor::new(OrderByClause::default().asc("id"));

        assert_eq!(Pager::new(cursor.clone(), 50).limit(), 51);
        // An empty page could never say where the next one starts.
        assert_eq!(Pager::new(cursor.clone(), 0).limit(), 2);
        assert_eq!(Pager::new(cursor, usize::MAX).limit(), i64::MAX);
    }

    #[test]
    fn checksum_mask_distinguishes_from_a_plain_crc32() {
        let order_by = OrderByClause::parse("rank desc").unwrap();
        let cursor = Cursor::new(order_by).after(vec![Value::Int(42)]).unwrap();

        let payload = postcard::to_allocvec(&cursor).unwrap();
        assert_ne!(checksum_of(&cursor), crc32(&payload));
    }

    #[test]
    fn unpositioned_cursor_does_not_panic_on_encode_or_to_where_clause() {
        let order_by = OrderByClause::parse("rank desc, id asc").unwrap();
        let unpositioned = Cursor::new(order_by.clone());

        assert!(unpositioned.is_empty());
        assert_eq!(unpositioned.encode(), "");
        assert!(unpositioned.to_where_clause().is_empty());
        assert_eq!(unpositioned.to_order_by_clause(), order_by);
    }

    #[test]
    fn parse_rejects_token_with_missing_key_value() {
        let order_by = OrderByClause::parse("rank desc").unwrap();
        let unpositioned = Cursor::new(order_by);
        let forged = CursorToken {
            checksum: checksum_of(&unpositioned),
            cursor: unpositioned,
        };
        let bytes = postcard::to_allocvec(&forged).unwrap();
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);

        assert_eq!(
            Cursor::parse(&token).unwrap_err(),
            CursorError::TokenMalformed
        );
    }

    #[test]
    fn null_cursor_boundary_uses_is_null_instead_of_equals_null() {
        let order_by = OrderByClause::parse("rank asc, id asc").unwrap();
        let cursor = Cursor::new(order_by)
            .after(vec![Value::Null, Value::Int(7)])
            .unwrap();
        let where_by = cursor.to_where_clause();

        assert_eq!(
            where_by.sql().as_str(),
            "(rank IS NOT NULL) OR (rank IS NULL AND id > $1)"
        );
        assert_eq!(where_by.values(), &[Value::Int(7)]);
    }
}
