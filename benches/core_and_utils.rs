use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use std::hint::black_box;
use telegram_core::domain::MessageKey;
use telegram_core::text::{prefix_bytes, prefix_chars, suffix_bytes, telegram_chunks};
use telegram_reader::date_utils::parse_date;
use telegram_reader::text_limits::ellipsize;
use telegram_reader::timecode::{format_timecode, parse_timecode};

fn bench_telegram_chunks(c: &mut Criterion) {
    let ascii = "Hello world from Telegram! ".repeat(400);
    let cyrillic = "Привет, мир из Telegram! ".repeat(230);
    let emoji_dense = "a😁b🚀c🔥d".repeat(1_000);

    let mut group = c.benchmark_group("telegram_chunks");
    for (label, payload) in [
        ("ascii_10kb", ascii.as_str()),
        ("cyrillic_10kb", cyrillic.as_str()),
        ("emoji_dense", emoji_dense.as_str()),
    ] {
        group.throughput(Throughput::Bytes(payload.len() as u64));
        group.bench_with_input(BenchmarkId::from_parameter(label), payload, |b, text| {
            b.iter(|| black_box(telegram_chunks(black_box(text)).count()));
        });
    }
    group.finish();
}

fn bench_text_boundaries(c: &mut Criterion) {
    let mixed = "Заголовок: Hello 世界 😁🚀 ".repeat(120);

    c.bench_function("prefix_bytes_mixed", |b| {
        b.iter(|| black_box(prefix_bytes(black_box(mixed.as_str()), black_box(512))));
    });
    c.bench_function("suffix_bytes_mixed", |b| {
        b.iter(|| black_box(suffix_bytes(black_box(mixed.as_str()), black_box(512))));
    });
    c.bench_function("prefix_chars_mixed", |b| {
        b.iter(|| black_box(prefix_chars(black_box(mixed.as_str()), black_box(128))));
    });
    c.bench_function("ellipsize_mixed", |b| {
        b.iter(|| black_box(ellipsize(black_box(mixed.as_str()), black_box(64))));
    });
}

fn bench_domain_keys(c: &mut Criterion) {
    let key = MessageKey::new(42, -1001234567890, 98765);

    c.bench_function("message_key_display_and_event", |b| {
        b.iter(|| {
            let formatted = black_box(key).to_string();
            let ev = black_box(key).event("edit:4");
            let act = ev.action("linear");
            black_box((formatted, act))
        });
    });
}

fn bench_date_and_timecode(c: &mut Criterion) {
    let dates = [
        "15.01.2026",
        "15/01/2026",
        "15-01-2026",
        "2026-01-15",
        "2026/01/15",
        "15.01.26",
        "invalid",
    ];
    let timecodes = ["90", "1:30", "01:02:03.5", "00:00:12,250", "bad"];
    let seconds = [0.0, 90.0, 3723.5, 42.25];

    c.bench_function("date_utils_parse_date", |b| {
        b.iter(|| {
            for d in &dates {
                black_box(parse_date(black_box(d)));
            }
        });
    });
    c.bench_function("timecode_parse_and_format", |b| {
        b.iter(|| {
            for tc in &timecodes {
                let _ = black_box(parse_timecode(black_box(tc)));
            }
            for &s in &seconds {
                let _ = black_box(format_timecode(black_box(s)));
            }
        });
    });
}

criterion_group!(
    core_and_utils,
    bench_telegram_chunks,
    bench_text_boundaries,
    bench_domain_keys,
    bench_date_and_timecode,
);
criterion_main!(core_and_utils);
