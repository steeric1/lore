//! Local Git working-tree context detection.
//!
//! Derives `repo_name` from `git remote get-url origin` (stripping trailing `.git` and taking
//! the final path segment), falling back to the top-level directory name when no `origin`
//! remote exists. Detached `HEAD` yields `branch: None`; unborn repositories (zero commits)
//! preserve the branch via `symbolic-ref --short HEAD` while leaving `short_sha`/`full_sha`
//! as `None`.

use std::path::{Path, PathBuf};
use std::process::Command;

use lore_protocol::validate_repo_name;

/// Git metadata detected for the current local working tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitContext {
    pub repo_root: PathBuf,
    pub repo_name: String,
    pub branch: Option<String>,
    pub short_sha: Option<String>,
    pub full_sha: Option<String>,
}

/// Extracts and validates a repository name from a Git remote URL or path.
pub fn extract_repo_name_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }

    // Take the segment after the last '/' or ':' (handles ssh://, https://, git@host:org/repo.git).
    let segment = trimmed.rsplit(['/', ':']).next()?;
    let without_ext = segment.strip_suffix(".git").unwrap_or(segment);
    validate_repo_name(without_ext).ok()
}

fn run_git_stdout(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Source used to derive [`GitContext::repo_name`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoNameSource {
    OriginRemote,
    DirectoryFallback,
}

impl RepoNameSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::OriginRemote => "origin",
            Self::DirectoryFallback => "dir fallback",
        }
    }
}

/// Source that supplied the active `allowed_origin_hosts` policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OriginPolicySource {
    Server,
    Client,
}

impl OriginPolicySource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Client => "client",
        }
    }
}

/// Parsed host and transport kind from a Git remote URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRemoteOrigin {
    pub host: String,
    pub is_ssh: bool,
}

/// Describes a local Git repository ignored by `allowed_origin_hosts` auto-detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgnoredGitRepo {
    pub repo_name: String,
    pub origin_host: Option<String>,
    pub canonical_host: Option<String>,
    pub source: OriginPolicySource,
}

impl IgnoredGitRepo {
    /// Human-readable description of the mismatched origin host for logs and errors.
    pub fn describe_origin(&self) -> String {
        match (&self.origin_host, &self.canonical_host) {
            (Some(raw), Some(canon)) if canon != raw => {
                format!("origin host '{raw}' (resolved '{canon}')")
            }
            (Some(raw), _) => format!("origin host '{raw}'"),
            (None, _) => "no origin remote".to_string(),
        }
    }

    pub fn format_ignored_log(&self) -> String {
        format!(
            "ignored local repo '{}' ({} not in {} allowed_origin_hosts) -> All Repos",
            self.repo_name,
            self.describe_origin(),
            self.source.label()
        )
    }

    pub fn format_new_error(&self) -> String {
        format!(
            "local Git repo '{}' ({}) is not in {} allowed_origin_hosts; pass --repo <name> to target a repository explicitly",
            self.repo_name,
            self.describe_origin(),
            self.source.label()
        )
    }
}

/// Normalizes configured origin hosts: trims whitespace, lowercases, drops empty entries,
/// and deduplicates while preserving first-seen order.
pub fn normalize_origin_hosts<I, S>(hosts: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    for raw in hosts {
        let host = raw.as_ref().trim().to_ascii_lowercase();
        if !host.is_empty() && !out.contains(&host) {
            out.push(host);
        }
    }
    out
}

fn parse_authority_host(authority: &str) -> Option<String> {
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, rest)| rest);
    let host = if let Some(after_open) = host_port.strip_prefix('[') {
        let (ipv6, _rest) = after_open.split_once(']')?;
        ipv6
    } else if let Some((h, port)) = host_port.rsplit_once(':') {
        if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
            h
        } else {
            host_port
        }
    } else {
        host_port
    };
    let normalized = host.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

/// Parses the host and SSH transport flag from a Git remote URL.
///
/// Supports `ssh://`, `git+ssh://`, `https://`, `http://`, `git://`, and SCP-style
/// `[user@]host:path` remotes. Returns `None` for local paths and `file://` URLs.
pub fn parse_remote_origin(url: &str) -> Option<ParsedRemoteOrigin> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some((scheme_raw, rest)) = trimmed.split_once("://") {
        let scheme = scheme_raw.to_ascii_lowercase();
        if scheme == "file" {
            return None;
        }
        let authority = rest.split(['/', '?', '#']).next()?;
        let host = parse_authority_host(authority)?;
        let is_ssh = matches!(scheme.as_str(), "ssh" | "git+ssh");
        return Some(ParsedRemoteOrigin { host, is_ssh });
    }

    // Reject local filesystem paths (Unix absolute/relative/home and Windows drive letters).
    if trimmed.starts_with('/')
        || trimmed.starts_with("./")
        || trimmed.starts_with("../")
        || trimmed.starts_with('~')
    {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return None;
    }

    // SCP-style remote: `[user@]host:path` where `:` precedes any `/`.
    let colon_idx = trimmed.find(':')?;
    if trimmed[..colon_idx].contains('/') {
        return None;
    }
    let host_part = &trimmed[..colon_idx];
    let host = parse_authority_host(host_part)?;
    Some(ParsedRemoteOrigin { host, is_ssh: true })
}

/// Convenience helper returning just the lowercased host from a Git remote URL.
pub fn extract_remote_host_from_url(url: &str) -> Option<String> {
    parse_remote_origin(url).map(|p| p.host)
}

/// Resolves an SSH host alias to its configured `hostname` via offline `ssh -G`.
///
/// Never opens a network connection; returns `None` if `ssh` fails or the resolved hostname
/// matches `host_alias`.
pub fn resolve_ssh_canonical_host(host_alias: &str, ssh_config: Option<&Path>) -> Option<String> {
    let alias = host_alias.trim();
    if alias.is_empty()
        || alias.starts_with('-')
        || alias.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }

    let mut cmd = Command::new("ssh");
    cmd.arg("-G");
    if let Some(config_path) = ssh_config {
        cmd.arg("-F").arg(config_path);
    }
    cmd.arg(alias);

    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    for line in stdout.lines() {
        if let Some((key, value)) = line.split_once(char::is_whitespace)
            && key.eq_ignore_ascii_case("hostname")
        {
            let resolved = value.trim().to_ascii_lowercase();
            if !resolved.is_empty() && resolved != alias.to_ascii_lowercase() {
                return Some(resolved);
            }
            return None;
        }
    }
    None
}

/// Returns `true` when `allowed_hosts` is empty or matches either the raw or canonical host.
pub fn origin_matches_allowed_hosts(
    raw_host: Option<&str>,
    canonical_host: Option<&str>,
    allowed_hosts: &[String],
) -> bool {
    if allowed_hosts.is_empty() {
        return true;
    }
    let matches_host = |candidate: Option<&str>| {
        candidate.is_some_and(|h| {
            let norm = h.trim().to_ascii_lowercase();
            !norm.is_empty() && allowed_hosts.iter().any(|allowed| allowed == &norm)
        })
    };
    matches_host(raw_host) || matches_host(canonical_host)
}

/// Parses the raw origin host and (for SSH/SCP remotes) resolves any SSH config `HostName`.
pub fn resolve_candidate_origin_hosts(
    origin_url: Option<&str>,
    ssh_config: Option<&Path>,
) -> (Option<String>, Option<String>) {
    let Some(parsed) = origin_url.and_then(parse_remote_origin) else {
        return (None, None);
    };
    let canonical = if parsed.is_ssh {
        resolve_ssh_canonical_host(&parsed.host, ssh_config)
    } else {
        None
    };
    (Some(parsed.host), canonical)
}

/// Filters a detected local Git context against `allowed_hosts`.
///
/// Direct matches on the raw origin host skip invoking `ssh -G`. Non-matching SSH/SCP remotes
/// invoke offline `ssh -G` to check the resolved `HostName` alias target.
pub fn filter_detected_git_context(
    detected: Option<DetectedGitContext>,
    allowed_hosts: &[String],
    source: OriginPolicySource,
    ssh_config: Option<&Path>,
) -> (Option<DetectedGitContext>, Option<IgnoredGitRepo>) {
    let Some(det) = detected else {
        return (None, None);
    };
    if allowed_hosts.is_empty() {
        return (Some(det), None);
    }

    let raw_host = det.origin_host.as_deref();
    if origin_matches_allowed_hosts(raw_host, None, allowed_hosts) {
        return (Some(det), None);
    }

    let canonical_host = det
        .origin_url
        .as_deref()
        .and_then(parse_remote_origin)
        .filter(|parsed| parsed.is_ssh)
        .and_then(|parsed| resolve_ssh_canonical_host(&parsed.host, ssh_config));

    if origin_matches_allowed_hosts(raw_host, canonical_host.as_deref(), allowed_hosts) {
        return (Some(det), None);
    }

    let ignored = IgnoredGitRepo {
        repo_name: det.context.repo_name,
        origin_host: det.origin_host,
        canonical_host,
        source,
    };
    (None, Some(ignored))
}

/// Detected Git context paired with diagnostic metadata for verbose logging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedGitContext {
    pub context: GitContext,
    pub repo_name_source: RepoNameSource,
    pub origin_url: Option<String>,
    pub origin_host: Option<String>,
}

impl DetectedGitContext {
    pub fn summary_line(&self) -> String {
        let branch = self.context.branch.as_deref().unwrap_or("(detached)");
        let sha = self.context.short_sha.as_deref().unwrap_or("(unborn)");
        format!(
            "repo={} ({}) branch={} sha={} root={}",
            self.context.repo_name,
            self.repo_name_source.label(),
            branch,
            sha,
            self.context.repo_root.display()
        )
    }
}

/// Detects Git context for `cwd` along with repo-name source diagnostics.
pub fn detect_git_context_verbose(cwd: &Path) -> Option<DetectedGitContext> {
    let root_str = run_git_stdout(cwd, &["rev-parse", "--show-toplevel"])?;
    let repo_root = PathBuf::from(root_str);

    let origin_url = run_git_stdout(&repo_root, &["remote", "get-url", "origin"]);
    let origin_host = origin_url.as_deref().and_then(extract_remote_host_from_url);

    let (repo_name, repo_name_source) =
        match origin_url.as_deref().and_then(extract_repo_name_from_url) {
            Some(name) => (name, RepoNameSource::OriginRemote),
            None => {
                let dir_name = repo_root.file_name()?.to_str()?;
                let stripped = dir_name.strip_suffix(".git").unwrap_or(dir_name);
                let name = validate_repo_name(stripped).ok()?;
                (name, RepoNameSource::DirectoryFallback)
            }
        };

    let branch = match run_git_stdout(&repo_root, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        Some(name) if name == "HEAD" => None,
        Some(name) => Some(name),
        // Unborn repo (no commits yet): fall back to symbolic-ref.
        None => run_git_stdout(&repo_root, &["symbolic-ref", "--short", "HEAD"]),
    };

    let short_sha = run_git_stdout(&repo_root, &["rev-parse", "--short=12", "HEAD"]);
    let full_sha = run_git_stdout(&repo_root, &["rev-parse", "--verify", "HEAD^{commit}"]);

    Some(DetectedGitContext {
        context: GitContext {
            repo_root,
            repo_name,
            branch,
            short_sha,
            full_sha,
        },
        repo_name_source,
        origin_url,
        origin_host,
    })
}

/// Detects Git context for `cwd`, returning `None` outside any Git working tree.
pub fn detect_git_context(cwd: &Path) -> Option<GitContext> {
    detect_git_context_verbose(cwd).map(|d| d.context)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn extract_repo_name_from_urls() {
        assert_eq!(
            extract_repo_name_from_url("ssh://vps/srv/git/billing.git"),
            Some("billing".to_string())
        );
        assert_eq!(
            extract_repo_name_from_url("https://example.com/org/core-api.git/"),
            Some("core-api".to_string())
        );
        assert_eq!(
            extract_repo_name_from_url("git@vps.example.com:team/payments.git"),
            Some("payments".to_string())
        );
        assert_eq!(
            extract_repo_name_from_url("git@vps.example.com:solo"),
            Some("solo".to_string())
        );
        assert_eq!(
            extract_repo_name_from_url("/srv/git/lore_v2.git"),
            Some("lore_v2".to_string())
        );
        assert_eq!(extract_repo_name_from_url(""), None);
        assert_eq!(extract_repo_name_from_url("   "), None);
    }

    #[test]
    fn detect_git_context_states() {
        let outside = TempDir::new().unwrap();
        assert!(detect_git_context(outside.path()).is_none());

        let repo_parent = TempDir::new().unwrap();
        let repo_dir = repo_parent.path().join("my-service");
        std::fs::create_dir(&repo_dir).unwrap();
        git(&repo_dir, &["init"]);

        // Unborn repo without origin remote.
        let unborn_det = detect_git_context_verbose(&repo_dir).expect("unborn context");
        assert_eq!(
            unborn_det.repo_name_source,
            RepoNameSource::DirectoryFallback
        );
        assert!(unborn_det.summary_line().contains("dir fallback"));
        assert!(unborn_det.summary_line().contains("(unborn)"));
        let unborn = unborn_det.context;
        assert_eq!(unborn.repo_name, "my-service");
        assert_eq!(unborn.branch.as_deref(), Some("main"));
        assert_eq!(unborn.short_sha, None);
        assert_eq!(unborn.full_sha, None);

        // With commit and origin remote.
        std::fs::write(repo_dir.join("README.md"), "hello\n").unwrap();
        git(&repo_dir, &["add", "README.md"]);
        git(&repo_dir, &["commit", "-m", "init"]);
        git(
            &repo_dir,
            &["remote", "add", "origin", "ssh://vps/srv/git/billing.git"],
        );

        let nested = repo_dir.join("sub").join("dir");
        std::fs::create_dir_all(&nested).unwrap();
        let ctx_det = detect_git_context_verbose(&nested).expect("committed context");
        assert_eq!(ctx_det.repo_name_source, RepoNameSource::OriginRemote);
        assert!(ctx_det.summary_line().contains("repo=billing (origin)"));
        let ctx = ctx_det.context;
        assert_eq!(ctx.repo_name, "billing");
        assert_eq!(ctx.branch.as_deref(), Some("main"));
        assert!(ctx.short_sha.as_deref().is_some_and(|s| s.len() >= 7));
        assert!(ctx.full_sha.as_deref().is_some_and(|s| s.len() == 40));

        // Detached HEAD yields branch: None.
        let full_sha = ctx.full_sha.unwrap();
        git(&repo_dir, &["checkout", "--detach", &full_sha]);
        let detached = detect_git_context(&repo_dir).expect("detached context");
        assert_eq!(detached.branch, None);
        assert_eq!(detached.full_sha.as_deref(), Some(full_sha.as_str()));
    }

    #[test]
    fn parse_remote_origin_handles_schemes_scp_ipv6_and_local_paths() {
        assert_eq!(
            parse_remote_origin("ssh://git@Git-VPS.Example.com:2222/srv/git/billing.git"),
            Some(ParsedRemoteOrigin {
                host: "git-vps.example.com".to_string(),
                is_ssh: true,
            })
        );
        assert_eq!(
            parse_remote_origin("git+ssh://alice@code.corp/team/app.git"),
            Some(ParsedRemoteOrigin {
                host: "code.corp".to_string(),
                is_ssh: true,
            })
        );
        assert_eq!(
            parse_remote_origin("ssh://git@[::1]:2222/srv/git/billing.git"),
            Some(ParsedRemoteOrigin {
                host: "::1".to_string(),
                is_ssh: true,
            })
        );
        assert_eq!(
            parse_remote_origin("https://github.com/BurntSushi/ripgrep.git"),
            Some(ParsedRemoteOrigin {
                host: "github.com".to_string(),
                is_ssh: false,
            })
        );
        assert_eq!(
            parse_remote_origin("http://localhost:8080/org/repo.git"),
            Some(ParsedRemoteOrigin {
                host: "localhost".to_string(),
                is_ssh: false,
            })
        );
        assert_eq!(
            parse_remote_origin("git://git.example.com/repo.git"),
            Some(ParsedRemoteOrigin {
                host: "git.example.com".to_string(),
                is_ssh: false,
            })
        );
        assert_eq!(
            parse_remote_origin("git@git-vps.example.com:team/billing.git"),
            Some(ParsedRemoteOrigin {
                host: "git-vps.example.com".to_string(),
                is_ssh: true,
            })
        );
        assert_eq!(
            parse_remote_origin("mygit:billing.git"),
            Some(ParsedRemoteOrigin {
                host: "mygit".to_string(),
                is_ssh: true,
            })
        );
        assert_eq!(parse_remote_origin("file:///srv/git/billing.git"), None);
        assert_eq!(parse_remote_origin("/srv/git/billing.git"), None);
        assert_eq!(parse_remote_origin("./billing.git"), None);
        assert_eq!(parse_remote_origin("../billing.git"), None);
        assert_eq!(parse_remote_origin("~/billing.git"), None);
        assert_eq!(parse_remote_origin("C:\\repos\\billing.git"), None);
        assert_eq!(parse_remote_origin("C:/repos/billing.git"), None);
        assert_eq!(parse_remote_origin(""), None);
    }

    #[test]
    fn origin_matches_and_normalize_hosts() {
        let allowed = normalize_origin_hosts([" Git-VPS.Example.com ", "", "git-vps.example.com"]);
        assert_eq!(allowed, vec!["git-vps.example.com"]);

        assert!(origin_matches_allowed_hosts(Some("github.com"), None, &[]));
        assert!(origin_matches_allowed_hosts(
            Some("GIT-VPS.EXAMPLE.COM"),
            None,
            &allowed
        ));
        assert!(origin_matches_allowed_hosts(
            Some("mygit"),
            Some("git-vps.example.com"),
            &allowed
        ));
        assert!(!origin_matches_allowed_hosts(
            Some("github.com"),
            None,
            &allowed
        ));
        assert!(!origin_matches_allowed_hosts(None, None, &allowed));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_ssh_canonical_host_reads_temp_ssh_config() {
        let dir = TempDir::new().unwrap();
        let cfg = dir.path().join("ssh_config");
        std::fs::write(
            &cfg,
            "Host mygit\n  HostName Git-VPS.Example.com\n  User git\n",
        )
        .unwrap();

        let resolved = resolve_ssh_canonical_host("mygit", Some(&cfg));
        assert_eq!(resolved.as_deref(), Some("git-vps.example.com"));

        // Non-aliased host returns None.
        assert_eq!(
            resolve_ssh_canonical_host("plain.example", Some(&cfg)),
            None
        );

        // Option-like alias is rejected without invoking ssh.
        assert_eq!(
            resolve_ssh_canonical_host("-oProxyCommand=id", Some(&cfg)),
            None
        );

        // Filtering accepts the alias when canonical HostName matches allowed_origin_hosts.
        let det = DetectedGitContext {
            context: GitContext {
                repo_root: dir.path().to_path_buf(),
                repo_name: "billing".to_string(),
                branch: Some("main".to_string()),
                short_sha: Some("abcdef123456".to_string()),
                full_sha: None,
            },
            repo_name_source: RepoNameSource::OriginRemote,
            origin_url: Some("mygit:/srv/git/billing.git".to_string()),
            origin_host: Some("mygit".to_string()),
        };
        let allowed = vec!["git-vps.example.com".to_string()];
        let (kept, ignored) = filter_detected_git_context(
            Some(det),
            &allowed,
            OriginPolicySource::Server,
            Some(&cfg),
        );
        assert!(kept.is_some());
        assert!(ignored.is_none());
    }
}
