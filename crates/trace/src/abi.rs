//! The `kernel.trace` scheme's interface.
//!
//! Traces leak timing and kernel addresses, so opening the scheme by path is for root only.
//! Anyone else needs a [capability](#capabilities).
//!
//! | Path | Read | Write |
//! | --- | --- | --- |
//! | [`EVENTS_PATH`] | one [`EventLine`] per event | a [`Command`]: `enable <selection>`, `disable <selection>`, or `filter <event> <filter\|none>` |
//! | [`STATS_PATH`] | one [`StatsLine`] per CPU | — |
//! | [`FILTERS_PATH`] | one [`FilterLine`] per filtered event, written as the command that sets it (a [`FilterBusyLine`] for one that could not be read) | — |
//! | [`CLOCK_PATH`] | one [`ClockLine`](crate::clock::ClockLine): the clock behind the timestamps | — |
//! | [`HOST_PATH`] | empty, or one [`HostRingsLine`](crate::host::HostRingsLine) when the CPUs' rings are [host-visible](crate::host) | — |
//! | `cpu/<n>` ([`Path::Cpu`]) | drains whole records from CPU n's ring, in the [`record`](crate::record) format; 0 bytes when it is empty | a [`CpuCommand`]: `commit <end>` |
//! | [`CRASH_PATH`] | the previous boot's crash dump | [`CRASH_TEST_COMMAND`], on a crash-test kernel |
//! | `cap/read`, `cap/control` ([`Path::Cap`]) | — (a capability) | — |
//! | [`EMIT_PATH`] | — | one [`UserRecord`] of a [user event](crate::kernel::USER_EVENTS), with control access |
//!
//! A selection is the syntax of [`select`](crate::select()). Lines end with `\n` and their fields
//! are separated by single spaces.
//!
//! # Mapping a CPU's ring
//!
//! Instead of reading, a reader can `mmap` a `cpu/<n>` descriptor from offset 0 with
//! `PROT_READ` and `MAP_SHARED` only (the kernel refuses `PROT_WRITE`, `MAP_PRIVATE` and
//! fixed addresses). The request must cover the whole ring: [`CPU_MAP_BYTES`] for an ordinary
//! ring, or the host ring's size ([`HostRingsLine::ring_bytes`](crate::host::HostRingsLine::ring_bytes))
//! for a ring of a [host-visible region](crate::host). The mapping is the CPU's ring in the
//! [shared layout](crate::ring#storage), which a [`View`](crate::ring::View) reads in place,
//! without a system call per batch. To let the kernel reuse what it has read, the reader
//! writes `commit <end>` to the descriptor, `end` being the [`Peek::end`] of its last copy;
//! the kernel accepts only the end of a record between its own `tail` and `head`, and returns
//! `EINVAL` otherwise and `EAGAIN` while another reader of that CPU is reading.
//!
//! The kernel stays the only writer of the mapped words, and it never takes a value from them
//! that it did not store itself: the ring's size and its counters are kept in the kernel, so
//! nothing a reader sees, or holds on to, can steer it. The reader in turn must treat every
//! word as a snapshot that can change under it, which [`View`](crate::ring::View) does: a
//! read of the same CPU through the kernel can consume records while the mapped reader copies
//! them, so `View::peek` checks `tail` after each copy and starts over if it moved past the
//! copy. Two readers of one CPU can still both see a record; a collector that wants each
//! record once should be the CPU's only reader.
//!
//! # Capabilities
//!
//! A capability is a descriptor of `cap/read` or `cap/control` ([`CAP_DIR`], [`Access`]),
//! which only root can open. It cannot be read or written itself. Instead, `dup(cap, path)`
//! opens `path` in the scheme with the capability's access, whatever the caller's user. The
//! descriptor passes like any other: it is inherited across `fork` and `exec`, so a root
//! process can open one, drop its privileges or start an unprivileged collector, and hand the
//! collector exactly the access it needs. Root opening a path gets [`Access::Control`].
//!
//! - [`Access::Read`] reads every file, and drains, maps and commits the CPU rings.
//! - [`Access::Control`] also writes: a [`Command`] to [`EVENTS_PATH`], and the crash test's
//!   panic to [`CRASH_PATH`].
//!
//! Writing without control access fails with `EACCES`. `dup(cap, "cap/<access>")` gives
//! another capability of the same or less access, and `EACCES` for more, so a capability can
//! be narrowed before it is passed on, never widened.
//!
//! # User-space events
//!
//! A few events are reported by user space rather than by the kernel: the process
//! manager's [`USER_EVENTS`](crate::kernel::USER_EVENTS). A holder of control access opens
//! [`EMIT_PATH`] and writes one [`UserRecord`] per write. The kernel checks that the event is
//! a user event and that the record has exactly the event's arguments, then stamps it with
//! the clock and stores it in the writing CPU's ring like its own records, after the event's
//! argument filter. A write for an event that is off stores nothing and succeeds; one for an
//! event this kernel does not compile in fails with `EOPNOTSUPP`, so a writer can stop. Any
//! other event, or a malformed record, fails with `EINVAL`. The kernel vouches only for the
//! time and CPU, not for the arguments.
//!
//! [`Peek::end`]: crate::ring::Peek::end

use core::fmt;
use core::mem::offset_of;
use core::str::FromStr;

use crate::wire::wire_record;
use crate::{Event, EventId, Level};

/// The scheme's number among the kernel's global schemes (`GlobalSchemes` in the kernel's
/// `redox_syscall`), which bootstrap uses to find it among the kernel scheme capabilities.
pub const SCHEME_ID: u8 = 14;

/// The scheme's name in the namespace: clients open `/scheme/kernel.trace/<path>`.
pub const SCHEME_NAME: &str = "kernel.trace";

/// The event list and control file.
pub const EVENTS_PATH: &str = "events";

/// The per-CPU statistics file.
pub const STATS_PATH: &str = "stats";

/// The file listing the argument filters that are set ([`crate::filter`]).
pub const FILTERS_PATH: &str = "filters";

/// The file naming the clock record timestamps come from ([`crate::clock`]).
pub const CLOCK_PATH: &str = "clock";

/// The file saying whether the kernel has [host-visible rings](crate::host): empty without
/// them, else one [`HostRingsLine`](crate::host::HostRingsLine). This, not the boot
/// environment's request, says what the kernel did: it can refuse the request and keep
/// ordinary rings.
pub const HOST_PATH: &str = "host";

/// The crash dump the previous boot's panic left ([`crate::crash`]), with `kernel.trace_crash`.
///
/// It exists only when there is a dump: opening it otherwise fails with `ENOENT`. Reads give
/// the dump's bytes, from the offset given. On a kernel with `kernel.trace_crash_test`, writing
/// [`CRASH_TEST_COMMAND`] to it panics the kernel on purpose, so CI can test the dump across a
/// reboot.
pub const CRASH_PATH: &str = "crash";

/// The command that, written to [`CRASH_PATH`], panics a kernel built for testing the crash
/// dump; the kernel resets the machine once the dump is written.
pub const CRASH_TEST_COMMAND: &str = "panic";

/// The file user space writes [user events](crate::kernel::USER_EVENTS) to, one
/// [`UserRecord`] per write (see [User-space events](self#user-space-events)).
pub const EMIT_PATH: &str = "emit";

/// The longest command, in bytes, one write to [`EVENTS_PATH`] may carry; the kernel refuses
/// longer writes.
pub const MAX_COMMAND_BYTES: usize = 4096;

/// The directory of capabilities, `cap/<access>` ([`Access`]).
pub const CAP_DIR: &str = "cap";

/// What a capability lets its holder do; see [Capabilities](self#capabilities).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Access {
    /// Read every file, and drain, map and commit the CPU rings: `cap/read`.
    Read,
    /// [`Access::Read`], and write control commands: `cap/control`.
    Control,
}

impl Access {
    /// The access's name in `cap/<name>`.
    pub const fn name(self) -> &'static str {
        match self {
            Access::Read => "read",
            Access::Control => "control",
        }
    }

    /// The access named `name`, or `None`.
    pub fn from_name(name: &str) -> Option<Self> {
        [Access::Read, Access::Control]
            .into_iter()
            .find(|access| access.name() == name)
    }

    /// Whether this access includes everything `other` allows.
    pub const fn includes(self, other: Access) -> bool {
        matches!(
            (self, other),
            (Access::Control, _) | (Access::Read, Access::Read)
        )
    }
}

impl fmt::Display for Access {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{CAP_DIR}/{}", self.name())
    }
}

/// The directory of per-CPU record files, `cpu/<n>`.
///
/// A read of `cpu/<n>` returns whole records ([`crate::record`]) and consumes them; 0 bytes means
/// the ring is empty. A buffer too small for the next record gets `EINVAL` and the record stays:
/// a buffer of [`READ_MIN`] bytes always holds one. While another reader is reading the same
/// CPU, a read gets `EAGAIN`.
///
/// A reader that drains a ring must stop once [`read_caught_up`] says so, not when a read
/// returns 0: while `syscall` events are on, each `read` adds its own `syscall.enter` and
/// `syscall.exit` records to the ring of the CPU it runs on, so that ring never empties.
pub const CPU_DIR: &str = "cpu";

/// The smallest buffer a read of `cpu/<n>` always succeeds with: the longest record.
pub const READ_MIN: usize = crate::record::MAX_RECORD_WORDS * crate::record::WORD_BYTES;

/// Whether a read of `cpu/<n>` that returned `read` bytes into a buffer of `buf_len` bytes
/// took every record the ring held when it ran.
///
/// A read copies whole records until the next one does not fit, so one that left room for the
/// longest record ([`READ_MIN`]) found no more. Records written after it, including the
/// reader's own `syscall` records, are left for the next drain (see [`CPU_DIR`]).
///
/// This detects that the reader has caught up with the writers; it is not a snapshot of the
/// backlog. While writers keep every read full, a drain that stops only here goes on. A reader
/// that needs a hard bound also stops after the bytes [`STATS_PATH`] listed as `pending`
/// before it started, as `ferric-trace capture` does.
///
/// # Examples
///
/// ```
/// use ferric_trace::abi::{READ_MIN, read_caught_up};
///
/// assert!(read_caught_up(0, 4096));
/// assert!(read_caught_up(88, 4096));
/// assert!(!read_caught_up(4096 - READ_MIN + 8, 4096));
/// ```
pub const fn read_caught_up(read: usize, buf_len: usize) -> bool {
    read == 0 || buf_len.saturating_sub(read) >= READ_MIN
}

/// The data words of each CPU's ring: 64 KiB of records.
pub const CPU_RING_WORDS: usize = 8192;

/// The size of a mapping of `cpu/<n>`: the [shared](crate::ring#storage) header and
/// [`CPU_RING_WORDS`] of data.
pub const CPU_MAP_BYTES: usize =
    (crate::ring::SHARED_HEADER_WORDS + CPU_RING_WORDS) * crate::record::WORD_BYTES;

/// A path in the scheme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Path {
    /// The scheme root.
    Root,
    /// [`EVENTS_PATH`].
    Events,
    /// [`STATS_PATH`].
    Stats,
    /// [`FILTERS_PATH`].
    Filters,
    /// [`CLOCK_PATH`].
    Clock,
    /// [`HOST_PATH`].
    Host,
    /// `cpu/<n>`: the records of CPU `n`.
    Cpu(u32),
    /// [`CRASH_PATH`].
    Crash,
    /// `cap/<access>`: a capability ([`Access`]).
    Cap(Access),
    /// [`EMIT_PATH`].
    Emit,
}

impl Path {
    /// The path `path` names, ignoring slashes at either end, or `None` for any other path.
    pub fn parse(path: &str) -> Option<Self> {
        match path.trim_matches('/') {
            "" => Some(Path::Root),
            EVENTS_PATH => Some(Path::Events),
            STATS_PATH => Some(Path::Stats),
            FILTERS_PATH => Some(Path::Filters),
            CLOCK_PATH => Some(Path::Clock),
            HOST_PATH => Some(Path::Host),
            CRASH_PATH => Some(Path::Crash),
            EMIT_PATH => Some(Path::Emit),
            other => {
                if let Some(name) = other
                    .strip_prefix(CAP_DIR)
                    .and_then(|p| p.strip_prefix('/'))
                {
                    return Access::from_name(name).map(Path::Cap);
                }
                let n = other.strip_prefix(CPU_DIR)?.strip_prefix('/')?;
                // `u32::from_str` takes a leading `+`; a path does not.
                if !n.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                n.parse().ok().map(Path::Cpu)
            }
        }
    }
}

/// A command written to [`EVENTS_PATH`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command<'a> {
    /// Turn on the events of a selection.
    Enable(&'a str),
    /// Turn off the events of a selection.
    Disable(&'a str),
    /// Set the argument filter of one event, or remove it with
    /// [`filter::NONE`](crate::filter::NONE): `filter <event> <filter>`. The filter text is
    /// parsed against the event's arguments with [`Filter::parse`](crate::filter::Filter::parse).
    Filter {
        /// The event's name.
        event: &'a str,
        /// The filter text.
        filter: &'a str,
    },
}

/// A write to [`EVENTS_PATH`] that is not a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommandError {
    /// The text is not UTF-8.
    NotUtf8,
    /// The first word is not a command this file takes.
    UnknownVerb,
    /// The position of a `commit` is missing or not a decimal number.
    Position,
    /// A `filter` without both an event name and a filter.
    FilterEvent,
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CommandError::NotUtf8 => "trace command is not UTF-8",
            CommandError::UnknownVerb => {
                "trace command must start with enable, disable or filter (events) or commit (cpu/<n>)"
            }
            CommandError::FilterEvent => "trace filter needs an event name and a filter",
            CommandError::Position => "trace commit needs a decimal position",
        })
    }
}

impl core::error::Error for CommandError {}

/// The first word of `bytes` and the rest, each trimmed.
fn verb(bytes: &[u8]) -> Result<(&str, &str), CommandError> {
    let text = core::str::from_utf8(bytes).map_err(|_| CommandError::NotUtf8)?;
    let text = text.trim();
    let (verb, rest) = text
        .split_once(|c: char| c.is_ascii_whitespace())
        .unwrap_or((text, ""));
    Ok((verb, rest.trim()))
}

impl<'a> Command<'a> {
    /// Parses a command, ignoring surrounding whitespace.
    ///
    /// # Errors
    ///
    /// [`CommandError::NotUtf8`], [`CommandError::UnknownVerb`], or
    /// [`CommandError::FilterEvent`] for a `filter` without an event and a filter.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, CommandError> {
        let (verb, rest) = verb(bytes)?;
        match verb {
            "enable" => Ok(Command::Enable(rest)),
            "disable" => Ok(Command::Disable(rest)),
            "filter" => {
                let (event, filter) = rest
                    .split_once(|c: char| c.is_ascii_whitespace())
                    .ok_or(CommandError::FilterEvent)?;
                Ok(Command::Filter {
                    event,
                    filter: filter.trim(),
                })
            }
            _ => Err(CommandError::UnknownVerb),
        }
    }
}

/// A command written to `cpu/<n>` ([`Path::Cpu`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CpuCommand {
    /// Consume the ring up to this position, the [`Peek::end`](crate::ring::Peek::end) of a
    /// copy from the mapped ring: `commit <end>`.
    Commit(u64),
}

impl CpuCommand {
    /// Parses a command, ignoring surrounding whitespace.
    ///
    /// # Errors
    ///
    /// [`CommandError::NotUtf8`], [`CommandError::UnknownVerb`], or [`CommandError::Position`]
    /// when the position is not a decimal `u64`.
    pub fn parse(bytes: &[u8]) -> Result<Self, CommandError> {
        match verb(bytes)? {
            ("commit", end) if !end.is_empty() && end.bytes().all(|b| b.is_ascii_digit()) => end
                .parse()
                .map(CpuCommand::Commit)
                .map_err(|_| CommandError::Position),
            ("commit", _) => Err(CommandError::Position),
            _ => Err(CommandError::UnknownVerb),
        }
    }
}

impl fmt::Display for CpuCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CpuCommand::Commit(end) => write!(f, "commit {end}"),
        }
    }
}

impl fmt::Display for Command<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::Enable(spec) => write!(f, "enable {spec}"),
            Command::Disable(spec) => write!(f, "disable {spec}"),
            Command::Filter { event, filter } => write!(f, "filter {event} {filter}"),
        }
    }
}

/// A line that does not have the format it should.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LineError {
    /// The line has fewer or more fields than the format.
    Fields,
    /// A field that should be a number is not one.
    Number,
    /// The level field is not a level name.
    Level,
    /// The state field is neither `on` nor `off`.
    State,
    /// The clock field is not a clock name ([`crate::clock::Clock`]).
    Clock,
}

impl fmt::Display for LineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LineError::Fields => "wrong number of fields",
            LineError::Number => "a field is not a number",
            LineError::Level => "unknown level",
            LineError::State => "state is not on or off",
            LineError::Clock => "unknown clock",
        })
    }
}

impl core::error::Error for LineError {}

/// The fields of `line` split at spaces, which must be exactly `N` of them.
pub(crate) fn fields<const N: usize>(line: &str) -> Result<[&str; N], LineError> {
    let mut out = [""; N];
    let mut parts = line.trim_end_matches('\n').split(' ');
    for slot in &mut out {
        *slot = parts.next().ok_or(LineError::Fields)?;
    }
    match parts.next() {
        Some(_) => Err(LineError::Fields),
        None => Ok(out),
    }
}

/// A number field.
pub(crate) fn number<T: FromStr>(field: &str) -> Result<T, LineError> {
    field.parse().map_err(|_| LineError::Number)
}

/// One line of the [`EVENTS_PATH`] listing: `<id> <name> <subsystem> <level> <on|off>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventLine<'a> {
    /// The event's id.
    pub id: EventId,
    /// The event's name.
    pub name: &'a str,
    /// The event's subsystem name.
    pub subsystem: &'a str,
    /// The event's level.
    pub level: Level,
    /// Whether the event is on.
    pub enabled: bool,
}

impl<'a> EventLine<'a> {
    /// The line for `event`.
    pub fn new(event: &'a Event, enabled: bool) -> Self {
        Self {
            id: event.id(),
            name: event.name(),
            subsystem: event.subsystem().name(),
            level: event.level(),
            enabled,
        }
    }

    /// Parses a line, with or without its `\n`.
    ///
    /// # Errors
    ///
    /// A [`LineError`] saying which field is wrong.
    pub fn parse(line: &'a str) -> Result<Self, LineError> {
        let [id, name, subsystem, level, state] = fields(line)?;
        Ok(Self {
            id: EventId::new(number(id)?),
            name,
            subsystem,
            level: level.parse().map_err(|_| LineError::Level)?,
            enabled: match state {
                "on" => true,
                "off" => false,
                _ => return Err(LineError::State),
            },
        })
    }
}

impl fmt::Display for EventLine<'_> {
    /// The line, with its `\n`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{} {} {} {} {}",
            self.id,
            self.name,
            self.subsystem,
            self.level,
            if self.enabled { "on" } else { "off" }
        )
    }
}

/// One line of the [`FILTERS_PATH`] file: the command that sets the filter,
/// `filter <event> <filter>`, which [`Command::parse`] reads back.
#[derive(Clone, Copy, Debug)]
pub struct FilterLine<'a> {
    /// The filtered event.
    pub event: &'a Event,
    /// Its filter.
    pub filter: &'a crate::filter::Filter,
}

impl fmt::Display for FilterLine<'_> {
    /// The line, with its `\n`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "filter {} {}",
            self.event.name(),
            self.filter.display(self.event)
        )
    }
}

/// The line of the [`FILTERS_PATH`] file for an event whose filter is set but could not be
/// read because a replacement kept overlapping the read
/// ([`Loaded::Busy`](crate::filter::Loaded::Busy)): `# filter <event> is being replaced`.
/// It starts with `#` so it is not read back as a command. The kernel reads the filters with
/// their writer excluded, so it does not write this line in practice.
#[derive(Clone, Copy, Debug)]
pub struct FilterBusyLine<'a> {
    /// The filtered event.
    pub event: &'a Event,
}

impl fmt::Display for FilterBusyLine<'_> {
    /// The line, with its `\n`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "# filter {} is being replaced", self.event.name())
    }
}

/// One line of the [`STATS_PATH`] file: `cpu <n> pending <words> lost <records>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatsLine {
    /// The CPU.
    pub cpu: u32,
    /// Words written to its ring and not read yet.
    pub pending: u64,
    /// Records dropped on it: ring full, or no ring yet.
    pub lost: u64,
}

impl StatsLine {
    /// Parses a line, with or without its `\n`.
    ///
    /// # Errors
    ///
    /// [`LineError::Fields`] or [`LineError::Number`].
    pub fn parse(line: &str) -> Result<Self, LineError> {
        let [cpu_tag, cpu, pending_tag, pending, lost_tag, lost] = fields(line)?;
        if (cpu_tag, pending_tag, lost_tag) != ("cpu", "pending", "lost") {
            return Err(LineError::Fields);
        }
        Ok(Self {
            cpu: number(cpu)?,
            pending: number(pending)?,
            lost: number(lost)?,
        })
    }
}

impl fmt::Display for StatsLine {
    /// The line, with its `\n`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "cpu {} pending {} lost {}",
            self.cpu, self.pending, self.lost
        )
    }
}

/// One user-space event record, as written to [`EMIT_PATH`]: little-endian 64-bit words, the
/// first holding the event id in bits 15:0 and the argument count in bits 23:16 (the rest
/// zero), then one word per argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UserRecord {
    id: EventId,
    len: usize,
    args: [u64; crate::MAX_ARGS],
}

wire_record!(
    /// The fixed little-endian layout of a user-space record: its header word and arguments.
    UserRecordFixed,
    UserRecordFixedWire,
    UserRecord::MAX_BYTES,
    {
        id: u16,
        len: u8,
        reserved: [u8; 5],
        args: [u64; crate::MAX_ARGS],
    }
);

const _: () = {
    assert!(offset_of!(UserRecordFixedWire, id) == 0);
    assert!(offset_of!(UserRecordFixedWire, len) == 2);
    assert!(offset_of!(UserRecordFixedWire, reserved) == 3);
    assert!(offset_of!(UserRecordFixedWire, args) == 8);
};

impl UserRecord {
    /// The longest record, in bytes.
    pub const MAX_BYTES: usize = (1 + crate::MAX_ARGS) * 8;

    /// A record of `event` with `args`.
    ///
    /// # Errors
    ///
    /// [`UserRecordError::ArgCount`] when `args` is not exactly the event's arguments.
    pub fn new(event: &Event, args: &[u64]) -> Result<Self, UserRecordError> {
        if args.len() != event.args().len() {
            return Err(UserRecordError::ArgCount {
                expected: event.args().len(),
                found: args.len(),
            });
        }
        let mut words = [0; crate::MAX_ARGS];
        words[..args.len()].copy_from_slice(args);
        Ok(Self {
            id: event.id(),
            len: args.len(),
            args: words,
        })
    }

    /// The event's id.
    pub const fn id(&self) -> EventId {
        self.id
    }

    /// The arguments.
    pub fn args(&self) -> &[u64] {
        &self.args[..self.len]
    }

    /// The record's bytes, written into `buf`; returns how many.
    pub fn encode(&self, buf: &mut [u8; Self::MAX_BYTES]) -> usize {
        let record = UserRecordFixed {
            id: self.id.get(),
            len: self.len as u8,
            reserved: [0; 5],
            args: self.args,
        };
        let bytes = record.write();
        let len = 8 * (1 + self.len);
        buf[..len].copy_from_slice(&bytes[..len]);
        len
    }

    /// The record `bytes` hold. It does not check that the id names an event; the reader
    /// looks it up and compares [`UserRecord::args`] with the event's arguments.
    ///
    /// # Errors
    ///
    /// [`UserRecordError::Length`] when `bytes` is not a whole number of words between one
    /// and [`UserRecord::MAX_BYTES`] bytes, [`UserRecordError::Reserved`] when the header sets
    /// bits above 23, and [`UserRecordError::ArgCount`] when the header's count does not match
    /// the words that follow it.
    pub fn decode(bytes: &[u8]) -> Result<Self, UserRecordError> {
        if bytes.is_empty() || bytes.len() > Self::MAX_BYTES || !bytes.len().is_multiple_of(8) {
            return Err(UserRecordError::Length { bytes: bytes.len() });
        }
        let found = bytes.len() / 8 - 1;
        let mut padded = [0u8; Self::MAX_BYTES];
        padded[..bytes.len()].copy_from_slice(bytes);
        let record = UserRecordFixed::read(&padded).expect("MAX_BYTES holds a whole record");
        if record.reserved != [0; 5] {
            return Err(UserRecordError::Reserved);
        }
        let len = usize::from(record.len);
        if len != found {
            return Err(UserRecordError::ArgCount {
                expected: len,
                found,
            });
        }
        Ok(Self {
            id: EventId::new(record.id),
            len,
            args: record.args,
        })
    }
}

/// Why a [`UserRecord`] could not be made or decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum UserRecordError {
    /// The record is empty, too long, or not whole words.
    Length {
        /// Its length in bytes.
        bytes: usize,
    },
    /// The header sets reserved bits.
    Reserved,
    /// The number of arguments is wrong.
    ArgCount {
        /// The arguments the event or header names.
        expected: usize,
        /// The arguments given.
        found: usize,
    },
}

impl fmt::Display for UserRecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UserRecordError::Length { bytes } => {
                write!(
                    f,
                    "a user record of {bytes} bytes is not 1 to 9 whole words"
                )
            }
            UserRecordError::Reserved => f.write_str("a user record header sets reserved bits"),
            UserRecordError::ArgCount { expected, found } => {
                write!(f, "a user record has {found} arguments, not {expected}")
            }
        }
    }
}

impl core::error::Error for UserRecordError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::SCHED_SWITCH;
    use std::string::ToString;

    #[test]
    fn paths() {
        assert_eq!(Path::parse(""), Some(Path::Root));
        assert_eq!(Path::parse("/"), Some(Path::Root));
        assert_eq!(Path::parse("events"), Some(Path::Events));
        assert_eq!(Path::parse("/stats/"), Some(Path::Stats));
        assert_eq!(Path::parse("filters"), Some(Path::Filters));
        assert_eq!(Path::parse("clock"), Some(Path::Clock));
        assert_eq!(Path::parse("/host"), Some(Path::Host));
        assert_eq!(Path::parse("hosts"), None);
        assert_eq!(Path::parse("crash"), Some(Path::Crash));
        assert_eq!(Path::parse("/emit"), Some(Path::Emit));
        assert_eq!(Path::parse("cpu/0"), Some(Path::Cpu(0)));
        assert_eq!(Path::parse("cpu/17"), Some(Path::Cpu(17)));
        assert_eq!(Path::parse("cpu"), None);
        assert_eq!(Path::parse("cpu/"), None);
        assert_eq!(Path::parse("cpu/+1"), None);
        assert_eq!(Path::parse("cpu/x"), None);
        assert_eq!(Path::parse("cpus/1"), None);
        assert_eq!(Path::parse("other"), None);
    }

    #[test]
    fn capability_paths() {
        assert_eq!(Path::parse("cap/read"), Some(Path::Cap(Access::Read)));
        assert_eq!(
            Path::parse("/cap/control"),
            Some(Path::Cap(Access::Control))
        );
        assert_eq!(Path::parse("cap"), None);
        assert_eq!(Path::parse("cap/"), None);
        assert_eq!(Path::parse("cap/write"), None);
        assert_eq!(Path::parse("capread"), None);
        for access in [Access::Read, Access::Control] {
            assert_eq!(Path::parse(&access.to_string()), Some(Path::Cap(access)));
        }
    }

    #[test]
    fn control_includes_read_but_not_the_reverse() {
        assert!(Access::Control.includes(Access::Read));
        assert!(Access::Control.includes(Access::Control));
        assert!(Access::Read.includes(Access::Read));
        assert!(!Access::Read.includes(Access::Control));
    }

    #[test]
    fn a_busy_filter_line_is_not_a_command() {
        let line = FilterBusyLine {
            event: &SCHED_SWITCH,
        }
        .to_string();
        assert_eq!(line, "# filter sched.switch is being replaced\n");
        assert!(Command::parse(line.as_bytes()).is_err());
    }

    #[test]
    fn filter_lines_read_back_as_commands() {
        use crate::filter::Filter;
        let filter = Filter::parse(&SCHED_SWITCH, "next_pid == 7")
            .expect("parses")
            .expect("set");
        let line = FilterLine {
            event: &SCHED_SWITCH,
            filter: &filter,
        }
        .to_string();
        assert_eq!(line, "filter sched.switch next_pid == 0x7\n");
        let Ok(Command::Filter {
            event,
            filter: text,
        }) = Command::parse(line.as_bytes())
        else {
            panic!("{line:?} is not a filter command");
        };
        assert_eq!(event, "sched.switch");
        assert_eq!(Filter::parse(&SCHED_SWITCH, text), Ok(Some(filter)));
    }

    #[test]
    fn commands() {
        assert_eq!(
            Command::parse(b"enable syscall\n"),
            Ok(Command::Enable("syscall"))
        );
        assert_eq!(
            Command::parse(b"  disable  sched.switch, syscall "),
            Ok(Command::Disable("sched.switch, syscall"))
        );
        assert_eq!(Command::parse(b"enable"), Ok(Command::Enable("")));
        assert_eq!(
            Command::parse(b"toggle all"),
            Err(CommandError::UnknownVerb)
        );
        assert_eq!(Command::parse(b"\xff"), Err(CommandError::NotUtf8));
        assert_eq!(
            Command::parse(b"filter syscall.enter  nr == 3 && a < 4\n"),
            Ok(Command::Filter {
                event: "syscall.enter",
                filter: "nr == 3 && a < 4"
            })
        );
        assert_eq!(
            Command::parse(b"filter syscall.enter"),
            Err(CommandError::FilterEvent)
        );
        let line = Command::Filter {
            event: "sched.switch",
            filter: "none",
        };
        assert_eq!(Command::parse(line.to_string().as_bytes()), Ok(line));
        assert_eq!(Command::Enable("all").to_string(), "enable all");
    }

    #[test]
    fn cpu_commands() {
        assert_eq!(
            CpuCommand::parse(b"commit 4096\n"),
            Ok(CpuCommand::Commit(4096))
        );
        assert_eq!(CpuCommand::parse(b" commit  0 "), Ok(CpuCommand::Commit(0)));
        for bad in [
            &b"commit"[..],
            b"commit +3",
            b"commit -1",
            b"commit 1 2",
            b"commit x",
        ] {
            assert_eq!(
                CpuCommand::parse(bad),
                Err(CommandError::Position),
                "{bad:?}"
            );
        }
        assert_eq!(
            CpuCommand::parse(b"commit 18446744073709551616"),
            Err(CommandError::Position)
        );
        assert_eq!(
            CpuCommand::parse(b"enable all"),
            Err(CommandError::UnknownVerb)
        );
        assert_eq!(CpuCommand::parse(b"\xff"), Err(CommandError::NotUtf8));
        let text = CpuCommand::Commit(77).to_string();
        assert_eq!(text, "commit 77");
        assert_eq!(
            CpuCommand::parse(text.as_bytes()),
            Ok(CpuCommand::Commit(77))
        );
    }

    #[test]
    fn map_size() {
        assert_eq!(CPU_MAP_BYTES, 17 * 4096);
        assert!(CPU_RING_WORDS.is_power_of_two());
    }

    #[test]
    fn event_lines_round_trip() {
        let line = EventLine::new(&SCHED_SWITCH, true);
        let text = line.to_string();
        assert_eq!(text, "2 sched.switch sched info on\n");
        assert_eq!(EventLine::parse(&text), Ok(line));
        assert_eq!(
            EventLine::parse("2 sched.switch sched info"),
            Err(LineError::Fields)
        );
        assert_eq!(
            EventLine::parse("x sched.switch sched info on"),
            Err(LineError::Number)
        );
        assert_eq!(
            EventLine::parse("2 sched.switch sched loud on"),
            Err(LineError::Level)
        );
        assert_eq!(
            EventLine::parse("2 sched.switch sched info yes"),
            Err(LineError::State)
        );
    }

    #[test]
    fn stats_lines_round_trip() {
        let line = StatsLine {
            cpu: 3,
            pending: 48,
            lost: 2,
        };
        let text = line.to_string();
        assert_eq!(text, "cpu 3 pending 48 lost 2\n");
        assert_eq!(StatsLine::parse(&text), Ok(line));
        assert_eq!(
            StatsLine::parse("cpu 3 queued 48 lost 2"),
            Err(LineError::Fields)
        );
    }

    #[test]
    fn user_records_round_trip() {
        use crate::kernel::{SCHED_PROC_EXIT, SCHED_PROC_FORK};
        let record = UserRecord::new(&SCHED_PROC_EXIT, &[42, 23, 0]).expect("three arguments");
        let mut buf = [0; UserRecord::MAX_BYTES];
        let len = record.encode(&mut buf);
        assert_eq!(len, 32);
        assert_eq!(&buf[..8], &[0x18, 0x00, 0x03, 0, 0, 0, 0, 0]);
        let back = UserRecord::decode(&buf[..len]).expect("valid");
        assert_eq!(back, record);
        assert_eq!(back.id(), SCHED_PROC_EXIT.id());
        assert_eq!(back.args(), [42, 23, 0]);
        assert_eq!(
            UserRecord::new(&SCHED_PROC_FORK, &[1]),
            Err(UserRecordError::ArgCount {
                expected: 2,
                found: 1
            })
        );
    }

    #[test]
    fn bad_user_records_are_refused() {
        let mut buf = [0; UserRecord::MAX_BYTES];
        let len = UserRecord::new(&crate::kernel::SCHED_PROC_EXEC, &[7])
            .expect("one argument")
            .encode(&mut buf);
        assert_eq!(
            UserRecord::decode(&[]),
            Err(UserRecordError::Length { bytes: 0 })
        );
        assert_eq!(
            UserRecord::decode(&buf[..len - 1]),
            Err(UserRecordError::Length { bytes: len - 1 })
        );
        assert_eq!(
            UserRecord::decode(&[0; UserRecord::MAX_BYTES + 8]),
            Err(UserRecordError::Length {
                bytes: UserRecord::MAX_BYTES + 8
            })
        );
        // One argument word missing, and one too many.
        assert_eq!(
            UserRecord::decode(&buf[..8]),
            Err(UserRecordError::ArgCount {
                expected: 1,
                found: 0
            })
        );
        assert_eq!(
            UserRecord::decode(&buf[..len + 8]),
            Err(UserRecordError::ArgCount {
                expected: 1,
                found: 2
            })
        );
        let mut reserved = buf;
        reserved[3] = 1;
        assert_eq!(
            UserRecord::decode(&reserved[..len]),
            Err(UserRecordError::Reserved)
        );
    }
}
