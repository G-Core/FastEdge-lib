//! `gcore:db/sql-sync`: SQL host functions. The dialect is the bound database's; the backend
//! (e.g. Neon for PostgreSQL) is chosen by the embedder.
pub use crate::Session;
use crate::{DbImpl, open_name, open_rep};
use reactor::gcore::db::{sql_sync, sql_types};
use secret::SecretStore;
use std::sync::Arc;
use wasmtime::component::Resource;

pub use sql_sync::Database;
pub use sql_types::{Column, DbError, Error, QueryResult, Statement, Value};

/// Backend trait for SQL connectors. `name` is the binding the app opened. `session` is this
/// request's state for the binding: a backend with read replicas keeps its replication position
/// there, so the request reads its own writes.
#[async_trait::async_trait]
pub trait SqlBackend: Send + Sync {
    /// Check that binding `name` exists. `Err(Error::NoSuchDatabase)` if not.
    async fn open(&self, name: &str) -> Result<(), Error>;

    /// Run one statement. Auto-commits.
    async fn query(
        &self,
        name: &str,
        session: &Session,
        sql: String,
        params: Vec<Value>,
    ) -> Result<QueryResult, Error>;

    /// Run several statements in one transaction.
    async fn batch(
        &self,
        name: &str,
        session: &Session,
        statements: Vec<Statement>,
    ) -> Result<Vec<QueryResult>, Error>;
}

/// Backend for apps without database bindings: every binding is unknown.
pub struct NoSqlBackend;

#[async_trait::async_trait]
impl SqlBackend for NoSqlBackend {
    async fn open(&self, _name: &str) -> Result<(), Error> {
        Err(Error::NoSuchDatabase)
    }

    async fn query(
        &self,
        _: &str,
        _: &Session,
        _: String,
        _: Vec<Value>,
    ) -> Result<QueryResult, Error> {
        Err(Error::NoSuchDatabase)
    }

    async fn batch(
        &self,
        _: &str,
        _: &Session,
        _: Vec<Statement>,
    ) -> Result<Vec<QueryResult>, Error> {
        Err(Error::NoSuchDatabase)
    }
}

/// One backend per binding name, each of its own kind (PostgreSQL, libSQL, ...). A name that is
/// not listed is unknown; of two entries with one name the first is used.
pub struct SqlBackends(Vec<(String, Arc<dyn SqlBackend>)>);

impl SqlBackends {
    pub fn new(backends: Vec<(String, Arc<dyn SqlBackend>)>) -> Self {
        Self(backends)
    }

    fn get(&self, name: &str) -> Result<&dyn SqlBackend, Error> {
        self.0
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, backend)| backend.as_ref())
            .ok_or(Error::NoSuchDatabase)
    }
}

#[async_trait::async_trait]
impl SqlBackend for SqlBackends {
    async fn open(&self, name: &str) -> Result<(), Error> {
        self.get(name)?.open(name).await
    }

    async fn query(
        &self,
        name: &str,
        session: &Session,
        sql: String,
        params: Vec<Value>,
    ) -> Result<QueryResult, Error> {
        self.get(name)?.query(name, session, sql, params).await
    }

    async fn batch(
        &self,
        name: &str,
        session: &Session,
        statements: Vec<Statement>,
    ) -> Result<Vec<QueryResult>, Error> {
        self.get(name)?.batch(name, session, statements).await
    }
}

/// Secret holding the connection URL of binding `<name>`.
// ponytail: POC binding via secrets; first-class `db_connectors` in the app config replaces it.
pub const SQL_SECRET_PREFIX: &str = "FASTEDGE_DB_SQL_";

/// Connection URL of binding `name` from the app's secrets.
pub fn secret_connector(secrets: &SecretStore, name: &str) -> Result<String, Error> {
    match crate::connector_secret(secrets, SQL_SECRET_PREFIX, name) {
        Ok(Some(url)) => Ok(url),
        Ok(None) => Err(Error::NoSuchDatabase),
        Err(()) => Err(Error::InternalError),
    }
}

impl DbImpl {
    /// Handle rep for SQL binding `name`, shared by `sql-sync` and `sql`.
    pub(crate) async fn sql_open_rep(&mut self, name: String) -> Result<u32, Error> {
        self.sql.open(&name).await?;
        let rep = open_rep(&mut self.sql_open, name);
        self.sql_sessions
            .resize_with(self.sql_open.len(), Session::default);
        Ok(rep)
    }

    /// Binding name and session of SQL handle `rep`, taking one call from the budget.
    pub(crate) fn sql_call(&mut self, rep: u32) -> Result<(String, Session), Error> {
        let name = open_name(&self.sql_open, rep).ok_or(Error::InternalError)?;
        if !self.take_call() {
            return Err(Error::Limit("too many database calls".into()));
        }
        Ok((name, self.sql_sessions[rep as usize].clone()))
    }
}

impl sql_types::Host for DbImpl {}
impl sql_sync::Host for DbImpl {}

impl sql_sync::HostDatabase for DbImpl {
    async fn open(&mut self, name: String) -> Result<Resource<Database>, Error> {
        Ok(Resource::new_own(self.sql_open_rep(name).await?))
    }

    async fn query(
        &mut self,
        db: Resource<Database>,
        sql: String,
        params: Vec<Value>,
    ) -> Result<QueryResult, Error> {
        let (name, session) = self.sql_call(db.rep())?;
        self.paused(self.sql.query(&name, &session, sql, params))
            .await
    }

    async fn batch(
        &mut self,
        db: Resource<Database>,
        statements: Vec<Statement>,
    ) -> Result<Vec<QueryResult>, Error> {
        let (name, session) = self.sql_call(db.rep())?;
        self.paused(self.sql.batch(&name, &session, statements))
            .await
    }

    async fn drop(&mut self, _db: Resource<Database>) -> wasmtime::Result<()> {
        Ok(())
    }
}

/// PostgreSQL built-in types: (OID, array OID, `pg_type.typname`), from `pg_type.dat` (REL_17_STABLE).
const BUILTIN_TYPES: &[(u32, u32, &str)] = &[
    (16, 1000, "bool"),
    (17, 1001, "bytea"),
    (18, 1002, "char"),
    (19, 1003, "name"),
    (20, 1016, "int8"),
    (21, 1005, "int2"),
    (23, 1007, "int4"),
    (25, 1009, "text"),
    (26, 1028, "oid"),
    (114, 199, "json"),
    (142, 143, "xml"),
    (600, 1017, "point"),
    (601, 1018, "lseg"),
    (602, 1019, "path"),
    (603, 1020, "box"),
    (604, 1027, "polygon"),
    (628, 629, "line"),
    (650, 651, "cidr"),
    (700, 1021, "float4"),
    (701, 1022, "float8"),
    (718, 719, "circle"),
    (774, 775, "macaddr8"),
    (790, 791, "money"),
    (829, 1040, "macaddr"),
    (869, 1041, "inet"),
    (1042, 1014, "bpchar"),
    (1043, 1015, "varchar"),
    (1082, 1182, "date"),
    (1083, 1183, "time"),
    (1114, 1115, "timestamp"),
    (1184, 1185, "timestamptz"),
    (1186, 1187, "interval"),
    (1266, 1270, "timetz"),
    (1560, 1561, "bit"),
    (1562, 1563, "varbit"),
    (1700, 1231, "numeric"),
    (2950, 2951, "uuid"),
    (3220, 3221, "pg_lsn"),
    (3614, 3643, "tsvector"),
    (3615, 3645, "tsquery"),
    (3802, 3807, "jsonb"),
    (3904, 3905, "int4range"),
    (3906, 3907, "numrange"),
    (3908, 3909, "tsrange"),
    (3910, 3911, "tstzrange"),
    (3912, 3913, "daterange"),
    (3926, 3927, "int8range"),
    (4072, 4073, "jsonpath"),
];

/// PostgreSQL's name for a built-in type OID; arrays as `<element>[]`. Empty for OIDs it does not
/// know (user types such as enums and domains, extensions). Every PostgreSQL backend names columns
/// the same way; one that knows the type's name (the native one) falls back to it.
pub fn type_name(oid: u32) -> String {
    BUILTIN_TYPES
        .iter()
        .find_map(|&(scalar, array, name)| {
            (oid == scalar)
                .then(|| name.to_string())
                .or_else(|| (oid == array).then(|| format!("{name}[]")))
        })
        .unwrap_or_default()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sql_sync::HostDatabase;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    pub(crate) struct Echo;

    #[async_trait::async_trait]
    impl SqlBackend for Echo {
        async fn open(&self, name: &str) -> Result<(), Error> {
            (name == "main").then_some(()).ok_or(Error::NoSuchDatabase)
        }

        async fn query(
            &self,
            _: &str,
            _: &Session,
            _: String,
            _: Vec<Value>,
        ) -> Result<QueryResult, Error> {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            Ok(QueryResult {
                columns: vec![],
                rows: vec![],
                row_count: 0,
            })
        }

        async fn batch(
            &self,
            _: &str,
            _: &Session,
            _: Vec<Statement>,
        ) -> Result<Vec<QueryResult>, Error> {
            Ok(vec![])
        }
    }

    /// Answers each query with the session's previous token and stores the query text as the new
    /// one, so a test sees what the backend got from earlier calls.
    struct Remember;

    #[async_trait::async_trait]
    impl SqlBackend for Remember {
        async fn open(&self, _: &str) -> Result<(), Error> {
            Ok(())
        }

        async fn query(
            &self,
            _: &str,
            session: &Session,
            sql: String,
            _: Vec<Value>,
        ) -> Result<QueryResult, Error> {
            let previous = session.token();
            session.set_token(sql);
            Ok(QueryResult {
                columns: vec![],
                rows: vec![previous.map_or(vec![], |t| vec![Value::Text(t)])],
                row_count: 0,
            })
        }

        async fn batch(
            &self,
            _: &str,
            _: &Session,
            _: Vec<Statement>,
        ) -> Result<Vec<QueryResult>, Error> {
            Ok(vec![])
        }
    }

    #[tokio::test]
    async fn session_is_per_binding_and_kept_across_calls() {
        let mut db = DbImpl::new(Arc::new(Remember), Arc::new(crate::kv::NoKvBackend), None);
        let previous = |r: QueryResult| match r
            .rows
            .into_iter()
            .next()
            .and_then(|row| row.into_iter().next())
        {
            Some(Value::Text(t)) => Some(t),
            _ => None,
        };

        let a = db.open("a".into()).await.unwrap();
        let b = db.open("b".into()).await.unwrap();
        let a2 = db.open("a".into()).await.unwrap();

        let r = db.query(a, "a1".into(), vec![]).await.unwrap();
        assert_eq!(previous(r), None);
        let r = db.query(b, "b1".into(), vec![]).await.unwrap();
        assert_eq!(previous(r), None, "another binding has its own session");
        let r = db.query(a2, "a2".into(), vec![]).await.unwrap();
        assert_eq!(
            previous(r).as_deref(),
            Some("a1"),
            "same binding, same session"
        );

        // A new request (store) starts with empty sessions.
        let mut next = DbImpl::new(Arc::new(Remember), Arc::new(crate::kv::NoKvBackend), None);
        let a = next.open("a".into()).await.unwrap();
        assert_eq!(
            previous(next.query(a, "x".into(), vec![]).await.unwrap()),
            None
        );
    }

    #[tokio::test]
    async fn open_limit_and_epoch_credit() {
        let counter = Arc::new(AtomicU64::new(0));
        let mut db = DbImpl::new(
            Arc::new(Echo),
            Arc::new(crate::kv::NoKvBackend),
            Some(counter.clone()),
        );

        assert!(matches!(
            db.open("nope".into()).await,
            Err(Error::NoSuchDatabase)
        ));
        let a = db.open("main".into()).await.unwrap();
        let b = db.open("main".into()).await.unwrap();
        assert_eq!(a.rep(), b.rep());

        db.query(a, "select 1".into(), vec![]).await.unwrap();
        assert!(counter.load(Ordering::Relaxed) >= 20);

        db.calls_left = 0;
        assert!(matches!(
            db.query(b, "select 1".into(), vec![]).await,
            Err(Error::Limit(_))
        ));
    }
}
