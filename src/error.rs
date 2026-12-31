// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

use std::{fmt, io};

/// Why something failed. The numbers are the exit statuses aria2 documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    Unknown = 1,
    TimeOut = 2,
    NotFound = 3,
    Network = 6,
    DiskFull = 9,
    FileExists = 13,
    BadAnswer = 22,
    WrongChecksum = 32,
}

#[derive(Debug, Clone)]
pub struct Error {
    pub code: Code,
    pub message: String,
}

impl Error {
    pub(crate) fn new(code: Code, message: impl Into<String>) -> Self {
        Error {
            code,
            message: message.into(),
        }
    }

    /// An error of the file system.
    pub(crate) fn file(what: &str, e: &io::Error) -> Self {
        let code = match e.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Code::DiskFull,
            _ => Code::Unknown,
        };
        Error::new(code, format!("{what}: {e}"))
    }

    pub(crate) fn network(e: &ureq::Error) -> Self {
        let code = match e {
            ureq::Error::Timeout(_) => Code::TimeOut,
            ureq::Error::Io(e) if e.kind() == io::ErrorKind::TimedOut => Code::TimeOut,
            ureq::Error::Protocol(_)
            | ureq::Error::LargeResponseHeader(..)
            | ureq::Error::TooManyRedirects
            | ureq::Error::RedirectFailed => Code::BadAnswer,
            _ => Code::Network,
        };
        let text = e.to_string();
        // A message about a redirect that cannot be followed ends in the address.
        let message = match text.rsplit_once(": ") {
            Some((what, address)) => format!("{what}: {}", without_login(address)),
            None => text,
        };
        Error::new(code, message)
    }
}

/// An address for a message, without what can be a user name and password: all up to the last
/// `@`, since in an address that cannot be read they may hold any character.
pub(crate) fn without_login(address: &str) -> String {
    let Some(at) = address.rfind('@') else {
        return address.to_owned();
    };
    let scheme = address.split_once("://").map(|(scheme, _)| scheme);
    let scheme = scheme.filter(|s| s.chars().all(|c| c.is_ascii_alphanumeric()));
    let start = scheme.map_or(String::new(), |s| format!("{s}://"));
    start + &address[at + 1..]
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}
