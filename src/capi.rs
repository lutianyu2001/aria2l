// SPDX-FileCopyrightText: 2026 Tianyu (Sky) Lu
// SPDX-License-Identifier: Apache-2.0

//! The functions of include/aria2l.h, which says what callers have to keep to.

#![allow(unsafe_code)]

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;

use crate::error::{Code, Error};
use crate::session::{Config, DownloadId, Event, RunMode, Session};

#[repr(C)]
pub struct Pair {
    name: *const c_char,
    value: *const c_char,
}

#[repr(C)]
pub struct Stat {
    active: usize,
    waiting: usize,
    stopped: usize,
    speed: u64,
}

#[repr(C)]
pub struct Info {
    status: c_int,
    total_length: u64,
    completed_length: u64,
    speed: u64,
    connections: usize,
    error_code: c_int,
    error_message: *const c_char,
    path: *const c_char,
}

/// A session with the texts it has lent out.
pub struct Handle {
    session: Session,
    message: CString,
    path: CString,
}

type Callback = extern "C" fn(c_int, u64, *mut c_void);

struct UserData(*mut c_void);
// SAFETY: the pointer is only handed back, on the thread that calls the session.
unsafe impl Send for UserData {}

thread_local! {
    static LAST_ERROR: RefCell<CString> = RefCell::default();
}

fn c_text(text: impl Into<Vec<u8>>) -> CString {
    let mut bytes: Vec<u8> = text.into();
    bytes.retain(|&b| b != 0);
    CString::new(bytes).unwrap_or_default()
}

/// Runs `work`; on an error or a panic keeps the message and returns `failed`.
fn guard<T>(failed: T, work: impl FnOnce() -> Result<T, Error>) -> T {
    let result = catch_unwind(AssertUnwindSafe(work));
    let error = match result {
        Ok(Ok(value)) => return value,
        Ok(Err(e)) => e.message,
        Err(_) => "internal error".to_owned(),
    };
    LAST_ERROR.with(|last| *last.borrow_mut() = c_text(error));
    failed
}

fn wrong(message: &str) -> Error {
    Error::new(Code::Unknown, message)
}

/// SAFETY: `text` is NULL or ends in a zero byte, and outlives `'a`.
unsafe fn text<'a>(text: *const c_char) -> Result<&'a str, Error> {
    if text.is_null() {
        return Err(wrong("a text is NULL"));
    }
    let text = unsafe { CStr::from_ptr(text) };
    text.to_str().map_err(|_| wrong("a text is not UTF-8"))
}

/// SAFETY: `items` points to `count` items that outlive `'a`, or `count` is 0.
unsafe fn list<'a, T>(items: *const T, count: usize) -> Result<&'a [T], Error> {
    match (count, items.is_null()) {
        (0, _) => Ok(&[]),
        (_, true) => Err(wrong("a list is NULL")),
        _ => Ok(unsafe { std::slice::from_raw_parts(items, count) }),
    }
}

/// SAFETY: as for `list` and `text`.
unsafe fn pairs<'a>(items: *const Pair, count: usize) -> Result<Vec<(&'a str, &'a str)>, Error> {
    let items = unsafe { list(items, count) }?;
    let pair = |p: &Pair| unsafe { Ok((text(p.name)?, text(p.value)?)) };
    items.iter().map(pair).collect()
}

/// SAFETY: `handle` is NULL or came from `aria2l_new` and is not used elsewhere now.
unsafe fn open<'a>(handle: *mut Handle) -> Result<&'a mut Handle, Error> {
    unsafe { handle.as_mut() }.ok_or_else(|| wrong("the session is NULL"))
}

fn done(worked: bool) -> Result<c_int, Error> {
    match worked {
        true => Ok(0),
        false => Err(wrong(
            "the download is not in a state for that, or not there",
        )),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn aria2l_last_error() -> *const c_char {
    LAST_ERROR.with(|last| last.borrow().as_ptr())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aria2l_new(
    options: *const Pair,
    option_count: usize,
    callback: Option<Callback>,
    user_data: *mut c_void,
) -> *mut Handle {
    guard(ptr::null_mut(), || {
        let user_data = UserData(user_data);
        let mut config = Config::default();
        if let Some(callback) = callback {
            config.on_event = Some(Box::new(move |event, id| {
                let user_data = &user_data;
                let number = match event {
                    Event::Start => 1,
                    Event::Pause => 2,
                    Event::Stop => 3,
                    Event::Complete => 4,
                    Event::Error => 5,
                };
                callback(number, id.0, user_data.0);
            }));
        }
        let options = unsafe { pairs(options, option_count) }?;
        Ok(Box::into_raw(Box::new(Handle {
            session: Session::new(&options, config)?,
            message: CString::default(),
            path: CString::default(),
        })))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aria2l_add_uri(
    handle: *mut Handle,
    uris: *const *const c_char,
    uri_count: usize,
    options: *const Pair,
    option_count: usize,
    position: c_int,
) -> u64 {
    guard(0, || {
        let handle = unsafe { open(handle) }?;
        let uris = unsafe { list(uris, uri_count) }?;
        let uris: Result<Vec<&str>, _> = uris.iter().map(|&u| unsafe { text(u) }).collect();
        let options = unsafe { pairs(options, option_count) }?;
        let id = handle
            .session
            .add_uri(&uris?, &options, position.try_into().ok())?;
        Ok(id.0)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aria2l_run(handle: *mut Handle, mode: c_int) -> c_int {
    guard(-1, || {
        let mode = match mode {
            0 => RunMode::Default,
            _ => RunMode::Once,
        };
        Ok(unsafe { open(handle) }?.session.run(mode).into())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aria2l_active_downloads(
    handle: *mut Handle,
    ids: *mut u64,
    capacity: usize,
) -> usize {
    guard(0, || {
        let active = unsafe { open(handle) }?.session.active_downloads();
        for (i, id) in active.iter().take(capacity).enumerate() {
            unsafe { ids.add(i).write(id.0) };
        }
        Ok(active.len())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aria2l_global_stat(handle: *mut Handle, stat: *mut Stat) -> c_int {
    guard(-1, || {
        let now = unsafe { open(handle) }?.session.global_stat();
        unsafe {
            stat.write(Stat {
                active: now.active,
                waiting: now.waiting,
                stopped: now.stopped,
                speed: now.speed,
            })
        };
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aria2l_download(handle: *mut Handle, id: u64, info: *mut Info) -> c_int {
    guard(-1, || {
        let handle = unsafe { open(handle) }?;
        let now = handle.session.download_handle(DownloadId(id));
        let now = now.ok_or_else(|| wrong("there is no such download"))?;
        let path = now.path.unwrap_or_default().into_os_string();
        handle.path = c_text(path.into_encoded_bytes());
        handle.message = c_text(now.error.as_ref().map_or("", |e| &e.message));
        unsafe {
            info.write(Info {
                status: now.status as c_int,
                total_length: now.total_length,
                completed_length: now.completed_length,
                speed: now.speed,
                connections: now.connections,
                error_code: now.error.map_or(0, |e| e.code as c_int),
                error_message: handle.message.as_ptr(),
                path: handle.path.as_ptr(),
            })
        };
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aria2l_pause(handle: *mut Handle, id: u64, force: c_int) -> c_int {
    guard(-1, || {
        let session = &mut unsafe { open(handle) }?.session;
        done(session.pause_download(DownloadId(id), force != 0))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aria2l_unpause(handle: *mut Handle, id: u64) -> c_int {
    guard(-1, || {
        let session = &mut unsafe { open(handle) }?.session;
        done(session.unpause_download(DownloadId(id)))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aria2l_remove(handle: *mut Handle, id: u64, force: c_int) -> c_int {
    guard(-1, || {
        let session = &mut unsafe { open(handle) }?.session;
        done(session.remove_download(DownloadId(id), force != 0))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aria2l_change_option(
    handle: *mut Handle,
    id: u64,
    options: *const Pair,
    option_count: usize,
) -> c_int {
    guard(-1, || {
        let options = unsafe { pairs(options, option_count) }?;
        let session = &mut unsafe { open(handle) }?.session;
        session.change_option(DownloadId(id), &options).map(|()| 0)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aria2l_change_global_option(
    handle: *mut Handle,
    options: *const Pair,
    option_count: usize,
) -> c_int {
    guard(-1, || {
        let options = unsafe { pairs(options, option_count) }?;
        let session = &mut unsafe { open(handle) }?.session;
        session.change_global_option(&options).map(|()| 0)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aria2l_shutdown(handle: *mut Handle, force: c_int) -> c_int {
    guard(-1, || {
        unsafe { open(handle) }?.session.shutdown(force != 0);
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aria2l_finish(handle: *mut Handle) -> c_int {
    guard(-1, || {
        unsafe { open(handle) }?;
        // SAFETY: it came from `Box::into_raw`, and the caller does not use it again.
        let handle = unsafe { Box::from_raw(handle) };
        Ok(handle.session.finish())
    })
}
