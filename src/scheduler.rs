//! Periodic syncs.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::log;
use crate::state::{StateStore, Trigger};
use crate::updater::Updater;

const FIRST_RETRY: Duration = Duration::from_secs(15);

/// Syncs at startup and then every `interval`, until `stop` changes. A running sync finishes.
///
/// When the public address cannot be found the next attempt comes sooner. On a router that is
/// the normal case right after booting: the container may start before the WAN is up or before
/// NTP has set the clock, without which no TLS certificate is valid.
pub async fn run(
    updater: Arc<Updater>,
    store: Arc<StateStore>,
    interval: Duration,
    mut stop: watch::Receiver<bool>,
) {
    log!(Info, "Scheduler started", interval = interval.as_secs());
    let mut trigger = Trigger::Startup;
    let mut failures = 0;

    while !*stop.borrow() {
        let started = Instant::now();
        store.set_next_check(started + interval);

        let next = match updater.sync(None, None, false, trigger).await {
            Ok(_) => {
                failures = 0;
                next_tick(started, interval, Instant::now())
            }
            Err(error) => {
                let delay = retry_delay(failures, interval);
                failures += 1;
                log!(Error, "Sync failed", error = error, retry_in = delay.as_secs());
                Instant::now() + delay
            }
        };
        store.set_next_check(next);
        trigger = Trigger::Scheduler;

        tokio::select! {
            () = tokio::time::sleep_until(next.into()) => {}
            _ = stop.changed() => {}
        }
    }
}

/// First multiple of `interval` still ahead, so a slow sync skips ticks instead of piling up.
fn next_tick(started: Instant, interval: Duration, now: Instant) -> Instant {
    let mut next = started + interval;
    while next <= now {
        next += interval;
    }
    next
}

/// 15 s, 30 s, 60 s... up to the normal interval.
fn retry_delay(failures: u32, interval: Duration) -> Duration {
    FIRST_RETRY.saturating_mul(1 << failures.min(16)).min(interval)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_back_off_up_to_the_interval() {
        let secs = |failures| retry_delay(failures, Duration::from_secs(600)).as_secs();
        assert_eq!([0, 1, 2, 5, 6, 99].map(secs), [15, 30, 60, 480, 600, 600]);
        assert_eq!(retry_delay(0, Duration::from_secs(10)).as_secs(), 10);
    }

    #[test]
    fn slow_syncs_skip_ticks() {
        let start = Instant::now();
        let ten = Duration::from_secs(10);
        assert_eq!(next_tick(start, ten, start + Duration::from_secs(3)), start + ten);
        assert_eq!(next_tick(start, ten, start + Duration::from_secs(25)), start + 3 * ten);
    }
}
