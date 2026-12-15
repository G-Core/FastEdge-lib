//! `gcore:db/sql`, the async variant of `sql-sync`. Plumbing in [`crate::async_call`].
use crate::async_call::{DbAsync, Pending, pending};
use crate::sql::{Error, QueryResult, Statement, Value};
use reactor::gcore::db::sql;
use wasmtime::component::Resource;
use wasmtime_wasi_io::poll::{DynPollable, subscribe};

impl sql::Host for DbAsync<'_> {}

impl sql::HostDatabase for DbAsync<'_> {
    async fn open(
        &mut self,
        name: String,
    ) -> wasmtime::Result<Result<Resource<sql::Database>, Error>> {
        Ok(self.db.sql_open_rep(name).await.map(Resource::new_own))
    }

    async fn query(
        &mut self,
        db: Resource<sql::Database>,
        sql: String,
        params: Vec<Value>,
    ) -> wasmtime::Result<Resource<sql::FutureQueryResult>> {
        let backend = self.db.sql.clone();
        let call = self
            .db
            .sql_call(db.rep())
            .map(
                |(name, session)| async move { backend.query(&name, &session, sql, params).await },
            );
        let pending = self.db.spawn(call);
        Ok(Resource::new_own(self.table.push(pending)?.rep()))
    }

    async fn batch(
        &mut self,
        db: Resource<sql::Database>,
        statements: Vec<Statement>,
    ) -> wasmtime::Result<Resource<sql::FutureBatchResult>> {
        let backend = self.db.sql.clone();
        let call = self
            .db
            .sql_call(db.rep())
            .map(|(name, session)| async move { backend.batch(&name, &session, statements).await });
        let pending = self.db.spawn(call);
        Ok(Resource::new_own(self.table.push(pending)?.rep()))
    }

    async fn drop(&mut self, _db: Resource<sql::Database>) -> wasmtime::Result<()> {
        Ok(())
    }
}

impl sql::HostFutureQueryResult for DbAsync<'_> {
    async fn subscribe(
        &mut self,
        this: Resource<sql::FutureQueryResult>,
    ) -> wasmtime::Result<Resource<DynPollable>> {
        subscribe(self.table, pending::<QueryResult, Error>(this.rep()))
    }

    async fn get(
        &mut self,
        this: Resource<sql::FutureQueryResult>,
    ) -> wasmtime::Result<Option<Result<QueryResult, Error>>> {
        Ok(self.table.get_mut(&pending(this.rep()))?.take())
    }

    async fn drop(&mut self, this: Resource<sql::FutureQueryResult>) -> wasmtime::Result<()> {
        self.table
            .delete(Resource::<Pending<QueryResult, Error>>::new_own(this.rep()))?;
        Ok(())
    }
}

impl sql::HostFutureBatchResult for DbAsync<'_> {
    async fn subscribe(
        &mut self,
        this: Resource<sql::FutureBatchResult>,
    ) -> wasmtime::Result<Resource<DynPollable>> {
        subscribe(self.table, pending::<Vec<QueryResult>, Error>(this.rep()))
    }

    async fn get(
        &mut self,
        this: Resource<sql::FutureBatchResult>,
    ) -> wasmtime::Result<Option<Result<Vec<QueryResult>, Error>>> {
        Ok(self.table.get_mut(&pending(this.rep()))?.take())
    }

    async fn drop(&mut self, this: Resource<sql::FutureBatchResult>) -> wasmtime::Result<()> {
        self.table
            .delete(Resource::<Pending<Vec<QueryResult>, Error>>::new_own(
                this.rep(),
            ))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DbImpl;
    use crate::sql::tests::Echo;
    use sql::{HostDatabase, HostFutureQueryResult};
    use std::sync::Arc;
    use wasmtime::component::ResourceTable;
    use wasmtime_wasi_io::poll::Pollable;

    #[tokio::test]
    async fn future_lifecycle_and_budget() {
        let mut db = DbImpl::new(Arc::new(Echo), Arc::new(crate::kv::NoKvBackend), None);
        let mut table = ResourceTable::new();
        let mut pg = DbAsync {
            db: &mut db,
            table: &mut table,
        };
        let main = pg.open("main".into()).await.unwrap().unwrap();

        let f = pg
            .query(Resource::new_borrow(main.rep()), "select 1".into(), vec![])
            .await
            .unwrap();
        let rep = f.rep();
        assert!(pg.get(Resource::new_borrow(rep)).await.unwrap().is_none());
        pg.table
            .get_mut(&pending::<QueryResult, Error>(rep))
            .unwrap()
            .ready()
            .await;
        assert!(matches!(
            pg.get(Resource::new_borrow(rep)).await.unwrap(),
            Some(Ok(_))
        ));
        assert!(matches!(
            pg.get(Resource::new_borrow(rep)).await.unwrap(),
            Some(Err(Error::InternalError))
        ));
        HostFutureQueryResult::drop(&mut pg, f).await.unwrap();

        pg.db.calls_left = 0;
        let f = pg
            .query(Resource::new_borrow(main.rep()), "select 1".into(), vec![])
            .await
            .unwrap();
        assert!(matches!(
            pg.get(Resource::new_borrow(f.rep())).await.unwrap(),
            Some(Err(Error::Limit(_)))
        ));
    }
}
