//! `config.yml` loading benchmark.
//!
//! `Config::new()` re-reads `.env` and re-parses `config.yml` on every call, and it is
//! called several times per command (session lock, client, chat lookup) and once per
//! `resolve_chat`/`list_configured_chats` call from Python.

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use std::fmt::Write as _;
use std::hint::black_box;
use telegram_reader::Config;

/// Number of chats configured in `config.yml`.
const CHAT_COUNTS: [usize; 3] = [10, 100, 1_000];

const HEADER: &str = r#"telegram:
  api_id: 12345
  api_hash: "0123456789abcdef0123456789abcdef"
  phone: "+10000000000"
  session_name: bench_session
user:
  id: 1000
  name: Bench User
limits:
  default: 3000
  ci: 100
  media_reaction_threshold: 5
  media_reaction_threshold_tg: 10
openai:
  model: gpt-4o-mini
  max_tokens: 150
  temperature: 0.7
chats:
"#;

/// Valid config with `chat_count` chats of every supported kind.
fn config_yaml(chat_count: usize) -> String {
    let mut yaml = String::from(HEADER);
    for i in 0..chat_count {
        let entry = match i % 4 {
            0 => format!("    type: channel\n    id: {}\n", 1_000_000_000 + i),
            1 => format!("    type: group\n    id: {}\n", 4_000_000 + i),
            2 => format!("    type: user\n    id: {}\n", 7_000_000 + i),
            _ => format!("    type: username\n    username: bench_chat_{i}\n"),
        };
        writeln!(yaml, "  chat_{i}:\n{entry}    title: \"Bench chat {i}\"")
            .expect("writing to String cannot fail");
    }
    yaml
}

fn load_config_benchmark(c: &mut Criterion) {
    let dir = tempfile::tempdir().expect("failed to create temp dir");
    let mut group = c.benchmark_group("config_load_from_file");

    for count in CHAT_COUNTS {
        let path = dir.path().join(format!("config_{count}.yml"));
        std::fs::write(&path, config_yaml(count)).expect("failed to write config");
        let loaded = Config::load_from_file(&path).expect("bench config must parse");
        assert_eq!(loaded.chats.len(), count, "every bench chat must be loaded");

        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(BenchmarkId::from_parameter(count), &path, |b, path| {
            b.iter(|| {
                Config::load_from_file(black_box(path))
                    .expect("bench config must parse")
                    .chats
                    .len()
            });
        });
    }
    group.finish();
}

criterion_group!(config, load_config_benchmark);
criterion_main!(config);
