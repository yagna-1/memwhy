//! Plain-English summaries: size formatting and the one-sentence answer.

use crate::model::{BucketKind, Report};

/// Formats bytes for people: `812 B`, `3.4 MB`, `1.25 GB`. Units are powers
/// of 1024, the same as `free -m` and `top`.
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < KB * KB {
        format!("{:.1} KB", b / KB)
    } else if b < KB * KB * KB {
        format!("{:.1} MB", b / (KB * KB))
    } else if b < KB * KB * KB * KB {
        format!("{:.2} GB", b / (KB * KB * KB))
    } else {
        format!("{:.2} TB", b / (KB * KB * KB * KB))
    }
}

/// `part` as a percentage of `whole` with one decimal, `0.0` when `whole` is 0.
pub fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        (part as f64) * 100.0 / (whole as f64)
    }
}

/// The one-sentence answer that opens every report.
pub fn headline(r: &Report) -> String {
    let who = format!("{} (pid {})", r.process.name, r.process.pid);
    if r.rss_bytes == 0 {
        return format!("{who} has no resident memory right now.");
    }
    let total = format_bytes(r.rss_bytes);
    let pct = |b: u64| format!("{:.0}%", percent(b, r.rss_bytes));
    let live = r.bytes_of(BucketKind::Live) + r.bytes_of(BucketKind::RuntimeLive);
    let held = r.bytes_of(BucketKind::CachedFree)
        + r.bytes_of(BucketKind::Fragmented)
        + r.bytes_of(BucketKind::UnusedTop)
        + r.bytes_of(BucketKind::RuntimeFree);
    let allocator = r
        .allocators
        .iter()
        .filter(|a| a.active)
        .map(|a| a.name.as_str())
        .next()
        .map(|n| format!("the {n} allocator"))
        .unwrap_or_else(|| "the allocator".to_string());

    if held >= live && held.saturating_mul(4) >= r.rss_bytes {
        let mut s = format!(
            "{who} is using {total}, and {} ({}) of that is memory the program already freed but {allocator} is still holding",
            format_bytes(held),
            pct(held)
        );
        if r.allocators.iter().any(|a| a.reclaimable_bytes > 0) {
            let back: u64 = r.allocators.iter().map(|a| a.reclaimable_bytes).sum();
            s.push_str(&format!(
                "; about {} could be handed back",
                format_bytes(back)
            ));
        }
        s.push('.');
        return s;
    }

    let biggest = r
        .buckets
        .iter()
        .max_by_key(|b| b.bytes)
        .map(|b| (b.kind, b.bytes));
    let Some((kind, bytes)) = biggest else {
        return format!("{who} is using {total}.");
    };
    let what = match kind {
        BucketKind::Live => "memory the program is actively holding",
        BucketKind::RuntimeLive => "objects alive in its language runtime",
        BucketKind::Code => "program files and libraries loaded from disk",
        BucketKind::FileMapped => "files mapped into memory",
        BucketKind::Shared => "shared memory",
        BucketKind::Stack => "thread stacks",
        BucketKind::Anonymous => "memory mapped directly, with no allocator memwhy can read",
        BucketKind::Unknown => "memory memwhy could not explain",
        BucketKind::Kernel => "kernel-provided pages",
        BucketKind::CachedFree | BucketKind::Fragmented | BucketKind::UnusedTop => {
            "memory the program freed but the allocator holds"
        }
        BucketKind::AllocatorOverhead => "allocator bookkeeping",
        BucketKind::RuntimeFree => "free memory inside its language runtime",
    };
    format!(
        "{who} is using {total}, mostly {what} ({} of it, {}).",
        format_bytes(bytes),
        pct(bytes)
    )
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

    #[test]
    fn sizes() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.00 GB");
        assert_eq!(percent(1, 4), 25.0);
        assert_eq!(percent(1, 0), 0.0);
    }
}
