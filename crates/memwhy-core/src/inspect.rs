//! The entry point: read a process, run the decoders, account for every
//! resident page and assemble the [`Report`].

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::account::{account, normalize_claims, AccountInput, Accounting};
use crate::container::{self, ContainerInfo};
use crate::decoder::{Claim, Decoded, Detection, Registry, Target};
use crate::error::{AccountError, InspectError, ProcError};
use crate::limits::Limits;
use crate::model::{
    AllocatorReport, Bucket, BucketKind, Confidence, Coverage, DecoderOutcome, DecoderRun,
    LibcReport, MappingUsage, OwnerShare, ProcessInfo, Report, SCHEMA_VERSION,
};
use crate::proc::{
    Arch, BudgetedMemory, ExeInfo, LibcKind, LiveProcess, Mapping, Memory, PageMap, Rollup, Status,
};

/// Resident bytes below which an allocator that is present counts as idle.
const IDLE_BYTES: u64 = 1 << 20;

/// Options for [`inspect`].
#[derive(Debug, Clone)]
pub struct InspectOptions {
    /// Safety limits.
    pub limits: Limits,
    /// How many of the largest mappings go into the report.
    pub top_mappings: usize,
    /// Owners listed per bucket before the rest is folded into "other".
    pub top_owners: usize,
}

impl Default for InspectOptions {
    fn default() -> Self {
        InspectOptions {
            limits: Limits::default(),
            top_mappings: 10,
            top_owners: 8,
        }
    }
}

/// Everything `analyze` needs; built from a live process or from fakes.
pub struct AnalysisInput<'a> {
    /// Process id.
    pub pid: u32,
    /// Parsed `/proc/PID/status`.
    pub status: &'a Status,
    /// Command line arguments.
    pub cmdline: &'a [String],
    /// Mappings sorted by address.
    pub maps: &'a [Mapping],
    /// Executable and libc facts.
    pub exe: &'a ExeInfo,
    /// Kernel's own totals, for comparison.
    pub rollup: Option<&'a Rollup>,
    /// Process memory, when it could be opened.
    pub mem: Option<&'a dyn Memory>,
    /// Why memory could not be opened, in plain words.
    pub mem_problem: Option<String>,
    /// The page table.
    pub pagemap: &'a dyn PageMap,
    /// Container facts.
    pub container: Option<ContainerInfo>,
}

/// Explains the memory of `pid` using the built-in decoders.
pub fn inspect(pid: u32, opts: &InspectOptions) -> Result<Report, InspectError> {
    inspect_with(pid, opts, &Registry::builtin())
}

/// Like [`inspect`] with a caller-supplied set of decoders.
pub fn inspect_with(
    pid: u32,
    opts: &InspectOptions,
    registry: &Registry,
) -> Result<Report, InspectError> {
    let started = Instant::now();
    let mut opts = opts.clone();
    opts.limits = opts.limits.started_now();
    let proc = LiveProcess::open(pid, &opts.limits)?;
    let container = container::detect(pid, &proc.status.ns_pid);
    let (mem, problem): (Option<&dyn Memory>, Option<String>) = match &proc.mem {
        Ok(m) => (Some(m as &dyn Memory), None),
        Err(e) => (None, Some(e.to_string())),
    };
    let input = AnalysisInput {
        pid,
        status: &proc.status,
        cmdline: &proc.cmdline,
        maps: &proc.maps,
        exe: &proc.exe,
        rollup: proc.rollup.as_ref(),
        mem,
        mem_problem: problem,
        pagemap: &proc.pagemap,
        container,
    };
    let mut report = analyze(&input, registry, &opts)?;
    report.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(report)
}

/// Runs decoders and accounting on already-collected inputs.
pub fn analyze(
    input: &AnalysisInput,
    registry: &Registry,
    opts: &InspectOptions,
) -> Result<Report, AccountError> {
    let started = Instant::now();
    let limits = if opts.limits.deadline.is_some() {
        opts.limits.clone()
    } else {
        opts.limits.started_now()
    };
    let mut warnings: Vec<String> = Vec::new();
    let mut runs: Vec<DecoderRun> = Vec::new();
    let mut sets: Vec<Vec<Claim>> = Vec::new();
    let mut decoded: Vec<(&'static str, Option<String>, String, Decoded)> = Vec::new();
    let budget = input
        .mem
        .map(|m| BudgetedMemory::new(m, limits.max_read_bytes));

    for d in registry.in_priority_order() {
        let name = d.name();
        let Some(mem) = budget.as_ref() else {
            runs.push(DecoderRun {
                name: name.to_string(),
                outcome: DecoderOutcome::Skipped,
                version: None,
                detail: "process memory could not be opened".to_string(),
            });
            continue;
        };
        if limits.expired() {
            runs.push(DecoderRun {
                name: name.to_string(),
                outcome: DecoderOutcome::Skipped,
                version: None,
                detail: "time budget used up".to_string(),
            });
            warnings.push(format!(
                "the {name} decoder was skipped: the time budget ran out"
            ));
            continue;
        }
        let target = Target {
            pid: input.pid,
            maps: input.maps,
            mem,
            exe: input.exe,
            limits: &limits,
        };
        let detection = catch_unwind(AssertUnwindSafe(|| d.detect(&target)));
        let (version, evidence) = match detection {
            Ok(Detection::Absent) => {
                runs.push(DecoderRun {
                    name: name.to_string(),
                    outcome: DecoderOutcome::Absent,
                    version: None,
                    detail: "not found in this process".to_string(),
                });
                continue;
            }
            Ok(Detection::Present { version, evidence }) => (version, evidence),
            Err(_) => {
                warnings.push(format!("the {name} decoder crashed while looking for its allocator; this is a bug in memwhy"));
                runs.push(DecoderRun {
                    name: name.to_string(),
                    outcome: DecoderOutcome::Failed,
                    version: None,
                    detail: "internal error".to_string(),
                });
                continue;
            }
        };
        match catch_unwind(AssertUnwindSafe(|| d.decode(&target))) {
            Ok(Ok(mut dec)) => {
                if dec.claims.len() > limits.max_claims {
                    warnings.push(format!(
                        "the {name} decoder returned {} claims; only the first {} were used",
                        dec.claims.len(),
                        limits.max_claims
                    ));
                    dec.claims.truncate(limits.max_claims);
                }
                let (claims, repaired) = normalize_claims(std::mem::take(&mut dec.claims));
                if repaired > 0 {
                    warnings.push(format!(
                        "the {name} decoder claimed overlapping ranges {repaired} times; the earlier claim was kept"
                    ));
                }
                sets.push(claims);
                runs.push(DecoderRun {
                    name: name.to_string(),
                    outcome: DecoderOutcome::Decoded,
                    version: version.clone(),
                    detail: evidence.clone(),
                });
                decoded.push((name, version, evidence, dec));
            }
            Ok(Err(e)) => {
                warnings.push(format!("the {name} decoder could not finish: {e}"));
                runs.push(DecoderRun {
                    name: name.to_string(),
                    outcome: DecoderOutcome::Failed,
                    version,
                    detail: e.to_string(),
                });
            }
            Err(_) => {
                warnings.push(format!(
                    "the {name} decoder crashed; this is a bug in memwhy"
                ));
                runs.push(DecoderRun {
                    name: name.to_string(),
                    outcome: DecoderOutcome::Failed,
                    version,
                    detail: "internal error".to_string(),
                });
            }
        }
    }

    if let Some(problem) = &input.mem_problem {
        warnings.push(format!(
            "process memory could not be opened ({problem}); memory is shown by mapping type only, without allocator detail"
        ));
    }

    let acc = account(&AccountInput {
        mappings: input.maps,
        pagemap: input.pagemap,
        claim_sets: &sets,
        exe_path: input.exe.path.as_deref(),
        limits: &limits,
    })?;
    if acc.unreadable_mappings > 0 {
        warnings.push(format!(
            "the page table of {} mappings could not be read; they are counted as not resident",
            acc.unreadable_mappings
        ));
    }
    if acc.oversized_mappings > 0 {
        warnings.push(format!(
            "{} mappings are too large to split between claims; they are shown under their default bucket",
            acc.oversized_mappings
        ));
    }

    let mut allocators = Vec::new();
    for (i, (name, version, evidence, dec)) in decoded.into_iter().enumerate() {
        let resident = acc.set_resident.get(i).copied().unwrap_or(0);
        let reclaimable = acc.resident_in(input.maps, &dec.stats.reclaimable_ranges);
        allocators.push(AllocatorReport {
            name: name.to_string(),
            version,
            evidence,
            active: resident >= IDLE_BYTES,
            confidence: dec.confidence,
            resident_bytes: resident,
            reclaimable_bytes: reclaimable,
            stats: dec.stats,
            notes: dec.notes,
        });
    }

    let buckets = build_buckets(&acc, &allocators, &sets, opts.top_owners);
    let explained = acc
        .rss_bytes
        .saturating_sub(acc.bucket(BucketKind::Anonymous).bytes)
        .saturating_sub(acc.bucket(BucketKind::Unknown).bytes);
    let coverage = Coverage {
        rss_bytes: acc.rss_bytes,
        explained_bytes: explained,
        anonymous_bytes: acc.bucket(BucketKind::Anonymous).bytes,
        unknown_bytes: acc.bucket(BucketKind::Unknown).bytes,
        explained_ratio: if acc.rss_bytes == 0 {
            1.0
        } else {
            explained as f64 / acc.rss_bytes as f64
        },
        kernel_rss_bytes: input.rollup.map(|r| r.rss).or(input.status.vm_rss),
        memory_readable: input.mem.is_some(),
        decoders: runs,
        bytes_read: budget.as_ref().map_or(0, BudgetedMemory::bytes_read),
        read_calls: budget.as_ref().map_or(0, BudgetedMemory::calls),
        unreadable_mappings: acc.unreadable_mappings,
    };

    Ok(Report {
        schema_version: SCHEMA_VERSION,
        tool_version: env!("CARGO_PKG_VERSION").to_string(),
        taken_at: rfc3339_utc(SystemTime::now()),
        process: process_info(input),
        rss_bytes: acc.rss_bytes,
        swap_bytes: acc.swap_bytes,
        buckets,
        allocators,
        mappings_top: top_mappings(input.maps, &acc, opts.top_mappings),
        container: input.container.clone(),
        findings: Vec::new(),
        advice: Vec::new(),
        coverage,
        warnings,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

fn build_buckets(
    acc: &Accounting,
    allocators: &[AllocatorReport],
    sets: &[Vec<Claim>],
    top_owners: usize,
) -> Vec<Bucket> {
    let mut out = Vec::new();
    for kind in BucketKind::ALL {
        let totals = acc.bucket(kind);
        if totals.bytes == 0 && totals.swap_bytes == 0 {
            continue;
        }
        let mut confidence = Confidence::Exact;
        if acc.estimated.get(kind.index()).copied().unwrap_or(false) {
            confidence = confidence.weakest(Confidence::Estimated(
                "some pages are classified by the shape of the address space (guard pages, bss)"
                    .to_string(),
            ));
        }
        for (alloc, claims) in allocators.iter().zip(sets) {
            if claims.iter().any(|c| c.kind == kind) {
                confidence = confidence.weakest(alloc.confidence.clone());
            }
        }
        if kind == BucketKind::Unknown {
            confidence = Confidence::Unknown;
        }
        let mut owners: Vec<OwnerShare> = acc
            .owners
            .iter()
            .filter(|((k, _), b)| *k == kind && **b > 0)
            .map(|((_, o), b)| OwnerShare {
                owner: o.clone(),
                bytes: *b,
            })
            .collect();
        owners.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.owner.cmp(&b.owner)));
        if owners.len() > top_owners {
            let rest = owners.split_off(top_owners);
            let bytes: u64 = rest.iter().map(|o| o.bytes).sum();
            owners.push(OwnerShare {
                owner: format!("other ({})", rest.len()),
                bytes,
            });
        }
        out.push(Bucket {
            kind,
            bytes: totals.bytes,
            swap_bytes: totals.swap_bytes,
            confidence,
            owners,
        });
    }
    out.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.kind.cmp(&b.kind)));
    out
}

fn top_mappings(maps: &[Mapping], acc: &Accounting, n: usize) -> Vec<MappingUsage> {
    let mut idx: Vec<usize> = (0..maps.len())
        .filter(|i| {
            acc.mapping_usage
                .get(*i)
                .is_some_and(|u| u.resident > 0 || u.swap > 0)
        })
        .collect();
    idx.sort_by_key(|i| std::cmp::Reverse(acc.mapping_usage.get(*i).map_or(0, |u| u.resident)));
    idx.truncate(n);
    idx.into_iter()
        .filter_map(|i| {
            let m = maps.get(i)?;
            let u = acc.mapping_usage.get(i)?;
            Some(MappingUsage {
                start: m.start,
                end: m.end,
                perms: m.perms.to_string(),
                path: m.display_path(),
                resident_bytes: u.resident,
                swap_bytes: u.swap,
                dominant: u.dominant,
            })
        })
        .collect()
}

fn process_info(input: &AnalysisInput) -> ProcessInfo {
    let arch = match input.exe.arch {
        Arch::X86_64 => "x86_64",
        Arch::Aarch64 => "aarch64",
        Arch::Other => "other",
    };
    ProcessInfo {
        pid: input.pid,
        name: input.status.name.clone(),
        cmdline: input.cmdline.to_vec(),
        exe: input
            .exe
            .path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        build_id: input.exe.build_id.clone(),
        arch: arch.to_string(),
        state: input.status.state_letter.to_string(),
        threads: input.status.threads,
        uid: input.status.uid[1],
        libc: input
            .exe
            .libcs
            .iter()
            .map(|l| LibcReport {
                kind: match l.kind {
                    LibcKind::Glibc => "glibc",
                    LibcKind::Musl => "musl",
                }
                .to_string(),
                version: l.version.clone(),
                path: l.image.path.to_string_lossy().into_owned(),
                static_in_exe: l.static_in_exe,
            })
            .collect(),
    }
}

/// Formats a time as `2026-12-16T13:45:00Z`.
fn rfc3339_utc(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    // Civil-from-days, after Howard Hinnant's public-domain algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Maps an [`InspectError`] to the process error inside it, if there is one.
pub fn as_proc_error(e: &InspectError) -> Option<&ProcError> {
    match e {
        InspectError::Proc(p) => Some(p),
        InspectError::Account(_) => None,
    }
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
    use std::time::Duration;

    #[test]
    fn formats_known_instants() {
        assert_eq!(rfc3339_utc(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(
            rfc3339_utc(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            "2023-11-14T22:13:20Z"
        );
        assert_eq!(
            rfc3339_utc(UNIX_EPOCH + Duration::from_secs(951_782_400)),
            "2000-02-29T00:00:00Z"
        );
    }
}
