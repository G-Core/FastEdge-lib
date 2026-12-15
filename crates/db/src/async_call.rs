//! Plumbing shared by the async interfaces (`gcore:db/sql`, `gcore:db/kv`): each call runs as
//! a task; the guest polls its future.
use crate::{DbImpl, EpochCredit};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use tokio::task::JoinHandle;
use wasmtime::component::{HasData, Resource, ResourceTable};
use wasmtime_wasi_io::poll::Pollable;

/// Linker view: `gcore:db` state plus the store's resource table, where futures and pollables
/// live.
pub struct DbAsync<'a> {
    pub db: &'a mut DbImpl,
    pub table: &'a mut ResourceTable,
}

/// [`HasData`] marker for `sql::add_to_linker` and `kv::add_to_linker`.
pub struct DbAsyncData;

impl HasData for DbAsyncData {
    type Data<'a> = DbAsync<'a>;
}

/// The `internal-error` case of an interface's error type.
pub(crate) trait Internal {
    fn internal() -> Self;
}

impl Internal for crate::sql::Error {
    fn internal() -> Self {
        crate::sql::Error::InternalError
    }
}

impl Internal for crate::kv::Error {
    fn internal() -> Self {
        crate::kv::Error::InternalError
    }
}

/// A database call in flight, then its result.
pub(crate) enum Pending<R, E> {
    /// The call's task, and the credit a wait for it draws on (see [`EpochCredit`]).
    Running(Task<R, E>, Option<Arc<EpochCredit>>),
    Done(Result<R, E>),
    Taken,
}

/// The call's task, aborted when dropped (e.g. the guest drops the future or the request ends).
pub(crate) struct Task<R, E>(JoinHandle<Result<R, E>>);

impl<R, E> Drop for Task<R, E> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[wasmtime_wasi_io::async_trait]
impl<R: Send + 'static, E: Internal + Send + 'static> Pollable for Pending<R, E> {
    async fn ready(&mut self) {
        if let Pending::Running(task, credit) = self {
            // The guest waits on this call exactly while this future is polled (from `poll`):
            // the task runs on either way, so only this is credited against the epoch deadline.
            // Dropped on completion and when the guest stops waiting (another pollable won).
            let _waiting = credit.as_ref().map(EpochCredit::enter);
            let result = (&mut task.0).await.unwrap_or_else(|_| Err(E::internal()));
            *self = Pending::Done(result);
        }
    }
}

impl<R, E: Internal> Pending<R, E> {
    /// The result once ready (only once; then `internal-error`), `None` before.
    pub(crate) fn take(&mut self) -> Option<Result<R, E>> {
        if let Pending::Running(task, _) = self {
            let Poll::Ready(result) =
                Pin::new(&mut task.0).poll(&mut Context::from_waker(Waker::noop()))
            else {
                return None;
            };
            *self = Pending::Done(result.unwrap_or_else(|_| Err(E::internal())));
        }
        match std::mem::replace(self, Pending::Taken) {
            Pending::Done(result) => Some(result),
            _ => Some(Err(E::internal())),
        }
    }
}

impl DbImpl {
    /// Start `call` as a task. The time the guest then waits for it is credited against the
    /// epoch deadline ([`Pending::ready`]); the time it runs beside the guest is not. `Err` (bad
    /// handle, budget spent) resolves at once.
    pub(crate) fn spawn<R, E, F>(&self, call: Result<F, E>) -> Pending<R, E>
    where
        R: Send + 'static,
        E: Send + 'static,
        F: Future<Output = Result<R, E>> + Send + 'static,
    {
        match call {
            Ok(call) => Pending::Running(Task(tokio::spawn(call)), self.epoch_credit.clone()),
            Err(e) => Pending::Done(Err(e)),
        }
    }
}

/// Resource `rep` of the store's table, as the `Pending` it holds.
pub(crate) fn pending<R, E>(rep: u32) -> Resource<Pending<R, E>> {
    Resource::new_borrow(rep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kv::NoKvBackend;
    use crate::sql::NoSqlBackend;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use wasmtime_wasi_io::poll::Pollable;

    fn db() -> (DbImpl, Arc<AtomicU64>) {
        let counter = Arc::new(AtomicU64::new(0));
        let db = DbImpl::new(
            Arc::new(NoSqlBackend),
            Arc::new(NoKvBackend),
            Some(counter.clone()),
        );
        (db, counter)
    }

    fn call(ms: u64) -> impl Future<Output = Result<(), ()>> + Send + 'static {
        async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok(())
        }
    }

    impl Internal for () {
        fn internal() -> Self {}
    }

    /// Guest computation overlapping a pending call stays on the guest's clock.
    #[tokio::test]
    async fn only_the_wait_is_credited() {
        let (db, counter) = db();
        let mut pending = db.spawn(Ok(call(40)));
        // The guest runs on for longer than the call takes, without polling it.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        // Then waits: the call is done, so nothing to credit.
        pending.ready().await;
        assert!(counter.load(Ordering::Relaxed) <= 1);
        assert!(matches!(pending.take(), Some(Ok(()))));

        // A wait for the whole call is credited whole.
        let mut pending = db.spawn(Ok(call(30)));
        pending.ready().await;
        assert!(counter.load(Ordering::Relaxed) >= 30);
    }

    /// Set once the call's future is dropped: finished, or aborted with its task.
    struct Finished(Arc<AtomicU64>);

    impl Drop for Finished {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn slow_call(
        ms: u64,
    ) -> (
        impl Future<Output = Result<(), ()>> + Send + 'static,
        Arc<AtomicU64>,
    ) {
        let finished = Arc::new(AtomicU64::new(0));
        let guard = Finished(finished.clone());
        let call = async move {
            let _guard = guard;
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok(())
        };
        (call, finished)
    }

    async fn settled(finished: &AtomicU64) -> bool {
        for _ in 0..100 {
            if finished.load(Ordering::Relaxed) == 1 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        false
    }

    /// Dropping an unresolved future (the guest dropped it, or the request ended) aborts the
    /// backend task; giving up only a wait on it does not.
    #[tokio::test]
    async fn dropping_the_future_aborts_the_call_but_a_given_up_wait_does_not() {
        let (db, _) = db();
        let (call, finished) = slow_call(10_000);
        let pending = db.spawn(Ok(call));
        drop(pending);
        assert!(settled(&finished).await, "task not aborted with its future");

        let (call, finished) = slow_call(50);
        let mut pending = db.spawn(Ok(call));
        let waited = tokio::time::timeout(Duration::from_millis(10), pending.ready()).await;
        assert!(waited.is_err());
        assert_eq!(
            finished.load(Ordering::Relaxed),
            0,
            "task aborted by a given-up wait"
        );
        pending.ready().await;
        assert!(matches!(pending.take(), Some(Ok(()))));
        assert_eq!(finished.load(Ordering::Relaxed), 1);
    }

    /// A wait the guest gives up on (another pollable was ready first) is credited up to then.
    #[tokio::test]
    async fn a_cancelled_wait_is_credited_so_far() {
        let (db, counter) = db();
        let mut pending = db.spawn(Ok(call(200)));
        let started = std::time::Instant::now();
        let waited = tokio::time::timeout(Duration::from_millis(30), pending.ready()).await;
        assert!(waited.is_err());
        let credited = counter.load(Ordering::Relaxed);
        assert!(credited >= 30, "{credited}");
        assert!(credited <= started.elapsed().as_millis() as u64);
        assert!(pending.take().is_none());
    }
}
