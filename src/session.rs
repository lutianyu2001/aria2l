// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! The thread that decides: it alone changes the queue, the parts and what is known of servers.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use ureq::Agent;
use ureq::http::{Uri, header};

use crate::agent;
use crate::connection::{Answer, Control, Event as Message, Job};
use crate::download::{Alone, Dead, Download, Source, Status};
use crate::error::{Code, Error};
use crate::host::{Host, failed_wait};
use crate::options::{Net, Options};
use crate::parts::{Newcomer, OPEN, Parts, SMALLEST_PART, Span, Step};
use crate::speed::{Meter, Throttle};
use crate::store::{Finish, Resume, Store, Target, file_system, same_path};

/// How often speeds are measured and waits looked at.
const TICK: Duration = Duration::from_millis(50);
/// How long `run(RunMode::Once)` takes at most.
const ONCE: Duration = Duration::from_millis(250);
/// How often the progress of an unfinished file is written.
const SAVE_EVERY: Duration = Duration::from_secs(3);
/// A connection without data for this long counts as silent when parts are planned.
const SILENT: Duration = Duration::from_secs(2);
/// A server that has not answered the first request for a file after this long is left for another.
const UNANSWERED: Duration = Duration::from_secs(3);
/// A connection this many times slower than the others, for `SLOW_TIME`, is replaced.
const SLOW_FACTOR: f64 = 10.0;
const SLOW_TIME: Duration = Duration::from_secs(10);
/// A slow server is left alone for this long when there is another.
const SLOW_WAIT: Duration = Duration::from_secs(30);
/// How often a file that changes at its only server is started again.
const MOST_RESTARTS: u32 = 3;
/// How many whole files are checked and written to the disk at once.
const MOST_CHECKS: usize = 16;
/// While this many whole files wait for that, no further download is started.
const MOST_UNCHECKED: usize = 64;
/// The size to compare servers by while a file's length is not known.
const USUAL_SIZE: u64 = 1 << 20;
/// What a short connection has to have received for its speed to say something.
const MEASURABLE: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DownloadId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Start,
    Pause,
    Stop,
    Complete,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    /// Until no download is left.
    Default,
    /// For at most a second.
    Once,
}

/// Told of each event, on the thread that calls the session.
pub type Callback = Box<dyn FnMut(Event, DownloadId) + Send>;

#[derive(Default)]
pub struct Config {
    pub on_event: Option<Callback>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlobalStat {
    pub active: usize,
    /// Waiting or paused.
    pub waiting: usize,
    /// Complete, failed or removed.
    pub stopped: usize,
    /// Bytes a second.
    pub speed: u64,
}

/// A download at the moment of asking.
#[derive(Debug, Clone)]
pub struct DownloadHandle {
    pub status: Status,
    /// 0 while it is not known.
    pub total_length: u64,
    pub completed_length: u64,
    /// Bytes a second.
    pub speed: u64,
    pub connections: usize,
    /// Why the download failed.
    pub error: Option<Error>,
    /// The finished file; `None` until the download has started once.
    pub path: Option<PathBuf>,
    pub uris: Vec<String>,
}

struct Connection {
    download: u64,
    source: usize,
    host: String,
    /// It asks where a redirect led, not the address given.
    direct: bool,
    ranged: bool,
    start: u64,
    control: Arc<Control>,
    sent: Instant,
    answered: Option<Instant>,
    meter: Meter,
    moved_at: (Instant, u64),
    speed: Option<f64>,
    slow_since: Option<Instant>,
}

pub struct Session {
    options: Options,
    config: Config,
    downloads: BTreeMap<u64, Download>,
    waiting: VecDeque<u64>,
    /// Whole files that wait to be checked, and how many are being checked.
    unchecked: VecDeque<u64>,
    checks: usize,
    connections: HashMap<u64, Connection>,
    hosts: HashMap<String, Host>,
    agents: Vec<(Net, bool, Agent)>,
    limit: Arc<Throttle>,
    received: Arc<AtomicU64>,
    meter: Meter,
    ticked: Instant,
    last_id: u64,
    last_error: i32,
    over: bool,
    notices: Vec<(Event, u64)>,
    sender: Sender<Message>,
    messages: Receiver<Message>,
}

/// Whether credentials meant for `a` may go to `b`.
fn same_host(a: &Uri, b: &Uri) -> bool {
    let host = |uri: &Uri| uri.host().map(str::to_lowercase);
    host(a) == host(b) && (a.scheme() == b.scheme() || b.scheme_str() == Some("https"))
}

impl Session {
    pub fn new(options: &[(&str, &str)], config: Config) -> Result<Session, Error> {
        let mut all = Options::default();
        all.set_all(options)?;
        let (sender, messages) = channel();
        let now = Instant::now();
        Ok(Session {
            limit: Arc::new(Throttle::new(all.overall_limit)),
            options: all,
            config,
            downloads: BTreeMap::new(),
            waiting: VecDeque::new(),
            unchecked: VecDeque::new(),
            checks: 0,
            connections: HashMap::new(),
            hosts: HashMap::new(),
            agents: Vec::new(),
            received: Arc::default(),
            meter: Meter::new(now, 0),
            ticked: now,
            last_id: 0,
            last_error: 0,
            over: false,
            notices: Vec::new(),
            sender,
            messages,
        })
    }

    /// Queues one file that every URI in `uris` names, at `position` in the queue or at its end.
    pub fn add_uri(
        &mut self,
        uris: &[&str],
        options: &[(&str, &str)],
        position: Option<usize>,
    ) -> Result<DownloadId, Error> {
        if self.over {
            return Err(Error::new(Code::Unknown, "the session is shut down"));
        }
        if uris.is_empty() {
            return Err(Error::new(Code::Unknown, "a download needs an address"));
        }
        let now = Instant::now();
        let mut own = self.options.clone();
        own.set_all(options)?;
        let sources: Result<Vec<_>, _> = uris.iter().map(|uri| Source::new(uri, now)).collect();
        let id = self.next_id();
        let download = Download::new(own, sources?, now);
        self.downloads.insert(id, download);
        let place = position.unwrap_or(usize::MAX).min(self.waiting.len());
        self.waiting.insert(place, id);
        Ok(DownloadId(id))
    }

    /// Downloads, and returns whether downloads are left that are not paused.
    pub fn run(&mut self, mode: RunMode) -> bool {
        let until = Instant::now() + ONCE;
        loop {
            self.step(Instant::now());
            self.notify();
            if self.over || !self.is_busy() {
                return false;
            }
            let now = Instant::now();
            let wait = match mode {
                RunMode::Once if now >= until => return true,
                RunMode::Once => TICK.min(until - now),
                RunMode::Default => TICK,
            };
            if let Ok(message) = self.messages.recv_timeout(wait) {
                self.handle(message);
                while let Ok(message) = self.messages.try_recv() {
                    self.handle(message);
                }
            }
        }
    }

    pub fn active_downloads(&self) -> Vec<DownloadId> {
        self.active().into_iter().map(DownloadId).collect()
    }

    pub fn global_stat(&self) -> GlobalStat {
        let count =
            |test: fn(&Download) -> bool| self.downloads.values().filter(|d| test(d)).count();
        GlobalStat {
            active: count(|d| d.status == Status::Active),
            waiting: count(|d| matches!(d.status, Status::Waiting | Status::Paused)),
            stopped: count(Download::is_done),
            speed: self.meter.speed() as u64,
        }
    }

    pub fn download_handle(&self, id: DownloadId) -> Option<DownloadHandle> {
        let d = self.downloads.get(&id.0)?;
        // The connections may have come further than the parts know.
        let ahead: u64 = d
            .connections
            .iter()
            .map(|c| self.connections[c].control.pos() - self.connections[c].start)
            .sum();
        let done = d.parts.completed();
        let total = d.parts.length().unwrap_or(0);
        let now = match total {
            0 => done.max(ahead),
            _ => done,
        };
        Some(DownloadHandle {
            status: d.status,
            total_length: total,
            completed_length: now,
            speed: match d.status {
                Status::Active => d.meter.speed() as u64,
                _ => 0,
            },
            connections: d.connections.len(),
            error: d.error.clone(),
            path: d.target.as_ref().map(|t| t.path.clone()),
            uris: d.sources.iter().map(|s| s.uri.clone()).collect(),
        })
    }

    /// `false` when there is no such download, or it is not one that can be paused.
    pub fn pause_download(&mut self, id: DownloadId, force: bool) -> bool {
        let pausable =
            |d: &Download| matches!(d.status, Status::Active | Status::Waiting) && !d.checking;
        if !self.downloads.get(&id.0).is_some_and(pausable) {
            return false;
        }
        self.halt(id.0, !force);
        self.waiting.retain(|&w| w != id.0);
        self.set_status(id.0, Status::Paused, Event::Pause);
        self.notify();
        true
    }

    /// Puts a paused download at the end of the queue.
    pub fn unpause_download(&mut self, id: DownloadId) -> bool {
        match self.downloads.get_mut(&id.0) {
            Some(d) if d.status == Status::Paused => d.status = Status::Waiting,
            _ => return false,
        }
        self.waiting.push_back(id.0);
        true
    }

    /// Ends a download. What it has written stays, so that it can be added again and go on.
    pub fn remove_download(&mut self, id: DownloadId, force: bool) -> bool {
        if self.downloads.get(&id.0).is_none_or(Download::is_done) {
            return false;
        }
        self.end(id.0, !force);
        self.notify();
        true
    }

    /// Changes options of a download. Those that say where the file goes have no effect once
    /// it has started.
    pub fn change_option(&mut self, id: DownloadId, options: &[(&str, &str)]) -> Result<(), Error> {
        let d = self.downloads.get_mut(&id.0);
        let d = d.ok_or_else(|| Error::new(Code::Unknown, "there is no such download"))?;
        let mut new = d.options.clone();
        new.set_all(options)?;
        if new.limit != d.options.limit {
            d.limit.set(new.limit);
        }
        d.options = new;
        Ok(())
    }

    /// Changes the options that downloads added from now on start from, the number of files
    /// at once and the limit for all of them.
    pub fn change_global_option(&mut self, options: &[(&str, &str)]) -> Result<(), Error> {
        let mut new = self.options.clone();
        new.set_all(options)?;
        if new.overall_limit != self.options.overall_limit {
            self.limit.set(new.overall_limit);
        }
        self.options = new;
        Ok(())
    }

    /// Stops everything. `force` does not wait for the disk: what arrived since progress was
    /// last written is fetched again when the download goes on.
    pub fn shutdown(&mut self, force: bool) {
        if self.over {
            return;
        }
        self.over = true;
        let left: Vec<u64> = self
            .downloads
            .iter()
            .filter(|(_, d)| !d.is_done())
            .map(|(&id, _)| id)
            .collect();
        // First all of them, so that none goes on while the files of others are written.
        for &id in &left {
            self.halt(id, false);
        }
        for (_, _, agent) in self.agents.drain(..) {
            agent.shutdown();
        }
        for id in left {
            self.end(id, !force);
        }
        self.notify();
    }

    /// Ends the session. Returns the code of the last error, 0 for none.
    pub fn finish(mut self) -> i32 {
        self.shutdown(true);
        self.last_error
    }

    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    fn is_busy(&self) -> bool {
        let busy = |d: &Download| matches!(d.status, Status::Active | Status::Waiting);
        self.downloads.values().any(busy)
    }

    fn active(&self) -> Vec<u64> {
        let active = |d: &Download| d.status == Status::Active;
        self.downloads
            .iter()
            .filter(|(_, d)| active(d))
            .map(|(&id, _)| id)
            .collect()
    }

    fn notify(&mut self) {
        for (event, id) in std::mem::take(&mut self.notices) {
            if let Some(callback) = &mut self.config.on_event {
                callback(event, DownloadId(id));
            }
        }
    }

    fn set_status(&mut self, id: u64, status: Status, event: Event) {
        if let Some(d) = self.downloads.get_mut(&id) {
            d.status = status;
            self.notices.push((event, id));
        }
    }

    // ---- What happens to one download ----

    /// Closes the connections of a download and writes its progress.
    fn halt(&mut self, id: u64, save: bool) {
        let now = Instant::now();
        for c in self.downloads[&id].connections.clone() {
            self.retire(c, now);
        }
        let d = &self.downloads[&id];
        if let (true, Some(store), Some(state)) = (save, &d.store, d.state())
            && let Err(e) = store.save(&store.snapshot(state))
        {
            self.last_error = e.code as i32;
        }
    }

    fn end(&mut self, id: u64, save: bool) {
        self.halt(id, save);
        self.waiting.retain(|&w| w != id);
        self.unchecked.retain(|&w| w != id);
        let store = self.downloads.get_mut(&id).and_then(|d| d.store.take());
        if store.is_some_and(|s| s.close()) {
            // The check was over, only the news of it had not arrived.
            self.set_status(id, Status::Complete, Event::Complete);
        } else {
            self.set_status(id, Status::Removed, Event::Stop);
        }
    }

    fn fail(&mut self, id: u64, error: Error) {
        self.halt(id, true);
        self.waiting.retain(|&w| w != id);
        self.unchecked.retain(|&w| w != id);
        self.last_error = error.code as i32;
        let Some(d) = self.downloads.get_mut(&id) else {
            return;
        };
        d.checking = false;
        if let Some(store) = d.store.take() {
            store.close();
        }
        d.error = Some(error);
        self.set_status(id, Status::Error, Event::Error);
    }

    /// The file cannot be written. A full disk ends all downloads that go to it.
    fn broken(&mut self, id: u64, error: Error) {
        if error.code != Code::DiskFull {
            return self.fail(id, error);
        }
        let disk = file_system(&self.downloads[&id].options.dir);
        let others: Vec<u64> = self
            .downloads
            .iter()
            .filter(|(_, d)| matches!(d.status, Status::Active | Status::Waiting))
            .filter(|(o, d)| **o == id || file_system(&d.options.dir) == disk)
            .map(|(&id, _)| id)
            .collect();
        for id in others {
            self.fail(id, error.clone());
        }
    }

    /// Starts the file from its beginning.
    fn restart(&mut self, id: u64) {
        self.halt(id, false);
        let Some(d) = self.downloads.get_mut(&id) else {
            return;
        };
        d.parts = Parts::new(None, vec![]);
        d.unconfirmed = false;
        d.agreed = false;
        d.saved_bytes = 0;
        for s in &mut d.sources {
            s.mark = None;
            s.answered = false;
            s.gave = false;
            if s.dead == Some(Dead::Changed) {
                s.dead = None;
            }
        }
        let emptied = match (&d.store, &mut d.target) {
            (Some(store), _) => store.restart(),
            (None, Some(target)) => {
                target.resume = Resume::Fresh;
                Ok(())
            }
            _ => Ok(()),
        };
        if let Err(e) = emptied {
            self.broken(id, e);
        }
    }

    /// The server's file is another than the one it had.
    fn changed(&mut self, id: u64, source: usize) {
        let d = self.downloads.get_mut(&id).unwrap();
        d.sources[source].dead = Some(Dead::Changed);
        if d.has_live_source() {
            return;
        }
        if d.restarts >= MOST_RESTARTS {
            let message = "the file keeps changing at the server";
            return self.fail(id, Error::new(Code::BadAnswer, message));
        }
        d.restarts += 1;
        self.restart(id);
    }

    // ---- What reaches this thread ----

    fn handle(&mut self, message: Message) {
        let now = Instant::now();
        match message {
            Message::Answered(c, answer) => self.answered(c, answer, now),
            Message::AtEnd(c) => {
                let Some(connection) = self.connections.get(&c) else {
                    return;
                };
                let d = self.downloads.get_mut(&connection.download).unwrap();
                d.parts
                    .advance(c, connection.control.pos(), connection.speed);
                match (d.parts.extend(c), &d.store) {
                    (Some(end), Some(store)) => {
                        connection.control.go(store.clone(), d.parts.length(), end);
                    }
                    _ => {
                        self.retire(c, now);
                    }
                }
            }
            Message::Finished(c) => {
                let Some(connection) = self.connections.get(&c) else {
                    return;
                };
                let d = self.downloads.get_mut(&connection.download).unwrap();
                let pos = connection.control.pos();
                if d.parts.length().is_none() {
                    d.parts.advance(c, pos, None);
                    d.parts.set_length(pos);
                }
                d.parts.advance(c, pos, None);
                let short = d.parts.end_of(c).is_some_and(|end| pos < end);
                if short {
                    let message = "the answer ended before its part of the file did";
                    self.lose(c, Error::new(Code::Network, message), now);
                } else {
                    d.sources[connection.source].failures = 0;
                    self.retire(c, now);
                }
            }
            Message::Failed(c, error) => {
                if let Some(connection) = self.connections.get(&c) {
                    if connection.answered.is_none()
                        && let Some(host) = self.hosts.get_mut(&connection.host)
                    {
                        host.failed(connection.sent, now);
                    }
                    self.lose(c, error, now);
                }
            }
            Message::Untrusted(c, error) => {
                let Some(connection) = self.connections.get(&c) else {
                    return;
                };
                let (id, source) = (connection.download, connection.source);
                let direct = connection.direct;
                self.retire(c, now);
                let d = self.downloads.get_mut(&id).unwrap();
                d.trouble = Some(error);
                let s = &mut d.sources[source];
                match direct {
                    // The address given may lead elsewhere by now.
                    true => s.moved = None,
                    false => s.dead = Some(Dead::Failed),
                }
            }
            Message::Broken(c, error) => {
                if let Some(connection) = self.connections.get(&c) {
                    self.broken(connection.download, error);
                }
            }
            Message::Saved(id, result) => {
                let Some(d) = self.downloads.get_mut(&id) else {
                    return;
                };
                d.saving = false;
                if let (Status::Active, Err(e)) = (d.status, result) {
                    self.broken(id, e);
                }
            }
            Message::Checked(id, result) => {
                self.checks -= 1;
                self.checked(id, result);
            }
        }
    }

    fn checked(&mut self, id: u64, result: Result<Finish, Error>) {
        let Some(d) = self.downloads.get_mut(&id) else {
            return;
        };
        if d.status != Status::Active || !d.checking {
            return;
        }
        match result {
            Ok(Finish::Done) => {
                d.checking = false;
                d.store = None;
                self.set_status(id, Status::Complete, Event::Complete);
            }
            Ok(Finish::WrongChecksum) => {
                d.checking = false;
                let givers = d.sources.iter().filter(|s| s.gave).count();
                for s in d.sources.iter_mut().filter(|s| s.gave) {
                    s.suspect = true;
                    if givers == 1 {
                        s.dead = Some(Dead::Failed);
                    }
                }
                if givers > 0 && d.has_live_source() {
                    d.alone = Alone::Unchosen;
                    return self.restart(id);
                }
                if let Some(store) = d.store.take() {
                    store.remove();
                }
                d.parts = Parts::default();
                self.fail(id, Error::new(Code::WrongChecksum, "the checksum is wrong"));
            }
            Ok(Finish::Stopped) => {}
            Err(e) => self.broken(id, e),
        }
    }

    fn answered(&mut self, c: u64, answer: Answer, now: Instant) {
        let Some(connection) = self.connections.get_mut(&c) else {
            return;
        };
        let (id, source) = (connection.download, connection.source);
        let (start, sent, direct) = (connection.start, connection.sent, connection.direct);
        let host = self.hosts.get_mut(&connection.host).unwrap();
        let d = self.downloads.get_mut(&id).unwrap();
        let s = &mut d.sources[source];

        match answer.status {
            200 | 206 => {}
            404 | 410 => {
                let error = Error::new(Code::NotFound, format!("not found: {}", s.name()));
                self.retire(c, now);
                let d = self.downloads.get_mut(&id).unwrap();
                let most = d.options.max_not_found.max(1);
                let wait = d.options.retry_wait;
                let s = &mut d.sources[source];
                d.trouble = Some(error);
                if direct {
                    s.moved = None;
                    return;
                }
                s.not_found += 1;
                s.retry_at = now + wait.max(failed_wait(s.not_found));
                if s.not_found >= most {
                    s.dead = Some(Dead::Failed);
                }
                return;
            }
            429 | 503 => {
                let error = format!("{} refuses connections ({})", s.name(), answer.status);
                let error = Error::new(Code::BadAnswer, error);
                if host.refused(sent, answer.retry_after, now) {
                    self.lose(c, error, now);
                } else {
                    d.trouble = Some(error);
                    self.retire(c, now);
                }
                return;
            }
            416 if start > 0 => {
                self.retire(c, now);
                return self.changed(id, source);
            }
            // An empty file has no first byte to ask for.
            416 if connection.ranged => {
                s.ranges = Some(false);
                self.retire(c, now);
                return;
            }
            status => {
                let error = format!("{} answered {status}", s.name());
                return self.lose(c, Error::new(Code::BadAnswer, error), now);
            }
        }

        host.answered(now.saturating_duration_since(sent));
        connection.answered = Some(now);
        connection.meter = Meter::new(now, start);
        connection.moved_at = (now, start);

        let announced = if answer.status == 206 {
            match answer.range {
                Some((first, _, length)) if first == start => {
                    s.ranges = Some(true);
                    length
                }
                _ => {
                    let error = format!("{} answered with another part", s.name());
                    return self.lose(c, Error::new(Code::BadAnswer, error), now);
                }
            }
        } else {
            // Some servers give parts, but answer a request for all of the file without one.
            if start > 0 || !answer.parts {
                s.ranges = Some(false);
            }
            if start > 0 {
                self.retire(c, now);
                return;
            }
            answer.length
        };

        let known = d.parts.length();
        let other = |a: Option<u64>| announced.is_some() && a.is_some() && a != announced;
        let mut bad = None;
        if other(d.options.expected_length) || (d.agreed && !s.answered && other(known)) {
            bad = Some("has a file of another length");
        } else if (s.mark.is_some() && s.mark != answer.mark) || other(known) {
            self.retire(c, now);
            return self.changed(id, source);
        } else if announced.is_none() && known.or(d.options.expected_length).is_none() {
            // Such an answer is whole only as far as its framing or a checksum can show.
            if answer.status == 206 || (!answer.has_end && d.options.checksum.is_none()) {
                bad = Some("does not tell how long the file is");
            }
        }
        if let Some(why) = bad {
            d.trouble = Some(Error::new(Code::BadAnswer, format!("{} {why}", s.name())));
            s.dead = Some(Dead::Failed);
            self.retire(c, now);
            return;
        }

        if s.mark.is_some() {
            d.unconfirmed = false;
        }
        s.mark = answer.mark;
        s.answered = true;
        if answer.moved.is_some() {
            s.moved = answer.moved;
        }
        let length = announced.or(d.options.expected_length);
        if let Err(e) = Self::prepare(d, length) {
            return self.broken(id, e);
        }
        if let (Some(end), Some(store)) = (d.parts.end_of(c), &d.store) {
            connection.control.go(store.clone(), d.parts.length(), end);
        }
    }

    /// Opens the file and gives it its length.
    fn prepare(d: &mut Download, length: Option<u64>) -> Result<(), Error> {
        let store = match (&d.store, &d.target) {
            (Some(store), _) => store,
            (None, Some(target)) => {
                let store = Arc::new(Store::open(target.clone())?);
                d.store.insert(store)
            }
            (None, None) => return Err(Error::new(Code::Unknown, "the file has no name")),
        };
        if let Some(length) = length {
            d.agreed = true;
            if d.parts.length().is_none() {
                d.parts.set_length(length);
                store.set_length(length)?;
            }
        }
        Ok(())
    }

    // ---- Connections ----

    /// Ends a connection: what it has not received is free again. Returns what it received.
    fn retire(&mut self, c: u64, now: Instant) -> u64 {
        let Some(connection) = self.connections.remove(&c) else {
            return 0;
        };
        connection.control.stop();
        let pos = connection.control.pos();
        let got = pos - connection.start;
        let d = self.downloads.get_mut(&connection.download).unwrap();
        d.parts.advance(c, pos, None);
        d.parts.end(c);
        d.connections.retain(|&o| o != c);
        d.sources[connection.source].connections -= 1;
        d.sources[connection.source].gave |= got > 0;
        let host = self.hosts.get_mut(&connection.host).unwrap();
        host.active -= 1;
        if let Some(answered) = connection.answered {
            host.serving -= 1;
            let seconds = now.saturating_duration_since(answered).as_secs_f64();
            if connection.speed.is_none() && got >= MEASURABLE && seconds > 0.0 {
                host.measured(got as f64 / seconds, now);
            }
        }
        got
    }

    /// Ends a connection that failed, and counts that against its server.
    fn lose(&mut self, c: u64, error: Error, now: Instant) {
        let Some(connection) = self.connections.get(&c) else {
            return;
        };
        let (id, source, direct) = (connection.download, connection.source, connection.direct);
        let got = self.retire(c, now);
        let d = self.downloads.get_mut(&id).unwrap();
        d.trouble = Some(error);
        let s = &mut d.sources[source];
        if direct {
            s.moved = None;
            if got == 0 {
                return;
            }
        }
        if s.ranges == Some(true) && got >= SMALLEST_PART {
            s.failures = 0;
        }
        s.failures += 1;
        s.retry_at = now + d.options.retry_wait.max(failed_wait(s.failures));
        if d.options.max_tries > 0 && s.failures >= d.options.max_tries {
            s.dead = Some(Dead::Failed);
        }
    }

    /// Chooses the server for the next connection of a download, and tells how many
    /// connections could be opened now.
    fn choose(&mut self, id: u64, now: Instant) -> Option<(usize, usize)> {
        let d = self.downloads.get_mut(&id)?;
        let live = |s: &Source| s.dead.is_none();
        if d.unconfirmed && !d.sources.iter().any(|s| live(s) && s.mark.is_some()) {
            // No server can show that the data from before belongs to today's file.
            self.restart(id);
        }
        let d = self.downloads.get_mut(&id)?;
        if let Alone::With(i) = d.alone
            && !live(&d.sources[i])
        {
            d.alone = Alone::Unchosen;
            if d.parts.completed() > 0 {
                self.restart(id);
            }
        }
        let d = self.downloads.get_mut(&id)?;
        let parted = d.sources.iter().any(|s| live(s) && s.ranges != Some(false));
        if !parted {
            // One connection, from the beginning.
            if !d.connections.is_empty() {
                return None;
            }
            if d.parts.completed() > 0 {
                self.restart(id);
            }
        }
        let d = self.downloads.get_mut(&id)?;
        let mut usable = Vec::new();
        let mut slots = 0usize;
        for (i, s) in d.sources.iter().enumerate() {
            let fits = live(s)
                && s.retry_at <= now
                && (!parted || s.ranges != Some(false))
                && (!d.unconfirmed || s.mark.is_some())
                && !matches!(d.alone, Alone::With(only) if only != i);
            if !fits {
                continue;
            }
            let name = s.host();
            let host = self.hosts.entry(name).or_insert_with(|| Host::new(now));
            let room = host
                .room(now)
                .min(d.options.per_server.saturating_sub(s.connections));
            if room > 0 {
                slots = slots.saturating_add(room);
                usable.push(i);
            }
        }
        let host = |i: usize| &self.hosts[&d.sources[i].host()];
        let size = d.parts.length().or(d.options.expected_length);
        let size = size.unwrap_or(USUAL_SIZE) as f64;
        // Servers in trouble come last. Of the others the one that would have the file here
        // first; one that nothing is known of comes behind those, in the order given.
        let rank = |&i: &usize| {
            let (s, host) = (&d.sources[i], host(i));
            let time = host.speed(now).map(|v| host.delay() + size / v.max(1.0));
            let trouble = s.failures + s.not_found + host.failures;
            (s.suspect, trouble, time.unwrap_or(f64::MAX))
        };
        let best = usable.iter().copied().min_by(|a, b| {
            let (a, b) = (rank(a), rank(b));
            (a.0, a.1).cmp(&(b.0, b.1)).then(a.2.total_cmp(&b.2))
        })?;
        // While the best one is at work, a server that is idle and not known gets a try.
        let busy = host(best).active > 0;
        let unknown = usable.iter().copied().find(|&i| {
            let (_, trouble, time) = rank(&i);
            trouble == 0 && time == f64::MAX && host(i).active == 0
        });
        let chosen = unknown.filter(|_| busy).unwrap_or(best);
        if d.alone == Alone::Unchosen {
            d.alone = Alone::With(chosen);
        }
        Some((chosen, slots))
    }

    /// Opens as many connections for a download as its options and servers allow.
    fn fill(&mut self, id: u64, now: Instant) {
        loop {
            let d = &self.downloads[&id];
            if d.status != Status::Active || d.checking {
                return;
            }
            let open = d.connections.len();
            let most = match d.parts.length() {
                // Nothing can be shared out before the length is known.
                None => 1,
                Some(_) => d.options.split,
            };
            if open >= most {
                return;
            }
            let Some((source, slots)) = self.choose(id, now) else {
                break;
            };
            // Choosing can start the file over, or fail it.
            let Some(d) = self.downloads.get_mut(&id) else {
                return;
            };
            if d.status != Status::Active {
                return;
            }
            let host = &self.hosts[&d.sources[source].host()];
            let new = Newcomer {
                speed: host.speed(now),
                delay: host.delay(),
                min_split: d.options.min_split,
                slots: slots.min(most.saturating_sub(open)),
            };
            for &c in &d.connections {
                let connection = &self.connections[&c];
                d.parts
                    .advance(c, connection.control.pos(), connection.speed);
            }
            match d.parts.plan(new) {
                None => return,
                Some(Step::Cut { id: c, at }) => {
                    let control = &self.connections[&c].control;
                    let end = control.cut(at);
                    d.parts
                        .advance(c, control.pos(), self.connections[&c].speed);
                    d.parts.cut(c, end);
                }
                Some(Step::Take(span) | Step::Race(span)) => self.open(id, source, span, now),
            }
        }
        let d = self.downloads.get_mut(&id).unwrap();
        if d.connections.is_empty() && !d.has_live_source() && d.status == Status::Active {
            let error = d.trouble.take();
            let error = error.unwrap_or_else(|| Error::new(Code::Unknown, "no server is left"));
            self.fail(id, error);
        }
    }

    fn agent(&mut self, net: &Net, https: bool) -> Result<Agent, Error> {
        let same = |a: &&(Net, bool, Agent)| a.0 == *net && a.1 == https;
        if let Some((_, _, agent)) = self.agents.iter().find(same) {
            return Ok(agent.clone());
        }
        let agent = agent::build(net, if https { "https" } else { "http" })?;
        self.agents.push((net.clone(), https, agent.clone()));
        Ok(agent)
    }

    fn open(&mut self, id: u64, source: usize, span: Span, now: Instant) {
        let c = self.next_id();
        let d = &self.downloads[&id];
        let s = &d.sources[source];
        let uri = s.moved.as_ref().unwrap_or(&s.address).clone();
        let own = same_host(&s.address, &uri);
        let secret = [header::AUTHORIZATION, header::COOKIE];
        let mut headers = d.options.headers.clone();
        headers.retain(|(name, _)| own || !secret.contains(name));
        if let Some(referer) = &d.options.referer {
            headers.push((header::REFERER, referer.clone()));
        }
        let ranged = s.ranges != Some(false);
        let whole = span.start == 0 && Some(span.end) == d.parts.length();
        let range = match whole {
            // Without an end, a server that has more than it is thought to shows it.
            true => 0..OPEN,
            false => span.clone(),
        };
        let net = d.options.net.clone();
        let throttles = [self.limit.clone(), d.limit.clone()];
        let control = Arc::new(Control::new(&span));
        let connection = Connection {
            download: id,
            source,
            host: s.host(),
            direct: s.moved.is_some(),
            ranged,
            start: span.start,
            control: control.clone(),
            sent: now,
            answered: None,
            meter: Meter::new(now, span.start),
            moved_at: (now, span.start),
            speed: None,
            slow_since: None,
        };
        let agent = self.agent(&net, uri.scheme_str() == Some("https"));
        let d = self.downloads.get_mut(&id).unwrap();
        self.hosts.get_mut(&connection.host).unwrap().active += 1;
        d.sources[source].connections += 1;
        d.connections.push(c);
        d.parts.begin(c, span);
        self.connections.insert(c, connection);
        let agent = match agent {
            Ok(agent) => agent,
            Err(e) => return self.lose(c, e, now),
        };
        let job = Job {
            id: c,
            agent,
            uri,
            headers,
            range: ranged.then_some(range),
            control,
            throttles,
            received: self.received.clone(),
            events: self.sender.clone(),
        };
        let thread = thread::Builder::new().name("aria2l".into());
        if let Err(e) = thread.spawn(move || job.run()) {
            let message = format!("no thread for a connection: {e}");
            self.lose(c, Error::new(Code::Unknown, message), now);
        }
    }

    // ---- What happens as time passes ----

    fn step(&mut self, now: Instant) {
        if self.over {
            return;
        }
        if now.saturating_duration_since(self.ticked) >= TICK {
            self.ticked = now;
            self.measure(now);
        }
        self.start_waiting(now);
        for id in self.active() {
            self.settle(id, now);
            self.fill(id, now);
        }
        while self.checks < MOST_CHECKS
            && let Some(id) = self.unchecked.pop_front()
        {
            self.check(id);
        }
    }

    fn start_waiting(&mut self, now: Instant) {
        loop {
            let downloads = self.downloads.values();
            let running = downloads.filter(|d| d.status == Status::Active && !d.checking);
            let pending = self.unchecked.len() + self.checks;
            if running.count() >= self.options.max_concurrent || pending >= MOST_UNCHECKED {
                return;
            }
            let Some(id) = self.waiting.pop_front() else {
                return;
            };
            self.set_status(id, Status::Active, Event::Start);
            if let Err(e) = self.start(id, now) {
                self.broken(id, e);
            }
        }
    }

    fn start(&mut self, id: u64, now: Instant) -> Result<(), Error> {
        let d = &self.downloads[&id];
        if d.store.is_none() {
            let in_use = |path: &std::path::Path| {
                self.downloads.iter().any(|(&o, d)| {
                    let same = |t: &Target| same_path(&t.path, path);
                    o != id && !d.is_done() && d.target.as_ref().is_some_and(same)
                })
            };
            let target = Target::choose(&d.options, &d.sources[0].uri, in_use)?;
            let d = self.downloads.get_mut(&id).unwrap();
            match &target.resume {
                Resume::Fresh => {}
                Resume::State(state) => {
                    d.parts = Parts::new(Some(state.length), state.parts.clone());
                    for s in &mut d.sources {
                        let noted = state.sources.iter().find(|(uri, _)| *uri == s.uri);
                        s.mark = noted.and_then(|(_, mark)| mark.clone());
                    }
                    d.unconfirmed = d.options.checksum.is_none();
                }
                // The last byte is asked for again: its answer tells the length, also when
                // there is nothing after it.
                Resume::Begun(size) if *size > 1 => {
                    d.parts = Parts::new(None, vec![0..size - 1]);
                }
                Resume::Begun(_) => {}
            }
            d.target = Some(target);
            if d.parts.is_whole() {
                Self::prepare(d, None)?;
            }
        }
        let d = self.downloads.get_mut(&id).unwrap();
        d.meter = Meter::new(now, d.parts.completed());
        (d.saved_at, d.saved_bytes) = (now, d.parts.completed());
        Ok(())
    }

    /// Ends connections that have nothing left to do, and hands a whole file on.
    fn settle(&mut self, id: u64, now: Instant) {
        let d = &self.downloads[&id];
        if d.checking {
            return;
        }
        let spare = match d.parts.is_whole() {
            true => d.connections.clone(),
            false => d.parts.redundant(),
        };
        for c in spare {
            self.retire(c, now);
        }
        let d = self.downloads.get_mut(&id).unwrap();
        if d.parts.is_whole() && d.store.is_some() {
            d.checking = true;
            self.unchecked.push_back(id);
        }
    }

    fn check(&mut self, id: u64) {
        let d = &self.downloads[&id];
        let Some(store) = d.store.clone() else {
            return;
        };
        let (sender, checksum) = (self.sender.clone(), d.options.checksum.clone());
        self.checks += 1;
        self.on_disk(move || {
            let result = store.finish(checksum.as_ref());
            // Windows runs no program that is still open for writing.
            drop(store);
            let _ = sender.send(Message::Checked(id, result));
        });
    }

    /// Does work that waits for the disk on a thread of its own, or here if there is none.
    fn on_disk(&self, work: impl FnOnce() + Clone + Send + 'static) {
        let own = work.clone();
        let thread = thread::Builder::new().name("aria2l-disk".into());
        if thread.spawn(work).is_err() {
            own();
        }
    }

    fn measure(&mut self, now: Instant) {
        self.meter.update(now, self.received.load(Relaxed));
        for id in self.active() {
            let d = self.downloads.get_mut(&id).unwrap();
            let limited = self.limit.is_on() || d.limit.is_on();
            for &c in &d.connections {
                let connection = self.connections.get_mut(&c).unwrap();
                let pos = connection.control.pos();
                if pos > connection.moved_at.1 {
                    connection.moved_at = (now, pos);
                }
                let average = match connection.answered {
                    Some(_) => connection.meter.update(now, pos),
                    None => None,
                };
                connection.speed = match average {
                    // How fast it could be cannot be seen.
                    _ if limited => None,
                    _ if now.saturating_duration_since(connection.moved_at.0) >= SILENT => {
                        connection.meter = Meter::new(now, pos);
                        Some(0.0)
                    }
                    average => average,
                };
                d.parts.advance(c, pos, connection.speed);
                if let Some(speed) = connection.speed.filter(|&v| v > 0.0)
                    && let Some(host) = self.hosts.get_mut(&connection.host)
                {
                    host.measured(speed, now);
                }
            }
            d.meter.update(now, d.parts.completed());
            if !limited {
                self.replace_slow(id, now);
            }
            self.replace_unanswered(id, now);
            self.save(id, now);
        }
    }

    /// Asks another server when the one asked for the length does not answer: until it is known
    /// nothing else can begin, and a server that is down says nothing until the time is out.
    fn replace_unanswered(&mut self, id: u64, now: Instant) {
        let d = &self.downloads[&id];
        let (None, Alone::No, &[c]) = (d.parts.length(), d.alone, &d.connections[..]) else {
            return;
        };
        let connection = &self.connections[&c];
        let (source, sent) = (connection.source, connection.sent);
        if connection.answered.is_some() || now.saturating_duration_since(sent) < UNANSWERED {
            return;
        }
        let mut others = d.sources.iter().enumerate().filter(|(i, s)| {
            *i != source && s.dead.is_none() && s.failures + s.not_found == 0 && s.retry_at <= now
        });
        let hosts = &mut self.hosts;
        let ready = others.any(|(_, s)| match hosts.get_mut(&s.host()) {
            Some(host) => host.failures == 0 && host.room(now) > 0,
            None => true,
        });
        if !ready {
            return;
        }
        if let Some(host) = self.hosts.get_mut(&connection.host) {
            host.failed(sent, now);
        }
        self.retire(c, now);
        let d = self.downloads.get_mut(&id).unwrap();
        d.sources[source].retry_at = now + SLOW_WAIT;
    }

    fn replace_slow(&mut self, id: u64, now: Instant) {
        let d = &self.downloads[&id];
        let speeds: Vec<(u64, f64)> = d
            .connections
            .iter()
            .filter_map(|&c| Some((c, self.connections[&c].speed?)))
            .collect();
        for &(c, speed) in &speeds {
            let d = &self.downloads[&id];
            let source = self.connections[&c].source;
            let others = speeds.iter().filter(|o| o.0 != c).map(|o| o.1);
            let mean = others.clone().sum::<f64>() / others.count().max(1) as f64;
            let elsewhere = d.sources.iter().enumerate().filter(|(i, s)| {
                *i != source
                    && s.dead.is_none()
                    && s.retry_at <= now
                    && s.connections < d.options.per_server
            });
            let elsewhere = elsewhere
                .filter_map(|(_, s)| self.hosts.get(&s.host())?.speed(now))
                .fold(0.0, f64::max);
            let too_slow = d.options.lowest_speed > 0 && speed < d.options.lowest_speed as f64;
            let slow = too_slow || speed * SLOW_FACTOR < mean.max(elsewhere);
            let connection = self.connections.get_mut(&c).unwrap();
            if !slow {
                connection.slow_since = None;
                continue;
            }
            let since = *connection.slow_since.get_or_insert(now);
            if now.saturating_duration_since(since) < SLOW_TIME {
                continue;
            }
            if too_slow {
                let message = "the connection was slower than the lowest speed allowed";
                self.lose(c, Error::new(Code::TimeOut, message), now);
                continue;
            }
            self.retire(c, now);
            let d = self.downloads.get_mut(&id).unwrap();
            let alternative = |(i, s): (usize, &Source)| i != source && s.dead.is_none();
            if d.sources.iter().enumerate().any(alternative) {
                d.sources[source].retry_at = now + SLOW_WAIT;
            }
        }
    }

    fn save(&mut self, id: u64, now: Instant) {
        let d = self.downloads.get_mut(&id).unwrap();
        let due = now.saturating_duration_since(d.saved_at) >= SAVE_EVERY;
        // Without a server that gives parts there is no going on later.
        let useful = d.sources.iter().any(|s| s.ranges == Some(true));
        if !due || d.saving || d.checking || !useful || d.parts.completed() == d.saved_bytes {
            return;
        }
        let (Some(store), Some(state)) = (d.store.clone(), d.state()) else {
            return;
        };
        d.saving = true;
        (d.saved_at, d.saved_bytes) = (now, d.parts.completed());
        let sender = self.sender.clone();
        let snapshot = store.snapshot(state);
        self.on_disk(move || {
            let result = store.save(&snapshot);
            let _ = sender.send(Message::Saved(id, result));
        });
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shutdown(true);
    }
}
