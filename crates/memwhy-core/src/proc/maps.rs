//! Parser for `/proc/PID/maps`.
//!
//! The format is line based: `start-end perms offset dev inode  path`. The
//! path is the only free-form field. It may contain spaces, may end in
//! ` (deleted)`, and the kernel escapes newlines and backslashes as octal.

use std::ffi::OsString;
use std::fmt;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use crate::error::ProcError;

/// Permission bits of a mapping, as in `rwxp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Perms {
    /// Readable.
    pub read: bool,
    /// Writable.
    pub write: bool,
    /// Executable.
    pub exec: bool,
    /// Shared (`s`) rather than private (`p`).
    pub shared: bool,
}

impl Perms {
    /// Parses the four-character field. Unknown characters count as "not set".
    pub fn parse(field: &str) -> Perms {
        let mut chars = field.chars();
        let mut next_is = |c: char| chars.next() == Some(c);
        Perms {
            read: next_is('r'),
            write: next_is('w'),
            exec: next_is('x'),
            shared: next_is('s'),
        }
    }

    /// True for `---p`, a reservation nobody can touch.
    pub fn is_none(&self) -> bool {
        !self.read && !self.write && !self.exec
    }
}

impl fmt::Display for Perms {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let c = |b: bool, ch: char| if b { ch } else { '-' };
        write!(
            f,
            "{}{}{}{}",
            c(self.read, 'r'),
            c(self.write, 'w'),
            c(self.exec, 'x'),
            if self.shared { 's' } else { 'p' }
        )
    }
}

/// What a mapping is backed by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapPath {
    /// Anonymous private memory with no name.
    Anonymous,
    /// A regular file. `(deleted)` is removed from the path and recorded in
    /// [`Mapping::deleted`].
    File(PathBuf),
    /// The brk heap, `[heap]`.
    Heap,
    /// The main stack, `[stack]` (or `[stack:TID]` on old kernels).
    Stack,
    /// Kernel-provided names such as `[vdso]`, `[vvar]` and named anonymous
    /// memory `[anon:name]`. The brackets are kept.
    Special(String),
    /// Shared memory without a normal file behind it: memfd, `/dev/shm`,
    /// SysV segments and `/dev/zero`. Holds the name without the leading slash
    /// for memfd (`memfd:name`) and the full path otherwise.
    Shared(String),
}

/// One line of `/proc/PID/maps`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    /// First address.
    pub start: u64,
    /// One past the last address.
    pub end: u64,
    /// Permissions.
    pub perms: Perms,
    /// Offset into the file, 0 for anonymous memory.
    pub offset: u64,
    /// Inode of the backing file, 0 for anonymous memory.
    pub inode: u64,
    /// What backs the mapping.
    pub path: MapPath,
    /// The kernel printed ` (deleted)`: the file was unlinked after mapping.
    pub deleted: bool,
}

impl Mapping {
    /// Builds a mapping without file details; handy in tests and decoders.
    pub fn new(start: u64, end: u64, perms: Perms, path: MapPath) -> Mapping {
        Mapping {
            start,
            end,
            perms,
            offset: 0,
            inode: 0,
            path,
            deleted: false,
        }
    }

    /// Length in bytes.
    pub fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    /// True when the mapping covers no addresses.
    pub fn is_empty(&self) -> bool {
        self.end <= self.start
    }

    /// True when `addr` lies inside the mapping.
    pub fn contains(&self, addr: u64) -> bool {
        addr >= self.start && addr < self.end
    }

    /// True for memory that is not backed by a file or shared segment:
    /// unnamed anonymous memory and `[anon:name]` regions.
    pub fn is_anonymous_like(&self) -> bool {
        match &self.path {
            MapPath::Anonymous => true,
            MapPath::Special(s) => s.starts_with("[anon:") || s.starts_with("[anon_shmem:"),
            _ => false,
        }
    }

    /// The file path for file-backed mappings.
    pub fn file_path(&self) -> Option<&Path> {
        match &self.path {
            MapPath::File(p) => Some(p),
            _ => None,
        }
    }

    /// The name inside `[anon:name]`, if any.
    pub fn anon_name(&self) -> Option<&str> {
        match &self.path {
            MapPath::Special(s) => s.strip_prefix("[anon:").and_then(|r| r.strip_suffix(']')),
            _ => None,
        }
    }

    /// Text shown to people: the path, `[heap]`, or `[anonymous]`.
    pub fn display_path(&self) -> String {
        match &self.path {
            MapPath::Anonymous => "[anonymous]".to_string(),
            MapPath::File(p) => {
                let mut s = p.to_string_lossy().into_owned();
                if self.deleted {
                    s.push_str(" (deleted)");
                }
                s
            }
            MapPath::Heap => "[heap]".to_string(),
            MapPath::Stack => "[stack]".to_string(),
            MapPath::Special(s) => s.clone(),
            MapPath::Shared(s) => {
                if self.deleted {
                    format!("{s} (deleted)")
                } else {
                    s.clone()
                }
            }
        }
    }
}

/// Parses the whole text of `/proc/PID/maps`.
///
/// At most `max` lines are parsed; extra lines make the call fail so a
/// pathological process cannot exhaust memory. Mappings that overlap or go
/// backwards are an error: the caller re-reads the file in that case.
pub fn parse_maps(text: &[u8], max: usize) -> Result<Vec<Mapping>, ProcError> {
    let mut out: Vec<Mapping> = Vec::new();
    for line in text.split(|b| *b == b'\n') {
        if line.is_empty() {
            continue;
        }
        if out.len() >= max {
            return Err(ProcError::Parse {
                what: "/proc/PID/maps",
                detail: format!("more than {max} mappings"),
            });
        }
        let m = parse_line(line)?;
        if let Some(prev) = out.last() {
            if m.start < prev.end {
                return Err(ProcError::Parse {
                    what: "/proc/PID/maps",
                    detail: "mappings overlap or are out of order".to_string(),
                });
            }
        }
        out.push(m);
    }
    Ok(out)
}

fn bad(line: &[u8]) -> ProcError {
    let shown: String = String::from_utf8_lossy(line).chars().take(80).collect();
    ProcError::Parse {
        what: "/proc/PID/maps",
        detail: format!("unexpected line: {shown}"),
    }
}

/// Splits off the next space-delimited field, returning it and the rest.
fn take_field(s: &[u8]) -> Option<(&[u8], &[u8])> {
    let s = skip_spaces(s);
    if s.is_empty() {
        return None;
    }
    let end = s.iter().position(|b| *b == b' ').unwrap_or(s.len());
    let (head, tail) = s.split_at(end);
    Some((head, tail))
}

fn skip_spaces(s: &[u8]) -> &[u8] {
    let n = s.iter().take_while(|b| **b == b' ').count();
    s.get(n..).unwrap_or(&[])
}

fn hex(s: &[u8]) -> Option<u64> {
    u64::from_str_radix(std::str::from_utf8(s).ok()?, 16).ok()
}

fn parse_line(line: &[u8]) -> Result<Mapping, ProcError> {
    let err = || bad(line);
    let (range, rest) = take_field(line).ok_or_else(err)?;
    let (perms, rest) = take_field(rest).ok_or_else(err)?;
    let (offset, rest) = take_field(rest).ok_or_else(err)?;
    let (_dev, rest) = take_field(rest).ok_or_else(err)?;
    let (inode, rest) = take_field(rest).ok_or_else(err)?;
    let dash = range.iter().position(|b| *b == b'-').ok_or_else(err)?;
    let start = range.get(..dash).and_then(hex).ok_or_else(err)?;
    let end = range
        .get(dash.saturating_add(1)..)
        .and_then(hex)
        .ok_or_else(err)?;
    if end < start {
        return Err(err());
    }
    let perms_text = std::str::from_utf8(perms).map_err(|_| err())?;
    let offset = hex(offset).ok_or_else(err)?;
    let inode: u64 = std::str::from_utf8(inode)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(err)?;
    let raw_path = skip_spaces(rest);
    let (path, deleted) = classify_path(raw_path);
    Ok(Mapping {
        start,
        end,
        perms: Perms::parse(perms_text),
        offset,
        inode,
        path,
        deleted,
    })
}

const DELETED: &[u8] = b" (deleted)";

fn classify_path(raw: &[u8]) -> (MapPath, bool) {
    if raw.is_empty() {
        return (MapPath::Anonymous, false);
    }
    if raw.first() == Some(&b'[') {
        let text = String::from_utf8_lossy(raw).into_owned();
        let path = if text == "[heap]" {
            MapPath::Heap
        } else if text == "[stack]" || text.starts_with("[stack:") {
            MapPath::Stack
        } else {
            MapPath::Special(text)
        };
        return (path, false);
    }
    let (body, deleted) = match raw.strip_suffix(DELETED) {
        Some(b) => (b, true),
        None => (raw, false),
    };
    let decoded = decode_octal_escapes(body);
    let as_string = String::from_utf8_lossy(&decoded).into_owned();
    if as_string == "/anon_hugepage" {
        return (MapPath::Anonymous, deleted);
    }
    if let Some(name) = as_string.strip_prefix("/memfd:") {
        return (MapPath::Shared(format!("memfd:{name}")), deleted);
    }
    let shared_prefixes = [
        "/dev/shm/",
        "/run/shm/",
        "/SYSV",
        "/dev/zero",
        "/dev/hugepages/",
    ];
    if shared_prefixes.iter().any(|p| as_string.starts_with(p)) {
        return (MapPath::Shared(as_string), deleted);
    }
    (
        MapPath::File(PathBuf::from(OsString::from_vec(decoded))),
        deleted,
    )
}

/// The kernel writes `\012` for a newline and `\134` for a backslash inside
/// paths. Everything else is verbatim.
fn decode_octal_escapes(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0usize;
    while let Some(&b) = s.get(i) {
        if b == b'\\' {
            let digits = s.get(i.saturating_add(1)..i.saturating_add(4));
            if let Some(d) = digits {
                if d.len() == 3 && d.iter().all(|c| (b'0'..=b'7').contains(c)) {
                    let v = d.iter().fold(0u32, |acc, c| {
                        acc.saturating_mul(8)
                            .saturating_add(u32::from(c.saturating_sub(b'0')))
                    });
                    if let Ok(byte) = u8::try_from(v) {
                        out.push(byte);
                        i = i.saturating_add(4);
                        continue;
                    }
                }
            }
        }
        out.push(b);
        i = i.saturating_add(1);
    }
    out
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
555555554000-555555556000 r--p 00000000 08:01 1310725                    /usr/bin/cat
555555556000-55555556b000 r-xp 00002000 08:01 1310725                    /usr/bin/cat
5555557f2000-555555813000 rw-p 00000000 00:00 0                          [heap]
7f0000000000-7f0000021000 rw-p 00000000 00:00 0 
7f1111111000-7f1111112000 rw-p 00000000 00:00 0                          [anon:glibc: malloc arena]
7f2222222000-7f2222223000 rw-s 00000000 00:01 4242                       /memfd:my buf (deleted)
7f3333333000-7f3333334000 r--p 00000000 08:01 99                         /tmp/with space/lib x.so (deleted)
7f4444444000-7f4444445000 r--p 00000000 08:01 98                         /tmp/new\\012line.so
7ffc12345000-7ffc12366000 rw-p 00000000 00:00 0                          [stack]
7ffc12388000-7ffc1238c000 r--p 00000000 00:00 0                          [vvar]
ffffffffff600000-ffffffffff601000 --xp 00000000 00:00 0                  [vsyscall]
";

    #[test]
    fn parses_realistic_lines() {
        let m = parse_maps(SAMPLE.as_bytes(), 100).unwrap();
        assert_eq!(m.len(), 11);
        assert_eq!(m[0].path, MapPath::File("/usr/bin/cat".into()));
        assert!(m[1].perms.exec && !m[1].perms.write);
        assert_eq!(m[2].path, MapPath::Heap);
        assert_eq!(m[3].path, MapPath::Anonymous);
        assert_eq!(m[4].anon_name(), Some("glibc: malloc arena"));
        assert!(m[4].is_anonymous_like());
        assert_eq!(m[5].path, MapPath::Shared("memfd:my buf".to_string()));
        assert!(m[5].deleted && m[5].perms.shared);
        assert_eq!(m[6].path, MapPath::File("/tmp/with space/lib x.so".into()));
        assert!(m[6].deleted);
        assert_eq!(m[7].path, MapPath::File("/tmp/new\nline.so".into()));
        assert_eq!(m[8].path, MapPath::Stack);
        assert_eq!(m[9].path, MapPath::Special("[vvar]".to_string()));
        assert_eq!(m[10].start, 0xffff_ffff_ff60_0000);
    }

    #[test]
    fn rejects_garbage_without_panicking() {
        for bad in [
            "",
            "nonsense",
            "zz-yy rwxp 0 0:0 0",
            "10-5 rwxp 0 00:00 0",
            "10-20 rwxp",
        ] {
            let r = parse_maps(bad.as_bytes(), 10);
            if !bad.is_empty() {
                assert!(r.is_err(), "{bad}");
            } else {
                assert!(r.unwrap().is_empty());
            }
        }
    }

    #[test]
    fn rejects_overlap_and_too_many() {
        let two = "1000-3000 rw-p 0 00:00 0\n2000-4000 rw-p 0 00:00 0\n";
        assert!(parse_maps(two.as_bytes(), 10).is_err());
        let ok = "1000-2000 rw-p 0 00:00 0\n2000-4000 rw-p 0 00:00 0\n";
        assert!(parse_maps(ok.as_bytes(), 1).is_err());
        assert_eq!(parse_maps(ok.as_bytes(), 2).unwrap().len(), 2);
    }

    #[test]
    fn perms_round_trip() {
        for s in ["rwxp", "r--p", "---p", "rw-s", "r-xp"] {
            assert_eq!(Perms::parse(s).to_string(), s);
        }
    }

    #[test]
    fn non_utf8_path_survives() {
        let mut line = b"1000-2000 r--p 0 00:00 5 /tmp/".to_vec();
        line.extend_from_slice(&[0xff, 0xfe]);
        let m = parse_maps(&line, 10).unwrap();
        assert!(matches!(m[0].path, MapPath::File(_)));
    }
}
