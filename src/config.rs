//! The XML configuration file, in the format of WinSW v3.

use std::path::{Path, PathBuf};

use roxmltree::{Document, Node};

use crate::util::{expand_env, Error, Result};

/// What happens to the output of the hosted process.
#[derive(Debug, Clone, PartialEq)]
pub enum LogMode {
    /// `<id>.out.log` and `<id>.err.log`, kept from one run to the next.
    Append,
    /// The same files, emptied when the service starts.
    Reset,
    /// The output is discarded.
    None,
    /// The files of the previous run are renamed to `.old` when the service starts.
    Roll,
    /// A new file when the current one grows over `threshold` bytes, `keep` old ones are kept.
    RollBySize { threshold: u64, keep: u32 },
    /// One file per period, named with the date formatted by `pattern`.
    RollByTime { pattern: String },
    /// A new file over `threshold` bytes and every day at `auto_roll_at` (seconds since midnight).
    RollBySizeTime { threshold: u64, pattern: String, auto_roll_at: Option<u32> },
}

/// Options of `<log>` that apply to every mode.
#[derive(Debug, Clone, PartialEq)]
pub struct LogOptions {
    /// `<combine>`: the error output goes to the same file as the output.
    pub combine: bool,
    /// `<timestamp>`: a date in this format is written in front of each line.
    pub timestamp: Option<String>,
    /// `<rollOnStart>`: the size based modes start a new file each time the service starts.
    pub roll_on_start: bool,
    /// `<keepFiles>` for the time based modes: older files are deleted. The size mode has its own.
    pub keep_files: Option<u32>,
    /// `<wrapper>false</wrapper>`: no `<id>.wrapper.log`.
    pub wrapper: bool,
}

impl Default for LogOptions {
    fn default() -> LogOptions {
        LogOptions { combine: false, timestamp: None, roll_on_start: false, keep_files: None, wrapper: true }
    }
}

/// A process run before or after the service starts or stops.
#[derive(Debug, Clone, PartialEq)]
pub struct Hook {
    pub executable: String,
    pub arguments: Option<String>,
    pub stdout_path: Option<String>,
    pub stderr_path: Option<String>,
}

/// `<serviceaccount>`
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Account {
    pub username: Option<String>,
    pub password: Option<String>,
    /// `dialog` or `console`: how to ask for what is missing.
    pub prompt: Option<String>,
    /// `<allowservicelogon>false</allowservicelogon>`: the account is not given the right to log on
    /// as a service at install time (it has it already, or a policy manages it).
    pub allow_service_logon: bool,
}

/// How `<healthcheck>` asks the hosted process whether it still works.
#[derive(Debug, Clone, PartialEq)]
pub enum Probe {
    /// `<tcp>`: a connection to `address` (host:port) is accepted.
    Tcp { address: String },
    /// `<url>`: a GET of `path` on `address` is answered with a 2xx status. `host` is the Host header.
    Http { address: String, host: String, path: String },
    /// `<executable>`: the command ends with exit code 0.
    Command { executable: String, arguments: Option<String> },
}

/// `<healthcheck>`: the process is stopped, as a failure, when the probe fails `failures` times in a row.
#[derive(Debug, Clone, PartialEq)]
pub struct HealthCheck {
    pub probe: Probe,
    pub interval_ms: u32,
    pub timeout_ms: u32,
    pub failures: u32,
    /// Time left to the process to start before the first probe.
    pub start_delay_ms: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FailureAction {
    /// SC_ACTION_TYPE: 0 none, 1 restart, 2 reboot
    pub kind: i32,
    pub delay_ms: u32,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// Folder of the configuration file.
    pub dir: PathBuf,
    /// Name of the configuration file without its extension, the prefix of the log files.
    pub base_name: String,

    pub id: String,
    pub name: String,
    pub description: String,

    pub executable: String,
    /// `<startarguments>`, else `<arguments>`: one command line string, already quoted.
    pub arguments: String,
    pub stop_executable: Option<String>,
    pub stop_arguments: Option<String>,
    pub working_directory: PathBuf,
    /// Creation flag for the priority class of the process.
    pub priority: Option<u32>,
    pub stop_timeout_ms: u32,

    /// SERVICE_START_TYPE: 0 boot, 1 system, 2 automatic, 3 manual, 4 disabled
    pub start_mode: u32,
    pub delayed_auto_start: bool,
    pub depend: Vec<String>,
    pub failure_actions: Vec<FailureAction>,
    pub reset_failure_secs: u32,
    pub account: Option<Account>,
    pub security_descriptor: Option<String>,
    pub interactive: bool,
    pub preshutdown: bool,
    pub preshutdown_timeout_ms: Option<u32>,
    pub auto_refresh: bool,
    /// Processes that left the console of the service are not stopped with it.
    pub keep_detached: bool,

    pub log_dir: PathBuf,
    pub log: LogMode,
    pub log_options: LogOptions,
    pub out_file_disabled: bool,
    pub err_file_disabled: bool,
    pub out_file_pattern: String,
    pub err_file_pattern: String,

    pub prestart: Option<Hook>,
    pub poststart: Option<Hook>,
    pub prestop: Option<Hook>,
    pub poststop: Option<Hook>,
    pub health_check: Option<HealthCheck>,
}

impl Config {
    /// Reads the file. Variables it defines (`<env>`, BASE, SERVICE_ID...) are set in the environment
    /// of this process, so that later values can refer to them and the hosted process inherits them.
    pub fn load(path: &Path) -> Result<Config> {
        let bytes = std::fs::read(path)
            .map_err(|e| Error::config(format!("Unable to read {}: {e}", path.display())))?;
        let full = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let dir = full.parent().map(Path::to_path_buf).unwrap_or_default();
        let base_name = full.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        Config::parse(&decode(&bytes)?, dir, base_name)
    }

    pub fn parse(xml: &str, dir: PathBuf, base_name: String) -> Result<Config> {
        let document = Document::parse(xml).map_err(|e| Error::config(e.to_string()))?;
        let root = document.root_element();
        if root.tag_name().name() != "service" {
            return Err(missing("service"));
        }

        std::env::set_var("BASE", &dir);
        let id = required(root, "id")?;
        std::env::set_var("SERVICE_ID", &id);
        std::env::set_var("WINSW_SERVICE_ID", &id);
        if let Ok(exe) = std::env::current_exe() {
            std::env::set_var("WINSW_EXECUTABLE", exe);
        }
        for node in children(root, "env") {
            let name = node.attribute("name").ok_or_else(|| Error::config("'name' is missing in <env>"))?;
            let value = node.attribute("value").ok_or_else(|| Error::config("'value' is missing in <env>"))?;
            if name.is_empty() || name.contains(['=', '\0']) {
                return Err(Error::config(format!("Invalid environment variable name '{name}'")));
            }
            std::env::set_var(name, expand_env(value).replace('\0', ""));
        }

        // a relative path is relative to the configuration file, wherever the command is run from
        let log_dir = optional(root, "logpath").filter(|s| !s.is_empty()).map(|p| dir.join(p)).unwrap_or_else(|| dir.clone());

        let mut failure_actions = Vec::new();
        for node in children(root, "onfailure") {
            let kind = match node.attribute("action").ok_or_else(|| Error::config("'action' is missing in <onfailure>"))? {
                "none" => 0,
                "restart" => 1,
                "reboot" => 2,
                other => return Err(Error::config(format!("Invalid failure action: {other}"))),
            };
            let delay_ms = node.attribute("delay").map(duration_ms).transpose()?.unwrap_or(0);
            failure_actions.push(FailureAction { kind, delay_ms });
        }

        let account = match child(root, "serviceaccount") {
            None => None,
            Some(node) => Some(Account {
                username: child(node, "username").map(text).filter(|s| !s.is_empty()),
                password: child(node, "password").map(|n| inner_text(n)),
                prompt: child(node, "prompt").map(|n| text(n).to_lowercase()),
                allow_service_logon: child(node, "allowservicelogon").map(|n| !text(n).eq_ignore_ascii_case("false")).unwrap_or(true),
            }),
        };

        Ok(Config {
            name: optional(root, "name").filter(|s| !s.is_empty()).unwrap_or_else(|| id.clone()),
            description: optional(root, "description").unwrap_or_default(),
            executable: required(root, "executable")?,
            // an element left empty counts as absent
            arguments: command_line(root, "startarguments").or_else(|| command_line(root, "arguments")).unwrap_or_default(),
            stop_executable: optional(root, "stopexecutable").filter(|s| !s.is_empty()),
            stop_arguments: command_line(root, "stoparguments"),
            working_directory: optional(root, "workingdirectory").filter(|s| !s.is_empty()).map(|p| dir.join(p)).unwrap_or_else(|| dir.clone()),
            priority: optional(root, "priority").map(|p| priority(&p)).transpose()?,
            stop_timeout_ms: optional(root, "stoptimeout").map(|v| duration_ms(&v)).transpose()?.unwrap_or(15_000),
            start_mode: optional(root, "startmode").map(|m| start_mode(&m)).transpose()?.unwrap_or(2),
            delayed_auto_start: boolean(root, "delayedAutoStart", false)?,
            depend: children(root, "depend").map(text).filter(|s| !s.is_empty()).collect(),
            failure_actions,
            reset_failure_secs: optional(root, "resetfailure").map(|v| duration_ms(&v)).transpose()?.map(|ms| ms / 1000).unwrap_or(24 * 60 * 60),
            account,
            security_descriptor: optional(root, "securityDescriptor").filter(|s| !s.is_empty()),
            interactive: boolean(root, "interactive", false)?,
            preshutdown: boolean(root, "preshutdown", false)?,
            preshutdown_timeout_ms: optional(root, "preshutdownTimeout").map(|v| duration_ms(&v)).transpose()?,
            auto_refresh: boolean(root, "autoRefresh", true)?,
            keep_detached: boolean(root, "keepDetached", false)?,
            log: log_mode(root)?,
            log_options: log_options(root)?,
            log_dir,
            out_file_disabled: boolean(root, "outfiledisabled", false)?,
            err_file_disabled: boolean(root, "errfiledisabled", false)?,
            out_file_pattern: optional(root, "outfilepattern").unwrap_or_else(|| ".out.log".into()),
            err_file_pattern: optional(root, "errfilepattern").unwrap_or_else(|| ".err.log".into()),
            prestart: hook(root, "prestart"),
            poststart: hook(root, "poststart"),
            prestop: hook(root, "prestop"),
            poststop: hook(root, "poststop"),
            health_check: health_check(root)?,
            id,
            dir,
            base_name,
        })
    }

    /// `<id>.wrapper.log`, unless the configuration turns it off.
    pub fn wrapper_log(&self) -> Option<PathBuf> {
        self.log_options.wrapper.then(|| self.log_dir.join(format!("{}.wrapper.log", self.base_name)))
    }

    /// `name (id)`, how the service is named in messages.
    pub fn label(&self) -> String {
        if self.name == self.id {
            self.id.clone()
        } else {
            format!("{} ({})", self.name, self.id)
        }
    }
}

/// The file is UTF-8 (with or without a byte order mark) or UTF-16 with one.
fn decode(bytes: &[u8]) -> Result<String> {
    let utf16 = |bytes: &[u8], read: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes.chunks_exact(2).map(|pair| read([pair[0], pair[1]])).collect();
        String::from_utf16(&units).map_err(|e| Error::config(e.to_string()))
    };
    match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] => std::str::from_utf8(rest).map(str::to_owned).map_err(|e| Error::config(e.to_string())),
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => std::str::from_utf8(bytes).map(str::to_owned).map_err(|e| Error::config(e.to_string())),
    }
}

fn missing(tag: &str) -> Error {
    Error::config(format!("<{tag}> is missing in configuration XML"))
}

fn children<'a, 'input>(parent: Node<'a, 'input>, tag: &'static str) -> impl Iterator<Item = Node<'a, 'input>> {
    parent.children().filter(move |n| n.is_element() && n.tag_name().name() == tag)
}

fn child<'a, 'input>(parent: Node<'a, 'input>, tag: &'static str) -> Option<Node<'a, 'input>> {
    children(parent, tag).next()
}

/// All the text inside an element, untouched.
fn inner_text(node: Node) -> String {
    node.descendants().filter(|n| n.is_text()).filter_map(|n| n.text()).collect()
}

/// The text of an element, trimmed.
fn text(node: Node) -> String {
    inner_text(node).trim().to_string()
}

/// The text of a child element, with environment references expanded.
fn optional(parent: Node, tag: &'static str) -> Option<String> {
    child(parent, tag).map(|n| expand_env(&text(n)))
}

/// A command line: it may be written on several lines, which are joined with spaces.
fn command_line(parent: Node, tag: &'static str) -> Option<String> {
    optional(parent, tag)
        .map(|value| value.lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
}

fn required(parent: Node, tag: &'static str) -> Result<String> {
    optional(parent, tag).filter(|s| !s.is_empty()).ok_or_else(|| missing(tag))
}

fn boolean(parent: Node, tag: &'static str, default: bool) -> Result<bool> {
    match child(parent, tag).map(text) {
        None => Ok(default),
        Some(value) if value.eq_ignore_ascii_case("true") => Ok(true),
        Some(value) if value.eq_ignore_ascii_case("false") => Ok(false),
        Some(value) => Err(Error::config(format!("<{tag}> must be true or false, not '{value}'"))),
    }
}

fn integer(parent: Node, tag: &'static str, default: u64) -> Result<u64> {
    match child(parent, tag).map(text) {
        None => Ok(default),
        Some(value) => value.parse().map_err(|_| Error::config(format!("<{tag}> must be a number, not '{value}'"))),
    }
}

/// `10 sec`, `5 min`, `1 hour`, `1 day`... A number alone is milliseconds.
pub fn duration_ms(value: &str) -> Result<u32> {
    const SUFFIXES: [(&str, u64); 11] = [
        ("secs", 1000),
        ("sec", 1000),
        ("mins", 60_000),
        ("min", 60_000),
        ("hrs", 3_600_000),
        ("hr", 3_600_000),
        ("hours", 3_600_000),
        ("hour", 3_600_000),
        ("days", 86_400_000),
        ("day", 86_400_000),
        ("ms", 1),
    ];
    let value = value.trim();
    let (number, factor) = SUFFIXES
        .iter()
        .find_map(|(suffix, factor)| value.strip_suffix(suffix).map(|number| (number.trim(), *factor)))
        .unwrap_or((value, 1));
    number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(factor))
        .and_then(|ms| u32::try_from(ms).ok())
        .ok_or_else(|| Error::config(format!("Invalid duration '{value}'")))
}

fn start_mode(value: &str) -> Result<u32> {
    Ok(match value.to_ascii_lowercase().as_str() {
        "boot" => 0,
        "system" => 1,
        "automatic" => 2,
        "manual" => 3,
        "disabled" => 4,
        _ => return Err(Error::config(format!("Start mode '{value}' must be one of: Boot, System, Automatic, Manual, Disabled"))),
    })
}

fn priority(value: &str) -> Result<u32> {
    Ok(match value.to_ascii_lowercase().as_str() {
        "normal" => 0x20,
        "idle" => 0x40,
        "high" => 0x80,
        "realtime" => 0x100,
        "belownormal" => 0x4000,
        "abovenormal" => 0x8000,
        _ => return Err(Error::config(format!("Invalid priority '{value}'"))),
    })
}

fn log_mode(root: Node) -> Result<LogMode> {
    // <logmode>append</logmode> is the older spelling of <log mode="append"/>
    let node = child(root, "logmode").or_else(|| child(root, "log"));
    let mode = match node {
        None => return Ok(LogMode::Append),
        Some(n) if n.tag_name().name() == "logmode" => text(n),
        Some(n) => n.attribute("mode").unwrap_or("append").trim().to_string(),
    };
    let node = node.unwrap();
    let pattern = || child(node, "pattern").map(inner_text).ok_or_else(|| Error::config(format!("Log mode {mode} needs a <pattern>")));
    Ok(match mode.as_str() {
        "append" => LogMode::Append,
        "reset" => LogMode::Reset,
        "none" => LogMode::None,
        "roll" => LogMode::Roll,
        "rotate" => LogMode::RollBySize { threshold: 10 * 1024 * 1024, keep: 8 },
        "roll-by-size" => LogMode::RollBySize {
            threshold: integer(node, "sizeThreshold", 10 * 1024)?.saturating_mul(1024),
            keep: integer(node, "keepFiles", 8)? as u32,
        },
        "roll-by-time" => LogMode::RollByTime { pattern: pattern()? },
        "roll-by-size-time" => LogMode::RollBySizeTime {
            threshold: integer(node, "sizeThreshold", 10 * 1024)?.saturating_mul(1024),
            pattern: pattern()?,
            auto_roll_at: child(node, "autoRollAtTime").map(|n| time_of_day(&text(n))).transpose()?,
        },
        other => return Err(Error::config(format!("Undefined logging mode: {other}"))),
    })
}

fn log_options(root: Node) -> Result<LogOptions> {
    let Some(node) = child(root, "log") else {
        return Ok(LogOptions::default());
    };
    let timestamp = match child(node, "timestamp").map(inner_text) {
        None => None,
        Some(value) if value.trim().eq_ignore_ascii_case("false") => None,
        Some(value) if value.trim().is_empty() || value.trim().eq_ignore_ascii_case("true") => Some("yyyy-MM-dd HH:mm:ss.fff".to_string()),
        Some(pattern) => Some(pattern),
    };
    Ok(LogOptions {
        combine: boolean(node, "combine", false)?,
        timestamp,
        roll_on_start: boolean(node, "rollOnStart", false)?,
        keep_files: child(node, "keepFiles").map(|_| integer(node, "keepFiles", 0)).transpose()?.map(|n| n as u32),
        wrapper: boolean(node, "wrapper", true)?,
    })
}

/// `HH:mm:ss` as seconds since midnight.
fn time_of_day(value: &str) -> Result<u32> {
    let parts: Vec<Option<u32>> = value.split(':').map(|part| part.trim().parse().ok()).collect();
    match parts.as_slice() {
        [Some(h), Some(m)] if *h < 24 && *m < 60 => Ok(h * 3600 + m * 60),
        [Some(h), Some(m), Some(s)] if *h < 24 && *m < 60 && *s < 60 => Ok(h * 3600 + m * 60 + s),
        _ => Err(Error::config(format!("autoRollAtTime '{value}' does not match the format HH:mm:ss"))),
    }
}

fn hook(root: Node, tag: &'static str) -> Option<Hook> {
    let node = child(root, tag)?;
    Some(Hook {
        executable: optional(node, "executable").filter(|s| !s.is_empty())?,
        arguments: command_line(node, "arguments"),
        stdout_path: optional(node, "stdoutPath"),
        stderr_path: optional(node, "stderrPath"),
    })
}

fn health_check(root: Node) -> Result<Option<HealthCheck>> {
    let Some(node) = child(root, "healthcheck") else {
        return Ok(None);
    };
    let value = |tag| optional(node, tag).filter(|s| !s.is_empty());
    let probe = match (value("url"), value("tcp"), value("executable")) {
        (Some(url), None, None) => http_probe(&url)?,
        (None, Some(address), None) => Probe::Tcp { address: with_port(&address, None)? },
        (None, None, Some(executable)) => Probe::Command { executable, arguments: command_line(node, "arguments") },
        _ => return Err(Error::config("<healthcheck> needs one of <url>, <tcp> or <executable>")),
    };
    let duration = |tag, default: u32| -> Result<u32> {
        match optional(node, tag).map(|v| duration_ms(&v)).transpose()? {
            Some(0) => Err(Error::config(format!("<{tag}> of <healthcheck> cannot be 0"))),
            other => Ok(other.unwrap_or(default)),
        }
    };
    let interval_ms = duration("interval", 30_000)?;
    let failures = integer(node, "failures", 3)?;
    if failures == 0 || failures > 1000 {
        return Err(Error::config("<failures> of <healthcheck> must be between 1 and 1000"));
    }
    Ok(Some(HealthCheck {
        probe,
        interval_ms,
        timeout_ms: duration("timeout", 5000)?,
        failures: failures as u32,
        start_delay_ms: optional(node, "startdelay").map(|v| duration_ms(&v)).transpose()?.unwrap_or(interval_ms),
    }))
}

/// `http://host[:port][/path]`
fn http_probe(url: &str) -> Result<Probe> {
    let invalid = || Error::config(format!("<url> of <healthcheck> must look like http://host:port/path, not '{url}'"));
    if url.get(..8).is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://")) {
        return Err(Error::config("<url> of <healthcheck> cannot be https: use <executable> with a command that makes the request"));
    }
    let rest = url.get(..7).filter(|scheme| scheme.eq_ignore_ascii_case("http://")).map(|_| &url[7..]).ok_or_else(invalid)?;
    let rest = rest.split('#').next().unwrap_or_default();
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (host, path) = rest.split_at(end);
    if host.contains('@') || url.contains(char::is_whitespace) {
        return Err(invalid());
    }
    Ok(Probe::Http {
        address: with_port(host, Some(80)).map_err(|_| invalid())?,
        host: host.to_string(),
        path: if path.starts_with('/') { path.to_string() } else { format!("/{path}") },
    })
}

/// `host:port`, with the default port when none is written. An IPv6 address is written `[::1]:port`.
fn with_port(address: &str, default: Option<u16>) -> Result<String> {
    let invalid = || Error::config(format!("<tcp> of <healthcheck> must look like host:port, not '{address}'"));
    let (host, port) = match address.strip_prefix('[').and_then(|rest| rest.split_once(']')) {
        Some((host, after)) => (format!("[{host}]"), after.strip_prefix(':')),
        None if address.starts_with('[') => return Err(invalid()),
        None => match address.rsplit_once(':') {
            Some((host, port)) => (host.to_string(), Some(port)),
            None => (address.to_string(), None),
        },
    };
    let port = match port {
        Some(port) => port.parse::<u16>().ok().filter(|port| *port != 0).ok_or_else(invalid)?,
        None => default.ok_or_else(invalid)?,
    };
    if host.is_empty() || host == "[]" || host.contains([':', '/', ' ']) && !host.starts_with('[') {
        return Err(invalid());
    }
    Ok(format!("{host}:{port}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(xml: &str) -> Result<Config> {
        Config::parse(xml, PathBuf::from("C:\\svc"), "app".into())
    }

    #[test]
    fn minimal() {
        let c = parse("<service><id>app</id><executable>node</executable></service>").unwrap();
        assert_eq!((c.id.as_str(), c.name.as_str(), c.description.as_str()), ("app", "app", ""));
        assert_eq!(c.executable, "node");
        assert_eq!(c.arguments, "");
        assert_eq!(c.working_directory, PathBuf::from("C:\\svc"));
        assert_eq!(c.log_dir, PathBuf::from("C:\\svc"));
        assert_eq!(c.wrapper_log(), Some(PathBuf::from("C:\\svc\\app.wrapper.log")));
        assert_eq!((c.start_mode, c.stop_timeout_ms, c.reset_failure_secs), (2, 15_000, 86_400));
        assert_eq!(c.log, LogMode::Append);
        assert!(c.auto_refresh && c.account.is_none() && c.failure_actions.is_empty());
        assert_eq!(c.log_options, LogOptions::default());
        assert!(!c.keep_detached);
    }

    #[test]
    fn everything_the_package_writes() {
        let c = parse(
            r#"<service>
                <id>full</id><name>Full service</name><description>does &amp; more</description>
                <executable>C:\node\node.exe</executable>
                <arguments>"C:\app\main.js" "two words" --flag=1</arguments>
                <workingdirectory>C:\app</workingdirectory>
                <env name="WINSV_CFG_A" value="hi &amp; &lt;bye&gt;"/>
                <env name="WINSV_CFG_B" value="%WINSV_CFG_A%!"/>
                <depend>Dnscache</depend><depend>Tcpip</depend>
                <logpath>%BASE%\logs</logpath>
                <log mode="roll-by-size"><sizeThreshold>2</sizeThreshold><keepFiles>3</keepFiles></log>
                <priority>belownormal</priority>
                <startmode>manual</startmode><delayedAutoStart>true</delayedAutoStart>
                <stoptimeout>10 sec</stoptimeout>
                <serviceaccount><username>corp\bob</username><prompt>console</prompt><allowservicelogon>true</allowservicelogon></serviceaccount>
                <resetfailure>1 hour</resetfailure>
                <onfailure action="restart" delay="1 sec"/><onfailure action="reboot"/><onfailure action="none"/>
                <securityDescriptor>D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)</securityDescriptor>
                <prestart><executable>cmd</executable><arguments>/c echo %BASE%</arguments><stdoutPath>pre.log</stdoutPath></prestart>
                <preshutdown>true</preshutdown><preshutdownTimeout>3 min</preshutdownTimeout>
                <autoRefresh>false</autoRefresh><interactive>true</interactive>
                <download from="http://example.com/a" to="a"/>
            </service>"#,
        )
        .unwrap();
        assert_eq!(c.label(), "Full service (full)");
        assert_eq!(c.description, "does & more");
        assert_eq!(c.arguments, r#""C:\app\main.js" "two words" --flag=1"#);
        assert_eq!(std::env::var("WINSV_CFG_A").unwrap(), "hi & <bye>");
        assert_eq!(std::env::var("WINSV_CFG_B").unwrap(), "hi & <bye>!");
        assert_eq!(c.depend, ["Dnscache", "Tcpip"]);
        assert_eq!(c.log_dir, PathBuf::from("C:\\svc\\logs"));
        assert_eq!(c.log, LogMode::RollBySize { threshold: 2048, keep: 3 });
        assert_eq!(c.priority, Some(0x4000));
        assert_eq!((c.start_mode, c.delayed_auto_start, c.stop_timeout_ms, c.reset_failure_secs), (3, true, 10_000, 3600));
        let account = c.account.unwrap();
        assert_eq!(account.username.as_deref(), Some("corp\\bob"));
        assert_eq!((account.prompt.as_deref(), account.password, account.allow_service_logon), (Some("console"), None, true));
        assert_eq!(c.failure_actions, [
            FailureAction { kind: 1, delay_ms: 1000 },
            FailureAction { kind: 2, delay_ms: 0 },
            FailureAction { kind: 0, delay_ms: 0 },
        ]);
        assert!(c.security_descriptor.is_some() && c.preshutdown && !c.auto_refresh && c.interactive);
        assert_eq!(c.preshutdown_timeout_ms, Some(180_000));
        let prestart = c.prestart.unwrap();
        assert_eq!((prestart.executable.as_str(), prestart.arguments.as_deref()), ("cmd", Some("/c echo C:\\svc")));
    }

    #[test]
    fn start_arguments_win_over_arguments() {
        let c = parse("<service><id>a</id><executable>x</executable><arguments>one</arguments><startarguments>two</startarguments><stoparguments>stop</stoparguments></service>").unwrap();
        assert_eq!((c.arguments.as_str(), c.stop_arguments.as_deref(), c.stop_executable), ("two", Some("stop"), None));
    }

    #[test]
    fn empty_elements_count_as_absent() {
        let c = parse(
            "<service><id>a</id><executable>x</executable><arguments>one</arguments>
               <startarguments>
               </startarguments><stopexecutable></stopexecutable><stoparguments/></service>",
        )
        .unwrap();
        assert_eq!((c.arguments.as_str(), c.stop_arguments, c.stop_executable), ("one", None, None));
    }

    #[test]
    fn the_logon_right_is_given_unless_refused() {
        let account = |inner: &str| {
            parse(&format!("<service><id>a</id><executable>x</executable><serviceaccount><username>corp\\bob</username>{inner}</serviceaccount></service>"))
                .unwrap()
                .account
                .unwrap()
        };
        assert!(account("").allow_service_logon);
        assert!(account("<allowservicelogon>true</allowservicelogon>").allow_service_logon);
        assert!(!account("<allowservicelogon>False</allowservicelogon>").allow_service_logon);
    }

    #[test]
    fn arguments_on_several_lines_and_relative_paths() {
        let c = parse(
            "<service><id>a</id><executable>java</executable>
               <arguments>
                 -DTEST1=\"any value\"
                 -jar app.jar
               </arguments>
               <logpath>logs</logpath><workingdirectory>app\\bin</workingdirectory>
             </service>",
        )
        .unwrap();
        assert_eq!(c.arguments, "-DTEST1=\"any value\" -jar app.jar");
        assert_eq!(c.log_dir, PathBuf::from("C:\\svc\\logs"));
        assert_eq!(c.working_directory, PathBuf::from("C:\\svc\\app\\bin"));
    }

    #[test]
    fn log_modes() {
        let log = |inner: &str| parse(&format!("<service><id>a</id><executable>x</executable>{inner}</service>")).map(|c| c.log);
        assert_eq!(log("<log mode=\"none\"/>").unwrap(), LogMode::None);
        assert_eq!(log("<logmode>reset</logmode>").unwrap(), LogMode::Reset);
        assert_eq!(log("<log mode=\"roll-by-time\"><pattern>yyyyMMdd</pattern></log>").unwrap(), LogMode::RollByTime { pattern: "yyyyMMdd".into() });
        assert_eq!(
            log("<log mode=\"roll-by-size-time\"><sizeThreshold>10240</sizeThreshold><pattern>yyyyMMdd</pattern><autoRollAtTime>00:00:30</autoRollAtTime></log>").unwrap(),
            LogMode::RollBySizeTime { threshold: 10240 * 1024, pattern: "yyyyMMdd".into(), auto_roll_at: Some(30) }
        );
        assert!(log("<log mode=\"roll-by-time\"/>").is_err());
        assert!(log("<log mode=\"sideways\"/>").is_err());

        let c = parse("<service><id>a</id><executable>x</executable><keepDetached>true</keepDetached><log mode=\"roll-by-time\"><pattern>yyyyMMdd</pattern><combine>true</combine><timestamp>true</timestamp><rollOnStart>true</rollOnStart><keepFiles>7</keepFiles><wrapper>false</wrapper></log></service>").unwrap();
        assert_eq!(c.log_options, LogOptions { combine: true, timestamp: Some("yyyy-MM-dd HH:mm:ss.fff".into()), roll_on_start: true, keep_files: Some(7), wrapper: false });
        assert!(c.keep_detached);
        let c = parse("<service><id>a</id><executable>x</executable><log mode=\"append\"><timestamp>HH:mm:ss</timestamp></log></service>").unwrap();
        assert_eq!(c.log_options, LogOptions { timestamp: Some("HH:mm:ss".into()), ..LogOptions::default() });
    }

    #[test]
    fn health_checks() {
        let check = |inner: &str| parse(&format!("<service><id>a</id><executable>x</executable><healthcheck>{inner}</healthcheck></service>")).map(|c| c.health_check.unwrap());
        assert!(parse("<service><id>a</id><executable>x</executable></service>").unwrap().health_check.is_none());

        let c = check("<url>http://127.0.0.1:3000/health?deep=1</url>").unwrap();
        assert_eq!(c.probe, Probe::Http { address: "127.0.0.1:3000".into(), host: "127.0.0.1:3000".into(), path: "/health?deep=1".into() });
        assert_eq!((c.interval_ms, c.timeout_ms, c.failures, c.start_delay_ms), (30_000, 5000, 3, 30_000));
        assert_eq!(check("<url>HTTP://localhost</url>").unwrap().probe, Probe::Http { address: "localhost:80".into(), host: "localhost".into(), path: "/".into() });
        assert_eq!(check("<url>http://[::1]:8080?x#top</url>").unwrap().probe, Probe::Http { address: "[::1]:8080".into(), host: "[::1]:8080".into(), path: "/?x".into() });

        let c = check("<tcp>localhost:5432</tcp><interval>10 sec</interval><timeout>2 sec</timeout><failures>5</failures><startdelay>1 min</startdelay>").unwrap();
        assert_eq!(c.probe, Probe::Tcp { address: "localhost:5432".into() });
        assert_eq!((c.interval_ms, c.timeout_ms, c.failures, c.start_delay_ms), (10_000, 2000, 5, 60_000));
        assert_eq!(check("<tcp>[::1]:5432</tcp><startdelay>0</startdelay>").unwrap().start_delay_ms, 0);

        let c = check("<executable>cmd.exe</executable><arguments>/c exit 0</arguments><interval>5 sec</interval>").unwrap();
        assert_eq!(c.probe, Probe::Command { executable: "cmd.exe".into(), arguments: Some("/c exit 0".into()) });
        assert_eq!(c.start_delay_ms, 5000);

        for wrong in [
            "",
            "<url>http://a</url><tcp>a:1</tcp>",
            "<url>https://127.0.0.1/health</url>",
            "<url>127.0.0.1:3000</url>",
            "<url>http://user@host/</url>",
            "<url>http://host:port/</url>",
            "<url>http:///path</url>",
            "<tcp>localhost</tcp>",
            "<tcp>localhost:0</tcp>",
            "<tcp>::1:80</tcp>",
            "<tcp>[::1</tcp>",
            "<tcp>a:1</tcp><interval>0</interval>",
            "<tcp>a:1</tcp><timeout>0 sec</timeout>",
            "<tcp>a:1</tcp><failures>0</failures>",
            "<tcp>a:1</tcp><failures>many</failures>",
        ] {
            assert!(check(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn durations() {
        assert_eq!(duration_ms("10 sec").unwrap(), 10_000);
        assert_eq!(duration_ms("5 min").unwrap(), 300_000);
        assert_eq!(duration_ms("1 hour").unwrap(), 3_600_000);
        assert_eq!(duration_ms("1 day").unwrap(), 86_400_000);
        assert_eq!(duration_ms("2 secs").unwrap(), 2000);
        assert_eq!(duration_ms("250ms").unwrap(), 250);
        assert_eq!(duration_ms("1500").unwrap(), 1500);
        assert!(duration_ms("soon").is_err());
        assert!(duration_ms("100 days").is_err());
    }

    #[test]
    fn unreadable() {
        assert!(parse("<service><id>broken</service>").is_err());
        assert!(parse("<service><executable>x</executable></service>").is_err());
        assert!(parse("<service><id>a</id></service>").is_err());
        assert!(parse("<other><id>a</id><executable>x</executable></other>").is_err());
        assert!(parse("<service><id>a</id><executable>x</executable><startmode>sometimes</startmode></service>").is_err());
        assert!(parse("<service><id>a</id><executable>x</executable><onfailure action=\"explode\"/></service>").is_err());
    }

    #[test]
    fn encodings() {
        let xml = "<service><id>caf\u{e9}</id><executable>x</executable></service>";
        let with_bom = [&[0xEF, 0xBB, 0xBF][..], xml.as_bytes()].concat();
        assert_eq!(decode(&with_bom).unwrap(), xml);
        let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain(xml.encode_utf16().flat_map(u16::to_le_bytes)).collect();
        assert_eq!(decode(&utf16).unwrap(), xml);
        assert_eq!(decode(xml.as_bytes()).unwrap(), xml);
    }
}
