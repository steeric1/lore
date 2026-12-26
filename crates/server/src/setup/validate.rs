//! Strict allow-list validation, OpenSSH key parsing, and pure-Rust SHA-256.

use std::fmt::Write as _;
use std::path::Path;

use lore_protocol::validate_repo_name;

const MAX_USERNAME_LEN: usize = 64;
const MAX_LABEL_LEN: usize = 64;

/// Allow-listed OpenSSH public key types accepted in `authorized_keys`.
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

/// Validates a Lore developer username embedded in forced commands and markers.
pub fn validate_username(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("username cannot be empty".to_string());
    }
    if raw != raw.trim() {
        return Err(format!(
            "invalid username '{raw}': leading or trailing whitespace is not allowed"
        ));
    }
    if raw == "." || raw == ".." {
        return Err(format!("invalid username '{raw}': cannot be '.' or '..'"));
    }
    if raw.starts_with('-') {
        return Err(format!("invalid username '{raw}': cannot start with '-'"));
    }
    if raw.len() > MAX_USERNAME_LEN {
        return Err(format!(
            "invalid username '{raw}': exceeds maximum length of {MAX_USERNAME_LEN} characters"
        ));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "invalid username '{raw}': only ASCII letters, digits, '.', '_', and '-' are allowed"
        ));
    }
    Ok(raw.to_string())
}

/// Validates a key label embedded in `authorized_keys` managed markers.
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

/// Validates a repository name used in forced `ingest-push` commands and `post-receive` hooks.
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

/// Validates an absolute filesystem path embedded into `authorized_keys` or shell scripts.
pub fn validate_embedded_path(path: &Path, flag_name: &str) -> Result<String, String> {
    let raw = path
        .to_str()
        .ok_or_else(|| format!("invalid {flag_name} path: must be valid UTF-8"))?;
    if raw.is_empty() {
        return Err(format!("invalid {flag_name} path: cannot be empty"));
    }
    if !path.is_absolute() {
        let example = match flag_name {
            "--db" => "/var/lib/lore/lore.db",
            "--repos-dir" => "/srv/git",
            "--lored-bin" => "/usr/local/bin/lored",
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

/// Resolves `--lored-bin` (or `std::env::current_exe()`) and validates it for embedding.
pub fn resolve_lored_bin(override_path: Option<&Path>) -> Result<String, String> {
    match override_path {
        Some(path) => validate_embedded_path(path, "--lored-bin"),
        None => {
            let current = std::env::current_exe().map_err(|err| {
                format!("failed to determine current lored executable path: {err}")
            })?;
            validate_embedded_path(&current, "--lored-bin")
        }
    }
}

/// Validated OpenSSH public key parsed from a `.pub` file or stdin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPublicKey {
    pub key_type: String,
    pub key_data: String,
    pub comment: Option<String>,
}

impl ParsedPublicKey {
    /// Returns `<key_type> <key_data>`, uniquely identifying the key regardless of comment/options.
    pub fn identity_key(&self) -> String {
        format!("{} {}", self.key_type, self.key_data)
    }

    /// Returns a short display fingerprint prefix for `lored key list`.
    pub fn short_blob(&self) -> String {
        if self.key_data.len() <= 20 {
            self.key_data.clone()
        } else {
            format!(
                "{}...{}",
                &self.key_data[..10],
                &self.key_data[self.key_data.len() - 6..]
            )
        }
    }
}

fn is_valid_base64_key_data(s: &str) -> bool {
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

/// Parses a single OpenSSH public key line, rejecting options, comments, and multi-line input.
pub fn parse_public_key(raw: &str) -> Result<ParsedPublicKey, String> {
    let mut non_empty = Vec::new();
    for segment in raw.split('\n') {
        let line = segment.strip_suffix('\r').unwrap_or(segment);
        if has_control_chars(line) && !line.bytes().all(|b| b == b'\t' || b >= 0x20 && b != 0x7f) {
            return Err("public key contains disallowed control characters".to_string());
        }
        let trimmed = line.trim_matches([' ', '\t']);
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('#') {
            return Err(
                "public key input must contain a single OpenSSH key line (comment lines are not allowed)"
                    .to_string(),
            );
        }
        non_empty.push(trimmed);
    }

    if non_empty.is_empty() {
        return Err("public key input is empty".to_string());
    }
    if non_empty.len() != 1 {
        return Err(format!(
            "public key input must contain exactly one key line, found {}",
            non_empty.len()
        ));
    }

    let line = non_empty[0];
    let (key_type, rest) =
        split_first_ws(line).ok_or_else(|| "public key is missing base64 key data".to_string())?;
    if !ALLOWED_KEY_TYPES.contains(&key_type) {
        return Err(format!(
            "unsupported or unsafe public key type '{key_type}' (expected one of: {}; pre-attached OpenSSH options are not allowed)",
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

    Ok(ParsedPublicKey {
        key_type: key_type.to_string(),
        key_data: key_data.to_string(),
        comment,
    })
}

fn split_first_ws(s: &str) -> Option<(&str, &str)> {
    let idx = s.find([' ', '\t'])?;
    Some((&s[..idx], &s[idx..]))
}

/// Tokenized representation of a non-comment `authorized_keys` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenizedAuthorizedKey {
    pub options: Option<String>,
    pub key_type: String,
    pub key_data: String,
    pub comment: Option<String>,
}

impl TokenizedAuthorizedKey {
    pub fn identity_key(&self) -> String {
        format!("{} {}", self.key_type, self.key_data)
    }
}

/// Parses an `authorized_keys` line with quote/escape-aware OpenSSH options handling.
///
/// Returns `None` for blank lines, comment lines, or lines that cannot be parsed as a key entry.
pub fn tokenize_authorized_keys_line(line: &str) -> Option<TokenizedAuthorizedKey> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let trimmed = line.trim_start_matches([' ', '\t']);
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    let first_tok = match split_first_ws(trimmed) {
        Some((tok, _)) => tok,
        None => return None,
    };

    let (options, key_part) = if ALLOWED_KEY_TYPES.contains(&first_tok) {
        (None, trimmed)
    } else {
        let opt_end = scan_options_end(trimmed)?;
        let opts = &trimmed[..opt_end];
        let rest = trimmed[opt_end..].trim_start_matches([' ', '\t']);
        (Some(opts.to_string()), rest)
    };

    let (key_type, after_type) = split_first_ws(key_part)?;
    if !ALLOWED_KEY_TYPES.contains(&key_type) {
        return None;
    }
    let after_type = after_type.trim_start_matches([' ', '\t']);
    let (key_data, comment_raw) = match split_first_ws(after_type) {
        Some((data, tail)) => (data, tail.trim_matches([' ', '\t'])),
        None => (after_type, ""),
    };
    if key_data.is_empty() {
        return None;
    }

    let comment = if comment_raw.is_empty() {
        None
    } else {
        Some(comment_raw.to_string())
    };

    Some(TokenizedAuthorizedKey {
        options,
        key_type: key_type.to_string(),
        key_data: key_data.to_string(),
        comment,
    })
}

fn scan_options_end(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut in_quotes = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quotes {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_quotes = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => {
                in_quotes = true;
                i += 1;
            }
            b' ' | b'\t' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// Extracts the unescaped value of `command="..."` from an OpenSSH options string.
pub fn extract_forced_command(options: &str) -> Option<String> {
    let bytes = options.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i] == b',' {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && !matches!(bytes[i], b',' | b'=') {
            i += 1;
        }
        let name = &options[name_start..i];
        if i >= bytes.len() || bytes[i] == b',' {
            continue;
        }
        // bytes[i] == b'='
        i += 1;
        let is_command = name.eq_ignore_ascii_case("command");
        let mut value = String::new();
        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() {
                let b = bytes[i];
                if b == b'\\' && i + 1 < bytes.len() {
                    if is_command {
                        value.push(bytes[i + 1] as char);
                    }
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    i += 1;
                    break;
                }
                if is_command {
                    value.push(b as char);
                }
                i += 1;
            }
        } else {
            let val_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            if is_command {
                value.push_str(&options[val_start..i]);
            }
        }

        if is_command {
            return Some(value);
        }
    }
    None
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
    use std::path::Path;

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
    fn validate_username_rules() {
        assert_eq!(validate_username("alice").unwrap(), "alice");
        assert_eq!(
            validate_username("alice.smith_2-dev").unwrap(),
            "alice.smith_2-dev"
        );
        for bad in [
            "",
            " alice",
            "alice ",
            ".",
            "..",
            "-alice",
            "alice\"bob",
            "alice\nbob",
            "alice;id",
            "alice$(id)",
            "alice`id`",
            "alice/bob",
            "alice=bob",
        ] {
            assert!(
                validate_username(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
        assert!(validate_username(&"a".repeat(65)).is_err());
    }

    #[test]
    fn validate_label_rules() {
        assert_eq!(validate_label("git-vps-dev1").unwrap(), "git-vps-dev1");
        assert_eq!(validate_label("alice@laptop_1").unwrap(), "alice@laptop_1");
        for bad in [
            "", " lbl", "-lbl", "a b", "a=b", "a\"b", "a\nb", "a;b", "a$b", "a/b",
        ] {
            assert!(validate_label(bad).is_err(), "expected error for {bad:?}");
        }
        assert!(validate_label(&"l".repeat(65)).is_err());
    }

    #[test]
    fn validate_hook_repo_name_rules() {
        assert_eq!(
            validate_hook_repo_name("billing-v2.0_core").unwrap(),
            "billing-v2.0_core"
        );
        for bad in ["", " billing", "-billing", ".", "..", "a/b", "a;b", "a\"b"] {
            assert!(
                validate_hook_repo_name(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn validate_embedded_path_rules() {
        assert_eq!(
            validate_embedded_path(Path::new("/var/lib/lore/lore.db"), "--db").unwrap(),
            "/var/lib/lore/lore.db"
        );
        assert_eq!(
            validate_embedded_path(Path::new("/opt/lore-1.0/bin/lored+static"), "--lored-bin")
                .unwrap(),
            "/opt/lore-1.0/bin/lored+static"
        );

        let rel_err = validate_embedded_path(Path::new("lore.db"), "--db").unwrap_err();
        assert!(rel_err.contains("absolute"));
        assert!(rel_err.contains("--db"));

        for bad in [
            "/tmp/my db/lore.db",
            "/tmp/\"quote\"/lore.db",
            "/tmp/a'b/lore.db",
            "/tmp/a\nb/lore.db",
            "/tmp/$HOME/lore.db",
            "/tmp/`id`/lore.db",
            "/tmp/a;b/lore.db",
            "/tmp/a|b/lore.db",
            "/tmp/a&b/lore.db",
            "/tmp/a,b/lore.db",
            "/tmp/a\\b/lore.db",
        ] {
            assert!(
                validate_embedded_path(Path::new(bad), "--db").is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn parse_public_key_accepts_allowed_and_rejects_injection() {
        let parsed =
            parse_public_key(&format!("ssh-ed25519 {SAMPLE_BLOB} alice@laptop\r\n")).unwrap();
        assert_eq!(parsed.key_type, "ssh-ed25519");
        assert_eq!(parsed.key_data, SAMPLE_BLOB);
        assert_eq!(parsed.comment.as_deref(), Some("alice@laptop"));
        assert_eq!(parsed.identity_key(), format!("ssh-ed25519 {SAMPLE_BLOB}"));

        for kt in ALLOWED_KEY_TYPES {
            let line = format!("{kt} {SAMPLE_BLOB}");
            assert!(parse_public_key(&line).is_ok(), "should accept {kt}");
        }

        // Rejects pre-attached options, multi-line, comments, bad base64, empty.
        assert!(parse_public_key("").is_err());
        assert!(parse_public_key("# comment").is_err());
        assert!(parse_public_key(&format!("command=\"id\" ssh-ed25519 {SAMPLE_BLOB} x")).is_err());
        assert!(parse_public_key(&format!("restrict ssh-ed25519 {SAMPLE_BLOB} x")).is_err());
        assert!(
            parse_public_key(&format!(
                "ssh-ed25519 {SAMPLE_BLOB} one\nssh-ed25519 {SAMPLE_BLOB} two"
            ))
            .is_err()
        );
        assert!(parse_public_key("ssh-ed25519 short").is_err());
        assert!(parse_public_key("ssh-ed25519 AAAA!@#$AAAA!@#$AAAA").is_err());
        assert!(parse_public_key(&format!("ssh-ed25519 {SAMPLE_BLOB} bad\x07comment")).is_err());
    }

    #[test]
    fn tokenize_and_extract_forced_command_handles_quotes_and_escapes() {
        assert!(tokenize_authorized_keys_line("").is_none());
        assert!(tokenize_authorized_keys_line("  # comment").is_none());

        let plain =
            tokenize_authorized_keys_line(&format!("ssh-ed25519 {SAMPLE_BLOB} user@host")).unwrap();
        assert_eq!(plain.options, None);
        assert_eq!(plain.key_type, "ssh-ed25519");
        assert_eq!(plain.comment.as_deref(), Some("user@host"));

        let quoted = tokenize_authorized_keys_line(&format!(
            "restrict,from=\"10.0.0.0/8\",command=\"/usr/local/bin/lored --user \\\"alice\\\"\" ssh-ed25519 {SAMPLE_BLOB} note"
        ))
        .unwrap();
        assert_eq!(quoted.key_type, "ssh-ed25519");
        assert_eq!(quoted.key_data, SAMPLE_BLOB);
        assert_eq!(quoted.comment.as_deref(), Some("note"));
        assert_eq!(
            extract_forced_command(quoted.options.as_deref().unwrap()).as_deref(),
            Some("/usr/local/bin/lored --user \"alice\"")
        );

        let legacy = tokenize_authorized_keys_line(&format!(
            "no-port-forwarding,no-X11-forwarding,no-agent-forwarding,no-pty,command=\"/usr/local/bin/lored --db /var/lib/lore/lore.db --user bob\" ssh-ed25519 {SAMPLE_BLOB} lore:managed:v1 role=dev user=bob"
        ))
        .unwrap();
        assert_eq!(
            extract_forced_command(legacy.options.as_deref().unwrap()).as_deref(),
            Some("/usr/local/bin/lored --db /var/lib/lore/lore.db --user bob")
        );
    }
}
