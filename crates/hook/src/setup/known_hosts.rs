//! OpenSSH `known_hosts` parsing, `lore:managed:v1` markers, keyscan, and surgical edits.
//!
//! Uses OpenSSH's trailing comment field for self-documenting markers:
//! `<host> <keytype> <base64> lore:managed:v1 kind=known-hosts host=<pattern>`

use std::collections::HashSet;
use std::process::{Command, Stdio};

use crate::config::split_command_words;
use crate::setup::validate::{
    ALLOWED_KEY_TYPES, format_known_hosts_pattern, is_valid_base64_key_data,
};

/// Current marker prefix written into Lore-managed `known_hosts` comment fields.
pub const MANAGED_PREFIX: &str = "lore:managed:v1";

/// Formats a Lore-managed trailing comment marker for a `known_hosts` entry.
pub fn format_known_hosts_marker(host_pattern: &str) -> String {
    format!("{MANAGED_PREFIX} kind=known-hosts host={host_pattern}")
}

/// Parses a Lore-managed marker from a `known_hosts` trailing comment field.
///
/// Returns `Ok(None)` for unmanaged comments, `Ok(Some(host_pattern))` for valid
/// `lore:managed:v1 kind=known-hosts host=<pattern>` markers, and `Err(...)` for
/// malformed or unsupported `lore:managed:*` markers.
pub fn parse_known_hosts_marker(comment: &str) -> Result<Option<String>, String> {
    let tokens: Vec<&str> = comment.split_whitespace().collect();
    let Some(marker_pos) = tokens.iter().position(|t| t.starts_with("lore:managed:")) else {
        return Ok(None);
    };

    let version_tok = tokens[marker_pos];
    if version_tok != MANAGED_PREFIX {
        return Err(format!(
            "unsupported Lore managed marker version '{version_tok}'"
        ));
    }

    let mut kind: Option<&str> = None;
    let mut host: Option<&str> = None;

    for tok in &tokens[marker_pos + 1..] {
        let Some((k, v)) = tok.split_once('=') else {
            return Err(format!(
                "malformed Lore managed marker token '{tok}' (expected key=value)"
            ));
        };
        match k {
            "kind" => {
                if kind.replace(v).is_some() {
                    return Err("duplicate 'kind' field in Lore managed marker".to_string());
                }
            }
            "host" => {
                if host.replace(v).is_some() {
                    return Err("duplicate 'host' field in Lore managed marker".to_string());
                }
            }
            other => {
                return Err(format!("unknown field '{other}' in Lore managed marker"));
            }
        }
    }

    match kind {
        Some("known-hosts") => {}
        Some(other) => return Err(format!("unexpected kind '{other}' in known_hosts marker")),
        None => return Err("missing 'kind' field in known_hosts marker".to_string()),
    }

    let host_val = host
        .filter(|h| !h.is_empty())
        .ok_or("missing 'host' field in known_hosts marker")?;
    Ok(Some(host_val.to_string()))
}

/// Parsed non-comment OpenSSH `known_hosts` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedKnownHostLine {
    pub marker: Option<String>,
    pub hosts: String,
    pub key_type: String,
    pub key_data: String,
    pub comment: Option<String>,
}

impl ParsedKnownHostLine {
    /// Returns `true` if any comma-separated host entry matches `host_pattern` (ASCII case-insensitive).
    pub fn matches_host(&self, host_pattern: &str) -> bool {
        self.hosts
            .split(',')
            .any(|h| h.eq_ignore_ascii_case(host_pattern))
    }

    /// Returns `true` for OpenSSH HMAC-SHA1 hashed hostnames (`|1|...`).
    pub fn is_hashed(&self) -> bool {
        self.hosts.starts_with("|1|")
    }
}

fn split_first_ws(s: &str) -> Option<(&str, &str)> {
    let idx = s.find([' ', '\t'])?;
    Some((&s[..idx], &s[idx..]))
}

/// Parses one line of an OpenSSH `known_hosts` file.
///
/// Returns `None` for blank lines, `#` comment lines, or lines that do not parse as a host key.
pub fn parse_known_hosts_line(line: &str) -> Option<ParsedKnownHostLine> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let trimmed = line.trim_start_matches([' ', '\t']);
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    let (first, rest) = split_first_ws(trimmed)?;
    let (marker, hosts_part) = if first == "@cert-authority" || first == "@revoked" {
        (
            Some(first.to_string()),
            rest.trim_start_matches([' ', '\t']),
        )
    } else {
        (None, trimmed)
    };

    let (hosts, rest) = split_first_ws(hosts_part)?;
    if hosts.is_empty() {
        return None;
    }
    let rest = rest.trim_start_matches([' ', '\t']);
    let (key_type, rest) = split_first_ws(rest)?;
    if !ALLOWED_KEY_TYPES.contains(&key_type) {
        return None;
    }
    let rest = rest.trim_start_matches([' ', '\t']);
    let (key_data, comment_raw) = match split_first_ws(rest) {
        Some((data, tail)) => (data, tail.trim_matches([' ', '\t'])),
        None => (rest, ""),
    };
    if !is_valid_base64_key_data(key_data) {
        return None;
    }

    let comment = if comment_raw.is_empty() {
        None
    } else {
        Some(comment_raw.to_string())
    };

    Some(ParsedKnownHostLine {
        marker,
        hosts: hosts.to_string(),
        key_type: key_type.to_string(),
        key_data: key_data.to_string(),
        comment,
    })
}

/// Validated host key ready to be pinned in `known_hosts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeyEntry {
    pub host_pattern: String,
    pub key_type: String,
    pub key_data: String,
}

/// Parses raw host-key line(s) (from `ssh-keyscan`, `--host-key`, or `--host-key-file`).
pub fn parse_host_key_lines(
    raw: &str,
    expected_host_pattern: &str,
) -> Result<Vec<HostKeyEntry>, String> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();

    for (idx, raw_line) in raw.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line).trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(parsed) = parse_known_hosts_line(line) else {
            return Err(format!(
                "invalid host key on line {line_no}: expected '<host> <keytype> <base64>'"
            ));
        };
        if parsed.marker.is_some() {
            return Err(format!(
                "host key on line {line_no} cannot contain @cert-authority/@revoked markers"
            ));
        }
        if !parsed.matches_host(expected_host_pattern) {
            return Err(format!(
                "host key on line {line_no} is for '{}', expected '{expected_host_pattern}'",
                parsed.hosts
            ));
        }
        let dedup_key = (
            expected_host_pattern.to_ascii_lowercase(),
            parsed.key_type.clone(),
            parsed.key_data.clone(),
        );
        if seen.insert(dedup_key) {
            entries.push(HostKeyEntry {
                host_pattern: expected_host_pattern.to_string(),
                key_type: parsed.key_type,
                key_data: parsed.key_data,
            });
        }
    }

    if entries.is_empty() {
        return Err(format!(
            "no valid SSH host keys found for '{expected_host_pattern}'"
        ));
    }

    Ok(entries)
}

/// Runs `ssh-keyscan` (or `LORE_HOOK_KEYSCAN_CMD` override for offline tests) to acquire host keys.
pub fn run_keyscan(
    hostname: &str,
    port: u16,
    env_keyscan_cmd: Option<&str>,
) -> Result<Vec<HostKeyEntry>, String> {
    let expected_pattern = format_known_hosts_pattern(hostname, port);
    let port_str = port.to_string();

    let mut cmd = if let Some(raw_cmd) = env_keyscan_cmd
        && !raw_cmd.trim().is_empty()
    {
        let words = split_command_words(raw_cmd).map_err(|err| err.to_string())?;
        let Some((program, args)) = words.split_first() else {
            return Err("LORE_HOOK_KEYSCAN_CMD cannot be empty".to_string());
        };
        let mut c = Command::new(program);
        c.args(args);
        c
    } else {
        Command::new("ssh-keyscan")
    };

    cmd.args(["-T", "5", "-p", &port_str, "-t", "ed25519", hostname])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = cmd
        .output()
        .map_err(|err| format!("failed to run ssh-keyscan for '{hostname}:{port}': {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            return Err(format!(
                "ssh-keyscan failed for '{hostname}:{port}' (exit {})",
                output.status
            ));
        }
        return Err(format!(
            "ssh-keyscan failed for '{hostname}:{port}': {detail}"
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_host_key_lines(&stdout, &expected_pattern)
}

/// Summary of planning additions to `known_hosts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownHostsAddPlan {
    pub new_content: Option<String>,
    pub added_lines: Vec<String>,
    pub skipped_existing: Vec<String>,
}

/// Plans idempotent, conflict-safe additions to `known_hosts`.
///
/// Skips exact matches (managed or unmanaged) and refuses conflicting keys for the same
/// `(host_pattern, key_type)` to avoid silently hiding a MITM or unverified key rotation.
pub fn plan_known_hosts_add(
    existing_content: Option<&str>,
    entries: &[HostKeyEntry],
) -> Result<KnownHostsAddPlan, String> {
    let mut existing_parsed = Vec::new();
    if let Some(content) = existing_content {
        for (idx, line) in content.lines().enumerate() {
            if let Some(parsed) = parse_known_hosts_line(line) {
                existing_parsed.push((idx + 1, parsed));
            }
        }
    }

    let mut added_lines = Vec::new();
    let mut skipped_existing = Vec::new();

    for entry in entries {
        let mut exact_match = None;
        for (line_no, existing) in &existing_parsed {
            if existing.marker.is_some() || !existing.matches_host(&entry.host_pattern) {
                continue;
            }
            if existing.key_type != entry.key_type {
                continue;
            }
            if existing.key_data == entry.key_data {
                let kind = match existing.comment.as_deref().map(parse_known_hosts_marker) {
                    Some(Ok(Some(_))) => "managed",
                    _ => "unmanaged",
                };
                exact_match = Some((line_no, kind));
                break;
            }
            return Err(format!(
                "conflicting SSH host key for '{}' ({}) at known_hosts line {line_no}; \
                 refusing to append a different key (verify host-key fingerprint and remove the stale entry first)",
                entry.host_pattern, entry.key_type
            ));
        }

        if let Some((_line_no, kind)) = exact_match {
            skipped_existing.push(format!(
                "{} {} ({kind})",
                entry.host_pattern, entry.key_type
            ));
            continue;
        }

        let marker = format_known_hosts_marker(&entry.host_pattern);
        added_lines.push(format!(
            "{} {} {} {}",
            entry.host_pattern, entry.key_type, entry.key_data, marker
        ));
    }

    let new_content = if added_lines.is_empty() {
        None
    } else {
        let mut buf = existing_content.unwrap_or_default().to_string();
        if !buf.is_empty() && !buf.ends_with('\n') {
            buf.push('\n');
        }
        for line in &added_lines {
            buf.push_str(line);
            buf.push('\n');
        }
        Some(buf)
    };

    Ok(KnownHostsAddPlan {
        new_content,
        added_lines,
        skipped_existing,
    })
}

/// Summary of planning surgical removals from `known_hosts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownHostsRemovePlan {
    pub new_content: Option<String>,
    pub removed_lines: Vec<String>,
}

/// Plans surgical removal of ONLY Lore-managed `known_hosts` lines for `target_host_pattern`.
pub fn plan_known_hosts_remove(
    existing_content: &str,
    target_host_pattern: &str,
) -> KnownHostsRemovePlan {
    let had_trailing_newline = existing_content.ends_with('\n');
    let lines: Vec<&str> = existing_content.split('\n').collect();
    let line_slice = if had_trailing_newline {
        &lines[..lines.len() - 1]
    } else {
        &lines[..]
    };

    let mut kept_lines = Vec::with_capacity(line_slice.len());
    let mut removed_lines = Vec::new();

    for raw_line in line_slice {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let is_target_managed = parse_known_hosts_line(line)
            .and_then(|parsed| parsed.comment)
            .and_then(|comment| parse_known_hosts_marker(&comment).ok().flatten())
            .is_some_and(|host| host.eq_ignore_ascii_case(target_host_pattern));

        if is_target_managed {
            removed_lines.push(line.to_string());
        } else {
            kept_lines.push(*raw_line);
        }
    }

    let new_content = if removed_lines.is_empty() {
        None
    } else {
        let mut updated = kept_lines.join("\n");
        if !updated.is_empty() && had_trailing_newline {
            updated.push('\n');
        }
        Some(updated)
    };

    KnownHostsRemovePlan {
        new_content,
        removed_lines,
    }
}

/// Presence classification of a target host inside `known_hosts` for `doctor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnownHostsHostStatus {
    FoundManaged,
    FoundUnmanaged,
    HashedOnly,
    Missing,
}

/// Inspects `known_hosts` content for `host_pattern`.
pub fn inspect_known_hosts_for_host(content: &str, host_pattern: &str) -> KnownHostsHostStatus {
    let mut saw_unmanaged = false;
    let mut saw_hashed = false;

    for line in content.lines() {
        let Some(parsed) = parse_known_hosts_line(line) else {
            continue;
        };
        if parsed.marker.is_some() {
            continue;
        }
        if parsed.matches_host(host_pattern) {
            if let Some(Ok(Some(marker_host))) =
                parsed.comment.as_deref().map(parse_known_hosts_marker)
                && marker_host.eq_ignore_ascii_case(host_pattern)
            {
                return KnownHostsHostStatus::FoundManaged;
            }
            saw_unmanaged = true;
        } else if parsed.is_hashed() {
            saw_hashed = true;
        }
    }

    if saw_unmanaged {
        KnownHostsHostStatus::FoundUnmanaged
    } else if saw_hashed {
        KnownHostsHostStatus::HashedOnly
    } else {
        KnownHostsHostStatus::Missing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
    const KEY_B: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";

    #[test]
    fn marker_round_trip_and_rejection() {
        let marker = format_known_hosts_marker("lore-vps.example.com");
        assert_eq!(
            marker,
            "lore:managed:v1 kind=known-hosts host=lore-vps.example.com"
        );
        assert_eq!(
            parse_known_hosts_marker(&marker).unwrap(),
            Some("lore-vps.example.com".to_string())
        );

        let port_marker = format_known_hosts_marker("[lore-vps.example.com]:2222");
        assert_eq!(
            parse_known_hosts_marker(&port_marker).unwrap(),
            Some("[lore-vps.example.com]:2222".to_string())
        );

        assert_eq!(parse_known_hosts_marker("admin note").unwrap(), None);
        assert!(parse_known_hosts_marker("lore:managed:v2 kind=known-hosts host=x").is_err());
        assert!(parse_known_hosts_marker("lore:managed:v1 kind=other host=x").is_err());
        assert!(parse_known_hosts_marker("lore:managed:v1 kind=known-hosts").is_err());
        assert!(parse_known_hosts_marker("lore:managed:v1 kind=known-hosts host=x foo=y").is_err());
    }

    #[test]
    fn parse_host_key_lines_handles_comments_ports_and_dedup() {
        let raw = format!(
            "# lore-vps.example.com:2222 SSH-2.0-OpenSSH_9.6\n\
             [lore-vps.example.com]:2222 ssh-ed25519 {KEY_A}\n\
             [lore-vps.example.com]:2222 ssh-ed25519 {KEY_A} duplicate\n"
        );
        let parsed = parse_host_key_lines(&raw, "[lore-vps.example.com]:2222").unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].host_pattern, "[lore-vps.example.com]:2222");
        assert_eq!(parsed[0].key_type, "ssh-ed25519");
        assert_eq!(parsed[0].key_data, KEY_A);

        // Wrong host rejected.
        let wrong = format!("other.example.com ssh-ed25519 {KEY_A}\n");
        assert!(parse_host_key_lines(&wrong, "lore-vps.example.com").is_err());
    }

    #[test]
    fn add_dedups_detects_conflict_and_remove_is_surgical() {
        let entry_a = HostKeyEntry {
            host_pattern: "lore-vps.example.com".to_string(),
            key_type: "ssh-ed25519".to_string(),
            key_data: KEY_A.to_string(),
        };
        let entry_b = HostKeyEntry {
            host_pattern: "lore-vps.example.com".to_string(),
            key_type: "ssh-ed25519".to_string(),
            key_data: KEY_B.to_string(),
        };

        // Add into file with unrelated entry and no trailing newline.
        let existing = format!("# unrelated comment\ngithub.com ssh-ed25519 {KEY_B}");
        let plan = plan_known_hosts_add(Some(&existing), std::slice::from_ref(&entry_a)).unwrap();
        assert_eq!(plan.added_lines.len(), 1);
        let after = plan.new_content.unwrap();
        assert!(after.contains("# unrelated comment\ngithub.com ssh-ed25519 "));
        assert!(after.contains("lore:managed:v1 kind=known-hosts host=lore-vps.example.com\n"));

        // Idempotent re-add.
        let plan2 = plan_known_hosts_add(Some(&after), std::slice::from_ref(&entry_a)).unwrap();
        assert!(plan2.new_content.is_none());
        assert_eq!(plan2.skipped_existing.len(), 1);
        assert!(plan2.skipped_existing[0].contains("managed"));

        // Conflict with different key for same host+type fails (MITM protection).
        assert!(plan_known_hosts_add(Some(&after), &[entry_b]).is_err());

        // Matching unmanaged entry is skipped without duplication.
        let unmanaged = format!("lore-vps.example.com,10.0.0.5 ssh-ed25519 {KEY_A}\n");
        let plan3 = plan_known_hosts_add(Some(&unmanaged), &[entry_a]).unwrap();
        assert!(plan3.new_content.is_none());
        assert!(plan3.skipped_existing[0].contains("unmanaged"));

        // Surgical remove preserves unmanaged entry for same host, comments, and other managed hosts.
        let mixed = format!(
            "# keep comment\n\
             lore-vps.example.com ssh-ed25519 {KEY_B}\n\
             {after}\
             other.example.com ssh-ed25519 {KEY_A} lore:managed:v1 kind=known-hosts host=other.example.com\n"
        );
        let rm = plan_known_hosts_remove(&mixed, "lore-vps.example.com");
        assert_eq!(rm.removed_lines.len(), 1);
        let remaining = rm.new_content.unwrap();
        assert!(remaining.contains("# keep comment\n"));
        assert!(remaining.contains(&format!("lore-vps.example.com ssh-ed25519 {KEY_B}\n")));
        assert!(remaining.contains("host=other.example.com\n"));
        assert!(!remaining.contains("host=lore-vps.example.com\n"));
    }

    #[test]
    fn inspect_known_hosts_classifies_managed_unmanaged_hashed_and_missing() {
        let managed = format!(
            "lore-vps.example.com ssh-ed25519 {KEY_A} lore:managed:v1 kind=known-hosts host=lore-vps.example.com\n"
        );
        assert_eq!(
            inspect_known_hosts_for_host(&managed, "lore-vps.example.com"),
            KnownHostsHostStatus::FoundManaged
        );

        let unmanaged = format!("lore-vps.example.com ssh-ed25519 {KEY_A}\n");
        assert_eq!(
            inspect_known_hosts_for_host(&unmanaged, "lore-vps.example.com"),
            KnownHostsHostStatus::FoundUnmanaged
        );

        let hashed = format!("|1|abc=|def= ssh-ed25519 {KEY_A}\n");
        assert_eq!(
            inspect_known_hosts_for_host(&hashed, "lore-vps.example.com"),
            KnownHostsHostStatus::HashedOnly
        );

        assert_eq!(
            inspect_known_hosts_for_host("", "lore-vps.example.com"),
            KnownHostsHostStatus::Missing
        );
    }
}
