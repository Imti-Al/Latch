//! Per-stage pipeline timing, enabled by `LATCH_STATS=1`. Diagnostic only (unbounded vectors).

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

type Stages = Mutex<BTreeMap<&'static str, Vec<i64>>>;

fn stages() -> Option<&'static Stages> {
    static STAGES: OnceLock<Option<Stages>> = OnceLock::new();
    STAGES
        .get_or_init(|| std::env::var_os("LATCH_STATS").map(|_| Stages::default()))
        .as_ref()
}

/// Records one event; `value` is a 100 ns timestamp (or a duration for `*_cost` stages).
pub fn mark(stage: &'static str, value: i64) {
    if let Some(stages) = stages() {
        if let Ok(mut stages) = stages.lock() {
            stages.entry(stage).or_default().push(value);
        }
    }
}

/// Prints and clears one line per stage: count, rate and interval distribution in milliseconds.
pub fn report() {
    let Some(stages) = stages() else {
        return;
    };
    let Ok(mut stages) = stages.lock() else {
        return;
    };
    for (stage, values) in std::mem::take(&mut *stages) {
        let cost = stage.ends_with("_cost");
        let mut samples: Vec<f64> = if cost {
            values
                .iter()
                .map(|&value| value as f64 / 10_000.0)
                .collect()
        } else {
            values
                .windows(2)
                .map(|pair| (pair[1] - pair[0]) as f64 / 10_000.0)
                .collect()
        };
        if samples.is_empty() {
            eprintln!("stats {stage}: count={}", values.len());
            continue;
        }
        samples.sort_by(f64::total_cmp);
        let at = |fraction: f64| samples[((samples.len() - 1) as f64 * fraction) as usize];
        let rate = if cost {
            String::new()
        } else {
            let seconds = samples.iter().sum::<f64>() / 1000.0;
            format!(
                " rate={:.1}/s over_25ms={}",
                samples.len() as f64 / seconds,
                samples.iter().filter(|&&sample| sample > 25.0).count()
            )
        };
        eprintln!(
            "stats {stage}: count={}{rate} ms p05={:.2} p50={:.2} p95={:.2} max={:.2}",
            values.len(),
            at(0.05),
            at(0.5),
            at(0.95),
            at(1.0)
        );
    }
}
