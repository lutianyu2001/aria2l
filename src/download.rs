// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! What the session knows of one download and of each server it can come from.

use std::sync::Arc;
use std::time::Instant;

use ureq::http::Uri;

use crate::error::{Code, Error, without_login};
use crate::options::Options;
use crate::parts::Parts;
use crate::speed::{Meter, Throttle};
use crate::store::{State, Store, Target};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Active,
    Waiting,
    Paused,
    Complete,
    /// It failed.
    Error,
    /// It was removed, or the session was shut down before it was complete.
    Removed,
}

/// Why a server is not asked again for this file.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Dead {
    /// Its file is not the one the other servers have, or it failed too often.
    Failed,
    /// Its file changed. That is no reason any more once the file starts from the beginning.
    Changed,
}

#[derive(Debug)]
pub struct Source {
    pub uri: String,
    pub address: Uri,
    /// Where `address` redirects to.
    pub moved: Option<Uri>,
    /// What the server gives to identify this version of the file.
    pub mark: Option<String>,
    /// Whether it gives parts of the file.
    pub ranges: Option<bool>,
    pub failures: u32,
    pub not_found: u32,
    pub retry_at: Instant,
    pub dead: Option<Dead>,
    /// It gave a good answer in this session.
    pub answered: bool,
    /// Data of the file as it is now came from it.
    pub gave: bool,
    /// It had a share in a file with a wrong checksum.
    pub suspect: bool,
    pub connections: usize,
}

impl Source {
    pub fn new(uri: &str, now: Instant) -> Result<Self, Error> {
        let bad = || {
            let message = format!("cannot use the address \"{}\"", without_login(uri));
            Error::new(Code::Unknown, message)
        };
        let address: Uri = uri.parse().map_err(|_| bad())?;
        let known = matches!(address.scheme_str(), Some("http" | "https"));
        // `Uri` takes any text for a port: that of `http://me:se/cret@host/` would be `se`.
        let port = address.authority().and_then(|a| {
            let host = a.as_str().rsplit('@').next()?;
            host.strip_prefix(a.host())?.strip_prefix(':')
        });
        let odd = port.is_some_and(|p| !p.is_empty()) && address.port_u16().is_none();
        if !known || odd || address.host().is_none_or(str::is_empty) || uri.contains(['\t', '\n']) {
            return Err(bad());
        }
        Ok(Source {
            uri: uri.to_owned(),
            address,
            moved: None,
            mark: None,
            ranges: None,
            failures: 0,
            not_found: 0,
            retry_at: now,
            dead: None,
            answered: false,
            gave: false,
            suspect: false,
            connections: 0,
        })
    }

    /// The address for messages, without a user name and password.
    pub fn name(&self) -> String {
        let authority = self.address.authority().map_or("", |a| a.as_str());
        let host = authority.rsplit('@').next().unwrap_or("");
        let scheme = self.address.scheme_str().unwrap_or("");
        let path = self.address.path_and_query().map_or("", |p| p.as_str());
        format!("{scheme}://{host}{path}")
    }

    /// The server that the next request goes to.
    pub fn host(&self) -> String {
        let uri = self.moved.as_ref().unwrap_or(&self.address);
        let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
            Some("https") => 443,
            _ => 80,
        });
        format!("{}:{port}", uri.host().unwrap_or("").to_lowercase())
    }
}

/// Fetching a file again after a wrong checksum: from one server alone, so that a wrong
/// file is that server's.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Alone {
    No,
    Unchosen,
    With(usize),
}

pub struct Download {
    pub options: Options,
    pub sources: Vec<Source>,
    pub status: Status,
    pub error: Option<Error>,
    /// The last thing that went wrong with a server.
    pub trouble: Option<Error>,
    pub parts: Parts,
    pub target: Option<Target>,
    pub store: Option<Arc<Store>>,
    pub connections: Vec<u64>,
    pub limit: Arc<Throttle>,
    pub meter: Meter,
    /// The file is whole and being checked.
    pub checking: bool,
    /// Data from an earlier session is used once a server has shown that the file is still
    /// the same.
    pub unconfirmed: bool,
    /// A server gave the length in this session.
    pub agreed: bool,
    pub alone: Alone,
    pub restarts: u32,
    pub saving: bool,
    pub saved_at: Instant,
    pub saved_bytes: u64,
}

impl Download {
    pub fn new(options: Options, sources: Vec<Source>, now: Instant) -> Self {
        Download {
            limit: Arc::new(Throttle::new(options.limit)),
            options,
            sources,
            status: Status::Waiting,
            error: None,
            trouble: None,
            parts: Parts::default(),
            target: None,
            store: None,
            connections: Vec::new(),
            meter: Meter::new(now, 0),
            checking: false,
            unconfirmed: false,
            agreed: false,
            alone: Alone::No,
            restarts: 0,
            saving: false,
            saved_at: now,
            saved_bytes: 0,
        }
    }

    pub fn state(&self) -> Option<State> {
        let length = self.parts.length()?;
        let sources = self.sources.iter();
        Some(State {
            length,
            sources: sources.map(|s| (s.uri.clone(), s.mark.clone())).collect(),
            parts: self.parts.received(),
        })
    }

    pub fn is_done(&self) -> bool {
        matches!(
            self.status,
            Status::Complete | Status::Error | Status::Removed
        )
    }

    pub fn has_live_source(&self) -> bool {
        self.sources.iter().any(|s| s.dead.is_none())
    }
}
