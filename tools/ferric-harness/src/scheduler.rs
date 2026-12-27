//! Scheduler counters and wake-to-run latency from trace-mode captures.
//!
//! A trace-mode run starts `ferric-trace follow` when the kernel announces its host-visible
//! rings. The capture directory it writes holds the kernel's `sched.switch` records (one per
//! context switch) and `sched.wake_run` records (one when a blocked context that `unblock`
//! made runnable is switched in, carrying how long it waited in the trace clock's ticks).
//! [`summarize`] reads the run's complete captures and turns those records into the report's
//! scheduler counters and wake-to-run latency percentiles, using the same fio-layout
//! histogram as `ferric-trace latency`, so the percentiles are in nanoseconds and comparable
//! across runs.
//!
//! The trace event format does not record why a context switched or which CPU woke it, and
//! `sched.wake_run` exists only for contexts made runnable by `unblock`; the
//! [baseline benchmark protocol](../../../docs/src/ferric-benchmarks.md) records those gaps.
//! A capture whose `clock` file has no tick length (a TSC whose rate `follow` could not
//! measure) still counts switches and wake-ups, but its wait ticks cannot be converted to
//! nanoseconds, so it contributes no latency sample. A capture that lost records (its
//! `stats.start` and `stats.end` snapshots report loss) is refused instead of summarized,
//! because its counts would be undercounted and its wake latency biased. Captures are summed
//! only when their record windows do not overlap: `trace-stop` followed by `trace-start`
//! starts a new follower at the ring's oldest retained record, which re-reads records an
//! earlier capture already summarized while `stats.start`'s loss count stays 0, so
//! [`summarize`] refuses overlapping captures instead of double-counting them.

use std::collections::BTreeMap;
use std::path::PathBuf;

use ferric_iobench::latency::Histogram;
use ferric_trace::kernel::{SCHED_SWITCH, SCHED_WAKE_RUN};
use ferric_trace_cli::capture::{Capture, CaptureError};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::trace::CaptureFiles;

/// Wake-to-run latency percentiles in nanoseconds, over every `sched.wake_run` record whose
/// capture clock had a known tick length.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeLatency {
    /// The 50th percentile (median).
    pub p50_ns: u64,
    /// The 90th percentile.
    pub p90_ns: u64,
    /// The 99th percentile.
    pub p99_ns: u64,
}

/// Scheduler counts and wake-to-run latency from the complete captures of a trace-mode run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerSummary {
    /// Complete captures that decoded and were summarized.
    pub captures: usize,
    /// `sched.switch` records: context switches on every CPU, over the captures.
    pub context_switches: u64,
    /// `sched.wake_run` records: contexts switched in after a blocked wake-up, over the
    /// captures.
    pub wake_ups: u64,
    /// Wake-to-run latency percentiles in nanoseconds, absent when no wait could be
    /// converted (no `sched.wake_run` records, or no capture clock tick length).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_latency: Option<WakeLatency>,
}

/// Why a trace-mode capture could not be summarized.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SchedulerError {
    /// A capture directory could not be loaded or decoded.
    #[error("cannot read trace capture {}", path.display())]
    Capture {
        /// The capture directory.
        path: PathBuf,
        /// The underlying capture error.
        #[source]
        source: CaptureError,
    },
    /// A capture lost trace records, so its scheduler counts would be undercounted and its
    /// wake-to-run percentiles biased.
    #[error(
        "{}: lost {lost_before} trace records before the capture and {lost_during} during it",
        path.display()
    )]
    Lost {
        /// The capture directory.
        path: PathBuf,
        /// Records lost before the capture's first poll.
        lost_before: u64,
        /// Records lost while the capture ran.
        lost_during: u64,
    },
    /// A later capture re-read records that an earlier capture also contains: a new follower
    /// starts at the ring's oldest retained record, so after `trace-stop` and `trace-start`
    /// the retained records are captured twice even when no records were lost. Summing the
    /// captures would double-count scheduler events, so the summary is omitted instead.
    #[error(
        "{}: overlaps {} on CPU {cpu}: first record at timestamp {first} is not after the earlier capture's last record at {previous_last}; overlapping captures cannot be summed",
        later.display(),
        previous.display()
    )]
    Overlap {
        /// The earlier capture directory.
        previous: PathBuf,
        /// The later capture directory whose retained records reach back into `previous`.
        later: PathBuf,
        /// The CPU whose records overlap.
        cpu: u32,
        /// The last timestamp `previous` recorded on `cpu`.
        previous_last: u64,
        /// The first timestamp `later` recorded on `cpu`.
        first: u64,
    },
}

/// The first and last timestamps of each CPU's records in `capture`.
fn cpu_windows(capture: &Capture) -> BTreeMap<u32, (u64, u64)> {
    let mut windows: BTreeMap<u32, (u64, u64)> = BTreeMap::new();
    for entry in capture.entries() {
        windows
            .entry(entry.cpu)
            .and_modify(|(first, last)| {
                *first = (*first).min(entry.timestamp);
                *last = (*last).max(entry.timestamp);
            })
            .or_insert((entry.timestamp, entry.timestamp));
    }
    windows
}

/// Summarizes the scheduler events in capture directories `dirs`.
///
/// Directories without `cpu<n>` files are skipped as empty; other capture errors are
/// returned. Returns `Ok(None)` when no capture was read or none held a `sched.switch` or
/// `sched.wake_run` record. Captures are summed only when their record windows do not
/// overlap; each CPU's first and last record timestamps are compared across the captures in
/// `dirs` order.
///
/// # Errors
///
/// [`SchedulerError::Capture`] when a capture directory cannot be loaded or decoded,
/// [`SchedulerError::Lost`] when a capture's `stats.start`/`stats.end` snapshots report lost
/// records, and [`SchedulerError::Overlap`] when a later capture's first record on any CPU is
/// at or before an earlier capture's last record (for example after `trace-stop` then
/// `trace-start`, which re-reads the ring's retained records).
pub fn summarize(dirs: &[PathBuf]) -> Result<Option<SchedulerSummary>, SchedulerError> {
    let mut summary = SchedulerSummary {
        captures: 0,
        context_switches: 0,
        wake_ups: 0,
        wake_latency: None,
    };
    let mut latencies = Histogram::new();
    let mut latency_samples = 0u64;
    let mut last_by_cpu: BTreeMap<u32, (PathBuf, u64)> = BTreeMap::new();
    for dir in dirs {
        let capture = match Capture::load(std::slice::from_ref(dir)) {
            Ok(capture) => capture,
            Err(CaptureError::Empty) => continue,
            Err(source) => {
                return Err(SchedulerError::Capture {
                    path: dir.clone(),
                    source,
                });
            }
        };
        let files = CaptureFiles::read(dir);
        if files.lost() > 0 {
            return Err(SchedulerError::Lost {
                path: dir.clone(),
                lost_before: files.lost_before,
                lost_during: files.lost_during,
            });
        }
        let windows = cpu_windows(&capture);
        for (&cpu, &(first, _)) in &windows {
            if let Some((previous, previous_last)) = last_by_cpu.get(&cpu)
                && first <= *previous_last
            {
                return Err(SchedulerError::Overlap {
                    previous: previous.clone(),
                    later: dir.clone(),
                    cpu,
                    previous_last: *previous_last,
                    first,
                });
            }
        }
        for (cpu, (_, last)) in windows {
            last_by_cpu.insert(cpu, (dir.clone(), last));
        }
        summary.captures += 1;
        let ticks_per_us = capture.clock().and_then(|line| line.ticks_per_us());
        for entry in capture.entries() {
            let id = entry.event.id();
            if id == SCHED_SWITCH.id() {
                summary.context_switches += 1;
            } else if id == SCHED_WAKE_RUN.id() {
                summary.wake_ups += 1;
                if let Some(ticks_per_us) = ticks_per_us {
                    let ns = (entry.arg(2) as f64 / ticks_per_us * 1000.0).round() as u64;
                    latencies.record(ns);
                    latency_samples += 1;
                }
            }
        }
    }
    if summary.captures == 0 || (summary.context_switches == 0 && summary.wake_ups == 0) {
        return Ok(None);
    }
    if latency_samples > 0 {
        summary.wake_latency = Some(WakeLatency {
            p50_ns: latencies.percentile(500_000),
            p90_ns: latencies.percentile(900_000),
            p99_ns: latencies.percentile(990_000),
        });
    }
    Ok(Some(summary))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferric_trace::Event;
    use ferric_trace::record::{MAX_RECORD_WORDS, encode};
    use std::fs;
    use std::path::Path;

    fn write_capture(dir: &Path, clock: Option<&str>, records: &[(&Event, u64, &[u64])]) {
        fs::create_dir_all(dir).expect("mkdir");
        if let Some(clock) = clock {
            fs::write(dir.join("clock"), clock).expect("clock");
        }
        let mut bytes = Vec::new();
        for (event, timestamp, args) in records {
            let mut words = [0u64; MAX_RECORD_WORDS];
            let n = encode(&mut words, event.id(), *timestamp, args).expect("record fits");
            bytes.extend(words[..n].iter().flat_map(|w| w.to_le_bytes()));
        }
        fs::write(dir.join("cpu0"), bytes).expect("cpu0");
    }

    fn write_stats(dir: &Path, start: &str, end: &str) {
        fs::write(dir.join("stats.start"), start).expect("stats.start");
        fs::write(dir.join("stats.end"), end).expect("stats.end");
    }

    #[test]
    fn summarizes_a_capture_with_zero_losses() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("trace");
        write_capture(
            &dir,
            Some("clock kvmclock period_fs 1000000\n"),
            &[
                (&SCHED_SWITCH, 10, &[1, 2, 3, 4]),
                (&SCHED_WAKE_RUN, 20, &[2, 4, 10]),
            ],
        );
        write_stats(&dir, "cpu 0 pending 0 lost 0\n", "cpu 0 pending 0 lost 0\n");
        let summary = summarize(&[dir])
            .expect("a clean capture summarizes")
            .expect("scheduler events");
        assert_eq!((summary.context_switches, summary.wake_ups), (1, 1));
    }

    #[test]
    fn refuses_a_capture_that_lost_records() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("trace");
        write_capture(
            &dir,
            Some("clock kvmclock period_fs 1000000\n"),
            &[
                (&SCHED_SWITCH, 10, &[1, 2, 3, 4]),
                (&SCHED_WAKE_RUN, 20, &[2, 4, 10]),
            ],
        );
        write_stats(
            &dir,
            "cpu 0 pending 0 lost 5\ncpu 1 pending 0 lost 1\n",
            "cpu 0 pending 0 lost 7\ncpu 1 pending 0 lost 1\n",
        );
        let error = summarize(&[dir]).expect_err("lossy capture is refused");
        match &error {
            SchedulerError::Lost {
                lost_before,
                lost_during,
                ..
            } => assert_eq!((*lost_before, *lost_during), (6, 2)),
            other => panic!("unexpected error: {other:?}"),
        }
        let message = error.to_string();
        assert!(
            message.contains("lost 6 trace records before the capture and 2 during it"),
            "{message}"
        );
    }

    #[test]
    fn counts_switches_and_wake_latency_percentiles() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("trace");
        write_capture(
            &dir,
            Some("clock kvmclock period_fs 1000000\n"),
            &[
                (&SCHED_SWITCH, 10, &[1, 2, 3, 4]),
                (&SCHED_WAKE_RUN, 20, &[2, 4, 10]),
                (&SCHED_SWITCH, 30, &[2, 1, 4, 3]),
                (&SCHED_WAKE_RUN, 40, &[3, 5, 20]),
                (&SCHED_WAKE_RUN, 50, &[4, 6, 30]),
            ],
        );
        let summary = summarize(&[dir])
            .expect("summarizes")
            .expect("scheduler events");
        assert_eq!(summary.captures, 1);
        assert_eq!(summary.context_switches, 2);
        assert_eq!(summary.wake_ups, 3);
        assert_eq!(
            summary.wake_latency,
            Some(WakeLatency {
                p50_ns: 20,
                p90_ns: 30,
                p99_ns: 30,
            })
        );
    }

    #[test]
    fn converts_tsc_ticks_to_nanoseconds() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("trace");
        // A 2 GHz TSC: 2000 ticks per microsecond, so 20 ticks are 10 ns.
        write_capture(
            &dir,
            Some("clock tsc period_fs 500000\n"),
            &[
                (&SCHED_WAKE_RUN, 10, &[2, 4, 20]),
                (&SCHED_WAKE_RUN, 20, &[2, 4, 40]),
                (&SCHED_WAKE_RUN, 30, &[2, 4, 60]),
            ],
        );
        let latency = summarize(&[dir])
            .expect("summarizes")
            .expect("scheduler events")
            .wake_latency
            .expect("converted");
        assert_eq!(
            (latency.p50_ns, latency.p90_ns, latency.p99_ns),
            (20, 30, 30)
        );
    }

    #[test]
    fn an_unknown_clock_keeps_counts_without_latency() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("trace");
        write_capture(
            &dir,
            Some("clock tsc period_fs unknown\n"),
            &[
                (&SCHED_SWITCH, 10, &[1, 2, 3, 4]),
                (&SCHED_WAKE_RUN, 20, &[2, 4, 10]),
            ],
        );
        let summary = summarize(&[dir])
            .expect("summarizes")
            .expect("scheduler events");
        assert_eq!((summary.context_switches, summary.wake_ups), (1, 1));
        assert_eq!(summary.wake_latency, None);
    }

    #[test]
    fn merges_captures_and_skips_empty_ones() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let first = tmp.path().join("trace.1");
        let second = tmp.path().join("trace.2");
        let empty = tmp.path().join("trace.empty");
        write_capture(
            &first,
            Some("clock kvmclock period_fs 1000000\n"),
            &[
                (&SCHED_SWITCH, 10, &[1, 2, 3, 4]),
                (&SCHED_WAKE_RUN, 20, &[2, 4, 10]),
            ],
        );
        write_capture(
            &second,
            Some("clock kvmclock period_fs 1000000\n"),
            &[
                (&SCHED_SWITCH, 30, &[1, 2, 3, 4]),
                (&SCHED_WAKE_RUN, 40, &[2, 4, 30]),
            ],
        );
        fs::create_dir_all(&empty).expect("mkdir");
        let summary = summarize(&[first, empty, second])
            .expect("summarizes")
            .expect("scheduler events");
        assert_eq!(summary.captures, 2);
        assert_eq!(summary.context_switches, 2);
        assert_eq!(summary.wake_ups, 2);
        let latency = summary.wake_latency.expect("latency");
        assert_eq!(latency.p50_ns, 10);
        assert_eq!(latency.p99_ns, 30);
    }

    #[test]
    fn refuses_overlapping_captures_instead_of_double_counting() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let first = tmp.path().join("trace.1");
        let second = tmp.path().join("trace.2");
        // A trace-stop followed by trace-start starts the new follower at the ring's oldest
        // retained record, so trace.2 re-reads trace.1's records with zero losses.
        let records: &[(&Event, u64, &[u64])] = &[
            (&SCHED_SWITCH, 10, &[1, 2, 3, 4]),
            (&SCHED_WAKE_RUN, 20, &[2, 4, 10]),
        ];
        for dir in [&first, &second] {
            write_capture(dir, Some("clock kvmclock period_fs 1000000\n"), records);
            write_stats(dir, "cpu 0 pending 0 lost 0\n", "cpu 0 pending 0 lost 0\n");
        }
        let error = summarize(&[first.clone(), second.clone()])
            .expect_err("overlapping captures are refused");
        match &error {
            SchedulerError::Overlap {
                previous,
                later,
                cpu,
                previous_last,
                first: first_timestamp,
            } => {
                assert_eq!(previous, &first);
                assert_eq!(later, &second);
                assert_eq!(*cpu, 0);
                assert_eq!((*previous_last, *first_timestamp), (20, 10));
            }
            other => panic!("unexpected error: {other:?}"),
        }
        let message = error.to_string();
        assert!(
            message.contains("overlapping captures cannot be summed")
                && message
                    .contains("timestamp 10 is not after the earlier capture's last record at 20"),
            "{message}"
        );
    }

    #[test]
    fn refuses_captures_that_touch_at_a_record_timestamp() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let first = tmp.path().join("trace.1");
        let second = tmp.path().join("trace.2");
        write_capture(
            &first,
            Some("clock kvmclock period_fs 1000000\n"),
            &[
                (&SCHED_SWITCH, 10, &[1, 2, 3, 4]),
                (&SCHED_WAKE_RUN, 20, &[2, 4, 10]),
            ],
        );
        write_capture(
            &second,
            Some("clock kvmclock period_fs 1000000\n"),
            &[
                (&SCHED_SWITCH, 20, &[1, 2, 3, 4]),
                (&SCHED_WAKE_RUN, 30, &[2, 4, 10]),
            ],
        );
        let error = summarize(&[first, second]).expect_err("shared timestamp overlaps");
        match error {
            SchedulerError::Overlap {
                previous_last,
                first: first_timestamp,
                ..
            } => assert_eq!((previous_last, first_timestamp), (20, 20)),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn reports_unreadable_captures_as_errors_and_no_events_as_none() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let empty = tmp.path().join("empty");
        fs::create_dir_all(&empty).expect("mkdir");
        assert_eq!(summarize(&[empty]).expect("empty capture"), None);
        let missing = tmp.path().join("missing");
        assert!(matches!(
            summarize(&[missing]),
            Err(SchedulerError::Capture { .. })
        ));
    }
}
