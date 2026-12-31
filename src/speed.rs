// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! Measuring speeds and holding them down.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// A measured speed is an average over about this many seconds.
const WINDOW: f64 = 2.0;
/// The first speed is told after this long.
const FIRST: Duration = Duration::from_millis(300);

/// Bytes a second, from a growing count.
#[derive(Debug)]
pub struct Meter {
    last: Instant,
    count: u64,
    speed: Option<f64>,
}

impl Meter {
    pub fn new(now: Instant, count: u64) -> Self {
        Meter {
            last: now,
            count,
            speed: None,
        }
    }

    pub fn update(&mut self, now: Instant, count: u64) -> Option<f64> {
        let passed = now.saturating_duration_since(self.last);
        let seconds = passed.as_secs_f64();
        if (self.speed.is_none() && passed < FIRST) || seconds == 0.0 {
            return self.speed;
        }
        let latest = count.saturating_sub(self.count) as f64 / seconds;
        let weight = 1.0 - (-seconds / WINDOW).exp();
        let average = self.speed.map_or(latest, |s| s + (latest - s) * weight);
        // A connection that has fallen silent comes to 0, not to ever smaller fractions.
        self.speed = Some(if average < 1.0 { 0.0 } else { average });
        (self.last, self.count) = (now, count);
        self.speed
    }

    pub fn speed(&self) -> f64 {
        self.speed.unwrap_or(0.0)
    }
}

/// A limit in bytes a second that several threads keep to together.
#[derive(Debug)]
pub struct Throttle {
    limit: AtomicU64,
    /// When what was received so far is paid for.
    due: Mutex<Instant>,
}

impl Throttle {
    pub fn new(limit: u64) -> Self {
        Throttle {
            limit: AtomicU64::new(limit),
            due: Mutex::new(Instant::now()),
        }
    }

    pub fn set(&self, limit: u64) {
        self.limit.store(limit, Relaxed);
        *self.due.lock().unwrap() = Instant::now();
    }

    pub fn is_on(&self) -> bool {
        self.limit.load(Relaxed) > 0
    }

    /// Books `n` received bytes and tells until when to wait before the next are read.
    pub fn book(&self, n: usize) -> Option<Instant> {
        let limit = self.limit.load(Relaxed);
        if limit == 0 {
            return None;
        }
        let mut due = self.due.lock().unwrap();
        *due = (*due).max(Instant::now()) + Duration::from_secs_f64(n as f64 / limit as f64);
        Some(*due)
    }
}
