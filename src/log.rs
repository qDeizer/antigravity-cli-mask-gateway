//! Tiny logger: timestamped lines to stderr and an optional file; bearer
//! tokens are always redacted.

use std::io::Write;
use std::sync::{Mutex, OnceLock};

static FILE: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();
static DEBUG: OnceLock<bool> = OnceLock::new();

pub fn init(path: Option<&str>, debug: bool) {
    let f = path.and_then(|p| {
        if let Some(dir) = std::path::Path::new(p).parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::OpenOptions::new().create(true).append(true).open(p).ok()
    });
    let _ = FILE.set(Mutex::new(f));
    let _ = DEBUG.set(debug);
}

fn stamp() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let mut s = crate::auth::format_rfc3339(now.as_secs() as f64);
    s.pop();
    format!("{}.{:03}Z", s, now.subsec_millis())
}

fn write(level: &str, msg: &str) {
    let line = format!("{} {} {}\n", stamp(), level, crate::common::redact(msg));
    let _ = std::io::stderr().write_all(line.as_bytes());
    if let Some(m) = FILE.get() {
        if let Ok(mut g) = m.lock() {
            if let Some(f) = g.as_mut() {
                let _ = f.write_all(line.as_bytes());
            }
        }
    }
}

pub fn info(msg: &str) {
    write("INFO", msg)
}
pub fn warn(msg: &str) {
    write("WARN", msg)
}
pub fn debug(msg: &str) {
    if *DEBUG.get().unwrap_or(&false) {
        write("DEBUG", msg)
    }
}
