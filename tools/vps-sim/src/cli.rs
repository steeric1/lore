//! `clap` v4 command-line definition for `vps-sim`.

use anyhow::{Result, bail};
use clap::{Args, Parser, ValueEnum};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimMode {
    Up,
    Test,
    Down,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Topology {
    Single,
    Dual,
    All,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimOptions {
    pub topology: Topology,
    pub port: u16,
    pub git_port: u16,
    pub release: bool,
    pub skip_build: bool,
    pub keep: bool,
    pub reset: bool,
}

#[derive(Debug, Parser, PartialEq, Eq)]
#[command(
    name = "vps-sim",
    about = "Docker VPS simulator (single-vps and dual-vps split-host topologies)",
    long_about = "Docker VPS simulator (single-vps and dual-vps git-vps + lore-vps topologies)\n\
                  with a Rust harness using lore-protocol directly. All ephemeral keys, SSH\n\
                  configs, known_hosts, and cloned repos live strictly under /tmp/lore-vps-sim."
)]
pub struct Cli {
    #[command(flatten)]
    pub mode: ModeArgs,

    /// Topology to run: single, dual, or all (defaults: single for --up, all for --test/--down).
    #[arg(long, value_enum)]
    pub topology: Option<Topology>,

    /// Wipe containers, volumes, and /tmp/lore-vps-sim before --up.
    #[arg(long)]
    pub reset: bool,

    /// Reuse existing Docker image and local lore binary.
    #[arg(long = "skip-build")]
    pub skip_build: bool,

    /// Build and run release binaries (lore + container lored/lore-hook).
    #[arg(long)]
    pub release: bool,

    /// With --test, leave containers and /tmp/lore-vps-sim running.
    #[arg(long)]
    pub keep: bool,

    /// Loopback SSH port for single-vps or lore-vps (1..=65535).
    #[arg(
        long,
        env = "LORE_SIM_SSH_PORT",
        default_value_t = 2222,
        value_parser = clap::value_parser!(u16).range(1..)
    )]
    pub port: u16,

    /// Loopback SSH port for git-vps in dual-vps mode (defaults to --port + 1).
    #[arg(
        long = "git-port",
        env = "LORE_SIM_GIT_SSH_PORT",
        value_parser = clap::value_parser!(u16).range(1..)
    )]
    pub git_port: Option<u16>,
}

#[derive(Debug, Args, PartialEq, Eq)]
#[group(required = true, multiple = false)]
pub struct ModeArgs {
    /// Start the selected topology, provision keys & demo.git, print exports.
    #[arg(long)]
    pub up: bool,

    /// Run the fail-fast E2E suite over real OpenSSH.
    #[arg(long)]
    pub test: bool,

    /// Tear down containers, named volumes, networks, and /tmp/lore-vps-sim.
    #[arg(long)]
    pub down: bool,
}

impl Cli {
    pub fn into_mode_and_options(self) -> Result<(SimMode, SimOptions)> {
        let mode = if self.mode.up {
            SimMode::Up
        } else if self.mode.test {
            SimMode::Test
        } else {
            SimMode::Down
        };

        let topology = self.topology.unwrap_or(match mode {
            SimMode::Up => Topology::Single,
            SimMode::Test | SimMode::Down => Topology::All,
        });

        if mode == SimMode::Up && topology == Topology::All {
            bail!("--up requires --topology single or --topology dual");
        }

        let git_port = if matches!(topology, Topology::Dual | Topology::All) {
            let resolved = match self.git_port {
                Some(p) => p,
                None => self.port.checked_add(1).ok_or_else(|| {
                    anyhow::anyhow!(
                        "--port {} overflows when deriving default --git-port; pass --git-port explicitly",
                        self.port
                    )
                })?,
            };
            if resolved == self.port {
                bail!(
                    "--port and --git-port must differ (both were set to {})",
                    self.port
                );
            }
            resolved
        } else {
            self.git_port
                .unwrap_or_else(|| self.port.checked_add(1).unwrap_or(2223))
        };

        let opts = SimOptions {
            topology,
            port: self.port,
            git_port,
            release: self.release,
            skip_build: self.skip_build,
            keep: self.keep,
            reset: self.reset,
        };
        Ok((mode, opts))
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use clap::{CommandFactory, FromArgMatches};

    use super::*;

    fn parse_without_env<I, T>(args: I) -> Result<Cli, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let matches = Cli::command()
            .mut_args(|arg| arg.env(None::<&str>))
            .try_get_matches_from(args)?;
        Cli::from_arg_matches(&matches)
    }

    #[test]
    fn parses_each_mode_with_defaults() {
        let (mode, opts) = parse_without_env(["vps-sim", "--up"])
            .unwrap()
            .into_mode_and_options()
            .unwrap();
        assert_eq!(mode, SimMode::Up);
        assert_eq!(
            opts,
            SimOptions {
                topology: Topology::Single,
                port: 2222,
                git_port: 2223,
                release: false,
                skip_build: false,
                keep: false,
                reset: false,
            }
        );

        let (mode, opts) = parse_without_env(["vps-sim", "--test"])
            .unwrap()
            .into_mode_and_options()
            .unwrap();
        assert_eq!(mode, SimMode::Test);
        assert_eq!(opts.topology, Topology::All);
        assert_eq!(opts.port, 2222);
        assert_eq!(opts.git_port, 2223);

        let (mode, opts) = parse_without_env(["vps-sim", "--down"])
            .unwrap()
            .into_mode_and_options()
            .unwrap();
        assert_eq!(mode, SimMode::Down);
        assert_eq!(opts.topology, Topology::All);
    }

    #[test]
    fn parses_all_options_and_explicit_topology() {
        let (mode, opts) = parse_without_env([
            "vps-sim",
            "--test",
            "--topology",
            "dual",
            "--reset",
            "--skip-build",
            "--release",
            "--keep",
            "--port",
            "2300",
            "--git-port",
            "2400",
        ])
        .unwrap()
        .into_mode_and_options()
        .unwrap();
        assert_eq!(mode, SimMode::Test);
        assert_eq!(
            opts,
            SimOptions {
                topology: Topology::Dual,
                port: 2300,
                git_port: 2400,
                release: true,
                skip_build: true,
                keep: true,
                reset: true,
            }
        );

        let (_, up_dual) = parse_without_env(["vps-sim", "--up", "--topology", "dual"])
            .unwrap()
            .into_mode_and_options()
            .unwrap();
        assert_eq!(up_dual.topology, Topology::Dual);

        let (_, test_single) = parse_without_env(["vps-sim", "--test", "--topology", "single"])
            .unwrap()
            .into_mode_and_options()
            .unwrap();
        assert_eq!(test_single.topology, Topology::Single);
    }

    #[test]
    fn rejects_up_with_topology_all() {
        let err = parse_without_env(["vps-sim", "--up", "--topology", "all"])
            .unwrap()
            .into_mode_and_options()
            .unwrap_err();
        assert!(err.to_string().contains("--up requires --topology single"));
    }

    #[test]
    fn rejects_missing_and_conflicting_modes() {
        assert!(parse_without_env(["vps-sim"]).is_err());
        assert!(parse_without_env(["vps-sim", "--up", "--test"]).is_err());
        assert!(parse_without_env(["vps-sim", "--up", "--down"]).is_err());
        assert!(parse_without_env(["vps-sim", "--test", "--down"]).is_err());
    }

    #[test]
    fn validates_port_bounds_overflow_and_collision() {
        assert!(parse_without_env(["vps-sim", "--up", "--port", "0"]).is_err());
        assert!(parse_without_env(["vps-sim", "--up", "--port", "65536"]).is_err());
        assert!(parse_without_env(["vps-sim", "--up", "--port", "abc"]).is_err());
        assert!(parse_without_env(["vps-sim", "--up", "--git-port", "0"]).is_err());
        assert!(parse_without_env(["vps-sim", "--up", "--git-port", "65536"]).is_err());

        // Single mode allows port 65535 without explicit --git-port.
        let (_, max_single) = parse_without_env(["vps-sim", "--up", "--port", "65535"])
            .unwrap()
            .into_mode_and_options()
            .unwrap();
        assert_eq!(max_single.port, 65535);

        // Dual/all mode rejects port 65535 without explicit --git-port.
        assert!(
            parse_without_env(["vps-sim", "--test", "--topology", "dual", "--port", "65535"])
                .unwrap()
                .into_mode_and_options()
                .is_err()
        );
        let (_, ok_dual) = parse_without_env([
            "vps-sim",
            "--test",
            "--topology",
            "dual",
            "--port",
            "65535",
            "--git-port",
            "2223",
        ])
        .unwrap()
        .into_mode_and_options()
        .unwrap();
        assert_eq!(ok_dual.port, 65535);
        assert_eq!(ok_dual.git_port, 2223);

        // Dual/all mode rejects identical ports.
        assert!(
            parse_without_env([
                "vps-sim",
                "--test",
                "--topology",
                "dual",
                "--port",
                "2222",
                "--git-port",
                "2222",
            ])
            .unwrap()
            .into_mode_and_options()
            .is_err()
        );
    }

    #[test]
    fn binds_expected_env_vars() {
        let cmd = Cli::command();
        let port_arg = cmd
            .get_arguments()
            .find(|a| a.get_id().as_str() == "port")
            .expect("missing CLI arg 'port'");
        assert_eq!(port_arg.get_env(), Some(OsStr::new("LORE_SIM_SSH_PORT")));

        let git_port_arg = cmd
            .get_arguments()
            .find(|a| a.get_id().as_str() == "git_port")
            .expect("missing CLI arg 'git_port'");
        assert_eq!(
            git_port_arg.get_env(),
            Some(OsStr::new("LORE_SIM_GIT_SSH_PORT"))
        );
    }
}
