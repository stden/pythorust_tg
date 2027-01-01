//! Compatibility command with DATABASE_URL precedence and no dialog limit.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt::init();
    let pool = telegram_reader::analysis::archive::pool()?;
    telegram_reader::commands::export_chats_mysql::run_with_pool(pool, 0).await?;
    Ok(())
}
