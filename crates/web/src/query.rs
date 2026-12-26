//! Tolerant query-parameter parsing, URL builders, and back-link validation.

use lore_protocol::{ItemKind, ItemStatus};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;

const QUERY_VALUE_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// Encodes a single URL query parameter value (RFC 3986 unreserved characters stay literal).
pub fn encode_query_value(value: &str) -> String {
    utf8_percent_encode(value, QUERY_VALUE_ENCODE_SET).to_string()
}

/// Raw query string parameters for `GET /`. All fields are optional strings so malformed
/// user input never triggers an Axum `400` rejection.
#[derive(Debug, Default, Deserialize)]
pub struct RawListQuery {
    pub repo: Option<String>,
    pub status: Option<String>,
    pub kind: Option<String>,
    pub tag: Option<String>,
    pub q: Option<String>,
    pub page: Option<String>,
}

/// Raw query string parameters for `GET /items/{id}`.
#[derive(Debug, Default, Deserialize)]
pub struct RawItemQuery {
    pub back: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusFilter {
    Open,
    Closed,
    All,
}

impl StatusFilter {
    pub fn from_param(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("closed") => Self::Closed,
            Some("all") => Self::All,
            _ => Self::Open,
        }
    }

    pub const fn as_param(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::All => "all",
        }
    }

    pub const fn to_item_status(self) -> Option<ItemStatus> {
        match self {
            Self::Open => Some(ItemStatus::Open),
            Self::Closed => Some(ItemStatus::Closed),
            Self::All => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KindFilter {
    All,
    Issue,
    Discussion,
}

impl KindFilter {
    pub fn from_param(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("issue") => Self::Issue,
            Some("discussion") => Self::Discussion,
            _ => Self::All,
        }
    }

    pub const fn as_param(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Issue => "issue",
            Self::Discussion => "discussion",
        }
    }

    pub const fn to_item_kind(self) -> Option<ItemKind> {
        match self {
            Self::All => None,
            Self::Issue => Some(ItemKind::Issue),
            Self::Discussion => Some(ItemKind::Discussion),
        }
    }
}

fn clean_opt(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Normalized, validated list-view query parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListParams {
    pub repo: Option<String>,
    pub status: StatusFilter,
    pub kind: KindFilter,
    pub tag: Option<String>,
    pub q: Option<String>,
    pub page: u32,
}

impl Default for ListParams {
    fn default() -> Self {
        Self {
            repo: None,
            status: StatusFilter::Open,
            kind: KindFilter::All,
            tag: None,
            q: None,
            page: 1,
        }
    }
}

impl ListParams {
    pub fn from_raw(raw: RawListQuery) -> Self {
        let page = raw
            .page
            .as_deref()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .map_or(1, |p| p.max(1));

        Self {
            repo: clean_opt(raw.repo),
            status: StatusFilter::from_param(raw.status.as_deref()),
            kind: KindFilter::from_param(raw.kind.as_deref()),
            tag: clean_opt(raw.tag),
            q: clean_opt(raw.q),
            page,
        }
    }

    /// Returns `true` when any filter or search query differs from the default open list.
    pub fn has_active_filters(&self) -> bool {
        self.repo.is_some()
            || self.status != StatusFilter::Open
            || self.kind != KindFilter::All
            || self.tag.is_some()
            || self.q.is_some()
    }

    /// Serializes these params as a relative `/` URL, omitting default values.
    pub fn to_href(&self) -> String {
        let mut pairs = Vec::new();
        if let Some(repo) = &self.repo {
            pairs.push(format!("repo={}", encode_query_value(repo)));
        }
        if self.status != StatusFilter::Open {
            pairs.push(format!("status={}", self.status.as_param()));
        }
        if self.kind != KindFilter::All {
            pairs.push(format!("kind={}", self.kind.as_param()));
        }
        if let Some(tag) = &self.tag {
            pairs.push(format!("tag={}", encode_query_value(tag)));
        }
        if let Some(q) = &self.q {
            pairs.push(format!("q={}", encode_query_value(q)));
        }
        if self.page > 1 {
            pairs.push(format!("page={}", self.page));
        }

        if pairs.is_empty() {
            "/".to_string()
        } else {
            format!("/?{}", pairs.join("&"))
        }
    }

    pub fn with_status(&self, status: StatusFilter) -> Self {
        Self {
            status,
            page: 1,
            ..self.clone()
        }
    }

    pub fn with_kind(&self, kind: KindFilter) -> Self {
        Self {
            kind,
            page: 1,
            ..self.clone()
        }
    }

    pub fn with_repo(&self, repo: Option<String>) -> Self {
        Self {
            repo,
            page: 1,
            ..self.clone()
        }
    }

    pub fn with_tag(&self, tag: Option<String>) -> Self {
        Self {
            tag,
            page: 1,
            ..self.clone()
        }
    }

    pub fn without_tag(&self) -> Self {
        self.with_tag(None)
    }

    pub fn without_q(&self) -> Self {
        Self {
            q: None,
            page: 1,
            ..self.clone()
        }
    }

    pub fn with_page(&self, page: u32) -> Self {
        Self {
            page: page.max(1),
            ..self.clone()
        }
    }

    /// Builds a Thread View href that preserves this list view's URL in `back`.
    pub fn item_href(&self, id: i64) -> String {
        let back = self.to_href();
        if back == "/" {
            format!("/items/{id}")
        } else {
            format!("/items/{id}?back={}", encode_query_value(&back))
        }
    }
}

/// Validates a `back` query parameter so `← Back to list` can only link to `/` or `/?...`.
pub fn sanitize_back_url(raw: Option<&str>) -> String {
    let Some(s) = raw else {
        return "/".to_string();
    };
    if s == "/" || (s.starts_with("/?") && !s.contains(['\r', '\n'])) {
        s.to_string()
    } else {
        "/".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_params_and_omission() {
        let params = ListParams::from_raw(RawListQuery::default());
        assert_eq!(params.status, StatusFilter::Open);
        assert_eq!(params.kind, KindFilter::All);
        assert_eq!(params.page, 1);
        assert_eq!(params.to_href(), "/");
        assert!(!params.has_active_filters());
        assert_eq!(params.item_href(42), "/items/42");
    }

    #[test]
    fn malformed_params_fall_back_safely() {
        let params = ListParams::from_raw(RawListQuery {
            repo: Some("   ".to_string()),
            status: Some("bogus".to_string()),
            kind: Some("epic".to_string()),
            tag: Some("".to_string()),
            q: Some("  retry  ".to_string()),
            page: Some("0".to_string()),
        });
        assert_eq!(params.repo, None);
        assert_eq!(params.status, StatusFilter::Open);
        assert_eq!(params.kind, KindFilter::All);
        assert_eq!(params.tag, None);
        assert_eq!(params.q.as_deref(), Some("retry"));
        assert_eq!(params.page, 1);

        let neg_page = ListParams::from_raw(RawListQuery {
            page: Some("-3".to_string()),
            ..Default::default()
        });
        assert_eq!(neg_page.page, 1);
    }

    #[test]
    fn filter_builders_preserve_others_and_reset_page() {
        let base = ListParams {
            repo: Some("billing".to_string()),
            status: StatusFilter::All,
            kind: KindFilter::Issue,
            tag: Some("bug".to_string()),
            q: Some("retry backoff".to_string()),
            page: 3,
        };
        assert_eq!(
            base.to_href(),
            "/?repo=billing&status=all&kind=issue&tag=bug&q=retry%20backoff&page=3"
        );
        assert_eq!(base.with_status(StatusFilter::Closed).page, 1);
        assert_eq!(base.with_kind(KindFilter::Discussion).page, 1);
        assert_eq!(base.with_repo(None).page, 1);
        assert_eq!(base.without_tag().tag, None);
        assert_eq!(base.without_tag().page, 1);
        assert_eq!(base.without_q().q, None);
        assert_eq!(base.without_q().page, 1);
        assert_eq!(base.with_page(2).page, 2);
        assert_eq!(base.with_page(0).page, 1);

        assert_eq!(
            base.item_href(7),
            "/items/7?back=%2F%3Frepo%3Dbilling%26status%3Dall%26kind%3Dissue%26tag%3Dbug%26q%3Dretry%2520backoff%26page%3D3"
        );
    }

    #[test]
    fn sanitize_back_url_allows_only_list_paths() {
        assert_eq!(sanitize_back_url(None), "/");
        assert_eq!(sanitize_back_url(Some("/")), "/");
        assert_eq!(
            sanitize_back_url(Some("/?repo=billing&status=all")),
            "/?repo=billing&status=all"
        );
        for bad in [
            "https://evil.com",
            "http://evil.com/?a=1",
            "//evil.com",
            "javascript:alert(1)",
            "/items/2",
            "/?a=1\r\nSet-Cookie: x=1",
            "/?a=1\nfoo",
            "",
        ] {
            assert_eq!(sanitize_back_url(Some(bad)), "/", "should reject {bad:?}");
        }
    }
}
