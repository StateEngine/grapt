//! One isolated unit of work inside a governed transaction: a SAVEPOINT whose
//! writes and live notices are kept or dropped together.
use super::GovernedTransaction;
use crate::notify::PendingNotices;

impl GovernedTransaction<'_> {
    /// Runs `work` under its own SAVEPOINT. `Ok` releases it and hands back
    /// the notices the unit minted, still pending, so they are published only
    /// once the enclosing transaction commits. `Err` rolls the unit back and
    /// drops its notices; earlier units in the transaction are untouched.
    ///
    /// The outer `Err` means the savepoint itself failed and the transaction's
    /// state is unknown: the caller must drop it, which rolls everything back.
    /// `work` must not unwind; a caller that runs foreign code catches it.
    pub(crate) fn unit<R, E>(
        &self,
        work: impl FnOnce(&Self) -> Result<R, E>,
    ) -> rusqlite::Result<Result<(R, PendingNotices), E>> {
        self.tx.execute_batch("SAVEPOINT grapt_unit")?;
        let outer = self.notices.replace(PendingNotices::default());
        let result = work(self);
        let minted = self.notices.replace(outer);
        match result {
            Ok(value) => {
                self.tx.execute_batch("RELEASE grapt_unit")?;
                Ok(Ok((value, minted)))
            }
            Err(error) => {
                drop(minted);
                self.tx
                    .execute_batch("ROLLBACK TO grapt_unit; RELEASE grapt_unit")?;
                Ok(Err(error))
            }
        }
    }
}
