//! Process and HTTP helpers shared by the engine supervisor and the service
//! supervisors (sidecar + proxy).
//!
//! Everything here is about doing the dangerous parts of process management
//! exactly once, safely:
//!
//! * [`spawn_owned`] puts a child in its own session/process group (`setsid`) and
//!   disables core dumps (`RLIMIT_CORE` 0) so a GPU crash does not write a
//!   ~15 GB `gpucore.<pid>` file, then redirects stdout/stderr to a log file.
//! * [`read_start_ticks`] reads `/proc/<pid>/stat` field 22 to prove pid identity
//!   across recycling; [`pid_matches`] and [`terminate`] only ever signal a
//!   process group whose identity still matches the recorded ticks.
//! * [`http_ok`] / [`http_get`] / [`is_port_busy`] are the hand-rolled HTTP
//!   readiness probes (no HTTP dependency).

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// How long a TCP connect may block before being treated as "not there".
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(200);
/// How long a single HTTP probe read may block before being abandoned.
pub const HEALTH_READ_TIMEOUT: Duration = Duration::from_secs(1);

/// Spawn `program` with `args` and `env` in its own session/process group with
/// core dumps disabled, stdout/stderr redirected to `log`. Returns the child.
///
/// The returned child is the session/process-group leader (`setsid`), so its
/// `pgid` equals its pid and [`terminate`] can signal the whole group.
pub fn spawn_owned(
    program: &str,
    args: &[String],
    env: &[(String, String)],
    workdir: Option<&Path>,
    log: std::fs::File,
) -> std::io::Result<std::process::Child> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    if let Some(wd) = workdir {
        cmd.current_dir(wd);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    // SAFETY: `pre_exec` must be `unsafe` by signature; the callback only calls
    // `setsid` (new session/process group so we can signal the whole group) and
    // `setrlimit` (disable core dumps). Both are async-signal-safe and
    // memory-safe; errors propagate to `spawn`.
    unsafe {
        cmd.pre_exec(pre_exec_owned);
    }
    cmd.spawn()
}

/// The `pre_exec` callback for [`spawn_owned`]: new session, no core dumps.
fn pre_exec_owned() -> std::io::Result<()> {
    // SAFETY: only async-signal-safe, memory-safe libc calls (`setsid`, `setrlimit`).
    unsafe {
        if libc::setsid() == -1 {
            return Err(std::io::Error::last_os_error());
        }
        let rl = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::setrlimit(libc::RLIMIT_CORE, &rl) == -1 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Read `/proc/<pid>/stat` field 22 (start time in clock ticks), used to prove
/// pid identity. Returns `None` if the process is gone, unreadable, or already a
/// zombie/dead (those retain their `starttime`, so they must be excluded to avoid
/// treating an exited child as still running).
pub fn read_start_ticks(pid: u32) -> Option<i64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let rest = stat.get(close + 1..)?;
    let mut it = rest.split_whitespace();
    // After the comm field: [0]=state(3) .. [18]=itrealvalue(21), [19]=starttime(22).
    let state = it.next()?.chars().next()?;
    if state == 'Z' || state == 'X' {
        return None;
    }
    for _ in 0..18 {
        it.next()?;
    }
    let ticks = it.next()?;
    ticks.parse::<i64>().ok()
}

/// Whether the process at `pid` still has the recorded `start_ticks` (i.e. has
/// not been recycled since we spawned it).
pub fn pid_matches(pid: u32, start_ticks: Option<i64>) -> bool {
    match start_ticks {
        None => false,
        Some(t) => match read_start_ticks(pid) {
            Some(current) => current == t,
            None => false,
        },
    }
}

// SAFETY: `killpg(2)` with a numeric pgid and signal is always memory-safe; the
// return value only reports whether a process in the group was signalled.
/// Signal the whole process group `pgid`.
pub fn kill_group(pgid: u32, sig: i32) {
    unsafe {
        libc::killpg(pgid as libc::pid_t, sig);
    }
}

// SAFETY: `waitpid(2)` with WNOHANG is a non-blocking, memory-safe reap of the
// given child; we ignore the status because the run row already records it.
/// Reap (without blocking) the direct child `pid`, if it is still our child.
pub fn reap(pid: u32) {
    unsafe {
        let mut status: libc::c_int = 0;
        libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG);
    }
}

/// SIGTERM the process group, wait up to `grace`, then SIGKILL — only while the
/// leader's pid + start-ticks identity still matches (a recycled pid or a
/// process we did not start is never signalled).
pub fn terminate(pid: u32, pgid: u32, start_ticks: Option<i64>, grace: Duration) {
    if !pid_matches(pid, start_ticks) {
        return;
    }
    kill_group(pgid, libc::SIGTERM);

    let deadline = Instant::now() + grace;
    loop {
        // The leader's identity is the authority: once it no longer matches
        // (gone, or a recycled pid we must not signal), stop signalling.
        if !pid_matches(pid, start_ticks) {
            break;
        }
        if Instant::now() >= deadline {
            kill_group(pgid, libc::SIGKILL);
            for _ in 0..20 {
                if !pid_matches(pid, start_ticks) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    // Reap the direct child (we are its parent) so no zombie is left behind.
    reap(pid);
}

/// Whether an exit status was a normal exit (code) or a signal.
pub fn exit_reason(status: ExitStatus) -> String {
    match status.code() {
        Some(c) => format!("exit code {c}"),
        None => match status.signal() {
            Some(s) => format!("signal {s}"),
            None => "abnormal exit".to_string(),
        },
    }
}

/// Last `n` lines of a file, joined; empty string on any read failure.
pub fn tail_of(path: &Path, n: usize) -> String {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return String::new(),
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// A bare program name (no path separator) is resolved via `$PATH`; anything
/// with a separator is treated as a path we can check for existence.
pub fn looks_like_path(program: &str) -> bool {
    program.contains('/')
}

/// Whether a TCP listener is accepting connections on `127.0.0.1:<port>`.
pub fn is_port_busy(port: u16) -> bool {
    let addr = format!("127.0.0.1:{port}");
    let addrs = match addr.to_socket_addrs() {
        Ok(a) => a,
        Err(_) => return false,
    };
    for a in addrs {
        if let Ok(stream) = TcpStream::connect_timeout(&a, CONNECT_TIMEOUT) {
            drop(stream);
            return true;
        }
    }
    false
}

/// Hand-rolled HTTP/1.1 GET to `host:port/path`; returns true iff the response
/// status is 2xx.
pub fn http_ok(host: &str, port: u16, path: &str) -> bool {
    let host_header = format!("{host}:{port}");
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n");
    let addr = format!("{host}:{port}");
    let addrs = match addr.to_socket_addrs() {
        Ok(a) => a,
        Err(_) => return false,
    };
    for a in addrs {
        let mut stream = match TcpStream::connect_timeout(&a, CONNECT_TIMEOUT) {
            Ok(s) => s,
            Err(_) => continue,
        };
        if stream.set_read_timeout(Some(HEALTH_READ_TIMEOUT)).is_err() {
            continue;
        }
        if stream.write_all(req.as_bytes()).is_err() {
            continue;
        }
        let mut resp = String::new();
        if stream.read_to_string(&mut resp).is_err() {
            continue;
        }
        return matches!(first_line_status(&resp), Some(200..=299));
    }
    false
}

/// Hand-rolled HTTP/1.1 GET to an `http://host:port/path` URL; returns the body
/// on a 2xx response and `None` on any failure (connection refused, timeout, or
/// a non-2xx status).
pub fn http_get(url: &str) -> Option<String> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().ok()?),
        None => (authority.to_string(), 80),
    };
    let host_header = format!("{host}:{port}");
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n");
    let addrs = format!("{host}:{port}").to_socket_addrs().ok()?;
    for a in addrs {
        let mut stream = TcpStream::connect_timeout(&a, CONNECT_TIMEOUT).ok()?;
        if stream.set_read_timeout(Some(HEALTH_READ_TIMEOUT)).is_err() {
            continue;
        }
        if stream.write_all(req.as_bytes()).is_err() {
            continue;
        }
        let mut resp = String::new();
        if stream.read_to_string(&mut resp).is_err() {
            continue;
        }
        if !matches!(first_line_status(&resp), Some(200..=299)) {
            return None;
        }
        return Some(
            resp.split_once("\r\n\r\n")
                .map(|(_, body)| body.to_string())
                .unwrap_or_default(),
        );
    }
    None
}

/// Parse the status code from the first line of an HTTP response ("HTTP/1.1 200 OK").
fn first_line_status(resp: &str) -> Option<u16> {
    let first = resp.lines().next()?;
    let mut parts = first.split_whitespace();
    let _version = parts.next()?;
    let code = parts.next()?;
    code.parse::<u16>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn looks_like_path_detects_separator() {
        assert!(!looks_like_path("llama-server"));
        assert!(looks_like_path("/usr/bin/llama-server"));
        assert!(looks_like_path("./llama-server"));
    }

    #[test]
    fn first_line_status_parses() {
        assert_eq!(first_line_status("HTTP/1.1 200 OK\r\n"), Some(200));
        assert_eq!(
            first_line_status("HTTP/1.1 503 Service Unavailable\r\n"),
            Some(503)
        );
        assert_eq!(first_line_status("garbage"), None);
    }

    #[test]
    fn http_get_returns_body_on_2xx() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut s = match conn {
                    Ok(s) => s,
                    Err(_) => return,
                };
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
                );
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        let body = http_get(&format!("http://127.0.0.1:{port}/v1/models")).unwrap();
        assert_eq!(body, "hello");
    }
}
