// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! The thread of one connection: one request, its answer, and the data into the file.

use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ureq::http::{HeaderMap, HeaderName, HeaderValue, Uri, header};
use ureq::{Agent, ResponseExt};

use crate::error::{Code, Error};
use crate::parts::{OPEN, Span};
use crate::speed::Throttle;
use crate::store::{Finish, Store};

const BUFFER: usize = 128 * 1024;

/// What reaches the thread that decides.
pub enum Event {
    Answered(u64, Answer),
    /// The part is done, and more of the file would follow on this connection.
    AtEnd(u64),
    /// The answer has been read to its end.
    Finished(u64),
    Failed(u64, Error),
    /// The server's certificate is not one to trust, which asking again does not change.
    Untrusted(u64, Error),
    /// The file could not be written.
    Broken(u64, Error),
    Saved(u64, Result<(), Error>),
    Checked(u64, Result<Finish, Error>),
}

/// The head of an answer.
#[derive(Debug, Default)]
pub struct Answer {
    pub status: u16,
    /// First byte, end and length of the file, from `Content-Range`.
    pub range: Option<(u64, u64, Option<u64>)>,
    pub length: Option<u64>,
    /// Whether the end of the data can be told from a connection that was cut.
    pub has_end: bool,
    /// The server says that it gives parts.
    pub parts: bool,
    /// A strong `ETag`, else `Last-Modified`.
    pub mark: Option<String>,
    pub retry_after: Option<Duration>,
    /// Where redirects led, if there were any.
    pub moved: Option<Uri>,
}

fn text(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    headers.get(name)?.to_str().ok().map(str::trim)
}

fn content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let (range, length) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = range.trim().split_once('-')?;
    let (first, last): (u64, u64) = (first.parse().ok()?, last.parse().ok()?);
    let length = match length.trim() {
        "*" => None,
        length => Some(length.parse().ok()?),
    };
    let fits = first <= last && last < length.unwrap_or(OPEN);
    fits.then_some((first, last + 1, length))
}

impl Answer {
    fn new(status: u16, headers: &HeaderMap) -> Self {
        let length = text(headers, header::CONTENT_LENGTH).and_then(|v| v.parse().ok());
        let tag = text(headers, header::ETAG).filter(|t| !t.starts_with("W/"));
        let mark = tag.or(text(headers, header::LAST_MODIFIED));
        Answer {
            status,
            range: text(headers, header::CONTENT_RANGE)
                .and_then(content_range)
                .filter(|r| length.is_none_or(|l| l == r.1 - r.0)),
            length,
            has_end: length.is_some() || headers.contains_key(header::TRANSFER_ENCODING),
            parts: text(headers, header::ACCEPT_RANGES) == Some("bytes"),
            mark: mark
                .filter(|m| !m.is_empty() && !m.contains('\t'))
                .map(str::to_owned),
            retry_after: text(headers, header::RETRY_AFTER)
                .and_then(|v| v.parse().ok())
                .map(|s: u32| Duration::from_secs(s.into())),
            moved: None,
        }
    }
}

enum Order {
    /// Nothing yet: wait.
    None,
    /// Fetch, for a file of this length if it is known.
    Go(Arc<Store>, Option<u64>),
    Stop,
}

/// What the deciding thread and a connection share.
///
/// Data is written while `state` is locked. So once `cut` or `stop` has returned, the
/// connection writes nothing outside of what it was left with.
pub struct Control {
    state: Mutex<(Order, u64)>,
    changed: Condvar,
    pos: AtomicU64,
}

impl Control {
    pub fn new(span: &Span) -> Self {
        Control {
            state: Mutex::new((Order::None, span.end)),
            changed: Condvar::new(),
            pos: AtomicU64::new(span.start),
        }
    }

    pub fn pos(&self) -> u64 {
        self.pos.load(Relaxed)
    }

    /// Ends the part at `at` or where the connection has come to; returns the new end.
    pub fn cut(&self, at: u64) -> u64 {
        let mut state = self.state.lock().unwrap();
        state.1 = state.1.min(at.max(self.pos()));
        state.1
    }

    pub fn go(&self, store: Arc<Store>, length: Option<u64>, end: u64) {
        *self.state.lock().unwrap() = (Order::Go(store, length), end);
        self.changed.notify_all();
    }

    pub fn stop(&self) {
        self.state.lock().unwrap().0 = Order::Stop;
        self.changed.notify_all();
    }

    fn length(&self) -> Option<u64> {
        match self.state.lock().unwrap().0 {
            Order::Go(_, length) => length,
            _ => None,
        }
    }

    fn is_stopped(&self) -> bool {
        matches!(self.state.lock().unwrap().0, Order::Stop)
    }

    /// Waits for `go`. `false` when there is nothing more to do.
    fn wait(&self) -> bool {
        let state = self.state.lock().unwrap();
        let waiting = |s: &mut (Order, u64)| matches!(s.0, Order::None);
        let state = self.changed.wait_while(state, waiting).unwrap();
        matches!(state.0, Order::Go(..))
    }

    fn pause_until(&self, time: Instant) {
        let state = self.state.lock().unwrap();
        let running = |s: &mut (Order, u64)| !matches!(s.0, Order::Stop);
        let wait = time.saturating_duration_since(Instant::now());
        let _ = self.changed.wait_timeout_while(state, wait, running);
    }

    /// Writes what belongs to the part. Returns how much that was, and whether the end of the
    /// part is reached; `None` to stop.
    fn write(&self, data: &[u8]) -> Result<Option<(usize, bool)>, Error> {
        let mut state = self.state.lock().unwrap();
        let (Order::Go(store, _), end) = &*state else {
            return Ok(None);
        };
        let (pos, end) = (self.pos(), *end);
        let n = data.len().min((end - pos).try_into().unwrap_or(usize::MAX));
        store.write(&data[..n], pos)?;
        self.pos.store(pos + n as u64, Relaxed);
        let at_end = pos + n as u64 == end;
        if at_end {
            // What comes next is for the deciding thread to say.
            state.0 = Order::None;
        }
        Ok(Some((n, at_end)))
    }
}

/// Whether a server was refused for its certificate.
fn is_untrusted(e: &ureq::Error) -> bool {
    let tls = match e {
        ureq::Error::Rustls(e) => Some(e),
        // The handshake runs as the first data is sent, whose errors are those of a socket.
        ureq::Error::Io(e) => e.get_ref().and_then(|e| e.downcast_ref()),
        _ => None,
    };
    matches!(tls, Some(rustls::Error::InvalidCertificate(_)))
}

fn read(body: &mut impl Read, data: &mut [u8]) -> Result<usize, Error> {
    loop {
        match body.read(data) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            read => return read.map_err(|e| Error::network(&ureq::Error::from(e))),
        }
    }
}

pub struct Job {
    pub id: u64,
    pub agent: Agent,
    pub uri: Uri,
    pub headers: Vec<(HeaderName, HeaderValue)>,
    /// The part to ask for; `None` asks for the file without naming a part.
    pub range: Option<Span>,
    pub control: Arc<Control>,
    pub throttles: [Arc<Throttle>; 2],
    /// Counts what all connections receive.
    pub received: Arc<AtomicU64>,
    pub events: Sender<Event>,
}

impl Job {
    pub fn run(self) {
        let id = self.id;
        let end = self
            .transfer()
            .unwrap_or_else(|e| Some(Event::Failed(id, e)));
        if let Some(event) = end.filter(|_| !self.control.is_stopped()) {
            let _ = self.events.send(event);
        }
    }

    /// `None` when it was told to stop.
    fn transfer(&self) -> Result<Option<Event>, Error> {
        let mut request = self.agent.get(&self.uri);
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        if let Some(range) = &self.range {
            let range = match range.end {
                OPEN => format!("bytes={}-", range.start),
                end => format!("bytes={}-{}", range.start, end - 1),
            };
            request = request.header(header::RANGE, range);
        }
        let answer = match request.call() {
            Ok(answer) => answer,
            Err(e) if is_untrusted(&e) => {
                return Ok(Some(Event::Untrusted(self.id, Error::network(&e))));
            }
            Err(e) => return Err(Error::network(&e)),
        };
        let mut head = Answer::new(answer.status().as_u16(), answer.headers());
        head.moved = Some(answer.get_uri().clone()).filter(|u| *u != self.uri);
        let covered = match head.range {
            Some((_, end, _)) => Some(end),
            None => head.length,
        };
        let _ = self.events.send(Event::Answered(self.id, head));
        if !self.control.wait() {
            return Ok(None);
        }

        let mut body = answer.into_body().into_reader();
        let mut buffer = vec![0; BUFFER];
        loop {
            let n = read(&mut body, &mut buffer)?;
            if n == 0 {
                return Ok(Some(Event::Finished(self.id)));
            }
            self.received.fetch_add(n as u64, Relaxed);
            // An answer that did not tell its length shows only at its end whether it fits.
            let ahead = self.control.pos() + n as u64;
            if let Some(most) = covered.or_else(|| self.control.length())
                && (ahead > most
                    || (ahead == most && covered.is_none() && read(&mut body, &mut [0])? > 0))
            {
                let message = "the server sends more than the file is long";
                return Err(Error::new(Code::BadAnswer, message));
            }
            let mut data = &buffer[..n];
            while !data.is_empty() {
                let (written, at_end) = match self.control.write(data) {
                    Ok(Some(done)) => done,
                    Ok(None) => return Ok(None),
                    Err(e) => return Ok(Some(Event::Broken(self.id, e))),
                };
                data = &data[written..];
                if !at_end {
                    continue;
                }
                if covered == Some(self.control.pos()) {
                    return Ok(Some(Event::Finished(self.id)));
                }
                // The rest of `data` belongs to what comes next, if that is still free.
                let _ = self.events.send(Event::AtEnd(self.id));
                if !self.control.wait() {
                    return Ok(None);
                }
            }
            for throttle in &self.throttles {
                if let Some(time) = throttle.book(n) {
                    self.control.pause_until(time);
                }
            }
        }
    }
}
