//! Command line definition.

use clap::Parser;

const EXIT_CODES: &str = "\
Exit codes:
  0  report written (it may carry warnings)
  1  unexpected failure; the message says what to report
  2  bad command line
  3  no such process, or it exited while being read
  4  not allowed to read the process; the message gives the command to retry
  5  the name matches several processes; the matches are listed
  6  the process has no memory to explain (kernel thread or zombie)

memwhy only reads /proc/PID/{maps,smaps_rollup,pagemap,mem,status}. It never
stops, signals or attaches to the process.";

/// Explains why a Linux process is using so much memory.
#[derive(Debug, Parser)]
#[command(
    name = "memwhy",
    version,
    about = "Explains why a Linux process is using so much memory",
    long_about = "Reads a running process from the outside and says where its resident memory went: \
live data, memory the program freed but its allocator still holds, code, stacks and the rest. \
The categories add up to the process's resident size exactly.",
    after_help = EXIT_CODES,
    arg_required_else_help = true
)]
pub struct Cli {
    /// Process id, or part of a process name such as `nginx`
    #[arg(value_name = "PID|NAME")]
    pub target: String,

    /// Write the report as JSON on standard output
    #[arg(long)]
    pub json: bool,

    /// Do not use colour (also set by the NO_COLOR environment variable)
    #[arg(long)]
    pub no_color: bool,

    /// Show decoder details, size classes, largest mappings and timings
    #[arg(short, long)]
    pub verbose: bool,

    /// How many of the largest mappings and size classes to list
    #[arg(long, value_name = "N", default_value_t = 5)]
    pub top: usize,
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
    fn parses_the_documented_forms() {
        let c = Cli::try_parse_from(["memwhy", "1234"]).unwrap();
        assert_eq!(c.target, "1234");
        assert!(!c.json && !c.no_color && !c.verbose);
        assert_eq!(c.top, 5);
        let c = Cli::try_parse_from([
            "memwhy",
            "nginx",
            "--json",
            "--no-color",
            "-v",
            "--top",
            "9",
        ])
        .unwrap();
        assert!(c.json && c.no_color && c.verbose);
        assert_eq!(c.top, 9);
        assert!(Cli::try_parse_from(["memwhy", "1", "--top", "x"]).is_err());
    }

    #[test]
    fn requires_a_target() {
        assert!(Cli::try_parse_from(["memwhy"]).is_err());
    }
}
