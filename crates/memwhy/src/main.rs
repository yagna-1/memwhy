//! `memwhy`: explains why a Linux process is using so much memory.
#![allow(unreachable_pub)]

mod cli;
mod errors;
mod render;
mod target;

use std::io::{IsTerminal, Write};
use std::process::ExitCode;

use clap::Parser;
use memwhy_core::{inspect, InspectOptions};

use crate::cli::Cli;
use crate::errors::Failure;

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(f) => {
            let mut err = std::io::stderr().lock();
            // A closed stderr leaves nowhere to report to.
            let _ = writeln!(err, "{}", f.message);
            ExitCode::from(f.code.as_u8())
        }
    }
}

fn run(cli: &Cli) -> Result<(), Failure> {
    let pid = target::resolve(&cli.target)?;
    let opts = InspectOptions {
        top_mappings: cli.top,
        ..InspectOptions::default()
    };
    let report = inspect(pid, &opts).map_err(|e| errors::from_inspect(&e, pid))?;
    let mut out = std::io::stdout().lock();
    let text = if cli.json {
        let value = if out.is_terminal() {
            serde_json::to_string_pretty(&report)
        } else {
            serde_json::to_string(&report)
        };
        let mut s = value
            .map_err(|e| Failure::internal(format!("cannot write the report as JSON: {e}")))?;
        s.push('\n');
        s
    } else {
        let style = render::Style::detect(cli, out.is_terminal());
        render::render(&report, &style)
    };
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        // A reader that went away (for example `| head`) is not an error.
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(Failure::internal(format!(
            "cannot write to standard output: {e}"
        ))),
    }
}
