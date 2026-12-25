//! Duration parsing and activity digest formatting shared by `lore digest` and `lored digest`.

use std::fmt::Write as _;

use crate::error::ProtocolError;
use crate::types::{DigestEntry, DigestFormat, DigestReport, ItemKind};

/// Parses a compact duration string such as `30m`, `24h`, `7d`, `2w`, or `1d12h`
/// into total seconds. Rejects empty, zero, negative, unknown-unit, or overflowing values.
pub fn parse_duration_secs(raw: &str) -> Result<u64, ProtocolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::InvalidDuration {
            input: raw.to_string(),
            reason: "duration cannot be empty",
        });
    }

    let bytes = trimmed.as_bytes();
    let mut i = 0;
    let mut total: u64 = 0;

    while i < bytes.len() {
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start {
            return Err(ProtocolError::InvalidDuration {
                input: raw.to_string(),
                reason: "expected digits followed by a unit (s, m, h, d, w)",
            });
        }
        if i >= bytes.len() {
            return Err(ProtocolError::InvalidDuration {
                input: raw.to_string(),
                reason: "missing duration unit (expected s, m, h, d, or w)",
            });
        }

        let num_str = &trimmed[num_start..i];
        let value: u64 = num_str
            .parse()
            .map_err(|_| ProtocolError::InvalidDuration {
                input: raw.to_string(),
                reason: "duration value overflows u64",
            })?;

        let multiplier: u64 = match bytes[i].to_ascii_lowercase() {
            b's' => 1,
            b'm' => 60,
            b'h' => 3600,
            b'd' => 86_400,
            b'w' => 604_800,
            _ => {
                return Err(ProtocolError::InvalidDuration {
                    input: raw.to_string(),
                    reason: "unknown duration unit (expected s, m, h, d, or w)",
                });
            }
        };
        i += 1;

        let segment =
            value
                .checked_mul(multiplier)
                .ok_or_else(|| ProtocolError::InvalidDuration {
                    input: raw.to_string(),
                    reason: "duration overflows u64 seconds",
                })?;
        total = total
            .checked_add(segment)
            .ok_or_else(|| ProtocolError::InvalidDuration {
                input: raw.to_string(),
                reason: "duration overflows u64 seconds",
            })?;
    }

    if total == 0 {
        return Err(ProtocolError::InvalidDuration {
            input: raw.to_string(),
            reason: "duration must be greater than 0",
        });
    }

    Ok(total)
}

fn kind_badge(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Issue => "ISS",
        ItemKind::Discussion => "DISC",
    }
}

fn escape_slack(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn activity_summary(entry: &DigestEntry) -> String {
    let mut parts = Vec::with_capacity(3);

    if entry.created_in_window && entry.closed_in_window {
        parts.push("opened & closed".to_string());
    } else if entry.created_in_window {
        parts.push("new".to_string());
    } else if entry.closed_in_window {
        parts.push("closed".to_string());
    } else if entry.new_comment_count == 0 && entry.new_commit_link_count == 0 {
        parts.push("updated".to_string());
    }

    if entry.new_comment_count == 1 {
        parts.push("+1 reply".to_string());
    } else if entry.new_comment_count > 1 {
        parts.push(format!("+{} replies", entry.new_comment_count));
    }

    if entry.new_commit_link_count == 1 {
        parts.push("+1 commit".to_string());
    } else if entry.new_commit_link_count > 1 {
        parts.push(format!("+{} commits", entry.new_commit_link_count));
    }

    parts.join(", ")
}

/// Formats a `DigestReport` for terminal text or Slack mrkdwn output.
///
/// Returns an empty string when `report.repos` is empty so cron scripts can
/// check `[ -n "$MSG" ]` before posting to a webhook.
pub fn format_digest(report: &DigestReport, format: DigestFormat) -> String {
    if report.repos.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    match format {
        DigestFormat::Text => {
            let _ = writeln!(out, "Lore digest (since {})", report.since);
            for group in &report.repos {
                let _ = writeln!(out, "\n[{}]", group.repo);
                for entry in &group.entries {
                    let activity = activity_summary(entry);
                    let _ = writeln!(
                        out,
                        "  #{} [{}] {} — {} ({})",
                        entry.id,
                        kind_badge(entry.kind),
                        entry.title,
                        activity,
                        entry.author
                    );
                }
            }
        }
        DigestFormat::SlackMrkdwn => {
            let _ = writeln!(out, "*Lore digest* (since {})", report.since);
            for group in &report.repos {
                let _ = writeln!(out, "\n*{}*", escape_slack(&group.repo));
                for entry in &group.entries {
                    let activity = activity_summary(entry);
                    let _ = writeln!(
                        out,
                        "• `#{}` [{}] {} — {} ({})",
                        entry.id,
                        kind_badge(entry.kind),
                        escape_slack(&entry.title),
                        activity,
                        escape_slack(&entry.author)
                    );
                }
            }
        }
    }

    out
}
