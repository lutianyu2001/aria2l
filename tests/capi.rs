// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! The C interface, from a C and a C++ program linked with the static library.

#![cfg(feature = "capi")]

mod common;

use std::path::Path;
use std::process::{Command, Stdio};

use common::*;

/// The static library's name, a C and a C++ compiler with the standards to compile for, and what a
/// program is linked with besides.
struct Tools {
    library: &'static str,
    c: [&'static str; 2],
    cpp: [&'static str; 2],
    libraries: &'static [&'static str],
}

#[cfg(not(windows))]
const TOOLS: Tools = Tools {
    library: "libaria2l.a",
    c: ["cc", "-std=c99"],
    cpp: ["c++", "-std=c++11"],
    libraries: &["-lpthread", "-ldl", "-lm"],
};
#[cfg(all(windows, not(target_env = "msvc")))]
const TOOLS: Tools = Tools {
    library: "libaria2l.a",
    c: ["gcc", "-std=c99"],
    cpp: ["g++", "-std=c++11"],
    libraries: WINDOWS,
};
// Microsoft's standard library needs C++14.
#[cfg(target_env = "msvc")]
const TOOLS: Tools = Tools {
    library: "aria2l.lib",
    c: ["clang", "-std=c99"],
    cpp: ["clang++", "-std=c++14"],
    libraries: WINDOWS,
};
#[cfg(windows)]
const WINDOWS: &[&str] = &[
    // Rust uses the runtime library in a DLL, while `clang` links the static one unless told not to.
    #[cfg(target_env = "msvc")]
    "-fms-runtime-lib=dll",
    #[cfg(target_env = "msvc")]
    "-Wl,-nodefaultlib:libcmt",
    // The standard library refuses a `clang` older than the one it was made for.
    #[cfg(target_env = "msvc")]
    "-D_ALLOW_COMPILER_AND_STL_VERSION_MISMATCH",
    "-ladvapi32",
    "-lbcrypt",
    "-lcrypt32",
    "-lntdll",
    "-lsynchronization",
    "-luserenv",
    "-lws2_32",
];

fn run(command: &mut Command) -> String {
    let output = command.stdin(Stdio::null()).output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{text}{errors}");
    text
}

/// Compiles `source` with the compiler that `variable` names, or else the usual one, and links it
/// with the library.
fn build(variable: &str, [compiler, standard]: [&str; 2], source: &str, program: &Path) {
    let root = root();
    // Built apart, since where Cargo leaves the library for a test differs between versions.
    let target = root.join("target/capi-test");
    let cargo = std::env::var_os("CARGO").unwrap_or(env!("CARGO").into());
    run(Command::new(cargo)
        .args(["build", "--features", "capi", "--manifest-path"])
        .arg(root.join("Cargo.toml"))
        .env("CARGO_TARGET_DIR", &target));
    let compiler = std::env::var(variable).unwrap_or(compiler.into());
    run(Command::new(compiler)
        .args([standard, "-Wall", "-Wextra", "-pedantic", "-Werror", "-o"])
        .arg(program)
        .arg(root.join("tests").join(source))
        .arg("-I")
        .arg(root.join("include"))
        .arg(target.join("debug").join(TOOLS.library))
        .args(TOOLS.libraries));
}

#[test]
fn a_c_program_downloads() {
    let dir = Dir::new();
    let program = dir.0.join("capi");
    build("CC", TOOLS.c, "capi.c", &program);

    let body = content(1, 100_000);
    let answer = body.clone();
    let server = Server::new(move |r| match r.path.as_str() {
        "/missing" => Reply::status(404),
        _ => Reply::good(r, &answer),
    });
    let text = run(Command::new(&program)
        .arg(&dir.0)
        .args([server.url("/a"), server.url("/missing")]));
    assert_eq!(text.trim_end(), "fine");
    assert!(dir.read("right") == *body);
}

#[test]
fn a_cpp_program_stops_and_goes_on() {
    let dir = Dir::new();
    let program = dir.0.join("capi++");
    build("CXX", TOOLS.cpp, "capi.cpp", &program);

    let names = ["one", "two", "three"];
    let bodies = [1, 2, 3].map(|seed| content(seed, 1_000_000));
    let servers = [(); 2].map(|()| {
        let bodies = bodies.clone();
        Server::new(
            move |r| match names.iter().position(|n| r.path[1..] == **n) {
                Some(i) => Reply::good(r, &bodies[i]),
                None => Reply::status(404),
            },
        )
    });
    let mut command = Command::new(&program);
    command.arg(&dir.0).arg(servers[0].url("/missing"));
    for name in names {
        let urls = servers.each_ref().map(|s| s.url(&format!("/{name}")));
        command.args([name, &urls.join(",")]);
    }
    assert_eq!(run(&mut command).trim_end(), "fine");

    let requests = servers.each_ref().map(|s| s.requests()).concat();
    for (name, body) in names.iter().zip(&bodies) {
        assert!(dir.read(name) == **body);
        // What had come before the stop is not asked for again.
        let first =
            |r: &&Request| r.path[1..] == **name && r.range.is_none_or(|(from, _)| from == 0);
        assert_eq!(requests.iter().filter(first).count(), 1, "{name}");
    }
}
