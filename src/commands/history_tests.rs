//! Exercise the CLI commands with a private SQLite session and offline peers.
use super::*;
use crate::{
    history::fixture::{sample, with_history, Conversation},
    session,
    test_support::isolated,
    Error,
};
use anyhow::Result;
use serde_json::Value;
use std::fs;

async fn conversation() -> Result<Conversation> {
    fs::write(
        "config.yml",
        r#"
telegram: {api_id: 1, api_hash: test, phone: "+000"}
user: {id: 900}
chats:
  team: {type: group, id: 22}
  news: {type: channel, id: 33}
  person: {type: user, id: 11}
  by_name: {type: username, username: ada}
  absent: {type: group, id: 404}
  unknown: {type: username, username: nobody}
"#,
    )?;
    drop(session::create_session().await?);
    Ok(sample().await)
}

#[tokio::test]
async fn test_session_cancellation_and_reopening() -> Result<()> {
    if !isolated(&[("TELEGRAM_PHONE", Some("+000"))]) {
        return Ok(());
    }
    // The child has closed stdin. EOF must never confirm a login.
    init_session::run().await?;
    assert!(matches!(
        session::get_client().await,
        Err(Error::SessionNotFound(_))
    ));
    with_history(sample().await, async {
        let mut client = session::get_client_for_init().await?;
        assert!(client.take_updates().is_some());
        assert!(client.take_updates().is_none());
        client.save()?;
        drop(client);
        session::get_client().await?.save()?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_dialog_formats_and_missing_last_message() -> Result<()> {
    if !isolated(&[]) {
        return Ok(());
    }
    with_history(conversation().await?, async {
        active_chats::run(2).await?;
        dialogs::run(3, "json", Some("out/dialogs.json".into())).await?;
        let rows: Vec<Value> = serde_json::from_slice(&fs::read("out/dialogs.json")?)?;
        assert_eq!(
            rows.iter()
                .map(|row| row["id"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            [33, 11, 22]
        );
        assert_eq!(rows[2]["title"], "Team");
        assert_eq!(rows[2]["chat_type"], "group");
        assert!(rows
            .iter()
            .all(|row| row["unread"] == 2 && row["last_message"].is_string()));
        dialogs::run(3, "yaml", Some("out/dialogs.yaml".into())).await?;
        let yaml: Vec<Value> = serde_yaml::from_slice(&fs::read("out/dialogs.yaml")?)?;
        assert_eq!(rows, yaml);
        dialogs::run(1, "table", Some("out/dialogs.txt".into())).await?;
        let table = fs::read_to_string("out/dialogs.txt")?;
        assert!(table.contains("| Ada"));
        assert!(!table.contains("Team"));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_list_chats_recovers_corrupt_cache_then_filters_without_history() -> Result<()> {
    const CACHE: &str = "cache/dialogs.json";
    if !isolated(&[
        ("LIST_CHATS_CACHE_PATH", Some(CACHE)),
        ("LIST_CHATS_DISABLE_CACHE", None),
        ("LIST_CHATS_CACHE_TTL_SECS", Some("300")),
        ("LIST_CHATS_MAX_DIALOGS", Some("3")),
        ("LIST_CHATS_PARALLEL", Some("2")),
    ]) {
        return Ok(());
    }
    fs::create_dir("cache")?;
    fs::write(CACHE, "{bad")?;
    with_history(conversation().await?, list_chats::run(3)).await?;
    let cache: Value = serde_json::from_slice(&fs::read(CACHE)?)?;
    assert_eq!(cache["chats"].as_array().unwrap().len(), 3);
    let all: Value = serde_yaml::from_slice(&fs::read("chats.yml")?)?;
    assert_eq!(all["chats"][0]["id"], 33);
    let mut empty = sample().await;
    empty.dialogs.clear();
    with_history(
        empty,
        list_chats::run_with_filter(1, list_chats::ChatFilter::Groups),
    )
    .await?;
    let groups: Value = serde_yaml::from_slice(&fs::read("chats.yml")?)?;
    assert_eq!(groups["chats"].as_array().unwrap().len(), 1);
    assert_eq!(groups["chats"][0], all["chats"][2]);
    assert_eq!(groups["chats"][0]["title"], "Team");
    Ok(())
}

#[tokio::test]
async fn test_markdown_downloads_are_chronological_and_limited() -> Result<()> {
    if !isolated(&[]) {
        return Ok(());
    }
    let data = sample().await;
    let client = data.client.clone();
    with_history(data, async {
        let user_path = download_user_chat::download_user_chat(&client, "22", 3).await?;
        assert!(fs::read_to_string(user_path)?.contains("[Media]"));
        let path = download_chat::download_chat(&client, 22, 10).await?;
        assert_eq!(path, "chats/Team.md");
        let text = fs::read_to_string(path)?;
        assert!(text.starts_with("# Team\nChat ID: 22\nMessages: 3"));
        let (first, last) = text.split_once("[Media]").unwrap();
        assert!(first.contains("спасибо"));
        assert!(last.contains("Rust"));
        assert_eq!(text.matches("**Ada**").count(), 3);
        let path = download_user_chat::download_user_chat(&client, "@ada", 2).await?;
        assert_eq!(path, "chats/ada.md");
        let text = fs::read_to_string(path)?;
        assert!(text.starts_with("# Chat with Ada\nUsername: @ada\nMessages: 2"));
        assert!(text.contains("On it"));
        assert!(!text.contains("Review please"));
        assert!(matches!(
            download_user_chat::download_user_chat(&client, "@missing", 1).await,
            Err(Error::ChatNotFound(_))
        ));
        assert!(matches!(
            download_chat::download_chat(&client, 404, 1).await,
            Err(Error::ChatNotFound(_))
        ));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_export_file_names_media_and_outgoing_messages() -> Result<()> {
    if !isolated(&[]) {
        return Ok(());
    }
    with_history(conversation().await?, async {
        export::run("ada", None, 2).await?;
        let text = fs::read_to_string("ada.md")?;
        assert!(text.starts_with("# Чат с @ada"));
        assert!(text.contains("Я: On it"));
        assert!(text.contains("Ada: !linear Release"));
        assert!(!text.contains("Review please"));
        export::run("22", Some("group.md"), 10).await?;
        assert!(fs::read_to_string("group.md")?.contains("Team: [Media]"));
        export::run("33", Some("channel.md"), 10).await?;
        assert!(fs::read_to_string("channel.md")?.contains("News: Release notes"));
        assert!(matches!(
            export::run("missing", None, 1).await,
            Err(Error::ChatNotFound(_))
        ));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_read_and_tg_use_aliases_and_numeric_fallback() -> Result<()> {
    if !isolated(&[("ZOOM_URL_PATTERN", None)]) {
        return Ok(());
    }
    with_history(conversation().await?, async {
        read::run("team", Some(3), false, false).await?;
        let text = fs::read_to_string("team.md")?;
        assert!(text.contains("Ada: Работа с Rust"));
        assert!(!text.contains("[Media]"));
        read::run("22", Some(3), false, false).await?;
        assert_eq!(fs::read_to_string("22.md")?, text);
        read::run("person", None, false, false).await?;
        assert!(fs::read_to_string("person.md")?.contains("Review please"));
        read::run("news", None, false, true).await?;
        assert!(fs::read_to_string("news.md")?.contains("Release notes"));
        assert!(matches!(
            read::run("absent", None, false, false).await,
            Err(Error::ChatNotFound(_))
        ));
        tg::run("team", 3).await?;
        assert!(fs::read_to_string("team.md")?.contains("[Media]"));
        tg::run("news", 3).await?;
        assert!(fs::read_to_string("news.md")?.contains("News: Release notes"));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_read_preserves_previous_export_on_failed_message_fetch() -> Result<()> {
    if !isolated(&[]) {
        return Ok(());
    }
    fs::write("team.md", "previous export")?;
    let result = crate::history::fixture::with_failed_history(
        conversation().await?,
        read::run("team", None, false, false),
    )
    .await;
    assert!(matches!(result, Err(Error::TelegramError(_))));
    assert_eq!(fs::read_to_string("team.md")?, "previous export");
    session::SessionLock::acquire()?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn test_read_propagates_disk_full_and_releases_session_lock() -> Result<()> {
    if !isolated(&[]) {
        return Ok(());
    }
    let mut data = conversation().await?;
    // Exceed the writer buffer so the error occurs during message export.
    data.message_mut(3).message = "x".repeat(64 * 1024);
    std::os::unix::fs::symlink("/dev/full", "team.md")?;
    let result = with_history(data, read::run("team", Some(1), false, false)).await;
    assert!(
        matches!(result, Err(Error::IoError(err)) if err.kind() == std::io::ErrorKind::StorageFull)
    );
    session::SessionLock::acquire()?;
    Ok(())
}

#[tokio::test]
async fn test_hunt_combines_criteria_and_keeps_best_result_per_user() -> Result<()> {
    if !isolated(&[]) {
        return Ok(());
    }
    with_history(conversation().await?, async {
        let mut criteria = HuntCriteria {
            keywords: vec!["Rust".into()],
            required_keywords: vec!["работа".into()],
            patterns: vec!["программир.*".into(), "[".into()],
            ..Default::default()
        };
        let users = hunt_users("team", criteria.clone(), 10).await?;
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].user_id, 11);
        assert_eq!(users[0].message_count, 1);
        assert_eq!(users[0].keywords_found.len(), 3);
        assert_eq!(users[0].score, 50.0);
        hunt::print_results(&users, 1);
        assert!(hunt::export_csv(&users).contains(r#"11,"ada","Ada",1,50.0,"#));
        criteria.exclude_keywords.push("RUST".into());
        assert!(hunt_users("team", criteria, 2).await?.is_empty());
        assert!(hunt_users("news", HuntCriteria::default(), 10)
            .await?
            .is_empty());
        let results = hunt::hunt_multiple_chats(
            &["absent", "team", "person"],
            HuntCriteria {
                keywords: vec!["Rust".into(), "Review".into(), "Release".into()],
                ..Default::default()
            },
            10,
        )
        .await?;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].message_count, 2);
        assert!(results[0]
            .matching_messages
            .contains(&"Review please".to_owned()));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_moderation_counts_messages_and_individual_words() -> Result<()> {
    if !isolated(&[]) {
        return Ok(());
    }
    let mut data = conversation().await?;
    if let grammers_tl_types::enums::Message::Message(message) = &mut data.messages[3].raw {
        message.message = "Блядь, блядь!".into();
    }
    with_history(data, async {
        let stats = moderate::analyze("team", 2).await?;
        assert_eq!(stats.total_messages, 2);
        assert_eq!(stats.messages_with_profanity, 1);
        assert_eq!(stats.offenders["@ada"], 1);
        assert_eq!(stats.word_frequency["блядь"], 2);
        assert_eq!(stats.profanity_rate(), 50.0);
        assert_eq!(moderate::analyze("news", 10).await?.profanity_rate(), 0.0);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_like_sender_and_title_filters() -> Result<()> {
    if !isolated(&[]) {
        return Ok(());
    }
    with_history(conversation().await?, async {
        let logs = crate::test_support::capture_logs();
        let result = like::like_user_messages("Te", "@nobody", Default::default()).await?;
        assert!(logs.text().contains("Found chat: Team"));
        assert_eq!(result.messages_scanned, 3);
        assert_eq!(result.skipped_count, 3);
        assert_eq!(result.liked_count, 0);
        assert_eq!(result.error_count, 0);
        let failed = like::like_user_messages("team", "@ada", Default::default()).await?;
        assert_eq!(failed.error_count, 3);
        assert_eq!(failed.liked_count, 0);
        like::run("news", "@ada", None, 5).await?;
        like::run("person", "@nobody", Some("👍"), 2).await?;
        assert!(matches!(
            like::run("absent", "@ada", None, 1).await,
            Err(Error::ChatNotFound(_))
        ));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_react_recent_ids_and_sender_filters() -> Result<()> {
    if !isolated(&[]) {
        return Ok(());
    }
    with_history(conversation().await?, async {
        let recent = |chat: &str, user_id| react::ReactArgs {
            chat: chat.into(),
            emoji: "👍".into(),
            ids: vec![],
            file: None,
            recent: 2,
            user_id: Some(user_id),
            delay_ms: 0,
            dry_run: true,
        };
        react::run(recent("team", 11)).await?;
        react::run(recent("news", 33)).await?;
        assert!(matches!(
            react::run(recent("person", 33)).await,
            Err(Error::InvalidArgument(_))
        ));
        fs::write("ids.txt", "1,3\n2 1")?;
        react::run(react::ReactArgs {
            file: Some("ids.txt".into()),
            ids: vec!["3".into()],
            ..recent("team", 11)
        })
        .await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_send_distinguishes_unknown_recipients_from_transport_errors() -> Result<()> {
    if !isolated(&[("VIRAL_QUESTIONS", Some("missing::Ignored||TEAM::Question"))]) {
        return Ok(());
    }
    with_history(conversation().await?, async {
        for name in ["@nobody", "123", "unknown", "absent", "not-in-config"] {
            assert!(
                matches!(
                    send_message::run(name, "offline").await,
                    Err(Error::InvalidArgument(_))
                ),
                "{name}"
            );
        }
        for name in ["@ada", "11", "by_name", "person", "team", "news"] {
            assert!(
                matches!(
                    send_message::run(name, "offline").await,
                    Err(Error::TelegramError(_))
                ),
                "{name}"
            );
        }
        assert!(matches!(
            send_viral::run().await,
            Err(Error::TelegramError(_))
        ));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_delete_link_filter_and_unengaged_replies() -> Result<()> {
    if !isolated(&[("ZOOM_URL_PATTERN", Some("Release"))]) {
        return Ok(());
    }
    with_history(conversation().await?, async {
        for name in ["ada", "22", "33"] {
            delete_zoom::run(name, 2).await?;
        }
        assert!(matches!(
            delete_zoom::run("nobody", 1).await,
            Err(Error::ChatNotFound(_))
        ));
        fs::write("config.yml", "user: {id: 11}\n")?;
        read::run("ada", Some(3), true, false).await?;
        let text = fs::read_to_string("ada.md")?;
        assert!(text.contains("Review please"));
        assert!(!text.contains("Release"));
        read::run("22", Some(3), true, false).await?;
        assert!(!fs::read_to_string("22.md")?.contains("Rust"));
        Ok(())
    })
    .await
}

fn flood_wait() -> grammers_client::InvocationError {
    grammers_client::InvocationError::Rpc(
        grammers_tl_types::types::RpcError {
            error_code: 420,
            error_message: "FLOOD_WAIT_2".into(),
        }
        .into(),
    )
}

#[tokio::test(start_paused = true)]
async fn test_send_routes_to_the_resolved_recipient() -> Result<()> {
    use delivery::{Delivery, INTERCEPT};
    use std::{cell::RefCell, rc::Rc};
    if !isolated(&[(
        "VIRAL_QUESTIONS",
        Some("ignored::||missing::Skip||TEAM::Question"),
    )]) {
        return Ok(());
    }
    let sent = Rc::new(RefCell::new(Vec::new()));
    let record = sent.clone();
    let handler = Box::new(move |action: &Delivery<'_>| {
        let Delivery::Text(peer, text) = action else {
            panic!("expected a text message")
        };
        record
            .borrow_mut()
            .push((peer.id.bare_id().unwrap(), text.to_string()));
        Ok(())
    });
    let targets = [
        ("@ada", 11),
        ("11", 11),
        ("person", 11),
        ("by_name", 11),
        ("team", 22),
        ("news", 33),
    ];
    let data = conversation().await?;
    let campaign = sample().await;
    INTERCEPT
        .scope(handler, async {
            crate::history::fixture::with_failed_dialogs(data, async {
                for (name, _) in targets {
                    Box::pin(send_message::run(name, name)).await?;
                }
                Ok::<_, Error>(())
            })
            .await?;
            with_history(campaign, send_viral::run()).await
        })
        .await?;
    let mut expected = targets.map(|(name, id)| (id, name.to_string())).to_vec();
    expected.push((22, "Question".to_owned()));
    assert_eq!(*sent.borrow(), expected);
    Ok(())
}

#[tokio::test]
async fn test_deletions_keep_replied_to_messages_and_foreign_links() -> Result<()> {
    use delivery::{Delivery, INTERCEPT};
    use std::{cell::RefCell, rc::Rc};
    if !isolated(&[("ZOOM_URL_PATTERN", Some("Release"))]) {
        return Ok(());
    }
    let deleted = Rc::new(RefCell::new(Vec::new()));
    let record = deleted.clone();
    let handler = Box::new(move |action: &Delivery<'_>| {
        let Delivery::Delete(peer, id) = action else {
            panic!("expected a deletion")
        };
        record.borrow_mut().push((peer.id.bare_id().unwrap(), *id));
        Ok(())
    });
    with_history(
        conversation().await?,
        INTERCEPT.scope(handler, async {
            read::run("news", Some(3), true, false).await?;
            assert!(deleted.borrow().is_empty());
            delete_zoom::run("ada", 3).await?;
            fs::write("config.yml", "user: {id: 11}\n")?;
            read::run("ada", Some(3), true, false).await?;
            read::run("22", Some(3), true, false).await?;
            assert_eq!(
                *deleted.borrow(),
                [(11, 6), (11, 6), (22, 1), (22, 2), (22, 3)]
            );
            Ok(())
        }),
    )
    .await
}

#[tokio::test(start_paused = true)]
async fn test_bulk_reactions_deduplicate_ids_and_stop_on_rate_limit() -> Result<()> {
    use delivery::{Delivery, INTERCEPT};
    use grammers_tl_types::enums::{InputPeer, Reaction};
    use std::{cell::RefCell, rc::Rc};
    if !isolated(&[]) {
        return Ok(());
    }
    let logs = crate::test_support::capture_logs();
    let sent = Rc::new(RefCell::new(Vec::new()));
    let record = sent.clone();
    let handler = Box::new(move |action: &Delivery<'_>| {
        let Delivery::Reaction(request) = action else {
            panic!("expected a reaction")
        };
        assert!(matches!(&request.peer,InputPeer::User(user) if user.user_id == 11));
        assert!(
            matches!(request.reaction.as_deref(),Some([Reaction::Emoji(emoji)]) if emoji.emoticon == "👍")
        );
        record.borrow_mut().push(request.msg_id);
        if request.msg_id == 5 {
            return Err(flood_wait());
        }
        Ok(())
    });
    let args = || react::ReactArgs {
        chat: "person".into(),
        emoji: "👍".into(),
        ids: vec!["6 6 5 4".into()],
        file: None,
        recent: 0,
        user_id: None,
        delay_ms: 50,
        dry_run: false,
    };
    with_history(conversation().await?, async {
        react::run(args()).await?;
        INTERCEPT.scope(handler, react::run(args())).await?;
        assert_eq!(*sent.borrow(), [6, 5]);
        assert!(logs.text().contains("Rate limit detected"));
        Ok(())
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn test_like_pauses_before_continuing_after_flood_wait() -> Result<()> {
    use delivery::{Delivery, INTERCEPT};
    use tokio::time::Instant;
    if !isolated(&[]) {
        return Ok(());
    }
    let start = Instant::now();
    let handler = Box::new(move |action: &Delivery<'_>| {
        let Delivery::Like(peer, id, emoji) = action else {
            panic!("expected a like")
        };
        assert_eq!(peer.id.bare_id(), Some(22));
        assert_eq!(*emoji, "❤️");
        if *id == 3 {
            return Err(flood_wait());
        }
        assert!(start.elapsed().as_secs() >= 3);
        Ok(())
    });
    let stats = with_history(
        conversation().await?,
        INTERCEPT.scope(
            handler,
            like::like_user_messages("team", "@ada", Default::default()),
        ),
    )
    .await?;
    assert_eq!(stats.liked_count, 2);
    assert_eq!(stats.error_count, 0);
    Ok(())
}

#[tokio::test]
async fn test_hunt_ranks_users_and_respects_time_window() -> Result<()> {
    if !isolated(&[]) {
        return Ok(());
    }
    let mut data = conversation().await?;
    let mut other = crate::history::fixture::sample_person(12, Some("Bo"), None, false).await;
    // Keep an out-of-order message, plus a user outside the one-day cutoff.
    let mut old = other.messages[3].clone();
    if let grammers_tl_types::enums::Message::Message(message) = &mut old.raw {
        message.date -= 3 * 86400;
    }
    data.messages.swap(3, 5);
    data.messages.push(other.messages.remove(3));
    data.messages.push(old);
    with_history(data, async {
        let ranked = hunt::hunt_multiple_chats(&["team"], Default::default(), 10).await?;
        assert_eq!(ranked.len(), 2);
        assert_eq!((ranked[0].user_id, ranked[0].message_count), (11, 2));
        assert_eq!((ranked[1].user_id, ranked[1].message_count), (12, 1));
        assert!(ranked[0].score > ranked[1].score);
        hunt::print_results(&ranked, 2);
        let older = hunt_users(
            "team",
            HuntCriteria {
                days_back: 5,
                ..Default::default()
            },
            10,
        )
        .await?;
        assert!(older.iter().all(|user| user.message_count == 2));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_download_preserves_captions_and_non_user_senders() -> Result<()> {
    use grammers_tl_types::enums::Message;
    if !isolated(&[]) {
        return Ok(());
    }
    let mut data = conversation().await?;
    let client = data.client.clone();
    if let Message::Message(msg) = &mut data.messages[4].raw {
        msg.message = "Card".into();
        msg.from_id = Some(data.dialogs[1].peer.id().into());
    }
    if let Message::Message(msg) = &mut data.messages[5].raw {
        msg.from_id = None;
    }
    with_history(data, async {
        let path = download_chat::download_chat(&client, 22, 3).await?;
        let text = fs::read_to_string(path)?;
        assert!(text.contains("**Team**"));
        assert!(text.contains("**Unknown**"));
        assert!(text.contains("Card [Media]"));
        let path = download_user_chat::download_user_chat(&client, "22", 5).await?;
        assert!(fs::read_to_string(path)?.contains("Card [Media]"));
        for path in [
            download_chat::download_chat(&client, 33, 1).await?,
            download_user_chat::download_user_chat(&client, "33", 1).await?,
        ] {
            assert!(fs::read_to_string(path)?.contains("**News**"));
        }
        let skipped = like::like_user_messages("team", "@missing", Default::default()).await?;
        assert_eq!(skipped.skipped_count, 3);
        react::run(react::ReactArgs {
            chat: "team".into(),
            emoji: "👍".into(),
            ids: vec![],
            file: None,
            recent: 2,
            user_id: Some(22),
            delay_ms: 0,
            dry_run: true,
        })
        .await?;
        tg::run("team", 3).await?;
        assert!(fs::read_to_string("team.md")?.contains("Team: Card"));
        read::run("team", Some(3), false, false).await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_export_sender_fallbacks() -> Result<()> {
    if !isolated(&[]) {
        return Ok(());
    }
    for (username, expected) in [(Some("handle"), "@handle"), (None, "Неизвестный")] {
        let data = crate::history::fixture::sample_person(11, None, username, false).await;
        let mut writer = crate::export::ExportWriter::new("contact")?;
        assert_eq!(writer.get_sender_name(11, &data.messages[0]), expected);
    }
    Ok(())
}

#[tokio::test]
async fn test_database_commands_surface_connection_errors() -> Result<()> {
    // TCP port zero cannot be assigned to a listening server.
    if !isolated(&[
        ("MYSQL_HOST", Some("127.0.0.1")),
        ("MYSQL_PORT", Some("0")),
        ("MYSQL_DATABASE", Some("unused")),
        ("MYSQL_USER", Some("test")),
        ("MYSQL_PASSWORD", Some("test")),
    ]) {
        return Ok(());
    }
    with_history(conversation().await?, async {
        assert!(matches!(
            export_chats_mysql::run(1).await,
            Err(Error::ConnectionError(_))
        ));
        let error = lightrag::load_messages(1).await.unwrap_err();
        assert!(error.to_string().contains("failed to connect to MySQL"));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_reply_propagates_disconnected_transport_error() {
    let history = sample().await;
    let message = &history.messages[0];
    let result = delivery::Delivery::Reply(message, "queued")
        .send(&history.client)
        .await;
    assert!(matches!(
        result,
        Err(grammers_client::InvocationError::Dropped)
    ));
}
