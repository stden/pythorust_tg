//! Linear bot - creates Linear issues from Telegram messages.
//!
//! Usage: linear_bot

use telegram_reader::commands::linear_bot;
use telegram_reader::get_client;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt::init();

    let telegram = get_client().await?;

    // The client handle is cloned; `telegram` stays alive and keeps the session lock.
    linear_bot::run_linear_bot(telegram.client.clone()).await?;

    Ok(())
}
