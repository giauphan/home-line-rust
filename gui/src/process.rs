use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_LOG_LINES: usize = 600;

pub type LogBuffer = Arc<Mutex<VecDeque<String>>>;

pub fn push_log(logs: &LogBuffer, line: impl Into<String>) {
    let mut guard = logs.lock().unwrap();
    guard.push_back(line.into());
    while guard.len() > MAX_LOG_LINES {
        guard.pop_front();
    }
}

pub fn new_hidden_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub struct ProcessController {
    child: Option<Child>,
    pub logs: LogBuffer,
}

impl ProcessController {
    pub fn new() -> Self {
        Self {
            child: None,
            logs: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_LOG_LINES))),
        }
    }

    pub fn is_running(&mut self) -> bool {
        if let Some(ref mut ch) = self.child {
            match ch.try_wait() {
                Ok(None) => return true,
                Ok(Some(status)) => {
                    push_log(
                        &self.logs,
                        format!("[manager] relay-entry-rs exited with {status}"),
                    );
                    self.child = None;
                }
                Err(e) => {
                    push_log(&self.logs, format!("[manager] process check error: {e}"));
                    self.child = None;
                }
            }
        }
        false
    }

    pub fn start(&mut self, root_dir: &Path) -> Result<(), String> {
        if self.is_running() {
            return Ok(());
        }
        let bin = find_relay_binary(root_dir)
            .ok_or_else(|| format!("relay-entry-rs binary not found in {}", root_dir.display()))?;

        let mut cmd = new_hidden_command(&bin);
        cmd.current_dir(root_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to start {}: {e}", bin.display()))?;

        push_log(
            &self.logs,
            format!("[manager] started {} (pid {})", bin.display(), child.id()),
        );

        if let Some(stdout) = child.stdout.take() {
            let logs = self.logs.clone();
            thread::spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    push_log(&logs, line);
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let logs = self.logs.clone();
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    push_log(&logs, format!("[err] {line}"));
                }
            });
        }

        self.child = Some(child);
        Ok(())
    }

    pub fn stop(&mut self) {
        if let Some(mut ch) = self.child.take() {
            let _ = ch.kill();
            let _ = ch.wait();
            push_log(&self.logs, "[manager] stopped relay-entry-rs");
        }
    }
}

impl Drop for ProcessController {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn find_relay_binary(root_dir: &Path) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        "relay-entry-rs.exe"
    } else {
        "relay-entry-rs"
    };
    let candidates = [
        root_dir.join("bin").join(exe_name),
        root_dir.join(exe_name),
        root_dir.join("target").join("release").join(exe_name),
    ];
    candidates.into_iter().find(|p| p.exists())
}

pub fn find_singbox_binary(root_dir: &Path) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        "sing-box.exe"
    } else {
        "sing-box"
    };
    let p = root_dir.join("bin").join(exe_name);
    if p.exists() {
        Some(p)
    } else {
        None
    }
}

pub fn query_windows_task_status() -> String {
    #[cfg(windows)]
    {
        let out = new_hidden_command("schtasks")
            .args(["/Query", "/TN", "FreeHomeLineRelay", "/FO", "LIST"])
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let txt = String::from_utf8_lossy(&o.stdout);
                if txt.contains("Running") {
                    "Installed (Running)".to_string()
                } else {
                    "Installed (Ready)".to_string()
                }
            }
            _ => "Not installed".to_string(),
        }
    }
    #[cfg(not(windows))]
    {
        "Windows only".to_string()
    }
}

pub fn run_ps_script(root_dir: &Path, script_rel: &str, extra_args: &[&str]) -> Result<String, String> {
    #[cfg(windows)]
    {
        let script_path = root_dir.join(script_rel);
        if !script_path.exists() {
            return Err(format!("Script not found: {}", script_path.display()));
        }
        let mut cmd = new_hidden_command("powershell");
        cmd.arg("-NoProfile")
            .arg("-ExecutionPolicy")
            .arg("Bypass")
            .arg("-File")
            .arg(&script_path);
        for a in extra_args {
            cmd.arg(a);
        }
        let out = cmd
            .current_dir(root_dir)
            .output()
            .map_err(|e| format!("PowerShell error: {e}"))?;
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if out.status.success() {
            Ok(combined)
        } else {
            Err(combined)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (root_dir, script_rel, extra_args);
        Err("PowerShell automation is only available on Windows.".to_string())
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
