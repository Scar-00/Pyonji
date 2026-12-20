//! Built-in profiler, compiled in only with `--features profiling`.
//!
//! Without the feature every probe below expands to nothing and [`Stamp`] is
//! a zero-sized no-op, so release builds pay nothing for it.
//!
//! With the feature, probes accumulate into a process-wide table that a
//! background thread prints every [`REPORT_INTERVAL`] to stderr and appends
//! to `pyonji-profile.log` in the temp directory (the path is printed at
//! startup). Each report covers only the interval since the previous one.
//!
//! Probes:
//! - [`profile_scope!`]`("name")` times the rest of the enclosing block.
//! - [`profile_value!`]`("name", n)` records a unitless sample (sizes, counts per frame).
//! - [`profile_count!`]`("name", n)` adds to a counter, reported with a rate per second.
//! - [`Stamp`] measures across threads or calls (queue latency, frame interval).
//!
//! The headless benchmarks in `bench.rs` drive the same hot paths without a
//! window: `cargo test --release --features profiling bench_ -- --ignored --nocapture --test-threads=1`.

/// Time the rest of the enclosing block under `name`.
#[macro_export]
macro_rules! profile_scope {
    ($name:expr) => {
        #[cfg(feature = "profiling")]
        let _profile_scope = $crate::profiling::Scope::new($name);
    };
}

/// Record one unitless sample (bytes in a chunk, quads in a frame, ...).
#[macro_export]
macro_rules! profile_value {
    ($name:expr, $value:expr) => {
        #[cfg(feature = "profiling")]
        $crate::profiling::record_value($name, ($value) as u64);
    };
}

/// Add `n` to a counter; reports show the total and the rate per second.
#[macro_export]
macro_rules! profile_count {
    ($name:expr) => {
        $crate::profile_count!($name, 1)
    };
    ($name:expr, $n:expr) => {
        #[cfg(feature = "profiling")]
        $crate::profiling::record_count($name, ($n) as u64);
    };
}

#[cfg(feature = "profiling")]
pub use imp::*;

#[cfg(not(feature = "profiling"))]
pub use noop::*;

#[cfg(not(feature = "profiling"))]
mod noop {
    /// A point in time, carried across threads to measure latency.
    /// Zero-sized and free without the `profiling` feature.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct Stamp;

    impl Stamp {
        #[inline(always)]
        pub fn now() -> Self {
            Self
        }
        #[inline(always)]
        pub fn record_since(self, _name: &'static str) {}
        #[inline(always)]
        pub fn lap(&mut self, _name: &'static str) {}
    }

    #[inline(always)]
    pub fn init() {}
}

#[cfg(feature = "profiling")]
mod imp {
    use std::{
        collections::HashMap,
        env,
        fmt::Write as _,
        fs::OpenOptions,
        io::Write as _,
        mem,
        path::PathBuf,
        sync::{Mutex, OnceLock},
        thread,
        time::{Duration, Instant},
    };

    pub const REPORT_INTERVAL: Duration = Duration::from_secs(5);

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Kind {
        Time,
        Value,
        Count,
    }

    /// 8 buckets per power of two: percentiles are within ~6%.
    const SUB_BITS: u32 = 3;
    const SUB: usize = 1 << SUB_BITS;
    const BUCKETS: usize = SUB + (64 - SUB_BITS as usize) * SUB;

    fn bucket(v: u64) -> usize {
        if v < SUB as u64 {
            return v as usize;
        }
        let exp = 63 - v.leading_zeros();
        let sub = ((v >> (exp - SUB_BITS)) as usize) & (SUB - 1);
        SUB + (exp - SUB_BITS) as usize * SUB + sub
    }

    /// Midpoint of a bucket's range.
    fn bucket_value(i: usize) -> u64 {
        if i < SUB {
            return i as u64;
        }
        let exp = (i - SUB) / SUB + SUB_BITS as usize;
        let sub = ((i - SUB) % SUB) as u64;
        let lo = (1u64 << exp) + (sub << (exp - SUB_BITS as usize));
        lo + (1u64 << (exp - SUB_BITS as usize)) / 2
    }

    #[derive(Clone)]
    pub struct Entry {
        pub kind: Kind,
        pub count: u64,
        pub sum: u64,
        pub min: u64,
        pub max: u64,
        hist: Box<[u32; BUCKETS]>,
    }

    impl Entry {
        fn new(kind: Kind) -> Self {
            Self {
                kind,
                count: 0,
                sum: 0,
                min: u64::MAX,
                max: 0,
                hist: Box::new([0; BUCKETS]),
            }
        }

        fn add(&mut self, v: u64) {
            self.count += 1;
            self.sum += v;
            self.min = self.min.min(v);
            self.max = self.max.max(v);
            if self.kind != Kind::Count {
                self.hist[bucket(v)] += 1;
            }
        }

        pub fn mean(&self) -> f64 {
            if self.count == 0 {
                0.0
            } else {
                self.sum as f64 / self.count as f64
            }
        }

        pub fn percentile(&self, p: f64) -> u64 {
            if self.count == 0 {
                return 0;
            }
            let target = ((self.count as f64) * p).ceil().max(1.0) as u64;
            let mut seen = 0u64;
            for (i, n) in self.hist.iter().enumerate() {
                seen += u64::from(*n);
                if seen >= target {
                    return bucket_value(i).clamp(self.min, self.max);
                }
            }
            self.max
        }
    }

    struct State {
        entries: HashMap<&'static str, Entry>,
        window_start: Instant,
    }

    fn state() -> &'static Mutex<State> {
        static STATE: OnceLock<Mutex<State>> = OnceLock::new();
        STATE.get_or_init(|| {
            Mutex::new(State {
                entries: HashMap::new(),
                window_start: Instant::now(),
            })
        })
    }

    fn record(name: &'static str, kind: Kind, v: u64) {
        let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
        state
            .entries
            .entry(name)
            .or_insert_with(|| Entry::new(kind))
            .add(v);
    }

    pub fn record_time(name: &'static str, elapsed: Duration) {
        record(name, Kind::Time, elapsed.as_nanos() as u64);
    }

    pub fn record_value(name: &'static str, v: u64) {
        record(name, Kind::Value, v);
    }

    pub fn record_count(name: &'static str, n: u64) {
        let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
        let entry = state
            .entries
            .entry(name)
            .or_insert_with(|| Entry::new(Kind::Count));
        entry.count += 1;
        entry.sum += n;
    }

    /// Times its own lifetime; made by [`profile_scope!`](crate::profile_scope).
    pub struct Scope {
        name: &'static str,
        start: Instant,
    }

    impl Scope {
        #[inline]
        pub fn new(name: &'static str) -> Self {
            Self {
                name,
                start: Instant::now(),
            }
        }
    }

    impl Drop for Scope {
        fn drop(&mut self) {
            record_time(self.name, self.start.elapsed());
        }
    }

    /// A point in time, carried across threads to measure latency.
    #[derive(Debug, Clone, Copy)]
    pub struct Stamp(Instant);

    impl Default for Stamp {
        fn default() -> Self {
            Self::now()
        }
    }

    impl Stamp {
        pub fn now() -> Self {
            Self(Instant::now())
        }

        /// Record the time since this stamp was taken.
        pub fn record_since(self, name: &'static str) {
            record_time(name, self.0.elapsed());
        }

        /// Record the time since the last lap (or creation) and restart.
        pub fn lap(&mut self, name: &'static str) {
            let now = Instant::now();
            record_time(name, now - self.0);
            self.0 = now;
        }
    }

    /// Take the entries gathered since the last call, and the wall time they cover.
    pub fn take_window() -> (Vec<(&'static str, Entry)>, Duration) {
        let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
        let wall = state.window_start.elapsed();
        state.window_start = Instant::now();
        let entries = mem::take(&mut state.entries).into_iter().collect();
        (entries, wall)
    }

    fn fmt_ns(ns: f64) -> String {
        if ns >= 1e9 {
            format!("{:.2}s", ns / 1e9)
        } else if ns >= 1e6 {
            format!("{:.2}ms", ns / 1e6)
        } else if ns >= 1e3 {
            format!("{:.1}us", ns / 1e3)
        } else {
            format!("{ns:.0}ns")
        }
    }

    fn fmt_num(v: f64) -> String {
        if v >= 1e9 {
            format!("{:.2}G", v / 1e9)
        } else if v >= 1e6 {
            format!("{:.2}M", v / 1e6)
        } else if v >= 1e4 {
            format!("{:.1}k", v / 1e3)
        } else if v.fract() == 0.0 {
            format!("{v:.0}")
        } else {
            format!("{v:.1}")
        }
    }

    /// A table of `entries` over `wall` time.
    pub fn format_report(entries: &mut [(&'static str, Entry)], wall: Duration) -> String {
        let secs = wall.as_secs_f64().max(1e-9);
        let mut out = String::new();
        let _ = writeln!(
            out,
            "── pyonji profile: {:.1}s window ───────────────────────────────────────────────────────────",
            secs
        );

        entries.sort_by(|a, b| b.1.sum.cmp(&a.1.sum));
        let times: Vec<_> = entries
            .iter()
            .filter(|(_, e)| e.kind == Kind::Time)
            .collect();
        if !times.is_empty() {
            let _ = writeln!(
                out,
                "{:<34} {:>8} {:>8} {:>10} {:>7} {:>9} {:>9} {:>9} {:>9} {:>9}",
                "timing", "calls", "calls/s", "total", "%wall", "mean", "p50", "p95", "p99", "max"
            );
            for (name, e) in times {
                let _ = writeln!(
                    out,
                    "{:<34} {:>8} {:>8} {:>10} {:>6.1}% {:>9} {:>9} {:>9} {:>9} {:>9}",
                    name,
                    e.count,
                    fmt_num(e.count as f64 / secs),
                    fmt_ns(e.sum as f64),
                    e.sum as f64 / wall.as_nanos().max(1) as f64 * 100.0,
                    fmt_ns(e.mean()),
                    fmt_ns(e.percentile(0.50) as f64),
                    fmt_ns(e.percentile(0.95) as f64),
                    fmt_ns(e.percentile(0.99) as f64),
                    fmt_ns(e.max as f64),
                );
            }
        }

        let values: Vec<_> = entries
            .iter()
            .filter(|(_, e)| e.kind == Kind::Value)
            .collect();
        if !values.is_empty() {
            let _ = writeln!(
                out,
                "{:<34} {:>8} {:>9} {:>9} {:>9} {:>9} {:>9}",
                "value", "samples", "mean", "p50", "p95", "p99", "max"
            );
            for (name, e) in values {
                let _ = writeln!(
                    out,
                    "{:<34} {:>8} {:>9} {:>9} {:>9} {:>9} {:>9}",
                    name,
                    e.count,
                    fmt_num(e.mean()),
                    fmt_num(e.percentile(0.50) as f64),
                    fmt_num(e.percentile(0.95) as f64),
                    fmt_num(e.percentile(0.99) as f64),
                    fmt_num(e.max as f64),
                );
            }
        }

        let counts: Vec<_> = entries
            .iter()
            .filter(|(_, e)| e.kind == Kind::Count)
            .collect();
        if !counts.is_empty() {
            let _ = writeln!(out, "{:<34} {:>12} {:>12}", "counter", "total", "per sec");
            for (name, e) in counts {
                let _ = writeln!(
                    out,
                    "{:<34} {:>12} {:>12}",
                    name,
                    fmt_num(e.sum as f64),
                    fmt_num(e.sum as f64 / secs),
                );
            }
        }
        out
    }

    fn log_path() -> PathBuf {
        env::temp_dir().join("pyonji-profile.log")
    }

    /// Start the reporter thread. Called once from `main`.
    pub fn init() {
        static STARTED: OnceLock<()> = OnceLock::new();
        STARTED.get_or_init(|| {
            let path = log_path();
            eprintln!(
                "pyonji: profiling enabled, reporting every {}s to stderr and {}",
                REPORT_INTERVAL.as_secs(),
                path.display()
            );
            let _ = state();
            thread::Builder::new()
                .name("pyonji-profiler".into())
                .spawn(move || {
                    let mut file = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&path)
                        .ok();
                    loop {
                        thread::sleep(REPORT_INTERVAL);
                        let (mut entries, wall) = take_window();
                        // Nothing happened (idle terminal): stay quiet.
                        if entries.is_empty() {
                            continue;
                        }
                        let report = format_report(&mut entries, wall);
                        eprint!("{report}");
                        if let Some(file) = file.as_mut() {
                            let _ = writeln!(
                                file,
                                "[{}]\n{report}",
                                chrono::Local::now().format("%H:%M:%S")
                            );
                        }
                    }
                })
                .expect("spawn profiler thread");
        });
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn buckets_round_trip_within_tolerance() {
            for v in [0u64, 1, 7, 8, 9, 15, 16, 100, 1_000, 123_456, 9_876_543_210] {
                let mid = bucket_value(bucket(v));
                let err = (mid as f64 - v as f64).abs() / (v.max(1) as f64);
                assert!(err <= 0.07, "{v} -> {mid}");
            }
            assert!(bucket(u64::MAX) < BUCKETS);
        }

        #[test]
        fn percentiles_follow_the_distribution() {
            let mut e = Entry::new(Kind::Time);
            for v in 1..=1000u64 {
                e.add(v * 1000);
            }
            let p50 = e.percentile(0.5) as f64;
            let p99 = e.percentile(0.99) as f64;
            assert!((p50 - 500_000.0).abs() / 500_000.0 < 0.07, "{p50}");
            assert!((p99 - 990_000.0).abs() / 990_000.0 < 0.07, "{p99}");
            assert_eq!(e.max, 1_000_000);
        }
    }
}
