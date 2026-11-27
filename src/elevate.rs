//! Administrator rights: a command started without them relaunches itself behind a UAC prompt
//! and passes on the output and the exit code of the elevated run.
//!
//! The elevated process is started with `--elevated <stdin> <stdout> <stderr>` in front of the original
//! arguments. Each of the three is the name of a pipe to use in place of that stream, or `-`.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{FromRawHandle, IntoRawHandle};
use std::ptr::{null, null_mut};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND, SECURITY_IDENTIFICATION};
use windows_sys::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, GetExitCodeProcess, OpenProcessToken, WaitForSingleObject, INFINITE};
use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::util::{code, quote_arg, wide, Error, Result};

const NO_PIPE: &str = "-";

/// True when this process has administrator rights.
pub fn is_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut size = 0;
        let read = GetTokenInformation(token, TokenElevation, &mut elevation as *mut _ as _, std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut size);
        CloseHandle(token);
        read != 0 && elevation.TokenIsElevated != 0
    }
}

/// In the elevated process: replaces the standard streams with the pipes named on the command line.
pub fn attach(stdin: &str, stdout: &str, stderr: &str) {
    for (name, stream, write) in [(stdin, STD_INPUT_HANDLE, false), (stdout, STD_OUTPUT_HANDLE, true), (stderr, STD_ERROR_HANDLE, true)] {
        if name == NO_PIPE || name.contains(['\\', '/']) {
            continue;
        }
        // the other end may identify this process but not act with its rights
        let opened = OpenOptions::new().read(!write).write(write).security_qos_flags(SECURITY_IDENTIFICATION).open(format!(r"\\.\pipe\{name}"));
        if let Ok(pipe) = opened {
            unsafe { SetStdHandle(stream, pipe.into_raw_handle() as HANDLE) };
        }
    }
}

fn create_pipe(name: &str, access: u32) -> Result<HANDLE> {
    let handle = unsafe {
        CreateNamedPipeW(
            wide(format!(r"\\.\pipe\{name}")).as_ptr(),
            access | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            4096,
            4096,
            0,
            null(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(Error::last("Failed to create a pipe."));
    }
    Ok(handle)
}

/// Waits for the elevated process to open its end of the pipe.
fn connect(pipe: usize) -> Option<File> {
    let pipe = pipe as HANDLE;
    let connected = unsafe { ConnectNamedPipe(pipe, null_mut()) } != 0 || unsafe { GetLastError() } == code::PIPE_CONNECTED;
    connected.then(|| unsafe { File::from_raw_handle(pipe as _) })
}

/// Runs this executable again as administrator with the same arguments (UAC prompt), forwards its output,
/// and returns its exit code. `input` is what the elevated process reads from its standard input.
pub fn relaunch(arguments: &[String], input: Option<String>) -> Result<i32> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    let tag = format!("winsv-{}-{nanos:08x}", unsafe { GetCurrentProcessId() });
    let (in_name, out_name, err_name) = (format!("{tag}-in"), format!("{tag}-out"), format!("{tag}-err"));

    let out_pipe = create_pipe(&out_name, PIPE_ACCESS_INBOUND)? as usize;
    let err_pipe = create_pipe(&err_name, PIPE_ACCESS_INBOUND)? as usize;
    let in_pipe = match &input {
        Some(_) => Some(create_pipe(&in_name, PIPE_ACCESS_OUTBOUND)? as usize),
        None => None,
    };

    let mut parameters = format!("--elevated {} {out_name} {err_name}", if input.is_some() { &in_name } else { NO_PIPE });
    for argument in arguments {
        parameters.push(' ');
        parameters.push_str(&quote_arg(argument));
    }

    let exe = wide(std::env::current_exe().map_err(|e| Error::config(format!("Cannot locate the executable: {e}")))?);
    let directory = std::env::current_dir().ok().map(wide);
    let verb = wide("runas");
    let parameters = wide(parameters);
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = exe.as_ptr();
    info.lpParameters = parameters.as_ptr();
    info.lpDirectory = directory.as_ref().map_or(null(), |d| d.as_ptr());
    info.nShow = SW_HIDE as i32;
    if unsafe { ShellExecuteExW(&mut info) } == 0 || info.hProcess.is_null() {
        // 1223 when the prompt is declined
        return Err(Error::last("Administrator rights are required."));
    }

    let (done, finished) = channel();
    for (pipe, to_stdout) in [(out_pipe, true), (err_pipe, false)] {
        let done = done.clone();
        std::thread::spawn(move || {
            if let Some(mut pipe) = connect(pipe) {
                let _ = if to_stdout {
                    std::io::copy(&mut pipe, &mut std::io::stdout()).and_then(|_| std::io::stdout().flush())
                } else {
                    std::io::copy(&mut pipe, &mut std::io::stderr()).and_then(|_| std::io::stderr().flush())
                };
            }
            let _ = done.send(());
        });
    }
    if let (Some(pipe), Some(text)) = (in_pipe, input) {
        std::thread::spawn(move || {
            if let Some(mut pipe) = connect(pipe) {
                let _ = pipe.write_all(format!("{text}\n").as_bytes());
            }
        });
    }

    let mut exit_code = 1u32;
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        GetExitCodeProcess(info.hProcess, &mut exit_code);
        CloseHandle(info.hProcess);
    }
    // the pipes close when the process ends; a process that never opened them is not waited for
    let deadline = Instant::now() + Duration::from_secs(3);
    for _ in 0..2 {
        if finished.recv_timeout(deadline.saturating_duration_since(Instant::now())).is_err() {
            break;
        }
    }
    Ok(exit_code as i32)
}
