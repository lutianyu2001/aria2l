// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! Parts, servers that misbehave, several servers, and files.

mod common;

use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aria2l::{Code, Config, DownloadId, Event, RunMode, Session, Status};
use common::*;

const MB: usize = 1 << 20;

// ---- Parts ----

#[test]
fn a_file_in_parts_is_put_together_right() {
    let body = content(1, 20 * MB + 12345);
    let answer = body.clone();
    let server = Server::new(move |r| Reply::good(r, &answer).speed(20 * MB));
    let dir = Dir::new();
    fetch_right(&dir, &PARTS, &[&server.url("/a.bin")], &body);
    assert_eq!(dir.names(), ["a.bin"]);
    let requests = server.requests();
    assert!(requests.len() >= 8, "{} requests", requests.len());
    assert!(requests.iter().map(|r| r.open).max().unwrap() >= 8);
    assert!(requests[0].range == Some((0, None)));
    // What the server had sent to connections that were cut is lost, but not more.
    assert!(server.sent() < body.len() * 3 / 2, "{}", server.sent());
}

#[test]
fn a_server_without_parts_gives_the_file_over_one_connection() {
    let body = content(2, 5 * MB);
    let answer = body.clone();
    let server = Server::new(move |_| Reply::whole(&answer).speed(20 * MB));
    fetch_right(&Dir::new(), &PARTS, &[&server.url("/a")], &body);
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn a_server_that_says_it_gives_parts_is_tried() {
    let body = content(43, 6 * MB);
    for honest in [true, false] {
        let answer = body.clone();
        let server = Server::new(move |r| {
            match r.range {
                Some((from, _)) if from > 0 && honest => Reply::good(r, &answer),
                _ => Reply::whole(&answer).header("Accept-Ranges", "bytes"),
            }
            .speed(8 * MB)
        });
        fetch_right(&Dir::new(), &PARTS, &[&server.url("/a")], &body);
        let requests = server.requests();
        assert!(requests.len() > 2, "{} requests", requests.len());
        assert_eq!(
            requests.iter().filter(|r| r.range.unwrap().0 == 0).count(),
            1
        );
    }
}

#[test]
fn a_server_without_parts_starts_over_after_a_cut() {
    let body = content(3, 3 * MB);
    let answer = body.clone();
    let server = Server::new(move |r| {
        let reply = Reply::whole(&answer);
        if r.n == 0 { reply.cut(MB) } else { reply }
    });
    fetch_right(&Dir::new(), &PARTS, &[&server.url("/a")], &body);
}

#[test]
fn empty_and_tiny_files() {
    for length in [0, 1, 2] {
        let body = content(4, length);
        let server = Server::file(&body);
        fetch_right(&Dir::new(), &PARTS, &[&server.url("/a")], &body);
    }
}

#[test]
fn a_length_that_is_not_announced() {
    let body = content(5, MB);
    let answer = body.clone();
    let server = Server::new(move |_| Reply {
        chunked: true,
        ..Reply::whole(&answer)
    });
    let url = server.url("/a");
    fetch_right(&Dir::new(), &PARTS, &[&url], &body);
    let right = [("expected-length", "1048576")];
    fetch_right(&Dir::new(), &right, &[&url], &body);
    for wrong in ["1048575", "1048577", "1000"] {
        let options = [("expected-length", wrong), ("max-tries", "2")];
        assert_ne!(code(&fetch(&Dir::new(), &options, &[&url])), 0);
    }
}

#[test]
fn an_answer_whose_end_cannot_be_told_needs_a_proof() {
    let body = content(6, MB);
    let answer = body.clone();
    let server = Server::new(move |r| {
        let reply = Reply {
            length: None,
            ..Reply::whole(&answer)
        };
        if r.n == 1 { reply.cut(1000) } else { reply }
    });
    let url = server.url("/a");
    assert_eq!(code(&fetch(&Dir::new(), &[], &[&url])), 22);
    // The second request is cut, which the length shows.
    let options = [("expected-length", "1048576")];
    fetch_right(&Dir::new(), &options, &[&url], &body);
    let sum = sha256(&body);
    fetch_right(&Dir::new(), &[("checksum", &sum)], &[&url], &body);
}

// ---- Servers that misbehave ----

#[test]
fn a_missing_file_is_told_at_once() {
    for status in [404, 410] {
        let server = Server::new(move |_| Reply::status(status));
        let dir = Dir::new();
        assert_eq!(code(&fetch(&dir, &[], &[&server.url("/a")])), 3);
        assert_eq!(server.requests().len(), 1);
        assert!(dir.names().is_empty());
        let options = [("max-file-not-found", "2")];
        assert_eq!(code(&fetch(&dir, &options, &[&server.url("/a")])), 3);
        assert_eq!(server.requests().len(), 3);
    }
}

#[test]
fn a_server_that_never_answers_well_is_given_up() {
    let server = Server::new(|_| Reply::status(500));
    let result = fetch(&Dir::new(), &[("max-tries", "3")], &[&server.url("/a")]);
    assert_eq!(code(&result), 22);
    assert_eq!(server.requests().len(), 3);
}

#[test]
fn a_refusal_is_waited_out() {
    for (status, wait) in [(429, Some("1")), (503, Some("1")), (429, None), (503, None)] {
        let body = content(7, 1000);
        let answer = body.clone();
        let server = Server::new(move |r| match (r.n, wait) {
            (0, Some(wait)) => Reply::status(status).header("Retry-After", wait),
            (0, None) => Reply::status(status),
            _ => Reply::good(r, &answer),
        });
        let start = Instant::now();
        fetch_right(&Dir::new(), &[], &[&server.url("/a")], &body);
        let took = start.elapsed();
        assert!(
            took >= Duration::from_secs(1),
            "{status} {wait:?}: {took:?}"
        );
        assert_eq!(server.requests().len(), 2);
    }
}

#[test]
fn a_server_that_takes_few_connections_gets_no_more() {
    let body = content(8, 12 * MB);
    let answer = body.clone();
    let server = Server::new(move |r| match r.open {
        ..=3 => Reply::good(r, &answer).speed(3 * MB),
        _ => Reply::status(429).header("Retry-After", "1"),
    });
    fetch_right(&Dir::new(), &PARTS, &[&server.url("/a")], &body);
    let refused = server.requests().iter().filter(|r| r.open > 3).count();
    assert!((1..=8).contains(&refused), "{refused} refusals");
}

#[test]
fn a_connection_cut_in_the_middle_goes_on_where_it_was() {
    let body = content(9, 3 * MB);
    let answer = body.clone();
    let server = Server::new(move |r| {
        let reply = Reply::good(r, &answer);
        if r.n < 3 { reply.cut(MB / 2) } else { reply }
    });
    fetch_right(&Dir::new(), &[], &[&server.url("/a")], &body);
    let starts: Vec<u64> = server
        .requests()
        .iter()
        .map(|r| r.range.unwrap().0)
        .collect();
    let half = MB as u64 / 2;
    assert_eq!(starts, [0, half, 2 * half, 3 * half]);
    assert_eq!(server.sent(), body.len(), "nothing is asked for twice");
}

#[test]
fn a_server_that_goes_silent_is_asked_again() {
    let body = content(10, 2 * MB);
    let answer = body.clone();
    let server = Server::new(move |r| {
        let reply = Reply::good(r, &answer);
        if r.n == 0 { reply.silence(MB) } else { reply }
    });
    let start = Instant::now();
    fetch_right(&Dir::new(), &[], &[&server.url("/a")], &body);
    let took = start.elapsed();
    assert!(
        took >= Duration::from_secs(2) && took < Duration::from_secs(5),
        "{took:?}"
    );
    let silent = Server::new(|_| Reply::status(200).wait(30_000));
    let result = fetch(&Dir::new(), &[("max-tries", "1")], &[&silent.url("/a")]);
    assert_eq!(code(&result), 2);
}

#[test]
fn the_part_of_a_silent_connection_is_taken_over() {
    let body = content(11, 16 * MB);
    let answer = body.clone();
    let server = Server::new(move |r| {
        let reply = Reply::good(r, &answer).speed(8 * MB);
        if r.n == 2 { reply.silence(1000) } else { reply }
    });
    let options = [&PARTS[..], &[("timeout", "50")]].concat();
    let start = Instant::now();
    fetch_right(&Dir::new(), &options, &[&server.url("/a")], &body);
    assert!(
        start.elapsed() < Duration::from_secs(8),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn a_slow_connection_does_not_hold_the_others_up() {
    let body = content(12, 16 * MB);
    let answer = body.clone();
    let server = Server::new(move |r| {
        let speed = if r.n == 1 { 20_000 } else { 4 * MB };
        Reply::good(r, &answer).speed(speed)
    });
    let start = Instant::now();
    fetch_right(&Dir::new(), &PARTS, &[&server.url("/a")], &body);
    // The slow connection alone would take 100 seconds for its share.
    assert!(
        start.elapsed() < Duration::from_secs(6),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn messages_name_an_address_without_its_password() {
    let body = content(44, 1000);
    let server = Server::new(move |r| {
        let good = Reply::good(r, &body);
        match r.path.as_str() {
            "/missing@1" => Reply::status(404),
            "/busy" => Reply::status(503),
            "/broken" => Reply::status(500),
            "/part" => good.header("Content-Range", "bytes 1-1000/1001"),
            "/away" => Reply::status(302).header("Location", "http://me:sec ret@h/"),
            _ => good,
        }
    });
    let options = [("max-tries", "1"), ("expected-length", "7")];
    for path in ["/missing@1", "/busy", "/broken", "/part", "/length?a=b"] {
        let url = server.url(path);
        let secret = url.replace("://", "://me:secret@");
        let error = fetch(&Dir::new(), &options, &[&secret]).error.unwrap();
        assert!(error.message.contains(&url), "{}", error.message);
        assert!(!error.message.contains("me:"), "{}", error.message);
    }
    let away = fetch(&Dir::new(), &options, &[&server.url("/away")]);
    let error = away.error.unwrap();
    assert!(error.message.ends_with(": http://h/"), "{}", error.message);

    let dir = Dir::new();
    let mut session = session(&dir, &[]);
    for (address, name) in [
        ("ftp://me:secret@h/a", "ftp://h/a"),
        ("http://me:sec/ret@h/a", "http://h/a"),
        ("http://me:sec ret@h/a", "http://h/a"),
        ("me:secret@h/a", "h/a"),
        ("http://me:secret@/a", "http:///a"),
    ] {
        let error = session.add_uri(&[address], &[], None).unwrap_err();
        assert_eq!(error.message, format!("cannot use the address \"{name}\""));
    }
}

#[test]
fn a_wrong_part_is_not_used() {
    let body = content(13, 8 * MB);
    let shifted = |r: &Request, body: &Arc<Vec<u8>>| {
        // Honest about sending something else.
        let from = r.range.unwrap().0 as usize + 10;
        let range = format!("bytes {from}-{}/{}", body.len() - 1, body.len());
        Reply {
            from,
            to: body.len(),
            length: Some(body.len() - from),
            ..Reply::good(r, body)
        }
        .header("Content-Range", &range)
    };
    let broken = |range: &'static str| {
        move |r: &Request, body: &Arc<Vec<u8>>| Reply::good(r, body).header("Content-Range", range)
    };
    type Wrong = Box<dyn Fn(&Request, &Arc<Vec<u8>>) -> Reply + Send + Sync>;
    let wrong: Vec<Wrong> = vec![
        Box::new(shifted),
        Box::new(broken("bytes 5-1/100")),
        Box::new(broken("nonsense")),
        Box::new(|r, body| Reply::good(r, body).without("Content-Range")),
        // It sends more than it says.
        Box::new(|r, body| {
            let from = r.range.unwrap().0;
            let range = format!("bytes {from}-{from}/{}", body.len());
            Reply::good(r, body).header("Content-Range", &range)
        }),
    ];
    for wrong in wrong {
        let answer = body.clone();
        let server = Server::new(move |r| match r.n {
            2 | 3 => wrong(r, &answer),
            _ => Reply::good(r, &answer).speed(8 * MB),
        });
        fetch_right(&Dir::new(), &PARTS, &[&server.url("/a")], &body);
        assert!(server.requests().len() > 4);
    }
}

#[test]
fn a_server_that_changes_the_length_starts_the_file_over() {
    let (old, new) = (content(14, 6 * MB), content(15, 5 * MB));
    let answer = new.clone();
    let server = Server::new(move |r| match r.n {
        0 | 1 => Reply::good(r, &old).without("ETag").speed(4 * MB),
        _ => Reply::good(r, &answer).without("ETag").speed(8 * MB),
    });
    fetch_right(&Dir::new(), &PARTS, &[&server.url("/a")], &new);
}

#[test]
fn a_changed_file_is_started_over_three_times_at_most() {
    let (old, new) = (content(16, 6 * MB), content(17, 6 * MB));
    for mark in ["ETag", "Last-Modified"] {
        let (old, answer) = (old.clone(), new.clone());
        let server = Server::new(move |r| match r.n {
            0..=2 => Reply::good(r, &old)
                .without("ETag")
                .header(mark, "\"0\"")
                .speed(4 * MB),
            _ => Reply::good(r, &answer)
                .without("ETag")
                .header(mark, "\"1\"")
                .speed(9 * MB),
        });
        fetch_right(&Dir::new(), &PARTS, &[&server.url("/a")], &new);
    }
    let restless = Server::new(move |r| {
        Reply::good(r, &old)
            .header("ETag", &format!("\"{}\"", r.n))
            .speed(4 * MB)
    });
    let result = fetch(&Dir::new(), &PARTS, &[&restless.url("/a")]);
    assert_eq!(code(&result), 22);
    let starts = restless
        .requests()
        .iter()
        .filter(|r| r.range.unwrap().0 == 0)
        .count();
    assert_eq!(starts, 4);
}

#[test]
fn a_weak_tag_identifies_nothing() {
    let body = content(18, 4 * MB);
    let answer = body.clone();
    let server = Server::new(move |r| {
        Reply::good(r, &answer)
            .header("ETag", &format!("W/\"{}\"", r.n))
            .speed(8 * MB)
    });
    fetch_right(&Dir::new(), &PARTS, &[&server.url("/a")], &body);
}

#[test]
fn a_wrong_checksum_is_an_error_and_the_file_goes() {
    let body = content(19, 3 * MB);
    let server = Server::file(&body);
    let dir = Dir::new();
    let sum = sha256(&body[1..]);
    let options = [&PARTS[..], &[("checksum", &sum)]].concat();
    assert_eq!(code(&fetch(&dir, &options, &[&server.url("/a")])), 32);
    assert!(dir.names().is_empty(), "{:?}", dir.names());
}

#[test]
fn both_kinds_of_checksums() {
    let body = Arc::new(b"abc".to_vec());
    let server = Server::file(&body);
    for sum in [
        "sha-256=ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        "sha-512=ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
         2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
    ] {
        fetch_right(
            &Dir::new(),
            &[("checksum", sum)],
            &[&server.url("/a")],
            &body,
        );
    }
}

// ---- Several servers ----

#[test]
fn several_servers_share_a_file_and_a_bad_one_does_no_harm() {
    let body = content(20, 16 * MB);
    let good: Vec<Server> = (0..2)
        .map(|i| {
            let answer = body.clone();
            Server::new(move |r| {
                // Each has an identification of its own.
                Reply::good(r, &answer)
                    .header("ETag", &format!("\"{i}\""))
                    .speed(4 * MB)
            })
        })
        .collect();
    for server in &good {
        server.settle.store(true, SeqCst);
    }
    let broken = Server::new(|_| Reply::status(500));
    let missing = Server::new(|_| Reply::status(404));
    // Nobody listens there any more.
    let gone = {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        format!("http://127.0.0.1:{port}/a")
    };
    let urls = [
        gone,
        broken.url("/a"),
        good[0].url("/a"),
        missing.url("/a"),
        good[1].url("/a"),
    ];
    let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
    let options = [("split", "8"), ("min-split-size", "1M")];
    fetch_right(&Dir::new(), &options, &urls, &body);
    for server in &good {
        assert!(server.sent() > MB, "{}", server.sent());
        assert_eq!(server.requests().iter().map(|r| r.open).max(), Some(1));
    }
    assert_eq!(missing.requests().len(), 1);
}

#[test]
fn a_server_with_another_length_is_not_used() {
    let (body, other) = (content(21, 8 * MB), content(22, 7 * MB));
    let answer = body.clone();
    let right = Server::new(move |r| Reply::good(r, &answer).speed(4 * MB));
    let wrong = Server::file(&other);
    let urls = [right.url("/a"), wrong.url("/a")];
    let urls = [urls[0].as_str(), urls[1].as_str()];
    let options = [("min-split-size", "1M")];
    fetch_right(&Dir::new(), &options, &urls, &body);
    assert_eq!(wrong.requests().len(), 1);
    // The wrong one first: only the expected length tells.
    let options = [("expected-length", "8388608")];
    fetch_right(&Dir::new(), &options, &[urls[1], urls[0]], &body);
}

#[test]
fn a_server_with_another_content_is_found_out_by_the_checksum() {
    let (body, other) = (content(23, 8 * MB), content(24, 8 * MB));
    for position in 0..3 {
        let servers: Vec<Server> = (0..3)
            .map(|i| {
                let answer = if i == position {
                    other.clone()
                } else {
                    body.clone()
                };
                Server::new(move |r| Reply::good(r, &answer).speed(8 * MB))
            })
            .collect();
        let urls: Vec<String> = servers.iter().map(|s| s.url("/a")).collect();
        let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
        let sum = sha256(&body);
        let options = [("checksum", sum.as_str()), ("min-split-size", "1M")];
        fetch_right(&Dir::new(), &options, &urls, &body);
        assert!(servers[position].sent() > 0, "the bad server had its share");
    }
}

#[test]
fn a_server_whose_file_changes_is_dropped_when_there_are_others() {
    let (body, other) = (content(25, 8 * MB), content(26, 8 * MB));
    let answer = body.clone();
    let steady = Server::new(move |r| Reply::good(r, &answer).speed(2 * MB));
    let answer = body.clone();
    let changing = Server::new(move |r| match r.n {
        0 => Reply::good(r, &answer).cut(MB),
        _ => Reply::good(r, &other).header("ETag", "\"two\""),
    });
    let urls = [changing.url("/a"), steady.url("/a")];
    let options = [("min-split-size", "1M")];
    fetch_right(&Dir::new(), &options, &[&urls[0], &urls[1]], &body);
    assert_eq!(changing.requests().len(), 2);
}

// ---- Redirects ----

#[test]
fn later_requests_go_where_a_redirect_led_without_the_credentials() {
    let body = content(27, 8 * MB);
    let answer = body.clone();
    let last = Server::new(move |r| Reply::good(r, &answer).speed(4 * MB));
    // The same machine under another name is another host.
    let target = format!("http://localhost:{}/deep/b", last.port);
    let first = Server::new(move |_| Reply::status(302).header("Location", &target));
    let options = [
        &PARTS[..],
        &[(
            "header",
            "Authorization: Basic c2VjcmV0\nCookie: a=b\nX-Mine: yes",
        )],
    ]
    .concat();
    let dir = Dir::new();
    fetch_right(&dir, &options, &[&first.url("/a.bin")], &body);
    assert_eq!(
        dir.names(),
        ["a.bin"],
        "the name is that of the address given"
    );
    let requests = first.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].headers["authorization"], "Basic c2VjcmV0");
    assert_eq!(requests[0].headers["cookie"], "a=b");
    let later = last.requests();
    assert!(later.len() > 2, "{} requests", later.len());
    for request in later {
        assert_eq!(request.headers["x-mine"], "yes");
        assert!(!request.headers.contains_key("authorization"));
        assert!(!request.headers.contains_key("cookie"));
    }
}

#[test]
fn a_redirect_that_wears_out_is_followed_again() {
    let body = content(28, 3 * MB);
    let answer = body.clone();
    let target = Server::new(move |r| match r.path.as_str() {
        "/1" if r.n > 0 => Reply::status(403),
        _ => Reply::good(r, &answer).cut(MB),
    });
    let port = target.port;
    let first = Server::new(move |r| {
        let to = format!("http://127.0.0.1:{port}/{}", r.n + 1);
        Reply::status(307).header("Location", &to)
    });
    fetch_right(
        &Dir::new(),
        &[("max-tries", "2")],
        &[&first.url("/a")],
        &body,
    );
    assert_eq!(first.requests().len(), 2);
}

#[test]
fn credentials_stay_with_their_own_host() {
    let body = content(29, 100);
    let answer = body.clone();
    let server = Server::new(move |r| match r.path.as_str() {
        "/a" => Reply::status(301).header("Location", "/b/c"),
        _ if r.headers.get("authorization").is_none_or(|v| v != "x") => Reply::status(401),
        _ => Reply::good(r, &answer),
    });
    let options = [("header", "Authorization: x")];
    fetch_right(&Dir::new(), &options, &[&server.url("/a")], &body);
}

// ---- Files ----

#[test]
fn names_with_special_characters() {
    let body = content(30, 1000);
    let server = Server::file(&body);
    let dir = Dir::new();
    let mut session = session(&dir, &[]);
    for path in [
        "/x/libstdc++-14.2-1:2.pkg",
        "/100%25+a%3Ab%20c",
        "/%C3%A9?q=/z",
        "/a%2Fb",
    ] {
        session.add_uri(&[&server.url(path)], &[], None).unwrap();
    }
    // Windows has no names with a colon.
    let colon = if cfg!(windows) { "_" } else { ":" };
    let out = format!("sub/o u{colon}t+%41");
    session
        .add_uri(&[&server.url("/y")], &[("out", &out)], None)
        .unwrap();
    run(&mut session);
    assert_eq!(session.finish(), 0);
    let names = ["100%+a:b c", "a_b", "libstdc++-14.2-1:2.pkg", "sub", "é"];
    assert_eq!(dir.names(), names.map(|n| n.replace(':', colon)));
    assert!(dir.read(&out) == *body);
}

#[test]
#[cfg(windows)]
fn names_that_windows_does_not_keep() {
    let server = Server::new(|r| Reply::good(r, &content(r.path.len() as u64, 1000)));
    for suffix in ["", ".part"] {
        let dir = Dir::new();
        let mut session = session(&dir, &[("incomplete-suffix", suffix)]);
        let paths = [
            "/a",
            "/b/a.",
            "/c/%61%20",
            "/1/nul",
            "/12/Com1.txt",
            "/123/A",
        ];
        for path in paths {
            session.add_uri(&[&server.url(path)], &[], None).unwrap();
        }
        run(&mut session);
        assert_eq!(session.finish(), 0);
        let names = ["A.1", "_Com1.txt", "_nul", "a", "a_", "a_.1"];
        assert_eq!(dir.names(), names);
        for (name, path) in [("a", 0), ("a_", 1), ("a_.1", 2), ("_nul", 3), ("A.1", 5)] {
            let body = content(paths[path].len() as u64, 1000);
            assert!(dir.read(name) == *body, "{name}");
        }
    }
}

/// A program just downloaded can be run only when nothing has it open for writing.
#[test]
#[cfg(windows)]
fn a_complete_file_is_no_longer_open() {
    use std::os::windows::fs::OpenOptionsExt;
    let body = content(45, 100_000);
    let server = Server::file(&body);
    let dir = Dir::new();
    let options = [("max-concurrent-downloads", "16")];
    let mut session = session(&dir, &options);
    let mut left: Vec<DownloadId> = (0..200)
        .map(|n| session.add_uri(&[&server.url(&format!("/{n}"))], &[], None))
        .map(Result::unwrap)
        .collect();
    while !left.is_empty() {
        session.run(RunMode::Once);
        left.retain(|&id| {
            let download = session.download_handle(id).unwrap();
            if download.status != Status::Complete {
                assert_eq!(download.error.map(|e| e.message), None);
                return true;
            }
            let mut alone = std::fs::OpenOptions::new();
            alone.read(true).share_mode(0);
            alone.open(download.path.unwrap()).unwrap();
            false
        });
    }
}

#[test]
fn a_file_that_is_there() {
    let body = content(31, 1000);
    let server = Server::file(&body);
    let url = server.url("/a");
    for suffix in ["", ".part"] {
        let dir = Dir::new();
        let own = ("incomplete-suffix", suffix);
        std::fs::write(dir.0.join("a"), "mine").unwrap();
        let options = [own, ("auto-file-renaming", "false")];
        assert_eq!(code(&fetch(&dir, &options, &[&url])), 13);
        assert_eq!(dir.read("a"), b"mine");
        assert_eq!(fetch(&dir, &[own], &[&url]).path, Some(dir.0.join("a.1")));
        assert_eq!(fetch(&dir, &[own], &[&url]).path, Some(dir.0.join("a.2")));
        assert_eq!(
            (dir.read("a"), dir.read("a.2")),
            (b"mine".to_vec(), body.to_vec())
        );
        fetch(&dir, &[own, ("allow-overwrite", "true")], &[&url]);
        assert!(dir.read("a") == *body);
        assert_eq!(dir.names(), ["a", "a.1", "a.2"]);
    }
}

#[test]
fn two_downloads_do_not_share_a_name() {
    let bodies = [content(32, 2 * MB), content(33, 2 * MB)];
    let answers = bodies.clone();
    let server = Server::new(move |r| {
        let body = &answers[usize::from(r.path.starts_with("/2"))];
        Reply::good(r, body).speed(4 * MB)
    });
    let dir = Dir::new();
    let mut session = session(&dir, &[("allow-overwrite", "true")]);
    session.add_uri(&[&server.url("/1/a")], &[], None).unwrap();
    session.add_uri(&[&server.url("/2/a")], &[], None).unwrap();
    run(&mut session);
    assert_eq!(session.finish(), 0);
    assert!(dir.read("a") == *bodies[0] && dir.read("a.1") == *bodies[1]);
}

#[test]
fn a_file_begun_by_another_program_is_gone_on_with() {
    let body = content(34, 3 * MB);
    let server = Server::file(&body);
    let url = server.url("/a");
    let options = [("continue", "true"), ("incomplete-suffix", "")];
    for begun in [0, 1, 2 * MB, body.len()] {
        let dir = Dir::new();
        std::fs::write(dir.0.join("a"), &body[..begun]).unwrap();
        let before = server.sent();
        fetch_right(&dir, &options, &[&url], &body);
        assert!(server.sent() - before <= body.len() - begun + 1);
    }
    // It has more than the server's file: it cannot be the same.
    let dir = Dir::new();
    std::fs::write(dir.0.join("a"), vec![0; 4 * MB]).unwrap();
    fetch_right(&dir, &options, &[&url], &body);
}

#[test]
fn hundreds_of_small_files() {
    let server = Server::new(|r| {
        let n: u64 = r.path[1..].parse().unwrap();
        Reply::good(r, &content(n, 1000 + 97 * n as usize))
    });
    let dir = Dir::new();
    let options = [("max-concurrent-downloads", "16")];
    let mut session = session(&dir, &options);
    for n in 0..500 {
        session
            .add_uri(&[&server.url(&format!("/{n}"))], &[], None)
            .unwrap();
    }
    run(&mut session);
    let stat = session.global_stat();
    assert_eq!((stat.stopped, stat.active, stat.waiting), (500, 0, 0));
    assert_eq!(session.finish(), 0);
    assert_eq!(dir.names().len(), 500);
    for n in 0..500 {
        assert!(
            dir.read(&n.to_string()) == *content(n, 1000 + 97 * n as usize),
            "{n}"
        );
    }
    assert_eq!(server.requests().len(), 500);
    let connections = server.connections.load(SeqCst);
    assert!(
        connections < 250,
        "connections are used again: {connections}"
    );
}

// ---- The session ----

#[test]
fn events_order_and_position() {
    let body = content(35, 1000);
    let answer = body.clone();
    let server = Server::new(move |r| match r.path.as_str() {
        "/bad" => Reply::status(404),
        _ => Reply::good(r, &answer),
    });
    let dir = Dir::new();
    let events: Arc<Mutex<Vec<(Event, DownloadId)>>> = Arc::default();
    let log = events.clone();
    let config = Config {
        on_event: Some(Box::new(move |event, id| {
            log.lock().unwrap().push((event, id))
        })),
    };
    let options = [
        ("dir", dir.0.to_str().unwrap()),
        ("max-concurrent-downloads", "1"),
        ("all-proxy", ""),
        ("http-proxy", ""),
    ];
    let mut session = Session::new(&options, config).unwrap();
    let a = session.add_uri(&[&server.url("/a")], &[], None).unwrap();
    let b = session
        .add_uri(&[&server.url("/bad")], &[], Some(0))
        .unwrap();
    let c = session.add_uri(&[&server.url("/c")], &[], None).unwrap();
    assert!(session.pause_download(c, false));
    assert!(!session.pause_download(c, false));
    assert!(
        !session.run(RunMode::Default),
        "a paused download keeps nothing waiting"
    );
    assert_eq!(session.global_stat().waiting, 1);
    assert!(session.unpause_download(c));
    run(&mut session);
    let d = session.add_uri(&[&server.url("/d")], &[], None).unwrap();
    assert!(session.remove_download(d, false));
    assert!(!session.remove_download(d, false));
    assert_eq!(session.download_handle(d).unwrap().status, Status::Removed);
    assert_eq!(session.finish(), 3);
    use Event::*;
    assert_eq!(
        *events.lock().unwrap(),
        [
            (Pause, c),
            (Start, b),
            (Error, b),
            (Start, a),
            (Complete, a),
            (Start, c),
            (Complete, c),
            (Stop, d)
        ]
    );
}

#[test]
fn speeds_are_limited() {
    let body = content(36, 2 * MB);
    let server = Server::file(&body);
    for (name, files) in [("max-download-limit", 1), ("max-overall-download-limit", 2)] {
        let dir = Dir::new();
        let mut session = session(&dir, &PARTS);
        let options = [(name, "2M")];
        if files == 2 {
            session.change_global_option(&options).unwrap();
        }
        let start = Instant::now();
        for n in 0..files {
            let own = if files == 1 { &options[..] } else { &[] };
            session
                .add_uri(&[&server.url(&format!("/{n}"))], own, None)
                .unwrap();
        }
        run(&mut session);
        let took = start.elapsed().as_secs_f64();
        assert_eq!(session.finish(), 0);
        assert!(
            (files as f64 * 0.8..files as f64 + 1.0).contains(&took),
            "{name}: {took}"
        );
    }
}

#[test]
fn a_connection_below_the_lowest_speed_is_replaced() {
    let body = content(37, 2 * MB);
    let answer = body.clone();
    let server = Server::new(move |r| {
        let speed = if r.n == 0 { 10_000 } else { 8 * MB };
        Reply::good(r, &answer).speed(speed)
    });
    let options = [("lowest-speed-limit", "100K"), ("split", "1")];
    let start = Instant::now();
    fetch_right(&Dir::new(), &options, &[&server.url("/a")], &body);
    assert!(
        start.elapsed() < Duration::from_secs(13),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn a_slow_server_gives_way_to_a_fast_one() {
    let (big, small) = (content(38, 3 * MB), content(39, 2 * MB));
    let answers = (big.clone(), small.clone());
    let slow = Server::new(move |r| Reply::good(r, &answers.0).speed(20_000));
    let fast = Server::new(move |r| {
        let body = if r.path == "/small" { &answers.1 } else { &big };
        Reply::good(r, body).speed(4 * MB)
    });
    let dir = Dir::new();
    let mut session = session(&dir, &[("split", "1")]);
    let urls = [slow.url("/big"), fast.url("/big")];
    session.add_uri(&[&urls[0], &urls[1]], &[], None).unwrap();
    session.add_uri(&[&fast.url("/small")], &[], None).unwrap();
    let start = Instant::now();
    run(&mut session);
    assert_eq!(session.finish(), 0);
    assert!(
        start.elapsed() < Duration::from_secs(14),
        "{:?}",
        start.elapsed()
    );
    assert!(slow.sent() < MB);
}

#[test]
fn headers_are_sent_and_options_checked() {
    let body = content(40, 10);
    let server = Server::file(&body);
    let options = [
        ("user-agent", "me/1"),
        ("referer", "http://r/"),
        ("header", "A: 1\nB: 2"),
    ];
    fetch_right(&Dir::new(), &options, &[&server.url("/a")], &body);
    let headers = &server.requests()[0].headers;
    assert_eq!(headers["user-agent"], "me/1");
    assert_eq!(headers["referer"], "http://r/");
    assert_eq!((headers["a"].as_str(), headers["b"].as_str()), ("1", "2"));
    assert_eq!(headers["accept-encoding"], "identity");

    assert!(Session::new(&[("split", "many")], Config::default()).is_err());
    let mut session = Session::new(&[("unknown", "x")], Config::default()).unwrap();
    for uri in [
        "",
        "ftp://h/a",
        "http://",
        "/a",
        "http://h/a b",
        "http://h/a\tb",
    ] {
        assert!(session.add_uri(&[uri], &[], None).is_err(), "{uri:?}");
    }
    assert!(session.add_uri(&[], &[], None).is_err());
    assert!(session.change_option(DownloadId(9), &[]).is_err());
}

// ---- HTTPS and proxies ----

#[test]
fn https_with_a_certificate_that_is_checked() {
    let body = content(41, 6 * MB);
    let answer = body.clone();
    let server = Server::tls(move |r| Reply::good(r, &answer).speed(8 * MB));
    let url = format!("https://localhost:{}/a", server.port);
    let ca = root().join("tests/data/ca.pem");
    let options = [&PARTS[..], &[("ca-certificate", ca.to_str().unwrap())]].concat();
    fetch_right(&Dir::new(), &options, &[&url], &body);
    assert!(server.requests().len() >= 4);
    let before = server.requests().len();
    // The system does not know the authority.
    assert_eq!(code(&fetch(&Dir::new(), &[("max-tries", "1")], &[&url])), 6);
    assert_eq!(server.requests().len(), before);
    let options = [("check-certificate", "false")];
    fetch_right(&Dir::new(), &options, &[&url], &body);
}

#[test]
fn a_certificate_that_is_not_trusted_is_refused_once() {
    let body = content(43, 1000);
    let server = Server::file(&body);
    let answer = body.clone();
    let secure = Server::tls(move |r| Reply::good(r, &answer));
    let dir = Dir::new();
    let mut session = session(&dir, &[]);
    let mut ids = Vec::new();
    for n in 0..20 {
        // Not `localhost`, whose other address Windows tries for two seconds first.
        let bad = format!("https://127.0.0.1:{}/{n}", secure.port);
        let good = server.url(&format!("/{n}"));
        let uris = [bad.as_str(), good.as_str()];
        ids.push(session.add_uri(&uris[..1 + n % 2], &[], None).unwrap());
    }
    let start = Instant::now();
    run(&mut session);
    // Tries that wait longer each time would take more than a minute.
    assert!(start.elapsed() < Duration::from_secs(5));
    for (n, id) in ids.into_iter().enumerate() {
        let download = session.download_handle(id).unwrap();
        match n % 2 {
            0 => {
                let error = download.error.unwrap();
                assert_eq!(error.code, Code::Network);
                assert!(error.message.contains("certificate"), "{error}");
            }
            _ => assert_eq!(download.status, Status::Complete),
        }
    }
    assert!(secure.connections.load(SeqCst) <= 20);
}

#[test]
fn a_server_that_does_not_answer_is_left_for_another() {
    let body = content(44, 1000);
    let answer = body.clone();
    let silent = Server::new(move |r| Reply::good(r, &answer).wait(20_000));
    let good = Server::file(&body);
    let dir = Dir::new();
    let patient = [("timeout", "50")];
    let mut session = session(&dir, &patient);
    for n in 0..10 {
        let path = format!("/{n}");
        let uris = [silent.url(&path), good.url(&path)];
        session
            .add_uri(&uris.each_ref().map(String::as_str), &[], None)
            .unwrap();
    }
    let start = Instant::now();
    run(&mut session);
    let time = start.elapsed();
    assert_eq!(session.finish(), 0);
    assert_eq!(dir.names().len(), 10);
    // The first files wait for it, and those after them know better.
    assert!(time < Duration::from_secs(8), "{time:?}");

    // One that is alone gets all the time it needs.
    let answer = body.clone();
    let slow = Server::new(move |r| Reply::good(r, &answer).wait(4_000));
    fetch_right(&Dir::new(), &patient, &[&slow.url("/a")], &body);
    assert_eq!(slow.requests().len(), 1);
}

#[test]
fn proxies_for_http_and_https() {
    let body = content(42, 1000);
    let answer = body.clone();
    let proxy = Server::new(move |r| Reply::good(r, &answer));
    let server = Server::file(&body);
    let address = proxy.url("");
    let options = [("http-proxy", address.as_str())];
    fetch_right(&Dir::new(), &options, &["http://nowhere.invalid/a"], &body);
    assert_eq!(proxy.requests()[0].path, "http://nowhere.invalid/a");
    let options = [
        ("all-proxy", address.as_str()),
        ("no-proxy", "x.example, 127.0.0.1"),
    ];
    fetch_right(&Dir::new(), &options, &[&server.url("/a")], &body);
    assert_eq!(proxy.requests().len(), 1);

    let answer = body.clone();
    let secure = Server::tls(move |r| Reply::good(r, &answer));
    let options = [
        ("https-proxy", address.as_str()),
        ("check-certificate", "false"),
    ];
    let url = format!("https://localhost:{}/a", secure.port);
    fetch_right(&Dir::new(), &options, &[&url], &body);
    assert_eq!(
        proxy.requests()[1].path,
        format!("localhost:{}", secure.port)
    );
}

/// A server whose every answer is drawn at random from what the tests above do one by one.
#[test]
fn random_faults_never_give_a_wrong_file() {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let seed = now.unwrap().as_nanos() as u64 | 1;
    println!("seed {seed}");
    let state = Mutex::new(seed);
    let below = move |n: usize| {
        let mut x = state.lock().unwrap();
        *x ^= *x << 13;
        *x ^= *x >> 7;
        *x ^= *x << 17;
        (*x >> 11) as usize % n
    };
    let below = Arc::new(below);
    let files: Vec<_> = (0..24)
        .map(|i| content(100 + i, 1 + below(5 * MB)))
        .collect();
    let servers: Vec<Server> = (0..3)
        .map(|_| {
            let (files, below) = (files.clone(), below.clone());
            Server::new(move |r| {
                let body = &files[r.path[1..].parse::<usize>().unwrap()];
                let good = Reply::good(r, body).speed(MB << below(5));
                let size = good.to - good.from;
                match below(12) {
                    0 => good.cut(below(size + 1)),
                    1 => good.silence(below(size + 1)),
                    2 => Reply::status(503).header("Retry-After", "0"),
                    3 => Reply::status(500),
                    4 => Reply::whole(body),
                    5 => good.header("Content-Range", "bytes 1-2/3"),
                    6 => good.wait(below(500) as u64),
                    _ => good,
                }
            })
        })
        .collect();
    let dir = Dir::new();
    let options = [
        &PARTS[..],
        &[
            ("max-tries", "0"),
            ("timeout", "1"),
            ("max-concurrent-downloads", "8"),
            ("min-split-size", "256K"),
        ],
    ]
    .concat();
    let mut session = session(&dir, &options);
    for n in 0..files.len() {
        let urls: Vec<String> = servers.iter().map(|s| s.url(&format!("/{n}"))).collect();
        let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
        session.add_uri(&urls, &[], None).unwrap();
    }
    run(&mut session);
    assert_eq!(session.finish(), 0);
    assert_eq!(dir.names().len(), files.len());
    for (n, body) in files.iter().enumerate() {
        assert!(dir.read(&n.to_string()) == **body, "file {n}");
    }
}
