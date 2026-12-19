//! Keeping only so many days of measurements
//! (`CHRONYMOND_RETENTION_DAYS`): an hourly prune, a little at a time.

use std::time::Duration;
use std::time::Instant;

use chronymon_log::writer::Batch;
use jiff::SignedDuration;
use jiff::Timestamp;

/// How often old rows are looked for.
const EVERY: Duration = Duration::from_secs(3600);
/// The most rows deleted from each table in one poll: a first prune
/// of a large database spreads over many polls rather than holding the
/// writer.
const MOST: usize = 5000;
const DAY: i64 = 86_400;

/// Prunes measurements older than so many days, when due.
#[derive(Debug)]
pub(crate) struct Retention {
    /// Days kept; 0 keeps all.
    days: u64,
    /// When the last prune finished; none before the first.
    pruned: Option<Instant>,
    /// Whether the setting has been recorded for the view.
    told: bool,
}

impl Retention {
    pub(crate) const fn new(days: u64) -> Self {
        Self {
            days,
            pruned: None,
            told: false,
        }
    }

    pub(crate) fn poll(
        &mut self,
        batch: &Batch<'_>,
        at: Timestamp,
    ) -> chronymon_log::error::Result<()> {
        if !self.told {
            batch.retention_days(self.days)?;
            self.told = true;
        }
        if self.days == 0 || self.pruned.is_some_and(|pruned| pruned.elapsed() < EVERY) {
            return Ok(());
        }
        let keep =
            SignedDuration::from_secs(i64::try_from(self.days).unwrap_or(i64::MAX / DAY) * DAY);
        let Ok(before) = at.checked_sub(keep) else {
            return Ok(());
        };
        let deleted = batch.prune(before, MOST)?;
        // Done when no table had a full batch to delete; else go on next
        // poll.
        if deleted < MOST {
            self.pruned = Some(Instant::now());
        }
        if deleted > 0 {
            eprintln!("chronymond: retention: deleted {deleted} rows from before {before}");
        }
        Ok(())
    }
}
