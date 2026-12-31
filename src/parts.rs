// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! Which part of a file each connection fetches. Nothing here does I/O or reads a clock.

use std::ops::Range;

pub type Span = Range<u64>;

/// Below this many bytes a part is not cut any more but asked for a second time.
pub const SMALLEST_PART: u64 = 256 * 1024;
/// A new connection for less than `min-split-size` has to save this many seconds.
pub const MIN_GAIN: f64 = 1.0;
/// The end of an open part whose file's length is not known yet.
pub const OPEN: u64 = u64::MAX;

/// What the next connection of a file is for.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Nobody works on this span.
    Take(Span),
    /// Shorten the part of connection `id` to end at `at`, then plan again: the rest is free.
    Cut { id: u64, at: u64 },
    /// Fetch this span although a slow connection is at it: the first to finish wins.
    Race(Span),
}

/// The connection a step is planned for, and what limits it.
#[derive(Debug, Clone, Copy)]
pub struct Newcomer {
    /// Bytes a second it is expected to reach, if anything is known of its server.
    pub speed: Option<f64>,
    /// Seconds from the request to the first byte.
    pub delay: f64,
    pub min_split: u64,
    /// How many connections can be opened now, this one included.
    pub slots: usize,
}

#[derive(Debug)]
struct Work {
    id: u64,
    start: u64,
    pos: u64,
    end: u64,
    /// `None` until measured; 0 for a connection that is silent.
    speed: Option<f64>,
}

/// The parts of one file.
#[derive(Debug, Default)]
pub struct Parts {
    length: Option<u64>,
    /// Sorted, without overlap, and never touching each other.
    done: Vec<Span>,
    work: Vec<Work>,
}

/// Adds `new` to a sorted list of spans, joining it with those it touches.
fn add(spans: &mut Vec<Span>, mut new: Span) {
    if new.is_empty() {
        return;
    }
    let first = spans.partition_point(|s| s.end < new.start);
    let last = spans.partition_point(|s| s.start <= new.end);
    if first < last {
        new = new.start.min(spans[first].start)..new.end.max(spans[last - 1].end);
    }
    spans.splice(first..last, [new]);
}

fn covers(spans: &[Span], span: &Span) -> bool {
    span.is_empty()
        || spans
            .iter()
            .any(|s| s.start <= span.start && span.end <= s.end)
}

impl Parts {
    pub fn new(length: Option<u64>, done: Vec<Span>) -> Self {
        let mut parts = Parts {
            length,
            ..Default::default()
        };
        done.into_iter().for_each(|s| add(&mut parts.done, s));
        parts
    }

    pub fn length(&self) -> Option<u64> {
        self.length
    }

    pub fn set_length(&mut self, length: u64) {
        self.length = Some(length);
        for w in &mut self.work {
            w.end = w.end.min(length).max(w.pos);
        }
    }

    pub fn begin(&mut self, id: u64, span: Span) {
        self.work.push(Work {
            id,
            start: span.start,
            pos: span.start,
            end: span.end,
            speed: None,
        });
    }

    fn get(&mut self, id: u64) -> Option<&mut Work> {
        self.work.iter_mut().find(|w| w.id == id)
    }

    pub fn advance(&mut self, id: u64, pos: u64, speed: Option<f64>) {
        if let Some(w) = self.get(id) {
            w.pos = pos.clamp(w.pos, w.end);
            w.speed = speed;
        }
    }

    /// Ends the part of `id` at `at`, which is not before the place it has reached.
    pub fn cut(&mut self, id: u64, at: u64) {
        if let Some(w) = self.get(id) {
            w.end = at.clamp(w.pos, w.end);
        }
    }

    pub fn end_of(&self, id: u64) -> Option<u64> {
        self.work.iter().find(|w| w.id == id).map(|w| w.end)
    }

    /// Lets `id` go on into the span behind its part, if that is free; returns its new end.
    pub fn extend(&mut self, id: u64) -> Option<u64> {
        let end = self.get(id)?.end;
        let free = self.gaps().into_iter().find(|g| g.start == end)?;
        self.get(id)?.end = free.end;
        Some(free.end)
    }

    /// Takes the connection out; what it has not received is free again.
    pub fn end(&mut self, id: u64) {
        if let Some(i) = self.work.iter().position(|w| w.id == id) {
            let w = self.work.swap_remove(i);
            add(&mut self.done, w.start..w.pos);
        }
    }

    /// Everything received so far.
    pub fn received(&self) -> Vec<Span> {
        let mut spans = self.done.clone();
        for w in &self.work {
            add(&mut spans, w.start..w.pos);
        }
        spans
    }

    pub fn completed(&self) -> u64 {
        self.received().iter().map(|s| s.end - s.start).sum()
    }

    pub fn is_whole(&self) -> bool {
        self.length
            .is_some_and(|length| covers(&self.received(), &(0..length)))
    }

    /// Connections whose whole rest another one has received already.
    pub fn redundant(&self) -> Vec<u64> {
        let received = self.received();
        let spare = |w: &&Work| w.pos < w.end && covers(&received, &(w.pos..w.end));
        self.work.iter().filter(spare).map(|w| w.id).collect()
    }

    fn gaps(&self) -> Vec<Span> {
        let mut taken = self.done.clone();
        for w in &self.work {
            add(&mut taken, w.start..w.end);
        }
        let mut gaps = Vec::new();
        let mut at = 0;
        for s in taken {
            if at < s.start {
                gaps.push(at..s.start);
            }
            at = s.end;
        }
        let end = self.length.unwrap_or(OPEN);
        if at < end {
            gaps.push(at..end);
        }
        gaps
    }

    pub fn plan(&self, new: Newcomer) -> Option<Step> {
        let slots = new.slots.max(1) as u64;
        let min_split = new.min_split.max(SMALLEST_PART);
        // The first of the largest, so that a file is filled from its beginning.
        let largest = self
            .gaps()
            .into_iter()
            .rev()
            .max_by_key(|g| g.end - g.start);
        if let Some(gap) = largest {
            if self.length.is_none() {
                return Some(Step::Take(gap));
            }
            let size = gap.end - gap.start;
            let shares = slots.min(size / min_split).max(1);
            return Some(Step::Take(gap.start..gap.start + size.div_ceil(shares)));
        }
        self.length?;

        // Without a measured speed, connections are taken to be equally fast.
        let guess = new.speed.unwrap_or(1.0).max(1.0);
        let (slowest, left) = self
            .work
            .iter()
            .filter(|w| w.pos < w.end && !self.is_raced(w))
            .map(|w| {
                (
                    w,
                    (w.end - w.pos) as f64 / w.speed.unwrap_or(guess).max(1e-9),
                )
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))?;
        let rest = slowest.end - slowest.pos;

        let Some(old_speed) = slowest.speed else {
            // Nothing to go by but the size: cut into equal shares for all that can be opened.
            let shares = (slots + 1).min(rest / min_split);
            return (shares >= 2).then(|| Step::Cut {
                id: slowest.id,
                at: slowest.pos + rest / shares,
            });
        };
        let new_speed = new.speed.unwrap_or(old_speed).max(1.0);
        let alone = new.delay + rest as f64 / new_speed;
        if rest < 2 * SMALLEST_PART {
            let worth = left > 2.0 * alone && left - alone >= MIN_GAIN;
            return worth.then_some(Step::Race(slowest.pos..slowest.end));
        }
        // Both ends are reached at the same time: `keep / old = delay + (rest - keep) / new`.
        let keep =
            old_speed * (new.delay * new_speed + rest as f64) / (old_speed + new_speed).max(1e-9);
        let keep = (keep as u64).clamp(SMALLEST_PART, rest - SMALLEST_PART);
        let gain =
            left - (keep as f64 / old_speed).max(new.delay + (rest - keep) as f64 / new_speed);
        let large = keep >= min_split && rest - keep >= min_split && gain > 0.0;
        // A silent connection holds even its shortened part up, so its own time does not count.
        let silent = old_speed < 1.0 && left - alone >= MIN_GAIN;
        (large || gain >= MIN_GAIN || silent).then(|| Step::Cut {
            id: slowest.id,
            at: slowest.pos + keep,
        })
    }

    fn is_raced(&self, w: &Work) -> bool {
        self.work
            .iter()
            .any(|o| o.id != w.id && o.pos < w.end && w.pos < o.end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;

    fn newcomer(speed: Option<f64>, slots: usize) -> Newcomer {
        Newcomer {
            speed,
            delay: 0.1,
            min_split: 20 * MB,
            slots,
        }
    }

    #[test]
    fn spans_join_when_they_touch() {
        let mut spans = vec![];
        for s in [10..20, 40..50, 20..30, 5..10, 29..41] {
            add(&mut spans, s);
        }
        assert_eq!(spans, vec![5..50]);
        add(&mut spans, 60..70);
        add(&mut spans, 0..2);
        assert_eq!(spans, vec![0..2, 5..50, 60..70]);
    }

    #[test]
    fn a_fresh_file_is_cut_into_equal_shares() {
        let mut parts = Parts::new(None, vec![]);
        assert_eq!(
            parts.plan(newcomer(None, 1)),
            Some(Step::Take(Span {
                start: 0,
                end: OPEN
            }))
        );
        parts.begin(1, 0..OPEN);
        assert_eq!(
            parts.plan(newcomer(None, 3)),
            None,
            "the length is not known"
        );
        parts.set_length(400 * MB);
        for (id, slots) in [(2, 3), (3, 2), (4, 1)] {
            loop {
                match parts.plan(newcomer(None, slots)).unwrap() {
                    Step::Cut { id, at } => parts.cut(id, at),
                    Step::Take(span) => {
                        assert_eq!(span.end - span.start, 100 * MB);
                        parts.begin(id, span);
                        break;
                    }
                    Step::Race(_) => panic!(),
                }
            }
        }
        assert!(parts.gaps().is_empty());
    }

    #[test]
    fn a_small_file_is_cut_only_when_that_saves_time() {
        let mut parts = Parts::new(Some(4 * MB), vec![]);
        parts.begin(1, 0..4 * MB);
        assert_eq!(parts.plan(newcomer(Some(1e6), 4)), None, "nothing measured");
        parts.advance(1, MB, Some(50e6));
        assert_eq!(parts.plan(newcomer(Some(50e6), 4)), None, "done in no time");
        parts.advance(1, MB, Some(1e5));
        let Some(Step::Cut { id: 1, at }) = parts.plan(newcomer(Some(1e5), 4)) else {
            panic!()
        };
        // Equal speeds: the old connection keeps half, and what it fetches during the delay.
        assert!((at - MB).abs_diff(3 * MB / 2) < 10_000, "{at}");
    }

    #[test]
    fn a_silent_connection_loses_all_but_the_smallest_part() {
        let mut parts = Parts::new(Some(100 * MB), vec![]);
        parts.begin(1, 0..100 * MB);
        parts.advance(1, MB, Some(0.0));
        let step = parts.plan(newcomer(Some(1e6), 1));
        assert_eq!(
            step,
            Some(Step::Cut {
                id: 1,
                at: MB + SMALLEST_PART
            })
        );
        parts.cut(1, MB + SMALLEST_PART);
        parts.begin(2, MB + SMALLEST_PART..100 * MB);
        parts.advance(2, 100 * MB, Some(1e6));
        parts.end(2);
        let rest = MB..MB + SMALLEST_PART;
        assert_eq!(
            parts.plan(newcomer(Some(1e6), 1)),
            Some(Step::Race(rest.clone()))
        );
        parts.begin(3, rest.clone());
        assert_eq!(
            parts.plan(newcomer(Some(1e6), 1)),
            None,
            "raced once at most"
        );
        parts.advance(3, rest.end, Some(1e6));
        assert_eq!(parts.redundant(), vec![1]);
        assert!(parts.is_whole());
    }

    #[test]
    fn a_connection_goes_on_into_a_free_span_only() {
        let mut parts = Parts::new(Some(300), vec![200..250]);
        parts.begin(1, 0..100);
        parts.advance(1, 100, None);
        assert_eq!(parts.extend(1), Some(200));
        parts.advance(1, 200, None);
        assert_eq!(parts.extend(1), None);
        assert_eq!(parts.completed(), 250);
    }

    /// xorshift64*
    struct Random(u64);
    impl Random {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 1) % n
        }
    }

    /// Runs whole downloads with connections of random speeds that fail, fall silent and end
    /// early, and checks that every byte arrives, and that no more than the races ask twice.
    #[test]
    fn random_downloads_end_whole() {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
            | 1;
        println!("seed {seed}");
        let mut random = Random(seed);
        for round in 0..300 {
            let length = 1 + random.below(200 * MB);
            let split = 1 + random.below(16) as usize;
            let min_split = SMALLEST_PART << random.below(8);
            let mut parts = Parts::new(Some(length), vec![]);
            // id, position, bytes a step, asked span
            let mut live: Vec<(u64, u64, u64)> = vec![];
            let (mut next, mut fetched, mut raced) = (0, 0u64, 0u64);
            for step in 0.. {
                assert!(step < 200_000, "round {round}: no end in sight");
                while live.len() < split {
                    let new = Newcomer {
                        speed: (random.below(2) == 0).then(|| (1 + random.below(20 * MB)) as f64),
                        delay: random.below(500) as f64 / 1000.0,
                        min_split,
                        slots: split - live.len(),
                    };
                    let span = match parts.plan(new) {
                        None => break,
                        Some(Step::Cut { id, at }) => {
                            let before = parts.gaps().len();
                            parts.cut(id, at);
                            assert!(parts.gaps().len() > before, "a cut frees something");
                            continue;
                        }
                        Some(Step::Take(span)) => {
                            assert!(live.iter().all(|&(id, pos, _)| {
                                let end = parts.get(id).unwrap().end;
                                pos >= span.end || end <= span.start
                            }));
                            span
                        }
                        Some(Step::Race(span)) => {
                            raced += span.end - span.start;
                            span
                        }
                    };
                    assert!(span.start < span.end && span.end <= length);
                    let speed = match random.below(8) {
                        0 => 0,
                        _ => 1 + random.below(4 * MB),
                    };
                    live.push((next, span.start, speed));
                    parts.begin(next, span);
                    next += 1;
                }
                let mut i = 0;
                while i < live.len() {
                    let (id, pos, speed) = live[i];
                    let end = parts.get(id).unwrap().end;
                    let to = (pos + speed).min(end);
                    fetched += to - pos;
                    live[i].1 = to;
                    parts.advance(id, to, Some(speed as f64 * 10.0));
                    // A silent connection is given up in the end, as a time out does.
                    let gives_up = random.below(100) == 0;
                    if (to == end && parts.extend(id).is_none()) || gives_up {
                        parts.end(id);
                        live.swap_remove(i);
                    } else {
                        i += 1;
                    }
                }
                for id in parts.redundant() {
                    parts.end(id);
                    live.retain(|w| w.0 != id);
                }
                if parts.is_whole() {
                    break;
                }
            }
            assert_eq!(parts.completed(), length);
            assert!(
                fetched <= length + raced,
                "round {round}: {fetched} of {length}"
            );
        }
    }
}
