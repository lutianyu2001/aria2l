// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! Downloads many files at once over HTTP and HTTPS, each from several servers and in several
//! parts, and goes on later with what was stopped.
//!
//! ```no_run
//! use aria2l::{Config, RunMode, Session};
//!
//! let mut session = Session::new(&[("dir", "/tmp"), ("split", "4")], Config::default())?;
//! let mirrors = ["https://one.example/a.iso", "https://two.example/a.iso"];
//! let id = session.add_uri(&mirrors, &[], None)?;
//! while session.run(RunMode::Once) {
//!     let download = session.download_handle(id).unwrap();
//!     println!("{} of {}", download.completed_length, download.total_length);
//! }
//! assert_eq!(session.finish(), 0);
//! # Ok::<(), aria2l::Error>(())
//! ```

#![cfg_attr(not(feature = "capi"), forbid(unsafe_code))]
#![cfg_attr(feature = "capi", deny(unsafe_code))]
// A list that holds a single part of a file is meant as such.
#![allow(clippy::single_range_in_vec_init)]

mod agent;
#[cfg(feature = "capi")]
mod capi;
mod connection;
mod download;
mod error;
mod host;
mod options;
mod parts;
mod session;
mod speed;
mod store;

pub use download::Status;
pub use error::{Code, Error};
pub use session::{
    Callback, Config, DownloadHandle, DownloadId, Event, GlobalStat, RunMode, Session,
};
