use serde::{Deserialize, Serialize};
use sqlx::{Column, ColumnIndex, Decode, Encode, Row, Type, ValueRef};

use crate::CursorError;

/// A dialect-agnostic bind value. [`WhereClause`](crate::WhereClause) and
/// [`OrderByClause`](crate::OrderByClause) carry these instead of binding
/// directly against a concrete `sqlx::Database`, so a fragment built
/// elsewhere (e.g. `sqlx-query-cel`'s `FilterClause`, which converts
/// into a `WhereClause`) can be spliced into a query for any dialect
/// [`QueryComposer`](crate::QueryComposer) supports.
///
/// `Serialize`/`Deserialize` are what let [`Cursor`](crate::Cursor) derive
/// them too, for
/// [`Cursor::encode`](crate::Cursor::encode)/[`Cursor::parse`](crate::Cursor::parse)'s
/// token format — see that method's docs.
///
/// Every variant exists in every build, whatever features are on. Postcard
/// writes an enum variant by *index*, so compiling one out would shift the
/// ones after it and make a token minted by one build decode as the wrong
/// variant in another — silently, not as an error. That is why
/// [`Timestamp`](Self::Timestamp) holds an integer rather than a date
/// type, and [`Uuid`](Self::Uuid) sixteen bytes rather than a
/// `uuid::Uuid`: the token format cannot depend on which libraries a
/// consumer picked, because the service that mints a token need not be the
/// one that redeems it. For the same reason a new variant only ever goes
/// last.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Value {
    /// SQL `NULL`.
    Null,
    /// A boolean value.
    Bool(bool),
    /// A 64-bit signed integer.
    Int(i64),
    /// A 64-bit floating-point number.
    Float(f64),
    /// A UTF-8 string value.
    String(String),
    /// Microseconds since the Unix epoch.
    ///
    /// Microseconds rather than nanoseconds because that is what the
    /// databases store — PostgreSQL `timestamptz` and MySQL `DATETIME(6)`
    /// are both microsecond-resolution, so nanoseconds would be precision
    /// this can only lose on the way back.
    ///
    /// Construct one with `From<chrono::DateTime<Utc>>` or
    /// `From<time::OffsetDateTime>`, behind the `chrono` and `time`
    /// features.
    Timestamp(i64),
    /// A `BLOB`/`bytea`, which completes SQLite's storage classes:
    /// null, integer, real, text, blob.
    ///
    /// On the other dialects it's one binary type among many. `Value` is
    /// closed and can't be extended from outside this crate, so a
    /// parameter it can't hold — a `serde_json::Value`, a decimal — has to
    /// be converted by the caller. On PostgreSQL that only works where the
    /// server accepts the converted form: bytes bound to a `uuid` column are
    /// rejected, bytes bound to a `bytea` are not — which is what
    /// [`Uuid`](Self::Uuid) is for.
    Bytes(Vec<u8>),
    /// A UUID, as its sixteen bytes.
    ///
    /// Bound and decoded as a `uuid::Uuid` behind the `uuid` feature, so it
    /// compares with a `uuid` column and a cursor can page on a UUID key.
    /// Construct one with `From<uuid::Uuid>`, behind the same feature.
    Uuid([u8; 16]),
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Value::Bool(value)
    }
}

macro_rules! impl_from_int {
    ($($ty:ty),* $(,)?) => {
        $(
            impl From<$ty> for Value {
                fn from(value: $ty) -> Self {
                    Value::Int(i64::from(value))
                }
            }
        )*
    };
}

impl_from_int!(i8, i16, i32, i64, u8, u16, u32);

macro_rules! impl_from_float {
    ($($ty:ty),* $(,)?) => {
        $(
            impl From<$ty> for Value {
                fn from(value: $ty) -> Self {
                    Value::Float(f64::from(value))
                }
            }
        )*
    };
}

impl_from_float!(f32, f64);

impl From<String> for Value {
    fn from(value: String) -> Self {
        Value::String(value)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Value::String(value.to_owned())
    }
}

impl From<Vec<u8>> for Value {
    fn from(value: Vec<u8>) -> Self {
        Value::Bytes(value)
    }
}

impl From<&[u8]> for Value {
    fn from(value: &[u8]) -> Self {
        Value::Bytes(value.to_vec())
    }
}

#[cfg(feature = "chrono")]
impl From<chrono::DateTime<chrono::Utc>> for Value {
    fn from(value: chrono::DateTime<chrono::Utc>) -> Self {
        Value::Timestamp(value.timestamp_micros())
    }
}

#[cfg(feature = "time")]
impl From<time::OffsetDateTime> for Value {
    fn from(value: time::OffsetDateTime) -> Self {
        Value::Timestamp(i64::try_from(value.unix_timestamp_nanos() / 1_000).unwrap_or(i64::MAX))
    }
}

#[cfg(feature = "uuid")]
impl From<uuid::Uuid> for Value {
    fn from(value: uuid::Uuid) -> Self {
        Value::Uuid(value.into_bytes())
    }
}

/// What a [`Value::Timestamp`] is bound and decoded *as*.
///
/// The stored form is a plain integer so the token format stays stable
/// across builds, but a database wants a real timestamp, so this names
/// whichever date type the enabled features provide. `chrono` wins when
/// both are on — arbitrary, but it has to be one of them, and a build with
/// both can read either.
///
/// With neither feature there is no timestamp type to name, so this falls
/// back to the integer itself. Nothing can construct a
/// [`Value::Timestamp`] in that build — both `From` impls and the row
/// decode are behind the same features — so the fallback is never
/// reached; it exists so every bound in this file can be written once
/// rather than once per feature combination.
#[cfg(feature = "chrono")]
pub(crate) type TimestampRepr = chrono::DateTime<chrono::Utc>;
#[cfg(all(feature = "time", not(feature = "chrono")))]
pub(crate) type TimestampRepr = time::OffsetDateTime;
#[cfg(not(any(feature = "chrono", feature = "time")))]
pub(crate) type TimestampRepr = i64;

/// The stored microseconds as the type a driver will take.
#[allow(
    clippy::unnecessary_wraps,
    reason = "the no-date-library arm cannot fail, the others can"
)]
pub(crate) fn timestamp_repr(micros: i64) -> Option<TimestampRepr> {
    #[cfg(feature = "chrono")]
    {
        chrono::DateTime::from_timestamp_micros(micros)
    }
    #[cfg(all(feature = "time", not(feature = "chrono")))]
    {
        time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(micros) * 1_000).ok()
    }
    #[cfg(not(any(feature = "chrono", feature = "time")))]
    {
        Some(micros)
    }
}

/// What a [`Value::Uuid`] is bound and decoded *as*: a `uuid::Uuid` behind
/// the `uuid` feature.
///
/// Without it this falls back to the bytes, for the same reason
/// [`TimestampRepr`] falls back to its integer: nothing can construct a
/// [`Value::Uuid`] in that build except a page token minted by another, and
/// a bound has to be writable once rather than once per feature
/// combination.
#[cfg(feature = "uuid")]
pub(crate) type UuidRepr = uuid::Uuid;
#[cfg(not(feature = "uuid"))]
pub(crate) type UuidRepr = Vec<u8>;

/// The stored bytes as the type a driver will take.
pub(crate) fn uuid_repr(bytes: [u8; 16]) -> UuidRepr {
    #[cfg(feature = "uuid")]
    {
        uuid::Uuid::from_bytes(bytes)
    }
    #[cfg(not(feature = "uuid"))]
    {
        bytes.to_vec()
    }
}

impl<T> From<Option<T>> for Value
where
    T: Into<Value>,
{
    fn from(value: Option<T>) -> Self {
        match value {
            Some(value) => value.into(),
            None => Value::Null,
        }
    }
}

/// `Value` is a union of types sqlx already knows how to encode, so
/// [`QueryComposer::build`](crate::QueryComposer::build) binds a `Value`
/// directly rather than matching the variant and binding each separately.
///
/// [`type_info`](Type::type_info) has no value to look at, so it can't
/// answer honestly — it names one variant's type arbitrarily and
/// [`compatible`](Type::compatible) accepts everything. The honest answer
/// comes from [`Encode::produces`], which *does* see the value, and which
/// is what a driver consults when it needs a parameter's type (PostgreSQL
/// sends one per bind). That split is sqlx's own escape hatch for a type
/// whose SQL type depends on the value.
impl<DB> Type<DB> for Value
where
    DB: sqlx::Database,
    bool: Type<DB>,
    i64: Type<DB>,
    f64: Type<DB>,
    String: Type<DB>,
    TimestampRepr: Type<DB>,
    Vec<u8>: Type<DB>,
    UuidRepr: Type<DB>,
{
    fn type_info() -> DB::TypeInfo {
        <String as Type<DB>>::type_info()
    }

    fn compatible(_: &DB::TypeInfo) -> bool {
        true
    }
}

impl<'q, DB> Encode<'q, DB> for Value
where
    DB: sqlx::Database,
    bool: Encode<'q, DB> + Type<DB>,
    i64: Encode<'q, DB> + Type<DB>,
    f64: Encode<'q, DB> + Type<DB>,
    String: Encode<'q, DB> + Type<DB>,
    TimestampRepr: Encode<'q, DB> + Type<DB>,
    Vec<u8>: Encode<'q, DB> + Type<DB>,
    UuidRepr: Encode<'q, DB> + Type<DB>,
    Option<String>: Encode<'q, DB> + Type<DB>,
{
    fn encode_by_ref(
        &self,
        buf: &mut <DB as sqlx::Database>::ArgumentBuffer,
    ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
        match self {
            Value::Null => <Option<String> as Encode<'q, DB>>::encode_by_ref(&None, buf),
            Value::Bool(v) => <bool as Encode<'q, DB>>::encode_by_ref(v, buf),
            Value::Int(v) => <i64 as Encode<'q, DB>>::encode_by_ref(v, buf),
            Value::Float(v) => <f64 as Encode<'q, DB>>::encode_by_ref(v, buf),
            Value::String(v) => <String as Encode<'q, DB>>::encode_by_ref(v, buf),
            // `None` only when the stored microseconds are outside what
            // the date type can hold, which a value decoded from a row
            // never is.
            Value::Timestamp(v) => match timestamp_repr(*v) {
                Some(timestamp) => {
                    <TimestampRepr as Encode<'q, DB>>::encode_by_ref(&timestamp, buf)
                }
                None => Err(format!("timestamp {v} is out of range").into()),
            },
            Value::Bytes(v) => <Vec<u8> as Encode<'q, DB>>::encode_by_ref(v, buf),
            Value::Uuid(v) => <UuidRepr as Encode<'q, DB>>::encode_by_ref(&uuid_repr(*v), buf),
        }
    }

    fn produces(&self) -> Option<DB::TypeInfo> {
        Some(match self {
            Value::Null => <Option<String> as Type<DB>>::type_info(),
            Value::Bool(_) => <bool as Type<DB>>::type_info(),
            Value::Int(_) => <i64 as Type<DB>>::type_info(),
            Value::Float(_) => <f64 as Type<DB>>::type_info(),
            Value::String(_) => <String as Type<DB>>::type_info(),
            Value::Timestamp(_) => <TimestampRepr as Type<DB>>::type_info(),
            Value::Bytes(_) => <Vec<u8> as Type<DB>>::type_info(),
            Value::Uuid(_) => <UuidRepr as Type<DB>>::type_info(),
        })
    }
}

/// Extends any `sqlx::Row` with the ability to read one column as a
/// dialect-agnostic [`Value`], for
/// [`Cursor::after_row`](crate::Cursor::after_row) — `row.get_value(col)`
/// rather than `Value::from_row(row, col)`, matching `sqlx`'s own
/// `row.try_get`/`row.get` naming instead of reading backwards as "ask
/// `Value` to reach into a row."
pub(crate) trait RowExtension: Row {
    /// `column` may be table-qualified (`"v.created_at"`, from a resolved
    /// `order_by`), but the row's own column only ever carries the
    /// unqualified label (`"created_at"`) — so this matches on the segment
    /// after the last `.`.
    ///
    /// The column's SQL type isn't known to this crate ahead of time, so
    /// rather than re-deriving a dialect-specific OID/type-code table, this
    /// just tries each candidate Rust type in turn and keeps whichever one
    /// `sqlx`'s own `Type::compatible` check accepts — `sqlx` already
    /// carries that per-driver knowledge, so there's no reason to
    /// duplicate it here.
    fn get_value<'r>(&'r self, column: &str) -> Result<Value, CursorError>
    where
        usize: ColumnIndex<Self>,
        bool: Decode<'r, Self::Database> + Type<Self::Database>,
        i16: Decode<'r, Self::Database> + Type<Self::Database>,
        i32: Decode<'r, Self::Database> + Type<Self::Database>,
        i64: Decode<'r, Self::Database> + Type<Self::Database>,
        f32: Decode<'r, Self::Database> + Type<Self::Database>,
        f64: Decode<'r, Self::Database> + Type<Self::Database>,
        String: Decode<'r, Self::Database> + Type<Self::Database>,
        TimestampRepr: Decode<'r, Self::Database> + Type<Self::Database>,
        Vec<u8>: Decode<'r, Self::Database> + Type<Self::Database>,
        UuidRepr: Decode<'r, Self::Database> + Type<Self::Database>;
}

impl<R: Row> RowExtension for R {
    fn get_value<'r>(&'r self, column: &str) -> Result<Value, CursorError>
    where
        usize: ColumnIndex<Self>,
        bool: Decode<'r, Self::Database> + Type<Self::Database>,
        i16: Decode<'r, Self::Database> + Type<Self::Database>,
        i32: Decode<'r, Self::Database> + Type<Self::Database>,
        i64: Decode<'r, Self::Database> + Type<Self::Database>,
        f32: Decode<'r, Self::Database> + Type<Self::Database>,
        f64: Decode<'r, Self::Database> + Type<Self::Database>,
        String: Decode<'r, Self::Database> + Type<Self::Database>,
        TimestampRepr: Decode<'r, Self::Database> + Type<Self::Database>,
        Vec<u8>: Decode<'r, Self::Database> + Type<Self::Database>,
        UuidRepr: Decode<'r, Self::Database> + Type<Self::Database>,
    {
        let label = column.rsplit('.').next().unwrap_or(column);
        let ordinal = self
            .columns()
            .iter()
            .find(|c| c.name() == label)
            .map(Column::ordinal)
            .ok_or_else(|| CursorError::RowColumnMissing(label.to_owned()))?;

        let is_null = self
            .try_get_raw(ordinal)
            .map_err(|_| CursorError::RowColumnMissing(label.to_owned()))?
            .is_null();
        if is_null {
            return Ok(Value::Null);
        }

        if let Ok(v) = self.try_get::<i64, _>(ordinal) {
            return Ok(Value::Int(v));
        }
        if let Ok(v) = self.try_get::<i32, _>(ordinal) {
            return Ok(Value::Int(v.into()));
        }
        if let Ok(v) = self.try_get::<i16, _>(ordinal) {
            return Ok(Value::Int(v.into()));
        }
        if let Ok(v) = self.try_get::<f64, _>(ordinal) {
            return Ok(Value::Float(v));
        }
        if let Ok(v) = self.try_get::<f32, _>(ordinal) {
            return Ok(Value::Float(v.into()));
        }
        if let Ok(v) = self.try_get::<bool, _>(ordinal) {
            return Ok(Value::Bool(v));
        }
        #[cfg(feature = "chrono")]
        if let Ok(v) = self.try_get::<chrono::DateTime<chrono::Utc>, _>(ordinal) {
            return Ok(Value::Timestamp(v.timestamp_micros()));
        }
        #[cfg(all(feature = "time", not(feature = "chrono")))]
        if let Ok(v) = self.try_get::<time::OffsetDateTime, _>(ordinal) {
            return Ok(Value::Timestamp(
                i64::try_from(v.unix_timestamp_nanos() / 1_000).unwrap_or(i64::MAX),
            ));
        }
        // Ahead of the text and bytes candidates: a driver that stores a UUID
        // as text or as sixteen bytes accepts it as either, and it has to come
        // back as a UUID to be bound against the column again.
        #[cfg(feature = "uuid")]
        if let Ok(v) = self.try_get::<uuid::Uuid, _>(ordinal) {
            return Ok(Value::Uuid(v.into_bytes()));
        }
        if let Ok(v) = self.try_get::<String, _>(ordinal) {
            return Ok(Value::String(v));
        }
        // Last: on some drivers a text column will also decode as bytes,
        // so every textual candidate has to have been tried first.
        if let Ok(v) = self.try_get::<Vec<u8>, _>(ordinal) {
            return Ok(Value::Bytes(v));
        }

        Err(CursorError::RowValueUndecodable(label.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Postcard writes a variant by index, and a page token is a serialized
    /// `Value`, so the indices are the token format: a variant inserted
    /// anywhere but last would make every token already issued decode as the
    /// wrong thing. This pins them.
    #[test]
    fn every_variant_keeps_its_index_in_the_token_format() {
        let index = |value: Value| postcard::to_allocvec(&value).unwrap()[0];

        assert_eq!(index(Value::Null), 0);
        assert_eq!(index(Value::Bool(true)), 1);
        assert_eq!(index(Value::Int(1)), 2);
        assert_eq!(index(Value::Float(1.0)), 3);
        assert_eq!(index(Value::String(String::new())), 4);
        assert_eq!(index(Value::Timestamp(1)), 5);
        assert_eq!(index(Value::Bytes(Vec::new())), 6);
        assert_eq!(index(Value::Uuid([0; 16])), 7);
    }

    #[cfg(feature = "uuid")]
    #[test]
    fn a_uuid_converts_to_its_bytes_and_back() {
        let id = uuid::Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);

        assert_eq!(Value::from(id), Value::Uuid(id.into_bytes()));
        assert_eq!(uuid_repr(id.into_bytes()), id);
    }
}
