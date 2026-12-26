//! Ephemeral filesystem paths, repository discovery, and POSIX helpers.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub const COMPOSE_PROJECT: &str = "lore-sim";
pub const COMPOSE_PROFILE_SINGLE: &str = "single-vps";
pub const COMPOSE_PROFILE_DUAL: &str = "dual-vps";
pub const SERVICE_SINGLE: &str = "single-vps";
pub const SERVICE_LORE_VPS: &str = "lore-vps";
pub const SERVICE_GIT_VPS: &str = "git-vps";

pub const DEFAULT_SIM_DIR: &str = "/tmp/lore-vps-sim";
pub const REMOTE_DB: &str = "/var/lib/lore/lore.db";
pub const REMOTE_REPOS_DIR: &str = "/srv/git";
pub const REMOTE_DEMO_BARE: &str = "/srv/git/demo.git";
pub const REMOTE_LORE_HOST: &str = "lore-vps";
pub const REMOTE_HOOK_KEY_PATH: &str = "/etc/lore-hook/id_ed25519";
pub const REMOTE_HOOK_SSH_CONFIG_PATH: &str = "/etc/lore-hook/ssh_config";
pub const REMOTE_GIT_KNOWN_HOSTS_PATH: &str = "/home/git/.ssh/known_hosts";

#[derive(Debug, Clone)]
pub struct SimPaths {
    pub sim_dir: PathBuf,
    pub keys_dir: PathBuf,
    pub known_hosts: PathBuf,
    pub ssh_config: PathBuf,
    pub empty_config: PathBuf,
    pub work_dir: PathBuf,
    pub demo_work_dir: PathBuf,
    pub outside_work_dir: PathBuf,
}

impl SimPaths {
    pub fn new(sim_dir: PathBuf) -> Self {
        let keys_dir = sim_dir.join("keys");
        let known_hosts = sim_dir.join("known_hosts");
        let ssh_config = sim_dir.join("ssh_config");
        let empty_config = sim_dir.join("empty-config.toml");
        let work_dir = sim_dir.join("work");
        let demo_work_dir = work_dir.join("demo");
        let outside_work_dir = work_dir.join("outside");
        Self {
            sim_dir,
            keys_dir,
            known_hosts,
            ssh_config,
            empty_config,
            work_dir,
            demo_work_dir,
            outside_work_dir,
        }
    }

    pub fn key_path(&self, name: &str) -> PathBuf {
        self.keys_dir.join(format!("{name}_ed25519"))
    }
}

#[derive(Debug, Clone)]
pub struct SimContext {
    pub repo_root: PathBuf,
    pub compose_file: PathBuf,
    pub paths: SimPaths,
}

impl SimContext {
    pub fn discover() -> Result<Self> {
        let repo_root = discover_repo_root()?;
        let compose_file = repo_root.join("docker").join("docker-compose.yml");
        Ok(Self {
            repo_root,
            compose_file,
            paths: SimPaths::new(PathBuf::from(DEFAULT_SIM_DIR)),
        })
    }
}

fn discover_repo_root() -> Result<PathBuf> {
    if let Some(root) = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        && root.join("docker").join("docker-compose.yml").is_file()
    {
        return Ok(root.to_path_buf());
    }

    let cwd = std::env::current_dir().context("resolve current working directory")?;
    for dir in cwd.ancestors() {
        if dir.join("docker").join("docker-compose.yml").is_file()
            && dir.join("Cargo.toml").is_file()
        {
            return Ok(dir.to_path_buf());
        }
    }

    bail!("could not locate repository root containing docker/docker-compose.yml")
}

/// Quotes a string as a single POSIX shell argument.
pub fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(unix)]
pub fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .permissions();
    perms.set_mode(mode);
    std::fs::set_permissions(path, perms)
        .with_context(|| format!("chmod {mode:o} {}", path.display()))
}

#[cfg(not(unix))]
pub fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}
