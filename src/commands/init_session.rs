//! Session initialization command
//!
//! Equivalent to Python's init_session.py

use std::io::{self, Write};

use grammers_client::{peer::User, Client, InvocationError, SignInError};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::session::get_client_for_init;

pub async fn run() -> Result<()> {
    initialize(
        |line| io::stdin().read_line(line),
        Client::request_login_code,
        Client::sign_in,
    )
    .await
}

fn code_request_error(error: InvocationError) -> Error {
    Error::TelegramError(format!("Failed to request code: {error}"))
}

fn sign_in_error(error: SignInError) -> Error {
    Error::TelegramError(format!("Failed to sign in: {error}"))
}

async fn initialize<T>(
    mut read_line: impl FnMut(&mut String) -> io::Result<usize>,
    request_code: impl AsyncFnOnce(&Client, &str, &str) -> std::result::Result<T, InvocationError>,
    sign_in: impl AsyncFnOnce(&Client, &T, &str) -> std::result::Result<User, SignInError>,
) -> Result<()> {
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

    let mut input = String::new();
    read_line(&mut input)?;

    if input.trim() != "YES" {
        println!("\n❌ Отменено. Session файл не создан.");
        return Ok(());
    }

    println!("\n🔄 Создаю новую сессию для {}...", config.phone);
    println!("📱 Ожидайте код подтверждения в Telegram...\n");

    // Connect without existing session
    let client = get_client_for_init().await?;

    // Request login code
    let token = request_code(&client, &config.phone, &config.api_hash)
        .await
        .map_err(code_request_error)?;

    println!("Введите код из Telegram: ");
    io::stdout().flush()?;

    let mut code = String::new();
    read_line(&mut code)?;
    let code = code.trim();

    // Sign in
    let user = sign_in(&client, &token, code)
        .await
        .map_err(sign_in_error)?;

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

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::fixture::{disconnected_client, sample, with_history};
    use grammers_client::{client::LoginToken, peer::Peer};
    use std::io::BufRead;

    async fn request_offline(
        _: &Client,
        phone: &str,
        hash: &str,
    ) -> std::result::Result<LoginToken, InvocationError> {
        disconnected_client().request_login_code(phone, hash).await
    }

    #[tokio::test]
    async fn only_exact_confirmation_requests_a_code() -> Result<()> {
        if !crate::test_support::isolated(&[
            ("TELEGRAM_PHONE", Some("+000")),
            ("TELEGRAM_API_HASH", Some("test")),
        ]) {
            return Ok(());
        }
        with_history(sample().await, async {
            let mut input = &b"yes\n YES \n"[..];
            let mut read = |line: &mut String| input.read_line(line);
            initialize(&mut read, request_offline, Client::sign_in).await?;
            assert!(matches!(
                crate::session::check_session_exists(),
                Err(Error::SessionNotFound(_))
            ));

            let result = initialize(&mut read, request_offline, Client::sign_in).await;
            assert!(matches!(result, Err(Error::TelegramError(e)) if e.contains("Failed to request code")));
            crate::session::check_session_exists()
        })
        .await
    }

    #[tokio::test]
    async fn login_preserves_leading_zeroes_and_reports_only_successful_profiles() -> Result<()> {
        if let Some(output) = crate::test_support::isolated_output(&[
            ("TELEGRAM_PHONE", Some("+000")),
            ("TELEGRAM_API_HASH", Some("test")),
        ]) {
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert_eq!(stdout.matches("Отменено").count(), 1);
            assert_eq!(stdout.matches("Введите код из Telegram").count(), 2);
            assert_eq!(stdout.matches("Имя: Ada").count(), 1);
            assert!(stdout.contains("Username: @ada"));
            assert!(!stdout.contains("01234"));
            return Ok(());
        }
        std::fs::write("config.yml", "telegram: {api_id: 1}")?;
        let data = sample().await;
        let mut users = data.dialogs.iter().filter_map(|dialog| match &dialog.peer {
            Peer::User(user) => Some(user.clone()),
            _ => None,
        });
        let user = users.next().expect("expected user fixture");
        assert!(users.next().is_none());
        with_history(data, async {
            for (script, invalid_code) in [
                ("NO\n", false),
                ("YES\n00000\n", true),
                ("YES\n 01234 \r\n", false),
            ] {
                let mut input = script.as_bytes();
                let result = initialize(
                    |line| input.read_line(line),
                    async |_, phone, hash| {
                        assert_eq!((phone, hash), ("+000", "test"));
                        Ok("challenge")
                    },
                    async |_, token, code| {
                        assert_eq!(*token, "challenge");
                        if code == "01234" {
                            Ok(user.clone())
                        } else {
                            Err(SignInError::InvalidCode)
                        }
                    },
                )
                .await;
                if invalid_code {
                    assert!(matches!(result, Err(Error::TelegramError(e))
                        if e.contains("Failed to sign in") && e.contains("invalid code")));
                } else {
                    result?;
                }
            }
            Ok(())
        })
        .await
    }
}
