use std::io::Write;
use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::parser::ValueSource;
use clap::{CommandFactory, FromArgMatches};
use lore_hook::cli::{Cli, Command, Layout};
use lore_hook::runner::run_hook;
use lore_hook::setup::doctor::{DoctorOptions, run_doctor};
use lore_hook::setup::hook_install::{
    HookInstallOptions, HookRenderSpec, HookUninstallOptions, install_hooks, resolve_target_repos,
    uninstall_hooks,
};
use lore_hook::setup::init::{
    HostKeySource, InitOptions, InitScope, UninstallOptions, run_init, run_uninstall,
};

const TOP_LEVEL_HOOK_ARGS: &[&str] = &[
    "host",
    "repo",
    "git_dir",
    "remote_cmd",
    "identity",
    "ssh_config",
    "connect_timeout",
    "timeout",
    "max_commits",
];

fn write_stdout_text(text: &str) -> Result<(), String> {
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(text.as_bytes())
        .map_err(|err| format!("failed to write output to stdout: {err}"))?;
    stdout
        .flush()
        .map_err(|err| format!("failed to flush stdout: {err}"))
}

fn is_admin_subcommand_invocation() -> bool {
    std::env::args()
        .nth(1)
        .is_some_and(|arg| Command::SUBCOMMAND_NAMES.contains(&arg.as_str()))
}

fn run_admin_command(command: Command) -> ExitCode {
    let local_cmd = std::env::var("LORE_HOOK_LOCAL_CMD").ok();
    let keyscan_cmd = std::env::var("LORE_HOOK_KEYSCAN_CMD").ok();

    let result: Result<(String, bool), String> = match command {
        Command::Init(args) => {
            let scope = if args.shared_only {
                InitScope::SharedOnly
            } else if args.user_only {
                InitScope::UserOnly
            } else {
                InitScope::All
            };
            let host_key_source = if let Some(line) = args.host_key {
                HostKeySource::Inline(line)
            } else if let Some(path) = args.host_key_file {
                HostKeySource::File(path)
            } else if args.skip_known_hosts {
                HostKeySource::Skip
            } else {
                HostKeySource::Keyscan
            };
            run_init(&InitOptions {
                layout: args.layout,
                host: args.host,
                port: args.port,
                identity: args.identity,
                keys_dir: args.keys_dir,
                known_hosts: args.known_hosts,
                label: args.label,
                repo: args.repo,
                lore_db: args.lore_db,
                scope,
                host_key_source,
                dry_run: args.dry_run,
                keyscan_cmd,
            })
            .map(|out| (out, false))
        }
        Command::Uninstall(args) => {
            let (remove_key, remove_known_hosts) = if args.user_only {
                if args.layout != Layout::SharedHome {
                    return fail("--user-only is only supported with --layout shared-home");
                }
                (true, false)
            } else {
                (!args.keep_key, !args.keep_known_hosts)
            };
            run_uninstall(&UninstallOptions {
                layout: args.layout,
                host: args.host,
                port: args.port,
                identity: args.identity,
                keys_dir: args.keys_dir,
                known_hosts: args.known_hosts,
                label: args.label,
                remove_key,
                remove_known_hosts,
                force: args.force,
                dry_run: args.dry_run,
            })
            .map(|out| (out, false))
        }
        Command::InstallHook(args) => {
            let targets =
                resolve_target_repos(&args.repo_paths, args.all, args.repos_dir.as_deref());
            match targets {
                Ok(repo_paths) => install_hooks(&HookInstallOptions {
                    repo_paths,
                    render: HookRenderSpec {
                        layout: args.layout,
                        host: args.host,
                        pinned_repo: args.repo,
                        hook_bin: args.hook_bin,
                        identity: args.identity,
                        keys_dir: args.keys_dir,
                        ssh_config: args.ssh_config,
                        per_user_ssh_config: args.per_user_ssh_config,
                        remote_cmd: args.remote_cmd,
                        connect_timeout: args.connect_timeout,
                        timeout: args.timeout,
                        max_commits: args.max_commits,
                    },
                    force: args.force,
                    dry_run: args.dry_run,
                })
                .map(|out| (out, false)),
                Err(err) => Err(err),
            }
        }
        Command::UninstallHook(args) => {
            let targets =
                resolve_target_repos(&args.repo_paths, args.all, args.repos_dir.as_deref());
            match targets {
                Ok(repo_paths) => uninstall_hooks(&HookUninstallOptions {
                    repo_paths,
                    force: args.force,
                    dry_run: args.dry_run,
                })
                .map(|out| (out, false)),
                Err(err) => Err(err),
            }
        }
        Command::Doctor(args) => {
            let report = run_doctor(&DoctorOptions {
                layout: args.layout,
                repo_paths: args.repo_paths,
                repos_dir: args.repos_dir,
                host: args.host,
                port: args.port,
                repo: args.repo,
                identity: args.identity,
                keys_dir: args.keys_dir,
                known_hosts: args.known_hosts,
                ssh_config: args.ssh_config,
                per_user_ssh_config: args.per_user_ssh_config,
                remote_cmd: args.remote_cmd,
                connect_timeout: args.connect_timeout,
                timeout: args.timeout,
                check_connectivity: args.check_connectivity,
                local_cmd,
            });
            let failed = report.has_failures();
            Ok((report.format_report(), failed))
        }
    };

    match result {
        Ok((text, has_failures)) => {
            if let Err(err) = write_stdout_text(&text) {
                return fail(&err);
            }
            if has_failures {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(err) => fail(&err),
    }
}

fn fail(msg: &str) -> ExitCode {
    eprintln!("lore-hook: {msg}");
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let matches = match Cli::command().try_get_matches() {
        Ok(matches) => matches,
        Err(err) => {
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                let _ = err.print();
                return ExitCode::SUCCESS;
            }
            if is_admin_subcommand_invocation() {
                let _ = err.print();
                return ExitCode::FAILURE;
            }
            // Hard Invariant #8: never block git push; log to stderr and exit 0.
            eprintln!("lore-hook: warning: {err}");
            return ExitCode::SUCCESS;
        }
    };

    let cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(err) => {
            if is_admin_subcommand_invocation() {
                eprintln!("lore-hook: {err}");
                return ExitCode::FAILURE;
            }
            eprintln!("lore-hook: warning: {err}");
            return ExitCode::SUCCESS;
        }
    };

    if let Some(command) = cli.command {
        for arg_id in TOP_LEVEL_HOOK_ARGS {
            if matches.value_source(arg_id) == Some(ValueSource::CommandLine) {
                let flag = arg_id.replace('_', "-");
                return fail(&format!(
                    "--{flag} before a subcommand only applies to default post-receive mode; pass flags after the subcommand"
                ));
            }
        }
        return run_admin_command(command);
    }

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
