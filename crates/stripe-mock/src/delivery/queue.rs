//! The deliveries and their attempt queue. A delivery (a job) is one event to one
//! destination, or its duplicate (a fault); its attempts are due on simulated time, in the
//! order (due time, destination order, event ordinal, the delivery before its duplicate).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use ductkit_stripe_schema::ApiVersion;
use ductkit_stripe_world::SimTime;

use crate::faults::delivery::SignatureOdds;

/// A job: the event's timeline ordinal, the destination's rank (its place in the order
/// destinations were added), and its copy: 0 for the delivery, 1 for its duplicate.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) struct JobKey {
    pub(crate) ordinal: u64,
    pub(crate) rank: u64,
    pub(crate) copy: u8,
}

impl JobKey {
    /// The other copy of the same event to the same destination.
    pub(crate) fn sibling(self) -> JobKey {
        JobKey {
            copy: 1 - self.copy,
            ..self
        }
    }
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
    /// The version a snapshot job's body is rendered at: its destination's when the event
    /// was matched to it, so a later change to the destination applies to later events
    /// only. `None` for a thin job. Only snapshot jobs count in `pending_webhooks`.
    pub(crate) version: Option<ApiVersion>,
    pub(crate) state: JobState,
    /// Attempts made so far.
    pub(crate) attempts: u32,
    /// When the first attempt was due.
    pub(crate) first_due: SimTime,
    /// The body, rendered at the first attempt sent of either copy, and shared by both.
    pub(crate) body: Option<Arc<Vec<u8>>>,
    /// The event's place among its scope's events (from 1): the key of its fault draws.
    pub(crate) n: u64,
    /// The signature faults' settings it was scheduled under.
    pub(crate) odds: SignatureOdds,
}

/// Every job, and the due times of those queued.
#[derive(Default)]
pub(crate) struct Queue {
    jobs: BTreeMap<JobKey, Job>,
    /// `(due, rank, ordinal, copy)` of each queued attempt: the send order.
    due: BTreeSet<(SimTime, u64, u64, u8)>,
}

impl Queue {
    /// Adds a job whose first attempt is due at `due`; `n` and `odds` are its fault draws'
    /// key and settings.
    pub(crate) fn add(
        &mut self,
        key: JobKey,
        version: Option<ApiVersion>,
        due: SimTime,
        n: u64,
        odds: SignatureOdds,
    ) {
        let job = Job {
            version,
            state: JobState::Pending,
            attempts: 0,
            first_due: due,
            body: None,
            n,
            odds,
        };
        let old = self.jobs.insert(key, job);
        debug_assert!(old.is_none(), "one job per event, destination and copy");
        self.requeue(key, due);
    }

    /// When the earliest queued attempt is due.
    pub(crate) fn next_due(&self) -> Option<SimTime> {
        self.due.first().map(|(t, ..)| *t)
    }

    /// Takes the first queued attempt due at or before `now`, and its due time.
    pub(crate) fn pop_due(&mut self, now: SimTime) -> Option<(JobKey, SimTime)> {
        let &(due, rank, ordinal, copy) = self.due.first().filter(|(t, ..)| *t <= now)?;
        self.due.pop_first();
        Some((
            JobKey {
                ordinal,
                rank,
                copy,
            },
            due,
        ))
    }

    /// Takes the first queued attempt in send order, however late it is due: the settle pass.
    pub(crate) fn pop_first(&mut self) -> Option<(JobKey, SimTime)> {
        self.pop_due(SimTime(i64::MAX))
    }

    /// The latest due time of a queued first attempt (a job none of whose attempts has been
    /// made); `None` when every queued attempt is a retry. Walks the queued attempts.
    pub(crate) fn latest_first_due(&self) -> Option<SimTime> {
        self.due
            .iter()
            .filter(|&&(_, rank, ordinal, copy)| {
                let key = JobKey {
                    ordinal,
                    rank,
                    copy,
                };
                self.jobs.get(&key).is_some_and(|j| j.attempts == 0)
            })
            .map(|(due, ..)| *due)
            .max()
    }

    /// Queues the job's next attempt at `due`.
    pub(crate) fn requeue(&mut self, key: JobKey, due: SimTime) {
        self.due.insert((due, key.rank, key.ordinal, key.copy));
    }

    /// Takes every queued attempt of the destination `rank` out of the send order, and
    /// returns them with their due times; their jobs stay.
    pub(crate) fn hold_destination(&mut self, rank: u64) -> Vec<(JobKey, SimTime)> {
        let mut held = Vec::new();
        self.due.retain(|&(due, r, ordinal, copy)| {
            if r == rank {
                held.push((
                    JobKey {
                        ordinal,
                        rank,
                        copy,
                    },
                    due,
                ));
            }
            r != rank
        });
        held
    }

    pub(crate) fn job_mut(&mut self, key: JobKey) -> Option<&mut Job> {
        self.jobs.get_mut(&key)
    }

    /// Drops every job of the destination `rank`, queued or not.
    pub(crate) fn drop_destination(&mut self, rank: u64) {
        self.jobs.retain(|k, _| k.rank != rank);
        self.due.retain(|(_, r, ..)| *r != rank);
    }

    /// The event's snapshot deliveries not delivered: queued, in flight or abandoned. A
    /// duplicate is not another destination, so it is not counted.
    pub(crate) fn pending_snapshot(&self, ordinal: u64) -> u64 {
        let from = JobKey {
            ordinal,
            rank: 0,
            copy: 0,
        };
        let to = JobKey {
            ordinal,
            rank: u64::MAX,
            copy: u8::MAX,
        };
        self.jobs
            .range(from..=to)
            .filter(|(k, j)| k.copy == 0 && j.version.is_some() && j.state != JobState::Delivered)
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
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    fn key(ordinal: u64, rank: u64) -> JobKey {
        JobKey {
            ordinal,
            rank,
            copy: 0,
        }
    }

    fn add(q: &mut Queue, key: JobKey, snapshot: bool, due: SimTime) {
        let version = snapshot.then_some(ApiVersion::Endive);
        q.add(key, version, due, key.ordinal, SignatureOdds::default());
    }

    #[test]
    fn attempts_pop_in_due_then_destination_then_event_order() {
        let mut q = Queue::default();
        add(&mut q, key(2, 0), true, SimTime(10));
        add(&mut q, key(1, 1), true, SimTime(10));
        add(&mut q, key(1, 0), true, SimTime(10));
        add(&mut q, key(3, 0), true, SimTime(5));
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
        add(&mut q, key(1, 0), true, SimTime(0));
        add(&mut q, key(1, 1), true, SimTime(0));
        add(&mut q, key(1, 2), false, SimTime(0));
        add(&mut q, key(2, 0), true, SimTime(0));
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

    /// A duplicate goes after its delivery at the same due time, is not counted pending, and
    /// holding a destination takes its queued attempts out of the send order only.
    #[test]
    fn duplicates_order_after_their_delivery_and_holding_keeps_jobs() {
        let mut q = Queue::default();
        let dup = key(1, 0).sibling();
        assert_eq!(dup.copy, 1);
        assert_eq!(dup.sibling(), key(1, 0));
        add(&mut q, dup, true, SimTime(10));
        add(&mut q, key(1, 0), true, SimTime(10));
        add(&mut q, key(1, 1), true, SimTime(10));
        add(&mut q, key(2, 0), true, SimTime(10));
        assert_eq!(
            q.pending_snapshot(1),
            2,
            "the duplicate is not another destination"
        );
        let held = q.hold_destination(0);
        assert_eq!(
            held,
            [
                (key(1, 0), SimTime(10)),
                (dup, SimTime(10)),
                (key(2, 0), SimTime(10))
            ]
        );
        assert!(q.job_mut(dup).is_some(), "a held job stays");
        assert_eq!(q.pop_due(SimTime(10)), Some((key(1, 1), SimTime(10))));
        assert_eq!(q.pop_due(SimTime(10)), None);
        for (k, due) in held {
            q.requeue(k, due);
        }
        let popped: Vec<JobKey> =
            std::iter::from_fn(|| q.pop_due(SimTime(10)).map(|(k, _)| k)).collect();
        assert_eq!(popped, [key(1, 0), dup, key(2, 0)]);
    }

    /// The settle pass takes attempts in send order however late they are due; the latest
    /// first attempt ignores retries, whose job has made an attempt.
    #[test]
    fn pop_first_ignores_due_times_and_latest_first_due_ignores_retries() {
        let mut q = Queue::default();
        add(&mut q, key(1, 0), true, SimTime(10));
        add(&mut q, key(2, 0), true, SimTime(50));
        add(&mut q, key(3, 0), true, SimTime(30));
        assert_eq!(q.latest_first_due(), Some(SimTime(50)));
        // Job 2's first attempt is made; its retry is due later than every first attempt.
        assert_eq!(q.pop_due(SimTime(50)).map(|(k, _)| k), Some(key(1, 0)));
        let (k, _) = q.pop_first().unwrap();
        assert_eq!(k, key(3, 0));
        let (k, _) = q.pop_first().unwrap();
        assert_eq!(k, key(2, 0));
        q.job_mut(k).unwrap().attempts = 1;
        q.requeue(k, SimTime(1_000));
        assert_eq!(q.latest_first_due(), None);
        assert_eq!(q.pop_first(), Some((key(2, 0), SimTime(1_000))));
        assert_eq!(q.pop_first(), None);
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
