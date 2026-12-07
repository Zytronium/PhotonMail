//! Opt-in timing. Run with `PHOTON_PROFILE=1` to print, once a second to stderr, how many
//! times each instrumented section ran and how much time it took in total. Costs one cached
//! env lookup when off.

use std::{
    collections::BTreeMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("PHOTON_PROFILE").is_some())
}

struct Totals {
    last_print: Instant,
    sections: BTreeMap<&'static str, (u64, Duration, Duration)>,
}

fn totals() -> &'static Mutex<Totals> {
    static TOTALS: OnceLock<Mutex<Totals>> = OnceLock::new();
    TOTALS.get_or_init(|| {
        Mutex::new(Totals {
            last_print: Instant::now(),
            sections: BTreeMap::new(),
        })
    })
}

pub struct Span {
    label: &'static str,
    start: Instant,
}

/// Times from now until the returned guard is dropped. `None` (free) unless profiling is on.
pub fn span(label: &'static str) -> Option<Span> {
    enabled().then(|| Span {
        label,
        start: Instant::now(),
    })
}

impl Drop for Span {
    fn drop(&mut self) {
        let elapsed = self.start.elapsed();
        let Ok(mut totals) = totals().lock() else {
            return;
        };
        let entry = totals.sections.entry(self.label).or_default();
        entry.0 += 1;
        entry.1 += elapsed;
        entry.2 = entry.2.max(elapsed);
        if totals.last_print.elapsed() >= Duration::from_secs(1) {
            eprintln!("[profile] last second:");
            for (label, (count, total, max)) in &totals.sections {
                eprintln!(
                    "[profile]   {label:<22} x{count:<6} total {:>8.1} ms  worst {:>7.1} ms",
                    total.as_secs_f64() * 1000.0,
                    max.as_secs_f64() * 1000.0
                );
            }
            totals.sections.clear();
            totals.last_print = Instant::now();
        }
    }
}
