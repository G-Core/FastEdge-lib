//! `gcore:db` host functions. Where a binding points and how calls reach it is an
//! [`sql::SqlBackend`] / [`kv::KvBackend`] supplied by the embedder; this crate links it
//! to the guest.
use secret::SecretStore;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod async_call;
pub mod kv;
mod kv_async;
pub mod sql;
mod sql_async;

pub use async_call::{DbAsync, DbAsyncData};

/// Database calls (SQL and KV together) one request may make.
// ponytail: fixed cap; make it a StoreBuilder option when plans need different limits.
pub const MAX_CALLS_PER_REQUEST: usize = 50;

/// Secret `<prefix><name>` as text. `Err(())`: unreadable (logged).
fn connector_secret(secrets: &SecretStore, prefix: &str, name: &str) -> Result<Option<String>, ()> {
    match secrets.get(format!("{prefix}{name}")) {
        Ok(Some(url)) => String::from_utf8(url).map(Some).map_err(|_| {
            // The value itself is a credential: never logged.
            tracing::error!(binding = name, "db connector secret is not valid UTF-8");
        }),
        Ok(None) => Ok(None),
        Err(error) => {
            tracing::error!(cause=?error, "decrypting db connector secret");
            Err(())
        }
    }
}

/// Per-request, per-binding state a backend passes from one call to the next, e.g. a replication
/// token (Upstash's `upstash-sync-token`, Edge DB's commit sequence) so the request reads its own
/// writes. Opaque to the host; starts empty with each request. Shared by SQL and KV.
#[derive(Clone, Default)]
pub struct Session(Arc<Mutex<Option<String>>>);

impl Session {
    pub fn token(&self) -> Option<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_token(&self, token: String) {
        self.update(|t| *t = Some(token));
    }

    /// Read and change the token atomically, e.g. to keep the newer of two (concurrent calls'
    /// replies can arrive out of order).
    pub fn update(&self, f: impl FnOnce(&mut Option<String>)) {
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

/// Per-store `gcore:db` host state, shared by the SQL and KV interfaces.
pub struct DbImpl {
    sql: Arc<dyn sql::SqlBackend>,
    kv: Arc<dyn kv::KvBackend>,
    // ponytail: handle rep = index into these Vecs (one entry per distinct name), freed with the store
    sql_open: Vec<String>,
    kv_open: Vec<String>,
    /// One per `sql_open` / `kv_open` entry.
    sql_sessions: Vec<Session>,
    kv_sessions: Vec<Session>,
    /// SQL and KV calls draw from the same budget.
    calls_left: usize,
    /// Time spent waiting on the database doesn't count against the epoch deadline.
    epoch_credit: Option<Arc<EpochCredit>>,
}

impl DbImpl {
    pub fn new(
        sql: Arc<dyn sql::SqlBackend>,
        kv: Arc<dyn kv::KvBackend>,
        epoch_pause_ms: Option<Arc<AtomicU64>>,
    ) -> Self {
        Self {
            sql,
            kv,
            sql_open: vec![],
            kv_open: vec![],
            sql_sessions: vec![],
            kv_sessions: vec![],
            calls_left: MAX_CALLS_PER_REQUEST,
            epoch_credit: epoch_pause_ms.map(EpochCredit::new),
        }
    }

    /// One call from the budget; `false` when it is spent.
    fn take_call(&mut self) -> bool {
        self.calls_left
            .checked_sub(1)
            .map(|left| self.calls_left = left)
            .is_some()
    }

    /// Runs a sync call: the guest is blocked in the host function for its whole duration, so all
    /// of it is a wait (see [`EpochCredit`]).
    async fn paused<R>(&self, call: impl Future<Output = R>) -> R {
        let _waiting = self.epoch_credit.as_ref().map(EpochCredit::enter);
        call.await
    }
}

/// Deposits into the epoch-pause counter the wall-clock time during which the guest **waits** on
/// a database call: blocked in a sync call, or suspended in `poll` on an async future
/// ([`async_call::Pending::ready`]). Time an async call spends in flight while the guest keeps
/// running is the guest's own and stays on its clock. Overlapping waits (a `poll` on several
/// futures) are credited once: the counter is the union of the busy periods, not their sum.
pub(crate) struct EpochCredit {
    epoch_pause_ms: Arc<AtomicU64>,
    busy: Mutex<Busy>,
}

struct Busy {
    /// Waits in progress.
    waiting: usize,
    /// Start of the current busy period, moved forward at every deposit.
    since: Instant,
    /// Sub-millisecond remainder of the last deposit, so many short waits don't each lose up to
    /// 1 ms (like `EpochRefund` in the runtime).
    carry: Duration,
}

/// One wait in progress; deposits the busy time so far when it ends (the call completed, or the
/// guest stopped waiting for it).
pub(crate) struct Waiting(Arc<EpochCredit>);

impl EpochCredit {
    fn new(epoch_pause_ms: Arc<AtomicU64>) -> Arc<Self> {
        Arc::new(Self {
            epoch_pause_ms,
            busy: Mutex::new(Busy {
                waiting: 0,
                since: Instant::now(),
                carry: Duration::ZERO,
            }),
        })
    }

    pub(crate) fn enter(self: &Arc<Self>) -> Waiting {
        self.enter_at(Instant::now())
    }

    fn enter_at(self: &Arc<Self>, now: Instant) -> Waiting {
        let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        if busy.waiting == 0 {
            busy.since = now;
        }
        busy.waiting += 1;
        Waiting(self.clone())
    }

    fn leave_at(&self, now: Instant) {
        let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        busy.waiting -= 1;
        // Deposit at every end of a wait, not only the last: the guest may resume on this result
        // while it still waits on others later, and the epoch deadline drains the counter then.
        // Moving the start forward keeps overlapping time from being credited twice.
        let total = busy.carry + now.saturating_duration_since(busy.since);
        let ms = total.as_millis() as u64;
        busy.carry = total - Duration::from_millis(ms);
        busy.since = now;
        if ms > 0 {
            self.epoch_pause_ms.fetch_add(ms, Ordering::Relaxed);
        }
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.leave_at(Instant::now());
    }
}

/// Handle rep for `name`. Reuses the entry of a name already open, so open/drop loops can't
/// grow `open`.
fn open_rep(open: &mut Vec<String>, name: String) -> u32 {
    let rep = match open.iter().position(|n| *n == name) {
        Some(i) => i,
        None => {
            open.push(name);
            open.len() - 1
        }
    };
    rep as u32
}

/// Binding name of handle `rep`.
fn open_name(open: &[String], rep: u32) -> Option<String> {
    open.get(rep as usize).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_waits_credit_once() {
        let counter = Arc::new(AtomicU64::new(0));
        let credit = EpochCredit::new(counter.clone());
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let a = credit.enter_at(ms(0));
        let b = credit.enter_at(ms(5));
        credit.leave_at(ms(20));
        std::mem::forget(a);
        // Credited as soon as the first wait ends: the guest may resume on its result.
        assert_eq!(counter.load(Ordering::Relaxed), 20);
        credit.leave_at(ms(40));
        std::mem::forget(b);
        // The union (40), not the sum (55).
        assert_eq!(counter.load(Ordering::Relaxed), 40);
    }

    #[test]
    fn fractional_waits_carry_over() {
        let counter = Arc::new(AtomicU64::new(0));
        let credit = EpochCredit::new(counter.clone());
        let t0 = Instant::now();
        // 40 separate waits of 10.9 ms, with a run of guest code between them.
        for i in 0..40u32 {
            let start = t0 + Duration::from_millis(i as u64 * 100);
            let w = credit.enter_at(start);
            credit.leave_at(start + Duration::from_micros(10_900));
            std::mem::forget(w);
        }
        // 436 ms, not 400: the remainders add up instead of being dropped at each deposit.
        assert_eq!(counter.load(Ordering::Relaxed), 436);
    }
}
