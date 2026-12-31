# How aria2l Behaves

aria2l is a small Rust library that downloads many files at once over HTTP and HTTPS, each file from one or more
servers and in several parts. This page says what it does and why; the [README](../../README.md) says how to use it.

It covers HTTP and HTTPS alone. BitTorrent, FTP, streaming media, a remote control interface and a command line are
left out on purpose: what remains is small enough to be embedded in another program, a static one included.

## Interface

The functions follow those of libaria2, in Rust's spelling, and options have the names aria2 gives them, as text. A
program written for libaria2 has to be changed to use it: libaria2's interface is C++, and changing the order of the
queue, reading options back and the state of single pieces have no counterpart here. Nor is the progress that aria2
keeps in its `.aria2` files read.

| Function | What it does |
| --- | --- |
| `Session::new(options, config)` | a session with options that hold for every download |
| `add_uri(uris, options, position)` | queues one file, which every URI in `uris` names; returns its id |
| `run(RunMode::Default)` | returns when no download is left but paused ones |
| `run(RunMode::Once)` | returns after at most one second and says whether downloads are left |
| `active_downloads()`, `global_stat()` | what runs now; how many files run, wait and are done, and the speed |
| `download_handle(id)` | status, total and completed length, speed, connections, error, path and URIs of one download |
| `pause_download`, `unpause_download`, `remove_download` | act on one download; `force` does not write its progress |
| `change_option`, `change_global_option` | change options while it runs, where that has a meaning |
| `shutdown(force)` | stops everything, keeping what is needed to go on later |
| `finish()` | ends the session and returns the code of the last error, 0 for none |

A callback in the configuration is told when a download starts, pauses, stops, completes or fails. It runs on the
thread that calls the session. The library installs no signal handlers: a program that is to stop at Ctrl+C notes the
signal in a handler of its own, looks at the note between two calls of `run(RunMode::Once)`, and calls `shutdown`.

Connections go on between two calls of `run`, but nothing new is decided then. A download that is removed, or stopped
by `shutdown`, keeps its unfinished file and its progress, and goes on when it is added again. With `force`, the
progress last written stands, which can be a few seconds old.

An option it does not know is ignored, as in libaria2. A value it cannot read is an error.

Error messages end up in logs, so they name addresses and proxies without user name and password, and give the line of a
bad `header` instead of its text. An address whose port is not a number is refused, since it is most often a password
with a `/` in it that was not encoded.

| Option | Default | Meaning |
| --- | --- | --- |
| `dir`, `out` | `.`, from the URI | where the file goes |
| `max-concurrent-downloads` | 5 | files at once |
| `split` | 5 | connections for one file |
| `max-connection-per-server` | 1 | connections of one file to one server |
| `min-split-size` | 20M | the smallest part worth a connection of its own |
| `continue` | false | go on with a file that some other program began |
| `checksum` | none | `sha-256=<HEX>`; also `sha-512` |
| `expected-length` | none | a server that announces another length is not used |
| `incomplete-suffix` | none | what an unfinished file's name ends in |
| `allow-overwrite`, `auto-file-renaming` | false, true | what happens when the file is there |
| `state-dir` | beside the file | where the progress of unfinished files is kept |
| `connect-timeout`, `timeout` | 60, 60 | seconds to connect, and seconds without data |
| `max-tries` | 5 | failures in a row before a server is given up; 0 for no limit |
| `retry-wait` | 0 | the shortest wait after a failure, in seconds |
| `max-file-not-found` | 1 | 404 and 410 answers before a server is given up; 0 is taken as 1 |
| `lowest-speed-limit` | 0 | a connection slower than this many bytes a second is replaced |
| `max-overall-download-limit`, `max-download-limit` | 0, 0 | bytes a second for all files and for one; 0 for no limit |
| `header`, `referer` | none | sent with every request; `header` holds one header a line |
| `user-agent` | `aria2l/<VERSION>` | sent with every request |
| `check-certificate`, `ca-certificate` | true, the system's | how servers are checked |
| `all-proxy`, `http-proxy`, `https-proxy` | from the environment | an HTTP or HTTPS proxy; SOCKS is not supported |
| `no-proxy` | from the environment | hosts reached without one, separated by commas; `.example.com` is all below it |

Sizes take `K` and `M`, powers of 1,024. The error codes are those aria2 documents as its exit status: 0 success,
1 unknown, 2 time out, 3 not found, 6 network, 9 disk full, 13 file exists, 22 bad HTTP answer, 32 wrong checksum.

`Range`, `If-Range` and `Accept-Encoding` are refused in `header`, since a file is put together from the answers to the
library's own.

The system's certificates are read from the file in `SSL_CERT_FILE`, else from the first of the files in which Linux
distributions and macOS keep them. The library brings none of its own, which would age with it; where no such file
exists, HTTPS needs `ca-certificate`. On Windows, unless `SSL_CERT_FILE` or `ca-certificate` names a file, Windows
itself checks the server: its store holds only some of the authorities it trusts, and it fetches others when a server
needs them, so a copy of the store would refuse good servers. It also asks whether the certificate was revoked, which
can take up to ten seconds; no answer counts as good.

## Threads

One thread decides, the one that calls `run`: it holds the queue, the parts and the state of each server, and nothing
else changes them. Each connection has a thread that sends one request, reads its answer, writes what it reads into the
file at its place, and reports. Connections of one file write in turn, since file systems let one write at a file at a
time, and threads waiting for that in the kernel would keep processors busy. A connection writes only once the deciding thread has looked at the head of the answer. Checking
and flushing files is done on threads of their own. There is no asynchronous runtime: the number of connections is
small, and threads keep the library and what it depends on small.

A thread that waits for a server that says nothing cannot be told to stop. So none is waited for: a connection writes
under a lock that also guards where its part ends and whether it goes on, and once the deciding thread has changed
either, nothing is written any more outside of what is left. The thread of a stopped connection ends when data comes or
its time is out, and `shutdown` closes the sockets of all of them at once.

## Parts of a File

1. The first request asks for all of the file as a part, from its first byte on. Its answer tells the length, whether
   the server gives parts of files, and what identifies this version of the file (a strong `ETag`, else
   `Last-Modified`). The data of that answer is used, not thrown away. A server that answers 416, as one does for an
   empty file, is asked again without naming a part.
2. Once the length is known and the server gives parts, more connections are opened, as many as the options allow.
   As long as nothing is measured, the file is shared out equally among them. After that each takes the largest part
   nobody works on. When there is none, it takes over the end of the part that would take longest at the speed
   measured, cut so that both connections finish at about the same time.
3. A part is only cut when it is worth it: both halves have at least `min-split-size`, or the speeds measured show that
   the cut saves at least a second, the time a new connection takes to start included.
4. A connection that reaches the end of its part goes on into the next one when the server is still sending and that
   part has not begun.
5. A connection that is silent keeps only the smallest part, and another takes the rest. A rest smaller than two of
   those is not cut but requested a second time, when the connection at it needs more than twice as long as a new one
   would. The first to finish wins and the other is stopped. Both write the same bytes, so it does no harm.
6. A connection without data for `timeout` seconds is replaced, and counts as a failure of its server. One that is ten
   times slower than the others of its file, or than another server is known to be, for ten seconds, is replaced too.

A connection that fails gives back what it has not received. Nothing received is asked for again, except the last byte
of a file that another program began: the answer to that request tells the length even when nothing is missing.

While a speed limit is set, parts are cut by size alone, since how fast a connection could be is not seen.

## Servers

- With several URIs, connections go to the server that would have the file first by the speed and the delay measured,
  the first named one at the start. While that one is at work, a server nothing is known of gets one connection, so
  that a slow first server does not hold up hundreds of small files. A speed not measured again for a minute is
  forgotten.
- Failures count for each server by itself. One that fails waits longer each time before it is asked again; one that has
  failed too often in a row is not asked again for this file. A connection that brought a good amount of data, from a
  server that gives parts, starts the count anew. The download fails when no server is left.
- A server whose certificate is not trusted is not asked again for this file: asking again does not change it.
- A server that has not answered the first request for a file after three seconds is left for another that is not in
  trouble, if there is one, and is not asked for this file again for `SLOW_WAIT`. Nothing else of the file can begin
  before its length is known, and a server that is down shows it only when `connect-timeout` is over.
- 404 and 410 move on to the next server at once.
- 429 and 503 mean too many connections. The limit for that server, over all files, goes down to what it was serving,
  no new request is sent before the time `Retry-After` names in seconds (else a growing wait; a date is not read), and
  the limit goes up again by one for each quiet period. Refusals of requests sent before the limit went down do not
  lower it again. Only the refusal of a server that serves nothing else counts as a failure.
- An answer is used only if it fits: the length is the one known, the part is the one asked for, and the server's own
  identification of the file has not changed. Different servers may identify the same file differently, so each is
  compared with itself. With a single server a changed file is started again from the beginning, three times at most;
  with several, that server is dropped.
- An answer that tells neither its length nor, by its framing, where it ends looks the same whole and cut short. It is
  used only when `expected-length` or `checksum` can show that it is whole.
- A server that ignores requests for a part gets one connection, from the beginning, and only when no server is left
  that gives parts.
- A redirect is followed, and later requests of the same file go straight to where it led until that is refused.
- `Authorization` and `Cookie` headers are not sent on to another host by a redirect. The host is the name without the
  port.

## Files

- An unfinished file has its own name with `incomplete-suffix`, and gets its final name only when it is whole and the
  checksum was right. Data is on the disk before the name changes.
- When the name is taken, `allow-overwrite` replaces the file; else `auto-file-renaming` appends `.1`, `.2` and so on;
  else it is an error. An unfinished file with its progress beside it is gone on with. Two downloads of one session
  never write the same file, and one that another program is writing is an error.
- Windows does not keep every name. Where the name comes from the URI, `<>:"|?*` and dots and spaces at the end become
  `_`, and `_` is put before the name of a device such as `NUL` or `COM1.txt`: `c:x` would leave `dir` for the disk
  `c:`, and `file:x` would write into a hidden stream of `file`. An `out` or `incomplete-suffix` that would need such a
  change is refused. Names that differ in case alone are one name there.
- A wrong checksum is an error, and the file is removed. When several servers had a share in it, it is not known whose
  was wrong. So the file is fetched again from one server alone, one that gave nothing before if there is any, and a
  server that alone gives a wrong file is not asked again. This goes on until the file is right or no server is left.
- Progress is kept in a small text file for each download: the URIs as they were given, with a password if they have
  one, the length, what identifies the file at each server, and which parts are written. It is written every few
  seconds and at a stop, to a new file that then takes the old one's place, and lists only what was written to the
  disk before. On Unix only its owner can read it (mode 0600); on Windows it can be read by whoever can read its
  directory. It goes when the file is finished.
- Progress is noted by the deciding thread and written by another, which can come late. So each note has a number, and
  one is dropped when a newer one is written already, or when the file was started again after it was taken: it would
  claim parts that are gone.
- To go on, the length and the identification have to be the ones noted. Without a checksum, a server that had an
  identification noted has to show that first, before any other is asked. Otherwise the file starts from the beginning.
- A full disk is an error at once, for all files on it, those that wait included, and nothing is tried again. On
  Windows disks are told apart by the letter or the network share that a directory leads to. One without a letter,
  mounted in a folder, passes for the disk that folder is on.
- Windows refuses to rename or remove a file that another program has open, as virus scanners do for a moment with
  every new file. So both are tried again for a second. A finished file is closed before its download is reported
  complete, since Windows runs no program that is still open for writing. An unfinished file is locked, which on
  Windows keeps other programs from reading it too.

## Limits

- Each connection carries one transfer over HTTP/1.1: parts of one file over one HTTP/2 connection share its window,
  so they gain nothing over a single request. It is used again for the next request once its answer was read to the end.
- Compressed answers are not asked for, since parts of a compressed answer cannot be put together.
- A file that changes at a server which identifies it by nothing, and keeps its length, is not noticed without a
  checksum.
- TLS is rustls with ring, which has no key exchange that withstands quantum computers. The providers that have one need
  more tools to build for static musl, or recent processors.
- On Windows, the first write behind a gap waits until the gap is filled with zeros, and the other connections of the
  file wait with it. On a fast SSD that takes about 0.2 seconds for each GiB, on a slower disk longer. Files with
  gaps (sparse files) would need unsafe code, which the library has only in its C interface.
- It is tested on Linux and Windows 10 on x86-64, and on macOS 15 on Apple silicon.

## The Parts of the Program

| File | Type | What it does |
| --- | --- | --- |
| `src/session.rs` | `Session` | decides: starts downloads, opens and ends connections, judges answers, measures speeds |
| `src/parts.rs` | `Parts` | which part of a file a connection takes, where parts are cut and when one is raced; no I/O |
| `src/host.rs` | `Host` | what is known of a server over all files: limit, waits, speed, delay; no I/O |
| `src/download.rs` | `Download`, `Source` | the state of one file, and of each server for that file |
| `src/connection.rs` | `Job`, `Control` | the thread of one connection, and the lock it shares with the deciding thread |
| `src/store.rs` | `Target`, `Store`, `State`, `Snapshot` | names, the file written to, its progress, the checksum and the final name |
| `src/speed.rs` | `Meter`, `Throttle` | measured speeds, and speed limits |
| `src/agent.rs` | | the HTTP client: certificates, proxies, timeouts |
| `src/options.rs` | `Options` | reads options from text |
| `src/error.rs` | `Error`, `Code` | error codes and messages |
| `src/capi.rs`, `include/aria2l.h` | | the C interface, with the feature `capi` |

| Constant | Value | What it governs |
| --- | --- | --- |
| `TICK` | 50 ms | how often speeds are measured and waits looked at |
| `ONCE` | 250 ms | how long `run(RunMode::Once)` takes |
| `SAVE_EVERY` | 3 s | how often progress is written |
| `SMALLEST_PART` | 256 KiB | the smallest part; also the amount of data that starts the count of failures anew |
| `MIN_GAIN` | 1 s | what a cut below `min-split-size` has to save |
| `SILENT` | 2 s | without data for this long, a connection counts as silent when parts are planned |
| `UNANSWERED` | 3 s | how long the first request for a file waits before another server is asked |
| `SLOW_FACTOR`, `SLOW_TIME` | 10, 10 s | how much slower than others, and for how long, before a connection is replaced |
| `SLOW_WAIT` | 30 s | how long a slow server is then left alone if there is another |
| `MOST_RESTARTS` | 3 | how often a file that changes at its only server is started again |
| `MOST_CHECKS` | 16 | whole files checked and flushed at once |
| `MOST_UNCHECKED` | 64 | whole files not checked yet at which no further download is started |
| `WINDOW`, `FIRST` | 2 s, 300 ms | the time a measured speed is averaged over, and when the first is told |
| `FAILED_WAIT`, `REFUSED_WAIT` | 250 ms, 1 s | the first wait after a failure and after a refusal; doubled each time |
| `LONGEST_WAIT` | 30 s | the longest of those waits |
| `QUIET` | 10 s | after this long without a refusal, a server's limit goes up by one |
| `SPEED_AGE` | 60 s | how long a measured speed is believed |
| `USUAL_SIZE` | 1 MiB | the size servers are compared by while a length is not known |
| `MEASURABLE` | 64 KiB | what a short connection has to have received for its speed to count |
| `BUFFER` | 128 KiB | what a connection reads at once |
| `IDLE_CONNECTIONS` | 64 | connections kept open for a next request |
| `MOST_NAMES` | 9999 | names tried for a file whose name is taken |
| `PATIENCE` | 1 s | how long renaming and removing are tried again on Windows |
