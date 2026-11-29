//! The writer thread: owns the store and runs queued jobs one at a time,
//! each write in a transaction of its own.
use super::checkpoint::{self, Worker};
use super::job::Job;
use super::{Admission, GatewayError};
use crate::read_pool::ReadPool;
use crate::EventStore;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use tokio::sync::mpsc;

/// The running writer thread. It ends once the gateway is closing, or every
/// handle has dropped, and the queue is drained; it hands the store back.
#[derive(Debug)]
pub(super) struct Thread(JoinHandle<Result<EventStore, GatewayError>>);

impl Thread {
    pub(super) fn spawn(
        store: EventStore,
        queue: mpsc::Receiver<Job>,
        admission: Arc<Admission>,
        readers: Option<&ReadPool>,
        checkpoints: Arc<checkpoint::State>,
    ) -> Result<Self, GatewayError> {
        let start = |error: &dyn std::fmt::Display| GatewayError::Start(error.to_string());
        // Restored on close: the store leaves as it arrived.
        let autocheckpoint: i64 = store
            .connection()
            .pragma_query_value(None, "wal_autocheckpoint", |row| row.get(0))
            .map_err(|error| start(&error))?;
        let rolled_back = Arc::new(AtomicBool::new(false));
        let mut store = Hooked::new(store, &rolled_back)?;
        let connection = store.get()?.connection();
        let worker = connection
            .pragma_update(None, "wal_autocheckpoint", 0)
            .map_err(|error| start(&error))
            .and_then(|()| Worker::start(connection, readers, checkpoints));
        let worker = match worker {
            Ok(worker) => worker,
            Err(error) => {
                let _ = connection.pragma_update(None, "wal_autocheckpoint", autocheckpoint);
                return Err(error);
            }
        };
        let serving = Serving {
            queue,
            admission,
            rolled_back,
            worker,
            autocheckpoint,
        };
        std::thread::Builder::new()
            .name("grapt-store-writer".into())
            .spawn(move || serving.serve(store))
            .map(Self)
            .map_err(|error| start(&error))
    }

    pub(super) fn join(self) -> Result<EventStore, GatewayError> {
        self.0.join().map_err(|_| GatewayError::Panicked)?
    }
}

/// The store while the writer's rollback hook is installed. The hook is
/// removed on every exit, unwinding included: rusqlite frees a hook before
/// SQLite rolls back a transaction left open at close, so a connection
/// dropped with both would call freed memory.
struct Hooked(Option<EventStore>);

impl Hooked {
    fn new(mut store: EventStore, rolled_back: &Arc<AtomicBool>) -> Result<Self, GatewayError> {
        let hook = Arc::clone(rolled_back);
        store
            .rollback_hook(Some(move || hook.store(true, Ordering::SeqCst)))
            .map_err(|error| GatewayError::Start(error.to_string()))?;
        Ok(Self(Some(store)))
    }

    fn get(&mut self) -> Result<&mut EventStore, GatewayError> {
        self.0
            .as_mut()
            .ok_or_else(|| GatewayError::Close("the store was already released".into()))
    }

    /// Remove the hook and hand the store back.
    fn release(mut self) -> Result<EventStore, GatewayError> {
        let unhooked = self.get()?.rollback_hook(None::<fn()>);
        // On failure the store stays here and `Drop` tries again.
        unhooked.map_err(|error| GatewayError::Close(error.to_string()))?;
        self.0
            .take()
            .ok_or_else(|| GatewayError::Close("the store was already released".into()))
    }
}

impl Drop for Hooked {
    fn drop(&mut self) {
        if let Some(store) = &mut self.0 {
            let _ = store.rollback_hook(None::<fn()>);
        }
    }
}

struct Serving {
    queue: mpsc::Receiver<Job>,
    admission: Arc<Admission>,
    rolled_back: Arc<AtomicBool>,
    worker: Worker,
    autocheckpoint: i64,
}

impl Serving {
    fn serve(self, mut hooked: Hooked) -> Result<EventStore, GatewayError> {
        let Self {
            mut queue,
            admission,
            rolled_back,
            worker,
            autocheckpoint,
        } = self;
        let served = hooked
            .get()
            .and_then(|store| drain(&mut queue, &admission, &rolled_back, &worker, store));
        // Dropping the queue answers everything still waiting with `Closed`.
        drop(queue);
        drop(worker);
        served?;
        let store = hooked.release()?;
        store
            .connection()
            .pragma_update(None, "wal_autocheckpoint", autocheckpoint)
            .map_err(|error| GatewayError::Close(error.to_string()))?;
        Ok(store)
    }
}

/// Run queued jobs until the queue ends or a job leaves the writer unable
/// to continue.
fn drain(
    queue: &mut mpsc::Receiver<Job>,
    admission: &Admission,
    rolled_back: &AtomicBool,
    worker: &Worker,
    store: &mut EventStore,
) -> Result<(), GatewayError> {
    while let Some(job) = queue.blocking_recv() {
        if let Job::Run(run) = job {
            let healthy = run.run(store, rolled_back);
            worker.nudge();
            healthy.map_err(GatewayError::WriterStopped)?;
        }
        // Seen after every job, so a close that could not queue its wake-up
        // still ends the writer once the queue drains.
        if admission.closing() {
            queue.close();
        }
    }
    Ok(())
}
