//! Chat export and LLM-prompt formatting benchmarks (per-message work over a whole chat).

use chrono::{DateTime, Utc};
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use grammers_tl_types as tl;
use std::hint::black_box;
use telegram_reader::export::ExportWriter;
use telegram_reader::python::{format_messages_for_llm, get_chat_metadata, MessageData};
use telegram_reader::reactions::extract_reactions;

/// Chat sizes in messages.
const MESSAGE_COUNTS: [usize; 3] = [100, 1_000, 10_000];
/// Messages per `extract_reactions` iteration.
const REACTION_MESSAGE_COUNT: usize = 1_000;

const SENDERS: [&str; 6] = ["Ivan", "Maria", "Oleg", "Anna", "@dmitry_dev", "Elena"];
const TEXTS: [&str; 4] = [
    "Привет всем! Кто-нибудь уже пробовал новый релиз? Интересно, как там с производительностью.",
    "Сегодня в 19:00 встречаемся у метро, не опаздывайте 🔥",
    "Документация лежит тут: https://docs.example.com/guide, раздел про конфигурацию",
    "Спасибо, всё заработало!",
];
const EMOJIS: [&str; 3] = ["", "👍🔥", "❤️😂👍"];

fn timestamp(i: usize) -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000 + i as i64 * 61, 0).expect("valid timestamp")
}

/// Writes a whole chat the way `commands::tg` does: text messages without timestamp,
/// every 5th message is media with timestamp and a media marker.
fn export_writer_benchmark(c: &mut Criterion) {
    let dir = tempfile::tempdir().expect("failed to create temp dir");
    let chat_path = dir.path().join("bench_chat");
    let chat_name = chat_path.to_str().expect("temp path is valid UTF-8");
    let mut group = c.benchmark_group("export_writer");

    for count in MESSAGE_COUNTS {
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(BenchmarkId::from_parameter(count), &count, |b, &count| {
            b.iter(|| {
                let mut writer = ExportWriter::new(chat_name).expect("failed to create export");
                writer
                    .write_header("Напиши сообщение которое соберёт максимум лайков:")
                    .expect("failed to write header");
                for i in 0..count {
                    let is_media = i.is_multiple_of(5);
                    writer
                        .write_message(
                            SENDERS[i % SENDERS.len()],
                            black_box(TEXTS[i % TEXTS.len()]),
                            EMOJIS[i % EMOJIS.len()],
                            is_media.then(|| timestamp(i)),
                            is_media.then_some("[Media]"),
                        )
                        .expect("failed to write message");
                }
                writer.finish().expect("failed to flush export");
            });
        });
    }
    group.finish();
}

fn reaction(i: usize) -> tl::enums::ReactionCount {
    let reaction = match i % 4 {
        0 => tl::enums::Reaction::Emoji(tl::types::ReactionEmoji {
            emoticon: "👍".into(),
        }),
        1 => tl::enums::Reaction::Emoji(tl::types::ReactionEmoji {
            emoticon: "🔥".into(),
        }),
        2 => tl::enums::Reaction::CustomEmoji(tl::types::ReactionCustomEmoji {
            document_id: 5_000_000_000 + i as i64,
        }),
        _ => tl::enums::Reaction::Paid,
    };
    tl::enums::ReactionCount::Count(tl::types::ReactionCount {
        chosen_order: None,
        reaction,
        count: (i % 9) as i32 + 1,
    })
}

/// Reactions attached to message `i`: 0..=6 reaction kinds per message.
fn message_reactions(i: usize) -> Option<tl::enums::MessageReactions> {
    let kinds = i % 7;
    if kinds == 0 {
        return None;
    }
    Some(tl::enums::MessageReactions::Reactions(
        tl::types::MessageReactions {
            min: false,
            can_see_list: false,
            reactions_as_tags: false,
            results: (0..kinds).map(|k| reaction(i + k)).collect(),
            recent_reactions: None,
            top_reactors: None,
        },
    ))
}

/// `extract_reactions` runs once per message (via `count_reactions`) in digest and
/// chat_analyzer, and always builds the emoji string even when only the count is used.
fn extract_reactions_benchmark(c: &mut Criterion) {
    let reactions: Vec<Option<tl::enums::MessageReactions>> =
        (0..REACTION_MESSAGE_COUNT).map(message_reactions).collect();
    let mut group = c.benchmark_group("reactions");
    group.throughput(Throughput::Elements(reactions.len() as u64));

    group.bench_function("extract_reactions", |b| {
        b.iter(|| {
            reactions
                .iter()
                .map(|r| extract_reactions(black_box(r.as_ref())).0)
                .sum::<i32>()
        });
    });
    group.finish();
}

fn llm_messages(count: usize) -> Vec<MessageData> {
    (0..count)
        .map(|i| MessageData {
            sender: SENDERS[i % SENDERS.len()].to_string(),
            text: TEXTS[i % TEXTS.len()].to_string(),
            date: timestamp(i).format("%d.%m.%Y %H:%M").to_string(),
            reactions: i.is_multiple_of(3).then(|| "👍 3 🔥 1".to_string()),
        })
        .collect()
}

/// Building an LLM prompt from a whole chat and its sender statistics.
fn llm_formatting_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("llm_formatting");

    for count in MESSAGE_COUNTS {
        let messages = llm_messages(count);
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(
            BenchmarkId::new("format_messages_for_llm", count),
            &messages,
            |b, messages| b.iter(|| format_messages_for_llm(black_box(messages), true)),
        );
        group.bench_with_input(
            BenchmarkId::new("get_chat_metadata", count),
            &messages,
            |b, messages| b.iter(|| get_chat_metadata(black_box(messages)).unique_senders),
        );
    }
    group.finish();
}

criterion_group!(
    export,
    export_writer_benchmark,
    extract_reactions_benchmark,
    llm_formatting_benchmark
);
criterion_main!(export);
