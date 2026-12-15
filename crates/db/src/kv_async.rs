//! `gcore:db/kv`, the async variant of `kv-sync`. Plumbing in [`crate::async_call`].
use crate::async_call::{DbAsync, Pending, pending};
use crate::kv::{Error, Op, OpResult};
use reactor::gcore::db::kv;
use wasmtime::component::Resource;
use wasmtime_wasi_io::poll::{DynPollable, subscribe};

impl kv::Host for DbAsync<'_> {}

impl kv::HostDatabase for DbAsync<'_> {
    async fn open(
        &mut self,
        name: String,
    ) -> wasmtime::Result<Result<Resource<kv::Database>, Error>> {
        Ok(self.db.kv_open_rep(name).await.map(Resource::new_own))
    }

    async fn execute(
        &mut self,
        db: Resource<kv::Database>,
        op: Op,
    ) -> wasmtime::Result<Resource<kv::FutureOpResult>> {
        let backend = self.db.kv.clone();
        let call = self
            .db
            .kv_call(db.rep(), std::slice::from_ref(&op), false)
            .map(|(name, session)| async move { backend.execute(&name, &session, op).await });
        let pending = self.db.spawn(call);
        Ok(Resource::new_own(self.table.push(pending)?.rep()))
    }

    async fn batch(
        &mut self,
        db: Resource<kv::Database>,
        ops: Vec<Op>,
    ) -> wasmtime::Result<Resource<kv::FutureBatchResult>> {
        let pending = if ops.is_empty() {
            Pending::Done(Ok(vec![]))
        } else {
            let backend = self.db.kv.clone();
            let call = self
                .db
                .kv_call(db.rep(), &ops, true)
                .map(|(name, session)| async move { backend.batch(&name, &session, ops).await });
            self.db.spawn(call)
        };
        Ok(Resource::new_own(self.table.push(pending)?.rep()))
    }

    async fn drop(&mut self, _db: Resource<kv::Database>) -> wasmtime::Result<()> {
        Ok(())
    }
}

impl kv::HostFutureOpResult for DbAsync<'_> {
    async fn subscribe(
        &mut self,
        this: Resource<kv::FutureOpResult>,
    ) -> wasmtime::Result<Resource<DynPollable>> {
        subscribe(self.table, pending::<OpResult, Error>(this.rep()))
    }

    async fn get(
        &mut self,
        this: Resource<kv::FutureOpResult>,
    ) -> wasmtime::Result<Option<Result<OpResult, Error>>> {
        Ok(self.table.get_mut(&pending(this.rep()))?.take())
    }

    async fn drop(&mut self, this: Resource<kv::FutureOpResult>) -> wasmtime::Result<()> {
        self.table
            .delete(Resource::<Pending<OpResult, Error>>::new_own(this.rep()))?;
        Ok(())
    }
}

impl kv::HostFutureBatchResult for DbAsync<'_> {
    async fn subscribe(
        &mut self,
        this: Resource<kv::FutureBatchResult>,
    ) -> wasmtime::Result<Resource<DynPollable>> {
        subscribe(self.table, pending::<Vec<OpResult>, Error>(this.rep()))
    }

    async fn get(
        &mut self,
        this: Resource<kv::FutureBatchResult>,
    ) -> wasmtime::Result<Option<Result<Vec<OpResult>, Error>>> {
        Ok(self.table.get_mut(&pending(this.rep()))?.take())
    }

    async fn drop(&mut self, this: Resource<kv::FutureBatchResult>) -> wasmtime::Result<()> {
        self.table
            .delete(Resource::<Pending<Vec<OpResult>, Error>>::new_own(
                this.rep(),
            ))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DbImpl;
    use crate::kv::{KvBackend, Session};
    use kv::{HostDatabase, HostFutureOpResult};
    use std::sync::Arc;
    use wasmtime::component::ResourceTable;
    use wasmtime_wasi_io::poll::Pollable;

    /// `get` returns how many calls this request's session saw before it.
    struct Counter;

    #[async_trait::async_trait]
    impl KvBackend for Counter {
        async fn open(&self, _: &str) -> Result<(), Error> {
            Ok(())
        }

        async fn execute(&self, _: &str, session: &Session, _: Op) -> Result<OpResult, Error> {
            let seen = session.token().unwrap_or_default();
            session.set_token(format!("{seen}+"));
            Ok(OpResult::Get(Some(seen.into_bytes())))
        }

        async fn batch(&self, _: &str, _: &Session, ops: Vec<Op>) -> Result<Vec<OpResult>, Error> {
            Ok(ops.iter().map(|_| OpResult::Delete(true)).collect())
        }
    }

    #[tokio::test]
    async fn futures_session_and_budget() {
        let mut db = DbImpl::new(Arc::new(crate::sql::NoSqlBackend), Arc::new(Counter), None);
        let mut table = ResourceTable::new();
        let mut kv = DbAsync {
            db: &mut db,
            table: &mut table,
        };
        let main = kv.open("main".into()).await.unwrap().unwrap();
        let h = || Resource::<kv::Database>::new_borrow(main.rep());

        let mut results = vec![];
        for _ in 0..2 {
            let f = kv.execute(h(), Op::Get("k".into())).await.unwrap();
            kv.table
                .get_mut(&pending::<OpResult, Error>(f.rep()))
                .unwrap()
                .ready()
                .await;
            results.push(format!(
                "{:?}",
                kv.get(Resource::new_borrow(f.rep())).await.unwrap()
            ));
            HostFutureOpResult::drop(&mut kv, f).await.unwrap();
        }
        // The second call saw the first call's token: the session spans the request's calls.
        assert_eq!(
            results[0],
            format!("{:?}", Some(Ok::<_, Error>(OpResult::Get(Some(vec![])))))
        );
        assert_eq!(
            results[1],
            format!(
                "{:?}",
                Some(Ok::<_, Error>(OpResult::Get(Some(b"+".to_vec()))))
            )
        );

        let f = kv.batch(h(), vec![]).await.unwrap();
        assert!(matches!(
            kv::HostFutureBatchResult::get(&mut kv, Resource::new_borrow(f.rep()))
                .await
                .unwrap(),
            Some(Ok(v)) if v.is_empty()
        ));

        kv.db.calls_left = 0;
        let f = kv.execute(h(), Op::Get("k".into())).await.unwrap();
        assert!(matches!(
            kv.get(Resource::new_borrow(f.rep())).await.unwrap(),
            Some(Err(Error::Limit(_)))
        ));
    }
}
