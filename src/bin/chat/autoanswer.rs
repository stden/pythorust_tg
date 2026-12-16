//! AI auto-responder binary.

use telegram_reader::commands::autoanswer;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt::init();
    telegram_reader::runtime::with_metrics(autoanswer::run("gpt-4o-mini")).await?;
    Ok(())
}
