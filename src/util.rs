//! Small helpers shared by every module: wide strings, errors, console output, local time.

use std::ffi::OsStr;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;

use windows_sys::Win32::Foundation::{GetLastError, FILETIME, SYSTEMTIME};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToFileTime};

/// Win32 error codes used as exit codes. The npm package decides on these, never on text.
pub mod code {
    /// Bad command line or unreadable configuration (WinSW uses -1 as well).
    pub const FAILURE: i32 = -1;
    pub const ACCESS_DENIED: u32 = 5;
    pub const CALL_NOT_IMPLEMENTED: u32 = 120;
    pub const PIPE_CONNECTED: u32 = 535;
    pub const DEPENDENT_SERVICES_RUNNING: u32 = 1051;
    pub const INVALID_SERVICE_CONTROL: u32 = 1052;
    pub const SERVICE_ALREADY_RUNNING: u32 = 1056;
    pub const SERVICE_DOES_NOT_EXIST: u32 = 1060;
    pub const SERVICE_CANNOT_ACCEPT_CTRL: u32 = 1061;
    pub const SERVICE_NOT_ACTIVE: u32 = 1062;
    pub const FAILED_SERVICE_CONTROLLER_CONNECT: u32 = 1063;
    pub const SERVICE_MARKED_FOR_DELETE: u32 = 1072;
}

/// NUL terminated UTF-16, as the Windows API wants its strings.
pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// An error that ends the command: `code` becomes the exit code of the process.
#[derive(Debug)]
pub struct Error {
    pub code: i32,
    pub message: String,
    /// Windows refused the call for lack of rights: the command may succeed as administrator.
    /// Not set when 5 is only the exit code a service or its program reported.
    pub denied: bool,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(code: i32, message: impl Into<String>) -> Error {
        Error { code, message: message.into(), denied: false }
    }

    /// A problem with the configuration file or the command line.
    pub fn config(message: impl Into<String>) -> Error {
        Error::new(code::FAILURE, message)
    }

    /// The last Win32 error of this thread, with what was being attempted.
    pub fn last(context: &str) -> Error {
        Error::win32(unsafe { GetLastError() }, context)
    }

    pub fn win32(code: u32, context: &str) -> Error {
        Error { denied: code == code::ACCESS_DENIED, ..Error::new(code as i32, format!("{context} {}", os_message(code))) }
    }
}

/// The system's text for a Win32 error code.
pub fn os_message(code: u32) -> String {
    std::io::Error::from_raw_os_error(code as i32).to_string()
}

/// Prints a line on standard output. Never panics: the output may be closed or missing
/// (a process started by the service has no usable handles).
pub fn out(text: &str) {
    let mut stream = std::io::stdout();
    let _ = writeln!(stream, "{text}");
    let _ = stream.flush();
}

/// Prints a line on standard error, see `out`.
pub fn err(text: &str) {
    let mut stream = std::io::stderr();
    let _ = writeln!(stream, "{text}");
    let _ = stream.flush();
}

/// Quotes one argument the way the Windows C runtime parses a command line.
pub fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains(|c: char| c.is_whitespace() || c == '"') {
        return arg.to_string();
    }
    let mut quoted = String::from('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                // backslashes before a quote are doubled, then the quote is escaped
                quoted.extend(std::iter::repeat('\\').take(backslashes + 1));
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        quoted.push(c);
    }
    // backslashes before the closing quote are doubled
    quoted.extend(std::iter::repeat('\\').take(backslashes));
    quoted.push('"');
    quoted
}

/// Replaces `%NAME%` with the value of the environment variable, like ExpandEnvironmentStrings:
/// unknown names are left as they are.
pub fn expand_env(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        result.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('%') else {
            result.push('%');
            rest = after;
            break;
        };
        let name = &after[..end];
        match (!name.is_empty()).then(|| std::env::var(name).ok()).flatten() {
            Some(value) => {
                result.push_str(&value);
                rest = &after[end + 1..];
            }
            None => {
                result.push('%');
                rest = after;
            }
        }
    }
    result.push_str(rest);
    result
}

/// The local date and time.
pub fn now() -> SYSTEMTIME {
    let mut time: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut time) };
    time
}

/// A date as 100 ns ticks, to do arithmetic on it.
pub fn to_ticks(time: &SYSTEMTIME) -> u64 {
    let mut file_time = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    unsafe { SystemTimeToFileTime(time, &mut file_time) };
    ((file_time.dwHighDateTime as u64) << 32) | file_time.dwLowDateTime as u64
}

pub fn from_ticks(ticks: u64) -> SYSTEMTIME {
    let file_time = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut time: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { FileTimeToSystemTime(&file_time, &mut time) };
    time
}

pub const TICKS_PER_SECOND: u64 = 10_000_000;
pub const TICKS_PER_DAY: u64 = 24 * 60 * 60 * TICKS_PER_SECOND;

/// Formats a date with the subset of the .NET custom format strings used in log file names:
/// `yyyy yy MM M dd d HH H mm m ss s fff`, quoted literals, anything else as is.
pub fn format_date(pattern: &str, time: &SYSTEMTIME) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut result = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let mut run = 1;
        while i + run < chars.len() && chars[i + run] == c {
            run += 1;
        }
        let number = |value: u16, result: &mut String| {
            if run >= 2 {
                result.push_str(&format!("{value:02}"));
            } else {
                result.push_str(&value.to_string());
            }
        };
        match c {
            'y' if run <= 2 => result.push_str(&format!("{:02}", time.wYear % 100)),
            'y' => result.push_str(&format!("{:0width$}", time.wYear, width = run)),
            'M' => number(time.wMonth, &mut result),
            'd' => number(time.wDay, &mut result),
            'H' => number(time.wHour, &mut result),
            'h' => number(if time.wHour % 12 == 0 { 12 } else { time.wHour % 12 }, &mut result),
            'm' => number(time.wMinute, &mut result),
            's' => number(time.wSecond, &mut result),
            'f' => {
                let millis = format!("{:03}", time.wMilliseconds);
                result.push_str(&millis[..run.min(3)]);
            }
            '\'' | '"' => {
                // quoted literal, up to the matching quote
                let mut j = i + 1;
                while j < chars.len() && chars[j] != c {
                    result.push(chars[j]);
                    j += 1;
                }
                i = j + 1;
                continue;
            }
            '\\' if i + 1 < chars.len() => {
                result.push(chars[i + 1]);
                i += 2;
                continue;
            }
            _ => result.extend(std::iter::repeat(c).take(run)),
        }
        i += run;
    }
    result
}

/// `2026-11-27T10:15:30.123`, the time stamp of the wrapper log.
pub fn timestamp() -> String {
    format_date("yyyy-MM-ddTHH:mm:ss.fff", &now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_refusal_of_windows_asks_for_elevation() {
        assert!(Error::win32(code::ACCESS_DENIED, "Failed to open the service.").denied);
        assert!(!Error::win32(code::SERVICE_DOES_NOT_EXIST, "Failed to open the service.").denied);
        // the same number as the exit code of a service says nothing about the rights of this process
        assert!(!Error::new(code::ACCESS_DENIED as i32, "Failed to start the service.").denied);
    }

    #[test]
    fn quoting() {
        assert_eq!(quote_arg("plain"), "plain");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg("two words"), "\"two words\"");
        assert_eq!(quote_arg("say \"hi\""), "\"say \\\"hi\\\"\"");
        assert_eq!(quote_arg("C:\\dir with space\\"), "\"C:\\dir with space\\\\\"");
    }

    #[test]
    fn environment_references() {
        std::env::set_var("WINSV_TEST_VALUE", "there");
        assert_eq!(expand_env("hi %WINSV_TEST_VALUE%!"), "hi there!");
        assert_eq!(expand_env("%winsv_test_value%%WINSV_TEST_VALUE%"), "therethere");
        assert_eq!(expand_env("100% sure"), "100% sure");
        assert_eq!(expand_env("%WINSV_NO_SUCH_VALUE% and %WINSV_TEST_VALUE%"), "%WINSV_NO_SUCH_VALUE% and there");
        assert_eq!(expand_env("%%"), "%%");
    }

    #[test]
    fn dates() {
        let mut time: SYSTEMTIME = unsafe { std::mem::zeroed() };
        time.wYear = 2026;
        time.wMonth = 3;
        time.wDay = 7;
        time.wHour = 15;
        time.wMinute = 4;
        time.wSecond = 9;
        time.wMilliseconds = 42;
        assert_eq!(format_date("yyyyMMdd", &time), "20260307");
        assert_eq!(format_date("yy-M-d HH:mm:ss.fff", &time), "26-3-7 15:04:09.042");
        assert_eq!(format_date("yyyy'T'hh", &time), "2026T03");
        assert_eq!(from_ticks(to_ticks(&time) + TICKS_PER_DAY).wDay, 8);
    }
}
