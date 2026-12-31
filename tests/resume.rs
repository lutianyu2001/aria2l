// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! Stopping and going on later, and a full disk.

mod common;

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant};

use aria2l::{RunMode, Session, Status};
use common::*;

const MB: usize = 1 << 20;

/// A server that is slow until it is told otherwise.
fn slow_server(body: &Arc<Vec<u8>>) -> (Server, Arc<AtomicBool>) {
    let hurry = Arc::new(AtomicBool::new(false));
    let (fast, body) = (hurry.clone(), body.clone());
    let server = Server::new(move |r| {
        let speed = if fast.load(SeqCst) { 50 * MB } else { MB };
        Reply::good(r, &body).speed(speed)
    });
    (server, hurry)
}

/// Fetches about a quarter of 8 MB over several connections, then shuts down.
fn begin(dir: &Dir, url: &str) -> Session {
    let mut session = session(dir, &PARTS);
    let id = session.add_uri(&[url], &[], None).unwrap();
    run_until(&mut session, id, |d| d.completed_length > 2 * MB as u64);
    let start = Instant::now();
    session.shutdown(false);
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(session.download_handle(id).unwrap().status, Status::Removed);
    assert!(!session.run(RunMode::Default));
    assert!(session.add_uri(&[url], &[], None).is_err());
    session
}

#[test]
fn a_download_goes_on_after_a_shutdown() {
    let body = content(1, 8 * MB);
    let (server, hurry) = slow_server(&body);
    let dir = Dir::new();
    begin(&dir, &server.url("/a"));
    assert_eq!(dir.names(), ["a.aria2l", "a.part"]);
    hurry.store(true, SeqCst);
    let before = server.requests().len();
    fetch_right(&dir, &PARTS, &[&server.url("/a")], &body);
    let again: u64 = server.requests()[before..]
        .iter()
        .map(|r| r.range.unwrap())
        .map(|(from, to)| to.map_or(body.len() as u64, |to| to + 1) - from)
        .sum();
    assert!(again < 6 * MB as u64, "{again} bytes asked for again");
}

#[test]
fn progress_can_be_kept_elsewhere() {
    let body = content(2, 8 * MB);
    let (server, hurry) = slow_server(&body);
    let (dir, states) = (Dir::new(), Dir::new());
    let own = [&PARTS[..], &[("state-dir", states.0.to_str().unwrap())]].concat();
    let mut session = session(&dir, &own);
    let id = session.add_uri(&[&server.url("/a")], &[], None).unwrap();
    run_until(&mut session, id, |d| d.completed_length > MB as u64);
    assert!(session.remove_download(id, false));
    assert_eq!((dir.names().len(), states.names().len()), (1, 1));
    hurry.store(true, SeqCst);
    let before = server.requests()[..].len();
    fetch_right(&dir, &own, &[&server.url("/a")], &body);
    assert!(server.requests()[before].range.unwrap().0 > 0);
    assert!(states.names().is_empty());
}

#[test]
fn a_file_that_changed_meanwhile_starts_over() {
    let (old, new) = (content(3, 8 * MB), content(4, 8 * MB));
    for (mark, with_sum) in [
        ("\"two\"", false),
        ("\"two\"", true),
        ("", true),
        ("", false),
    ] {
        let (first, _) = slow_server(&old);
        let dir = Dir::new();
        begin(&dir, &first.url("/a"));
        let answer = new.clone();
        let second = Server::new(move |r| match mark {
            "" => Reply::good(r, &answer).without("ETag"),
            mark => Reply::good(r, &answer).header("ETag", mark),
        });
        // The same address, as far as the state can tell.
        let state = dir.0.join("a.aria2l");
        let text = std::fs::read_to_string(&state).unwrap();
        std::fs::write(&state, text.replace(&first.url("/a"), &second.url("/a"))).unwrap();
        let sum = sha256(&new);
        let options = [&PARTS[..], &[("checksum", &sum)]].concat();
        let options = if with_sum { &options[..] } else { &PARTS[..] };
        fetch_right(&dir, options, &[&second.url("/a")], &new);
    }
}

#[test]
fn old_data_needs_a_server_that_vouches_for_it() {
    let (old, new) = (content(5, 8 * MB), content(6, 8 * MB));
    let (first, _) = slow_server(&old);
    let dir = Dir::new();
    begin(&dir, &first.url("/a"));
    // Another server than the one noted, with another file of the same length.
    let second = Server::file(&new);
    fetch_right(&dir, &PARTS, &[&second.url("/a")], &new);
}

#[test]
fn a_damaged_state_starts_over() {
    let body = content(7, 8 * MB);
    let (server, hurry) = slow_server(&body);
    hurry.store(true, SeqCst);
    for damage in 0..3 {
        let dir = Dir::new();
        std::fs::write(dir.0.join("a.part"), vec![7; 4 * MB]).unwrap();
        let url = server.url("/a");
        let head = format!("aria2l\t1\nlength\t{}\nsource\t{url}\t\"one\"\n", 8 * MB);
        let text = match damage {
            // It claims more than the file holds.
            0 => format!("{head}part\t0\t{}\nend\n", 5 * MB),
            1 => format!("{head}part\t0\t{MB}\n"),
            _ => "nonsense".to_owned(),
        };
        std::fs::write(dir.0.join("a.aria2l"), text).unwrap();
        fetch_right(&dir, &PARTS, &[&url], &body);
    }
}

#[test]
fn a_pause_keeps_what_is_there() {
    let body = content(8, 8 * MB);
    let (server, hurry) = slow_server(&body);
    let dir = Dir::new();
    let mut session = session(&dir, &PARTS);
    let id = session.add_uri(&[&server.url("/a")], &[], None).unwrap();
    for force in [true, false] {
        let had = session.download_handle(id).unwrap().completed_length;
        run_until(&mut session, id, |d| d.completed_length > had + MB as u64);
        assert!(session.pause_download(id, force));
        let paused = session.download_handle(id).unwrap();
        assert_eq!((paused.status, paused.connections), (Status::Paused, 0));
        assert!(paused.completed_length > had + MB as u64);
        assert!(session.unpause_download(id));
    }
    hurry.store(true, SeqCst);
    run(&mut session);
    assert_eq!(session.finish(), 0);
    assert!(dir.read("a") == *body);
}

#[test]
fn a_file_in_use_is_left_alone() {
    let body = content(9, 8 * MB);
    let (server, _) = slow_server(&body);
    let dir = Dir::new();
    let mut first = session(&dir, &PARTS);
    let id = first.add_uri(&[&server.url("/a")], &[], None).unwrap();
    run_until(&mut first, id, |d| d.completed_length > 0);
    assert_eq!(code(&fetch(&dir, &PARTS, &[&server.url("/a")])), 13);
    first.shutdown(true);
}

/// The other half of the tests below: a program that downloads into the directory given.
#[test]
fn child() {
    let Ok(dir) = std::env::var("ARIA2L_TEST_DIR") else {
        return;
    };
    let urls = std::env::var("ARIA2L_TEST_URLS").unwrap();
    let dir = std::mem::ManuallyDrop::new(Dir(dir.into()));
    let mut session = session(&dir, &PARTS);
    let ids: Vec<_> = urls
        .split(' ')
        .map(|url| session.add_uri(&[url], &[], None).unwrap())
        .collect();
    let start = Instant::now();
    run(&mut session);
    for id in ids {
        let result = session.download_handle(id).unwrap();
        println!(
            "result {:?} {:?}",
            result.status,
            result.error.map(|e| e.code as i32)
        );
    }
    println!("took {}", start.elapsed().as_secs());
    println!("finish {}", session.finish());
}

fn child_command(program: &[&str], dir: &std::path::Path, urls: &[String]) -> Command {
    let own = std::env::current_exe().unwrap();
    let mut words: Vec<&std::ffi::OsStr> = program.iter().map(|w| w.as_ref()).collect();
    words.push(own.as_os_str());
    let mut command = Command::new(words[0]);
    command
        .args(&words[1..])
        .args(["--exact", "child", "--nocapture"])
        .env("ARIA2L_TEST_DIR", dir)
        .env("ARIA2L_TEST_URLS", urls.join(" "))
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    command
}

#[test]
fn a_download_goes_on_after_a_kill() {
    let body = content(10, 60 * MB);
    let (server, hurry) = slow_server(&body);
    let dir = Dir::new();
    let url = server.url("/a");
    let state = dir.0.join("a.aria2l");
    let mut last = String::new();
    // Killed twice, the second time as it goes on.
    for _ in 0..2 {
        let mut child = child_command(&[], &dir.0, std::slice::from_ref(&url))
            .spawn()
            .unwrap();
        let start = Instant::now();
        loop {
            let text = std::fs::read_to_string(&state).unwrap_or_default();
            if text != last && !text.is_empty() {
                last = text;
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "no progress is written"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        child.kill().unwrap();
        child.wait().unwrap();
    }
    let noted: u64 = last
        .lines()
        .filter_map(|l| l.strip_prefix("part\t"))
        .map(|l| l.split_once('\t').unwrap())
        .map(|(a, b)| b.parse::<u64>().unwrap() - a.parse::<u64>().unwrap())
        .sum();
    assert!(noted > 10 * MB as u64, "{noted}");
    hurry.store(true, SeqCst);
    let before = server.requests().len();
    fetch_right(&dir, &PARTS, &[&url], &body);
    let first = server.requests()[before].range.unwrap().0;
    assert!(first > 0, "it goes on, and does not start over");
}

#[test]
#[cfg(target_os = "linux")]
fn a_full_disk_ends_every_download_on_it_at_once() {
    let mount = "mount -t tmpfs -o size=3M tmpfs /mnt && exec \"$0\" \"$@\"";
    let namespace = ["unshare", "-Urm", "sh", "-c"];
    let mut probe = Command::new(namespace[0]);
    probe
        .args(&namespace[1..])
        .args([mount, "true"])
        .stdin(Stdio::null());
    if !probe.output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipped: no file system can be mounted here");
        return;
    }
    let body = content(11, 8 * MB);
    let answer = body.clone();
    let server = Server::new(move |r| Reply::good(r, &answer).speed(4 * MB));
    // The last one waits for its turn when the disk is full.
    let urls: Vec<String> = (0..7).map(|n| server.url(&format!("/{n}"))).collect();
    let words = [&namespace[..], &[mount]].concat();
    let output = child_command(&words, "/mnt".as_ref(), &urls)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(text.matches("result Error Some(9)").count(), 7, "{text}");
    assert!(text.contains("finish 9"), "{text}");
    assert!(text.contains("took 0") || text.contains("took 1"), "{text}");
}

#[test]
#[cfg(windows)]
fn a_full_disk_ends_every_download_on_it_at_once() {
    const HUGE: u64 = 8 << 40;
    let dir = Dir::new();
    let probe = std::fs::File::create(dir.0.join("probe")).unwrap();
    if probe.set_len(HUGE).is_ok() {
        eprintln!("skipped: the disk takes a file of 8 TiB");
        return;
    }
    let body = content(12, 1000);
    let server = Server::new(move |r| match r.path.as_str() {
        "/huge" => Reply {
            status: 206,
            length: Some(HUGE as usize),
            ..Reply::whole(&body)
        }
        .header("Content-Range", &format!("bytes 0-{}/{HUGE}", HUGE - 1)),
        _ => Reply::good(r, &body),
    });
    let mut session = session(&dir, &[("max-concurrent-downloads", "1")]);
    // The last one is for a disk that is not there: the full one does not end it.
    let ids = [("/huge", "."), ("/a", "."), ("/b", "other")].map(|(path, sub)| {
        let to = match sub {
            "other" => "B:\\not there".into(),
            sub => dir.0.join(sub),
        };
        let own = [("dir", to.to_str().unwrap())];
        session.add_uri(&[&server.url(path)], &own, None).unwrap()
    });
    run(&mut session);
    let codes = ids.map(|id| code(&session.download_handle(id).unwrap()));
    assert_eq!(codes, [9, 9, 1]);
}
