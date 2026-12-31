// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! The file a download is written to, and the small file that remembers how far it is.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256, Sha512};

use crate::error::{Code, Error};
use crate::options::{Checksum, Options};
use crate::parts::Span;

const STATE_SUFFIX: &str = ".aria2l";
const STATE_HEAD: &str = "aria2l\t1";
/// How many other names are tried for a file whose name is taken.
const MOST_NAMES: u32 = 9999;
/// How long another program may keep a file from being renamed or removed on Windows.
const PATIENCE: Duration = Duration::from_secs(1);

/// What the state file holds.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct State {
    pub length: u64,
    /// Every URI, with what its server gave to identify the file.
    pub sources: Vec<(String, Option<String>)>,
    pub parts: Vec<Span>,
}

impl State {
    fn write(&self) -> String {
        let mut text = format!("{STATE_HEAD}\nlength\t{}\n", self.length);
        for (uri, mark) in &self.sources {
            text += &format!("source\t{uri}\t{}\n", mark.as_deref().unwrap_or(""));
        }
        for part in &self.parts {
            text += &format!("part\t{}\t{}\n", part.start, part.end);
        }
        // Whoever reads a file without this line reads one that was not written to its end.
        text + "end\n"
    }

    fn read(text: &str) -> Option<State> {
        let mut state = State::default();
        let mut lines = text.strip_suffix("end\n")?.lines();
        if lines.next()? != STATE_HEAD {
            return None;
        }
        for line in lines {
            let mut fields = line.split('\t');
            match fields.next()? {
                "length" => state.length = fields.next()?.parse().ok()?,
                "source" => {
                    let uri = fields.next()?.to_owned();
                    let mark = fields.next().filter(|m| !m.is_empty());
                    state.sources.push((uri, mark.map(str::to_owned)));
                }
                "part" => {
                    let part = fields.next()?.parse().ok()?..fields.next()?.parse().ok()?;
                    if part.start >= part.end || part.end > state.length {
                        return None;
                    }
                    state.parts.push(part);
                }
                _ => return None,
            }
        }
        Some(state)
    }
}

/// The names a download uses, and what it can go on with.
#[derive(Debug, Clone)]
pub struct Target {
    pub path: PathBuf,
    part: PathBuf,
    state: PathBuf,
    pub overwrite: bool,
    pub resume: Resume,
}

#[derive(Debug, Clone)]
pub enum Resume {
    Fresh,
    /// The state file fits the unfinished file.
    State(State),
    /// Some other program wrote this many bytes.
    Begun(u64),
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    name.into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn state_path(path: &Path, options: &Options) -> PathBuf {
    let Some(dir) = &options.state_dir else {
        return with_suffix(path, STATE_SUFFIX);
    };
    // Files of the same name in different directories share the state directory.
    let full = std::path::absolute(path).unwrap_or_else(|_| path.into());
    let hash = hex(&Sha256::digest(full.as_os_str().as_encoded_bytes())[..8]);
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!("-{hash}{STATE_SUFFIX}"));
    dir.join(name)
}

/// The last segment of the path in `uri`, decoded, as a file name that stays in its directory.
pub fn name_from_uri(uri: &str) -> String {
    let rest = uri.split_once("://").map_or(uri, |(_, rest)| rest);
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let segment = rest.split_once('/').map_or("", |(_, path)| path);
    let segment = segment.rsplit('/').next().unwrap_or("").as_bytes();
    let mut bytes = Vec::with_capacity(segment.len());
    let mut i = 0;
    while i < segment.len() {
        let code = segment
            .get(i + 1..i + 3)
            .filter(|c| segment[i] == b'%' && c.iter().all(u8::is_ascii_hexdigit))
            .and_then(|c| u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok());
        bytes.push(code.unwrap_or(segment[i]));
        i += if code.is_some() { 3 } else { 1 };
    }
    let name = String::from_utf8_lossy(&bytes).replace(['/', '\\'], "_");
    let name = name.replace(|c: char| c.is_control(), "_");
    match name.as_str() {
        "" | "." | ".." => "index.html".into(),
        _ if cfg!(windows) => windows_name(&name),
        _ => name,
    }
}

/// `name` as Windows can keep it. There `c:x` is a file on the disk `c:`, any other colon leads
/// into a hidden stream of another file, a dot or a space at the end is dropped, and some names
/// are devices, whatever follows their first dot.
fn windows_name(name: &str) -> String {
    let kept = name.trim_end_matches(['.', ' ']);
    let mut new = kept.replace(['<', '>', ':', '"', '|', '?', '*'], "_");
    new.extend(name[kept.len()..].chars().map(|_| '_'));
    let first = new.split('.').next().unwrap_or("").trim_end();
    let first = first.to_ascii_uppercase();
    let number = first.strip_prefix("COM").or(first.strip_prefix("LPT"));
    let numbers = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "¹", "²", "³"];
    let devices = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
    if devices.contains(&first.as_str()) || number.is_some_and(|n| numbers.contains(&n)) {
        new.insert(0, '_');
    }
    new
}

/// Whether the system gives a file at `path` the name that stands there.
pub fn can_be_named(path: &Path) -> bool {
    let kept = |part| match part {
        Component::Normal(name) => name.to_str().is_none_or(|n| windows_name(n) == n),
        // `a:b` is a file on the disk `a:`, in whatever directory is the current one there.
        Component::Prefix(_) => path.has_root(),
        _ => true,
    };
    !cfg!(windows) || path.components().all(kept)
}

/// Whether both name one file, as far as the names tell.
pub fn same_path(a: &Path, b: &Path) -> bool {
    let lower = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
    a == b || (cfg!(windows) && lower(a) == lower(b))
}

impl Target {
    /// Chooses the name. `in_use` tells whether another download of this session has it.
    pub fn choose(
        options: &Options,
        uri: &str,
        in_use: impl Fn(&Path) -> bool,
    ) -> Result<Target, Error> {
        let name = options
            .out
            .clone()
            .unwrap_or_else(|| name_from_uri(uri).into());
        let wanted = options.dir.join(name);
        for n in 0..=MOST_NAMES {
            let path = match n {
                0 => wanted.clone(),
                _ => with_suffix(&wanted, &format!(".{n}")),
            };
            if !in_use(&path)
                && let Some(target) = Target::at(path, options)
            {
                return Ok(target);
            }
            if !options.auto_rename {
                break;
            }
        }
        let message = format!("{} is there already", wanted.display());
        Err(Error::new(Code::FileExists, message))
    }

    /// `None` when the name is taken by something that is not to be replaced.
    fn at(path: PathBuf, options: &Options) -> Option<Target> {
        let suffix = &options.incomplete_suffix;
        let part = with_suffix(&path, suffix);
        let state = state_path(&path, options);
        let size = fs::metadata(&part).ok().map(|m| m.len());
        // A state file with an unfinished file beside it shows that the file is ours.
        let ours = size.is_some() && state.exists();
        let fits = |s: &State| {
            size.is_some_and(|size| s.parts.last().is_none_or(|p| p.end <= size))
                && options.expected_length.is_none_or(|l| l == s.length)
        };
        let saved = patiently(|| fs::read_to_string(&state))
            .ok()
            .and_then(|text| State::read(&text))
            .filter(fits);
        if !options.allow_overwrite && path.exists() && !suffix.is_empty() {
            return None;
        }
        let resume = match (saved, size) {
            (Some(saved), _) => Resume::State(saved),
            (None, Some(size)) if options.go_on && !ours => Resume::Begun(size),
            (None, Some(_)) if suffix.is_empty() && !ours && !options.allow_overwrite => {
                return None;
            }
            _ => Resume::Fresh,
        };
        Some(Target {
            path,
            part,
            state,
            overwrite: options.allow_overwrite,
            resume,
        })
    }
}

#[derive(Debug)]
pub struct Store {
    file: File,
    /// Held while data is written. File systems let one write at a file at a time, and threads
    /// that wait for that in the kernel keep their processors busy; here they sleep.
    writing: Mutex<()>,
    target: Target,
    /// How many snapshots were taken.
    taken: AtomicU64,
    saving: Mutex<Saving>,
}

#[derive(Debug, Default)]
struct Saving {
    /// The file is finished or given up: no state is written after that.
    closed: bool,
    /// Snapshots with a lower number are void.
    oldest: u64,
}

/// A state to save, with its place in the order in which states were taken. Saves run on
/// threads of their own, so one can come late: after a newer one, or after `restart`, when the
/// parts it claims are gone.
#[derive(Debug, Clone)]
pub struct Snapshot {
    number: u64,
    state: State,
}

#[derive(Debug, PartialEq)]
pub enum Finish {
    Done,
    WrongChecksum,
    /// The download was stopped meanwhile.
    Stopped,
}

#[cfg(unix)]
fn write_at(file: &File, data: &[u8], at: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, data, at)
}

#[cfg(unix)]
fn read_at(file: &File, data: &mut [u8], at: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, data, at)
}

#[cfg(windows)]
fn write_at(file: &File, mut data: &[u8], mut at: u64) -> io::Result<()> {
    // Each write names its place, so those of several threads do not get in each other's way.
    while !data.is_empty() {
        match std::os::windows::fs::FileExt::seek_write(file, data, at) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                data = &data[n..];
                at += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn read_at(file: &File, data: &mut [u8], at: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, data, at)
}

/// Repeats what Windows refuses while another program has the file open: a virus scanner or an
/// indexer opens a file right after it was written, and lets go of it soon.
fn patiently<T>(mut work: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let until = Instant::now() + PATIENCE;
    loop {
        match work() {
            // Access denied, or in use by another program.
            Err(e)
                if cfg!(windows)
                    && matches!(e.raw_os_error(), Some(5 | 32))
                    && Instant::now() < until =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

/// Creates a file that only its owner can read, since addresses can hold passwords. On Windows
/// it is open to whoever the directory is open to.
fn create_private(path: &Path) -> io::Result<File> {
    // One that a killed run left would keep the permissions it has.
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

impl Store {
    pub fn open(target: Target) -> Result<Store, Error> {
        let what = target.part.display().to_string();
        let error = |e| Error::file(&what, &e);
        if let Some(dir) = target.part.parent() {
            fs::create_dir_all(dir).map_err(error)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&target.part)
            .map_err(error)?;
        // Two programs that write one file would each take the other's parts for their own.
        if let Err(TryLockError::WouldBlock) = file.try_lock() {
            let message = format!("{what} is being written by another program");
            return Err(Error::new(Code::FileExists, message));
        }
        let store = Store {
            file,
            writing: Mutex::default(),
            target,
            taken: AtomicU64::new(0),
            saving: Mutex::default(),
        };
        if matches!(store.target.resume, Resume::Fresh) {
            store.restart()?;
        }
        Ok(store)
    }

    fn error(&self, e: &io::Error) -> Error {
        Error::file(&self.target.part.display().to_string(), e)
    }

    pub fn write(&self, data: &[u8], at: u64) -> Result<(), Error> {
        let _turn = self.writing.lock().unwrap();
        write_at(&self.file, data, at).map_err(|e| self.error(&e))
    }

    /// Empties the file and forgets its state, which would claim parts that are gone.
    pub fn restart(&self) -> Result<(), Error> {
        let mut saving = self.saving.lock().unwrap();
        saving.oldest = self.taken.load(Relaxed);
        self.forget()?;
        self.file.set_len(0).map_err(|e| self.error(&e))
    }

    pub fn set_length(&self, length: u64) -> Result<(), Error> {
        self.file.set_len(length).map_err(|e| self.error(&e))
    }

    fn forget(&self) -> Result<(), Error> {
        match patiently(|| fs::remove_file(&self.target.state)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(self.error(&e)),
            _ => Ok(()),
        }
    }

    /// To be called when the state is taken, by the thread that also calls `restart`.
    pub fn snapshot(&self, state: State) -> Snapshot {
        let number = self.taken.fetch_add(1, Relaxed);
        Snapshot { number, state }
    }

    /// Writes the state, after the data it speaks of, unless it is void by now.
    pub fn save(&self, snapshot: &Snapshot) -> Result<(), Error> {
        let mut saving = self.saving.lock().unwrap();
        if saving.closed || snapshot.number < saving.oldest {
            return Ok(());
        }
        let path = &self.target.state;
        let new = with_suffix(path, ".new");
        self.file
            .sync_data()
            .and_then(|()| match path.parent() {
                Some(dir) => fs::create_dir_all(dir),
                None => Ok(()),
            })
            .and_then(|()| {
                let mut file = patiently(|| create_private(&new))?;
                io::Write::write_all(&mut file, snapshot.state.write().as_bytes())?;
                file.sync_data()?;
                patiently(|| fs::rename(&new, path))
            })
            .map_err(|e| {
                let _ = fs::remove_file(&new);
                self.error(&e)
            })?;
        saving.oldest = snapshot.number;
        Ok(())
    }

    fn hash<D: Digest>(&self) -> io::Result<Vec<u8>> {
        let mut hash = D::new();
        let mut data = vec![0; 1 << 20];
        let mut at = 0;
        loop {
            match read_at(&self.file, &mut data, at) {
                Ok(0) => return Ok(hash.finalize().to_vec()),
                Ok(n) => {
                    hash.update(&data[..n]);
                    at += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Checks the whole file and gives it its name.
    pub fn finish(&self, checksum: Option<&Checksum>) -> Result<Finish, Error> {
        let right = match checksum {
            None => Ok(true),
            Some(Checksum::Sha256(sum)) => self.hash::<Sha256>().map(|h| h == *sum),
            Some(Checksum::Sha512(sum)) => self.hash::<Sha512>().map(|h| h == *sum),
        };
        if !right.map_err(|e| self.error(&e))? {
            return Ok(Finish::WrongChecksum);
        }
        let mut saving = self.saving.lock().unwrap();
        if saving.closed {
            return Ok(Finish::Stopped);
        }
        self.file.sync_data().map_err(|e| self.error(&e))?;
        let Target { path, part, .. } = &self.target;
        if path != part {
            if !self.target.overwrite && path.exists() {
                let message = format!("{} is there already", path.display());
                return Err(Error::new(Code::FileExists, message));
            }
            patiently(|| fs::rename(part, path)).map_err(|e| self.error(&e))?;
        }
        saving.closed = true;
        self.forget()?;
        let _ = self.file.unlock();
        Ok(Finish::Done)
    }

    /// Lets go of the file. Returns whether it was finished before.
    pub fn close(&self) -> bool {
        let finished = std::mem::replace(&mut self.saving.lock().unwrap().closed, true);
        // Threads that wait for a silent server may hold the file open for a while yet.
        let _ = self.file.unlock();
        finished
    }

    pub fn remove(&self) {
        self.close();
        let _ = self.forget();
        let _ = patiently(|| fs::remove_file(&self.target.part));
    }
}

/// Tells file systems apart, also for a file that is not there yet.
pub fn file_system(path: &Path) -> u64 {
    let full = std::path::absolute(path).unwrap_or_else(|_| path.into());
    #[cfg(unix)]
    {
        let there = full.ancestors().find_map(|dir| fs::metadata(dir).ok());
        there.map_or(0, |m| std::os::unix::fs::MetadataExt::dev(&m))
    }
    #[cfg(windows)]
    {
        use std::hash::{DefaultHasher, Hash, Hasher};
        use std::path::Prefix::{Disk, UNC, VerbatimDisk, VerbatimUNC};
        // The path that links to other disks lead to. A disk without a letter, mounted in a
        // folder, passes for the one that folder is on.
        let there = full.ancestors().find_map(|dir| fs::canonicalize(dir).ok());
        let there = there.unwrap_or(full);
        let mut hash = DefaultHasher::new();
        if let Some(Component::Prefix(prefix)) = there.components().next() {
            match prefix.kind() {
                Disk(letter) | VerbatimDisk(letter) => {
                    letter.to_ascii_uppercase().hash(&mut hash);
                }
                UNC(server, share) | VerbatimUNC(server, share) => {
                    server.to_ascii_lowercase().hash(&mut hash);
                    share.to_ascii_lowercase().hash(&mut hash);
                }
                other => other.hash(&mut hash),
            }
        }
        hash.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stay_in_their_directory() {
        for (uri, name) in [
            (
                "http://h/a/gtk%2B-1%3A2.3.tar.gz?x=/y#z",
                match cfg!(windows) {
                    true => "gtk+-1_2.3.tar.gz",
                    false => "gtk+-1:2.3.tar.gz",
                },
            ),
            ("http://h/a+b", "a+b"),
            ("http://h/100%", "100%"),
            ("http://h/%zz%C3%A9", "%zzé"),
            ("http://h", "index.html"),
            ("http://h/a/", "index.html"),
            ("http://h/%2e%2e", "index.html"),
            ("http://h/%2e%2e%2Fpasswd", ".._passwd"),
        ] {
            assert_eq!(name_from_uri(uri), name, "{uri}");
        }
    }

    #[test]
    fn names_are_changed_to_what_windows_keeps() {
        for (name, kept) in [
            ("a:b<c>d\"e|f?g*h", "a_b_c_d_e_f_g_h"),
            ("c:x", "c_x"),
            ("a.", "a_"),
            ("a. .", "a___"),
            ("...", "___"),
            ("nul", "_nul"),
            ("Con.tar.gz", "_Con.tar.gz"),
            ("aux .txt", "_aux .txt"),
            ("COM1", "_COM1"),
            ("lpt².x", "_lpt².x"),
            ("CONIN$", "_CONIN$"),
        ] {
            assert_eq!(windows_name(name), kept);
            assert_eq!(windows_name(kept), kept);
        }
        for name in ["a b.c", ".a", "null", "COM", "COM0", "COM10", "x.nul", "é"] {
            assert_eq!(windows_name(name), name);
        }
    }

    #[test]
    #[cfg(windows)]
    fn disks_and_paths_are_told_apart() {
        let disk = |path: &str| file_system(path.as_ref());
        for same in ["c:/not/there", r"\\?\C:\", r"C:\Windows"] {
            assert_eq!(disk(r"C:\"), disk(same), "{same}");
        }
        assert_ne!(disk(r"C:\"), disk(r"B:\not there"));
        let same = |a: &str, b: &str| same_path(a.as_ref(), b.as_ref());
        assert!(same(r"C:\x\É", "c:/X/é"));
        assert!(!same(r"C:\x\a", r"C:\x\b"));
    }

    #[test]
    fn a_state_is_read_back_or_refused() {
        let state = State {
            length: 100,
            sources: vec![
                ("http://a/x".into(), Some("\"tag one\"".into())),
                ("http://b/x".into(), None),
            ],
            parts: vec![0..10, 50..100],
        };
        let text = state.write();
        assert_eq!(State::read(&text), Some(state));
        for i in 0..text.len() {
            assert_eq!(State::read(&text[..i]), None, "cut at {i}");
        }
        assert_eq!(State::read(&text.replace("part\t50", "part\t500")), None);
    }

    /// A new file of 100 bytes, in a directory of its own.
    fn store(name: &str) -> (Options, Store) {
        let root = std::env::var_os("CARGO_MANIFEST_DIR");
        let root = root.map_or(env!("CARGO_MANIFEST_DIR").into(), PathBuf::from);
        let own = format!("target/tmp/store-{}-{name}", std::process::id());
        let options = Options {
            dir: root.join(own),
            ..Options::default()
        };
        let target = Target::choose(&options, "http://h/a", |_| false).unwrap();
        let store = Store::open(target).unwrap();
        store.set_length(100).unwrap();
        (options, store)
    }

    fn received(part: Span) -> State {
        State {
            length: 100,
            sources: vec![],
            parts: vec![part],
        }
    }

    /// What the next run would go on with.
    fn found(options: &Options) -> Option<State> {
        match Target::choose(options, "http://h/a", |_| false)
            .ok()?
            .resume
        {
            Resume::State(state) => Some(state),
            _ => None,
        }
    }

    #[test]
    fn a_state_from_before_a_restart_is_not_saved() {
        let (options, store) = store("restart");
        let old = store.snapshot(received(0..60));
        store.restart().unwrap();
        store.set_length(100).unwrap();
        store.save(&old).unwrap();
        let late = found(&options);
        store.save(&store.snapshot(received(0..5))).unwrap();
        let next = found(&options);
        drop(store);
        fs::remove_dir_all(options.dir).unwrap();
        assert_eq!((late, next), (None, Some(received(0..5))));
    }

    #[test]
    fn an_older_state_does_not_replace_a_newer_one() {
        let (options, store) = store("order");
        let old = store.snapshot(received(0..10));
        let new = store.snapshot(received(0..60));
        // A killed run can leave this one behind.
        fs::write(with_suffix(&store.target.state, ".new"), "").unwrap();
        store.save(&new).unwrap();
        store.save(&old).unwrap();
        let last = found(&options);
        #[cfg(unix)]
        {
            let mode = fs::metadata(&store.target.state).unwrap().permissions();
            let mode = std::os::unix::fs::PermissionsExt::mode(&mode);
            assert_eq!(mode & 0o777, 0o600);
        }
        drop(store);
        fs::remove_dir_all(options.dir).unwrap();
        assert_eq!(last, Some(received(0..60)));
    }

    /// As a virus scanner does: it opens the file for a moment and lets nobody replace it.
    #[test]
    #[cfg(windows)]
    fn a_state_that_another_program_reads_is_replaced_soon() {
        use std::os::windows::fs::OpenOptionsExt;
        let (options, store) = store("scanned");
        store.save(&store.snapshot(received(0..10))).unwrap();
        let scanned = [&store.target.state, &store.target.part].map(|path| {
            let mut options = OpenOptions::new();
            // It shares reading and writing, but not removing.
            options.read(true).share_mode(3).open(path).unwrap()
        });
        let scanner = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(scanned);
        });
        store.save(&store.snapshot(received(0..60))).unwrap();
        let last = found(&options);
        scanner.join().unwrap();
        drop(store);
        fs::remove_dir_all(options.dir).unwrap();
        assert_eq!(last, Some(received(0..60)));
    }
}
