//! A PostgreSQL backend for `gcore:db/sql` in fastedge-run: `--dbs NAME=postgres://...`.
//!
//! One connection per binding, opened on the first call and opened again after it breaks; calls
//! take turns on it. No pool, no limits: the edge's backend is another one, and this one is for
//! trying an app locally. Results follow the same WIT mapping as the edge for the common types
//! (booleans, integers, floats, numeric, text, JSON, bytea, UUID); a column of any other type fails
//! the statement, and the app has to cast it in the SQL (e.g. `created_at::text`).
//!
//! TLS follows `sslmode`: `disable`, `prefer` (the default) or `require`. The server's certificate
//! is verified against the system's trust store.

// The error type is the WIT `error`, which `SqlBackend` itself returns.
#![allow(clippy::result_large_err)]
use bytes::{BufMut, BytesMut};
use db::sql::{Column, DbError, Error, QueryResult, Session, SqlBackend, Statement, Value};
use futures_util::{TryStreamExt, pin_mut};
use postgres_native_tls::MakeTlsConnector;
use std::fmt::Write as _;
use std::str::FromStr;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_postgres::types::{FromSql, IsNull, Kind, ToSql, Type, to_sql_checked};
use tokio_postgres::{Client, Config, GenericClient};

/// Used when the connection string sets no `connect_timeout`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub struct PostgresBackend {
    config: Config,
    client: Mutex<Option<Client>>,
}

impl PostgresBackend {
    /// `url` is a `postgres://` or `postgresql://` connection string; the error does not repeat it,
    /// as it may hold a password.
    pub fn new(url: &str) -> anyhow::Result<Self> {
        let rest = url.trim().split_once("://").and_then(|(scheme, rest)| {
            (scheme.eq_ignore_ascii_case("postgres") || scheme.eq_ignore_ascii_case("postgresql"))
                .then_some(rest)
        });
        let Some(rest) = rest else {
            anyhow::bail!("not a postgres:// or postgresql:// connection string");
        };
        // The driver takes the scheme in lower case only.
        let mut config = Config::from_str(&format!("postgresql://{rest}"))
            .map_err(|e| anyhow::anyhow!("invalid PostgreSQL connection string: {e}"))?;
        if config.get_connect_timeout().is_none() {
            config.connect_timeout(CONNECT_TIMEOUT);
        }
        Ok(Self {
            config,
            client: Mutex::new(None),
        })
    }

    /// The open connection, or a new one.
    async fn connect<'a>(&self, slot: &'a mut Option<Client>) -> Result<&'a mut Client, Error> {
        if slot.as_ref().is_some_and(Client::is_closed) {
            *slot = None;
        }
        if slot.is_none() {
            let tls = native_tls::TlsConnector::new()
                .map_err(|e| Error::Connection(format!("TLS setup: {e}")))?;
            let (client, connection) = self
                .config
                .connect(MakeTlsConnector::new(tls))
                .await
                .map_err(|e| match e.as_db_error() {
                    Some(db) => server_error(db),
                    None => Error::Connection(format!("connecting to the database: {e}")),
                })?;
            tokio::spawn(async move {
                if let Err(error) = connection.await {
                    tracing::warn!(%error, "PostgreSQL connection closed");
                }
            });
            *slot = Some(client);
        }
        Ok(slot.as_mut().expect("connected above"))
    }
}

#[async_trait::async_trait]
impl SqlBackend for PostgresBackend {
    async fn open(&self, _: &str) -> Result<(), Error> {
        Ok(())
    }

    async fn query(
        &self,
        _: &str,
        _: &Session,
        sql: String,
        params: Vec<Value>,
    ) -> Result<QueryResult, Error> {
        refuse_transaction_control(&sql)?;
        let mut slot = self.client.lock().await;
        let client = self.connect(&mut slot).await?;
        let result = run(&*client, &sql, &params).await;
        settle(&mut slot, result)
    }

    async fn batch(
        &self,
        _: &str,
        _: &Session,
        statements: Vec<Statement>,
    ) -> Result<Vec<QueryResult>, Error> {
        for s in &statements {
            refuse_transaction_control(&s.sql)?;
        }
        let mut slot = self.client.lock().await;
        let client = self.connect(&mut slot).await?;
        let result = async {
            let transaction = client.transaction().await.map_err(Fail::Postgres)?;
            let mut results = Vec::with_capacity(statements.len());
            for s in &statements {
                // An error drops the transaction, which rolls it back.
                results.push(run(&transaction, &s.sql, &s.params).await?);
            }
            transaction.commit().await.map_err(Fail::Postgres)?;
            Ok(results)
        }
        .await;
        settle(&mut slot, result)
    }
}

enum Fail {
    /// From the driver: the server's verdict on the statement, or a broken connection.
    Postgres(tokio_postgres::Error),
    /// Refused here, before anything was sent.
    Refused(Error),
}

/// The WIT result of a call. A driver error that is not the server's drops the connection, so
/// the next call opens a new one.
fn settle<T>(slot: &mut Option<Client>, result: Result<T, Fail>) -> Result<T, Error> {
    result.map_err(|fail| match fail {
        Fail::Refused(e) => e,
        Fail::Postgres(e) => match e.as_db_error() {
            Some(db) => server_error(db),
            None => {
                *slot = None;
                Error::Connection(format!("talking to the database: {e}"))
            }
        },
    })
}

/// Runs one statement on `client` (the connection, or a transaction on it).
async fn run(
    client: &impl GenericClient,
    sql: &str,
    params: &[Value],
) -> Result<QueryResult, Fail> {
    let statement = client.prepare(sql).await.map_err(Fail::Postgres)?;
    if statement.params().len() != params.len() {
        return Err(Fail::Refused(query_error(
            Some("08P01"),
            &format!(
                "the statement takes {} parameters, {} given",
                statement.params().len(),
                params.len()
            ),
        )));
    }
    if let Some(column) = statement.columns().iter().find(|c| !supported(c.type_())) {
        return Err(Fail::Refused(query_error(
            Some("0A000"),
            &format!(
                "column \"{}\" has type {}, which fastedge-run cannot return: cast it in the \
                 statement (e.g. to text)",
                column.name(),
                type_name(column.type_())
            ),
        )));
    }
    let columns = statement
        .columns()
        .iter()
        .map(|c| Column {
            name: c.name().to_string(),
            type_name: type_name(c.type_()),
        })
        .collect();

    let stream = client
        .query_raw(&statement, params.iter().map(Param))
        .await
        .map_err(Fail::Postgres)?;
    pin_mut!(stream);
    let mut rows = Vec::new();
    while let Some(row) = stream.try_next().await.map_err(Fail::Postgres)? {
        let values = (0..row.len())
            .map(|i| {
                let Raw(raw) = row.try_get(i).map_err(Fail::Postgres)?;
                value(row.columns()[i].type_(), raw).ok_or(Fail::Refused(Error::InternalError))
            })
            .collect::<Result<Vec<_>, _>>()?;
        rows.push(values);
    }
    // The driver counts 0 for a command tag without a count (`SHOW`, `EXPLAIN`), rows or not.
    let row_count = stream.rows_affected().unwrap_or(0).max(rows.len() as u64);
    Ok(QueryResult {
        columns,
        rows,
        row_count,
    })
}

/// The connection is shared by every request: a transaction opened by one statement would carry
/// over into the next request's calls, and one ended inside `batch` would leave the rest of the
/// batch outside it. `batch` is the transaction.
fn refuse_transaction_control(sql: &str) -> Result<(), Error> {
    const CONTROL: &[&str] = &[
        "begin",
        "start",
        "commit",
        "end",
        "rollback",
        "abort",
        "savepoint",
        "release",
    ];
    let mut words = keywords(sql);
    let first = words.next().unwrap_or_default();
    let refused = CONTROL.iter().any(|w| first.eq_ignore_ascii_case(w))
        // Plain `PREPARE name AS ...` is a statement like any other.
        || (first.eq_ignore_ascii_case("prepare")
            && words
                .next()
                .is_some_and(|w| w.eq_ignore_ascii_case("transaction")));
    if refused {
        return Err(query_error(
            Some("0A000"),
            "transaction control is not supported: use batch for a transaction",
        ));
    }
    Ok(())
}

/// The leading words of `sql`, past whitespace, empty statements (`;`), `--` comments and
/// `/* */` comments, which nest in PostgreSQL.
fn keywords(sql: &str) -> impl Iterator<Item = &str> {
    let mut rest = sql;
    std::iter::from_fn(move || {
        loop {
            rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ';');
            if let Some(comment) = rest.strip_prefix("--") {
                rest = comment.split_once('\n').map_or("", |(_, after)| after);
            } else if rest.starts_with("/*") {
                let mut depth = 0usize;
                let mut i = 0;
                let bytes = rest.as_bytes();
                while i < bytes.len() {
                    match &bytes[i..(i + 2).min(bytes.len())] {
                        b"/*" => {
                            depth += 1;
                            i += 2;
                        }
                        b"*/" => {
                            depth -= 1;
                            i += 2;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => i += 1,
                    }
                }
                rest = &rest[i..];
            } else {
                break;
            }
        }
        let end = rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        if end == 0 {
            return None;
        }
        let (word, after) = rest.split_at(end);
        rest = after;
        Some(word)
    })
}

fn query_error(code: Option<&str>, message: &str) -> Error {
    Error::Query(DbError {
        code: code.map(String::from),
        message: message.into(),
        detail: None,
        hint: None,
        constraint: None,
    })
}

/// An error reported by the server, classified as on the edge.
fn server_error(db: &tokio_postgres::error::DbError) -> Error {
    let e = DbError {
        code: Some(db.code().code().to_string()),
        message: db.message().to_string(),
        detail: db.detail().map(String::from),
        hint: db.hint().map(String::from),
        constraint: db.constraint().map(String::from),
    };
    match e.code.as_deref().unwrap_or_default() {
        // invalid authorization, invalid catalog (database) name
        c if c.starts_with("28") || c.starts_with("3D") => Error::Config(e),
        // query_canceled: `statement_timeout`
        "57014" => Error::Timeout,
        // connection exceptions, too_many_connections, server shutting down
        c if c.starts_with("08") || c == "53300" || c.starts_with("57P") => {
            Error::Connection(e.message)
        }
        _ => Error::Query(e),
    }
}

/// A parameter in text format: the server converts it to the type it inferred, as on the edge.
struct Param<'a>(&'a Value);

impl std::fmt::Debug for Param<'_> {
    /// Parameters are the app's data: never in a log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Param")
    }
}

impl ToSql for Param<'_> {
    fn to_sql(
        &self,
        _: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        let text = match self.0 {
            Value::Null => return Ok(IsNull::Yes),
            Value::Boolean(b) => if *b { "t" } else { "f" }.to_string(),
            Value::Int32(i) => i.to_string(),
            Value::Int64(i) => i.to_string(),
            Value::Float64(f) if f.is_nan() => "NaN".into(),
            Value::Float64(f) if f.is_infinite() => {
                if *f > 0.0 { "Infinity" } else { "-Infinity" }.into()
            }
            Value::Float64(f) => f.to_string(),
            Value::Numeric(s) | Value::Text(s) | Value::Json(s) => s.clone(),
            Value::Bytes(b) => {
                let mut hex = String::with_capacity(2 + b.len() * 2);
                hex.push_str("\\x");
                for byte in b {
                    let _ = write!(hex, "{byte:02x}");
                }
                hex
            }
        };
        out.put_slice(text.as_bytes());
        Ok(IsNull::No)
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    fn encode_format(&self, _: &Type) -> tokio_postgres::types::Format {
        tokio_postgres::types::Format::Text
    }

    to_sql_checked!();
}

/// A result field as the server sent it (binary format).
struct Raw<'a>(Option<&'a [u8]>);

impl<'a> FromSql<'a> for Raw<'a> {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(Some(raw)))
    }

    fn from_sql_null(_: &Type) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(None))
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

/// The type's text is its UTF-8 bytes: text-like types, enums and `citext`.
fn textual(ty: &Type) -> bool {
    matches!(
        *ty,
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::UNKNOWN
    ) || matches!(ty.kind(), Kind::Enum(_))
        || ty.name() == "citext"
}

/// Whether a column of type `ty` can be returned.
fn supported(ty: &Type) -> bool {
    match ty.kind() {
        Kind::Domain(base) => supported(base),
        _ => {
            textual(ty)
                || matches!(
                    *ty,
                    Type::BOOL
                        | Type::INT2
                        | Type::INT4
                        | Type::INT8
                        | Type::OID
                        | Type::FLOAT4
                        | Type::FLOAT8
                        | Type::NUMERIC
                        | Type::JSON
                        | Type::JSONB
                        | Type::BYTEA
                        | Type::UUID
                        | Type::VOID
                )
        }
    }
}

/// The column's `type-name`, as on the edge: PostgreSQL's name, arrays as `<element>[]`.
fn type_name(ty: &Type) -> String {
    let builtin = db::sql::type_name(ty.oid());
    if !builtin.is_empty() {
        return builtin;
    }
    match ty.kind() {
        Kind::Array(element) => format!("{}[]", element.name()),
        _ => ty.name().to_string(),
    }
}

/// One field as the narrowest WIT variant; `None` when the bytes are not what the type says.
fn value(ty: &Type, raw: Option<&[u8]>) -> Option<Value> {
    let Some(raw) = raw else {
        return Some(Value::Null);
    };
    if let Kind::Domain(base) = ty.kind() {
        return value(base, Some(raw));
    }
    if textual(ty) {
        return String::from_utf8(raw.to_vec()).ok().map(Value::Text);
    }
    Some(match *ty {
        Type::BOOL => Value::Boolean(bool::from_sql(ty, raw).ok()?),
        Type::INT2 => Value::Int32(i16::from_sql(ty, raw).ok()?.into()),
        Type::INT4 => Value::Int32(i32::from_sql(ty, raw).ok()?),
        Type::INT8 => Value::Int64(i64::from_sql(ty, raw).ok()?),
        Type::OID => Value::Int64(u32::from_sql(ty, raw).ok()?.into()),
        // Through the shortest text, as PostgreSQL writes it: 1.1::float4 is 1.1, not
        // 1.100000023841858.
        Type::FLOAT4 => {
            let f = f32::from_sql(ty, raw).ok()?;
            Value::Float64(if f.is_finite() {
                f.to_string().parse().ok()?
            } else {
                f.into()
            })
        }
        Type::FLOAT8 => Value::Float64(f64::from_sql(ty, raw).ok()?),
        Type::NUMERIC => Value::Numeric(numeric(raw)?),
        Type::JSON => Value::Json(String::from_utf8(raw.to_vec()).ok()?),
        // A version byte (1), then the JSON text.
        Type::JSONB => match raw.split_first() {
            Some((1, json)) => Value::Json(String::from_utf8(json.to_vec()).ok()?),
            _ => return None,
        },
        Type::BYTEA => Value::Bytes(raw.to_vec()),
        Type::UUID => {
            let b: &[u8; 16] = raw.try_into().ok()?;
            let mut s = String::with_capacity(36);
            for (i, byte) in b.iter().enumerate() {
                if matches!(i, 4 | 6 | 8 | 10) {
                    s.push('-');
                }
                let _ = write!(s, "{byte:02x}");
            }
            Value::Text(s)
        }
        Type::VOID => Value::Null,
        _ => return None,
    })
}

/// PostgreSQL's text for a binary `numeric`: base-10000 digits, the weight of the first one, a
/// sign and the number of decimals shown.
fn numeric(raw: &[u8]) -> Option<String> {
    let word = |i: usize| raw.get(i..i + 2).map(|b| u16::from_be_bytes([b[0], b[1]]));
    let ndigits = word(0)? as usize;
    let weight = word(2)? as i16 as i32;
    let sign = word(4)?;
    let dscale = word(6)? as usize;
    let digits = (0..ndigits)
        .map(|i| word(8 + 2 * i))
        .collect::<Option<Vec<u16>>>()?;
    let digit = |i: i32| {
        usize::try_from(i)
            .ok()
            .and_then(|i| digits.get(i))
            .copied()
            .unwrap_or(0)
    };
    let mut s = String::new();
    match sign {
        0x0000 => {}
        0x4000 => s.push('-'),
        0xC000 => return Some("NaN".into()),
        0xD000 => return Some("Infinity".into()),
        0xF000 => return Some("-Infinity".into()),
        _ => return None,
    }
    if weight < 0 {
        s.push('0');
    } else {
        for i in 0..=weight {
            let _ = if i == 0 {
                write!(s, "{}", digit(i))
            } else {
                write!(s, "{:04}", digit(i))
            };
        }
    }
    if dscale > 0 {
        let mut fraction = String::with_capacity(dscale + 4);
        let mut i = weight + 1;
        while fraction.len() < dscale {
            let _ = write!(fraction, "{:04}", digit(i));
            i += 1;
        }
        fraction.truncate(dscale);
        s.push('.');
        s.push_str(&fraction);
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A binary numeric from its fields.
    fn bin(weight: i16, sign: u16, dscale: u16, digits: &[u16]) -> Vec<u8> {
        let mut v = Vec::new();
        for w in [digits.len() as u16, weight as u16, sign, dscale]
            .into_iter()
            .chain(digits.iter().copied())
        {
            v.extend_from_slice(&w.to_be_bytes());
        }
        v
    }

    #[test]
    fn numerics_as_postgres_writes_them() {
        assert_eq!(numeric(&bin(0, 0, 0, &[])).unwrap(), "0");
        assert_eq!(numeric(&bin(0, 0, 2, &[])).unwrap(), "0.00");
        assert_eq!(numeric(&bin(0, 0, 0, &[42])).unwrap(), "42");
        // 12345678.9
        assert_eq!(
            numeric(&bin(1, 0, 1, &[1234, 5678, 9000])).unwrap(),
            "12345678.9"
        );
        // -0.0012
        assert_eq!(numeric(&bin(-1, 0x4000, 4, &[12])).unwrap(), "-0.0012");
        // 10000 (trailing zero groups are not sent)
        assert_eq!(numeric(&bin(1, 0, 0, &[1])).unwrap(), "10000");
        // 0.000001
        assert_eq!(numeric(&bin(-2, 0, 6, &[100])).unwrap(), "0.000001");
        assert_eq!(numeric(&bin(0, 0xC000, 0, &[])).unwrap(), "NaN");
        assert!(numeric(&[0, 1]).is_none());
    }

    #[test]
    fn values_decode_to_the_narrowest_variant() {
        let v = |ty: Type, raw: &[u8]| format!("{:?}", value(&ty, Some(raw)).unwrap());
        let d = |value: Value| format!("{value:?}");
        assert_eq!(v(Type::INT2, &7i16.to_be_bytes()), d(Value::Int32(7)));
        assert_eq!(v(Type::INT8, &7i64.to_be_bytes()), d(Value::Int64(7)));
        assert_eq!(
            v(Type::FLOAT4, &1.1f32.to_be_bytes()),
            d(Value::Float64(1.1))
        );
        assert_eq!(
            v(Type::JSONB, b"\x01{\"a\":1}"),
            d(Value::Json("{\"a\":1}".into()))
        );
        assert_eq!(
            v(Type::UUID, &[0x12; 16]),
            d(Value::Text("12121212-1212-1212-1212-121212121212".into()))
        );
        assert!(matches!(value(&Type::TEXT, None), Some(Value::Null)));
        assert!(!supported(&Type::TIMESTAMPTZ));
        assert_eq!(type_name(&Type::INT4_ARRAY), "int4[]");
    }

    #[test]
    fn transaction_control_is_refused() {
        assert!(refuse_transaction_control("  BEGIN").is_err());
        assert!(refuse_transaction_control("commit;").is_err());
        assert!(refuse_transaction_control("select 1").is_ok());
        assert!(refuse_transaction_control("beginning").is_ok());
        assert!(refuse_transaction_control("/* trace */ BEGIN").is_err());
        assert!(refuse_transaction_control("/* a /* nested */ b */ commit").is_err());
        assert!(refuse_transaction_control("-- trace\nCOMMIT").is_err());
        assert!(refuse_transaction_control(" ; ;BEGIN").is_err());
        assert!(refuse_transaction_control("PREPARE TRANSACTION 'x'").is_err());
        assert!(refuse_transaction_control("prepare /* c */ transaction 'x'").is_err());
        assert!(refuse_transaction_control("prepare q as select 1").is_ok());
        assert!(refuse_transaction_control("/* begin */ select 1").is_ok());
        assert!(refuse_transaction_control("-- begin\nselect 1").is_ok());
        assert!(refuse_transaction_control("/* unterminated").is_ok());
        assert!(refuse_transaction_control("").is_ok());
    }

    #[test]
    fn connection_strings_are_checked() {
        assert!(PostgresBackend::new("postgres://u:p@localhost/db").is_ok());
        assert!(PostgresBackend::new("PostgreSQL://u@localhost/db?sslmode=require").is_ok());
        let e = PostgresBackend::new("mysql://u:secret@h/d").err().unwrap();
        assert!(!e.to_string().contains("secret"));
    }
}
