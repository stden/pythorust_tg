//! Low-cardinality indexing telemetry. Source identifiers belong in traces.
use prometheus::{register_histogram_vec, register_int_counter_vec, HistogramVec, IntCounterVec};
use std::sync::LazyLock;

pub(crate) static ROWS: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec!(
        "telegram_index_rows_total",
        "Index and cache outcomes by stage",
        &["stage", "outcome"]
    )
    .expect("register indexing counters")
});

static PENDING: LazyLock<prometheus::IntGaugeVec> = LazyLock::new(|| {
    prometheus::register_int_gauge_vec!(
        "telegram_index_pending",
        "Documents currently waiting for a destination acknowledgement",
        &["destination"]
    )
    .expect("register pending documents gauge")
});

pub(crate) static LATENCY: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        "telegram_index_duration_seconds",
        "Indexing and search latency",
        &["stage"]
    )
    .expect("register indexing latency")
});

/// Count in-flight rows until a destination acknowledges them or the task stops.
pub(crate) struct Pending {
    gauge: prometheus::IntGauge,
    remaining: i64,
}

impl Pending {
    pub(crate) fn new(stage: &'static str, count: usize) -> Self {
        let gauge = PENDING.with_label_values(&[stage]);
        gauge.add(count as i64);
        Self {
            gauge,
            remaining: count as i64,
        }
    }
    pub(crate) fn done(&mut self, count: usize) {
        self.remaining -= count as i64;
        self.gauge.sub(count as i64);
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.gauge.sub(self.remaining);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_cancel_releases_only_this_jobs_pending_rows() {
        let gauge = PENDING.with_label_values(&["test"]);
        let first = Pending::new("test", 100);
        let mut second = Pending::new("test", 7);
        second.done(3);
        assert_eq!(gauge.get(), 104);
        drop(first);
        assert_eq!(gauge.get(), 4);
        drop(second);
        assert_eq!(gauge.get(), 0);
    }
}
