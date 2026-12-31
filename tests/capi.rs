// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! The C interface, from a C program linked with the static library.

#![cfg(feature = "capi")]

mod common;

use std::process::{Command, Stdio};

use common::*;

/// The static library's name, a C compiler, and what a program is linked with besides.
#[cfg(not(windows))]
const LINKED: (&str, &str, &[&str]) = ("libaria2l.a", "cc", &["-lpthread", "-ldl", "-lm"]);
#[cfg(all(windows, not(target_env = "msvc")))]
const LINKED: (&str, &str, &[&str]) = ("libaria2l.a", "gcc", WINDOWS);
#[cfg(target_env = "msvc")]
const LINKED: (&str, &str, &[&str]) = ("aria2l.lib", "clang", WINDOWS);
#[cfg(windows)]
const WINDOWS: &[&str] = &[
    #[cfg(target_env = "msvc")]
    "-fms-runtime-lib=dll",
    "-lbcrypt",
    "-lcrypt32",
    "-lntdll",
    "-lsynchronization",
    "-luserenv",
    "-lws2_32",
];

#[test]
fn a_c_program_downloads() {
    let root = root();
    let dir = Dir::new();
    let program = dir.0.join("capi");
    // Built apart, since where Cargo leaves the library for a test differs between versions.
    let target = root.join("target/capi-test");
    let cargo = std::env::var_os("CARGO").unwrap_or(env!("CARGO").into());
    let build = Command::new(cargo)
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
    let (library, compiler, libraries) = LINKED;
    let library = target.join("debug").join(library);
    let compiler = std::env::var("CC").unwrap_or(compiler.into());
    let built = Command::new(compiler)
        .args(["-std=c99", "-Wall", "-Wextra", "-Werror", "-o"])
        .arg(&program)
        .arg(root.join("tests/capi.c"))
        .arg("-I")
        .arg(root.join("include"))
        .arg(&library)
        .args(libraries)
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
    assert_eq!(text.trim_end(), "fine");
    assert!(dir.read("right") == *body);
}
