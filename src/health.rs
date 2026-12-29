//! `<healthcheck>`: asks the hosted process whether it still works.

use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use crate::config::Probe;

/// Runs the probe once. The error says why the process does not count as healthy.
pub fn check(probe: &Probe, timeout: Duration, working_directory: &Path) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    match probe {
        Probe::Tcp { address } => connect(address, deadline).map(drop),
        Probe::Http { address, host, path } => get(address, host, path, deadline),
        Probe::Command { executable, arguments } => run(executable, arguments.as_deref(), timeout, working_directory),
    }
}

fn late() -> String {
    "no answer in time".to_string()
}

fn describe(error: std::io::Error) -> String {
    match error.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => late(),
        _ => error.to_string(),
    }
}

fn connect(address: &str, deadline: Instant) -> Result<TcpStream, String> {
    let mut addresses: Vec<_> = address.to_socket_addrs().map_err(|e| format!("cannot resolve {address}: {e}"))?.collect();
    // `localhost` is ::1 first, where a refused connection takes Windows seconds: most servers listen on IPv4
    addresses.sort_by_key(|address| address.is_ipv6());
    let mut failure = format!("{address} has no address");
    for address in addresses {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(late());
        }
        match TcpStream::connect_timeout(&address, left) {
            Ok(stream) => return Ok(stream),
            Err(e) => failure = format!("cannot connect to {address}: {}", describe(e)),
        }
    }
    Err(failure)
}

fn get(address: &str, host: &str, path: &str, deadline: Instant) -> Result<(), String> {
    let mut stream = connect(address, deadline)?;
    let left = |deadline: Instant| Some(deadline.saturating_duration_since(Instant::now())).filter(|left| !left.is_zero()).ok_or_else(late);
    stream.set_write_timeout(Some(left(deadline)?)).map_err(describe)?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: winsv\r\nAccept: */*\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).map_err(describe)?;

    // only the status line is of interest
    let mut answer = Vec::new();
    let mut buffer = [0u8; 256];
    while !answer.contains(&b'\n') && answer.len() < 1024 {
        stream.set_read_timeout(Some(left(deadline)?)).map_err(describe)?;
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => answer.extend_from_slice(&buffer[..read]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(describe(e)),
        }
    }
    match status(&answer) {
        Some(200..=299) => Ok(()),
        Some(status) => Err(format!("answered with status {status}")),
        None if answer.is_empty() => Err("the connection was closed without an answer".to_string()),
        None => Err("the answer is not HTTP".to_string()),
    }
}

/// The status code of `HTTP/1.1 200 OK`.
fn status(answer: &[u8]) -> Option<u16> {
    let line = String::from_utf8_lossy(answer.split(|byte| *byte == b'\n').next()?).into_owned();
    let mut words = line.split_ascii_whitespace();
    words.next().filter(|version| version.starts_with("HTTP/"))?;
    words.next()?.parse().ok()
}

fn run(executable: &str, arguments: Option<&str>, timeout: Duration, working_directory: &Path) -> Result<(), String> {
    let mut command = Command::new(executable);
    if let Some(arguments) = arguments {
        command.raw_arg(arguments);
    }
    command.current_dir(working_directory).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = command.spawn().map_err(|e| format!("cannot start {executable}: {e}"))?;
    let millis = timeout.as_millis().min(u32::MAX as u128 - 1) as u32;
    if unsafe { WaitForSingleObject(child.as_raw_handle() as HANDLE, millis) } != WAIT_OBJECT_0 {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("{executable} did not finish in time"));
    }
    match child.wait().ok().and_then(|status| status.code()) {
        Some(0) => Ok(()),
        Some(code) => Err(format!("{executable} exited with code {code}")),
        None => Err(format!("{executable} did not report an exit code")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    const SECOND: Duration = Duration::from_secs(1);

    /// A server that answers each connection with `answer`, or keeps it open without a word when empty.
    fn serve(answer: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let mut silent = Vec::new();
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                if answer.is_empty() {
                    silent.push(stream);
                    continue;
                }
                let mut request = [0u8; 1024];
                let read = stream.read(&mut request).unwrap();
                assert!(String::from_utf8_lossy(&request[..read]).starts_with("GET /health HTTP/1.1\r\nHost: "));
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        address
    }

    fn http(address: &str) -> Result<(), String> {
        let probe = Probe::Http { address: address.to_string(), host: address.to_string(), path: "/health".into() };
        check(&probe, SECOND, Path::new("."))
    }

    #[test]
    fn http_probe() {
        assert_eq!(http(&serve("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")), Ok(()));
        assert_eq!(http(&serve("HTTP/1.1 204 No Content\r\n\r\n")), Ok(()));
        assert_eq!(http(&serve("HTTP/1.1 503 Service Unavailable\r\n\r\n")), Err("answered with status 503".into()));
        assert_eq!(http(&serve("HTTP/1.1 302 Found\r\nLocation: /\r\n\r\n")), Err("answered with status 302".into()));
        assert_eq!(http(&serve("hello\r\n")), Err("the answer is not HTTP".into()));
    }

    #[test]
    fn a_server_that_accepts_and_says_nothing_is_not_healthy() {
        let address = serve("");
        let started = Instant::now();
        assert_eq!(http(&address), Err(late()));
        assert!(started.elapsed() >= SECOND && started.elapsed() < 3 * SECOND, "{:?}", started.elapsed());
        // the port is open all the same
        assert_eq!(check(&Probe::Tcp { address }, SECOND, Path::new(".")), Ok(()));
    }

    #[test]
    fn tcp_probe() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let probe = Probe::Tcp { address: format!("localhost:{port}") };
        assert_eq!(check(&probe, 5 * SECOND, Path::new(".")), Ok(()));
        drop(listener);
        let failure = check(&probe, 5 * SECOND, Path::new(".")).unwrap_err();
        assert!(failure.starts_with("cannot connect to ") || failure == late(), "{failure}");
    }

    #[test]
    fn command_probe() {
        let command = |arguments: &str| {
            let probe = Probe::Command { executable: "cmd.exe".into(), arguments: Some(arguments.into()) };
            check(&probe, SECOND, Path::new("."))
        };
        assert_eq!(command("/c exit 0"), Ok(()));
        assert_eq!(command("/c exit 3"), Err("cmd.exe exited with code 3".into()));
        assert_eq!(command("/c ping -n 10 127.0.0.1"), Err("cmd.exe did not finish in time".into()));
        let missing = Probe::Command { executable: "no-such-program.exe".into(), arguments: None };
        assert!(check(&missing, SECOND, Path::new(".")).unwrap_err().starts_with("cannot start no-such-program.exe"));
    }
}
