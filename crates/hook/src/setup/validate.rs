//! Strict allow-list validation, OpenSSH public-key parsing, and pure-Rust SHA-256.

use std::fmt::Write as _;
use std::path::Path;

use lore_protocol::validate_repo_name;

const MAX_SSH_TARGET_LEN: usize = 255;
const MAX_LABEL_LEN: usize = 64;

/// Allow-listed OpenSSH public key types accepted in `known_hosts` and `.pub` files.
pub const ALLOWED_KEY_TYPES: &[&str] = &[
    "ssh-ed25519",
    "ssh-rsa",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// Validates an SSH target (`user@host`, hostname, IPv4, or IPv6 literal) for safe embedding.
pub fn validate_ssh_target(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("SSH host cannot be empty".to_string());
    }
    if raw != raw.trim() {
        return Err(format!(
            "invalid SSH host '{raw}': leading or trailing whitespace is not allowed"
        ));
    }
    if raw.starts_with('-') {
        return Err(format!("invalid SSH host '{raw}': cannot start with '-'"));
    }
    if raw.len() > MAX_SSH_TARGET_LEN {
        return Err(format!(
            "invalid SSH host '{raw}': exceeds maximum length of {MAX_SSH_TARGET_LEN} characters"
        ));
    }
    if !raw.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(b, b'.' | b'_' | b':' | b'@' | b'+' | b'-' | b'[' | b']')
    }) {
        return Err(format!(
            "invalid SSH host '{raw}': only ASCII letters, digits, '.', '_', ':', '@', '+', '-', '[', and ']' are allowed"
        ));
    }
    let _ = split_ssh_user_and_host(raw)?;
    Ok(raw.to_string())
}

/// Splits an SSH target into optional `user` and plain `host` (stripping surrounding `[...]`).
pub fn split_ssh_user_and_host(target: &str) -> Result<(Option<String>, String), String> {
    let at_count = target.bytes().filter(|&b| b == b'@').count();
    if at_count > 1 {
        return Err(format!(
            "invalid SSH host '{target}': multiple '@' characters are not allowed"
        ));
    }
    let (user, raw_host) = match target.split_once('@') {
        Some((u, h)) => {
            if u.is_empty() {
                return Err(format!(
                    "invalid SSH host '{target}': username before '@' cannot be empty"
                ));
            }
            if u.starts_with('-') {
                return Err(format!(
                    "invalid SSH host '{target}': username cannot start with '-'"
                ));
            }
            (Some(u.to_string()), h)
        }
        None => (None, target),
    };

    if raw_host.is_empty() {
        return Err(format!(
            "invalid SSH host '{target}': hostname cannot be empty"
        ));
    }

    let host = if raw_host.starts_with('[') || raw_host.ends_with(']') {
        if !(raw_host.starts_with('[') && raw_host.ends_with(']')) {
            return Err(format!(
                "invalid SSH host '{target}': unbalanced brackets in host"
            ));
        }
        let inner = &raw_host[1..raw_host.len() - 1];
        if inner.is_empty() {
            return Err(format!(
                "invalid SSH host '{target}': bracketed host cannot be empty"
            ));
        }
        inner.to_string()
    } else {
        raw_host.to_string()
    };

    if host.starts_with('-') {
        return Err(format!(
            "invalid SSH host '{target}': hostname cannot start with '-'"
        ));
    }

    Ok((user, host))
}

/// Formats a hostname and port into OpenSSH's `known_hosts` host pattern.
pub fn format_known_hosts_pattern(host: &str, port: u16) -> String {
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if port == 22 {
        bare.to_string()
    } else {
        format!("[{bare}]:{port}")
    }
}

/// Validates a TCP port number (`>= 1`).
pub fn validate_port(port: u16) -> Result<u16, String> {
    if port == 0 {
        return Err("invalid --port value 0: must be in 1..=65535".to_string());
    }
    Ok(port)
}

/// Validates a deploy-key label matching Slice 1 (`lored key add-hook --label`).
pub fn validate_label(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("label cannot be empty".to_string());
    }
    if raw != raw.trim() {
        return Err(format!(
            "invalid label '{raw}': leading or trailing whitespace is not allowed"
        ));
    }
    if raw.starts_with('-') {
        return Err(format!("invalid label '{raw}': cannot start with '-'"));
    }
    if raw.len() > MAX_LABEL_LEN {
        return Err(format!(
            "invalid label '{raw}': exceeds maximum length of {MAX_LABEL_LEN} characters"
        ));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b'-'))
    {
        return Err(format!(
            "invalid label '{raw}': only ASCII letters, digits, '.', '_', '@', and '-' are allowed"
        ));
    }
    Ok(raw.to_string())
}

/// Sanitizes an arbitrary string (e.g. OS username) into a valid `lored` label component.
pub fn sanitize_label_component(raw: &str) -> String {
    let mapped: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '@' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = mapped.trim_matches('-');
    if trimmed.is_empty() {
        "user".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

/// Validates a repository name used in `lored key add-hook` and `hooks/post-receive`.
pub fn validate_hook_repo_name(raw: &str) -> Result<String, String> {
    if raw != raw.trim() {
        return Err(format!(
            "invalid repo name '{raw}': leading or trailing whitespace is not allowed"
        ));
    }
    if raw.starts_with('-') {
        return Err(format!("invalid repo name '{raw}': cannot start with '-'"));
    }
    validate_repo_name(raw).map_err(|err| err.to_string())
}

/// Validates an absolute filesystem path for safe embedding into shell commands/scripts.
pub fn validate_embedded_abs_path(path: &Path, flag_name: &str) -> Result<String, String> {
    let raw = path
        .to_str()
        .ok_or_else(|| format!("invalid {flag_name} path: must be valid UTF-8"))?;
    if raw.is_empty() {
        return Err(format!("invalid {flag_name} path: cannot be empty"));
    }
    if !path.is_absolute() {
        let example = match flag_name {
            "--lore-db" => "/var/lib/lore/lore.db",
            "--hook-bin" => "/usr/local/bin/lore-hook",
            "--identity" => "/etc/lore-hook/id_ed25519",
            _ => "/absolute/path",
        };
        return Err(format!(
            "invalid {flag_name} path '{raw}': must be an absolute path (e.g. {flag_name} {example})"
        ));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'.' | b':' | b'+' | b'-'))
    {
        return Err(format!(
            "invalid {flag_name} path '{raw}': only ASCII letters, digits, and '/', '_', '.', ':', '+', '-' are allowed"
        ));
    }
    Ok(raw.to_string())
}

/// Validates either an absolute path or a `$HOME/...` template path for `hooks/post-receive`.
pub fn validate_embedded_home_or_abs_path(raw: &str, flag_name: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err(format!("invalid {flag_name} path: cannot be empty"));
    }
    if let Some(rest) = raw.strip_prefix("$HOME/") {
        if rest.is_empty() {
            return Err(format!(
                "invalid {flag_name} path '{raw}': missing path after '$HOME/'"
            ));
        }
        if rest.split('/').any(|seg| seg == "..") {
            return Err(format!(
                "invalid {flag_name} path '{raw}': '..' segments are not allowed"
            ));
        }
        if !rest.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'.' | b':' | b'+' | b'-')
        }) {
            return Err(format!(
                "invalid {flag_name} path '{raw}': only ASCII letters, digits, and '/', '_', '.', ':', '+', '-' are allowed after '$HOME/'"
            ));
        }
        return Ok(raw.to_string());
    }
    validate_embedded_abs_path(Path::new(raw), flag_name)
}

/// Validates a `--remote-cmd` value embedded inside generated `hooks/post-receive` scripts.
pub fn validate_embedded_remote_cmd(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("invalid --remote-cmd: cannot be empty".to_string());
    }
    if trimmed.bytes().any(|b| matches!(b, b'\0' | b'\r' | b'\n')) {
        return Err("invalid --remote-cmd: cannot contain NUL, CR, or LF".to_string());
    }
    if !trimmed.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'.' | b':' | b'+' | b'-' | b' ')
    }) {
        return Err(format!(
            "invalid --remote-cmd '{trimmed}': only ASCII letters, digits, spaces, and '/', '_', '.', ':', '+', '-' are allowed"
        ));
    }
    Ok(trimmed.to_string())
}

/// Validates base64-encoded OpenSSH key material.
pub fn is_valid_base64_key_data(s: &str) -> bool {
    if s.len() < 16 || s.len() % 4 == 1 {
        return false;
    }
    let bytes = s.as_bytes();
    let pad_start = bytes.iter().position(|&b| b == b'=').unwrap_or(bytes.len());
    let pad_len = bytes.len() - pad_start;
    if pad_len > 2 {
        return false;
    }
    if !bytes[pad_start..].iter().all(|&b| b == b'=') {
        return false;
    }
    bytes[..pad_start]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/')
}

/// Validated OpenSSH public key line parsed from a `.pub` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPubKey {
    pub key_type: String,
    pub key_data: String,
    pub comment: Option<String>,
}

impl ParsedPubKey {
    pub fn to_openssh_line(&self) -> String {
        match &self.comment {
            Some(c) => format!("{} {} {}", self.key_type, self.key_data, c),
            None => format!("{} {}", self.key_type, self.key_data),
        }
    }
}

fn split_first_ws(s: &str) -> Option<(&str, &str)> {
    let idx = s.find([' ', '\t'])?;
    Some((&s[..idx], &s[idx..]))
}

/// Parses a single OpenSSH public key line, rejecting options, comments, and multi-line input.
pub fn parse_ssh_pubkey_line(raw: &str) -> Result<ParsedPubKey, String> {
    let mut non_empty = Vec::new();
    for segment in raw.split('\n') {
        let line = segment.strip_suffix('\r').unwrap_or(segment);
        if has_control_chars(line) && !line.bytes().all(|b| b == b'\t' || (b >= 0x20 && b != 0x7f))
        {
            return Err("public key contains disallowed control characters".to_string());
        }
        let trimmed = line.trim_matches([' ', '\t']);
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('#') {
            return Err(
                "public key file must contain a single OpenSSH key line (comment lines are not allowed)"
                    .to_string(),
            );
        }
        non_empty.push(trimmed);
    }

    if non_empty.is_empty() {
        return Err("public key is empty".to_string());
    }
    if non_empty.len() != 1 {
        return Err(format!(
            "public key must contain exactly one key line, found {}",
            non_empty.len()
        ));
    }

    let line = non_empty[0];
    let (key_type, rest) =
        split_first_ws(line).ok_or_else(|| "public key is missing base64 key data".to_string())?;
    if !ALLOWED_KEY_TYPES.contains(&key_type) {
        return Err(format!(
            "unsupported public key type '{key_type}' (expected one of: {})",
            ALLOWED_KEY_TYPES.join(", ")
        ));
    }

    let rest = rest.trim_start_matches([' ', '\t']);
    let (key_data, comment_raw) = match split_first_ws(rest) {
        Some((data, tail)) => (data, tail.trim_matches([' ', '\t'])),
        None => (rest, ""),
    };

    if !is_valid_base64_key_data(key_data) {
        return Err("public key contains invalid base64 key data".to_string());
    }

    let comment = if comment_raw.is_empty() {
        None
    } else if has_control_chars(comment_raw) {
        return Err("public key comment contains disallowed control characters".to_string());
    } else {
        Some(comment_raw.to_string())
    };

    Ok(ParsedPubKey {
        key_type: key_type.to_string(),
        key_data: key_data.to_string(),
        comment,
    })
}

/// Compact, zero-dependency FIPS 180-4 SHA-256 returning 64 lowercase hex characters.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64) * 8;
    let mut padded = Vec::with_capacity(data.len() + 9 + 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0x00);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in padded.as_chunks::<64>().0 {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        let _ = write!(out, "{word:08x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_BLOB: &str =
        "AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";

    #[test]
    fn sha256_fips_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn ssh_target_and_port_formatting() {
        assert_eq!(
            validate_ssh_target("lore@lore-vps.example.com").unwrap(),
            "lore@lore-vps.example.com"
        );
        assert_eq!(
            split_ssh_user_and_host("lore@lore-vps.example.com").unwrap(),
            (Some("lore".to_string()), "lore-vps.example.com".to_string())
        );
        assert_eq!(
            split_ssh_user_and_host("lore@[2001:db8::1]").unwrap(),
            (Some("lore".to_string()), "2001:db8::1".to_string())
        );
        assert_eq!(
            format_known_hosts_pattern("lore-vps.example.com", 22),
            "lore-vps.example.com"
        );
        assert_eq!(
            format_known_hosts_pattern("lore-vps.example.com", 2222),
            "[lore-vps.example.com]:2222"
        );
        assert_eq!(format_known_hosts_pattern("2001:db8::1", 22), "2001:db8::1");
        assert_eq!(
            format_known_hosts_pattern("2001:db8::1", 2222),
            "[2001:db8::1]:2222"
        );
        assert!(validate_port(0).is_err());
        assert_eq!(validate_port(2222).unwrap(), 2222);

        for bad in [
            "",
            " host",
            "-oProxyCommand=id",
            "a@b@c",
            "@host",
            "user@",
            "[host",
            "host]",
            "host;id",
            "host$(id)",
            "host name",
        ] {
            assert!(
                validate_ssh_target(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn label_repo_and_embedded_path_validation() {
        assert_eq!(validate_label("git-vps-dev1").unwrap(), "git-vps-dev1");
        assert_eq!(sanitize_label_component("dev/1 user"), "dev-1-user");
        assert_eq!(sanitize_label_component("///"), "user");
        assert_eq!(validate_hook_repo_name("billing").unwrap(), "billing");
        assert!(validate_hook_repo_name("-billing").is_err());
        assert!(validate_hook_repo_name("../escape").is_err());

        assert_eq!(
            validate_embedded_abs_path(Path::new("/usr/local/bin/lore-hook"), "--hook-bin")
                .unwrap(),
            "/usr/local/bin/lore-hook"
        );
        assert!(validate_embedded_abs_path(Path::new("rel/path"), "--hook-bin").is_err());
        assert!(validate_embedded_abs_path(Path::new("/tmp/a;b"), "--hook-bin").is_err());

        assert_eq!(
            validate_embedded_home_or_abs_path("$HOME/.local/bin/lore-hook", "--hook-bin").unwrap(),
            "$HOME/.local/bin/lore-hook"
        );
        assert_eq!(
            validate_embedded_home_or_abs_path("/opt/team/bin/lore-hook", "--hook-bin").unwrap(),
            "/opt/team/bin/lore-hook"
        );
        assert!(validate_embedded_home_or_abs_path("$HOME/../escape", "--hook-bin").is_err());
        assert!(validate_embedded_home_or_abs_path("$HOME/", "--hook-bin").is_err());
        assert!(validate_embedded_home_or_abs_path("$HOME/$(id)", "--hook-bin").is_err());

        assert_eq!(
            validate_embedded_remote_cmd("/usr/local/bin/lored ingest-push").unwrap(),
            "/usr/local/bin/lored ingest-push"
        );
        assert!(validate_embedded_remote_cmd("lored;id").is_err());
        assert!(validate_embedded_remote_cmd("lored\ningest-push").is_err());
    }

    #[test]
    fn parse_ssh_pubkey_line_validation() {
        let parsed =
            parse_ssh_pubkey_line(&format!("ssh-ed25519 {SAMPLE_BLOB} lore:managed:v1\r\n"))
                .unwrap();
        assert_eq!(parsed.key_type, "ssh-ed25519");
        assert_eq!(parsed.key_data, SAMPLE_BLOB);
        assert_eq!(parsed.comment.as_deref(), Some("lore:managed:v1"));
        assert_eq!(
            parsed.to_openssh_line(),
            format!("ssh-ed25519 {SAMPLE_BLOB} lore:managed:v1")
        );

        assert!(parse_ssh_pubkey_line("").is_err());
        assert!(parse_ssh_pubkey_line("# comment").is_err());
        assert!(
            parse_ssh_pubkey_line(&format!("command=\"id\" ssh-ed25519 {SAMPLE_BLOB}")).is_err()
        );
        assert!(parse_ssh_pubkey_line("ssh-ed25519 short").is_err());
    }
}
