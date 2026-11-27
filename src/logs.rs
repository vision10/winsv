//! Where the output of the hosted process goes: `<id>.out.log` and `<id>.err.log`, rolled as configured.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use crate::config::{LogMode, LogOptions};
use crate::util::{format_date, from_ticks, now, to_ticks, TICKS_PER_DAY, TICKS_PER_SECOND};
use crate::wlog;

/// Copies everything read from `reader` (a pipe from the hosted process) into `sink`, on its own thread.
/// `done` is signalled when the pipe is closed, which happens when the last process holding it exits.
/// Two pumps may share a sink: that is how the output and the errors end up in one file.
pub fn pump<R: Read + Send + 'static>(mut reader: R, sink: Arc<Mutex<Sink>>, done: Sender<()>) {
    std::thread::spawn(move || {
        let mut buffer = [0u8; 16 * 1024];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut sink) = sink.lock() {
                        sink.write(&buffer[..n]);
                    }
                }
            }
        }
        let _ = done.send(());
    });
}

/// One log file (output or errors) and its rolling policy.
pub struct Sink {
    dir: PathBuf,
    base_name: String,
    /// `.out.log` or `.err.log`
    extension: String,
    mode: LogMode,
    options: LogOptions,
    file: Option<File>,
    length: u64,
    /// timestamps: the next byte starts a line
    line_start: bool,
    /// roll-by-time: the formatted date in the name of the current file
    stamp: String,
    /// roll-by-size-time: when the daily roll is due, in ticks of local time
    next_daily_roll: Option<u64>,
}

impl Sink {
    pub fn open(dir: &Path, base_name: &str, extension: &str, mode: &LogMode, options: &LogOptions) -> Sink {
        let mut sink = Sink {
            dir: dir.to_path_buf(),
            base_name: base_name.to_string(),
            extension: extension.to_string(),
            mode: mode.clone(),
            options: options.clone(),
            file: None,
            length: 0,
            line_start: true,
            stamp: String::new(),
            next_daily_roll: None,
        };
        let path = sink.path("");
        match mode {
            LogMode::Reset => sink.create(&path, true),
            LogMode::Roll => {
                if path.exists() {
                    let old = sink.dir.join(format!("{base_name}{extension}.old"));
                    let _ = fs::remove_file(&old);
                    if let Err(e) = fs::rename(&path, &old) {
                        wlog::warn(&format!("Failed to move {} to {}: {e}", path.display(), old.display()));
                    }
                }
                sink.create(&path, false);
            }
            LogMode::RollByTime { pattern } => {
                sink.stamp = format_date(pattern, &now());
                let path = sink.path(&format!("_{}", sink.stamp));
                sink.create(&path, false);
                sink.prune();
            }
            LogMode::RollBySize { keep, .. } => {
                sink.create(&path, false);
                if options.roll_on_start && sink.length > 0 {
                    sink.roll_numbered(*keep);
                }
            }
            LogMode::RollBySizeTime { auto_roll_at, pattern, .. } => {
                sink.next_daily_roll = auto_roll_at.map(next_occurrence);
                sink.create(&path, false);
                if options.roll_on_start && sink.length > 0 {
                    sink.roll_dated(pattern, to_ticks(&now()));
                }
            }
            LogMode::Append | LogMode::None => sink.create(&path, false),
        }
        sink
    }

    /// `<dir>\<base name><infix><extension>`
    fn path(&self, infix: &str) -> PathBuf {
        self.dir.join(format!("{}{infix}{}", self.base_name, self.extension))
    }

    fn create(&mut self, path: &Path, truncate: bool) {
        let mut options = OpenOptions::new();
        if truncate {
            options.write(true).create(true).truncate(true);
        } else {
            options.append(true).create(true);
        }
        self.file = match options.open(path) {
            Ok(file) => Some(file),
            Err(e) => {
                wlog::error(&format!("Failed to open {}: {e}", path.display()));
                None
            }
        };
        self.length = self.file.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.len()).unwrap_or(0);
    }

    fn append(&mut self, data: &[u8]) {
        if let Some(file) = &mut self.file {
            if file.write_all(data).is_ok() {
                self.length += data.len() as u64;
            }
        }
    }

    pub fn write(&mut self, data: &[u8]) {
        let Some(pattern) = self.options.timestamp.clone() else {
            return self.store(data);
        };
        let prefix = format!("{} ", format_date(&pattern, &now()));
        let mut stamped = Vec::with_capacity(data.len() + prefix.len() * 4);
        for &byte in data {
            if self.line_start {
                stamped.extend_from_slice(prefix.as_bytes());
                self.line_start = false;
            }
            stamped.push(byte);
            if byte == b'\n' {
                self.line_start = true;
            }
        }
        self.store(&stamped);
    }

    fn store(&mut self, data: &[u8]) {
        match self.mode.clone() {
            LogMode::Append | LogMode::Reset | LogMode::Roll | LogMode::None => self.append(data),
            LogMode::RollByTime { pattern } => {
                let stamp = format_date(&pattern, &now());
                if stamp != self.stamp {
                    self.stamp = stamp;
                    let path = self.path(&format!("_{}", self.stamp));
                    self.create(&path, false);
                    self.prune();
                }
                self.append(data);
            }
            LogMode::RollBySize { threshold, keep } => {
                // files are cut at the end of a line
                let (lines, rest) = split_at_last_line(data);
                self.append(lines);
                if !lines.is_empty() && self.length > threshold {
                    self.roll_numbered(keep);
                }
                self.append(rest);
            }
            LogMode::RollBySizeTime { threshold, pattern, auto_roll_at } => {
                let today = to_ticks(&now());
                if let (Some(due), Some(at)) = (self.next_daily_roll, auto_roll_at) {
                    if today >= due {
                        // what was written until now belongs to the day before
                        self.roll_dated(&pattern, today - TICKS_PER_DAY);
                        self.next_daily_roll = Some(next_occurrence(at));
                    }
                }
                let (lines, rest) = split_at_last_line(data);
                self.append(lines);
                if !lines.is_empty() && self.length > threshold {
                    self.roll_dated(&pattern, today);
                }
                self.append(rest);
            }
        }
    }

    /// `<id>.out.log` becomes `<id>.0.out.log`, which becomes `<id>.1.out.log`... up to `keep` files.
    /// With no file to keep, the log simply starts again.
    fn roll_numbered(&mut self, keep: u32) {
        self.file = None;
        let current = self.path("");
        if keep > 0 {
            for n in (2..=keep).rev() {
                let newer = self.path(&format!(".{}", n - 2));
                let older = self.path(&format!(".{}", n - 1));
                let _ = fs::remove_file(&older);
                if newer.exists() {
                    let _ = fs::rename(&newer, &older);
                }
            }
            let first = self.path(".0");
            let _ = fs::remove_file(&first);
            if let Err(e) = fs::rename(&current, &first) {
                wlog::warn(&format!("Failed to roll log: {e}"));
            }
        }
        // even if the move failed a new file is started, or every line would try to roll again
        self.create(&current, true);
    }

    /// `<id>.out.log` becomes `<id>.<date>.#0001.out.log`, with the next free number for that date.
    fn roll_dated(&mut self, pattern: &str, ticks: u64) {
        self.file = None;
        let prefix = format!("{}.{}.#", self.base_name, format_date(pattern, &from_ticks(ticks)));
        let last = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.strip_prefix(&prefix)?.strip_suffix(&self.extension)?.parse::<u32>().ok()
            })
            .max()
            .unwrap_or(0);
        let current = self.path("");
        let rolled = self.dir.join(format!("{prefix}{:04}{}", last + 1, self.extension));
        if let Err(e) = fs::rename(&current, &rolled) {
            wlog::warn(&format!("Failed to roll log: {e}"));
        }
        self.create(&current, true);
        self.prune();
    }

    /// Time based modes with `<keepFiles>`: deletes the oldest dated files of this log.
    /// roll-by-time keeps that many files in all, roll-by-size-time that many besides the current one.
    fn prune(&self) {
        let Some(keep) = self.options.keep_files else {
            return;
        };
        let dated = match &self.mode {
            LogMode::RollByTime { .. } => format!("{}_", self.base_name),
            LogMode::RollBySizeTime { .. } => format!("{}.", self.base_name),
            _ => return,
        };
        let numbered = matches!(self.mode, LogMode::RollBySizeTime { .. });
        let mut files: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.starts_with(&dated) && name.ends_with(&self.extension) && (!numbered || name.contains(".#"))
            })
            .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
            .collect();
        // newest first, the name settles files written in the same instant
        files.sort_by(|a, b| b.cmp(a));
        for (_, path) in files.into_iter().skip(keep as usize) {
            let _ = fs::remove_file(path);
        }
    }
}

/// Splits `data` after its last line break: complete lines, then the start of an unfinished one.
fn split_at_last_line(data: &[u8]) -> (&[u8], &[u8]) {
    match data.iter().rposition(|&b| b == b'\n') {
        Some(index) => data.split_at(index + 1),
        None => (&[], data),
    }
}

/// The next time the clock shows `seconds` after midnight, in ticks of local time.
fn next_occurrence(seconds: u32) -> u64 {
    let current = now();
    let mut midnight = current;
    midnight.wHour = 0;
    midnight.wMinute = 0;
    midnight.wSecond = 0;
    midnight.wMilliseconds = 0;
    let scheduled = to_ticks(&midnight) + seconds as u64 * TICKS_PER_SECOND;
    if to_ticks(&current) > scheduled {
        scheduled + TICKS_PER_DAY
    } else {
        scheduled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("winsv-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    fn open(dir: &Path, extension: &str, mode: &LogMode) -> Sink {
        Sink::open(dir, "app", extension, mode, &LogOptions::default())
    }

    #[test]
    fn append_reset_and_roll() {
        let dir = temp_dir("simple");
        open(&dir, ".out.log", &LogMode::Append).write(b"one\n");
        open(&dir, ".out.log", &LogMode::Append).write(b"two\n");
        assert_eq!(fs::read_to_string(dir.join("app.out.log")).unwrap(), "one\ntwo\n");

        open(&dir, ".out.log", &LogMode::Reset).write(b"three\n");
        assert_eq!(fs::read_to_string(dir.join("app.out.log")).unwrap(), "three\n");

        open(&dir, ".out.log", &LogMode::Roll).write(b"four\n");
        assert_eq!(fs::read_to_string(dir.join("app.out.log")).unwrap(), "four\n");
        assert_eq!(fs::read_to_string(dir.join("app.out.log.old")).unwrap(), "three\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn roll_by_size() {
        let dir = temp_dir("size");
        let mode = LogMode::RollBySize { threshold: 10, keep: 2 };
        let mut sink = open(&dir, ".out.log", &mode);
        sink.write(b"0123456789ab\nnext");
        sink.write(b" line that is long\n");
        sink.write(b"third\n");
        drop(sink);
        assert_eq!(names(&dir), ["app.0.out.log", "app.1.out.log", "app.out.log"]);
        assert_eq!(fs::read_to_string(dir.join("app.1.out.log")).unwrap(), "0123456789ab\n");
        assert_eq!(fs::read_to_string(dir.join("app.0.out.log")).unwrap(), "next line that is long\n");
        assert_eq!(fs::read_to_string(dir.join("app.out.log")).unwrap(), "third\n");

        // a new file at each start, the oldest one is dropped
        let fresh = LogOptions { roll_on_start: true, ..LogOptions::default() };
        Sink::open(&dir, "app", ".out.log", &mode, &fresh).write(b"new run\n");
        assert_eq!(names(&dir), ["app.0.out.log", "app.1.out.log", "app.out.log"]);
        assert_eq!(fs::read_to_string(dir.join("app.0.out.log")).unwrap(), "third\n");
        assert_eq!(fs::read_to_string(dir.join("app.out.log")).unwrap(), "new run\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn roll_by_size_keeping_nothing() {
        let dir = temp_dir("size-none");
        let mut sink = open(&dir, ".out.log", &LogMode::RollBySize { threshold: 10, keep: 0 });
        sink.write(b"0123456789ab\n");
        sink.write(b"after\n");
        drop(sink);
        assert_eq!(names(&dir), ["app.out.log"]);
        assert_eq!(fs::read_to_string(dir.join("app.out.log")).unwrap(), "after\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn roll_by_time_and_by_size_time() {
        let dir = temp_dir("time");
        open(&dir, ".err.log", &LogMode::RollByTime { pattern: "yyyy".into() }).write(b"x\n");
        let year = format_date("yyyy", &now());
        assert_eq!(names(&dir), [format!("app_{year}.err.log")]);

        let mode = LogMode::RollBySizeTime { threshold: 4, pattern: "yyyy".into(), auto_roll_at: None };
        let mut sink = open(&dir, ".out.log", &mode);
        sink.write(b"first\n");
        sink.write(b"second\n");
        sink.write(b"end");
        drop(sink);
        assert_eq!(names(&dir), [
            format!("app.{year}.#0001.out.log"),
            format!("app.{year}.#0002.out.log"),
            "app.out.log".to_string(),
            format!("app_{year}.err.log"),
        ]);
        assert_eq!(fs::read_to_string(dir.join(format!("app.{year}.#0002.out.log"))).unwrap(), "second\n");
        assert_eq!(fs::read_to_string(dir.join("app.out.log")).unwrap(), "end");

        // only the newest dated file is kept
        let limited = LogOptions { keep_files: Some(1), ..LogOptions::default() };
        let mut sink = Sink::open(&dir, "app", ".out.log", &mode, &limited);
        sink.write(b" of it\n");
        drop(sink);
        assert_eq!(names(&dir), [format!("app.{year}.#0003.out.log"), "app.out.log".to_string(), format!("app_{year}.err.log")]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn old_files_of_roll_by_time_are_deleted() {
        let dir = temp_dir("keep");
        for name in ["app_2001.out.log", "app_2002.out.log", "app_2003.err.log", "other_2001.out.log"] {
            fs::write(dir.join(name), "old").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let limited = LogOptions { keep_files: Some(2), ..LogOptions::default() };
        Sink::open(&dir, "app", ".out.log", &LogMode::RollByTime { pattern: "yyyy".into() }, &limited).write(b"x\n");
        let year = format_date("yyyy", &now());
        assert_eq!(names(&dir), ["app_2002.out.log".to_string(), "app_2003.err.log".to_string(), format!("app_{year}.out.log"), "other_2001.out.log".to_string()]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn timestamps_and_a_shared_file() {
        let dir = temp_dir("stamp");
        let options = LogOptions { timestamp: Some("'at' yyyy".into()), ..LogOptions::default() };
        let sink = Arc::new(Mutex::new(Sink::open(&dir, "app", ".out.log", &LogMode::Append, &options)));
        sink.lock().unwrap().write(b"one\ntw");
        sink.lock().unwrap().write(b"o\n\nfrom the error output\n");
        let at = format!("at {}", format_date("yyyy", &now()));
        assert_eq!(
            fs::read_to_string(dir.join("app.out.log")).unwrap(),
            format!("{at} one\n{at} two\n{at} \n{at} from the error output\n")
        );
        drop(sink);
        fs::remove_dir_all(dir).unwrap();
    }
}
