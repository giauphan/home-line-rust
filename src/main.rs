#![forbid(unsafe_code)]

use std::sync::Arc;

use relay_entry_rs::config::{load_dotenv, Settings};
use relay_entry_rs::run_server;
use tokio::sync::{oneshot, RwLock};

#[tokio::main]
async fn main() {
    load_dotenv();
    let settings = Arc::new(Settings::from_env());
    let active_line = Arc::new(RwLock::new(settings.active_line.clone()));
    let (_tx, rx) = oneshot::channel::<()>();
    if let Err(e) = run_server(settings, active_line, true, rx).await {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
