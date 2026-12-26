//! `clap` v4 command-line definition for `vps-sim`.

use clap::{Args, Parser};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimMode {
    Up,
    Test,
    Down,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimOptions {
    pub port: u16,
    pub release: bool,
    pub skip_build: bool,
    pub keep: bool,
    pub reset: bool,
}

#[derive(Debug, Parser, PartialEq, Eq)]
#[command(
    name = "vps-sim",
    about = "Docker single-VPS simulator (OpenSSH + lored + bare Git + post-receive hook)",
    long_about = "Docker single-VPS simulator (OpenSSH + lored + bare Git + post-receive hook)\n\
                  with a Rust harness using lore-protocol directly. All ephemeral keys, SSH\n\
                  configs, known_hosts, and cloned repos live strictly under /tmp/lore-vps-sim."
)]
pub struct Cli {
    #[command(flatten)]
    pub mode: ModeArgs,

    /// Wipe containers, volumes, and /tmp/lore-vps-sim before --up.
    #[arg(long)]
    pub reset: bool,

    /// Reuse existing Docker image and local lore binary.
    #[arg(long = "skip-build")]
    pub skip_build: bool,

    /// Build and run release binaries (lore + container lored).
    #[arg(long)]
    pub release: bool,

    /// With --test, leave containers and /tmp/lore-vps-sim running.
    #[arg(long)]
    pub keep: bool,

    /// Loopback SSH port (1..=65535).
    #[arg(
        long,
        env = "LORE_SIM_SSH_PORT",
        default_value_t = 2222,
        value_parser = clap::value_parser!(u16).range(1..)
    )]
    pub port: u16,
}

#[derive(Debug, Args, PartialEq, Eq)]
#[group(required = true, multiple = false)]
pub struct ModeArgs {
    /// Start single-vps, provision keys & demo.git, print exports.
    #[arg(long)]
    pub up: bool,

    /// Run the fail-fast E2E suite over real OpenSSH.
    #[arg(long)]
    pub test: bool,

    /// Tear down containers, named volumes, and /tmp/lore-vps-sim.
    #[arg(long)]
    pub down: bool,
}

impl Cli {
    pub fn into_mode_and_options(self) -> (SimMode, SimOptions) {
        let mode = if self.mode.up {
            SimMode::Up
        } else if self.mode.test {
            SimMode::Test
        } else {
            SimMode::Down
        };
        let opts = SimOptions {
            port: self.port,
            release: self.release,
            skip_build: self.skip_build,
            keep: self.keep,
            reset: self.reset,
        };
        (mode, opts)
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
            .into_mode_and_options();
        assert_eq!(mode, SimMode::Up);
        assert_eq!(
            opts,
            SimOptions {
                port: 2222,
                release: false,
                skip_build: false,
                keep: false,
                reset: false,
            }
        );

        let (mode, _) = parse_without_env(["vps-sim", "--test"])
            .unwrap()
            .into_mode_and_options();
        assert_eq!(mode, SimMode::Test);

        let (mode, _) = parse_without_env(["vps-sim", "--down"])
            .unwrap()
            .into_mode_and_options();
        assert_eq!(mode, SimMode::Down);
    }

    #[test]
    fn parses_all_options() {
        let (mode, opts) = parse_without_env([
            "vps-sim",
            "--test",
            "--reset",
            "--skip-build",
            "--release",
            "--keep",
            "--port",
            "2223",
        ])
        .unwrap()
        .into_mode_and_options();
        assert_eq!(mode, SimMode::Test);
        assert_eq!(
            opts,
            SimOptions {
                port: 2223,
                release: true,
                skip_build: true,
                keep: true,
                reset: true,
            }
        );
    }

    #[test]
    fn rejects_missing_and_conflicting_modes() {
        assert!(parse_without_env(["vps-sim"]).is_err());
        assert!(parse_without_env(["vps-sim", "--up", "--test"]).is_err());
        assert!(parse_without_env(["vps-sim", "--up", "--down"]).is_err());
        assert!(parse_without_env(["vps-sim", "--test", "--down"]).is_err());
    }

    #[test]
    fn validates_port_bounds() {
        assert!(parse_without_env(["vps-sim", "--up", "--port", "0"]).is_err());
        assert!(parse_without_env(["vps-sim", "--up", "--port", "65536"]).is_err());
        assert!(parse_without_env(["vps-sim", "--up", "--port", "abc"]).is_err());

        let (_, min_opts) = parse_without_env(["vps-sim", "--up", "--port", "1"])
            .unwrap()
            .into_mode_and_options();
        assert_eq!(min_opts.port, 1);

        let (_, max_opts) = parse_without_env(["vps-sim", "--up", "--port", "65535"])
            .unwrap()
            .into_mode_and_options();
        assert_eq!(max_opts.port, 65535);
    }

    #[test]
    fn binds_expected_env_vars() {
        let cmd = Cli::command();
        let port_arg = cmd
            .get_arguments()
            .find(|a| a.get_id().as_str() == "port")
            .expect("missing CLI arg 'port'");
        assert_eq!(port_arg.get_env(), Some(OsStr::new("LORE_SIM_SSH_PORT")));
    }
}
