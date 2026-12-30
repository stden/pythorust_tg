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

    telegram_reader::runtime::with_metrics(linear_bot::run_linear_bot(telegram)).await?;

    Ok(())
}
