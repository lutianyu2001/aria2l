// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! An HTTP/1.1 server for tests that misbehaves on request, and helpers around it.

#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use aria2l::{Config, DownloadHandle, DownloadId, RunMode, Session, Status};

/// Bytes that differ from place to place and from seed to seed.
pub fn content(seed: u64, length: usize) -> Arc<Vec<u8>> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut data = Vec::with_capacity(length + 8);
    while data.len() < length {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        data.extend_from_slice(&x.to_le_bytes());
    }
    data.truncate(length);
    Arc::new(data)
}

/// The project's directory, or the one that takes its place where the tests were not built.
pub fn root() -> PathBuf {
    let here = std::env::var_os("CARGO_MANIFEST_DIR");
    here.map_or(env!("CARGO_MANIFEST_DIR").into(), PathBuf::from)
}

#[derive(Debug, Clone)]
pub struct Request {
    /// How many requests came before this one, and how many of them for the same path.
    pub n: usize,
    pub path: String,
    pub range: Option<(u64, Option<u64>)>,
    pub headers: HashMap<String, String>,
    /// Connections being answered now, this one included.
    pub open: usize,
}

#[derive(Clone)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Arc<Vec<u8>>,
    /// The part of `body` that is sent.
    pub from: usize,
    pub to: usize,
    pub wait: Duration,
    /// Closes the connection after this many bytes of the body.
    pub cut: Option<usize>,
    /// Sends nothing more after this many bytes, but keeps the connection open.
    pub silence: Option<usize>,
    /// Bytes a second.
    pub speed: Option<usize>,
    /// `None` leaves the header out.
    pub length: Option<usize>,
    pub chunked: bool,
}

impl Reply {
    pub fn status(status: u16) -> Reply {
        Reply {
            status,
            headers: vec![],
            body: Arc::new(vec![]),
            from: 0,
            to: 0,
            wait: Duration::ZERO,
            cut: None,
            silence: None,
            speed: None,
            length: Some(0),
            chunked: false,
        }
    }

    /// The whole of `body`, as a server without parts sends it.
    pub fn whole(body: &Arc<Vec<u8>>) -> Reply {
        Reply {
            body: body.clone(),
            to: body.len(),
            length: Some(body.len()),
            ..Reply::status(200)
        }
    }

    /// What a well-behaved server answers.
    pub fn good(request: &Request, body: &Arc<Vec<u8>>) -> Reply {
        let length = body.len();
        let Some((from, to)) = request.range else {
            return Reply::whole(body).header("ETag", "\"one\"");
        };
        let from = from as usize;
        let to = to.map_or(length, |to| (to as usize + 1).min(length));
        if from >= length {
            return Reply::status(416).header("Content-Range", &format!("bytes */{length}"));
        }
        Reply {
            status: 206,
            from,
            to,
            length: Some(to - from),
            ..Reply::whole(body)
        }
        .header("ETag", "\"one\"")
        .header(
            "Content-Range",
            &format!("bytes {from}-{}/{length}", to - 1),
        )
    }

    pub fn header(mut self, name: &str, value: &str) -> Reply {
        self.headers.retain(|(n, _)| n != name);
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn without(mut self, name: &str) -> Reply {
        self.headers.retain(|(n, _)| n != name);
        self
    }

    pub fn speed(self, speed: usize) -> Reply {
        Reply {
            speed: Some(speed),
            ..self
        }
    }

    pub fn cut(self, after: usize) -> Reply {
        Reply {
            cut: Some(after),
            ..self
        }
    }

    pub fn silence(self, after: usize) -> Reply {
        Reply {
            silence: Some(after),
            ..self
        }
    }

    pub fn wait(self, ms: u64) -> Reply {
        Reply {
            wait: Duration::from_millis(ms),
            ..self
        }
    }
}

type Answer = dyn Fn(&Request) -> Reply + Send + Sync;

pub struct Server {
    pub port: u16,
    /// Every request, in the order they came.
    pub log: Arc<Mutex<Vec<Request>>>,
    /// Bodies' bytes given to the socket.
    pub sent: Arc<AtomicUsize>,
    pub connections: Arc<AtomicUsize>,
    /// Whether a request waits a little for the one before it to be over here, too, before `Request::open` is
    /// counted: the server learns that later than the client, who may have sent the next one by then.
    pub settle: Arc<AtomicBool>,
}

struct Shared {
    answer: Box<Answer>,
    log: Arc<Mutex<Vec<Request>>>,
    sent: Arc<AtomicUsize>,
    open: AtomicUsize,
    settle: Arc<AtomicBool>,
}

impl Server {
    pub fn new(answer: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Server {
        Server::start(answer, None)
    }

    /// Serves one file, whatever the path.
    pub fn file(body: &Arc<Vec<u8>>) -> Server {
        let body = body.clone();
        Server::new(move |r| Reply::good(r, &body))
    }

    pub fn tls(answer: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Server {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        let data = root().join("tests/data");
        let certificate = CertificateDer::from_pem_file(data.join("server.pem")).unwrap();
        let key = PrivateKeyDer::from_pem_file(data.join("server.key")).unwrap();
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .unwrap();
        Server::start(answer, Some(Arc::new(config)))
    }

    fn start(
        answer: impl Fn(&Request) -> Reply + Send + Sync + 'static,
        tls: Option<Arc<rustls::ServerConfig>>,
    ) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (log, sent) = (Arc::default(), Arc::default());
        let connections = Arc::new(AtomicUsize::new(0));
        let settle = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared {
            answer: Box::new(answer),
            log: Arc::clone(&log),
            sent: Arc::clone(&sent),
            open: AtomicUsize::new(0),
            settle: Arc::clone(&settle),
        });
        let count = Arc::clone(&connections);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                count.fetch_add(1, SeqCst);
                let (shared, tls) = (shared.clone(), tls.clone());
                thread::spawn(move || {
                    let _ = stream.set_nodelay(true);
                    match tls {
                        None => {
                            let reader = BufReader::new(&stream);
                            let _ = shared.serve(reader, &stream, &stream);
                        }
                        Some(config) => {
                            let session = rustls::ServerConnection::new(config).unwrap();
                            let tcp = stream.try_clone().unwrap();
                            let tls = Mutex::new(rustls::StreamOwned::new(session, stream));
                            let both = Locked(&tls);
                            let _ = shared.serve(BufReader::new(both), both, &tcp);
                        }
                    }
                });
            }
        });
        Server {
            port,
            log,
            sent,
            connections,
            settle,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    pub fn requests(&self) -> Vec<Request> {
        self.log.lock().unwrap().clone()
    }

    pub fn sent(&self) -> usize {
        self.sent.load(SeqCst)
    }
}

/// One TLS stream for the reading and the writing half.
#[derive(Clone, Copy)]
struct Locked<'a>(&'a Mutex<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>);

impl Read for Locked<'_> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        self.0.lock().unwrap().read(data)
    }
}

impl Write for Locked<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.lock().unwrap().flush()
    }
}

impl Shared {
    fn serve(&self, mut from: impl BufRead, mut to: impl Write, tcp: &TcpStream) -> io::Result<()> {
        loop {
            let mut line = String::new();
            if from.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let path = line.split(' ').nth(1).unwrap_or("").to_owned();
            let mut headers = HashMap::new();
            loop {
                let mut line = String::new();
                from.read_line(&mut line)?;
                let Some((name, value)) = line.trim_end().split_once(':') else {
                    break;
                };
                headers.insert(name.to_lowercase(), value.trim().to_owned());
            }
            let range = headers.get("range").map(|v| {
                let (a, b) = v.strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                (a.parse().unwrap(), b.parse().ok())
            });
            let mut open = self.open.fetch_add(1, SeqCst) + 1;
            let until = Instant::now() + Duration::from_millis(500);
            while self.settle.load(SeqCst) && open > 1 && Instant::now() < until {
                thread::sleep(Duration::from_millis(1));
                open = self.open.load(SeqCst);
            }
            let request = {
                let mut log = self.log.lock().unwrap();
                let request = Request {
                    n: log.len(),
                    path,
                    range,
                    headers,
                    open,
                };
                log.push(request.clone());
                request
            };
            if line.starts_with("CONNECT") {
                return tunnel(&request.path, from, to, tcp);
            }
            let reply = (self.answer)(&request);
            let done = self.send(&reply, &mut to, tcp);
            self.open.fetch_sub(1, SeqCst);
            if !done? {
                return tcp.shutdown(Shutdown::Both);
            }
        }
    }

    /// Returns whether the connection can take another request.
    fn send(&self, reply: &Reply, to: &mut impl Write, tcp: &TcpStream) -> io::Result<bool> {
        thread::sleep(reply.wait);
        let mut head = format!("HTTP/1.1 {} Something\r\n", reply.status);
        for (name, value) in &reply.headers {
            head += &format!("{name}: {value}\r\n");
        }
        match (reply.chunked, reply.length) {
            (true, _) => head += "Transfer-Encoding: chunked\r\n",
            (_, Some(length)) => head += &format!("Content-Length: {length}\r\n"),
            _ => head += "Connection: close\r\n",
        }
        to.write_all(format!("{head}\r\n").as_bytes())?;
        to.flush()?;
        let body = &reply.body[reply.from..reply.to];
        let end = reply.cut.unwrap_or(usize::MAX).min(body.len());
        let end = reply.silence.unwrap_or(usize::MAX).min(end);
        let start = Instant::now();
        let step = reply
            .speed
            .map_or(256 * 1024, |s| (s / 50).clamp(1, 64 * 1024));
        let mut at = 0;
        while at < end {
            let piece = &body[at..(at + step).min(end)];
            if reply.chunked {
                to.write_all(format!("{:x}\r\n", piece.len()).as_bytes())?;
            }
            to.write_all(piece)?;
            if reply.chunked {
                to.write_all(b"\r\n")?;
            }
            to.flush()?;
            at += piece.len();
            self.sent.fetch_add(piece.len(), SeqCst);
            if let Some(speed) = reply.speed {
                let due = Duration::from_secs_f64(at as f64 / speed as f64);
                thread::sleep(due.saturating_sub(start.elapsed()));
            }
        }
        if reply.silence.is_some() {
            // Until the other side goes away.
            let mut one = [0];
            let _ = tcp.peek(&mut one);
            return Ok(false);
        }
        if reply.chunked && reply.cut.is_none() {
            to.write_all(b"0\r\n\r\n")?;
            to.flush()?;
        }
        Ok(reply.cut.is_none() && (reply.chunked || reply.length == Some(body.len())))
    }
}

/// Acts as a proxy for `CONNECT`: passes bytes on in both directions.
fn tunnel(
    address: &str,
    mut from: impl BufRead,
    mut to: impl Write,
    tcp: &TcpStream,
) -> io::Result<()> {
    // Nobody listens at the other address of `localhost`, which Windows notes after two seconds.
    let mut other = TcpStream::connect(address.replace("localhost", "127.0.0.1"))?;
    to.write_all(b"HTTP/1.1 200 Connected\r\n\r\n")?;
    let (mut back, mut client) = (other.try_clone()?, tcp.try_clone()?);
    thread::spawn(move || {
        let _ = io::copy(&mut back, &mut client);
        let _ = client.shutdown(Shutdown::Both);
    });
    io::copy(&mut from, &mut other)?;
    other.shutdown(Shutdown::Both)
}

/// An empty directory that goes away with the test.
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new() -> Dir {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!("{}-{}", std::process::id(), NEXT.fetch_add(1, SeqCst));
        let here = std::env::var_os("CARGO_TARGET_TMPDIR");
        let dir = here.map_or(env!("CARGO_TARGET_TMPDIR").into(), PathBuf::from);
        let dir = dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    pub fn read(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.0.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    /// The names in the directory, sorted.
    pub fn names(&self) -> Vec<String> {
        let entries = std::fs::read_dir(&self.0).unwrap();
        let mut names: Vec<_> = entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A session with short waits that writes into `dir`.
pub fn session(dir: &Dir, options: &[(&str, &str)]) -> Session {
    let mut all = vec![
        ("dir", dir.0.to_str().unwrap()),
        ("timeout", "2"),
        ("connect-timeout", "2"),
        ("incomplete-suffix", ".part"),
        ("all-proxy", ""),
        ("http-proxy", ""),
        ("https-proxy", ""),
    ];
    all.extend(options);
    Session::new(&all, Config::default()).unwrap()
}

/// Many connections to one server, for parts from 1 MB on.
pub const PARTS: [(&str, &str); 3] = [
    ("split", "8"),
    ("max-connection-per-server", "8"),
    ("min-split-size", "1M"),
];

/// Runs until nothing is left, a minute at most.
pub fn run(session: &mut Session) {
    let start = Instant::now();
    while session.run(RunMode::Once) {
        assert!(start.elapsed() < Duration::from_secs(60), "it does not end");
    }
}

/// Runs until `test` holds for the download.
pub fn run_until(session: &mut Session, id: DownloadId, test: impl Fn(&DownloadHandle) -> bool) {
    let start = Instant::now();
    while !test(&session.download_handle(id).unwrap()) {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "it takes too long"
        );
        assert!(
            session.run(RunMode::Once),
            "it ended: {:?}",
            session.download_handle(id)
        );
    }
}

/// Fetches one file and returns what became of it.
pub fn fetch(dir: &Dir, options: &[(&str, &str)], uris: &[&str]) -> DownloadHandle {
    let mut session = session(dir, options);
    let id = session.add_uri(uris, &[], None).unwrap();
    run(&mut session);
    let result = session.download_handle(id).unwrap();
    let code = result.error.as_ref().map_or(0, |e| e.code as i32);
    assert_eq!(session.finish(), code);
    result
}

/// Fetches one file that has to arrive as it is, with nothing left beside it.
pub fn fetch_right(dir: &Dir, options: &[(&str, &str)], uris: &[&str], body: &[u8]) {
    let result = fetch(dir, options, uris);
    assert_eq!(result.status, Status::Complete, "{:?}", result.error);
    assert_eq!(result.completed_length, body.len() as u64);
    let names = dir.names();
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(dir.read(&names[0]) == body, "the content differs");
}

pub fn code(result: &DownloadHandle) -> i32 {
    assert_eq!(result.status, Status::Error);
    result.error.as_ref().unwrap().code as i32
}

pub fn sha256(data: &[u8]) -> String {
    use sha2::Digest;
    let sum = sha2::Sha256::digest(data);
    let hex: String = sum.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha-256={hex}")
}
