use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::ProtocolError;

/// Wire protocol version negotiated during the `hello` handshake.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum number of lines permitted in a single `@ref` snippet snapshot.
pub const MAX_CODE_REF_LINES: usize = 60;

/// Maximum length of a normalized tag.
pub const MAX_TAG_LEN: usize = 64;

/// Maximum length of a validated repository name.
pub const MAX_REPO_NAME_LEN: usize = 128;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Issue,
    Discussion,
}

impl ItemKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::Discussion => "discussion",
        }
    }
}

impl fmt::Display for ItemKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ItemKind {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "issue" => Ok(Self::Issue),
            "discussion" => Ok(Self::Discussion),
            other => Err(ProtocolError::InvalidItemKind(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Open,
    Closed,
}

impl ItemStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

impl fmt::Display for ItemStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ItemStatus {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "open" => Ok(Self::Open),
            "closed" => Ok(Self::Closed),
            other => Err(ProtocolError::InvalidItemStatus(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CommitAction {
    Refs,
    Fixes,
}

impl CommitAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Refs => "refs",
            Self::Fixes => "fixes",
        }
    }
}

impl fmt::Display for CommitAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CommitAction {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "refs" => Ok(Self::Refs),
            "fixes" => Ok(Self::Fixes),
            other => Err(ProtocolError::InvalidCommitAction(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    VersionMismatch,
    InvalidRequest,
    NotFound,
    Forbidden,
    RefTooLarge,
    RefResolutionFailed,
    InternalError,
}

impl ErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VersionMismatch => "version_mismatch",
            Self::InvalidRequest => "invalid_request",
            Self::NotFound => "not_found",
            Self::Forbidden => "forbidden",
            Self::RefTooLarge => "ref_too_large",
            Self::RefResolutionFailed => "ref_resolution_failed",
            Self::InternalError => "internal_error",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Item {
    pub id: i64,
    pub repo: String,
    pub kind: ItemKind,
    pub status: ItemStatus,
    pub pinned: bool,
    pub title: String,
    pub body: String,
    pub author: String,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ItemSummary {
    pub id: i64,
    pub repo: String,
    pub kind: ItemKind,
    pub status: ItemStatus,
    pub pinned: bool,
    pub title: String,
    pub author: String,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
    pub tags: Vec<String>,
    pub comment_count: u32,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Comment {
    pub id: i64,
    pub item_id: i64,
    pub author: String,
    pub body: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodeRef {
    pub id: i64,
    pub item_id: i64,
    pub comment_id: Option<i64>,
    pub ref_key: String,
    pub commit_sha: String,
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub highlight_line: Option<u32>,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommentDetail {
    pub comment: Comment,
    pub code_refs: Vec<CodeRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommitLink {
    pub id: i64,
    pub item_id: i64,
    pub repo: String,
    pub commit_sha: String,
    pub author: String,
    pub summary: String,
    pub action: CommitAction,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThreadDetail {
    pub item: Item,
    pub tags: Vec<String>,
    pub code_refs: Vec<CodeRef>,
    pub comments: Vec<CommentDetail>,
    pub commit_links: Vec<CommitLink>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListItemsFilter {
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub status: Option<ItemStatus>,
    #[serde(default)]
    pub kind: Option<ItemKind>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RefRange {
    SingleLine { line: u32 },
    Range { start_line: u32, end_line: u32 },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParsedRefSpec {
    pub ref_key: String,
    pub commit_spec: Option<String>,
    pub path: String,
    pub range: RefRange,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CodeRefInput {
    Resolved {
        ref_key: String,
        commit_sha: String,
        path: String,
        start_line: u32,
        end_line: u32,
        highlight_line: Option<u32>,
        content: String,
    },
    Unresolved {
        ref_key: String,
        commit_spec: Option<String>,
        path: String,
        range: RefRange,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum DigestFormat {
    Text,
    SlackMrkdwn,
}

impl DigestFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::SlackMrkdwn => "slack-mrkdwn",
        }
    }
}

impl fmt::Display for DigestFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DigestFormat {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "text" => Ok(Self::Text),
            "slack-mrkdwn" => Ok(Self::SlackMrkdwn),
            other => Err(ProtocolError::InvalidDigestFormat(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DigestEntry {
    pub id: i64,
    pub repo: String,
    pub kind: ItemKind,
    pub status: ItemStatus,
    pub title: String,
    pub author: String,
    pub created_in_window: bool,
    pub closed_in_window: bool,
    pub new_comment_count: u32,
    pub new_commit_link_count: u32,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DigestRepoGroup {
    pub repo: String,
    pub entries: Vec<DigestEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DigestReport {
    pub since: String,
    pub repos: Vec<DigestRepoGroup>,
}
