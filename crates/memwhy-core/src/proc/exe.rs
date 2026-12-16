//! The executable and the libc it runs on: ELF facts, build ids, symbols and
//! the C library version.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use object::elf;
use object::read::elf::{ElfFile64, FileHeader, ProgramHeader};
use object::{Endianness, Object, ObjectSymbol};

use super::maps::{MapPath, Mapping};

/// Largest ELF file read into memory, in bytes. Bigger files (huge Go or
/// Rust binaries) are described without their symbols.
const MAX_ELF_BYTES: u64 = 192 << 20;

/// CPU architecture of an ELF file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    /// 64-bit x86.
    X86_64,
    /// 64-bit Arm.
    Aarch64,
    /// Anything else, including 32-bit.
    Other,
}

/// How the executable is linked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    /// Uses a dynamic loader.
    Dynamic,
    /// No dynamic loader: the C library is inside the executable.
    Static,
    /// Could not be determined.
    Unknown,
}

/// Which C library a process uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibcKind {
    /// GNU C library.
    Glibc,
    /// musl libc.
    Musl,
}

/// One ELF file mapped into the process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInfo {
    /// Path as the kernel reports it.
    pub path: PathBuf,
    /// `.note.gnu.build-id` as lower-case hex.
    pub build_id: Option<String>,
    /// Address to add to a symbol's virtual address to get its runtime address.
    pub bias: u64,
    /// First address of the first mapping of the file.
    pub map_start: u64,
    /// End of the last mapping of the file.
    pub map_end: u64,
    /// Defined symbols from `.symtab` and `.dynsym`, as `(name, virtual address)`.
    /// Empty when the file is stripped or too large to read.
    pub symbols: Vec<(String, u64)>,
}

impl ImageInfo {
    /// Runtime address of a defined symbol, if the file has it.
    pub fn symbol(&self, name: &str) -> Option<u64> {
        self.symbols
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, a)| a.wrapping_add(self.bias))
    }
}

/// A C library found in the process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibcInfo {
    /// Which library.
    pub kind: LibcKind,
    /// Version such as `2.35`, when it could be found.
    pub version: Option<String>,
    /// The library file; for a static executable this is the executable.
    pub image: ImageInfo,
    /// The library is linked into the executable itself.
    pub static_in_exe: bool,
}

/// Facts about the executable and its C libraries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExeInfo {
    /// Path of the executable, if it could be read.
    pub path: Option<PathBuf>,
    /// The executable file was deleted after it started.
    pub deleted: bool,
    /// CPU architecture.
    pub arch: Arch,
    /// Static or dynamic.
    pub link: LinkKind,
    /// Position-independent executable.
    pub is_pie: bool,
    /// Dynamic loader path from `PT_INTERP`.
    pub interpreter: Option<String>,
    /// Build id of the executable.
    pub build_id: Option<String>,
    /// The executable as an image with its symbols.
    pub image: Option<ImageInfo>,
    /// Every C library copy found. More than one is unusual but possible.
    pub libcs: Vec<LibcInfo>,
    /// Things that could not be learned, in plain words.
    pub notes: Vec<String>,
}

impl Default for ExeInfo {
    fn default() -> Self {
        ExeInfo::unknown()
    }
}

impl ExeInfo {
    /// An `ExeInfo` that knows nothing; used by tests and by processes whose
    /// executable cannot be read.
    pub fn unknown() -> ExeInfo {
        ExeInfo {
            path: None,
            deleted: false,
            arch: Arch::Other,
            link: LinkKind::Unknown,
            is_pie: false,
            interpreter: None,
            build_id: None,
            image: None,
            libcs: Vec::new(),
            notes: Vec::new(),
        }
    }

    /// Looks up a symbol in the executable first, then in each libc.
    pub fn symbol(&self, name: &str) -> Option<u64> {
        self.image
            .iter()
            .chain(self.libcs.iter().map(|l| &l.image))
            .find_map(|i| i.symbol(name))
    }

    /// Reads `/proc/PID/exe`, the C libraries found in `maps`, and their ELF data.
    /// Never fails: what cannot be read is left out and mentioned in `notes`.
    pub fn probe(pid: u32, maps: &[Mapping]) -> ExeInfo {
        let mut info = ExeInfo::unknown();
        let exe_link = fs::read_link(format!("/proc/{pid}/exe")).ok();
        if let Some(l) = &exe_link {
            let s = l.to_string_lossy();
            if let Some(stripped) = s.strip_suffix(" (deleted)") {
                info.path = Some(PathBuf::from(stripped));
                info.deleted = true;
            } else {
                info.path = Some(l.clone());
            }
        }
        let groups = image_groups(maps);
        let exe_group = info
            .path
            .as_ref()
            .and_then(|p| groups.iter().find(|g| &g.path == p));
        let exe_bytes = read_limited(Path::new(&format!("/proc/{pid}/exe")));
        match exe_bytes {
            Some(bytes) => {
                if let Some(facts) = parse_elf(&bytes, true) {
                    info.arch = facts.arch;
                    info.is_pie = facts.is_pie;
                    info.link = if facts.interpreter.is_some() {
                        LinkKind::Dynamic
                    } else {
                        LinkKind::Static
                    };
                    info.interpreter = facts.interpreter.clone();
                    info.build_id = facts.build_id.clone();
                    let (bias, start, end) = match exe_group {
                        Some(g) => (g.bias(facts.first_load_vaddr, facts.is_pie), g.start, g.end),
                        None => (0, 0, 0),
                    };
                    let image = ImageInfo {
                        path: info.path.clone().unwrap_or_default(),
                        build_id: facts.build_id,
                        bias,
                        map_start: start,
                        map_end: end,
                        symbols: facts.symbols,
                    };
                    if info.link == LinkKind::Static {
                        if let Some(version) = glibc_banner_version(&bytes) {
                            info.libcs.push(LibcInfo {
                                kind: LibcKind::Glibc,
                                version: Some(version),
                                image: image.clone(),
                                static_in_exe: true,
                            });
                        }
                    }
                    info.image = Some(image);
                } else {
                    info.notes
                        .push("the executable is not a readable ELF file".to_string());
                }
            }
            None => info.notes.push(
                "the executable could not be read (no permission, or it is too large)".to_string(),
            ),
        }
        for g in &groups {
            let Some(kind) = libc_kind_from_path(&g.path) else {
                continue;
            };
            let bytes = g.read_file(pid);
            let facts = bytes.as_deref().and_then(|b| parse_elf(b, true));
            let version = match kind {
                LibcKind::Glibc => bytes
                    .as_deref()
                    .and_then(glibc_banner_version)
                    .or_else(|| version_from_file_name(&g.path)),
                LibcKind::Musl => None,
            };
            let (build_id, symbols, first_vaddr, pie) = match facts {
                Some(f) => (f.build_id, f.symbols, f.first_load_vaddr, f.is_pie),
                None => (None, Vec::new(), 0, true),
            };
            info.libcs.push(LibcInfo {
                kind,
                version,
                image: ImageInfo {
                    path: g.path.clone(),
                    build_id,
                    bias: g.bias(first_vaddr, pie),
                    map_start: g.start,
                    map_end: g.end,
                    symbols,
                },
                static_in_exe: false,
            });
        }
        info
    }
}

fn libc_kind_from_path(path: &Path) -> Option<LibcKind> {
    let name = path.file_name()?.to_string_lossy();
    if name.starts_with("ld-musl") || name.starts_with("libc.musl") {
        return Some(LibcKind::Musl);
    }
    let glibc_name = name == "libc.so.6"
        || name == "libc.so"
        || (name.starts_with("libc-") && name.contains(".so"));
    if glibc_name {
        Some(LibcKind::Glibc)
    } else {
        None
    }
}

fn version_from_file_name(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy();
    let rest = name.strip_prefix("libc-")?;
    let v: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let v = v.trim_end_matches('.').to_string();
    if v.contains('.') {
        Some(v)
    } else {
        None
    }
}

/// All mappings of one ELF file, in address order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageGroup {
    /// File path.
    pub path: PathBuf,
    /// Inode.
    pub inode: u64,
    /// The file was deleted after mapping.
    pub deleted: bool,
    /// First address of the mapping at file offset 0.
    pub start: u64,
    /// End of the last mapping.
    pub end: u64,
    /// Mapped address of the first mapping with file offset 0 and its
    /// permissions, used for the load bias.
    pub first_start: u64,
    /// One mapping of the file, to read it through `map_files`.
    pub first_range: (u64, u64),
}

impl ImageGroup {
    /// Load bias: runtime address minus virtual address.
    fn bias(&self, first_load_vaddr: u64, pie: bool) -> u64 {
        if !pie {
            return 0;
        }
        self.first_start.wrapping_sub(first_load_vaddr & !0xfff)
    }

    fn read_file(&self, pid: u32) -> Option<Vec<u8>> {
        let (s, e) = self.first_range;
        let candidates = [
            PathBuf::from(format!("/proc/{pid}/map_files/{s:x}-{e:x}")),
            PathBuf::from(format!("/proc/{pid}/root"))
                .join(self.path.strip_prefix("/").unwrap_or(&self.path)),
            self.path.clone(),
        ];
        candidates.iter().find_map(|p| read_limited(p))
    }
}

/// Groups file-backed mappings into images: all mappings of one copy of one
/// file. A file mapped twice (for example a second libc loaded into another
/// namespace) gives two groups.
pub fn image_groups(maps: &[Mapping]) -> Vec<ImageGroup> {
    let mut groups: Vec<ImageGroup> = Vec::new();
    let mut open: HashMap<(PathBuf, u64), usize> = HashMap::new();
    for m in maps {
        let MapPath::File(path) = &m.path else {
            continue;
        };
        let key = (path.clone(), m.inode);
        let reuse = open.get(&key).copied().filter(|i| {
            groups
                .get(*i)
                .is_some_and(|g| !(m.offset == 0 && g.first_start != 0))
        });
        match reuse {
            Some(i) => {
                if let Some(g) = groups.get_mut(i) {
                    g.end = g.end.max(m.end);
                }
            }
            None => {
                open.insert(key, groups.len());
                groups.push(ImageGroup {
                    path: path.clone(),
                    inode: m.inode,
                    deleted: m.deleted,
                    start: m.start,
                    end: m.end,
                    first_start: if m.offset == 0 { m.start } else { 0 },
                    first_range: (m.start, m.end),
                });
            }
        }
    }
    groups
}

fn read_limited(path: &Path) -> Option<Vec<u8>> {
    let file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if !(64..=MAX_ELF_BYTES).contains(&len) {
        return None;
    }
    let mut buf = Vec::with_capacity(usize::try_from(len).ok()?);
    file.take(MAX_ELF_BYTES).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// What memwhy needs from an ELF file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElfFacts {
    /// Architecture.
    pub arch: Arch,
    /// `ET_DYN`: position independent.
    pub is_pie: bool,
    /// `PT_INTERP` text.
    pub interpreter: Option<String>,
    /// Build id as hex.
    pub build_id: Option<String>,
    /// Virtual address of the first `PT_LOAD` segment.
    pub first_load_vaddr: u64,
    /// Defined symbols; empty when `keep_symbols` was false or none exist.
    pub symbols: Vec<(String, u64)>,
}

/// Parses an ELF64 little-endian file. Returns `None` for anything else.
pub fn parse_elf(bytes: &[u8], keep_symbols: bool) -> Option<ElfFacts> {
    let file = ElfFile64::<Endianness>::parse(bytes).ok()?;
    let endian = file.endian();
    let header = file.elf_header();
    let arch = match header.e_machine(endian) {
        elf::EM_X86_64 => Arch::X86_64,
        elf::EM_AARCH64 => Arch::Aarch64,
        _ => Arch::Other,
    };
    let is_pie = header.e_type(endian) == elf::ET_DYN;
    let mut interpreter = None;
    let mut first_load_vaddr = None;
    for ph in file.elf_program_headers() {
        match ph.p_type(endian) {
            elf::PT_INTERP => {
                if let Ok(Some(i)) = ph.interpreter(endian, bytes) {
                    interpreter = Some(String::from_utf8_lossy(i).into_owned());
                }
            }
            elf::PT_LOAD if first_load_vaddr.is_none() => {
                first_load_vaddr = Some(ph.p_vaddr(endian));
            }
            _ => {}
        }
    }
    let build_id = file.build_id().ok().flatten().map(hex_lower);
    let mut symbols = Vec::new();
    if keep_symbols {
        for sym in file.symbols().chain(file.dynamic_symbols()) {
            if !sym.is_definition() || sym.address() == 0 {
                continue;
            }
            if let Ok(name) = sym.name() {
                if !name.is_empty() && symbols.len() < 400_000 {
                    symbols.push((name.to_string(), sym.address()));
                }
            }
        }
    }
    Some(ElfFacts {
        arch,
        is_pie,
        interpreter,
        build_id,
        first_load_vaddr: first_load_vaddr.unwrap_or(0),
        symbols,
    })
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Finds `release version N.M` in the banner string every glibc carries
/// ("GNU C Library ... stable release version 2.35."). Works on stripped files.
pub fn glibc_banner_version(bytes: &[u8]) -> Option<String> {
    let needle = b"GNU C Library";
    let at = find(bytes, needle)?;
    let window = bytes.get(at..at.saturating_add(400).min(bytes.len()))?;
    let key = b"release version ";
    let k = find(window, key)?;
    let tail = window.get(k.saturating_add(key.len())..)?;
    let v: String = tail
        .iter()
        .take_while(|c| c.is_ascii_digit() || **c == b'.')
        .map(|c| char::from(*c))
        .collect();
    let v = v.trim_end_matches('.').to_string();
    if v.contains('.') {
        Some(v)
    } else {
        None
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let first = *needle.first()?;
    let mut from = 0usize;
    while let Some(rel) = hay.get(from..)?.iter().position(|b| *b == first) {
        let at = from.saturating_add(rel);
        if hay.get(at..at.saturating_add(needle.len())) == Some(needle) {
            return Some(at);
        }
        from = at.saturating_add(1);
    }
    None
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
    use crate::proc::maps::{Mapping, Perms};

    #[test]
    fn banner_version_is_found() {
        let mut blob = vec![0u8; 100];
        blob.extend_from_slice(
            b"GNU C Library (Ubuntu GLIBC 2.35-0ubuntu3.8) stable release version 2.35.\nCopyright",
        );
        assert_eq!(glibc_banner_version(&blob).as_deref(), Some("2.35"));
        assert_eq!(glibc_banner_version(b"nothing here"), None);
        assert_eq!(
            glibc_banner_version(b"GNU C Library release version x"),
            None
        );
    }

    #[test]
    fn version_from_names() {
        assert_eq!(
            version_from_file_name(Path::new("/lib/libc-2.31.so")).as_deref(),
            Some("2.31")
        );
        assert_eq!(version_from_file_name(Path::new("/lib/libc.so.6")), None);
        assert_eq!(
            libc_kind_from_path(Path::new("/lib/libc.so.6")),
            Some(LibcKind::Glibc)
        );
        assert_eq!(
            libc_kind_from_path(Path::new("/lib/ld-musl-x86_64.so.1")),
            Some(LibcKind::Musl)
        );
        assert_eq!(libc_kind_from_path(Path::new("/lib/libcrypto.so.3")), None);
    }

    fn file_map(start: u64, end: u64, off: u64, path: &str) -> Mapping {
        let mut m = Mapping::new(start, end, Perms::parse("r--p"), MapPath::File(path.into()));
        m.offset = off;
        m.inode = 7;
        m
    }

    #[test]
    fn two_copies_of_one_file_are_two_groups() {
        let maps = vec![
            file_map(0x1000, 0x2000, 0, "/lib/libc.so.6"),
            file_map(0x2000, 0x4000, 0x1000, "/lib/libc.so.6"),
            file_map(0x10000, 0x11000, 0, "/lib/libc.so.6"),
            file_map(0x11000, 0x13000, 0x1000, "/lib/libc.so.6"),
        ];
        let g = image_groups(&maps);
        assert_eq!(g.len(), 2);
        assert_eq!((g[0].start, g[0].end), (0x1000, 0x4000));
        assert_eq!((g[1].start, g[1].end), (0x10000, 0x13000));
    }

    #[test]
    fn reads_own_executable() {
        let bytes = fs::read("/proc/self/exe").unwrap();
        let f = parse_elf(&bytes, true).unwrap();
        assert_eq!(
            f.arch,
            if cfg!(target_arch = "x86_64") {
                Arch::X86_64
            } else {
                Arch::Aarch64
            }
        );
        assert!(f.interpreter.is_some());
        assert!(parse_elf(b"not an elf", true).is_none());
        assert!(parse_elf(&bytes[..40], true).is_none());
    }
}
