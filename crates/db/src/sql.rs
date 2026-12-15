//! `gcore:db/sql-sync`: SQL host functions. The dialect is the bound database's; the backend
//! (e.g. Neon for PostgreSQL) is chosen by the embedder.
pub use crate::Session;
use crate::{DbImpl, open_name, open_rep};
use reactor::gcore::db::{sql_sync, sql_types};
use secret::SecretStore;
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
