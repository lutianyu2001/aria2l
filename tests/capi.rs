// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! The C interface, from a C program linked with the static library.

#![cfg(feature = "capi")]

mod common;

use std::path::Path;
use std::process::{Command, Stdio};

use common::*;

#[test]
fn a_c_program_downloads() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = Dir::new();
    let program = dir.0.join("capi");
    // Built apart, since where Cargo leaves the library for a test differs between versions.
    let target = root.join("target/capi-test");
    let build = Command::new(env!("CARGO"))
        .args(["build", "--features", "capi", "--manifest-path"])
        .arg(root.join("Cargo.toml"))
        .env("CARGO_TARGET_DIR", &target)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let library = target.join("debug/libaria2l.a");
    let compiler = std::env::var("CC").unwrap_or("cc".into());
    let built = Command::new(compiler)
        .args(["-std=c99", "-Wall", "-Wextra", "-Werror", "-o"])
        .arg(&program)
        .arg(root.join("tests/capi.c"))
        .arg("-I")
        .arg(root.join("include"))
        .arg(&library)
        .args(["-lpthread", "-ldl", "-lm"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );

    let body = content(1, 100_000);
    let answer = body.clone();
    let server = Server::new(move |r| match r.path.as_str() {
        "/missing" => Reply::status(404),
        _ => Reply::good(r, &answer),
    });
    let output = Command::new(&program)
        .arg(&dir.0)
        .args([server.url("/a"), server.url("/missing")])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{text}");
    assert_eq!(text, "fine\n");
    assert!(dir.read("right") == *body);
}
