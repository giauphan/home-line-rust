use std::collections::VecDeque;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

const MAX_LOG_LINES: usize = 600;

pub type LogBuffer = Arc<Mutex<VecDeque<String>>>;

pub fn push_log(logs: &LogBuffer, line: impl Into<String>) {
    let mut guard = logs.lock().unwrap_or_else(|e| e.into_inner());
    guard.push_back(line.into());
    while guard.len() > MAX_LOG_LINES {
        guard.pop_front();
    }
}

pub fn open_folder(path: &Path) {
    #[cfg(windows)]
    {
        let _ = Command::new("explorer").arg(path).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("xdg-open").arg(path).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(path).spawn();
    }
}
