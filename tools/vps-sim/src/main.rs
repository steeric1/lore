mod cli;
mod cmd;
mod docker;
mod e2e;
mod paths;
mod ssh_client;
mod ssh_config;

use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;

use crate::cli::{Cli, SimMode};
use crate::paths::SimContext;

fn run() -> Result<()> {
    let (mode, opts) = Cli::parse().into_mode_and_options()?;
    let ctx = SimContext::discover()?;
    match mode {
        SimMode::Down => docker::teardown(&ctx, &opts),
        SimMode::Up => docker::run_up(&ctx, &opts),
        SimMode::Test => e2e::run_tests(&ctx, &opts),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("\nvps-sim error: {err:#}");
            ExitCode::FAILURE
        }
    }
}
