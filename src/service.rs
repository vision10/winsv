//! Service mode: this executable was started by the service control manager and hosts the configured process.

use std::fs::OpenOptions;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Console::{AllocConsole, GenerateConsoleCtrlEvent, GetConsoleProcessList, SetConsoleCtrlHandler, SetConsoleOutputCP, CTRL_C_EVENT};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Services::*;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentProcessId, OpenProcess, SetEvent, TerminateProcess, WaitForMultipleObjects,
    WaitForSingleObject, INFINITE, PROCESS_TERMINATE,
};

use crate::config::{Config, Hook, LogMode};
use crate::logs::{pump, Sink};
use crate::util::{wide, Error, Result};
use crate::{scm, wlog};

static CONFIG: OnceLock<Config> = OnceLock::new();
static STATUS_HANDLE: AtomicUsize = AtomicUsize::new(0);
static STOP_EVENT: AtomicUsize = AtomicUsize::new(0);
static CHECKPOINT: AtomicU32 = AtomicU32::new(0);

/// How long the service control manager is told to wait for the next progress report.
const WAIT_HINT_MS: u32 = 15_000;

/// Connects to the service control manager and runs the service until it stops.
/// Fails with error 1063 when this process was not started as a service.
pub fn run(config: Config) -> Result<()> {
    let name = wide(&config.id);
    let _ = CONFIG.set(config);
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: name.as_ptr() as *mut u16, lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW { lpServiceName: null_mut(), lpServiceProc: None },
    ];
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return Err(Error::last("Failed to connect to the service control manager."));
    }
    Ok(())
}

fn set_status(state: u32, exit_code: u32) {
    let config = CONFIG.get().expect("service mode");
    let pending = state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING;
    let accepted = if state != SERVICE_RUNNING {
        0
    } else if config.preshutdown {
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_PRESHUTDOWN
    } else {
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
    };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accepted,
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: if pending { CHECKPOINT.fetch_add(1, Ordering::SeqCst) + 1 } else { 0 },
        dwWaitHint: if pending { WAIT_HINT_MS } else { 0 },
    };
    unsafe { SetServiceStatus(STATUS_HANDLE.load(Ordering::SeqCst) as SERVICE_STATUS_HANDLE, &status) };
}

/// Called by the service control manager, on its own thread, with requests for the service.
unsafe extern "system" fn control_handler(control: u32, _event: u32, _data: *mut core::ffi::c_void, _context: *mut core::ffi::c_void) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN | SERVICE_CONTROL_PRESHUTDOWN => {
            set_status(SERVICE_STOP_PENDING, 0);
            SetEvent(STOP_EVENT.load(Ordering::SeqCst) as HANDLE);
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => crate::util::code::CALL_NOT_IMPLEMENTED,
    }
}

/// The wrapper shares its console with the hosted process and must survive the Ctrl+C it sends to it.
unsafe extern "system" fn ignore_console_event(_event: u32) -> i32 {
    1
}

unsafe extern "system" fn service_main(_count: u32, _arguments: *mut *mut u16) {
    let config = CONFIG.get().expect("service mode");
    let handle = RegisterServiceCtrlHandlerExW(wide(&config.id).as_ptr(), Some(control_handler), null());
    if handle.is_null() {
        wlog::error(&Error::last("Failed to register the service control handler.").message);
        return;
    }
    STATUS_HANDLE.store(handle as usize, Ordering::SeqCst);
    STOP_EVENT.store(CreateEventW(null(), 1, 0, null()) as usize, Ordering::SeqCst);
    set_status(SERVICE_START_PENDING, 0);

    let exit_code = serve(config);
    set_status(SERVICE_STOPPED, exit_code);
}

/// Runs the hosted process until the service is stopped. Returns the exit code reported with the stopped
/// state; does not return when the process dies by itself with an error (see `crashed`).
fn serve(config: &Config) -> u32 {
    wlog::debug("Starting in service mode.");
    scm::auto_refresh(config);

    unsafe {
        // The console is what carries Ctrl+C to the hosted process. It is created before this process
        // enters the job below, so that the console host is not counted as part of the service.
        AllocConsole();
        SetConsoleOutputCP(65001);
        SetConsoleCtrlHandler(Some(ignore_console_event), 1);
        // "ignore Ctrl+C" is inherited by child processes: make sure it is off
        SetConsoleCtrlHandler(None, 0);
    }
    let job = create_job(config.keep_detached);

    if let Err(e) = std::env::set_current_dir(&config.working_directory) {
        wlog::error(&format!("Cannot use the working directory {}: {e}", config.working_directory.display()));
        return e.raw_os_error().unwrap_or(1) as u32;
    }
    if let Err(e) = std::fs::create_dir_all(&config.log_dir) {
        wlog::error(&format!("Cannot create the log folder {}: {e}", config.log_dir.display()));
    }

    if let Some(hook) = &config.prestart {
        run_hook("Pre-start", hook, config, SERVICE_START_PENDING);
    }

    wlog::info(&format!("Starting {} {}", config.executable, config.arguments));
    let (done, finished) = channel();
    let (mut child, pumps) = match spawn_main(config, done) {
        Ok(started) => started,
        Err(e) => {
            wlog::error(&format!("Failed to start {}: {e}", config.executable));
            return e.raw_os_error().unwrap_or(1).max(1) as u32;
        }
    };
    wlog::info(&format!("Started process {}.", child.id()));
    // for the processes run later on: <stopexecutable> and the hooks can tell which process to act on
    std::env::set_var("SERVICE_PID", child.id().to_string());

    if let Some(hook) = &config.poststart {
        run_hook("Post-start", hook, config, SERVICE_START_PENDING);
    }

    set_status(SERVICE_RUNNING, 0);
    wlog::info("Service started successfully.");

    let handles = [STOP_EVENT.load(Ordering::SeqCst) as HANDLE, child.as_raw_handle() as HANDLE];
    let signalled = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
    if signalled == WAIT_OBJECT_0 + 1 {
        let exit_code = child.wait().ok().and_then(|status| status.code()).unwrap_or(1);
        wlog::warn(&format!("Child process {} finished with code {exit_code}.", child.id()));
        kill_others(job, config.keep_detached);
        wait_for_pumps(&finished, pumps, Duration::from_secs(2));
        // the process is gone, whoever ended it: what cleans up after it runs here as well
        if let Some(hook) = &config.poststop {
            run_hook("Post-stop", hook, config, SERVICE_RUNNING);
        }
        if exit_code != 0 {
            crashed(exit_code);
        }
        // it finished in an orderly way: this is a normal stop
        return 0;
    }

    stop(config, &mut child, job);
    wait_for_pumps(&finished, pumps, Duration::from_secs(2));
    wlog::info("Service stopped successfully.");
    0
}

/// The hosted process died. The wrapper exits without reporting a clean stop, which is what makes
/// the service control manager apply the failure actions registered at install time.
fn crashed(exit_code: i32) -> ! {
    std::process::exit(exit_code)
}

/// Starts the hosted process, with its output going to the log files. Returns it with the number of log pumps.
fn spawn_main(config: &Config, done: Sender<()>) -> std::io::Result<(Child, usize)> {
    let log_out = config.log != LogMode::None && !config.out_file_disabled;
    let log_err = config.log != LogMode::None && !config.err_file_disabled;

    let mut command = Command::new(&config.executable);
    if !config.arguments.is_empty() {
        command.raw_arg(&config.arguments);
    }
    command
        .current_dir(&config.working_directory)
        .stdin(Stdio::null())
        .stdout(if log_out { Stdio::piped() } else { Stdio::null() })
        .stderr(if log_err { Stdio::piped() } else { Stdio::null() });
    if let Some(priority) = config.priority {
        command.creation_flags(priority);
    }
    let mut child = command.spawn()?;

    let sink = |extension: &str| Arc::new(Mutex::new(Sink::open(&config.log_dir, &config.base_name, extension, &config.log, &config.log_options)));
    let mut pumps = 0;
    let mut shared = None;
    if let Some(stdout) = child.stdout.take() {
        let out = sink(&config.out_file_pattern);
        shared = config.log_options.combine.then(|| out.clone());
        pump(stdout, out, done.clone());
        pumps += 1;
    }
    if let Some(stderr) = child.stderr.take() {
        // <combine>: the errors are written to the file of the output
        pump(stderr, shared.unwrap_or_else(|| sink(&config.err_file_pattern)), done);
        pumps += 1;
    }
    Ok((child, pumps))
}

/// Gives the log pumps a moment to write what is left in the pipes.
fn wait_for_pumps(finished: &Receiver<()>, pumps: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    for _ in 0..pumps {
        if finished.recv_timeout(deadline.saturating_duration_since(Instant::now())).is_err() {
            break;
        }
    }
}

/// Waits for a process, telling the service control manager every second that work is in progress.
/// Returns false when `deadline` passes first.
fn wait_pending(process: HANDLE, state: u32, deadline: Option<Instant>) -> bool {
    loop {
        let wait = match deadline {
            Some(deadline) => deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(1)),
            None => Duration::from_secs(1),
        };
        if unsafe { WaitForSingleObject(process, wait.as_millis() as u32) } == WAIT_OBJECT_0 {
            return true;
        }
        set_status(state, 0);
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return false;
        }
    }
}

/// Asks the hosted process to finish, kills it and what it started when it takes longer than `<stoptimeout>`.
fn stop(config: &Config, child: &mut Child, job: HANDLE) {
    if let Some(hook) = &config.prestop {
        run_hook("Pre-stop", hook, config, SERVICE_STOP_PENDING);
    }

    wlog::info(&format!("Stopping {}", config.id));
    let deadline = Instant::now() + Duration::from_millis(config.stop_timeout_ms as u64);
    let process = child.as_raw_handle() as HANDLE;

    if config.stop_executable.is_some() || config.stop_arguments.is_some() {
        // the service has its own way to be stopped: a second process tells the first one to finish
        let executable = config.stop_executable.as_deref().unwrap_or(&config.executable);
        let mut command = Command::new(executable);
        if let Some(arguments) = &config.stop_arguments {
            command.raw_arg(arguments);
        }
        command.current_dir(&config.working_directory).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        match command.spawn() {
            Ok(mut stopper) => {
                wait_pending(stopper.as_raw_handle() as HANDLE, SERVICE_STOP_PENDING, Some(deadline));
                let _ = stopper.kill();
                let _ = stopper.wait();
            }
            Err(e) => wlog::error(&format!("Failed to start the stop process {executable}: {e}")),
        }
    } else if unsafe { GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) } == 0 {
        wlog::warn(&Error::last("Failed to send Ctrl+C to the process.").message);
    }

    if wait_pending(process, SERVICE_STOP_PENDING, Some(deadline)) {
        let exit_code = child.wait().ok().and_then(|status| status.code()).unwrap_or(0);
        wlog::info(&format!("Child process {} canceled with code {exit_code}.", child.id()));
    } else {
        let _ = child.kill();
        let _ = child.wait();
        wlog::info(&format!("Child process {} did not stop in time and was terminated.", child.id()));
    }

    // what the process started received Ctrl+C as well and has until the same deadline
    while !others(job, config.keep_detached).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        set_status(SERVICE_STOP_PENDING, 0);
    }
    kill_others(job, config.keep_detached);

    if let Some(hook) = &config.poststop {
        run_hook("Post-stop", hook, config, SERVICE_STOP_PENDING);
    }
    wlog::info(&format!("Finished {}", config.id));
}

/// Runs one of the `<prestart>`, `<poststart>`, `<prestop>`, `<poststop>` processes and waits for it.
fn run_hook(name: &str, hook: &Hook, config: &Config, state: u32) {
    let output = |path: &Option<String>| match path.as_deref().filter(|p| !p.is_empty() && !p.eq_ignore_ascii_case("NUL")) {
        None => Stdio::null(),
        Some(path) => match OpenOptions::new().create(true).append(true).open(path) {
            Ok(file) => Stdio::from(file),
            Err(e) => {
                wlog::warn(&format!("Cannot write to {path}: {e}"));
                Stdio::null()
            }
        },
    };
    let mut command = Command::new(&hook.executable);
    if let Some(arguments) = &hook.arguments {
        command.raw_arg(arguments);
    }
    command
        .current_dir(&config.working_directory)
        .stdin(Stdio::null())
        .stdout(output(&hook.stdout_path))
        .stderr(output(&hook.stderr_path));
    match command.spawn() {
        Ok(mut child) => {
            wait_pending(child.as_raw_handle() as HANDLE, state, None);
            let exit_code = child.wait().ok().and_then(|status| status.code()).unwrap_or(0);
            let message = format!("{name} process {} exited with code {exit_code}.", child.id());
            if exit_code == 0 {
                wlog::info(&message);
            } else {
                wlog::warn(&message);
            }
        }
        Err(e) => wlog::error(&format!("Failed to start the {name} process {}: {e}", hook.executable)),
    }
}

/// Puts this process in a job. Everything it starts lands in the same job, which is how the whole
/// process tree is found when the service stops, and killed if the wrapper itself is.
///
/// With `keep_detached` the job only keeps track of the processes: those that detached themselves are
/// meant to outlive the service, so nothing is killed when the job is closed.
fn create_job(keep_detached: bool) -> HANDLE {
    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            wlog::warn(&Error::last("Failed to create a job object.").message);
            return job;
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        // breakaway lets `restart!` start a process that outlives the service it restarts
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        if !keep_detached {
            limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
        if SetInformationJobObject(job, JobObjectExtendedLimitInformation, &limits as *const _ as _, size) == 0
            || AssignProcessToJobObject(job, GetCurrentProcess()) == 0
        {
            wlog::warn(&Error::last("Failed to set up the job object.").message);
            CloseHandle(job);
            return null_mut();
        }
        job
    }
}

/// The processes of the job other than this one.
///
/// With `keep_detached`, only those still attached to the console of the service: a process started
/// detached (in Node.js: `spawn(..., { detached: true })` and `unref()`) is left alone.
fn others(job: HANDLE, keep_detached: bool) -> Vec<u32> {
    if job.is_null() {
        return Vec::new();
    }
    let mut attached = vec![0u32; 1024];
    let count = unsafe { GetConsoleProcessList(attached.as_mut_ptr(), attached.len() as u32) } as usize;
    attached.truncate(count.min(1024));
    // JOBOBJECT_BASIC_PROCESS_ID_LIST: two 32 bit counters, then the process ids as pointer sized integers
    const CAPACITY: usize = 1024;
    let header = 8 / std::mem::size_of::<usize>();
    let mut buffer = vec![0usize; header + CAPACITY];
    let size = (buffer.len() * std::mem::size_of::<usize>()) as u32;
    if unsafe { QueryInformationJobObject(job, JobObjectBasicProcessIdList, buffer.as_mut_ptr() as _, size, null_mut()) } == 0 {
        return Vec::new();
    }
    let listed = unsafe { *(buffer.as_ptr() as *const u32).add(1) } as usize;
    let own = unsafe { GetCurrentProcessId() };
    buffer[header..header + listed.min(CAPACITY)].iter().map(|&id| id as u32).filter(|&id| id != own && (!keep_detached || attached.contains(&id))).collect()
}

fn kill_others(job: HANDLE, keep_detached: bool) {
    for id in others(job, keep_detached) {
        unsafe {
            let process = OpenProcess(PROCESS_TERMINATE, 0, id);
            if !process.is_null() {
                TerminateProcess(process, 1);
                CloseHandle(process);
            }
        }
    }
}
