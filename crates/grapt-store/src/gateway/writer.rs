//! The writer thread: owns the store, groups queued units of one durability
//! into a transaction, and answers each unit only after that transaction
//! committed or failed.
use super::checkpoint::{self, Worker};
use super::job::{broken, leave_transaction, Job, Settle, Work};
use super::{Durability, GatewayError};
use crate::read_pool::ReadPool;
use crate::EventStore;
use std::sync::Arc;
use std::thread::JoinHandle;
use tokio::sync::mpsc;

/// The running writer thread. It ends once the gateway closes, or every
/// handle has dropped, and the queue is drained; it hands the store back.
#[derive(Debug)]
pub(super) struct Thread(JoinHandle<Result<EventStore, GatewayError>>);

impl Thread {
    pub(super) fn spawn(
        store: EventStore,
        queue: mpsc::Receiver<Job>,
        group: usize,
        readers: Option<&ReadPool>,
        checkpoints: Arc<checkpoint::State>,
    ) -> Result<Self, GatewayError> {
        let start = |error: &dyn std::fmt::Display| GatewayError::Start(error.to_string());
        let connection = store.connection();
        // Restored on close: the store leaves as it arrived.
        let autocheckpoint: i64 = connection
            .pragma_query_value(None, "wal_autocheckpoint", |row| row.get(0))
            .map_err(|error| start(&error))?;
        connection
            .pragma_update(None, "wal_autocheckpoint", 0)
            .map_err(|error| start(&error))?;
        let worker = match Worker::start(connection, readers, checkpoints) {
            Ok(worker) => worker,
            Err(error) => {
                let _ = connection.pragma_update(None, "wal_autocheckpoint", autocheckpoint);
                return Err(error);
            }
        };
        let serving = Serving {
            queue,
            group,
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

struct Serving {
    queue: mpsc::Receiver<Job>,
    group: usize,
    worker: Worker,
    autocheckpoint: i64,
}

impl Serving {
    fn serve(mut self, mut store: EventStore) -> Result<EventStore, GatewayError> {
        let mut carried = None;
        while let Some(job) = carried.take().or_else(|| self.queue.blocking_recv()) {
            match job {
                Job::Exclusive(run) => {
                    let healthy = run.run(&mut store);
                    self.worker.nudge();
                    // Dropping the queue answers everything still waiting
                    // with `Closed`.
                    healthy.map_err(GatewayError::WriterStopped)?;
                }
                Job::Close => self.queue.close(),
                Job::Unit(durability, first) => {
                    let mut units = vec![first];
                    while units.len() < self.group {
                        match self.queue.try_recv() {
                            Ok(Job::Unit(next, unit)) if next == durability => units.push(unit),
                            Ok(other) => {
                                carried = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    if commit(&mut store, durability, units) {
                        self.worker.nudge();
                    }
                    // A transaction the group left open, because a rollback
                    // on drop failed, is rolled back here or stops the writer.
                    leave_transaction(&store).map_err(|error| {
                        GatewayError::WriterStopped(format!(
                            "a failed write transaction could not be rolled back: {error}"
                        ))
                    })?;
                }
            }
        }
        drop(self.worker);
        store
            .connection()
            .pragma_update(None, "wal_autocheckpoint", self.autocheckpoint)
            .map_err(|error| GatewayError::Close(error.to_string()))?;
        Ok(store)
    }
}

/// Run `units` in one transaction. True when it may have written.
fn commit(store: &mut EventStore, durability: Durability, units: Vec<Box<dyn Work>>) -> bool {
    let mut units = units
        .into_iter()
        .filter(|unit| !unit.abandoned())
        .peekable();
    if units.peek().is_none() {
        return false;
    }
    let begun = match durability {
        Durability::Full => store.governed_transaction(),
        Durability::Normal => store.stream_transaction(),
    };
    let tx = match begun {
        Ok(tx) => tx,
        Err(error) => {
            let error = GatewayError::sqlite(&error);
            for unit in units {
                unit.refuse(error.clone());
            }
            return false;
        }
    };
    let mut kept = Vec::new();
    // Checked again here: `BEGIN IMMEDIATE` may have waited for the lock.
    let mut units = units.filter(|unit| !unit.abandoned());
    while let Some(unit) = units.next() {
        match unit.run(&tx) {
            Ok(Some(settle)) => kept.push(settle),
            Ok(None) => {}
            Err(error) => {
                drop(tx);
                fail(&broken(&error), kept);
                for unit in units {
                    unit.refuse(GatewayError::GroupAborted);
                }
                return true;
            }
        }
    }
    if kept.is_empty() {
        return false;
    }
    match tx.commit() {
        Ok(notices) => {
            // Every unit took its own notices; the transaction keeps none.
            notices.discard();
            for settle in kept {
                settle.settle(Ok(()));
            }
            true
        }
        Err(error) => {
            fail(&GatewayError::sqlite(&error), kept);
            false
        }
    }
}

/// Answer every unit that ran in a transaction that did not commit.
fn fail(error: &GatewayError, kept: Vec<Box<dyn Settle>>) {
    for settle in kept {
        settle.settle(Err(error.clone()));
    }
}
