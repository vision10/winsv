//! winsv: hosts an executable as a Windows service, configured by an XML file.
//!
//! A drop-in replacement for WinSW v3 in the `win-sv` npm package: same commands, same exit codes,
//! same configuration file. `MyApp.exe` reads `MyApp.xml` from its own folder. Started without
//! arguments by the service control manager, it runs the service itself.

mod account;
mod config;
mod elevate;
mod logs;
mod scm;
mod service;
mod util;
mod wlog;

use std::env;
use std::path::{Path, PathBuf};
use std::ptr::null;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, PROCESS_INFORMATION, STARTUPINFOW,
};

use account::Credentials;
use config::Config;
use util::{code, wide, Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Install,
    Uninstall,
    Start,
    Stop,
    Restart,
    /// `restart!`: restart requested by the hosted process itself.
    SelfRestart,
    Status,
    Refresh,
}

impl Command {
    fn parse(name: &str) -> Option<Command> {
        Some(match name {
            "install" => Command::Install,
            "uninstall" => Command::Uninstall,
            "start" => Command::Start,
            "stop" => Command::Stop,
            "restart" => Command::Restart,
            "restart!" => Command::SelfRestart,
            "status" => Command::Status,
            "refresh" => Command::Refresh,
            _ => return None,
        })
    }
}

/// Options shared by the commands, as WinSW v3 spells them.
#[derive(Debug, Default)]
struct Options {
    no_elevate: bool,
    no_wait: bool,
    force: bool,
    username: Option<String>,
    password: Option<String>,
    /// `install`: also start the service.
    start: bool,
    /// `uninstall`: leave a running service running, it is removed when it stops.
    no_stop: bool,
    /// The password of the service account is the first line of the standard input.
    password_stdin: bool,
    /// Optional positional argument; defaults to `<executable name>.xml` next to the executable.
    config: Option<PathBuf>,
}

fn parse_options(args: &[String]) -> std::result::Result<Options, String> {
    let mut options = Options::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--no-elevate" => options.no_elevate = true,
            "--no-wait" => options.no_wait = true,
            "--force" => options.force = true,
            "--start" => options.start = true,
            "--no-stop" => options.no_stop = true,
            "--password-stdin" => options.password_stdin = true,
            "--user" | "--username" => {
                options.username = Some(iter.next().ok_or("--username needs a value")?.clone());
            }
            "--pass" | "--password" => {
                options.password = Some(iter.next().ok_or("--password needs a value")?.clone());
            }
            other if other.starts_with("--") => return Err(format!("Unknown option {other}")),
            other => {
                if options.config.is_some() {
                    return Err(format!("Unexpected argument {other}"));
                }
                options.config = Some(PathBuf::from(other));
            }
        }
    }
    if options.password_stdin && options.password.is_some() {
        return Err("--password and --password-stdin cannot be used together".into());
    }
    Ok(options)
}

/// The configuration file: the one given on the command line, else the file named like this
/// executable with the `.xml` extension, in the same folder (`MyApp.exe` reads `MyApp.xml`).
fn config_path(given: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = given {
        return Ok(path.to_path_buf());
    }
    let exe = env::current_exe().map_err(|e| Error::config(format!("Cannot locate the executable: {e}")))?;
    Ok(exe.with_extension("xml"))
}

fn load_config(given: Option<&Path>) -> Result<Config> {
    let path = config_path(given)?;
    if !path.is_file() {
        return Err(Error::config(format!("The configuration file could not be loaded. {} does not exist.", path.display())));
    }
    Config::load(&path).map_err(|e| Error::config(format!("The configuration file could not be loaded. {}", e.message)))
}

fn usage() -> String {
    format!(
        "winsv {}\n\
         Hosts an executable as a Windows service, configured by <service>.xml next to <service>.exe.\n\n\
         Usage: <service>.exe <command> [path-to-config] [options]\n\n\
         Commands:\n  \
           install     Installs the service.   [--start] [--username <name>] [--password <password> | --password-stdin]\n  \
           uninstall   Stops and uninstalls the service. [--no-stop] [--force]\n  \
           start       Starts the service.     [--no-wait]\n  \
           stop        Stops the service.      [--no-wait] [--force]\n  \
           restart     Stops and then starts the service. [--force]\n  \
           restart!    Restarts the service, callable from the hosted process itself.\n  \
           status      Prints the status of the service.\n  \
           refresh     Applies the configuration file to the installed service.\n\n\
         Options:\n  \
           --no-elevate       Fails instead of asking for administrator rights.\n  \
           --password-stdin   Reads the password of the service account from the standard input.\n  \
           --version          Prints the version.",
        env!("CARGO_PKG_VERSION")
    )
}

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let mut args: Vec<String> = env::args_os().skip(1).map(|arg| arg.to_string_lossy().into_owned()).collect();

    // relaunched as administrator by `elevate::relaunch`
    let mut relaunched = false;
    if args.first().map(String::as_str) == Some("--elevated") && args.len() >= 4 {
        elevate::attach(&args[1], &args[2], &args[3]);
        args.drain(..4);
        relaunched = true;
    }

    // Started by the service control manager: no argument, or only the configuration file
    // when the service was installed with one.
    match args.as_slice() {
        [] => return service_mode(None),
        [path] if Command::parse(path).is_none() && !path.starts_with('-') && Path::new(path).is_file() => {
            return service_mode(Some(Path::new(path)));
        }
        _ => {}
    }

    let name = args[0].as_str();
    match name {
        "--version" | "-V" => {
            util::out(env!("CARGO_PKG_VERSION"));
            return 0;
        }
        "--help" | "-h" | "-?" | "/?" | "help" => {
            util::out(&usage());
            return 0;
        }
        "customize" => {
            util::err("customize is specific to WinSW and not supported by winsv.");
            return code::CALL_NOT_IMPLEMENTED as i32;
        }
        _ => {}
    }
    let Some(command) = Command::parse(name) else {
        util::err(&format!("Unknown command {name}\n\n{}", usage()));
        return code::FAILURE;
    };
    let options = match parse_options(&args[1..]) {
        Ok(options) => options,
        Err(message) => {
            util::err(&message);
            return code::FAILURE;
        }
    };
    let config = match load_config(options.config.as_deref()) {
        Ok(config) => config,
        Err(e) => {
            util::err(&e.message);
            return e.code;
        }
    };
    // `status` only reads: it leaves no trace in the log
    wlog::init((command != Command::Status).then(|| config.wrapper_log()).flatten(), true);

    match execute(command, &config, &options, &args, relaunched) {
        Ok(exit_code) => exit_code,
        Err(e) => {
            wlog::error(&e.message);
            e.code
        }
    }
}

/// Runs the service. Without a service control manager on the other side, this was a person
/// starting the executable without arguments.
fn service_mode(config: Option<&Path>) -> i32 {
    let config = match load_config(config) {
        Ok(config) => config,
        Err(e) => {
            util::err(&format!("{}\n\n{}", e.message, usage()));
            return e.code;
        }
    };
    let _ = std::fs::create_dir_all(&config.log_dir);
    wlog::init(config.wrapper_log(), false);
    match service::run(config) {
        Ok(()) => 0,
        Err(e) if e.code == code::FAILED_SERVICE_CONTROLLER_CONNECT as i32 => {
            util::err(&usage());
            code::FAILURE
        }
        Err(e) => {
            wlog::error(&e.message);
            e.code
        }
    }
}

fn execute(command: Command, config: &Config, options: &Options, args: &[String], relaunched: bool) -> Result<i32> {
    if command == Command::Status {
        return scm::status(config);
    }

    if command == Command::SelfRestart {
        // refused here, where the caller can see it, rather than in the process started below
        scm::check_restart_access(config)?;
        return self_restart(options.config.as_deref()).map(|_| 0);
    }

    // What `install` needs from the person or the standard input is collected before asking
    // for administrator rights: the elevated process has neither.
    let mut forwarded = args.to_vec();
    let mut input = None;
    let credentials = match command {
        Command::Install => credentials(config, options, &mut forwarded, &mut input)?,
        _ => Credentials::default(),
    };

    // The command is simply tried: Windows decides who may do what. An account that was given rights
    // on the service needs no administrator, and nothing is asked for a command that has nothing to do.
    // Only when Windows refuses is the command run again behind a UAC prompt.
    let result = match command {
        Command::Install => scm::install(config, options.config.as_deref(), &credentials).and_then(|_| match options.start {
            true => scm::start(config, options.no_wait),
            false => Ok(()),
        }),
        Command::Uninstall => scm::uninstall(config, options.no_stop, options.force),
        Command::Start => scm::start(config, options.no_wait),
        Command::Stop => scm::stop(config, options.no_wait, options.force),
        Command::Restart => scm::restart(config, options.force),
        Command::Refresh => scm::refresh(config),
        Command::Status | Command::SelfRestart => unreachable!(),
    };
    match result {
        Err(e) if e.code == code::ACCESS_DENIED as i32 && !options.no_elevate && !relaunched && !elevate::is_elevated() => {
            elevate::relaunch(&forwarded, input)
        }
        other => other.map(|_| 0),
    }
}

/// The account the service is installed with: `<serviceaccount>` first, then the command line.
/// A password never has to be on the command line: `--password-stdin` reads it from the standard input,
/// `<prompt>console</prompt>` asks for it. Either way it reaches the elevated process through a pipe:
/// `forwarded` and `input` are updated to what that process is given.
fn credentials(config: &Config, options: &Options, forwarded: &mut Vec<String>, input: &mut Option<String>) -> Result<Credentials> {
    let account = config.account.as_ref();
    let mut username = account.and_then(|a| a.username.clone()).or_else(|| options.username.clone());
    let mut password = account.and_then(|a| a.password.clone()).or_else(|| options.password.clone());

    if options.password_stdin {
        let line = account::read_line()?;
        *input = Some(line.clone());
        password = password.or(Some(line));
    }

    let needs_password = |name: &Option<String>| name.as_deref().is_some_and(account::needs_password);
    if let Some(account) = account {
        if username.is_none() || (password.is_none() && needs_password(&username)) {
            match account.prompt.as_deref() {
                Some("console") => {
                    if username.is_none() {
                        let name = account::prompt("Username: ", false)?;
                        forwarded.extend(["--username".to_string(), name.clone()]);
                        username = Some(name);
                    }
                    if password.is_none() && needs_password(&username) {
                        let secret = account::prompt("Password: ", true)?;
                        forwarded.push("--password-stdin".to_string());
                        *input = Some(secret.clone());
                        password = Some(secret);
                    }
                }
                Some("dialog") => {
                    let (name, secret) = account::prompt_dialog(&config.label(), username.as_deref())?;
                    // a name written in the file stays: the dialog only fills in what is missing
                    if username.is_none() {
                        forwarded.extend(["--username".to_string(), name.clone()]);
                        username = Some(name);
                    }
                    if password.is_none() && needs_password(&username) {
                        forwarded.push("--password-stdin".to_string());
                        *input = Some(secret.clone());
                        password = Some(secret);
                    }
                }
                _ => {}
            }
        }
    }
    Ok(Credentials { username, password })
}

/// Starts `restart` as a process of its own and returns at once. The hosted process can call this:
/// the restart goes on after the service, and with it the caller, has been stopped.
fn self_restart(config: Option<&Path>) -> Result<()> {
    let exe = env::current_exe().map_err(|e| Error::config(format!("Cannot locate the executable: {e}")))?;
    // nobody is there to answer a UAC prompt
    let mut line = format!("\"{}\" restart --no-elevate", exe.display());
    if let Some(path) = config {
        line.push_str(&format!(" \"{}\"", path.display()));
    }
    // A new process group keeps the Ctrl+C sent to the hosted process away from it; breaking away
    // from the job keeps it alive when the service stops. Outside a job that flag may be refused.
    for flags in [CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP] {
        let mut command_line = wide(&line);
        let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
        startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let created = unsafe {
            CreateProcessW(null(), command_line.as_mut_ptr(), null(), null(), 0, flags, null(), null(), &startup, &mut process)
        };
        if created != 0 {
            unsafe {
                CloseHandle(process.hProcess);
                CloseHandle(process.hThread);
            }
            return Ok(());
        }
        if unsafe { GetLastError() } != code::ACCESS_DENIED {
            break;
        }
    }
    Err(Error::last("Failed to invoke restart."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn commands() {
        assert_eq!(Command::parse("install"), Some(Command::Install));
        assert_eq!(Command::parse("restart!"), Some(Command::SelfRestart));
        assert_eq!(Command::parse("explode"), None);
    }

    #[test]
    fn options() {
        let o = parse_options(&args(&["--no-elevate", "--no-wait", "--force"])).unwrap();
        assert!(o.no_elevate && o.no_wait && o.force);
        assert!(o.config.is_none());

        let o = parse_options(&args(&["C:\\svc\\app.xml", "--username", "corp\\bob", "--password", "two words"])).unwrap();
        assert_eq!(o.config, Some(PathBuf::from("C:\\svc\\app.xml")));
        assert_eq!(o.username.as_deref(), Some("corp\\bob"));
        assert_eq!(o.password.as_deref(), Some("two words"));

        assert!(parse_options(&args(&["--user", "bob", "--password-stdin"])).unwrap().password_stdin);
        assert!(parse_options(&args(&["--password", "x", "--password-stdin"])).is_err());
        assert!(parse_options(&args(&["--nonsense"])).is_err());
        assert!(parse_options(&args(&["--username"])).is_err());
        assert!(parse_options(&args(&["a.xml", "b.xml"])).is_err());
    }
}
