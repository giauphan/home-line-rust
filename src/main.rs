use std::sync::Arc;

use relay_entry_rs::config::{load_dotenv, Settings};
use relay_entry_rs::run_server;
use tokio::sync::oneshot;

#[tokio::main]
async fn main() {
    load_dotenv();
    let settings = Arc::new(Settings::from_env());
    let (_tx, rx) = oneshot::channel::<()>();
    if let Err(e) = run_server(settings, true, rx).await {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
