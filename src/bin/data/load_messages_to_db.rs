//! Load messages from Telegram chats into MySQL database.
//!
//! Usage: cargo run --bin load_messages_to_db -- [--limit 100] [--days 7] [--chat-id <id>]

use anyhow::{Context, Result};
use chrono::{Duration, Utc};
use clap::Parser;
use dotenvy::dotenv;
use telegram_reader::analysis::archive;
use tracing::info;

use telegram_reader::chat::peer_name;
use telegram_reader::get_client;
use telegram_reader::grammers_client::peer::Peer;

#[derive(Parser)]
struct Args {
    /// Message limit per chat
    #[arg(long, default_value = "100")]
    limit: usize,

    /// Filter messages by last N days
    #[arg(long)]
    days: Option<i64>,

    /// Filter by specific chat ID
    #[arg(long, allow_negative_numbers = true)]
    chat_id: Option<i64>,

    /// Maximum number of chats to process
    #[arg(long, default_value = "50")]
    max_chats: usize,
}

#[derive(Default, Debug)]
struct LoadProgress {
    chats_completed: usize,
    mysql_confirmed: usize,
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv().ok();
    tracing_subscriber::fmt::init();

    let mut progress = LoadProgress::default();
    load(Args::parse(), &mut progress)
        .await
        .with_context(|| format!("Archive import failed, confirmed progress {progress:?}"))?;
    println!(
        "\n🎉 Done! Total loaded: {} messages from {} chats",
        progress.mysql_confirmed, progress.chats_completed
    );
    Ok(())
}

async fn load(args: Args, progress: &mut LoadProgress) -> Result<()> {
    let pool = archive::pool()?;
    let mut conn = pool.get_conn().await?;
    archive::init(&mut conn).await?;

    // Connect to Telegram
    let client = get_client().await?;

    let account_id = client.get_me().await?.raw.id();

    let min_date = args
        .days
        .map(|d| {
            Duration::try_days(d)
                .and_then(|duration| Utc::now().checked_sub_signed(duration))
                .context("invalid --days")
        })
        .transpose()?;

    // Get all dialogs
    let mut dialogs = client.iter_dialogs();

    while let Some(dialog) = dialogs.next().await? {
        if matches!(dialog.peer, Peer::User(_)) {
            continue;
        }

        if matches!(dialog.peer, Peer::Community(_)) {
            continue;
        }
        let chat_id = dialog
            .peer
            .id()
            .bot_api_dialog_id()
            .context("missing dialog identity")?;
        if let Some(target_id) = args.chat_id {
            // Accept the original bare-id filter as well as a canonical signed id.
            if chat_id != target_id && dialog.peer.id().bare_id() != Some(target_id) {
                continue;
            }
        }

        if progress.chats_completed >= args.max_chats {
            break;
        }

        let chat_title = peer_name(&dialog.peer);
        info!("📥 Processing chat: {} (id={})", chat_title, chat_id);

        let mut messages = client
            .iter_messages(telegram_reader::chat::peer_ref(&dialog.peer).await?)
            .limit(args.limit);
        let mut inserted = 0;

        while let Some(m) = messages.next().await? {
            if let Some(min) = min_date {
                if telegram_reader::chat::message_date(&m) < min {
                    break;
                }
            }

            let observed_at = Utc::now().timestamp_micros();
            archive::save_message(&mut conn, account_id, chat_id, &chat_title, &m, observed_at)
                .await
                .with_context(|| format!("MySQL failed at chat {chat_id} message {}", m.id()))?;
            progress.mysql_confirmed += 1;
            inserted += 1;
        }

        info!("  ✅ Loaded: {} messages", inserted);
        progress.chats_completed += 1;
    }

    drop(conn);
    pool.disconnect().await?;

    Ok(())
}
