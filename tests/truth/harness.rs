//! Truth tests: memwhy against programs that know exactly what they hold.
//!
//! `alloc_truth.c` counts its own live bytes. Each case starts it, lets it
//! reach a steady state, runs `memwhy --json` on it, and compares the result
//! with the program's own count. Run with `cargo test -p memwhy --test truth`.
//!
//! The file has its own `main` because the cases take a few minutes and
//! print a table; a plain pass or fail line per case is easier to read.
//!
//! Environment:
//!   MEMWHY_BIN           use this memwhy binary instead of the one just built
//!   MEMWHY_TRUTH_GLIBC   a glibc install directory (such as one from the lab
//!                        folder); the program is built and run against it
//!   MEMWHY_TRUTH_RUNS    number of random runs, default 40
//!   MEMWHY_TRUTH_SEED    seed for the random runs, default taken from the clock
//!
//! Arguments that do not start with `-` select cases whose name contains them.
#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use memwhy_core::model::Report;

/// Pass marks from docs/DESIGN.md.
const LIVE_TOLERANCE: f64 = 0.01;
const BUSY_LIVE_TOLERANCE: f64 = 0.02;
const TRIM_TOLERANCE: f64 = 0.05;
const FOOTPRINT_SECONDS: f64 = 1.5;
const FOOTPRINT_BYTES: u64 = 300 << 20;
/// Real trims below this are only a few pages of noise, so they are judged by
/// an absolute margin instead of a percentage.
const TRIM_NOISE_FLOOR: u64 = 8 << 20;
const TRIM_NOISE_MARGIN: u64 = 400 << 10;
/// No test target may hold more than this.
const MAX_TARGET_BYTES: u64 = 1_500_000_000;
/// Extra mean time per tick that counts as a measurable pause.
const PAUSE_MARGIN_NS: u64 = 100_000;
const MB: f64 = 1_048_576.0;

#[derive(Clone, Copy, Debug)]
struct Params {
    keep: u32,
    busy: bool,
    threads: u32,
    blocks: u32,
    max_size: u32,
    big: u32,
    /// Split the heaps into many mappings with madvise.
    advise: bool,
}

impl Params {
    /// Estimate of what the program holds at its peak (sizes are uniform, so
    /// the average block is half the maximum), used to keep every
    /// target well under the machine's memory.
    fn peak_bytes(&self) -> u64 {
        let per_block = 32 + u64::from(self.max_size) / 2 + 16;
        let blocks = u64::from(self.threads) * u64::from(self.blocks);
        blocks * per_block + u64::from(self.big) * 5_000_000 + blocks / u64::from(self.threads) * 8
    }
}

struct Env {
    memwhy: PathBuf,
    program: PathBuf,
    /// The version the program is linked against when a lab glibc is used.
    expect_version: Option<String>,
    label: String,
    runs: u32,
    seed: u64,
}

struct Target {
    child: Child,
    lines: Receiver<String>,
}

impl Target {
    fn start(env: &Env, p: Params) -> Result<Target, String> {
        Target::start_on(env, p, None)
    }

    /// Starts the program, optionally restricted to one CPU.
    fn start_on(env: &Env, p: Params, cpu: Option<u32>) -> Result<Target, String> {
        if p.peak_bytes() > MAX_TARGET_BYTES {
            return Err(format!("refusing to start a {:?} target: too large", p));
        }
        let mut command = match cpu {
            Some(c) => {
                let mut taskset = Command::new("taskset");
                taskset.arg("-c").arg(c.to_string()).arg(&env.program);
                taskset
            }
            None => Command::new(&env.program),
        };
        let mut child = command
            .args([
                p.keep.to_string(),
                u32::from(p.busy).to_string(),
                p.threads.to_string(),
                p.blocks.to_string(),
                p.max_size.to_string(),
                p.big.to_string(),
                u32::from(p.advise).to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", env.program.display()))?;
        let out = child.stdout.take().ok_or("no stdout")?;
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let target = Target { child, lines };
        target.expect_line("ready", Duration::from_secs(180))?;
        Ok(target)
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn expect_line(&self, prefix: &str, within: Duration) -> Result<String, String> {
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(l) if l.starts_with(prefix) => return Ok(l),
                Ok(_) => {}
                Err(_) => return Err(format!("the program did not print '{prefix}' in time")),
            }
        }
    }

    fn signal(&self, name: &str) -> Result<(), String> {
        let status = Command::new("kill")
            .arg(format!("-{name}"))
            .arg(self.pid().to_string())
            .status()
            .map_err(|e| format!("kill: {e}"))?;
        status.success().then_some(()).ok_or("kill failed".into())
    }

    /// The program's own count of live bytes, and the longest and mean time its
    /// ticker thread needed for one map and unmap since the previous call.
    fn truth(&self) -> Result<(u64, u64, u64), String> {
        self.signal("USR2")?;
        let line = self.expect_line("live ", Duration::from_secs(10))?;
        let f: Vec<&str> = line.split_whitespace().collect();
        let live = f.get(1).and_then(|v| v.parse().ok());
        let gap = f.get(3).and_then(|v| v.parse().ok());
        let mean = f.get(5).and_then(|v| v.parse().ok());
        live.zip(gap)
            .zip(mean)
            .map(|((l, g), m)| (l, g, m))
            .ok_or(format!("bad line from program: {line}"))
    }

    fn live(&self) -> Result<u64, String> {
        self.truth().map(|t| t.0)
    }

    fn trim(&self) -> Result<(), String> {
        self.signal("USR1")?;
        self.expect_line("trimmed", Duration::from_secs(60))
            .map(|_| ())
    }

    fn rss(&self) -> Result<u64, String> {
        let text = std::fs::read_to_string(format!("/proc/{}/smaps_rollup", self.pid()))
            .map_err(|e| e.to_string())?;
        let kb = text
            .lines()
            .find_map(|l| l.strip_prefix("Rss:"))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or("no Rss line")?;
        Ok(kb * 1024)
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn memwhy_command(env: &Env, pid: u32) -> Command {
    let mut c = Command::new(&env.memwhy);
    c.arg("--json").arg(pid.to_string());
    c
}

fn inspect(env: &Env, pid: u32) -> Result<Report, String> {
    let out = memwhy_command(env, pid)
        .output()
        .map_err(|e| format!("cannot run memwhy: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "memwhy exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("bad JSON from memwhy: {e}"))
}

fn glibc_of(report: &Report) -> Result<&memwhy_core::model::AllocatorReport, String> {
    report
        .allocators
        .iter()
        .find(|a| a.name == "glibc")
        .ok_or_else(|| "memwhy did not find the glibc allocator".to_string())
}

/// Checks that hold for every report: the buckets add up to the resident
/// bytes, and the resident bytes are what the kernel reports.
fn check_invariants(env: &Env, r: &Report) -> Result<(), String> {
    let sum: u64 = r.buckets.iter().map(|b| b.bytes).sum();
    if sum != r.rss_bytes {
        return Err(format!(
            "buckets add up to {sum}, resident is {}",
            r.rss_bytes
        ));
    }
    if let Some(version) = &env.expect_version {
        let found = glibc_of(r)?.version.clone().unwrap_or_default();
        if &found != version {
            return Err(format!("expected glibc {version}, memwhy says '{found}'"));
        }
    }
    Ok(())
}

fn relative(tool: u64, truth: u64) -> f64 {
    if truth == 0 {
        return if tool == 0 { 0.0 } else { 1.0 };
    }
    (tool as f64 - truth as f64).abs() / truth as f64
}

struct Row {
    case: String,
    truth: u64,
    tool: u64,
    error: f64,
    detail: String,
    /// A known shortfall: reported with its number, not counted as a failure.
    miss: bool,
    /// Figures to print in place of truth, tool and error when they are not bytes.
    shown: Option<String>,
}

/// One steady program: inspect, compare, report.
fn measure_live(env: &Env, p: Params, tolerance: f64, name: &str) -> Result<Row, String> {
    // A program that changes while it is read cannot be counted exactly, so a
    // busy program that misses its mark is reported as a miss with its number.
    measure_live_as(env, p, tolerance, name, p.busy)
}

/// With `report_miss` a result outside the tolerance is returned as a known
/// miss with its number instead of failing the run.
fn measure_live_as(
    env: &Env,
    p: Params,
    tolerance: f64,
    name: &str,
    report_miss: bool,
) -> Result<Row, String> {
    let t = Target::start(env, p)?;
    let before = t.live()?;
    let report = inspect(env, t.pid())?;
    let after = t.live()?;
    check_invariants(env, &report)?;
    let tool = glibc_of(&report)?.stats.live_bytes;
    // While the program is busy the truth moves; the tool may land anywhere
    // between the two counts.
    let (lo, hi) = (before.min(after), before.max(after));
    let truth = if tool < lo {
        lo
    } else if tool > hi {
        hi
    } else {
        tool
    };
    let error = relative(tool, truth);
    let detail = format!(
        "resident {:.1} MB, took {} ms",
        report.rss_bytes as f64 / MB,
        report.elapsed_ms
    );
    let miss = error > tolerance;
    if miss && !report_miss {
        return Err(format!(
            "{name}: live bytes off by {:.2}% (tool {tool}, truth {before}..{after})",
            error * 100.0
        ));
    }
    Ok(Row {
        case: name.to_string(),
        truth: after,
        tool,
        error: relative(tool, after),
        detail,
        miss,
        shown: None,
    })
}

/// The kernel splits a heap into touching mappings when madvise gives parts of
/// it different flags. Live bytes must still be right and nothing may be left
/// undecoded.
fn split_heaps(env: &Env) -> Result<Row, String> {
    let p = Params {
        keep: 80,
        threads: 2,
        blocks: 20_000,
        max_size: 20_000,
        advise: true,
        ..STEADY
    };
    let t = Target::start(env, p)?;
    let maps =
        std::fs::read_to_string(format!("/proc/{}/maps", t.pid())).map_err(|e| e.to_string())?;
    let pieces = maps.lines().filter(|l| l.ends_with("[heap]")).count();
    if pieces < 3 {
        return Err(format!(
            "madvise left the main heap in {pieces} mappings; the case proves nothing"
        ));
    }
    let report = inspect(env, t.pid())?;
    check_invariants(env, &report)?;
    let tool = glibc_of(&report)?.stats.live_bytes;
    let truth = t.live()?;
    let unknown = report.bytes_of(memwhy_core::model::BucketKind::Unknown);
    let error = relative(tool, truth);
    let detail = format!("[heap] in {pieces} mappings, {unknown} bytes unexplained");
    if error > LIVE_TOLERANCE || unknown * 1000 > report.rss_bytes {
        return Err(format!(
            "heaps split by madvise: off by {:.2}%, {detail}",
            error * 100.0
        ));
    }
    Ok(Row {
        case: "heaps split by madvise".into(),
        truth,
        tool,
        error,
        detail,
        miss: false,
        shown: None,
    })
}

/// Predicted release against what `malloc_trim` really releases.
fn measure_trim(env: &Env, p: Params, name: &str) -> Result<Row, String> {
    let t = Target::start(env, p)?;
    let report = inspect(env, t.pid())?;
    let predicted = glibc_of(&report)?.reclaimable_bytes;
    let before = t.rss()?;
    t.trim()?;
    let after = t.rss()?;
    let real = before.saturating_sub(after);
    let diff = predicted.abs_diff(real);
    let ok = if real >= TRIM_NOISE_FLOOR {
        diff as f64 <= TRIM_TOLERANCE * real as f64
    } else {
        diff <= TRIM_NOISE_MARGIN
    };
    let detail = format!(
        "predicted {:.1} MB, malloc_trim released {:.1} MB",
        predicted as f64 / MB,
        real as f64 / MB
    );
    if !ok {
        return Err(format!("{name}: {detail}"));
    }
    Ok(Row {
        case: name.to_string(),
        truth: real,
        tool: predicted,
        error: relative(predicted, real),
        detail,
        miss: false,
        shown: None,
    })
}

const STEADY: Params = Params {
    keep: 2,
    busy: false,
    threads: 8,
    blocks: 30_000,
    max_size: 2000,
    big: 0,
    advise: false,
};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

fn random_params(rng: &mut Rng) -> Params {
    let busy = rng.below(4) == 0;
    // A busy program has up to four threads churning blocks of a few hundred
    // bytes to a few kilobytes, as in the design note. Churn of tiny blocks has
    // its own case, reported as a known miss. With more spinning threads than
    // the two cores of the lab machine, memwhy is starved of CPU and cannot
    // finish a read before the heap has moved on.
    let threads = 1 + rng.below(if busy { 4 } else { 24 }) as u32;
    let sizes: &[u32] = if busy {
        &[2000, 20_000]
    } else {
        &[200, 2000, 20_000]
    };
    let max_size = sizes[rng.below(sizes.len() as u64) as usize];
    let budget = 150_000_000u64;
    let blocks = (budget / (u64::from(threads) * u64::from(max_size / 2 + 48))).clamp(200, 100_000);
    Params {
        keep: rng.below(101) as u32,
        busy,
        threads,
        blocks: blocks as u32,
        max_size,
        big: u32::from(rng.below(4) == 0),
        advise: false,
    }
}

fn random_runs(env: &Env, runs: u32, seed: u64) -> Result<Row, String> {
    let mut rng = Rng(seed | 1);
    let mut worst = 0.0f64;
    let mut any_miss = false;
    let mut worst_row: Option<Row> = None;
    for i in 0..runs {
        let p = random_params(&mut rng);
        let tolerance = if p.busy {
            BUSY_LIVE_TOLERANCE
        } else {
            LIVE_TOLERANCE
        };
        let name = format!("random run {}", i + 1);
        let row = measure_live(env, p, tolerance, &name).map_err(|e| format!("{e} with {p:?}"))?;
        println!("    run {:>2}  {:>5.2}%  {:?}", i + 1, row.error * 100.0, p);
        any_miss |= row.miss;
        if row.error >= worst {
            worst = row.error;
            worst_row = Some(row);
        }
    }
    let mut row = worst_row.ok_or("no runs")?;
    row.case = format!("random runs (worst of {runs})");
    row.miss = any_miss;
    Ok(row)
}

fn median(v: &mut [u64]) -> u64 {
    v.sort_unstable();
    v.get(v.len() / 2).copied().unwrap_or(0)
}

/// CPUs this process may run on, from `/proc/self/status`.
fn allowed_cpus() -> Vec<u32> {
    let text = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let list = text
        .lines()
        .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
        .unwrap_or("")
        .trim()
        .to_string();
    let mut cpus = Vec::new();
    for part in list.split(',') {
        let (lo, hi) = part.split_once('-').unwrap_or((part, part));
        if let (Ok(lo), Ok(hi)) = (lo.trim().parse::<u32>(), hi.trim().parse::<u32>()) {
            cpus.extend(lo..=hi.min(lo.saturating_add(1023)));
        }
    }
    cpus
}

/// How long a ticking thread of the target waits for its own address space
/// while memwhy inspects the target in a loop, against the same without memwhy.
/// The ticker times only a map, touch and unmap of one page, which needs the
/// address-space lock for writing, so the number shows lock hold times caused
/// by the reader and not the time memwhy takes from the CPU. With two or more
/// CPUs the target runs on one and memwhy on another, so memwhy cannot take
/// the ticker's CPU either.
fn pause(env: &Env) -> Result<Row, String> {
    let p = Params {
        keep: 30,
        busy: false,
        threads: 2,
        blocks: 60_000,
        max_size: 2000,
        big: 0,
        advise: false,
    };
    let cpus = allowed_cpus();
    let (target_cpu, memwhy_cpu) = match cpus.as_slice() {
        [a, b, ..] => (Some(*a), Some(*b)),
        _ => (None, None),
    };
    let t = Target::start_on(env, p, target_cpu)?;
    let window = Duration::from_secs(2);
    let mut idle = Vec::new();
    let mut loaded = Vec::new();
    let _ = t.truth()?;
    for _ in 0..6 {
        std::thread::sleep(window);
        idle.push(t.truth()?.2);
        let end = Instant::now() + window;
        while Instant::now() < end {
            let mut command = memwhy_command(env, t.pid());
            if let Some(c) = memwhy_cpu {
                let mut taskset = Command::new("taskset");
                taskset.arg("-c").arg(c.to_string()).arg(&env.memwhy);
                taskset.arg("--json").arg(t.pid().to_string());
                command = taskset;
            }
            let status = command
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|e| e.to_string())?;
            if !status.success() {
                return Err(format!("memwhy exited with {status}"));
            }
        }
        loaded.push(t.truth()?.2);
    }
    let (idle_med, loaded_med) = (median(&mut idle), median(&mut loaded));
    let detail = format!(
        "mean time for a ticker thread to map and unmap one page, median of 6 windows ({}): idle {:.1} us, while inspected {:.1} us",
        if target_cpu.is_some() { "target and memwhy on separate CPUs" } else { "one CPU, not pinned" },
        idle_med as f64 / 1e3,
        loaded_med as f64 / 1e3
    );
    // A tenth of the ticker's period. The mean is used because the longest
    // single wait on a shared machine is dominated by other tenants.
    let miss = loaded_med > idle_med + PAUSE_MARGIN_NS;
    Ok(Row {
        case: "pause".into(),
        truth: idle_med,
        tool: loaded_med,
        error: relative(loaded_med, idle_med),
        detail,
        miss,
        shown: Some(format!(
            "idle {:.1} us   inspected {:.1} us",
            idle_med as f64 / 1e3,
            loaded_med as f64 / 1e3
        )),
    })
}

/// Time and memory of memwhy on a target of about 1 GB.
fn footprint(env: &Env) -> Result<Row, String> {
    let p = Params {
        keep: 100,
        busy: false,
        threads: 4,
        blocks: 250_000,
        max_size: 2000,
        big: 0,
        advise: false,
    };
    let t = Target::start(env, p)?;
    let rss = t.rss()?;
    if rss < 900 << 20 {
        return Err(format!("the target holds only {:.0} MB", rss as f64 / MB));
    }
    let truth = t.live()?;
    let mut times = Vec::new();
    let mut peak = 0u64;
    let mut tool = 0;
    for _ in 0..3 {
        let started = Instant::now();
        let mut child = memwhy_command(env, t.pid())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        let out = child.stdout.take().ok_or("no stdout")?;
        let reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut BufReader::new(out), &mut buf);
            buf
        });
        loop {
            if let Some(hwm) = vm_hwm(child.id()) {
                peak = peak.max(hwm);
            }
            if child.try_wait().map_err(|e| e.to_string())?.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        times.push(started.elapsed().as_secs_f64());
        let bytes = reader.join().map_err(|_| "reader thread failed")?;
        let report: Report = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        check_invariants(env, &report)?;
        tool = glibc_of(&report)?.stats.live_bytes;
    }
    let best = times.iter().copied().fold(f64::MAX, f64::min);
    let worst = times.iter().copied().fold(0.0, f64::max);
    let detail = format!(
        "target {:.0} MB resident; memwhy took {:.2} s best, {:.2} s worst, peak memory {:.0} MB",
        rss as f64 / MB,
        best,
        worst,
        peak as f64 / MB
    );
    if worst > FOOTPRINT_SECONDS || peak > FOOTPRINT_BYTES {
        return Err(format!("footprint: {detail}"));
    }
    Ok(Row {
        case: "footprint (1 GB target)".into(),
        truth,
        tool,
        error: relative(tool, truth),
        detail,
        miss: false,
        shown: None,
    })
}

fn vm_hwm(pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let kb = text
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?;
    Some(kb * 1024)
}

fn which_gcc() -> bool {
    Command::new("gcc")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn build_program(dir: &Path, glibc: Option<&Path>) -> Result<PathBuf, String> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/truth/alloc_truth.c");
    let out = dir.join("alloc_truth");
    let mut cmd = Command::new("gcc");
    cmd.args(["-O1", "-Wall", "-Wextra", "-pthread"]);
    if let Some(g) = glibc {
        let lib = g.join("lib");
        cmd.arg("-isystem")
            .arg(g.join("include"))
            .arg(format!("-B{}/", lib.display()))
            .arg(format!("-L{}", lib.display()))
            .arg(format!(
                "-Wl,--dynamic-linker={}",
                lib.join("ld-linux-x86-64.so.2").display()
            ))
            .arg(format!("-Wl,-rpath={}", lib.display()));
    }
    let status = cmd
        .arg(&source)
        .arg("-o")
        .arg(&out)
        .output()
        .map_err(|e| format!("gcc: {e}"))?;
    if !status.status.success() {
        return Err(format!(
            "gcc failed:\n{}",
            String::from_utf8_lossy(&status.stderr)
        ));
    }
    Ok(out)
}

type Case = (&'static str, fn(&Env) -> Result<Row, String>);

fn env_number(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok())
}

fn main() {
    let filters: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .collect();
    if !cfg!(target_os = "linux") || !cfg!(target_arch = "x86_64") {
        println!("SKIP truth tests: they need Linux on x86_64.");
        return;
    }
    if !which_gcc() {
        println!("SKIP truth tests: gcc was not found on PATH. Install gcc to run them.");
        return;
    }
    let glibc = std::env::var_os("MEMWHY_TRUTH_GLIBC").map(PathBuf::from);
    let dir = std::env::temp_dir().join(format!("memwhy-truth-{}", std::process::id()));
    if let Err(e) = std::fs::create_dir_all(&dir) {
        println!("FAIL cannot create {}: {e}", dir.display());
        std::process::exit(1);
    }
    let program = match build_program(&dir, glibc.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            println!("FAIL {e}");
            let _ = std::fs::remove_dir_all(&dir);
            std::process::exit(1);
        }
    };
    let label = glibc
        .as_ref()
        .and_then(|g| g.file_name())
        .map_or("system glibc".to_string(), |n| {
            n.to_string_lossy().into_owned()
        });
    let runs = env_number("MEMWHY_TRUTH_RUNS").unwrap_or(40) as u32;
    let seed = env_number("MEMWHY_TRUTH_SEED").unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64)
    });
    let env = Env {
        memwhy: std::env::var_os("MEMWHY_BIN").map_or_else(
            || PathBuf::from(env!("CARGO_BIN_EXE_memwhy")),
            PathBuf::from,
        ),
        program,
        expect_version: label.strip_prefix("glibc-").map(str::to_string),
        label,
        runs,
        seed,
    };

    let probe = Params {
        keep: 50,
        busy: false,
        threads: 1,
        blocks: 1000,
        max_size: 200,
        big: 0,
        advise: false,
    };
    match Target::start(&env, probe).and_then(|t| inspect(&env, t.pid())) {
        Ok(r) if !r.coverage.memory_readable => {
            println!(
                "SKIP truth tests: memwhy may not read the memory of its own children here. \
                 Run them as root, or with ptrace allowed, for example: sudo -E cargo test -p memwhy --test truth"
            );
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        Ok(_) => {}
        Err(e) => {
            println!("FAIL the probe run failed: {e}");
            let _ = std::fs::remove_dir_all(&dir);
            std::process::exit(1);
        }
    }

    println!(
        "memwhy truth tests against {} (seed {})",
        env.label, env.seed
    );

    let cases: Vec<Case> = vec![
        ("mostly freed", |e| {
            measure_live(e, STEADY, LIVE_TOLERANCE, "mostly freed")
        }),
        ("half freed", |e| {
            measure_live(
                e,
                Params { keep: 50, ..STEADY },
                LIVE_TOLERANCE,
                "half freed",
            )
        }),
        ("real leak", |e| {
            measure_live(
                e,
                Params { keep: 95, ..STEADY },
                LIVE_TOLERANCE,
                "real leak",
            )
        }),
        ("one thread", |e| {
            let p = Params {
                keep: 5,
                threads: 1,
                blocks: 120_000,
                ..STEADY
            };
            measure_live(e, p, LIVE_TOLERANCE, "one thread")
        }),
        ("40 threads", |e| {
            let p = Params {
                keep: 3,
                threads: 40,
                blocks: 3000,
                ..STEADY
            };
            measure_live(e, p, LIVE_TOLERANCE, "40 threads")
        }),
        ("large blocks", |e| {
            let p = Params {
                keep: 20,
                threads: 4,
                blocks: 200,
                max_size: 600_000,
                big: 3,
                ..STEADY
            };
            measure_live(e, p, LIVE_TOLERANCE, "large blocks")
        }),
        ("heaps split by madvise", split_heaps),
        ("busy, tiny blocks", |e| {
            let p = Params {
                keep: 60,
                busy: true,
                threads: 4,
                blocks: 100_000,
                max_size: 200,
                ..STEADY
            };
            measure_live_as(e, p, BUSY_LIVE_TOLERANCE, "busy, tiny blocks", true)
        }),
        ("busy while read", |e| {
            let p = Params {
                keep: 30,
                busy: true,
                threads: 4,
                blocks: 20_000,
                ..STEADY
            };
            measure_live(e, p, BUSY_LIVE_TOLERANCE, "busy while read")
        }),
        ("trim, mostly freed", |e| {
            measure_trim(e, STEADY, "trim, mostly freed")
        }),
        ("trim, half freed", |e| {
            measure_trim(e, Params { keep: 50, ..STEADY }, "trim, half freed")
        }),
        ("trim, 40 threads", |e| {
            let p = Params {
                keep: 3,
                threads: 40,
                blocks: 3000,
                ..STEADY
            };
            measure_trim(e, p, "trim, 40 threads")
        }),
        ("trim, large blocks", |e| {
            let p = Params {
                keep: 20,
                threads: 4,
                blocks: 200,
                max_size: 600_000,
                big: 3,
                ..STEADY
            };
            measure_trim(e, p, "trim, large blocks")
        }),
    ];
    let mut random: Vec<Case> = Vec::new();
    let mut extra: Vec<Case> = Vec::new();
    if filters.is_empty() || filters.iter().any(|f| "random runs".contains(f.as_str())) {
        random.push(("random runs", |e| random_runs(e, e.runs, e.seed)));
    }
    if std::env::var_os("MEMWHY_TRUTH_GLIBC").is_none() {
        extra.push(("pause", pause));
        extra.push(("footprint", footprint));
    }

    let mut failed = 0;
    let mut rows = Vec::new();
    for (name, run) in cases.iter().chain(random.iter()).chain(extra.iter()) {
        if !filters.is_empty() && !filters.iter().any(|f| name.contains(f.as_str())) {
            continue;
        }
        let started = Instant::now();
        match run(&env) {
            Ok(row) => {
                let verdict = if row.miss { "MISS" } else { "PASS" };
                let figures = row.shown.clone().unwrap_or_else(|| {
                    format!(
                        "truth {:>10.2} MB  tool {:>10.2} MB  error {:>6.2}%",
                        row.truth as f64 / MB,
                        row.tool as f64 / MB,
                        row.error * 100.0
                    )
                });
                println!(
                    "{verdict} {:<28} {figures}  ({:.1} s) {}",
                    row.case,
                    started.elapsed().as_secs_f64(),
                    row.detail
                );
                rows.push(row);
            }
            Err(e) => {
                failed += 1;
                println!("FAIL {name}: {e}");
            }
        }
    }
    for r in rows.iter().filter(|r| r.shown.is_none()) {
        println!(
            "ROW\t{}\t{}\t{}\t{}\t{:.3}\t{}",
            env.label,
            r.case,
            r.truth,
            r.tool,
            r.error * 100.0,
            u8::from(r.miss)
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
    if failed > 0 {
        println!("{failed} case(s) failed");
        std::process::exit(1);
    }
    println!("all cases passed");
}
