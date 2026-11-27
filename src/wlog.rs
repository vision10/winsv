//! The wrapper's own log: `<id>.wrapper.log`, and the console when a command is run by hand.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use crate::util;

static FILE: OnceLock<PathBuf> = OnceLock::new();
static CONSOLE: AtomicBool = AtomicBool::new(false);

/// Messages go to `file` from now on, and to the console too when `console` is set.
pub fn init(file: Option<PathBuf>, console: bool) {
    if let Some(file) = file {
        let _ = FILE.set(file);
    }
    CONSOLE.store(console, Ordering::Relaxed);
}

fn write(level: &str, message: &str) {
    if let Some(path) = FILE.get() {
        // opened for each line, so that the service and a command can write to the same file
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = file.write_all(format!("{} {level:<5} - {message}\r\n", util::timestamp()).as_bytes());
        }
    }
    if CONSOLE.load(Ordering::Relaxed) {
        match level {
            "DEBUG" => {}
            "INFO" => util::out(message),
            _ => util::err(message),
        }
    }
}

pub fn debug(message: &str) {
    write("DEBUG", message);
}

pub fn info(message: &str) {
    write("INFO", message);
}

pub fn warn(message: &str) {
    write("WARN", message);
}

pub fn error(message: &str) {
    write("ERROR", message);
}
