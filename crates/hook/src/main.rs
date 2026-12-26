use std::process::ExitCode;

use clap::Parser;
use clap::error::ErrorKind;
use lore_hook::cli::Cli;
use lore_hook::runner::run_hook;

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                let _ = err.print();
                return ExitCode::SUCCESS;
            }
            // Hard Invariant #8: never block git push; log to stderr and exit 0.
            eprintln!("lore-hook: warning: {err}");
            return ExitCode::SUCCESS;
        }
    };

    let local_cmd = std::env::var("LORE_HOOK_LOCAL_CMD").ok();
    match run_hook(&cli, local_cmd.as_deref(), std::io::stdin().lock()) {
        Ok(report) => {
            for warning in report.warnings {
                eprintln!("lore-hook: warning: {warning}");
            }
        }
        Err(msg) => {
            eprintln!("lore-hook: warning: {msg}");
        }
    }

    ExitCode::SUCCESS
}
