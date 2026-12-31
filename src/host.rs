// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! What is known of a server, over all files.

use std::time::{Duration, Instant};

/// After this long without a refusal a server's limit goes up by one connection.
const QUIET: Duration = Duration::from_secs(10);
/// The wait after a refusal that names none; it doubles with each further one.
const REFUSED_WAIT: Duration = Duration::from_secs(1);
/// The wait after a failure; it doubles with each further one.
const FAILED_WAIT: Duration = Duration::from_millis(250);
const LONGEST_WAIT: Duration = Duration::from_secs(30);
/// A speed not measured again for this long says nothing any more.
const SPEED_AGE: Duration = Duration::from_secs(60);

fn doubled(first: Duration, times: u32) -> Duration {
    first
        .saturating_mul(1 << (times.saturating_sub(1)).min(16))
        .min(LONGEST_WAIT)
}

/// The wait before a server is asked again after `failures` in a row.
pub fn failed_wait(failures: u32) -> Duration {
    doubled(FAILED_WAIT, failures)
}

#[derive(Debug)]
pub struct Host {
    /// Connections open now, and those of them that got a good answer.
    pub active: usize,
    pub serving: usize,
    limit: Option<usize>,
    raise_at: Instant,
    not_before: Instant,
    refusals: u32,
    pub failures: u32,
    /// Only requests sent after this can tell anything new about refusals and failures.
    judged: Instant,
    speed: Option<(f64, Instant)>,
    delay: Option<f64>,
}

impl Host {
    pub fn new(now: Instant) -> Self {
        Host {
            active: 0,
            serving: 0,
            limit: None,
            raise_at: now,
            not_before: now,
            refusals: 0,
            failures: 0,
            judged: now,
            speed: None,
            delay: None,
        }
    }

    /// How many more connections it may get now.
    pub fn room(&mut self, now: Instant) -> usize {
        if now < self.not_before {
            return 0;
        }
        let Some(limit) = &mut self.limit else {
            return usize::MAX;
        };
        if now >= self.raise_at {
            *limit += 1;
            self.raise_at = now + QUIET;
        }
        limit.saturating_sub(self.active)
    }

    pub fn answered(&mut self, delay: Duration) {
        self.serving += 1;
        self.failures = 0;
        self.refusals = 0;
        // What it serves although it refused others at the same time is within its limit.
        self.limit = self.limit.map(|l| l.max(self.serving));
        let delay = delay.as_secs_f64();
        self.delay = Some(self.delay.map_or(delay, |d| d + (delay - d) * 0.3));
    }

    /// Too many connections. Returns whether the server refuses even a single one.
    pub fn refused(&mut self, sent: Instant, retry_after: Option<Duration>, now: Instant) -> bool {
        if let Some(wait) = retry_after {
            self.not_before = self.not_before.max(now + wait);
        }
        if sent < self.judged {
            return false;
        }
        self.refusals += 1;
        self.limit = Some(self.serving.max(1));
        let wait = retry_after.unwrap_or(doubled(REFUSED_WAIT, self.refusals));
        self.not_before = self.not_before.max(now + wait);
        self.raise_at = self.not_before + QUIET;
        self.judged = now;
        self.serving == 0
    }

    pub fn failed(&mut self, sent: Instant, now: Instant) {
        if sent >= self.judged {
            self.failures += 1;
            self.not_before = self.not_before.max(now + failed_wait(self.failures));
            self.judged = now;
        }
    }

    pub fn measured(&mut self, speed: f64, now: Instant) {
        let old = self.speed(now).unwrap_or(speed);
        self.speed = Some((old + (speed - old) * 0.3, now));
    }

    pub fn speed(&self, now: Instant) -> Option<f64> {
        let (speed, at) = self.speed?;
        (now.saturating_duration_since(at) < SPEED_AGE).then_some(speed)
    }

    pub fn delay(&self) -> f64 {
        self.delay.unwrap_or(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_lower_the_limit_once_and_quiet_raises_it() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut host = Host::new(start);
        assert_eq!(host.room(start), usize::MAX);
        host.active = 8;
        for _ in 0..3 {
            host.answered(Duration::from_millis(10));
        }
        assert!(!host.refused(at(1), Some(Duration::from_secs(5)), at(2)));
        assert_eq!(host.room(at(6)), 0, "not before `Retry-After`");
        // Four more of the first burst are refused, one is served after all.
        for _ in 0..4 {
            assert!(!host.refused(at(1), None, at(2)));
        }
        host.answered(Duration::from_millis(10));
        host.active = 0;
        assert_eq!(host.room(at(7)), 4);
        assert_eq!(host.room(at(17)), 5);
        assert_eq!(host.room(at(18)), 5);
        assert_eq!(host.room(at(27)), 6);
        host.serving = 0;
        assert!(host.refused(at(27), None, at(28)));
        assert_eq!(host.room(at(28)), 0);
        assert_eq!(host.room(at(29)), 1);
    }
}
