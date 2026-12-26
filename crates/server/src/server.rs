use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use lore_protocol::{
    ErrorCode, PROTOCOL_VERSION, Request, RequestEnvelope, Response, ResponseEnvelope,
    decode_ndjson_line, encode_ndjson_line, validate_repo_name,
};
use serde::Deserialize;

use crate::db::{Store, compute_since_utc};
use crate::error::ServerError;
use crate::git_ref::resolve_code_refs;

/// Optional on-disk server configuration (`<db_dir>/lored.toml`).
#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ServerFileConfig {
    #[serde(default)]
    pub allowed_origin_hosts: Vec<String>,
}

/// Result of loading optional or explicit `lored.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedServerConfig {
    pub path: PathBuf,
    pub exists: bool,
    pub config: ServerFileConfig,
}

/// Normalizes configured origin hosts: trims whitespace, lowercases, drops empty entries,
/// and deduplicates while preserving first-seen order.
pub fn normalize_allowed_origin_hosts<I, S>(hosts: I) -> Vec<String>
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

/// Returns a warning reason when a normalized `allowed_origin_hosts` entry looks malformed.
///
/// Bare hostnames and IPv4/IPv6 literals (e.g. `git.example.com`, `127.0.0.1`, `::1`) pass.
pub fn validate_origin_host_sanity(host: &str) -> Option<&'static str> {
    if host.contains("://") {
        return Some("contains URL scheme '://' (use bare hostname only)");
    }
    if host.contains('/') {
        return Some("contains path separator '/' (use bare hostname only)");
    }
    if host.contains('*') {
        return Some("contains wildcard '*' (exact hostnames only)");
    }
    if host.chars().any(char::is_whitespace) {
        return Some("contains whitespace");
    }
    if host.starts_with('[') || host.ends_with(']') {
        return Some("contains brackets (omit '[...]' around IPv6 addresses)");
    }
    if let Some((_, port)) = host.split_once(':')
        && !port.contains(':')
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
    {
        return Some("contains ':port' (ports are stripped automatically; use bare hostname only)");
    }
    None
}

/// Returns the default `lored.toml` path alongside `db_path`.
pub fn default_server_config_path(db_path: &Path) -> PathBuf {
    let dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    dir.join("lored.toml")
}

/// Loads and strictly validates `lored.toml` (explicit `--config` or default `<db_dir>/lored.toml`).
///
/// Missing default `<db_dir>/lored.toml` returns `exists = false` with default config;
/// missing explicit config, unreadable file, invalid TOML, or unknown keys return an error.
pub fn load_server_file_config(
    db_path: &Path,
    explicit_config: Option<&Path>,
) -> anyhow::Result<LoadedServerConfig> {
    let path = match explicit_config {
        Some(path) => path.to_path_buf(),
        None => default_server_config_path(db_path),
    };

    match std::fs::read_to_string(&path) {
        Ok(contents) => {
            let config = toml::from_str::<ServerFileConfig>(&contents).map_err(|err| {
                anyhow::anyhow!("invalid server config '{}': {err}", path.display())
            })?;
            Ok(LoadedServerConfig {
                path,
                exists: true,
                config,
            })
        }
        Err(err) if explicit_config.is_none() && err.kind() == std::io::ErrorKind::NotFound => {
            Ok(LoadedServerConfig {
                path,
                exists: false,
                config: ServerFileConfig::default(),
            })
        }
        Err(err) => Err(anyhow::anyhow!(
            "failed to read server config '{}': {err}",
            path.display()
        )),
    }
}

/// Loads `allowed_origin_hosts` from CLI/env overrides or optional `lored.toml`.
///
/// Precedence:
/// 1. Explicit `explicit_config` (`--config` / `LORE_SERVER_CONFIG`) is always read and strictly
///    validated; if `cli_hosts` is `Some(...)`, it overrides the file value (including `""` to clear).
/// 2. Without `explicit_config`, `cli_hosts = Some(...)` overrides `<db_dir>/lored.toml` directly
///    without reading it (including `""` to clear).
/// 3. Otherwise `<db_dir>/lored.toml` is loaded if present (`NotFound` -> empty list; invalid TOML
///    or unknown keys -> error).
pub fn load_allowed_origin_hosts(
    db_path: &Path,
    explicit_config: Option<&Path>,
    cli_hosts: Option<&[String]>,
) -> anyhow::Result<Vec<String>> {
    if let Some(explicit) = explicit_config {
        let loaded = load_server_file_config(db_path, Some(explicit))?;
        return Ok(match cli_hosts {
            Some(hosts) => normalize_allowed_origin_hosts(hosts),
            None => normalize_allowed_origin_hosts(loaded.config.allowed_origin_hosts),
        });
    }

    if let Some(hosts) = cli_hosts {
        return Ok(normalize_allowed_origin_hosts(hosts));
    }

    let loaded = load_server_file_config(db_path, None)?;
    Ok(normalize_allowed_origin_hosts(
        loaded.config.allowed_origin_hosts,
    ))
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub user: String,
    pub repos_dir: Option<PathBuf>,
    pub allowed_origin_hosts: Vec<String>,
}

/// Runs the NDJSON request/response loop until EOF on `reader`.
///
/// Guarantees that only compact `\n`-terminated JSON lines are written to
/// `writer`, flushing immediately after every single line.
pub fn run_session<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    store: &mut Store,
    config: &ServerConfig,
) -> std::io::Result<()> {
    let mut line = String::new();
    let mut handshaked = false;

    loop {
        line.clear();
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let response = match decode_ndjson_line::<RequestEnvelope>(trimmed) {
            Err(err) => {
                let req_id = extract_req_id(trimmed);
                ResponseEnvelope::error(
                    req_id,
                    ErrorCode::InvalidRequest,
                    format!("invalid request JSON: {err}"),
                )
            }
            Ok(env) => dispatch(env, store, config, &mut handshaked),
        };

        let encoded = match encode_ndjson_line(&response) {
            Ok(encoded) => encoded,
            Err(err) => {
                eprintln!("lored: failed to serialize response: {err}");
                let fallback = ResponseEnvelope::error(
                    response.req_id,
                    ErrorCode::InternalError,
                    "internal server error",
                );
                encode_ndjson_line(&fallback).unwrap_or_else(|_| {
                    "{\"req_id\":0,\"type\":\"error\",\"code\":\"internal_error\",\"message\":\"internal server error\"}\n".to_string()
                })
            }
        };

        writer.write_all(encoded.as_bytes())?;
        writer.flush()?;
    }

    Ok(())
}

fn extract_req_id(raw: &str) -> u64 {
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| v.get("req_id").and_then(serde_json::Value::as_u64))
        .unwrap_or(0)
}

fn dispatch(
    env: RequestEnvelope,
    store: &mut Store,
    config: &ServerConfig,
    handshaked: &mut bool,
) -> ResponseEnvelope {
    let req_id = env.req_id;

    if let Request::Hello { protocol_version } = env.payload {
        if protocol_version != PROTOCOL_VERSION {
            return ResponseEnvelope::error(
                req_id,
                ErrorCode::VersionMismatch,
                format!(
                    "protocol version mismatch: client={protocol_version}, server={PROTOCOL_VERSION}"
                ),
            );
        }
        *handshaked = true;
        return ResponseEnvelope::new(
            req_id,
            Response::HelloOk {
                server_version: PROTOCOL_VERSION,
                user: config.user.clone(),
                allowed_origin_hosts: config.allowed_origin_hosts.clone(),
            },
        );
    }

    if !*handshaked {
        return ResponseEnvelope::error(
            req_id,
            ErrorCode::InvalidRequest,
            "hello handshake required before sending requests",
        );
    }

    match handle_request(env.payload, store, config) {
        Ok(payload) => ResponseEnvelope::new(req_id, payload),
        Err(err) => {
            if err.is_internal() {
                eprintln!("lored: internal error handling req_id={req_id}: {err}");
            }
            ResponseEnvelope::error(req_id, err.error_code(), err.client_message())
        }
    }
}

fn handle_request(
    req: Request,
    store: &mut Store,
    config: &ServerConfig,
) -> Result<Response, ServerError> {
    let repos_dir = config.repos_dir.as_deref();
    let user = &config.user;

    match req {
        Request::Hello { .. } => unreachable!("handled in dispatch"),
        Request::ListRepos {} => Ok(Response::Repos {
            repos: store.list_repos()?,
        }),
        Request::ListItems { filter } => Ok(Response::Items {
            items: store.list_items(&filter)?,
        }),
        Request::GetItem { id } => Ok(Response::ItemDetail {
            detail: store.get_item(id)?,
        }),
        Request::CreateItem {
            repo,
            kind,
            title,
            body,
            branch,
            commit_sha,
            tags,
            code_refs,
        } => {
            let safe_repo = validate_repo_name(&repo)?;
            let resolved_refs = resolve_code_refs(repos_dir, &safe_repo, &code_refs)?;
            let detail = store.create_item(
                user,
                &safe_repo,
                kind,
                &title,
                &body,
                branch.as_deref(),
                commit_sha.as_deref(),
                &tags,
                &resolved_refs,
            )?;
            Ok(Response::ItemDetail { detail })
        }
        Request::UpdateItem {
            id,
            title,
            body,
            kind,
            code_refs,
        } => {
            let (repo, author) = store.get_item_repo_and_author(id)?;
            if author != *user {
                return Err(ServerError::Forbidden(format!(
                    "only the author ('{author}') may edit item #{id}"
                )));
            }
            let resolved_refs = match code_refs {
                Some(inputs) => Some(resolve_code_refs(repos_dir, &repo, &inputs)?),
                None => None,
            };
            let detail = store.update_item(
                user,
                id,
                title.as_deref(),
                body.as_deref(),
                kind,
                resolved_refs.as_deref(),
            )?;
            Ok(Response::ItemDetail { detail })
        }
        Request::DeleteItem { id } => Ok(Response::Deleted {
            id: store.delete_item(user, id)?,
        }),
        Request::SetItemStatus { id, status } => Ok(Response::ItemDetail {
            detail: store.set_item_status(id, status)?,
        }),
        Request::SetItemPinned { id, pinned } => Ok(Response::ItemDetail {
            detail: store.set_item_pinned(id, pinned)?,
        }),
        Request::SetItemTags { id, tags } => Ok(Response::ItemDetail {
            detail: store.set_item_tags(id, &tags)?,
        }),
        Request::AddComment {
            item_id,
            body,
            code_refs,
        } => {
            let (repo, _author) = store.get_item_repo_and_author(item_id)?;
            let resolved_refs = resolve_code_refs(repos_dir, &repo, &code_refs)?;
            let comment = store.add_comment(user, item_id, &body, &resolved_refs)?;
            Ok(Response::CommentDetail { comment })
        }
        Request::UpdateComment {
            id,
            body,
            code_refs,
        } => {
            let (_item_id, repo, author) = store.get_comment_item_repo_and_author(id)?;
            if author != *user {
                return Err(ServerError::Forbidden(format!(
                    "only the author ('{author}') may edit comment #{id}"
                )));
            }
            let resolved_refs = match code_refs {
                Some(inputs) => Some(resolve_code_refs(repos_dir, &repo, &inputs)?),
                None => None,
            };
            let comment = store.update_comment(user, id, &body, resolved_refs.as_deref())?;
            Ok(Response::CommentDetail { comment })
        }
        Request::DeleteComment { id } => Ok(Response::Deleted {
            id: store.delete_comment(user, id)?,
        }),
        Request::Digest { since_secs, repo } => {
            let since_utc = compute_since_utc(since_secs)?;
            Ok(Response::Digest {
                report: store.digest(&since_utc, repo.as_deref())?,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn load_allowed_origin_hosts_precedence_and_validation() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("lore.db");
        let default_cfg = dir.path().join("lored.toml");

        // Missing default lored.toml -> empty list.
        assert_eq!(
            load_allowed_origin_hosts(&db, None, None).unwrap(),
            Vec::<String>::new()
        );

        // Valid default lored.toml -> normalized hosts.
        std::fs::write(
            &default_cfg,
            "allowed_origin_hosts = [\" Git.Example.com \", \"\", \"git.example.com\"]\n",
        )
        .unwrap();
        assert_eq!(
            load_allowed_origin_hosts(&db, None, None).unwrap(),
            vec!["git.example.com".to_string()]
        );

        // Non-empty default lored.toml + explicit empty CLI override -> clears policy.
        let empty_override = vec![String::new()];
        assert_eq!(
            load_allowed_origin_hosts(&db, None, Some(&empty_override)).unwrap(),
            Vec::<String>::new()
        );

        // Unknown key in default lored.toml -> error when read.
        std::fs::write(&default_cfg, "allowed_origin_host = [\"x\"]\n").unwrap();
        let unknown_err = load_allowed_origin_hosts(&db, None, None)
            .unwrap_err()
            .to_string();
        assert!(unknown_err.contains("unknown field"), "{unknown_err}");

        // Broken default lored.toml + CLI override (no explicit --config) -> skips implicit file.
        std::fs::write(&default_cfg, "allowed_origin_hosts = [broken").unwrap();
        assert!(load_allowed_origin_hosts(&db, None, None).is_err());
        let cli_override = vec![" Cli.Corp ".to_string()];
        assert_eq!(
            load_allowed_origin_hosts(&db, None, Some(&cli_override)).unwrap(),
            vec!["cli.corp".to_string()]
        );

        // Explicit --config missing or invalid ALWAYS fails even with CLI override.
        let missing = dir.path().join("missing.toml");
        assert!(load_allowed_origin_hosts(&db, Some(&missing), Some(&cli_override)).is_err());
        assert!(load_allowed_origin_hosts(&db, Some(&default_cfg), Some(&cli_override)).is_err());

        // Valid explicit --config + CLI override (non-empty and empty).
        let explicit = dir.path().join("custom.toml");
        std::fs::write(&explicit, "allowed_origin_hosts = [\"file.corp\"]\n").unwrap();
        assert_eq!(
            load_allowed_origin_hosts(&db, Some(&explicit), None).unwrap(),
            vec!["file.corp".to_string()]
        );
        assert_eq!(
            load_allowed_origin_hosts(&db, Some(&explicit), Some(&cli_override)).unwrap(),
            vec!["cli.corp".to_string()]
        );
        assert_eq!(
            load_allowed_origin_hosts(&db, Some(&explicit), Some(&empty_override)).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn validate_origin_host_sanity_accepts_bare_hosts_and_ipv6() {
        for ok in ["git.example.com", "127.0.0.1", "::1", "2001:db8::1"] {
            assert_eq!(validate_origin_host_sanity(ok), None, "host={ok}");
        }
        for bad in [
            "https://git.example.com",
            "git.example.com/org",
            "*.example.com",
            "git.example.com:2222",
            "[::1]",
            "git example.com",
        ] {
            assert!(
                validate_origin_host_sanity(bad).is_some(),
                "expected warning for {bad}"
            );
        }
    }
}
