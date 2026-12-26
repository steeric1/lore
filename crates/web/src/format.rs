//! Relative timestamp formatting and SHA truncation helpers for `lore-web`.

use chrono::{DateTime, Utc};

/// Formats an ISO-8601 UTC timestamp relative to `now`, matching `lore` TUI rules.
pub fn format_relative_time(iso_utc: &str, now: DateTime<Utc>) -> String {
    let Ok(parsed) = DateTime::parse_from_rfc3339(iso_utc) else {
        return iso_utc.to_string();
    };
    let ts = parsed.with_timezone(&Utc);
    let secs = (now - ts).num_seconds();
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else if secs < 86_400 * 30 {
        format!("{}d ago", secs / 86_400)
    } else {
        ts.format("%Y-%m-%d").to_string()
    }
}

/// Relative creation/update labels for an item's Thread View header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemTimestampLabels {
    /// Always present, e.g. `created 2h ago`.
    pub created: String,
    /// Present only when `updated_at > created_at` and its relative label differs from `created`.
    pub updated: Option<String>,
}

/// Builds `created` / `updated` metadata labels following `lore` TUI rules.
pub fn item_timestamp_labels(
    created_at: &str,
    updated_at: &str,
    now: DateTime<Utc>,
) -> ItemTimestampLabels {
    let created_rel = format_relative_time(created_at, now);
    let was_updated = match (
        DateTime::parse_from_rfc3339(created_at),
        DateTime::parse_from_rfc3339(updated_at),
    ) {
        (Ok(c), Ok(u)) => u > c,
        _ => updated_at != created_at,
    };
    let updated = was_updated
        .then(|| format_relative_time(updated_at, now))
        .filter(|u_rel| *u_rel != created_rel)
        .map(|u_rel| format!("updated {u_rel}"));
    ItemTimestampLabels {
        created: format!("created {created_rel}"),
        updated,
    }
}

/// Returns a UTF-8 safe prefix of `sha` of at most `max_len` bytes.
pub fn short_sha(sha: &str, max_len: usize) -> &str {
    if sha.len() <= max_len {
        return sha;
    }
    let mut end = max_len;
    while end > 0 && !sha.is_char_boundary(end) {
        end -= 1;
    }
    &sha[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn relative_time_buckets() {
        let now = ts("2026-12-25T12:00:00Z");
        assert_eq!(
            format_relative_time("2026-12-25T11:59:30Z", now),
            "just now"
        );
        assert_eq!(format_relative_time("2026-12-25T11:45:00Z", now), "15m ago");
        assert_eq!(format_relative_time("2026-12-25T09:00:00Z", now), "3h ago");
        assert_eq!(format_relative_time("2026-12-22T12:00:00Z", now), "3d ago");
        assert_eq!(
            format_relative_time("2026-10-01T12:00:00Z", now),
            "2026-10-01"
        );
    }

    #[test]
    fn timestamp_labels_follow_tui_rules() {
        let now = ts("2026-12-25T12:00:00Z");
        let unchanged = item_timestamp_labels(
            "2026-12-25T10:00:00.000000Z",
            "2026-12-25T10:00:00.000000Z",
            now,
        );
        assert_eq!(unchanged.created, "created 2h ago");
        assert_eq!(unchanged.updated, None);

        let updated = item_timestamp_labels("2026-12-25T10:00:00Z", "2026-12-25T11:46:00Z", now);
        assert_eq!(updated.created, "created 2h ago");
        assert_eq!(updated.updated.as_deref(), Some("updated 14m ago"));

        let same_bucket =
            item_timestamp_labels("2026-12-25T11:59:10Z", "2026-12-25T11:59:50Z", now);
        assert_eq!(same_bucket.updated, None);

        let skewed = item_timestamp_labels("2026-12-25T10:00:00Z", "2026-12-25T09:00:00Z", now);
        assert_eq!(skewed.updated, None);
    }

    #[test]
    fn short_sha_handles_ascii_and_utf8() {
        assert_eq!(short_sha("abcdef1234567890", 7), "abcdef1");
        assert_eq!(short_sha("abc", 7), "abc");
        assert_eq!(short_sha("ééé", 3), "é");
    }
}
