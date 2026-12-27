use std::collections::VecDeque;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{oneshot, RwLock};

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

struct RelayRuntimeCore {
    rt: Option<tokio::runtime::Runtime>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

#[derive(Clone)]
pub(crate) struct EmbeddedRelay {
    core: Arc<Mutex<RelayRuntimeCore>>,
    running: Arc<AtomicBool>,
    active_line: Arc<RwLock<String>>,
    logs: LogBuffer,
    on_err: Arc<dyn Fn(String) + Send + Sync>,
}

impl EmbeddedRelay {
    pub(crate) fn new(logs: LogBuffer, on_err: Arc<dyn Fn(String) + Send + Sync>) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .ok();
        if rt.is_none() {
            push_log(&logs, "[err] failed to initialize Tokio async runtime");
        }
        Self {
            core: Arc::new(Mutex::new(RelayRuntimeCore {
                rt,
                shutdown_tx: None,
            })),
            running: Arc::new(AtomicBool::new(false)),
            active_line: Arc::new(RwLock::new(String::new())),
            logs,
            on_err,
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub(crate) fn start(&self, settings: Arc<relay_entry_rs::config::Settings>) {
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
        if guard.rt.is_none() {
            self.running.store(false, Ordering::SeqCst);
            push_log(&self.logs, "[err] runtime unavailable");
            return;
        }
        let (tx, rx) = oneshot::channel::<()>();
        guard.shutdown_tx = Some(tx);
        let Some(ref rt) = guard.rt else {
            return;
        };

        let running = self.running.clone();
        let active_line = self.active_line.clone();
        let logs = self.logs.clone();
        let err_cb = self.on_err.clone();
        let port = settings.port;
        let http_p = settings.local_http_port;
        let socks_p = settings.local_socks_port;
        let initial_line = settings.active_line.clone();

        push_log(
            &logs,
            format!(
                "[gateway] starting HTTP:{http_p} SOCKS5:{socks_p} Main/Hub:{port} (LAN_SSRF_GUARD={})",
                settings.block_private_egress
            ),
        );

        rt.spawn(async move {
            *active_line.write().await = initial_line;
            let res = relay_entry_rs::run_server(settings, active_line, false, rx).await;
            running.store(false, Ordering::SeqCst);
            match res {
                Ok(()) => push_log(&logs, "[gateway] stopped cleanly"),
                Err(e) => {
                    let msg = format!("[err] {e}");
                    push_log(&logs, &msg);
                    err_cb(format!("Gateway port error: {e}"));
                }
            }
        });
    }

    pub(crate) fn set_active_line(&self, id: String) {
        let guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref rt) = guard.rt {
            let active = self.active_line.clone();
            rt.spawn(async move {
                *active.write().await = id;
            });
        }
    }

    pub(crate) fn stop(&self) {
        let tx_opt = self
            .core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shutdown_tx
            .take();
        if let Some(tx) = tx_opt {
            let _ = tx.send(());
            self.running.store(false, Ordering::SeqCst);
            push_log(&self.logs, "[gateway] stop requested");
        }
    }
}
