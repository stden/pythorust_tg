//! Session initialization command
//!
//! Equivalent to Python's init_session.py

use std::io::{self, BufRead, Write};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::session::get_client_for_init;

pub async fn run() -> Result<()> {
    run_with_input(&mut io::BufReader::new(io::stdin())).await
}

/// Init flow reading the confirmation and the login code from `input`.
async fn run_with_input(input: &mut (impl BufRead + Send)) -> Result<()> {
    let config = Config::new();

    println!(
        r#"
╔═══════════════════════════════════════════════════════════════╗
║  ИНИЦИАЛИЗАЦИЯ НОВОЙ TELEGRAM СЕССИИ                          ║
╚═══════════════════════════════════════════════════════════════╝

⚠️  КРИТИЧЕСКОЕ ПРЕДУПРЕЖДЕНИЕ:
   Этот скрипт создаст НОВУЮ сессию для номера {}

   ЭТО ПРИВЕДЁТ К:
   - Выходу из Telegram на всех других устройствах
   - Потере активных сессий

   Вы УВЕРЕНЫ, что хотите продолжить?

   Введите 'YES' (заглавными) для подтверждения: "#,
        config.phone
    );

    io::stdout().flush()?;

    let mut answer = String::new();
    input.read_line(&mut answer)?;

    if answer.trim() != "YES" {
        println!("\n❌ Отменено. Session файл не создан.");
        return Ok(());
    }

    println!("\n🔄 Создаю новую сессию для {}...", config.phone);
    println!("📱 Ожидайте код подтверждения в Telegram...\n");

    // Connect without existing session
    let client = get_client_for_init().await?;

    // Request login code
    let token = client
        .request_login_code(&config.phone, &config.api_hash)
        .await
        .map_err(|e| Error::TelegramError(format!("Failed to request code: {}", e)))?;

    println!("Введите код из Telegram: ");
    io::stdout().flush()?;

    let mut code = String::new();
    input.read_line(&mut code)?;
    let code = code.trim();

    // Sign in
    let user = client
        .sign_in(&token, code)
        .await
        .map_err(|e| Error::TelegramError(format!("Failed to sign in: {}", e)))?;

    // Session is auto-saved by SqliteSession

    println!(
        r#"
╔═══════════════════════════════════════════════════════════════╗
║  ✅ СЕССИЯ УСПЕШНО СОЗДАНА                                    ║
╚═══════════════════════════════════════════════════════════════╝

Профиль:
  Имя: {}
  Username: @{}

Файл сессии: telegram_session.session

Теперь вы можете:
1. Запускать команды (read, tg, list-chats и т.д.)
2. Скрипты будут использовать эту сессию автоматически
3. НИКОГДА больше не запускайте init-session!

⚠️  ВАЖНО: Сделайте резервную копию файла telegram_session.session
"#,
        user.full_name(),
        user.username().unwrap_or("не указан"),
    );

    client.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[tokio::test]
    async fn test_run_with_input_stops_unless_confirmed_with_uppercase_yes() {
        for answer in ["yes\n", "NO\n", "\n"] {
            let mut input = io::Cursor::new(format!("{answer}12345\n"));

            run_with_input(&mut input)
                .await
                .expect("cancel is not an error");

            let mut unread = String::new();
            input.read_to_string(&mut unread).unwrap();
            assert_eq!(
                unread, "12345\n",
                "answer {answer:?} must not ask for a code"
            );
        }
    }

    #[tokio::test]
    async fn test_run_with_input_cancels_on_end_of_input() {
        let mut input = io::Cursor::new("");

        assert!(run_with_input(&mut input).await.is_ok());
    }
}
