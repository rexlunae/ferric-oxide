//! Host-side reader of Ferric Oxide kernel trace captures.
//!
//! A *capture* is what the kernel's `kernel.trace` scheme hands out: for each CPU, the bytes
//! read from `/scheme/kernel.trace/cpu/<n>`, a sequence of whole records in the format of
//! [`ferric_trace::record`]. On the target, `ferric-trace capture <dir>` (as root) saves one
//! as a directory of `cpu<n>` files, which this crate reads back on the host.
//!
//! - [`drain`] saves a capture on the target: it drains every CPU the scheme's `stats` lists
//!   into a directory (the `ferric-trace capture` command).
//! - [`capture`] loads and decodes the files against the kernel's event catalog
//!   ([`ferric_trace::kernel::CATALOG`]) and merges them in timestamp order.
//! - [`crash`] reads the crash dump a kernel panic left for the next boot
//!   (`/scheme/kernel.trace/crash`, the `ferric-trace crash` command) as a capture.
//! - [`profile`] records a profile from the kernel's sampling profiler (`kernel.profiling`) on
//!   the target (the `ferric-trace profile` command) and loads it back on the host.
//! - [`flamegraph`] symbolizes a profile's stacks and folds them; [`svg`] draws the result
//!   (the `ferric-trace flamegraph` command).
//! - [`text`] prints one line per record, like the kernel's `ftrace` text output.
//! - [`counts`] prints how many records each event produced and their rates, and, with
//!   `--gap`, the gaps between a CPU's consecutive records of an event, as `key=value`
//!   lines the scheduler baseline protocol reads (`ferric-trace counts`).
//! - [`latency`] prints histograms of how long system calls, scheme requests, wake-ups and
//!   interrupts took, as `key=value` lines (`ferric-trace latency`).
//! - [`tsc`] measures the TSC frequency against the monotonic clock, the value a TSC capture's
//!   `--tsc-mhz` needs (the `ferric-trace tsc-mhz` command).
//! - [`describe`] puts the records whose arguments are codes (page fault flags, interrupt
//!   sources, IOMMU fault reports) into words, for both views.
//! - [`perfetto`] converts a capture to the Chrome trace event JSON format, which the Perfetto
//!   UI (<https://ui.perfetto.dev>) and `chrome://tracing` open. The format is described in
//!   Google's "Trace Event Format" document; Perfetto's JSON importer accepts the subset used
//!   here.
//! - [`spans`] pairs a capture's records into system call and scheme request spans on the
//!   contexts that made them, and interrupt deliveries with their acknowledgements;
//!   [`otlp`] exports the spans as OpenTelemetry (OTLP/JSON) traces.
//! - `follow` (Linux hosts) reads a guest's host-visible rings (`kernel.trace_host`) straight
//!   out of its RAM file while it runs, into a capture directory (the `ferric-trace follow`
//!   command).
//!
//! # Examples
//!
//! ```
//! use ferric_trace::kernel::{SYSCALL_ENTER, SYSCALL_EXIT};
//! use ferric_trace_cli::capture::{Capture, CpuCapture};
//! use simple_endian::{FromSlice, LittleEndian};
//!
//! let mut bytes = Vec::new();
//! for (event, ts, args) in [(&SYSCALL_ENTER, 10, &[3u64, 0, 0, 0, 0][..]), (&SYSCALL_EXIT, 20, &[3, 0])] {
//!     let mut words = [0u64; ferric_trace::record::MAX_RECORD_WORDS];
//!     let n = ferric_trace::record::encode(&mut words, event.id(), ts, args).expect("fits");
//!     for word in &words[..n] {
//!         LittleEndian::<u64>::from(*word)
//!             .write_to_extend(&mut bytes)
//!             .expect("a word fits its eight bytes");
//!     }
//! }
//! let capture = Capture::from_cpus(vec![CpuCapture::decode(0, &bytes).expect("valid")]);
//! assert_eq!(capture.entries().len(), 2);
//! let tsc = ferric_trace_cli::perfetto::TscMhz::new(1000.0).expect("a valid frequency");
//! let json = ferric_trace_cli::perfetto::to_json(&capture, tsc);
//! assert!(json.contains("\"ph\":\"B\""));
//! ```

#![deny(missing_docs)]
#![forbid(unsafe_code)]

pub mod capture;
pub mod counts;
pub mod crash;
pub mod describe;
pub mod drain;
pub mod flamegraph;
#[cfg(target_os = "linux")]
pub mod follow;
pub mod latency;
pub mod otlp;
pub mod perfetto;
pub mod profile;
pub mod spans;
pub mod svg;
pub mod text;
pub mod tsc;
mod wire;
