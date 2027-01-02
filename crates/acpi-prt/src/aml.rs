//! Minimal AML namespace walker for PCI root bridges and their `_PRT` packages.
//!
//! This is not an AML interpreter. It decodes package lengths, names, data
//! objects and the namespace declarations needed to walk `Scope` and `Device`
//! bodies, skips method bodies by their package length, and decodes the
//! `Name(_PRT, Package(...))` object of a PCI root bridge.

use crate::{Entry, Error, Pin, RootBridge, RootBridgeHid, Route};
use alloc::string::String;
use alloc::vec::Vec;

const MAX_DEPTH: usize = 64;
const MAX_PACKAGE_ELEMENTS: usize = 0xFFFF;

enum Value {
    Integer(u64),
    String(String),
    Name(String),
    Package(Package),
    Other,
}

struct Package {
    items: Vec<Value>,
    count: usize,
}

impl Package {
    fn len(&self) -> usize {
        self.count
    }

    fn get(&self, index: usize) -> Option<&Value> {
        if index < self.count {
            self.items.get(index)
        } else {
            None
        }
    }

    fn slots(&self) -> impl Iterator<Item = Option<&Value>> {
        (0..self.count.min(self.items.len())).map(|index| self.items.get(index))
    }
}

#[derive(Default)]
pub(crate) struct Namespace {
    entries: Vec<NamespaceEntry>,
}

struct NamespaceEntry {
    path: String,
    hid: Option<Value>,
    bbn: Option<Value>,
    seg: Option<Value>,
    prt: Option<Value>,
}

impl Namespace {
    fn entry_mut(&mut self, path: &str) -> &mut NamespaceEntry {
        let index = match self.entries.iter().position(|entry| entry.path == path) {
            Some(index) => index,
            None => {
                self.entries.push(NamespaceEntry {
                    path: String::from(path),
                    hid: None,
                    bbn: None,
                    seg: None,
                    prt: None,
                });
                self.entries.len() - 1
            }
        };
        &mut self.entries[index]
    }

    fn ensure(&mut self, path: &str) {
        self.entry_mut(path);
    }

    fn contains_path(&self, path: &str) -> bool {
        self.entries.iter().any(|entry| entry.path == path)
    }

    fn record(&mut self, path: &str, leaf: &str, value: Value) {
        let entry = self.entry_mut(path);
        match leaf {
            "_HID" => entry.hid = Some(value),
            "_BBN" => entry.bbn = Some(value),
            "_SEG" => entry.seg = Some(value),
            "_PRT" => entry.prt = Some(value),
            _ => {}
        }
    }
}

pub(crate) fn find_root_bridges(aml: &[u8]) -> Result<Vec<RootBridge>, Error> {
    let mut namespace = Namespace::default();
    collect_namespace(aml, &mut namespace)?;
    roots_from_namespace(&namespace)
}

pub(crate) fn collect_namespace(aml: &[u8], namespace: &mut Namespace) -> Result<(), Error> {
    walk_term_list(aml, "\\", namespace, 0)
}

pub(crate) fn roots_from_namespace(namespace: &Namespace) -> Result<Vec<RootBridge>, Error> {
    let mut roots = Vec::new();
    for entry in &namespace.entries {
        let NamespaceEntry {
            path,
            hid,
            bbn,
            seg,
            prt,
        } = entry;
        let Some(hid) = hid.as_ref().and_then(hid_from_value) else {
            continue;
        };
        let Some(prt) = prt.as_ref() else {
            continue;
        };
        let bus = match bbn {
            None => 0,
            Some(Value::Integer(raw)) => {
                u8::try_from(*raw).map_err(|_| Error::MalformedAml("_BBN does not fit u8"))?
            }
            Some(_) => return Err(Error::UnresolvedBbn),
        };
        let segment = match seg {
            None => 0,
            Some(Value::Integer(raw)) => {
                u16::try_from(*raw).map_err(|_| Error::MalformedAml("_SEG does not fit u16"))?
            }
            Some(_) => return Err(Error::UnresolvedSeg),
        };
        let Value::Package(items) = prt else {
            // A `Method(_PRT)` or other non-package value cannot be decoded
            // statically; skip this bridge and keep routes from other bridges.
            continue;
        };
        let entries = decode_prt(items)?;
        roots.push(RootBridge {
            path: path.clone(),
            hid,
            segment,
            bus,
            entries,
        });
    }
    Ok(roots)
}

fn walk_term_list(
    data: &[u8],
    prefix: &str,
    namespace: &mut Namespace,
    depth: usize,
) -> Result<(), Error> {
    if depth > MAX_DEPTH {
        return Err(Error::MalformedAml("nesting too deep"));
    }

    let mut pos = 0;
    while pos < data.len() {
        let op = *data.get(pos).ok_or(Error::Truncated)?;
        match op {
            // AliasOp: NameString NameString
            0x06 => {
                let name_pos = pos.checked_add(1).ok_or(Error::Truncated)?;
                let (_, next) = parse_name_string_at(data, name_pos)?;
                let (_, next) = parse_name_string_at(data, next)?;
                pos = next;
            }
            // NameOp: NameString DataRefObject
            0x08 => {
                let name_pos = pos.checked_add(1).ok_or(Error::Truncated)?;
                let (name, next) = parse_name_string_at(data, name_pos)?;
                let mut value_pos = next;
                let value = parse_data_object(data, &mut value_pos, 0)?;
                pos = value_pos;
                let target = join_path(prefix, &name, namespace)?;
                let (owner, leaf) = split_leaf(&target);
                namespace.record(owner, leaf, value);
            }
            // ScopeOp: PkgLength NameString TermList
            0x10 => {
                let body = take_package(data, &mut pos, 1)?;
                let (name, body_pos) = parse_name_string_at(body, 0)?;
                let scope_path = join_path(prefix, &name, namespace)?;
                namespace.ensure(&scope_path);
                let rest = body.get(body_pos..).ok_or(Error::Truncated)?;
                walk_term_list(rest, &scope_path, namespace, depth + 1)?;
            }
            // MethodOp: PkgLength NameString MethodFlags TermList
            0x14 => {
                let body = take_package(data, &mut pos, 1)?;
                let (name, _) = parse_name_string_at(body, 0)?;
                let target = join_path(prefix, &name, namespace)?;
                let (owner, leaf) = split_leaf(&target);
                namespace.record(owner, leaf, Value::Other);
            }
            // ExternalOp: NameString ObjectType ArgumentCount
            0x15 => {
                let name_pos = pos.checked_add(1).ok_or(Error::Truncated)?;
                let (_, next) = parse_name_string_at(data, name_pos)?;
                let next = next.checked_add(2).ok_or(Error::Truncated)?;
                if next > data.len() {
                    return Err(Error::Truncated);
                }
                pos = next;
            }
            // Extended opcodes.
            0x5B => {
                let second = *data.get(pos + 1).ok_or(Error::Truncated)?;
                match second {
                    // MutexOp: NameString SyncFlags
                    0x01 => {
                        let name_pos = pos.checked_add(2).ok_or(Error::Truncated)?;
                        let (_, next) = parse_name_string_at(data, name_pos)?;
                        let next = next.checked_add(1).ok_or(Error::Truncated)?;
                        if next > data.len() {
                            return Err(Error::Truncated);
                        }
                        pos = next;
                    }
                    // EventOp: NameString
                    0x02 => {
                        let name_pos = pos.checked_add(2).ok_or(Error::Truncated)?;
                        let (_, next) = parse_name_string_at(data, name_pos)?;
                        pos = next;
                    }
                    // OpRegionOp: NameString RegionSpace RegionOffset RegionLen
                    0x80 => {
                        let name_pos = pos.checked_add(2).ok_or(Error::Truncated)?;
                        let (_, next) = parse_name_string_at(data, name_pos)?;
                        let mut region_pos = next.checked_add(1).ok_or(Error::Truncated)?;
                        if region_pos > data.len() {
                            return Err(Error::Truncated);
                        }
                        skip_term_arg(data, &mut region_pos, depth + 1)?;
                        skip_term_arg(data, &mut region_pos, depth + 1)?;
                        pos = region_pos;
                    }
                    // FieldOp, IndexFieldOp, BankFieldOp.
                    0x81 | 0x86 | 0x87 => {
                        let _ = take_package(data, &mut pos, 2)?;
                    }
                    // DeviceOp: PkgLength NameString TermList
                    0x82 => {
                        let body = take_package(data, &mut pos, 2)?;
                        let (name, body_pos) = parse_name_string_at(body, 0)?;
                        let path = declaration_path(prefix, &name)?;
                        namespace.ensure(&path);
                        let rest = body.get(body_pos..).ok_or(Error::Truncated)?;
                        walk_term_list(rest, &path, namespace, depth + 1)?;
                    }
                    // ProcessorOp, PowerResOp, ThermalZoneOp.
                    0x83..=0x85 => {
                        let _ = take_package(data, &mut pos, 2)?;
                    }
                    // DataRegionOp: NameString TermArg TermArg TermArg
                    0x88 => {
                        let name_pos = pos.checked_add(2).ok_or(Error::Truncated)?;
                        let (_, mut next) = parse_name_string_at(data, name_pos)?;
                        skip_term_arg(data, &mut next, depth + 1)?;
                        skip_term_arg(data, &mut next, depth + 1)?;
                        skip_term_arg(data, &mut next, depth + 1)?;
                        pos = next;
                    }
                    _ => return Err(Error::MalformedAml("unsupported extended opcode")),
                }
            }
            // IfOp, ElseOp, WhileOp: skip the whole package.
            0xA0..=0xA2 => {
                let _ = take_package(data, &mut pos, 1)?;
            }
            // CreateDWordField, CreateWordField, CreateByteField, CreateBitField,
            // CreateQWordField: three operands (source, index and field name).
            0x8A..=0x8D | 0x8F => {
                skip_operands(data, &mut pos, 3, depth)?;
            }
            // Store, CopyObject, Notify and expression statements do not
            // declare namespace routing properties.
            0x70..=0x89 | 0x8E | 0x90..=0x99 | 0x9C..=0x9E | 0xA4 => {
                skip_term_arg(data, &mut pos, depth)?;
            }
            // NoopOp, BreakOp, ContinueOp.
            0xA3 | 0xA5 | 0x9F => {
                pos = pos.checked_add(1).ok_or(Error::Truncated)?;
            }
            _ => return Err(Error::MalformedAml("unsupported AML opcode at term list")),
        }
    }
    Ok(())
}

fn hid_from_value(value: &Value) -> Option<RootBridgeHid> {
    match value {
        Value::Integer(raw) => u32::try_from(*raw)
            .ok()
            .and_then(RootBridgeHid::from_eisa_id),
        Value::String(id) => RootBridgeHid::from_id_string(id),
        _ => None,
    }
}

fn decode_prt(items: &Package) -> Result<Vec<Entry>, Error> {
    let mut entries = Vec::with_capacity(items.items.len());
    for item in items.slots() {
        let Some(item) = item else {
            continue;
        };
        let Value::Package(parts) = item else {
            return Err(Error::MalformedPrt("entry is not a Package"));
        };
        if parts.slots().all(|slot| slot.is_none()) {
            continue;
        }
        if parts.len() != 4 {
            return Err(Error::MalformedPrt("entry must have four elements"));
        }
        let address = parts
            .get(0)
            .and_then(as_u32)
            .ok_or(Error::MalformedPrt("address is not a 32-bit integer"))?;
        let pin_raw = parts
            .get(1)
            .and_then(as_u64)
            .ok_or(Error::MalformedPrt("pin is not an integer"))?;
        let pin_raw = u8::try_from(pin_raw).map_err(|_| Error::MalformedPrt("pin out of range"))?;
        let pin = Pin::from_raw(pin_raw).ok_or(Error::InvalidPin(u32::from(pin_raw)))?;
        let source_index = parts
            .get(3)
            .and_then(as_u32)
            .ok_or(Error::MalformedPrt("source index is not a 32-bit integer"))?;
        let route = match parts.get(2) {
            Some(Value::Integer(0)) => Route::Gsi(source_index),
            Some(Value::Name(name) | Value::String(name)) => Route::Link {
                name: name.clone(),
                source_index,
            },
            Some(Value::Integer(_)) => return Err(Error::InvalidSource),
            _ => return Err(Error::MalformedPrt("source is not an integer or name")),
        };
        entries.push(Entry {
            address,
            pin,
            route,
        });
    }
    Ok(entries)
}

fn as_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Integer(raw) => Some(*raw),
        _ => None,
    }
}

fn as_u32(value: &Value) -> Option<u32> {
    as_u64(value).and_then(|raw| u32::try_from(raw).ok())
}

fn join_path(prefix: &str, name: &str, namespace: &Namespace) -> Result<String, Error> {
    if let Some(path) = anchored_path(prefix, name)? {
        return Ok(path);
    }

    let mut name_segments = Vec::new();
    for segment in name.split('.') {
        if segment.is_empty() {
            return Err(Error::InvalidName);
        }
        name_segments.push(segment);
    }
    let prefix_segments = path_segments(prefix);
    let first = *name_segments.first().ok_or(Error::InvalidName)?;
    for depth in (0..=prefix_segments.len()).rev() {
        let mut scope = Vec::with_capacity(depth + name_segments.len());
        scope.extend_from_slice(&prefix_segments[..depth]);
        scope.push(first);
        if namespace.contains_path(&format_path(&scope)) {
            scope.extend_from_slice(&name_segments[1..]);
            return Ok(format_path(&scope));
        }
    }
    append_segments(&prefix_segments, name)
}

fn declaration_path(prefix: &str, name: &str) -> Result<String, Error> {
    if let Some(path) = anchored_path(prefix, name)? {
        return Ok(path);
    }
    append_segments(&path_segments(prefix), name)
}

fn anchored_path(prefix: &str, name: &str) -> Result<Option<String>, Error> {
    if let Some(rest) = name.strip_prefix('\\') {
        return append_segments(&[], rest).map(Some);
    }
    if name.starts_with('^') {
        let mut segments = path_segments(prefix);
        let mut rest = name;
        while let Some(stripped) = rest.strip_prefix('^') {
            rest = stripped;
            if segments.pop().is_none() {
                return Err(Error::InvalidName);
            }
        }
        return append_segments(&segments, rest).map(Some);
    }
    Ok(None)
}

fn path_segments(path: &str) -> Vec<&str> {
    path.trim_start_matches('\\')
        .split('.')
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn append_segments(base: &[&str], name: &str) -> Result<String, Error> {
    let mut segments = base.to_vec();
    if !name.is_empty() {
        for segment in name.split('.') {
            if segment.is_empty() {
                return Err(Error::InvalidName);
            }
            segments.push(segment);
        }
    }
    Ok(format_path(&segments))
}

fn format_path(segments: &[&str]) -> String {
    let mut path = String::from("\\");
    path.push_str(&segments.join("."));
    path
}

fn split_leaf(path: &str) -> (&str, &str) {
    match path.rfind('.') {
        Some(index) => (&path[..index], &path[index + 1..]),
        None => ("\\", path.strip_prefix('\\').unwrap_or(path)),
    }
}

fn take_package<'a>(
    data: &'a [u8],
    pos: &mut usize,
    opcode_bytes: usize,
) -> Result<&'a [u8], Error> {
    let pkg_start = pos.checked_add(opcode_bytes).ok_or(Error::Truncated)?;
    if pkg_start >= data.len() {
        return Err(Error::Truncated);
    }
    let (pkg_len, len_bytes) = parse_pkg_length(data, pkg_start)?;
    let next = pkg_start
        .checked_add(pkg_len)
        .ok_or(Error::InvalidPackageLength)?;
    if next > data.len() {
        return Err(Error::Truncated);
    }
    let body_start = pkg_start
        .checked_add(len_bytes)
        .ok_or(Error::InvalidPackageLength)?;
    if body_start > next {
        return Err(Error::InvalidPackageLength);
    }
    let body = data.get(body_start..next).ok_or(Error::Truncated)?;
    *pos = next;
    Ok(body)
}

fn parse_pkg_length(data: &[u8], start: usize) -> Result<(usize, usize), Error> {
    let first = *data.get(start).ok_or(Error::Truncated)?;
    let extra = usize::from(first >> 6);
    let used = 1usize
        .checked_add(extra)
        .ok_or(Error::InvalidPackageLength)?;
    let end = start.checked_add(used).ok_or(Error::InvalidPackageLength)?;
    if end > data.len() {
        return Err(Error::Truncated);
    }
    let mut value = if extra == 0 {
        usize::from(first & 0x3F)
    } else {
        usize::from(first & 0x0F)
    };
    for index in 0..extra {
        let byte = *data.get(start + 1 + index).ok_or(Error::Truncated)?;
        value |= usize::from(byte) << (4 + 8 * index);
    }
    if value < used {
        return Err(Error::InvalidPackageLength);
    }
    if start.checked_add(value).is_none_or(|end| end > data.len()) {
        return Err(Error::InvalidPackageLength);
    }
    Ok((value, used))
}

fn parse_name_string_at(data: &[u8], start: usize) -> Result<(String, usize), Error> {
    let mut pos = start;
    let mut name = String::new();
    let mut rooted = false;
    if data.get(pos) == Some(&b'\\') {
        rooted = true;
        pos = pos.checked_add(1).ok_or(Error::Truncated)?;
    } else {
        while data.get(pos) == Some(&b'^') {
            name.push('^');
            pos = pos.checked_add(1).ok_or(Error::Truncated)?;
        }
    }

    if data.get(pos) == Some(&0x00) {
        pos = pos.checked_add(1).ok_or(Error::Truncated)?;
        if !rooted && name.is_empty() {
            return Err(Error::InvalidName);
        }
        if rooted {
            name.clear();
            name.push('\\');
        }
        return Ok((name, pos));
    }

    let seg_count = match data.get(pos) {
        Some(0x2E) => {
            pos = pos.checked_add(1).ok_or(Error::Truncated)?;
            2usize
        }
        Some(0x2F) => {
            pos = pos.checked_add(1).ok_or(Error::Truncated)?;
            let count = *data.get(pos).ok_or(Error::Truncated)?;
            pos = pos.checked_add(1).ok_or(Error::Truncated)?;
            usize::from(count)
        }
        Some(_) => 1usize,
        None => return Err(Error::Truncated),
    };
    if seg_count == 0 {
        return Err(Error::InvalidName);
    }
    let needed = seg_count.checked_mul(4).ok_or(Error::InvalidName)?;
    let end = pos.checked_add(needed).ok_or(Error::Truncated)?;
    if end > data.len() {
        return Err(Error::Truncated);
    }

    if rooted {
        name.clear();
        name.push('\\');
    }
    for index in 0..seg_count {
        let seg = data.get(pos..pos + 4).ok_or(Error::Truncated)?;
        let seg = parse_seg(seg)?;
        if index > 0 {
            name.push('.');
        }
        name.push_str(&seg);
        pos = pos.checked_add(4).ok_or(Error::Truncated)?;
    }
    Ok((name, pos))
}

fn parse_seg(seg: &[u8]) -> Result<String, Error> {
    let first = *seg.first().ok_or(Error::Truncated)?;
    if !(first.is_ascii_uppercase() || first == b'_') {
        return Err(Error::InvalidName);
    }
    for byte in seg.iter().skip(1) {
        if !(byte.is_ascii_uppercase() || byte.is_ascii_digit() || *byte == b'_') {
            return Err(Error::InvalidName);
        }
    }
    let mut text = String::with_capacity(4);
    for byte in seg {
        text.push(char::from(*byte));
    }
    while text.len() > 1 && text.ends_with('_') {
        text.pop();
    }
    Ok(text)
}

fn parse_data_object(data: &[u8], pos: &mut usize, depth: usize) -> Result<Value, Error> {
    if depth > MAX_DEPTH {
        return Err(Error::MalformedAml("nesting too deep"));
    }
    let op = *data.get(*pos).ok_or(Error::Truncated)?;
    match op {
        0x00 => {
            *pos = pos.checked_add(1).ok_or(Error::Truncated)?;
            Ok(Value::Integer(0))
        }
        0x01 => {
            *pos = pos.checked_add(1).ok_or(Error::Truncated)?;
            Ok(Value::Integer(1))
        }
        0xFF => {
            *pos = pos.checked_add(1).ok_or(Error::Truncated)?;
            Ok(Value::Integer(u64::MAX))
        }
        0x0A => {
            *pos = pos.checked_add(1).ok_or(Error::Truncated)?;
            let value = read_le(data, pos, 1)?;
            Ok(Value::Integer(value))
        }
        0x0B => {
            *pos = pos.checked_add(1).ok_or(Error::Truncated)?;
            let value = read_le(data, pos, 2)?;
            Ok(Value::Integer(value))
        }
        0x0C => {
            *pos = pos.checked_add(1).ok_or(Error::Truncated)?;
            let value = read_le(data, pos, 4)?;
            Ok(Value::Integer(value))
        }
        0x0D => {
            let start = pos.checked_add(1).ok_or(Error::Truncated)?;
            let rest = data.get(start..).ok_or(Error::Truncated)?;
            let terminator = rest
                .iter()
                .position(|byte| *byte == 0)
                .ok_or(Error::Truncated)?;
            let bytes = rest.get(..terminator).ok_or(Error::Truncated)?;
            let text =
                core::str::from_utf8(bytes).map_err(|_| Error::MalformedAml("non-UTF-8 string"))?;
            *pos = start.checked_add(terminator + 1).ok_or(Error::Truncated)?;
            Ok(Value::String(String::from(text)))
        }
        0x0E => {
            *pos = pos.checked_add(1).ok_or(Error::Truncated)?;
            let value = read_le(data, pos, 8)?;
            Ok(Value::Integer(value))
        }
        0x11 => {
            let _ = take_package(data, pos, 1)?;
            Ok(Value::Other)
        }
        0x12 => parse_package(data, pos, depth),
        0x13 => parse_var_package(data, pos, depth),
        0x5B => {
            let second = *data.get(*pos + 1).ok_or(Error::Truncated)?;
            match second {
                // RevisionOp; the value is not used by _PRT decoding.
                0x30 => {
                    *pos = pos.checked_add(2).ok_or(Error::Truncated)?;
                    Ok(Value::Other)
                }
                _ => Err(Error::MalformedAml("unexpected extended data object")),
            }
        }
        byte if is_name_start(byte) => {
            let (name, next) = parse_name_string_at(data, *pos)?;
            *pos = next;
            Ok(Value::Name(name))
        }
        _ => Err(Error::MalformedAml("unexpected AML data object")),
    }
}

fn parse_package(data: &[u8], pos: &mut usize, depth: usize) -> Result<Value, Error> {
    let body = take_package(data, pos, 1)?;
    let (count_byte, elements) = body.split_first().ok_or(Error::Truncated)?;
    let count = usize::from(*count_byte);
    let items = parse_package_items(elements, depth)?;
    Ok(Value::Package(Package { items, count }))
}

fn parse_var_package(data: &[u8], pos: &mut usize, depth: usize) -> Result<Value, Error> {
    let body = take_package(data, pos, 1)?;
    let mut inner_pos = 0;
    let count = match parse_data_object(body, &mut inner_pos, depth + 1) {
        Ok(Value::Integer(raw)) => raw,
        Ok(_) | Err(_) => return Ok(Value::Other),
    };
    let count =
        usize::try_from(count).map_err(|_| Error::MalformedAml("VarPackage count out of range"))?;
    if count > MAX_PACKAGE_ELEMENTS {
        return Err(Error::MalformedAml("VarPackage count exceeds maximum"));
    }
    let elements = body.get(inner_pos..).ok_or(Error::Truncated)?;
    let items = parse_package_items(elements, depth)?;
    Ok(Value::Package(Package { items, count }))
}

fn parse_package_items(elements: &[u8], depth: usize) -> Result<Vec<Value>, Error> {
    let mut inner_pos = 0;
    let mut items = Vec::new();
    while inner_pos < elements.len() {
        items.push(parse_data_object(elements, &mut inner_pos, depth + 1)?);
    }
    Ok(items)
}

fn read_le(data: &[u8], pos: &mut usize, bytes: usize) -> Result<u64, Error> {
    let end = pos.checked_add(bytes).ok_or(Error::Truncated)?;
    let slice = data.get(*pos..end).ok_or(Error::Truncated)?;
    let mut value = 0u64;
    for (shift, byte) in slice.iter().enumerate() {
        value |= u64::from(*byte) << (shift * 8);
    }
    *pos = end;
    Ok(value)
}

fn is_name_start(byte: u8) -> bool {
    byte.is_ascii_uppercase()
        || byte == b'_'
        || byte == b'\\'
        || byte == b'^'
        || byte == 0x2E
        || byte == 0x2F
}

fn skip_term_arg(data: &[u8], pos: &mut usize, depth: usize) -> Result<(), Error> {
    if depth > MAX_DEPTH {
        return Err(Error::MalformedAml("nesting too deep"));
    }
    let op = *data.get(*pos).ok_or(Error::Truncated)?;
    match op {
        0x00 | 0x01 | 0x0A..=0x0E | 0x11..=0x13 | 0xFF => {
            let _ = parse_data_object(data, pos, depth)?;
            Ok(())
        }
        0x60..=0x6E => {
            *pos = pos.checked_add(1).ok_or(Error::Truncated)?;
            Ok(())
        }
        0x5B => skip_extended_term_arg(data, pos, depth),
        0x70 | 0x71 | 0x72 | 0x73 | 0x74 | 0x77 | 0x79 | 0x7A | 0x7B | 0x7C | 0x7D | 0x7E
        | 0x7F | 0x84 | 0x85 => {
            let operands = match op {
                0x71 => 1,
                0x70 => 2,
                _ => 3,
            };
            skip_operands(data, pos, operands, depth)
        }
        0x75 | 0x76 | 0x83 | 0x87 | 0x8E | 0x92 | 0xA4 => skip_operands(data, pos, 1, depth),
        0x78 => skip_operands(data, pos, 4, depth),
        0x80 | 0x81 | 0x82 | 0x86 | 0x90 | 0x91 | 0x93 | 0x94 | 0x95 | 0x96 | 0x97 | 0x98
        | 0x99 | 0x9D => skip_operands(data, pos, 2, depth),
        0x89 => skip_match_operands(data, pos, depth),
        0x88 | 0x8A | 0x8B | 0x8C | 0x8D | 0x8F | 0x9C => skip_operands(data, pos, 3, depth),
        0x9E => skip_operands(data, pos, 4, depth),
        byte if is_name_start(byte) => {
            let (_, next) = parse_name_string_at(data, *pos)?;
            *pos = next;
            Ok(())
        }
        _ => Err(Error::MalformedAml("unsupported AML term argument")),
    }
}

fn skip_extended_term_arg(data: &[u8], pos: &mut usize, depth: usize) -> Result<(), Error> {
    let second = *data.get(*pos + 1).ok_or(Error::Truncated)?;
    match second {
        // RevisionOp, DebugOp, TimerOp: no operands.
        0x30 | 0x31 | 0x33 => {
            *pos = pos.checked_add(2).ok_or(Error::Truncated)?;
            Ok(())
        }
        // StallOp, SleepOp, ResetOp, ReleaseOp: one TermArg.
        0x21 | 0x22 | 0x26 | 0x27 => {
            *pos = pos.checked_add(2).ok_or(Error::Truncated)?;
            skip_term_arg(data, pos, depth + 1)
        }
        // SignalOp: one SuperName.
        0x24 => {
            *pos = pos.checked_add(2).ok_or(Error::Truncated)?;
            skip_term_arg(data, pos, depth + 1)
        }
        // AcquireOp: SuperName and WordData.
        0x23 => {
            *pos = pos.checked_add(2).ok_or(Error::Truncated)?;
            skip_term_arg(data, pos, depth + 1)?;
            let end = pos.checked_add(2).ok_or(Error::Truncated)?;
            if end > data.len() {
                return Err(Error::Truncated);
            }
            *pos = end;
            Ok(())
        }
        // WaitOp, FromBCD, ToBCD: two TermArgs.
        0x25 | 0x28 | 0x29 => {
            *pos = pos.checked_add(2).ok_or(Error::Truncated)?;
            skip_n_args(data, pos, 2, depth)
        }
        // LoadOp: NameString and SuperName.
        0x20 => {
            *pos = pos.checked_add(2).ok_or(Error::Truncated)?;
            let (_, next) = parse_name_string_at(data, *pos)?;
            *pos = next;
            skip_term_arg(data, pos, depth + 1)
        }
        // UnloadOp: SuperName.
        0x2A => {
            *pos = pos.checked_add(2).ok_or(Error::Truncated)?;
            skip_term_arg(data, pos, depth + 1)
        }
        _ => Err(Error::MalformedAml(
            "unsupported extended AML term argument",
        )),
    }
}

fn skip_match_operands(data: &[u8], pos: &mut usize, depth: usize) -> Result<(), Error> {
    let mut cursor = (*pos).checked_add(1).ok_or(Error::Truncated)?;
    skip_term_arg(data, &mut cursor, depth + 1)?;
    for _ in 0..2 {
        cursor = cursor.checked_add(1).ok_or(Error::Truncated)?;
        if cursor > data.len() {
            return Err(Error::Truncated);
        }
        skip_term_arg(data, &mut cursor, depth + 1)?;
    }
    skip_term_arg(data, &mut cursor, depth + 1)?;
    *pos = cursor;
    Ok(())
}

fn skip_operands(data: &[u8], pos: &mut usize, count: usize, depth: usize) -> Result<(), Error> {
    let mut cursor = (*pos).checked_add(1).ok_or(Error::Truncated)?;
    skip_n_args(data, &mut cursor, count, depth)?;
    *pos = cursor;
    Ok(())
}

fn skip_n_args(data: &[u8], pos: &mut usize, count: usize, depth: usize) -> Result<(), Error> {
    let mut cursor = *pos;
    for _ in 0..count {
        skip_term_arg(data, &mut cursor, depth + 1)?;
    }
    *pos = cursor;
    Ok(())
}
