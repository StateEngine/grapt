//! One isolated unit of work inside a governed transaction: a SAVEPOINT whose
//! writes and live notices are kept or dropped together.
use super::GovernedTransaction;
use crate::notify::PendingNotices;
use std::sync::atomic::{AtomicBool, Ordering};

/// Why a unit left its transaction unusable.
#[derive(Debug)]
pub(crate) enum Broken {
    /// The unit could not open; its work never ran. The transaction is
    /// still open and dropping it rolls everything back.
    Sqlite(rusqlite::Error),
    /// After the work ran, the transaction was not as the unit left it: it
    /// had ended, the savepoint's witness was gone, or the unit's own
    /// savepoint statements failed. The work may have committed or begun
    /// transactions of its own, so what the transaction now holds, and
    /// whether earlier units committed, is not known here.
    Unknown,
}

/// Opens the unit and plants the witness its end checks for. The witness is
/// a row in a temporary table, so it lives and dies with the savepoint.
const OPEN: &str = "SAVEPOINT grapt_unit;
     CREATE TEMP TABLE IF NOT EXISTS grapt_unit_witness (unit INTEGER NOT NULL);
     INSERT INTO temp.grapt_unit_witness (unit) VALUES (1);";

/// Lowers the transaction-control seal when it drops, on every path.
struct Seal<'a>(&'a AtomicBool);

impl Drop for Seal<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl GovernedTransaction<'_> {
    /// Runs `work` under its own SAVEPOINT. `Ok` releases it and hands back
    /// the notices the unit minted, still pending, so they are published only
    /// once the enclosing transaction commits. `Err` rolls the unit back and
    /// drops its notices; earlier units in the transaction are untouched.
    ///
    /// While `work` runs, the connection refuses `BEGIN`, `COMMIT`,
    /// `ROLLBACK`, `SAVEPOINT` and `RELEASE`, so it cannot end or reshape the
    /// shared transaction. SQLite authorizes a statement only when it is
    /// compiled, so the statement cache is emptied first: nothing compiled
    /// before the seal can run under it. Afterwards the transaction must
    /// still be open and the savepoint must still hold its witness row.
    /// `work` must not unwind; a caller that runs foreign code catches it.
    pub(crate) fn unit<R, E>(
        &self,
        work: impl FnOnce(&Self) -> Result<R, E>,
    ) -> Result<Result<(R, PendingNotices), E>, Broken> {
        self.tx.execute_batch(OPEN).map_err(Broken::Sqlite)?;
        self.tx.flush_prepared_statement_cache();
        let outer = self.notices.replace(PendingNotices::default());
        let result = {
            self.gate.sealed.store(true, Ordering::SeqCst);
            let _seal = Seal(&self.gate.sealed);
            work(self)
        };
        let minted = self.notices.replace(outer);
        if self.tx.is_autocommit() {
            return Err(Broken::Unknown);
        }
        let witnessed =
            self.tx
                .query_row("SELECT COUNT(*) FROM temp.grapt_unit_witness", [], |row| {
                    row.get::<_, i64>(0)
                });
        if !matches!(witnessed, Ok(1)) {
            return Err(Broken::Unknown);
        }
        match result {
            Ok(value) => {
                self.tx
                    .execute_batch("DELETE FROM temp.grapt_unit_witness; RELEASE grapt_unit")
                    .map_err(|_| Broken::Unknown)?;
                Ok(Ok((value, minted)))
            }
            Err(error) => {
                drop(minted);
                self.tx
                    .execute_batch("ROLLBACK TO grapt_unit; RELEASE grapt_unit")
                    .map_err(|_| Broken::Unknown)?;
                Ok(Err(error))
            }
        }
    }
}
