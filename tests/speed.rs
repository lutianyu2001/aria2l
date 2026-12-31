// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! How fast it is beside curl. Not run by default:
//! `cargo test --release --test speed -- --ignored --nocapture`

mod common;

use std::process::{Command, Stdio};
use std::time::Instant;

use common::*;

const ROUNDS: usize = 5;

/// Runs curl and returns the seconds it took.
fn curl(dir: &Dir, arguments: &[String]) -> f64 {
    let start = Instant::now();
    let status = Command::new("curl")
        .args(["-sS", "--fail", "--noproxy", "*"])
        .args(arguments)
        .current_dir(&dir.0)
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    start.elapsed().as_secs_f64()
}

fn ours(dir: &Dir, options: &[(&str, &str)], urls: &[String]) -> f64 {
    let start = Instant::now();
    let mut session = session(dir, options);
    for url in urls {
        session.add_uri(&[url], &[], None).unwrap();
    }
    run(&mut session);
    assert_eq!(session.finish(), 0);
    start.elapsed().as_secs_f64()
}

fn report(name: &str, mut one: impl FnMut() -> f64) {
    let mut times: Vec<f64> = (0..ROUNDS).map(|_| one()).collect();
    times.sort_by(f64::total_cmp);
    let (median, best, worst) = (times[ROUNDS / 2], times[0], times[ROUNDS - 1]);
    println!("{name:<34} {median:.3} s ({best:.3} to {worst:.3})");
}

#[test]
#[ignore = "takes long and needs an idle machine"]
fn beside_curl() {
    let size = 1_000_000_000;
    let big = content(1, size);
    let server = Server::file(&big);
    let url = [server.url("/big")];
    report("1 GB, curl", || {
        curl(&Dir::new(), &["-O".into(), url[0].clone()])
    });
    let sixteen = |dir: &Dir| {
        let mut arguments = vec!["--parallel".into(), "--parallel-immediate".into()];
        for i in 0..16 {
            let (from, to) = (size / 16 * i, size / 16 * (i + 1) - 1);
            if i > 0 {
                arguments.push("--next".into());
                arguments.push("-sS".into());
            }
            arguments.extend(["-r".into(), format!("{from}-{to}")]);
            arguments.extend(["-o".into(), format!("part{i}"), url[0].clone()]);
        }
        curl(dir, &arguments)
    };
    report("1 GB, curl, 16 ranges", || sixteen(&Dir::new()));
    for split in ["1", "16"] {
        let options = [("split", split), ("max-connection-per-server", "16")];
        report(&format!("1 GB, aria2l, split {split}"), || {
            let dir = Dir::new();
            let time = ours(&dir, &options, &url);
            assert!(dir.read("big") == *big);
            time
        });
    }
    drop(big);

    let small = content(2, 100_000);
    let server = Server::file(&small);
    let urls: Vec<String> = (0..500).map(|n| server.url(&format!("/{n}"))).collect();
    let mut arguments: Vec<String> = ["--parallel", "--parallel-max", "16", "--remote-name-all"]
        .map(String::from)
        .to_vec();
    arguments.extend(urls.iter().cloned());
    report("500 files of 100 kB, curl", || {
        curl(&Dir::new(), &arguments)
    });
    let options = [("max-concurrent-downloads", "16")];
    report("500 files of 100 kB, aria2l", || {
        ours(&Dir::new(), &options, &urls)
    });
}
