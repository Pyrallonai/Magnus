//! An append to the log and its apply to the state, done whole.
//!
//! The state must never run behind the log: when the log holds an event
//! this process did not apply, the server starts again in place from the
//! log (`log.rs`). A caller dropped between the append and the apply (a
//! client that went away mid-request, a timeout around work that emits)
//! left exactly that, and every such drop restarted the server, failing
//! every open request for seconds: the desktop app's Apps page said the
//! apps were unavailable and stopped answering (magnus-teams, 2026-11-09).
//! So the append and the apply run on a task of their own that finishes
//! whatever happens to its caller, holding the write lock until it has.

use crate::events::Ev;
use crate::log::{Event, Log};
use crate::state::State;
use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

/// The log, the state it folds into, and the lock that keeps appends in
/// the order they are applied.
pub struct Writer {
    pub log: Arc<Log>,
    pub state: Arc<RwLock<State>>,
    pub last_seq: Arc<AtomicI64>,
    lock: Arc<tokio::sync::Mutex<()>>,
    /// Debug builds only: the state directory, for `crash-after`.
    crash_dir: Option<PathBuf>,
}

/// What to append: each event with its actor and the person its content
/// belongs to.
pub struct Batch {
    pub evs: Vec<(String, Ev)>,
    pub owners: Vec<Option<String>>,
}

/// What a checked write decides under the writer lock against the current
/// `State` (`Writer::try_write`).
pub enum WritePlan<R, E> {
    /// Durably append `batch` and project it into `State`, returning `receipt`.
    Append(Batch, R),
    /// The command was already applied (idempotent replay): append nothing and
    /// return the existing receipt.
    Replay(R),
    /// State did not satisfy the expected preconditions: append nothing and
    /// return the typed conflict.
    Conflict(E),
}

/// The result of `Writer::try_write`.
pub enum WriteOutcome<R, E> {
    /// Events were durably appended and projected into `State`.
    Committed { events: Vec<Event>, receipt: R },
    /// No events were appended; an idempotent prior receipt was returned.
    Replayed(R),
    /// Preconditions failed under the write lock; nothing was appended.
    Conflict(E),
}

impl Writer {
    pub fn new(log: Log, state: State, crash_dir: Option<PathBuf>) -> Writer {
        let last_seq = Arc::new(AtomicI64::new(state.last_seq));
        Writer { log: Arc::new(log), state: Arc::new(RwLock::new(state)), last_seq, lock: Arc::new(tokio::sync::Mutex::new(())), crash_dir }
    }

    /// Evaluate `decide` against the current state under the write lock.
    /// Only `WritePlan::Append` touches the event log; `Replay` and `Conflict`
    /// return without I/O. A failed append projects nothing into `State` and
    /// leaves `last_seq` unchanged. Once a non-empty append starts, it goes on
    /// to the end even if this caller is dropped.
    pub async fn try_write<R, E>(&self, decide: impl FnOnce(&State) -> WritePlan<R, E>) -> Result<WriteOutcome<R, E>> {
        let guard = self.lock.clone().lock_owned().await;
        let plan = decide(&self.state.read().unwrap_or_else(PoisonError::into_inner));
        match plan {
            WritePlan::Replay(receipt) => {
                drop(guard);
                Ok(WriteOutcome::Replayed(receipt))
            }
            WritePlan::Conflict(conflict) => {
                drop(guard);
                Ok(WriteOutcome::Conflict(conflict))
            }
            WritePlan::Append(batch, receipt) => {
                if batch.evs.is_empty() {
                    drop(guard);
                    return Ok(WriteOutcome::Committed { events: Vec::new(), receipt });
                }
                let (log, state, last_seq, crash_dir) = (self.log.clone(), self.state.clone(), self.last_seq.clone(), self.crash_dir.clone());
                let whole: tokio::task::JoinHandle<Result<Vec<Event>>> = tokio::spawn(async move {
                    let es = match batch.evs.as_slice() {
                        [(actor, ev)] => vec![log.append(actor, ev, batch.owners.first().cloned().flatten().as_deref()).await?],
                        evs => log.append_all(evs, &batch.owners).await?,
                    };
                    crash_after(crash_dir, &es);
                    let mut s = state.write().unwrap_or_else(PoisonError::into_inner);
                    for e in &es {
                        s.apply(e);
                    }
                    let seq = s.last_seq;
                    drop(s);
                    last_seq.store(seq, Ordering::Release);
                    drop(guard);
                    Ok(es)
                });
                let events = whole.await.context("the write to the event log stopped")??;
                Ok(WriteOutcome::Committed { events, receipt })
            }
        }
    }

    /// Append and apply what `ready` makes, under the write lock. `ready`
    /// runs under the lock, so it may number events against the state.
    /// Once the lock is held the write goes on to the end, even if this
    /// call is dropped.
    pub async fn write(&self, ready: impl FnOnce(&State) -> Batch) -> Result<Vec<Event>> {
        match self.try_write::<(), std::convert::Infallible>(|s| WritePlan::Append(ready(s), ())).await? {
            WriteOutcome::Committed { events, .. } => Ok(events),
            WriteOutcome::Replayed(()) => Ok(Vec::new()),
            WriteOutcome::Conflict(never) => match never {},
        }
    }
}
/// Debug builds only, for the crash tests: the process ends at once, as a
/// crash would, right after a write that put an event of the kind named in
/// `<state_dir>/crash-after` in the log, and before anything else happens.
/// The file goes first, so the next start runs clean. Release builds, the
/// only ones shipped, have none of this.
#[cfg(debug_assertions)]
fn crash_after(dir: Option<PathBuf>, es: &[Event]) {
    let Some(path) = dir.map(|d| d.join("crash-after")) else { return };
    let Ok(kind) = std::fs::read_to_string(&path) else { return };
    if es.iter().any(|e| serde_json::to_value(&e.ev).is_ok_and(|v| v["kind"] == kind.trim())) {
        let _ = std::fs::remove_file(&path);
        eprintln!("crash-after: ending the process after a {} was written", kind.trim());
        // SAFETY: _exit ends the process without running anything more,
        // which is the crash this stands for.
        unsafe { libc::_exit(70) };
    }
}

#[cfg(not(debug_assertions))]
fn crash_after(_dir: Option<PathBuf>, _es: &[Event]) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::task::Context as TaskContext;

    /// A fresh database with only the event log in it.
    async fn log_db() -> (tokio_postgres::Client, String, String) {
        let server = std::env::var("MAGNUS_TEST_PG").unwrap_or_else(|_| "postgres://postgres:magnus_dev@127.0.0.1:54340/postgres".into());
        let name = format!("w_{}", uuid::Uuid::new_v4().simple());
        let admin = crate::log::connect(&server).await.unwrap();
        admin.batch_execute(&format!("CREATE DATABASE {name}")).await.unwrap();
        let mut u = url::Url::parse(&server).unwrap();
        u.set_path(&format!("/{name}"));
        let url = u.to_string();
        let c = crate::log::connect(&url).await.unwrap();
        c.batch_execute("CREATE TABLE public.events (seq bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, at timestamptz NOT NULL DEFAULT now(), kind text NOT NULL, actor text NOT NULL, run_id text, body jsonb NOT NULL)").await.unwrap();
        (admin, name, url)
    }

    fn boot() -> Batch {
        Batch { evs: vec![("kernel".into(), Ev::KernelBoot { version: "t".into(), pid: 1, instructions: "t".into() })], owners: vec![None] }
    }

    /// A write whose caller goes away once the append is on its way, as a
    /// request does when its client hangs up, is still applied: the state
    /// keeps up with the log, and the next write follows on without the
    /// gap that would restart the server.
    ///
    /// The append is held in the database (the table locked from another
    /// connection) while the caller is dropped, so the drop always comes
    /// mid-write, however loaded the machine: the test once let the write
    /// run and raced to drop it, and lost the race under load.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_whose_caller_is_dropped_is_still_applied() {
        let (admin, name, url) = log_db().await;
        let w = Writer::new(Log::open(&url).await.unwrap(), State::default(), None);
        let c = crate::log::connect(&url).await.unwrap();
        let in_db = || async { c.query_one("SELECT count(*) FROM public.events", &[]).await.unwrap().get::<_, i64>(0) };
        let held = crate::log::connect(&url).await.unwrap();
        held.batch_execute("BEGIN; LOCK TABLE public.events IN EXCLUSIVE MODE").await.unwrap();
        let mut write = Box::pin(w.write(|_| boot()));
        let waker = std::task::Waker::noop();
        assert!(write.as_mut().poll(&mut TaskContext::from_waker(waker)).is_pending(), "the write finished with the log locked");
        // The append is waiting on the lock: the write is mid-way.
        let waits = "SELECT count(*) FROM pg_locks l JOIN pg_class t ON l.relation = t.oid WHERE t.relname = 'events' AND NOT l.granted";
        let mut waiting = 0i64;
        for _ in 0..500 {
            waiting = c.query_one(waits, &[]).await.unwrap().get(0);
            if waiting > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(waiting, 1, "the append never reached the database");
        assert!(write.as_mut().poll(&mut TaskContext::from_waker(waker)).is_pending(), "the write finished with the log locked");
        drop(write);
        assert_eq!(in_db().await, 0, "the append went through the lock");
        held.batch_execute("COMMIT").await.unwrap();
        let mut in_log = 0i64;
        for _ in 0..200 {
            in_log = in_db().await;
            if in_log == 1 && w.state.read().unwrap().last_seq == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(in_log, 1, "the dropped write never reached the log");
        assert_eq!(w.state.read().unwrap().last_seq, 1, "the log holds an event the state never applied: the next write restarts the server");
        let next = w.write(|_| boot()).await.unwrap();
        assert_eq!(next[0].seq, 2);
        drop(c);
        drop(held);
        drop(w);
        admin.batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).await.unwrap();
    }

    /// Checked writes (`Writer::try_write`): Replay and Conflict touch neither
    /// Postgres nor State; concurrent callers serialize under the single writer
    /// lock so only the first commits.
    #[tokio::test(flavor = "multi_thread")]
    async fn try_write_commits_replays_conflicts_and_serializes_racers() {
        let (admin, name, url) = log_db().await;
        let w = Arc::new(Writer::new(Log::open(&url).await.unwrap(), State::default(), None));
        let c = crate::log::connect(&url).await.unwrap();
        let count = || async { c.query_one("SELECT count(*) FROM public.events", &[]).await.unwrap().get::<_, i64>(0) };

        // Conflict when expected sequence does not match: zero rows written.
        let stale = w.try_write(|s| if s.last_seq == 5 { WritePlan::Append(boot(), "ok") } else { WritePlan::Conflict(s.last_seq) }).await.unwrap();
        assert!(matches!(stale, WriteOutcome::Conflict(0)));
        assert_eq!(count().await, 0);
        assert_eq!(w.state.read().unwrap().last_seq, 0);

        // Two concurrent racers both expecting seq == 0: exactly one commits,
        // the second observes seq == 1 under the lock and returns Replay.
        let (w1, w2) = (w.clone(), w.clone());
        let (r1, r2) = tokio::join!(
            w1.try_write::<&str, ()>(|s| if s.last_seq == 0 { WritePlan::Append(boot(), "committed") } else { WritePlan::Replay("already") }),
            w2.try_write::<&str, ()>(|s| if s.last_seq == 0 { WritePlan::Append(boot(), "committed") } else { WritePlan::Replay("already") }),
        );
        let outcomes = [r1.unwrap(), r2.unwrap()];
        let committed = outcomes.iter().filter(|o| matches!(o, WriteOutcome::Committed { .. })).count();
        let replayed = outcomes.iter().filter(|o| matches!(o, WriteOutcome::Replayed("already"))).count();
        assert_eq!(committed, 1, "exactly one racer should commit");
        assert_eq!(replayed, 1, "second racer should replay without appending");
        assert_eq!(count().await, 1);
        assert_eq!(w.state.read().unwrap().last_seq, 1);

        drop(c);
        drop(w);
        admin.batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).await.unwrap();
    }

    /// A failed append in `Writer::try_write` must project nothing into `State`,
    /// leave `last_seq` unchanged, and release the write lock cleanly so later
    /// writes still work ("failed transactions grant nothing").
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_try_write_append_grants_nothing_in_state() {
        let (admin, name, url) = log_db().await;
        let w = Writer::new(Log::open(&url).await.unwrap(), State::default(), None);
        let c = crate::log::connect(&url).await.unwrap();

        // Force every INSERT into public.events to fail inside Postgres.
        c.batch_execute("ALTER TABLE public.events ADD CONSTRAINT reject_all CHECK (false) NOT VALID").await.unwrap();

        let approve_batch = Batch {
            evs: vec![(
                "person:alice".into(),
                Ev::Approval(crate::events::ApprovalPayload {
                    id: "appr_fail".into(),
                    item: "st_fail".into(),
                    person: "alice".into(),
                    task: "t1".into(),
                    tool: "mail__send".into(),
                    input_hash: Some("h1".into()),
                    scope: "once".into(),
                    until: None,
                    reason: None,
                    risk: Some("irreversible".into()),
                    destinations: Some(vec!["bob@example.com".into()]),
                }),
            )],
            owners: vec![Some("alice".into())],
        };
        let err = w.try_write::<(), ()>(|_| WritePlan::Append(approve_batch, ())).await;
        assert!(err.is_err(), "append must fail when Postgres rejects the insert");
        assert_eq!(w.state.read().unwrap().last_seq, 0, "failed append advanced last_seq");
        assert_eq!(w.last_seq.load(Ordering::Acquire), 0);
        assert!(w.state.read().unwrap().inbox.approvals().is_empty(), "failed append granted a visible approval in State");
        assert_eq!(c.query_one("SELECT count(*) FROM public.events", &[]).await.unwrap().get::<_, i64>(0), 0);

        // Lock was released cleanly: removing the failing constraint lets the next write commit.
        c.batch_execute("ALTER TABLE public.events DROP CONSTRAINT reject_all").await.unwrap();
        let ok = w.try_write::<&str, ()>(|s| if s.last_seq == 0 { WritePlan::Append(boot(), "recovered") } else { WritePlan::Conflict(()) }).await.unwrap();
        assert!(matches!(ok, WriteOutcome::Committed { receipt: "recovered", .. }));
        assert!(w.state.read().unwrap().last_seq >= 1);
        assert_eq!(c.query_one("SELECT count(*) FROM public.events", &[]).await.unwrap().get::<_, i64>(0), 1);

        drop(c);
        drop(w);
        admin.batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).await.unwrap();
    }
}
