# aria2l

[![License](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](https://opensource.org/licenses/Apache-2.0)
[![Release](https://img.shields.io/github/v/release/lutianyu2001/aria2l?label=Release)](https://github.com/lutianyu2001/aria2l/releases)
[![Crates.io Version](https://img.shields.io/crates/v/aria2l?label=Crates.io)](https://crates.io/crates/aria2l)<br>
[![CI](https://github.com/lutianyu2001/aria2l/actions/workflows/ci.yml/badge.svg)](https://github.com/lutianyu2001/aria2l/actions/workflows/ci.yml)

A small Rust library that downloads many files at once over HTTP and HTTPS, each from several servers and in several
parts. It goes on where it was stopped, and can be used from C.
[It is as fast as Aria2 Next or faster in 12 of 15 tests.](docs/benchmark.md)

The *l* in aria2l stands for both *library* and *lite*: its functions and options follow those of libaria2, without
BitTorrent, Metalink and FTP.

## Installation

```bash
cargo add aria2l
```

Rust 1.89 or newer is needed.

A static program for `x86_64-unknown-linux-musl` needs a C compiler. Without one made for musl, set
`CC_x86_64_unknown_linux_musl=gcc`.

## Usage

```rust
use aria2l::{Config, RunMode, Session, Status};

fn main() -> Result<(), aria2l::Error> {
    let options = [("dir", "<DIR>"), ("incomplete-suffix", ".part")];
    let mut session = Session::new(&options, Config::default())?;
    let mirrors = ["https://<MIRROR_1>/<FILE>", "https://<MIRROR_2>/<FILE>"];
    let id = session.add_uri(&mirrors, &[("checksum", "sha-256=<HEX>")], None)?;
    while session.run(RunMode::Once) {
        println!("{} bytes/s", session.global_stat().speed);
    }
    let download = session.download_handle(id).unwrap();
    if download.status != Status::Complete {
        eprintln!("{}", download.error.unwrap());
    }
    Ok(())
}
```

To stop, call `session.shutdown(false)`. To go on, add the same address with the same options again.

For C and C++, build the library in this repository, include [`aria2l.h`](include/aria2l.h) and link
`target/release/libaria2l.a` and `-lm`:

```bash
cargo rustc --release --features capi --lib --crate-type staticlib
```

On Windows, link instead of `-lm` the libraries `advapi32`, `bcrypt`, `crypt32`, `ntdll`, `synchronization`, `userenv`
and `ws2_32`.

For a static program on Linux, use a compiler made for musl, such as Alpine's, and name the library after your files:

```bash
rustup target add x86_64-unknown-linux-musl
cargo rustc --release --features capi --lib --crate-type staticlib --target x86_64-unknown-linux-musl
g++ -static -s -Wl,--gc-sections -I include <PROGRAM>.cpp \
    target/x86_64-unknown-linux-musl/release/libaria2l.a -o <PROGRAM>
```

## Options

Options are given as text, for the session or for one download. Sizes take `K` and `M`.

| Option | Default | Meaning |
| --- | --- | --- |
| `dir`, `out` | `.`, from the address | directory and name of the file |
| `max-concurrent-downloads` | 5 | files at once |
| `split` | 5 | connections for one file |
| `max-connection-per-server` | 1 | connections of one file to one server |
| `min-split-size` | 20M | smallest part worth a connection |
| `continue` | false | go on with a file another program began |
| `checksum` | none | `sha-256=<HEX>` or `sha-512=<HEX>` |
| `expected-length` | none | skip servers with another length |
| `incomplete-suffix` | none | end of an unfinished file's name |
| `allow-overwrite` | false | replace a file that is there |
| `auto-file-renaming` | true | else append `.1`, `.2` to the name |
| `state-dir` | beside the file | where progress is kept |
| `connect-timeout`, `timeout` | 60, 60 | seconds to connect, and without data |
| `max-tries`, `retry-wait` | 5, 0 | failures in a row for each server, and seconds between |
| `max-file-not-found` | 1 | 404 answers before a server is given up |
| `lowest-speed-limit` | 0 | replace slower connections (bytes a second) |
| `max-overall-download-limit` | 0 | bytes a second for all files |
| `max-download-limit` | 0 | bytes a second for each file |
| `header` | none | headers for every request, one a line |
| `referer`, `user-agent` | none, `aria2l/<VERSION>` | sent with every request |
| `check-certificate`, `ca-certificate` | true, the system's | how servers are checked |
| `all-proxy`, `http-proxy`, `https-proxy` | from the environment | HTTP or HTTPS proxies |
| `no-proxy` | from the environment | hosts reached without a proxy |

## Testing

```bash
cargo test --features capi
```

[`docs/design/`](docs/design/behaviour.md) explains how it works.

## Compatibility

Tested on:

- Linux on x86-64, static musl programs included
- macOS 15 on Apple silicon
- Windows 10 on x86-64

## Disclaimer

This project is not affiliated with, endorsed by, or sponsored by aria2 or its maintainers. "aria2" refers to the software developed by Tatsuhiro Tsujikawa (https://github.com/aria2/aria2) and is referenced here solely for descriptive purposes.

## License

Copyright 2026 Tianyu (Sky) Lu

The entire repository is licensed under the Apache License, Version 2.0 
(the "License"); you may not use any file in this repository except in 
compliance with the License. You may obtain a copy of the License at

```plaintext
http://www.apache.org/licenses/LICENSE-2.0
```

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
