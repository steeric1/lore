//! E2E test runner dispatching `single-vps`, `dual-vps`, or both topologies.

mod common;
mod dual;
mod dual_helpers;
mod dual_multiuser;
mod origin_policy;
mod single;
mod single_helpers;

use anyhow::Result;

use crate::cli::{SimOptions, Topology};
use crate::docker::teardown;
use crate::paths::SimContext;

pub fn run_tests(ctx: &SimContext, opts: &SimOptions) -> Result<()> {
    match opts.topology {
        Topology::Single => run_one(ctx, opts, "single-vps", single::run_suite),
        Topology::Dual => run_one(ctx, opts, "dual-vps", dual::run_suite),
        Topology::All => {
            println!("=== Running single-vps E2E suite ===");
            teardown(ctx, opts)?;
            let single_res = single::run_suite(ctx, opts);
            if single_res.is_err() {
                finish_run(ctx, opts, &single_res);
                return single_res;
            }

            println!("\n=== Running dual-vps E2E suite ===");
            teardown(ctx, opts)?;
            let dual_res = dual::run_suite(ctx, opts);
            finish_run(ctx, opts, &dual_res);
            dual_res?;

            println!("\nBoth single-vps and dual-vps E2E suites passed.");
            Ok(())
        }
    }
}

fn run_one(
    ctx: &SimContext,
    opts: &SimOptions,
    label: &str,
    suite: fn(&SimContext, &SimOptions) -> Result<()>,
) -> Result<()> {
    println!("=== Running {label} E2E suite ===");
    teardown(ctx, opts)?;
    let result = suite(ctx, opts);
    finish_run(ctx, opts, &result);
    result
}

fn finish_run(ctx: &SimContext, opts: &SimOptions, _result: &Result<()>) {
    if opts.keep {
        println!(
            "\n--keep set: leaving containers and {} running for debugging.\nRun 'cargo run -p vps-sim -- --down' when finished.",
            ctx.paths.sim_dir.display()
        );
    } else if let Err(err) = teardown(ctx, opts) {
        eprintln!("teardown warning: {err:#}");
    }
}
