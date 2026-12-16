//! MySQL chat history shared by the sales and credit Bot API consumers.
use crate::{domain::Conversation, integrations::openai::ChatMessage, queue::Permanent};
use anyhow::{Context, Result};
use mysql_async::{prelude::*, Conn, Pool, Transaction, TxOpts};
use sha2::{Digest, Sha256};
use teloxide::types::User;

const BASE: &str = include_str!("../migrations/002_create_bot_tables.sql");
async fn apply(conn: &mut Conn, migration: &str) -> Result<()> {
    // These migrations contain only simple DDL, with whole-line comments.
    let sql = migration
        .lines()
        .filter(|l| !l.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    for statement in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        conn.query_drop(statement).await?;
    }
    Ok(())
}
pub async fn migrate(pool: &Pool) -> Result<()> {
    let mut conn = pool.get_conn().await?;
    apply(&mut conn, BASE).await?;
    apply(&mut conn, include_str!("../migrations/003_bot_history.sql")).await
}
#[derive(Clone)]
pub struct History {
    pub pool: Pool,
    pub name: &'static str,
}
pub struct Turn<'a> {
    db: &'a History,
    key: Conversation,
    pub session: i64,
    pub message: i64,
    row: i64,
}
impl History {
    /// Serialize creation and /start rotation on the conversation row. Replay
    /// after a crash reuses the incoming message's original session.
    pub async fn begin(
        &self,
        key: Conversation,
        message: i64,
        text: &str,
        user: Option<&User>,
        reply: Option<i64>,
    ) -> Result<Turn<'_>> {
        let mut tx = self.pool.start_transaction(TxOpts::default()).await?;
        let Conversation {
            account,
            chat,
            user: uid,
        } = key;
        if let Some(u) = user {
            tx.exec_drop("INSERT INTO bot_users(id,username,first_name,last_name,language_code,is_premium,is_bot)
              VALUES(?,?,?,?,?,?,?) ON DUPLICATE KEY UPDATE username=VALUES(username),first_name=VALUES(first_name),
              last_name=VALUES(last_name),language_code=VALUES(language_code),is_premium=VALUES(is_premium),last_seen_at=CURRENT_TIMESTAMP",
              (uid,u.username.as_deref().unwrap_or_default(),&u.first_name,u.last_name.as_deref().unwrap_or_default(),
               u.language_code.as_deref().unwrap_or_default(),u.is_premium,u.is_bot)).await?;
        }
        tx.exec_drop(
            "INSERT INTO bot_conversations(account_id,chat_id,user_id) VALUES(?,?,?)
           ON DUPLICATE KEY UPDATE account_id=VALUES(account_id)",
            (account, chat, uid),
        )
        .await?;
        let active: Option<i64> = tx
            .exec_first(
                "SELECT session_id FROM bot_conversations
           WHERE account_id=? AND chat_id=? AND user_id=? FOR UPDATE",
                (account, chat, uid),
            )
            .await?
            .context("missing conversation")?;
        let stored: Option<(i64, i64)> = tx
            .exec_first(
                "SELECT session_id,row_id FROM bot_history_keys
          WHERE account_id=? AND chat_id=? AND message_id=? AND user_id=?",
                (account, chat, message, uid),
            )
            .await?;
        let (session, row) = if let Some(existing) = stored {
            existing
        } else {
            let session = match active {
                Some(id) if text != "/start" => id,
                old => {
                    if let Some(id) = old {
                        tx.exec_drop("UPDATE bot_sessions SET is_active=FALSE,session_end=CURRENT_TIMESTAMP WHERE id=?",(id,)).await?;
                    }
                    tx.exec_drop(
                        "INSERT INTO bot_sessions(user_id,bot_name) VALUES(?,?)",
                        (uid, self.name),
                    )
                    .await?;
                    let id: i64 = tx
                        .query_first("SELECT LAST_INSERT_ID()")
                        .await?
                        .context("missing session id")?;
                    tx.exec_drop("UPDATE bot_conversations SET session_id=? WHERE account_id=? AND chat_id=? AND user_id=?",(id,account,chat,uid)).await?;
                    id
                }
            };
            let row = self
                .record(
                    &mut tx,
                    key,
                    session,
                    Entry {
                        message,
                        text,
                        reply,
                        direction: "incoming",
                    },
                )
                .await?;
            (session, row)
        };
        tx.commit().await?;
        Ok(Turn {
            db: self,
            key,
            session,
            message,
            row,
        })
    }
    async fn record(
        &self,
        tx: &mut Transaction<'_>,
        key: Conversation,
        session: i64,
        entry: Entry<'_>,
    ) -> Result<i64> {
        tx.exec_drop("INSERT INTO bot_messages(telegram_message_id,user_id,bot_name,direction,message_text,reply_to_message_id)
         VALUES(?,?,?,?,?,?)",(entry.message,key.user,self.name,entry.direction,entry.text,entry.reply)).await?;
        let id: i64 = tx
            .query_first("SELECT LAST_INSERT_ID()")
            .await?
            .context("missing history id")?;
        tx.exec_drop(
            "INSERT INTO bot_history_keys(account_id,chat_id,message_id,user_id,session_id,row_id)
          VALUES(?,?,?,?,?,?)",
            (key.account, key.chat, entry.message, key.user, session, id),
        )
        .await?;
        Ok(id)
    }
}
struct Entry<'a> {
    message: i64,
    text: &'a str,
    reply: Option<i64>,
    direction: &'static str,
}
impl Turn<'_> {
    pub async fn outgoing(&self, message: i64, text: &str) -> Result<()> {
        let mut tx = self.db.pool.start_transaction(TxOpts::default()).await?;
        let prior:Option<i64>=tx.exec_first("SELECT row_id FROM bot_history_keys WHERE account_id=? AND chat_id=? AND message_id=?",
            (self.key.account,self.key.chat,message)).await?;
        if prior.is_none() {
            self.db
                .record(
                    &mut tx,
                    self.key,
                    self.session,
                    Entry {
                        message,
                        text,
                        reply: Some(self.message),
                        direction: "outgoing",
                    },
                )
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
    pub async fn history(&self) -> Result<Vec<(String, String)>> {
        let mut c = self.db.pool.get_conn().await?;
        let mut rows:Vec<(String,String)>=c.exec("SELECT m.direction,m.message_text FROM bot_history_keys k
            JOIN bot_messages m ON m.id=k.row_id WHERE k.account_id=? AND k.chat_id=? AND k.user_id=? AND k.session_id=?
            AND k.row_id<? ORDER BY k.row_id DESC LIMIT 20",
            (self.key.account,self.key.chat,self.key.user,self.session,self.row)).await?;
        rows.reverse();
        Ok(rows)
    }
    pub async fn messages(
        &self,
        model: &str,
        system: &str,
        current: &str,
        previous: Vec<(String, String)>,
    ) -> Result<Vec<ChatMessage>> {
        let mut c = self.db.pool.get_conn().await?;
        c.exec_drop(
            "UPDATE bot_history_keys SET model=?,prompt_sha256=? WHERE row_id=?",
            (model, Sha256::digest(system.as_bytes()).to_vec(), self.row),
        )
        .await?;
        // Reserve output space and framing. For byte-level BPE the UTF-8 byte
        // count is a conservative input token upper bound, not an estimate of cost.
        let budget = if model.starts_with("gpt-4o") {
            32_768
        } else {
            3_000
        };
        context(system, current, previous, budget)
    }
}
fn context(
    system: &str,
    current: &str,
    previous: Vec<(String, String)>,
    budget: usize,
) -> Result<Vec<ChatMessage>> {
    let mut remaining = budget
        .checked_sub(system.len() + current.len() + 24)
        .ok_or_else(|| Permanent("prompt and current input exceed token budget".into()))?;
    let item = |role: &str, content: String| ChatMessage {
        role: role.to_owned(),
        content: Some(content),
    };
    let mut messages = vec![item("user", current.to_string())];
    for (dir, text) in previous.into_iter().rev() {
        let Some(left) = remaining.checked_sub(text.len() + 8) else {
            break;
        };
        remaining = left;
        messages.push(item(
            if dir == "outgoing" {
                "assistant"
            } else {
                "user"
            },
            text,
        ));
    }
    messages.push(item("system", system.to_string()));
    messages.reverse();
    Ok(messages)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_context_keeps_newest_complete_turns_and_one_current_input() {
        let previous = vec![
            ("incoming".into(), "old".repeat(300)),
            ("outgoing".into(), "recent".into()),
        ];
        let messages = context("system", "новый", previous, 64).unwrap();
        assert_eq!(
            messages
                .iter()
                .map(|m| m.content.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["system", "recent", "новый"]
        );
        assert_eq!(messages[1].role, "assistant");
        assert!(context("system", "input", vec![], 8).is_err());
    }
    #[tokio::test]
    #[ignore = "explicit disposable TEST_MYSQL_URL required"]
    async fn test_migration_legacy_context_and_redelivery() -> Result<()> {
        let pool = Pool::new(std::env::var("TEST_MYSQL_URL")?.as_str());
        let mut c = pool.get_conn().await?;
        use crate::analytics::ab_testing::{ABTestManager, PromptVariant};
        ABTestManager::new(
            pool.clone(),
            "test",
            "greeting",
            vec![PromptVariant::new("one", "hello")],
        )
        .await?;
        apply(&mut c, BASE).await?;
        let seed = rand::random_range(10_000..i64::MAX);
        c.exec_drop("INSERT INTO bot_messages(telegram_message_id,user_id,bot_name,direction,message_text) VALUES(1,?,'sales','incoming','ambiguous')",(seed,)).await?;
        migrate(&pool).await?;
        migrate(&pool).await?;
        let db = History {
            pool: pool.clone(),
            name: "sales",
        };
        let key = Conversation {
            account: seed,
            chat: -1,
            user: seed,
        };
        let first = db.begin(key, 2, "first", None, None).await?;
        assert!(first.history().await?.is_empty());
        first.outgoing(3, "answer").await?;
        first.outgoing(3, "answer").await?;
        let other = db
            .begin(Conversation { chat: 1, ..key }, 2, "elsewhere", None, None)
            .await?;
        assert!(other.history().await?.is_empty());
        assert_ne!(other.session, first.session);
        let next = db.begin(key, 4, "second", None, None).await?;
        assert_eq!(
            next.history().await?,
            vec![
                ("incoming".into(), "first".into()),
                ("outgoing".into(), "answer".into())
            ]
        );
        assert_eq!(next.session, first.session);
        let reset = db.begin(key, 5, "/start", None, None).await?;
        assert_ne!(reset.session, first.session);
        assert!(reset.history().await?.is_empty());
        assert_eq!(
            db.begin(key, 5, "/start", None, None).await?.session,
            reset.session
        );
        let preserved: Option<String> = c
            .exec_first(
                "SELECT message_text FROM bot_messages WHERE user_id=? AND telegram_message_id=1",
                (seed,),
            )
            .await?;
        assert_eq!(preserved.as_deref(), Some("ambiguous"));
        Ok(())
    }
}
