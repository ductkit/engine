//! The deliveries and their attempt queue. A delivery (a job) is one event to one
//! destination; its attempts are due on simulated time, in the order (due time, destination
//! order, event ordinal).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use ductkit_stripe_world::SimTime;

/// A job: the event's timeline ordinal and the destination's rank (its place in the order
/// destinations were added).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) struct JobKey {
    pub(crate) ordinal: u64,
    pub(crate) rank: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum JobState {
    /// Queued, or an attempt is being sent.
    Pending,
    Delivered,
    /// Given up: no attempt follows.
    Abandoned,
}

#[derive(Clone, Debug)]
pub(crate) struct Job {
    /// Whether the destination takes snapshot events: only those count in
    /// `pending_webhooks`.
    pub(crate) snapshot: bool,
    pub(crate) state: JobState,
    /// Attempts made so far.
    pub(crate) attempts: u32,
    /// When the first attempt was due.
    pub(crate) first_due: SimTime,
    /// The body, rendered at the first attempt.
    pub(crate) body: Option<Arc<Vec<u8>>>,
}

/// Every job, and the due times of those queued.
#[derive(Default)]
pub(crate) struct Queue {
    jobs: BTreeMap<JobKey, Job>,
    /// `(due, rank, ordinal)` of each queued attempt: the send order.
    due: BTreeSet<(SimTime, u64, u64)>,
}

impl Queue {
    /// Adds a job whose first attempt is due at `due`.
    pub(crate) fn add(&mut self, key: JobKey, snapshot: bool, due: SimTime) {
        let job = Job {
            snapshot,
            state: JobState::Pending,
            attempts: 0,
            first_due: due,
            body: None,
        };
        let old = self.jobs.insert(key, job);
        debug_assert!(old.is_none(), "one job per event and destination");
        self.due.insert((due, key.rank, key.ordinal));
    }

    /// When the earliest queued attempt is due.
    pub(crate) fn next_due(&self) -> Option<SimTime> {
        self.due.first().map(|(t, _, _)| *t)
    }

    /// Takes the first queued attempt due at or before `now`, and its due time.
    pub(crate) fn pop_due(&mut self, now: SimTime) -> Option<(JobKey, SimTime)> {
        let &(due, rank, ordinal) = self.due.first().filter(|(t, _, _)| *t <= now)?;
        self.due.pop_first();
        Some((JobKey { ordinal, rank }, due))
    }

    /// Queues the job's next attempt at `due`.
    pub(crate) fn requeue(&mut self, key: JobKey, due: SimTime) {
        self.due.insert((due, key.rank, key.ordinal));
    }

    pub(crate) fn job_mut(&mut self, key: JobKey) -> Option<&mut Job> {
        self.jobs.get_mut(&key)
    }

    /// Drops every job of the destination `rank`, queued or not.
    pub(crate) fn drop_destination(&mut self, rank: u64) {
        self.jobs.retain(|k, _| k.rank != rank);
        self.due.retain(|(_, r, _)| *r != rank);
    }

    /// The event's snapshot jobs not delivered: queued, in flight or abandoned.
    pub(crate) fn pending_snapshot(&self, ordinal: u64) -> u64 {
        let from = JobKey { ordinal, rank: 0 };
        let to = JobKey {
            ordinal,
            rank: u64::MAX,
        };
        self.jobs
            .range(from..=to)
            .filter(|(_, j)| j.snapshot && j.state != JobState::Delivered)
            .count() as u64
    }
}

/// When the retry after a failed `attempt` (from 1), sent at `sent_at`, is due:
/// `schedule[attempt - 1]` later, the last entry repeating; `None` when the schedule is
/// empty or the retry would be due later than `max` after `first_due`.
pub(crate) fn next_retry(
    schedule: &[Duration],
    attempt: u32,
    sent_at: SimTime,
    first_due: SimTime,
    max: Duration,
) -> Option<SimTime> {
    let wait = schedule
        .get(attempt as usize - 1)
        .or_else(|| schedule.last())?;
    let due = sent_at.plus(*wait);
    (due <= first_due.plus(max)).then_some(due)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(ordinal: u64, rank: u64) -> JobKey {
        JobKey { ordinal, rank }
    }

    #[test]
    fn attempts_pop_in_due_then_destination_then_event_order() {
        let mut q = Queue::default();
        q.add(key(2, 0), true, SimTime(10));
        q.add(key(1, 1), true, SimTime(10));
        q.add(key(1, 0), true, SimTime(10));
        q.add(key(3, 0), true, SimTime(5));
        assert_eq!(q.next_due(), Some(SimTime(5)));
        assert_eq!(q.pop_due(SimTime(4)), None);
        let popped: Vec<JobKey> =
            std::iter::from_fn(|| q.pop_due(SimTime(10)).map(|(k, _)| k)).collect();
        assert_eq!(popped, [key(3, 0), key(1, 0), key(2, 0), key(1, 1)]);
        assert_eq!(q.next_due(), None);
    }

    #[test]
    fn pending_counts_undelivered_snapshot_jobs_and_dropping_forgets() {
        let mut q = Queue::default();
        q.add(key(1, 0), true, SimTime(0));
        q.add(key(1, 1), true, SimTime(0));
        q.add(key(1, 2), false, SimTime(0));
        q.add(key(2, 0), true, SimTime(0));
        assert_eq!(q.pending_snapshot(1), 2);
        q.job_mut(key(1, 0)).unwrap().state = JobState::Delivered;
        assert_eq!(q.pending_snapshot(1), 1);
        q.job_mut(key(1, 1)).unwrap().state = JobState::Abandoned;
        assert_eq!(q.pending_snapshot(1), 1);
        q.drop_destination(1);
        assert_eq!(q.pending_snapshot(1), 0);
        assert!(q.job_mut(key(1, 1)).is_none());
        let popped: Vec<JobKey> =
            std::iter::from_fn(|| q.pop_due(SimTime(0)).map(|(k, _)| k)).collect();
        assert_eq!(popped, [key(1, 0), key(2, 0), key(1, 2)]);
    }

    #[test]
    fn retries_follow_the_schedule_until_the_maximum() {
        let m = Duration::from_secs(60);
        let schedule = [m, 5 * m];
        let t = |mins: i64| SimTime(mins * 60_000);
        assert_eq!(next_retry(&schedule, 1, t(0), t(0), 60 * m), Some(t(1)));
        assert_eq!(next_retry(&schedule, 2, t(1), t(0), 60 * m), Some(t(6)));
        // The last entry repeats.
        assert_eq!(next_retry(&schedule, 3, t(6), t(0), 60 * m), Some(t(11)));
        // Due exactly at the maximum is allowed; later is not.
        assert_eq!(next_retry(&schedule, 3, t(55), t(0), 60 * m), Some(t(60)));
        assert_eq!(next_retry(&schedule, 3, t(56), t(0), 60 * m), None);
        assert_eq!(next_retry(&[], 1, t(0), t(0), 60 * m), None);
    }
}
