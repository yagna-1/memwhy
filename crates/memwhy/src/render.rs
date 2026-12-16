//! Text report. The first line is the answer in one sentence, then the
//! breakdown with bars, then what the allocators hold. It is plain text that
//! reads well at 80 columns, in a pipe, and without colour.

use memwhy_core::model::{AllocatorReport, Bucket, BucketKind, Confidence, DecoderOutcome, Report};
use memwhy_core::summary::{format_bytes, headline, percent};

use crate::cli::Cli;

const LABEL_WIDTH: usize = 32;
const SIZE_WIDTH: usize = 10;
const PCT_WIDTH: usize = 6;

/// How to draw the report.
#[derive(Debug, Clone)]
pub struct Style {
    pub color: bool,
    pub unicode: bool,
    pub width: usize,
    pub verbose: bool,
    pub top: usize,
    /// List largest mappings and size classes.
    pub lists: bool,
}

impl Style {
    /// Reads the terminal and environment. `is_tty` tells whether stdout is a terminal.
    pub fn detect(cli: &Cli, is_tty: bool) -> Style {
        let env = |k: &str| std::env::var(k).ok();
        let no_color_env = env("NO_COLOR").is_some_and(|v| !v.is_empty());
        let dumb = env("TERM").is_some_and(|t| t == "dumb");
        let width = env("COLUMNS")
            .and_then(|c| c.trim().parse::<usize>().ok())
            .map_or(80, |w| w.clamp(60, 140));
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .find_map(|k| env(k).filter(|v| !v.is_empty()))
            .unwrap_or_default()
            .to_ascii_lowercase();
        Style {
            color: is_tty && !cli.no_color && !no_color_env && !dumb,
            unicode: locale.contains("utf-8") || locale.contains("utf8"),
            width,
            verbose: cli.verbose,
            top: cli.top,
            lists: cli.verbose || cli.top != 5,
        }
    }

    /// A plain style for tests: no colour, ASCII, 80 columns.
    #[cfg(test)]
    pub fn plain() -> Style {
        Style {
            color: false,
            unicode: false,
            width: 80,
            verbose: false,
            top: 5,
            lists: false,
        }
    }
}

struct Paint<'a>(&'a Style);

impl Paint<'_> {
    fn wrap(&self, code: &str, s: &str) -> String {
        if self.0.color {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    fn bold(&self, s: &str) -> String {
        self.wrap("1", s)
    }
    fn dim(&self, s: &str) -> String {
        self.wrap("2", s)
    }
    fn yellow(&self, s: &str) -> String {
        self.wrap("33", s)
    }
    fn kind(&self, k: BucketKind, s: &str) -> String {
        let code = match k {
            BucketKind::Live | BucketKind::RuntimeLive => "32",
            BucketKind::CachedFree
            | BucketKind::Fragmented
            | BucketKind::UnusedTop
            | BucketKind::RuntimeFree => "33",
            BucketKind::AllocatorOverhead => "35",
            BucketKind::Code | BucketKind::FileMapped => "36",
            BucketKind::Shared | BucketKind::Stack | BucketKind::Kernel => "34",
            BucketKind::Anonymous => "37",
            BucketKind::Unknown => "31",
        };
        self.wrap(code, s)
    }
}

/// Word-wraps `text` to `width`, indenting continuation lines.
fn wrap_text(text: &str, width: usize, indent: &str, first_indent: &str) -> String {
    let mut out = String::new();
    let mut line = String::from(first_indent);
    let mut line_has_word = false;
    for word in text.split_whitespace() {
        let need = if line_has_word { 1 } else { 0 } + word.chars().count();
        if line_has_word && line.chars().count() + need > width {
            out.push_str(&line);
            out.push('\n');
            line = String::from(indent);
            line_has_word = false;
        }
        if line_has_word {
            line.push(' ');
        }
        line.push_str(word);
        line_has_word = true;
    }
    out.push_str(&line);
    out
}

fn bar(style: &Style, fraction: f64, width: usize) -> String {
    let (full, empty) = if style.unicode {
        ('\u{2588}', '\u{2591}')
    } else {
        ('#', '.')
    };
    let filled = ((fraction.clamp(0.0, 1.0) * width as f64).round() as usize).min(width);
    // A bucket that exists always shows at least one cell.
    let filled = if fraction > 0.0 { filled.max(1) } else { 0 };
    let mut s = String::new();
    s.extend(std::iter::repeat_n(full, filled));
    s.extend(std::iter::repeat_n(empty, width.saturating_sub(filled)));
    s
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn confidence_mark(c: &Confidence) -> &'static str {
    match c {
        Confidence::Exact => " ",
        Confidence::Estimated(_) => "~",
        Confidence::Unknown => "?",
    }
}

/// Renders the whole report.
pub fn render(r: &Report, style: &Style) -> String {
    let p = Paint(style);
    let mut out = String::new();
    out.push_str(&p.bold(&wrap_text(&headline(r), style.width, "", "")));
    out.push_str("\n\n");

    let swap = if r.swap_bytes > 0 {
        format!("   swapped out: {}", format_bytes(r.swap_bytes))
    } else {
        String::new()
    };
    out.push_str(&format!(
        "{}{}\n",
        p.bold(&format!("Resident memory: {}", format_bytes(r.rss_bytes))),
        p.dim(&swap)
    ));
    let bar_width = style
        .width
        .saturating_sub(2 + LABEL_WIDTH + 1 + SIZE_WIDTH + 1 + PCT_WIDTH + 2)
        .clamp(4, 40);
    let mut any_mark = false;
    for b in &r.buckets {
        out.push_str(&bucket_row(&p, style, b, r.rss_bytes, bar_width));
        any_mark |= !matches!(b.confidence, Confidence::Exact);
        if style.verbose {
            for o in b.owners.iter().take(style.top) {
                let name: String = o
                    .owner
                    .chars()
                    .take(style.width.saturating_sub(24))
                    .collect();
                out.push_str(&p.dim(&format!(
                    "      {:<w$} {:>10}\n",
                    name,
                    format_bytes(o.bytes),
                    w = style.width.saturating_sub(24)
                )));
            }
        }
    }
    if any_mark {
        out.push_str(&p.dim(&wrap_text(
            "~ estimated, ? not explained; everything else is counted exactly",
            style.width,
            "  ",
            "  ",
        )));
        out.push('\n');
    }

    for a in &r.allocators {
        out.push('\n');
        out.push_str(&allocator_section(&p, style, a));
    }

    if style.lists {
        out.push_str(&lists(&p, style, r));
    }
    if style.verbose {
        out.push_str(&how_measured(&p, r));
    }
    out.push_str(&footer(&p, style, r));
    out
}

fn bucket_row(p: &Paint, style: &Style, b: &Bucket, total: u64, bar_width: usize) -> String {
    let label = b.kind.label();
    let size = format!(
        "{}{}",
        confidence_mark(&b.confidence).trim_end(),
        format_bytes(b.bytes)
    );
    let pct = format!("{:.1}%", percent(b.bytes, total));
    let frac = if total == 0 {
        0.0
    } else {
        b.bytes as f64 / total as f64
    };
    let cells = bar(style, frac, bar_width);
    let mut line = format!(
        "  {:<lw$} {:>sw$} {:>pw$}  {}",
        label,
        size,
        pct,
        p.kind(b.kind, &cells),
        lw = LABEL_WIDTH,
        sw = SIZE_WIDTH,
        pw = PCT_WIDTH
    );
    if b.swap_bytes > 0 {
        line.push_str(&p.dim(&format!(" (+{} swapped)", format_bytes(b.swap_bytes))));
    }
    line.push('\n');
    line
}

fn count_label(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", thousands(n), if n == 1 { one } else { many })
}

fn allocator_section(p: &Paint, style: &Style, a: &AllocatorReport) -> String {
    let mut out = String::new();
    let version = a
        .version
        .as_deref()
        .map(|v| format!(" {v}"))
        .unwrap_or_default();
    let state = if a.active { "" } else { ", idle" };
    out.push_str(&p.bold(&format!(
        "{}{} allocator ({}{})\n",
        a.name,
        version,
        a.confidence.level(),
        state
    )));
    let s = &a.stats;
    let row = |label: &str, bytes: u64, blocks: u64, unit: &str| {
        format!(
            "  {:<24} {:>10}  {}\n",
            label,
            format_bytes(bytes),
            p.dim(&count_label(blocks, unit, &format!("{unit}s")))
        )
    };
    out.push_str(&row("Blocks in use", s.live_bytes, s.live_blocks, "block"));
    out.push_str(&row(
        "Freed, in caches",
        s.cached_bytes,
        s.cached_blocks,
        "block",
    ));
    out.push_str(&row(
        "Freed, between blocks",
        s.free_bytes,
        s.free_blocks,
        "block",
    ));
    out.push_str(&format!(
        "  {:<24} {:>10}\n",
        "Unused end of heaps",
        format_bytes(s.unused_top_bytes)
    ));
    if !s.arenas.is_empty() {
        let heaps: u32 = s.arenas.iter().map(|x| x.heaps).sum();
        out.push_str(&p.dim(&format!(
            "  {} across {}\n",
            count_label(s.arenas.len() as u64, "arena", "arenas"),
            count_label(u64::from(heaps), "heap", "heaps")
        )));
    }
    out.push_str(&p.dim(&wrap_text(
        "Sizes above count everything the allocator manages, resident or not.",
        style.width,
        "  ",
        "  ",
    )));
    out.push('\n');
    if a.reclaimable_bytes > 0 {
        let how = if a.name == "glibc" {
            " (malloc_trim(0))"
        } else {
            ""
        };
        out.push_str(&wrap_text(
            &format!(
                "If the program handed back its unused memory now{how}, about {} of resident memory would be released.",
                format_bytes(a.reclaimable_bytes)
            ),
            style.width,
            "  ",
            "  ",
        ));
        out.push('\n');
    }
    for n in &a.notes {
        out.push_str(&p.dim(&wrap_text(n, style.width, "  ", "  ")));
        out.push('\n');
    }
    if let Confidence::Estimated(reason) = &a.confidence {
        out.push_str(&p.yellow(&wrap_text(
            &format!("Estimated: {reason}."),
            style.width,
            "  ",
            "  ",
        )));
        out.push('\n');
    }
    out
}

fn lists(p: &Paint, style: &Style, r: &Report) -> String {
    let mut out = String::new();
    if let Some(a) = r
        .allocators
        .iter()
        .find(|a| !a.stats.size_classes.is_empty())
    {
        out.push('\n');
        out.push_str(&p.bold(&format!(
            "Biggest {} size classes ({})\n",
            style.top.min(a.stats.size_classes.len()),
            a.name
        )));
        out.push_str(&p.dim(&format!(
            "  {:>10} {:>12} {:>12} {:>12}\n",
            "up to", "in use", "in caches", "free"
        )));
        for c in a.stats.size_classes.iter().take(style.top) {
            out.push_str(&format!(
                "  {:>10} {:>12} {:>12} {:>12}\n",
                format_bytes(c.size),
                format_bytes(c.live_bytes),
                format_bytes(c.cached_bytes),
                format_bytes(c.free_bytes)
            ));
        }
    }
    if !r.mappings_top.is_empty() {
        out.push('\n');
        let n = style.top.min(r.mappings_top.len());
        out.push_str(&p.bold(&format!("Largest {n} mappings by resident memory\n")));
        let path_width = style.width.saturating_sub(2 + 4 + 1 + 10 + 1 + 6);
        for m in r.mappings_top.iter().take(style.top) {
            let path: String = if m.path.chars().count() > path_width {
                let keep = path_width.saturating_sub(3);
                let tail: String = m
                    .path
                    .chars()
                    .rev()
                    .take(keep)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                format!("...{tail}")
            } else {
                m.path.clone()
            };
            out.push_str(&format!(
                "  {} {:>10} {:<6} {}\n",
                m.perms,
                format_bytes(m.resident_bytes),
                "",
                path
            ));
        }
    }
    out
}

fn how_measured(p: &Paint, r: &Report) -> String {
    let mut out = String::new();
    out.push('\n');
    out.push_str(&p.bold("How this was measured\n"));
    let c = &r.coverage;
    out.push_str(&format!(
        "  Counted from the page table: {} resident; the kernel reports {}.\n",
        format_bytes(c.rss_bytes),
        c.kernel_rss_bytes
            .map_or("nothing comparable".to_string(), format_bytes)
    ));
    out.push_str(&format!(
        "  Explained: {:.1}% (owner unknown: {}, unexplained: {}).\n",
        c.explained_ratio * 100.0,
        format_bytes(c.anonymous_bytes),
        format_bytes(c.unknown_bytes)
    ));
    for d in &c.decoders {
        let state = match d.outcome {
            DecoderOutcome::Decoded => "used",
            DecoderOutcome::Absent => "not found",
            DecoderOutcome::Failed => "failed",
            DecoderOutcome::Skipped => "skipped",
        };
        out.push_str(&format!(
            "  Decoder {:<10} {:<10} {}\n",
            d.name, state, d.detail
        ));
    }
    out.push_str(&format!(
        "  Read {} from the process in {} reads; took {} ms.\n",
        format_bytes(c.bytes_read),
        thousands(c.read_calls),
        r.elapsed_ms
    ));
    if let Some(cg) = &r.container {
        let limit = cg
            .memory_limit_bytes
            .map_or("no limit".to_string(), format_bytes);
        out.push_str(&format!(
            "  Container: {} (memory limit {}).\n",
            cg.runtime.as_deref().unwrap_or("namespaced"),
            limit
        ));
    }
    out
}

fn footer(p: &Paint, style: &Style, r: &Report) -> String {
    let mut out = String::new();
    if !r.coverage.memory_readable {
        out.push('\n');
        out.push_str(&wrap_text(
            &format!(
                "Allocator detail needs permission to read the process's memory. Run: {}",
                crate::errors::retry_command()
            ),
            style.width,
            "  ",
            "",
        ));
        out.push('\n');
    }
    let others: Vec<&String> = r
        .warnings
        .iter()
        .filter(|w| {
            !(w.starts_with("process memory could not be opened") && !r.coverage.memory_readable)
        })
        .collect();
    if !others.is_empty() {
        out.push('\n');
        for w in others {
            out.push_str(&p.yellow(&wrap_text(
                &format!("Note: {w}."),
                style.width,
                "      ",
                "",
            )));
            out.push('\n');
        }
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
    use memwhy_core::model::*;

    fn sample() -> Report {
        let stats = DecoderStats {
            live_bytes: 120 << 20,
            live_blocks: 40_123,
            cached_bytes: 12 << 20,
            cached_blocks: 2_100,
            free_bytes: 480 << 20,
            free_blocks: 8_000,
            unused_top_bytes: 4 << 20,
            overhead_bytes: 1 << 20,
            arenas: vec![ArenaStats {
                address: 0x7f00,
                main: true,
                heaps: 2,
                ..ArenaStats::default()
            }],
            size_classes: vec![SizeClass {
                size: 1024,
                live_blocks: 9,
                live_bytes: 9 << 20,
                ..SizeClass::default()
            }],
            reclaimable_ranges: Vec::new(),
        };
        let total = 700u64 << 20;
        let b = |kind, bytes: u64, c: Confidence| Bucket {
            kind,
            bytes,
            swap_bytes: 0,
            confidence: c,
            owners: vec![OwnerShare {
                owner: "glibc".into(),
                bytes,
            }],
        };
        Report {
            schema_version: SCHEMA_VERSION,
            tool_version: "0.1.0".into(),
            taken_at: "2026-12-16T12:00:00Z".into(),
            process: ProcessInfo {
                pid: 4242,
                name: "worker".into(),
                cmdline: vec!["worker".into()],
                exe: Some("/usr/bin/worker".into()),
                build_id: None,
                arch: "x86_64".into(),
                state: "S".into(),
                threads: 8,
                uid: 1000,
                libc: Vec::new(),
            },
            rss_bytes: total,
            swap_bytes: 0,
            buckets: vec![
                b(BucketKind::Fragmented, 480 << 20, Confidence::Exact),
                b(BucketKind::Live, 120 << 20, Confidence::Exact),
                b(BucketKind::Code, 60 << 20, Confidence::Estimated("bss".into())),
                b(BucketKind::CachedFree, 40 << 20, Confidence::Exact),
            ],
            allocators: vec![AllocatorReport {
                name: "glibc".into(),
                version: Some("2.35".into()),
                evidence: "libc.so.6 is mapped".into(),
                active: true,
                confidence: Confidence::Exact,
                resident_bytes: 640 << 20,
                reclaimable_bytes: 380 << 20,
                stats,
                notes: vec!["1 arena, 2 heaps".into()],
            }],
            mappings_top: vec![MappingUsage {
                start: 0x1000,
                end: 0x2000,
                perms: "rw-p".into(),
                path: "[heap]".into(),
                resident_bytes: 500 << 20,
                swap_bytes: 0,
                dominant: BucketKind::Fragmented,
            }],
            container: None,
            findings: Vec::new(),
            advice: Vec::new(),
            coverage: Coverage {
                rss_bytes: total,
                explained_bytes: total,
                anonymous_bytes: 0,
                unknown_bytes: 0,
                explained_ratio: 1.0,
                kernel_rss_bytes: Some(total),
                memory_readable: true,
                decoders: vec![DecoderRun {
                    name: "glibc".into(),
                    outcome: DecoderOutcome::Decoded,
                    version: Some("2.35".into()),
                    detail: "libc.so.6 is mapped".into(),
                }],
                bytes_read: 1 << 20,
                read_calls: 12,
                unreadable_mappings: 0,
            },
            warnings: vec!["something odd happened and this warning is long enough that it has to wrap onto a second line when shown".into()],
            elapsed_ms: 31,
        }
    }

    #[test]
    fn starts_with_one_plain_sentence() {
        let text = render(&sample(), &Style::plain());
        let first_block: Vec<&str> = text.lines().take_while(|l| !l.is_empty()).collect();
        let sentence = first_block.join(" ");
        assert!(
            sentence.starts_with("worker (pid 4242) is using 700.0 MB"),
            "{sentence}"
        );
        assert!(sentence.ends_with('.'));
        assert_eq!(
            sentence.matches(". ").count(),
            0,
            "one sentence: {sentence}"
        );
    }

    #[test]
    fn fits_80_columns_and_has_no_escape_codes_or_unicode_when_plain() {
        let mut style = Style::plain();
        style.verbose = true;
        style.lists = true;
        let text = render(&sample(), &style);
        for line in text.lines() {
            assert!(
                line.chars().count() <= 80,
                "{} chars: {line:?}",
                line.chars().count()
            );
        }
        assert!(!text.contains('\x1b'));
        assert!(text.is_ascii(), "{text}");
    }

    #[test]
    fn colour_adds_escapes_and_unicode_bars_use_blocks() {
        let mut style = Style::plain();
        style.color = true;
        style.unicode = true;
        let text = render(&sample(), &style);
        assert!(text.contains("\x1b[1m"));
        assert!(text.contains('\u{2588}'));
        let plain = render(&sample(), &Style::plain());
        assert!(!plain.contains('\u{2588}'));
    }

    #[test]
    fn bars_are_proportional() {
        let style = Style::plain();
        assert_eq!(bar(&style, 0.5, 10), "#####.....");
        assert_eq!(bar(&style, 0.001, 10), "#.........");
        assert_eq!(bar(&style, 0.0, 10), "..........");
        assert_eq!(bar(&style, 1.0, 10), "##########");
    }

    #[test]
    fn rows_are_aligned() {
        let text = render(&sample(), &Style::plain());
        let rows: Vec<&str> = text
            .lines()
            .filter(|l| {
                l.contains('%') && l.starts_with("  ") && (l.contains('#') || l.contains(".."))
            })
            .collect();
        assert_eq!(rows.len(), 4, "{text}");
        let pct_end: Vec<usize> = rows.iter().map(|r| r.find('%').unwrap()).collect();
        assert!(pct_end.windows(2).all(|w| w[0] == w[1]), "{rows:?}");
    }

    #[test]
    fn warnings_and_estimates_are_shown() {
        let text = render(&sample(), &Style::plain());
        assert!(text.contains("Note: something odd"));
        assert!(text.contains("~ estimated"));
        assert!(text.contains("about 380.0 MB"), "{text}");
    }

    #[test]
    fn narrow_terminals_still_fit() {
        let mut style = Style::plain();
        style.width = 60;
        let text = render(&sample(), &style);
        for line in text.lines() {
            assert!(line.chars().count() <= 60, "{line:?}");
        }
    }

    #[test]
    fn thousands_separator() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(40123), "40,123");
        assert_eq!(thousands(1234567), "1,234,567");
    }
}
