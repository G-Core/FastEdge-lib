//! `gcore:db/kv-sync`: Database KV host functions.
use crate::{DbImpl, open_name, open_rep};
use reactor::gcore::db::{kv_sync, kv_types};
use secret::SecretStore;
use wasmtime::component::Resource;

pub use crate::Session;
pub use kv_sync::Database;
pub use kv_types::{
    Error, ExpireOp, IncrOp, KvValue, Op, OpError, OpResult, SetCondition, SetOp, SetOptions,
};

/// Operations one `batch` may hold.
pub const MAX_BATCH_OPS: usize = 50;

/// Largest TTL accepted (2^53 ms, ~285,000 years): keeps `now + ttl` far from overflow in every
/// backend and exact in a Lua number.
pub const MAX_TTL_MS: u64 = 1 << 53;

/// Backend trait for KV connectors. `name` is the binding the app opened.
///
/// Ops reach the backend already checked (see [`check`]); each result must be the
/// [`OpResult`] variant of its op. `session` is this request's state for the binding: a backend
/// with read replicas keeps its replication token there, so the request reads its own writes.
#[async_trait::async_trait]
pub trait KvBackend: Send + Sync {
    /// Check that binding `name` exists. `Err(Error::NoSuchDatabase)` if not.
    async fn open(&self, name: &str) -> Result<(), Error>;

    /// Run one operation.
    async fn execute(&self, name: &str, session: &Session, op: Op) -> Result<OpResult, Error>;

    /// Run several operations atomically (see the WIT `batch` contract). Never empty.
    async fn batch(
        &self,
        name: &str,
        session: &Session,
        ops: Vec<Op>,
    ) -> Result<Vec<OpResult>, Error>;
}

/// Backend for apps without KV bindings: every binding is unknown.
pub struct NoKvBackend;

#[async_trait::async_trait]
impl KvBackend for NoKvBackend {
    async fn open(&self, _name: &str) -> Result<(), Error> {
        Err(Error::NoSuchDatabase)
    }

    async fn execute(&self, _: &str, _: &Session, _: Op) -> Result<OpResult, Error> {
        Err(Error::NoSuchDatabase)
    }

    async fn batch(&self, _: &str, _: &Session, _: Vec<Op>) -> Result<Vec<OpResult>, Error> {
        Err(Error::NoSuchDatabase)
    }
}

/// Secret holding the connector URL of KV binding `<name>`.
// ponytail: POC binding via secrets; first-class `db_connectors` in the app config replaces it.
pub const KV_SECRET_PREFIX: &str = "FASTEDGE_DB_KV_";

/// Connector URL of KV binding `name` from the app's secrets.
pub fn secret_connector(secrets: &SecretStore, name: &str) -> Result<String, Error> {
    match crate::connector_secret(secrets, KV_SECRET_PREFIX, name) {
        Ok(Some(url)) => Ok(url),
        Ok(None) => Err(Error::NoSuchDatabase),
        Err(()) => Err(Error::InternalError),
    }
}

/// Host-side checks every backend relies on: values are UTF-8 (v1), TTLs in `1..=MAX_TTL_MS`.
/// `index` is the op's position in a batch.
pub fn check(op: &Op, index: Option<u32>) -> Result<(), Error> {
    let ttl = match op {
        Op::Set(set) => {
            if std::str::from_utf8(&set.value).is_err() {
                return Err(Error::Limit("value is not valid UTF-8".into()));
            }
            set.options.ttl_ms
        }
        Op::Expire(expire) => Some(expire.ttl_ms),
        _ => None,
    };
    match ttl {
        Some(0) => Err(invalid(index, "ttl-ms must be greater than 0")),
        Some(ms) if ms > MAX_TTL_MS => Err(invalid(index, "ttl-ms too large")),
        _ => Ok(()),
    }
}

fn invalid(op_index: Option<u32>, message: &str) -> Error {
    Error::Operation(OpError {
        op_index,
        code: None,
        message: message.into(),
    })
}

impl DbImpl {
    /// Handle rep for KV binding `name`, shared by `kv-sync` and `kv`.
    pub(crate) async fn kv_open_rep(&mut self, name: String) -> Result<u32, Error> {
        self.kv.open(&name).await?;
        let rep = open_rep(&mut self.kv_open, name);
        self.kv_sessions
            .resize_with(self.kv_open.len(), Session::default);
        Ok(rep)
    }

    /// Before a call on handle `rep`: checks `ops` (a batch if `batch`), takes one call from the
    /// budget, returns the binding name and session.
    pub(crate) fn kv_call(
        &mut self,
        rep: u32,
        ops: &[Op],
        batch: bool,
    ) -> Result<(String, Session), Error> {
        let name = open_name(&self.kv_open, rep).ok_or(Error::InternalError)?;
        if ops.len() > MAX_BATCH_OPS {
            return Err(Error::Limit(format!(
                "more than {MAX_BATCH_OPS} operations in a batch"
            )));
        }
        for (i, op) in ops.iter().enumerate() {
            check(op, batch.then_some(i as u32))?;
        }
        if !self.take_call() {
            return Err(Error::Limit("too many database calls".into()));
        }
        Ok((name, self.kv_sessions[rep as usize].clone()))
    }

    async fn kv_execute(&mut self, db: &Resource<Database>, op: Op) -> Result<OpResult, Error> {
        let (name, session) = self.kv_call(db.rep(), std::slice::from_ref(&op), false)?;
        self.paused(self.kv.execute(&name, &session, op)).await
    }
}

impl kv_types::Host for DbImpl {}
impl kv_sync::Host for DbImpl {}

impl kv_sync::HostDatabase for DbImpl {
    async fn open(&mut self, name: String) -> Result<Resource<Database>, Error> {
        Ok(Resource::new_own(self.kv_open_rep(name).await?))
    }

    async fn get(&mut self, db: Resource<Database>, key: String) -> Result<Option<KvValue>, Error> {
        match self.kv_execute(&db, Op::Get(key)).await? {
            OpResult::Get(v) => Ok(v),
            _ => Err(Error::InternalError),
        }
    }

    async fn exists(&mut self, db: Resource<Database>, key: String) -> Result<bool, Error> {
        match self.kv_execute(&db, Op::Exists(key)).await? {
            OpResult::Exists(b) => Ok(b),
            _ => Err(Error::InternalError),
        }
    }

    async fn set(
        &mut self,
        db: Resource<Database>,
        key: String,
        value: KvValue,
        options: SetOptions,
    ) -> Result<bool, Error> {
        let op = Op::Set(SetOp {
            key,
            value,
            options,
        });
        match self.kv_execute(&db, op).await? {
            OpResult::Set(b) => Ok(b),
            _ => Err(Error::InternalError),
        }
    }

    async fn delete(&mut self, db: Resource<Database>, key: String) -> Result<bool, Error> {
        match self.kv_execute(&db, Op::Delete(key)).await? {
            OpResult::Delete(b) => Ok(b),
            _ => Err(Error::InternalError),
        }
    }

    async fn incr(
        &mut self,
        db: Resource<Database>,
        key: String,
        delta: i64,
    ) -> Result<i64, Error> {
        match self
            .kv_execute(&db, Op::Incr(IncrOp { key, delta }))
            .await?
        {
            OpResult::Incr(n) => Ok(n),
            _ => Err(Error::InternalError),
        }
    }

    async fn expire(
        &mut self,
        db: Resource<Database>,
        key: String,
        ttl_ms: u64,
    ) -> Result<bool, Error> {
        match self
            .kv_execute(&db, Op::Expire(ExpireOp { key, ttl_ms }))
            .await?
        {
            OpResult::Expire(b) => Ok(b),
            _ => Err(Error::InternalError),
        }
    }

    async fn batch(
        &mut self,
        db: Resource<Database>,
        ops: Vec<Op>,
    ) -> Result<Vec<OpResult>, Error> {
        if ops.is_empty() {
            return Ok(vec![]);
        }
        let (name, session) = self.kv_call(db.rep(), &ops, true)?;
        self.paused(self.kv.batch(&name, &session, ops)).await
    }

    async fn drop(&mut self, _db: Resource<Database>) -> wasmtime::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kv_sync::HostDatabase;
    use std::sync::Arc;
    struct Echo;

    #[async_trait::async_trait]
    impl KvBackend for Echo {
        async fn open(&self, name: &str) -> Result<(), Error> {
            (name == "main").then_some(()).ok_or(Error::NoSuchDatabase)
        }

        async fn execute(&self, _: &str, session: &Session, op: Op) -> Result<OpResult, Error> {
            // Echo the previous call's token back in the result's key position.
            let seen = session.token();
            session.set_token(format!("{}+", seen.clone().unwrap_or_default()));
            if let (Op::Exists(_), Some(t)) = (&op, seen) {
                return Ok(OpResult::Exists(t == "+"));
            }
            Ok(match op {
                Op::Get(_) => OpResult::Get(Some(b"v".to_vec())),
                Op::Set(_) => OpResult::Set(true),
                _ => OpResult::Exists(true),
            })
        }

        async fn batch(&self, _: &str, _: &Session, ops: Vec<Op>) -> Result<Vec<OpResult>, Error> {
            Ok(ops.iter().map(|_| OpResult::Delete(true)).collect())
        }
    }

    fn set(value: &[u8], ttl_ms: Option<u64>) -> Op {
        Op::Set(SetOp {
            key: "k".into(),
            value: value.to_vec(),
            options: SetOptions {
                ttl_ms,
                condition: SetCondition::Always,
            },
        })
    }

    #[test]
    fn checks() {
        assert!(check(&set(b"ok", Some(1)), None).is_ok());
        assert!(matches!(
            check(&set(&[0xff], None), None),
            Err(Error::Limit(_))
        ));
        assert!(matches!(
            check(&set(b"ok", Some(0)), Some(3)),
            Err(Error::Operation(OpError {
                op_index: Some(3),
                ..
            }))
        ));
        let expire = |ttl_ms| {
            Op::Expire(ExpireOp {
                key: "k".into(),
                ttl_ms,
            })
        };
        assert!(check(&expire(MAX_TTL_MS), None).is_ok());
        assert!(check(&expire(MAX_TTL_MS + 1), None).is_err());
    }

    #[tokio::test]
    async fn handles_budget_and_batch_limits() {
        let mut db = DbImpl::new(Arc::new(crate::sql::NoSqlBackend), Arc::new(Echo), None);
        assert!(matches!(
            db.open("nope".into()).await,
            Err(Error::NoSuchDatabase)
        ));
        let a = db.open("main".into()).await.unwrap();
        let b = db.open("main".into()).await.unwrap();
        assert_eq!(a.rep(), b.rep());
        let h = || Resource::<Database>::new_borrow(a.rep());

        assert_eq!(db.get(h(), "k".into()).await.unwrap(), Some(b"v".to_vec()));
        // The session carries the first call's token to the next call on the binding.
        assert!(db.exists(h(), "k".into()).await.unwrap());
        // A result of the wrong variant is a backend bug, not a value.
        assert!(matches!(
            db.delete(h(), "k".into()).await,
            Err(Error::InternalError)
        ));
        assert!(db.batch(h(), vec![]).await.unwrap().is_empty());
        let too_many = (0..=MAX_BATCH_OPS).map(|_| Op::Get("k".into())).collect();
        assert!(matches!(
            db.batch(h(), too_many).await,
            Err(Error::Limit(_))
        ));

        db.calls_left = 0;
        assert!(matches!(
            db.get(h(), "k".into()).await,
            Err(Error::Limit(_))
        ));
    }
}
