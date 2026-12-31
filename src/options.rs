// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

use std::path::PathBuf;
use std::time::Duration;

use ureq::http::{HeaderName, HeaderValue};

use crate::error::{Code, Error, without_login};
use crate::store::can_be_named;

#[derive(Debug, Clone, PartialEq)]
pub enum Checksum {
    Sha256(Vec<u8>),
    Sha512(Vec<u8>),
}

/// The options of one download, or those that new downloads start from.
#[derive(Debug, Clone)]
pub struct Options {
    pub dir: PathBuf,
    pub out: Option<PathBuf>,
    pub max_concurrent: usize,
    pub split: usize,
    pub per_server: usize,
    pub min_split: u64,
    pub go_on: bool,
    pub checksum: Option<Checksum>,
    pub expected_length: Option<u64>,
    pub incomplete_suffix: String,
    pub allow_overwrite: bool,
    pub auto_rename: bool,
    pub state_dir: Option<PathBuf>,
    pub max_tries: u32,
    pub retry_wait: Duration,
    pub max_not_found: u32,
    pub lowest_speed: u64,
    pub overall_limit: u64,
    pub limit: u64,
    pub headers: Vec<(HeaderName, HeaderValue)>,
    pub referer: Option<HeaderValue>,
    pub net: Net,
}

/// The options that shape a connection. Downloads that agree on all of them share connections.
#[derive(Debug, Clone, PartialEq)]
pub struct Net {
    pub connect_timeout: Duration,
    pub timeout: Duration,
    pub user_agent: String,
    pub check_certificate: bool,
    pub ca_certificate: Option<PathBuf>,
    pub all_proxy: String,
    pub http_proxy: String,
    pub https_proxy: String,
    pub no_proxy: String,
}

impl Default for Options {
    fn default() -> Self {
        let env = |name: &str| {
            std::env::var(name)
                .or_else(|_| std::env::var(name.to_uppercase()))
                .unwrap_or_default()
        };
        Options {
            dir: PathBuf::from("."),
            out: None,
            max_concurrent: 5,
            split: 5,
            per_server: 1,
            min_split: 20 << 20,
            go_on: false,
            checksum: None,
            expected_length: None,
            incomplete_suffix: String::new(),
            allow_overwrite: false,
            auto_rename: true,
            state_dir: None,
            max_tries: 5,
            retry_wait: Duration::ZERO,
            max_not_found: 1,
            lowest_speed: 0,
            overall_limit: 0,
            limit: 0,
            headers: Vec::new(),
            referer: None,
            net: Net {
                connect_timeout: Duration::from_secs(60),
                timeout: Duration::from_secs(60),
                user_agent: concat!("aria2l/", env!("CARGO_PKG_VERSION")).into(),
                check_certificate: true,
                ca_certificate: None,
                all_proxy: env("all_proxy"),
                http_proxy: env("http_proxy"),
                https_proxy: env("https_proxy"),
                no_proxy: env("no_proxy"),
            },
        }
    }
}

fn flag(value: &str) -> Option<bool> {
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// A number of bytes, with `K` for 1,024 and `M` for 1,048,576 of them.
fn size(value: &str) -> Option<u64> {
    let (digits, unit) = match value.char_indices().last()? {
        (i, 'K' | 'k') => (&value[..i], 1 << 10),
        (i, 'M' | 'm') => (&value[..i], 1 << 20),
        _ => (value, 1),
    };
    number::<u64>(digits)?.checked_mul(unit)
}

fn number<T: std::str::FromStr>(value: &str) -> Option<T> {
    value.parse().ok()
}

fn at_least_one(value: &str) -> Option<usize> {
    number(value).filter(|&n| n > 0)
}

fn seconds(value: &str) -> Option<Duration> {
    number::<u32>(value).map(|s| Duration::from_secs(s.into()))
}

fn positive_seconds(value: &str) -> Option<Duration> {
    seconds(value).filter(|s| !s.is_zero())
}

fn checksum(value: &str) -> Option<Checksum> {
    let (kind, hex) = value.split_once('=')?;
    if !hex.is_ascii() || !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect();
    match (kind, bytes?) {
        ("sha-256", b) if b.len() == 32 => Some(Checksum::Sha256(b)),
        ("sha-512", b) if b.len() == 64 => Some(Checksum::Sha512(b)),
        _ => None,
    }
}

fn headers(value: &str) -> Option<Vec<(HeaderName, HeaderValue)>> {
    // These belong to the library: a file is put together from the answers to its own.
    const OURS: [&str; 3] = ["range", "if-range", "accept-encoding"];
    value
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let (name, value) = line.split_once(':')?;
            let name: HeaderName = name.trim().parse().ok()?;
            let ours = OURS.contains(&name.as_str());
            (!ours).then_some((name, value.trim().parse().ok()?))
        })
        .collect()
}

/// Why an option was refused, without the passwords that its value may hold.
fn refusal(name: &str, value: &str) -> String {
    let value = match name {
        "header" => {
            let bad = value.lines().position(|line| headers(line).is_none());
            let line = bad.unwrap_or(0) + 1;
            return format!(
                "line {line} of option `header` is not a header, or one that cannot be set"
            );
        }
        "all-proxy" | "http-proxy" | "https-proxy" | "referer" => without_login(value),
        _ => value.to_owned(),
    };
    format!("option `{name}` cannot be \"{value}\"")
}

impl Options {
    /// Sets each of `options`; an unknown name is ignored.
    pub fn set_all(&mut self, options: &[(&str, &str)]) -> Result<(), Error> {
        for (name, value) in options {
            self.set(name, value)
                .ok_or_else(|| Error::new(Code::Unknown, refusal(name, value)))?;
        }
        Ok(())
    }

    fn set(&mut self, name: &str, value: &str) -> Option<()> {
        let path = || (!value.is_empty()).then(|| PathBuf::from(value));
        let proxy = || {
            (value.is_empty() || ureq::Proxy::new(value).is_ok_and(|p| crate::agent::usable(&p)))
                .then(|| value.to_owned())
        };
        match name {
            "dir" => self.dir = path()?,
            "out" => {
                let out = path();
                self.out = out.as_deref().is_none_or(can_be_named).then_some(out)?;
            }
            "max-concurrent-downloads" => self.max_concurrent = at_least_one(value)?,
            "split" => self.split = at_least_one(value)?,
            "max-connection-per-server" => self.per_server = at_least_one(value)?,
            "min-split-size" => self.min_split = size(value)?,
            "continue" => self.go_on = flag(value)?,
            "checksum" => self.checksum = Some(checksum(value)?),
            "expected-length" => self.expected_length = Some(number(value)?),
            "incomplete-suffix" => {
                let fits = !value.contains(std::path::is_separator)
                    && can_be_named(format!("name{value}").as_ref());
                self.incomplete_suffix = fits.then(|| value.to_owned())?
            }
            "allow-overwrite" => self.allow_overwrite = flag(value)?,
            "auto-file-renaming" => self.auto_rename = flag(value)?,
            "state-dir" => self.state_dir = path(),
            "connect-timeout" => self.net.connect_timeout = positive_seconds(value)?,
            "timeout" => self.net.timeout = positive_seconds(value)?,
            "max-tries" => self.max_tries = number(value)?,
            "retry-wait" => self.retry_wait = seconds(value)?,
            "max-file-not-found" => self.max_not_found = number(value)?,
            "lowest-speed-limit" => self.lowest_speed = size(value)?,
            "max-overall-download-limit" => self.overall_limit = size(value)?,
            "max-download-limit" => self.limit = size(value)?,
            "header" => self.headers = headers(value)?,
            "referer" => self.referer = Some(value.parse().ok()?),
            "user-agent" => {
                value.parse::<HeaderValue>().ok()?;
                self.net.user_agent = value.to_owned();
            }
            "check-certificate" => self.net.check_certificate = flag(value)?,
            "ca-certificate" => {
                self.net.ca_certificate = path();
                if let Some(file) = &self.net.ca_certificate {
                    crate::agent::certificates(file).filter(|c| !c.is_empty())?;
                }
            }
            "all-proxy" => self.net.all_proxy = proxy()?,
            "http-proxy" => self.net.http_proxy = proxy()?,
            "https-proxy" => self.net.https_proxy = proxy()?,
            "no-proxy" => self.net.no_proxy = value.to_owned(),
            _ => {}
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_read_or_refused() {
        let mut o = Options::default();
        o.set_all(&[
            ("min-split-size", "3M"),
            ("lowest-speed-limit", "5K"),
            ("bt-tracker", "ignored"),
            ("header", "A: b\n\nC: d:e"),
        ])
        .unwrap();
        assert_eq!((o.min_split, o.lowest_speed), (3 << 20, 5 << 10));
        assert_eq!(o.headers.len(), 2);
        assert_eq!(o.headers[1].1, "d:e");
        for (name, value) in [
            ("split", "0"),
            ("split", "x"),
            ("timeout", "0"),
            ("continue", "yes"),
            ("min-split-size", "1G"),
            ("min-split-size", "é"),
            ("checksum", "sha-256=00"),
            ("checksum", "md5=00"),
            ("header", "no colon"),
            ("header", "Range: bytes=0-1"),
            ("ca-certificate", "/does/not/exist"),
            ("incomplete-suffix", "/x"),
            ("all-proxy", "socks5://127.0.0.1"),
        ] {
            assert!(o.set_all(&[(name, value)]).is_err(), "{name}={value}");
        }
    }

    #[test]
    #[cfg(windows)]
    fn names_that_windows_does_not_keep_are_refused() {
        let set = |name, value| Options::default().set_all(&[(name, value)]).is_ok();
        for out in ["a:b", "sub/file:b", "C:b", "a.", "sub/nul.txt", "a?"] {
            assert!(!set("out", out), "{out}");
        }
        for out in ["a b", "sub/x.y", r"C:\sub\x", r"..\x"] {
            assert!(set("out", out), "{out}");
        }
        for suffix in [r"\x", ":x", ".", ".part "] {
            assert!(!set("incomplete-suffix", suffix), "{suffix}");
        }
    }

    #[test]
    fn a_refused_value_is_named_without_its_password() {
        for (name, value, part) in [
            ("split", "many", "\"many\""),
            ("all-proxy", "socks5://me:secret@h:1", "\"socks5://h:1\""),
            ("http-proxy", "http://me:sec ret@h:1", "\"http://h:1\""),
            ("https-proxy", "me:secret@", "\"\""),
            ("referer", "http://me:secret@h/\u{7}", "\"http://h/\u{7}\""),
            ("header", "A: b\nAuthorization secret", "line 2 "),
            ("header", "Authorization: secret\u{7}", "line 1 "),
            ("header", "Cookie: secret\nRange: secret", "line 2 "),
        ] {
            let result = Options::default().set_all(&[(name, value)]);
            let message = result.expect_err(value).message;
            assert!(message.contains(part), "{message}");
            assert!(!message.contains("secret"), "{message}");
            assert!(!message.contains("me:"), "{message}");
        }
    }
}
