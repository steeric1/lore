//! Optional GitHub REST API issue fetching via system `curl` (zero extra Rust crates).

use std::env;

use anyhow::{Context, Result, bail};
use lore_protocol::{MAX_TAG_LEN, normalize_tag};
use serde::Deserialize;

use crate::cmd::{CmdOptions, run_cmd};

#[derive(Debug, Clone, Deserialize)]
pub struct GitHubLabel {
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GitHubUser {
    pub login: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GitHubIssue {
    pub number: u64,
    pub title: String,
    pub body: Option<String>,
    pub state: String,
    #[serde(default)]
    pub labels: Vec<GitHubLabel>,
    pub user: Option<GitHubUser>,
    #[serde(default)]
    pub comments: u64,
    #[serde(default)]
    pub comments_url: String,
    pub pull_request: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GitHubComment {
    pub body: Option<String>,
    pub user: Option<GitHubUser>,
}

#[derive(Debug, Clone)]
pub struct FetchedIssue {
    pub issue: GitHubIssue,
    pub comments: Vec<GitHubComment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub ratelimit_remaining: Option<i64>,
    pub body: String,
}

/// Sanitizes an arbitrary GitHub label string into a valid normalized `lore` tag.
pub fn sanitize_tag(raw: &str) -> Option<String> {
    let mut mapped = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            mapped.push(ch);
            prev_dash = false;
        } else if !prev_dash && !mapped.is_empty() {
            mapped.push('-');
            prev_dash = true;
        }
    }
    let trimmed = mapped.trim_matches('-');
    let truncated: String = trimmed.chars().take(MAX_TAG_LEN).collect();
    let final_tag = truncated.trim_end_matches('-');
    if final_tag.is_empty() {
        return None;
    }
    normalize_tag(final_tag).ok()
}

pub fn sanitize_tags(raw_tags: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in raw_tags {
        if let Some(tag) = sanitize_tag(raw)
            && !out.contains(&tag)
        {
            out.push(tag);
        }
    }
    out
}

fn escape_curl_config_value(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], "")
}

/// Builds a `curl -K -` config passed via `stdin` so `GITHUB_TOKEN` never appears on argv.
pub fn format_curl_config(url: &str, token: Option<&str>) -> String {
    let mut cfg = format!(
        "url = \"{}\"\n\
         header = \"Accept: application/vnd.github+json\"\n\
         header = \"User-Agent: lore-sandbox-seeder\"\n",
        escape_curl_config_value(url)
    );
    if let Some(tok) = token
        && !tok.trim().is_empty()
    {
        cfg.push_str(&format!(
            "header = \"Authorization: Bearer {}\"\n",
            escape_curl_config_value(tok.trim())
        ));
    }
    cfg
}

/// Parses `curl -i` output, skipping intermediate `1xx` / redirect header blocks.
pub fn parse_http_response(raw: &str) -> Result<HttpResponse> {
    let mut rest = raw;
    loop {
        let Some((header_block, body)) = split_headers_and_body(rest) else {
            bail!("HTTP response missing header/body separator");
        };
        let mut lines = header_block.lines();
        let status_line = lines.next().context("HTTP response missing status line")?;
        if !status_line.starts_with("HTTP/") {
            bail!("unexpected HTTP status line: {status_line:?}");
        }
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .context("HTTP status line missing code")?
            .parse()
            .context("HTTP status code is not numeric")?;

        let mut ratelimit_remaining = None;
        for line in lines {
            if let Some((name, val)) = line.split_once(':')
                && name.trim().eq_ignore_ascii_case("x-ratelimit-remaining")
            {
                ratelimit_remaining = val.trim().parse::<i64>().ok();
            }
        }

        // Skip intermediate HTTP blocks (e.g., 100 Continue) if another HTTP response follows.
        if (100..200).contains(&status) && body.starts_with("HTTP/") {
            rest = body;
            continue;
        }
        if (300..400).contains(&status) && body.starts_with("HTTP/") {
            rest = body;
            continue;
        }

        return Ok(HttpResponse {
            status,
            ratelimit_remaining,
            body: body.to_string(),
        });
    }
}

fn split_headers_and_body(raw: &str) -> Option<(&str, &str)> {
    let crlf = raw.find("\r\n\r\n");
    let lf = raw.find("\n\n");
    match (crlf, lf) {
        (Some(c), Some(l)) if c <= l => Some((&raw[..c], &raw[c + 4..])),
        (Some(c), None) => Some((&raw[..c], &raw[c + 4..])),
        (_, Some(l)) => Some((&raw[..l], &raw[l + 2..])),
        (None, None) => None,
    }
}

fn curl_get(url: &str, token: Option<&str>) -> Result<HttpResponse> {
    let config = format_curl_config(url, token);
    let res = run_cmd(
        "curl",
        [
            "-sS",
            "--max-time",
            "15",
            "--connect-timeout",
            "10",
            "-i",
            "-K",
            "-",
        ],
        CmdOptions {
            stdin_text: Some(&config),
            ..Default::default()
        },
    )?;
    parse_http_response(&res.stdout)
}

/// Fetches up to 17 recent non-PR issues and up to 8 comment threads from GitHub via `curl`.
/// Returns `None` gracefully on missing `curl`, network failure, or API rate-limiting.
pub fn fetch_github_issues(slug: &str) -> Option<Vec<FetchedIssue>> {
    let token = env::var("GITHUB_TOKEN").ok();
    let url = format!(
        "https://api.github.com/repos/{slug}/issues?state=all&per_page=40&sort=updated&direction=desc"
    );

    let res = match curl_get(&url, token.as_deref()) {
        Ok(r) => r,
        Err(err) => {
            eprintln!(
                "Failed to fetch GitHub issues for {slug} ({err:#}); falling back to synthetic issues."
            );
            return None;
        }
    };

    if matches!(res.status, 403 | 429) {
        eprintln!(
            "GitHub API rate-limited ({}) for {slug}; falling back to synthetic issues.",
            res.status
        );
        return None;
    }
    if !(200..300).contains(&res.status) {
        eprintln!(
            "GitHub API returned {} for {slug}; falling back to synthetic issues.",
            res.status
        );
        return None;
    }

    let raw_issues: Vec<GitHubIssue> = match serde_json::from_str(&res.body) {
        Ok(items) => items,
        Err(err) => {
            eprintln!(
                "Failed to parse GitHub issues JSON for {slug} ({err}); falling back to synthetic issues."
            );
            return None;
        }
    };

    let mut remaining = res.ratelimit_remaining.unwrap_or(60);
    let mut out = Vec::new();
    let mut comment_fetches = 0usize;

    for issue in raw_issues
        .into_iter()
        .filter(|item| item.pull_request.is_none())
        .take(17)
    {
        let mut comments = Vec::new();
        if issue.comments > 0
            && !issue.comments_url.is_empty()
            && comment_fetches < 8
            && remaining > 2
        {
            comment_fetches += 1;
            let comments_url = format!("{}?per_page=5", issue.comments_url);
            if let Ok(c_res) = curl_get(&comments_url, token.as_deref()) {
                if let Some(next_rem) = c_res.ratelimit_remaining {
                    remaining = next_rem;
                }
                if (200..300).contains(&c_res.status)
                    && let Ok(parsed) = serde_json::from_str::<Vec<GitHubComment>>(&c_res.body)
                {
                    comments = parsed;
                }
            }
        }
        out.push(FetchedIssue { issue, comments });
    }

    println!(
        "Fetched {} GitHub issues ({comment_fetches} comment threads) from {slug}.",
        out.len()
    );
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_tags_normalizes_and_deduplicates() {
        let input = vec![
            "Bug Report".to_string(),
            "bug-report".to_string(),
            "A/B: C!!".to_string(),
            "---".to_string(),
            "  Good_Tag-2  ".to_string(),
            "x".repeat(MAX_TAG_LEN + 10),
        ];
        let out = sanitize_tags(&input);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0], "bug-report");
        assert_eq!(out[1], "a-b-c");
        assert_eq!(out[2], "good_tag-2");
        assert_eq!(out[3].len(), MAX_TAG_LEN);
        for tag in &out {
            assert!(normalize_tag(tag).is_ok(), "invalid normalized tag: {tag}");
        }
    }

    #[test]
    fn format_curl_config_escapes_and_handles_optional_token() {
        let without = format_curl_config("https://api.github.com/repos/a/b", None);
        assert!(without.contains("url = \"https://api.github.com/repos/a/b\""));
        assert!(!without.contains("Authorization:"));

        let with = format_curl_config("https://example.com", Some("tok\"en\\1\n"));
        assert!(with.contains("header = \"Authorization: Bearer tok\\\"en\\\\1\""));
    }

    #[test]
    fn parse_http_response_handles_normal_continue_and_rate_limit() {
        let raw_ok = "HTTP/2 200 \r\nx-ratelimit-remaining: 42\r\ncontent-type: application/json\r\n\r\n[{\"number\":1}]";
        let resp = parse_http_response(raw_ok).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.ratelimit_remaining, Some(42));
        assert_eq!(resp.body, "[{\"number\":1}]");

        let raw_continue = "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 429 Too Many Requests\nX-RateLimit-Remaining: 0\n\n{}";
        let resp = parse_http_response(raw_continue).unwrap();
        assert_eq!(resp.status, 429);
        assert_eq!(resp.ratelimit_remaining, Some(0));
        assert_eq!(resp.body, "{}");

        assert!(parse_http_response("garbage").is_err());
    }
}
