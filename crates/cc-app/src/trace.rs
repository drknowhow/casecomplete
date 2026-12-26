//! CC_STATUS=<file>: one JSON object per line for a test driver, saying what the app did, in
//! which app and with how many letters. Never any text.

use std::fs::File;
use std::io::Write;

pub struct Trace(Option<File>);

impl Trace {
    pub fn from_env() -> Trace {
        let path = std::env::var_os("CC_STATUS");
        Trace(path.and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok()))
    }

    pub fn say(&mut self, ev: &str, app: &str, len: usize, why: &str) {
        let Some(file) = &mut self.0 else { return };
        let line = serde_json::json!({ "t": crate::unix_ms(), "ev": ev, "app": app, "len": len, "why": why });
        let _ = file.write_all(format!("{line}\n").as_bytes());
    }
}
