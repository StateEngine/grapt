//! One isolated unit of work inside a governed transaction: a SAVEPOINT whose
//! writes and live notices are kept or dropped together.
use super::GovernedTransaction;
use crate::notify::PendingNotices;
use std::sync::atomic::{AtomicBool, Ordering};

/// Why a unit left its transaction unusable.
#[derive(Debug)]
pub(crate) enum Broken {
    /// The savepoint statements failed; the transaction is still open and
    /// dropping it rolls everything back.
    Sqlite(rusqlite::Error),
    /// The transaction is no longer open: the work ended it with a statement
    /// prepared before the seal. Whether it committed or rolled back is not
    /// known here.
    Ended,
}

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
    /// shared transaction. A statement compiled before the seal is not
    /// re-checked, so the transaction is also checked to be open afterwards.
    /// `work` must not unwind; a caller that runs foreign code catches it.
    pub(crate) fn unit<R, E>(
        &self,
        work: impl FnOnce(&Self) -> Result<R, E>,
    ) -> Result<Result<(R, PendingNotices), E>, Broken> {
        self.tx
            .execute_batch("SAVEPOINT grapt_unit")
            .map_err(Broken::Sqlite)?;
        let outer = self.notices.replace(PendingNotices::default());
        let result = {
            self.gate.sealed.store(true, Ordering::SeqCst);
            let _seal = Seal(&self.gate.sealed);
            work(self)
        };
        let minted = self.notices.replace(outer);
        if self.tx.is_autocommit() {
            return Err(Broken::Ended);
        }
        match result {
            Ok(value) => {
                self.tx
                    .execute_batch("RELEASE grapt_unit")
                    .map_err(Broken::Sqlite)?;
                Ok(Ok((value, minted)))
            }
            Err(error) => {
                drop(minted);
                self.tx
                    .execute_batch("ROLLBACK TO grapt_unit; RELEASE grapt_unit")
                    .map_err(Broken::Sqlite)?;
                Ok(Err(error))
            }
        }
    }
}
