//! Per-message moderation benchmarks: profanity and spam filters.
//!
//! Every filter call runs a list of independent regexes over the message, so cost
//! grows with the number of patterns times the message length.

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use std::hint::black_box;
use telegram_reader::commands::moderate::{ProfanityFilter, SpamFilter};

/// Messages per benchmark iteration (one moderation pass over a chat page).
const MESSAGE_COUNT: usize = 1_000;

/// Realistic mix: mostly clean chat, some profanity, some spam.
const MESSAGES: [&str; 10] = [
    "Привет всем! Кто-нибудь уже пробовал новый релиз? Интересно, как там с производительностью.",
    "Сегодня в 19:00 встречаемся у метро, не опаздывайте. Возьмите ноутбуки, будем кодить.",
    "Спасибо за помощь вчера, всё заработало после перезапуска сервера 👍",
    "Ну и жопа с этим деплоем, опять всё упало после обновления",
    "Сука, третий раз за день ловлю этот баг в продакшене",
    "Получи бонус до 500 USDT! Зарегистрируй аккаунт на bybit прямо сейчас 🚀🚀🚀🔥🔥🔥",
    "Пассивный доход от 1000$ в неделю, жми на ссылку: bit.ly/easy-money и t.me/richbot?start=ref42",
    "СРОЧНО!!! ТОЛЬКО СЕГОДНЯ АКЦИЯ 90% НА ВСЕ КУРСЫ, ПОДПИШИСЬ НА КАНАЛ",
    "Документация лежит тут: https://docs.example.com/guide, раздел про конфигурацию",
    "Это какое-то дерьмо, а не архитектура, давайте перепишем модуль с нуля",
];

fn corpus() -> Vec<&'static str> {
    MESSAGES
        .iter()
        .copied()
        .cycle()
        .take(MESSAGE_COUNT)
        .collect()
}

fn profanity_benchmark(c: &mut Criterion) {
    let filter = ProfanityFilter::new("хулиган");
    let messages = corpus();
    let mut group = c.benchmark_group("moderation_profanity");
    group.throughput(Throughput::Elements(messages.len() as u64));

    group.bench_function("contains_profanity", |b| {
        b.iter(|| {
            messages
                .iter()
                .filter(|text| filter.contains_profanity(black_box(text)))
                .count()
        });
    });

    group.bench_function("find_profanity", |b| {
        b.iter(|| {
            messages
                .iter()
                .map(|text| filter.find_profanity(black_box(text)).len())
                .sum::<usize>()
        });
    });

    group.bench_function("censor", |b| {
        b.iter(|| {
            messages
                .iter()
                .map(|text| filter.censor(black_box(text)).len())
                .sum::<usize>()
        });
    });
    group.finish();
}

fn spam_benchmark(c: &mut Criterion) {
    let filter = SpamFilter::new();
    let messages = corpus();
    let mut group = c.benchmark_group("moderation_spam");
    group.throughput(Throughput::Elements(messages.len() as u64));

    group.bench_function("is_spam", |b| {
        b.iter(|| {
            messages
                .iter()
                .filter(|text| filter.is_spam(black_box(text)))
                .count()
        });
    });

    group.bench_function("spam_score", |b| {
        b.iter(|| {
            messages
                .iter()
                .map(|text| filter.spam_score(black_box(text)))
                .sum::<u32>()
        });
    });

    group.bench_function("find_spam_patterns", |b| {
        b.iter(|| {
            messages
                .iter()
                .map(|text| filter.find_spam_patterns(black_box(text)).len())
                .sum::<usize>()
        });
    });
    group.finish();
}

criterion_group!(moderation, profanity_benchmark, spam_benchmark);
criterion_main!(moderation);
