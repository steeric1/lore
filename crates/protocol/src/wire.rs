use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::types::{
    CodeRefInput, CommentDetail, DigestReport, ErrorCode, ItemKind, ItemStatus, ItemSummary,
    ListItemsFilter, ThreadDetail,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestEnvelope {
    pub req_id: u64,
    #[serde(flatten)]
    pub payload: Request,
}

impl RequestEnvelope {
    pub const fn new(req_id: u64, payload: Request) -> Self {
        Self { req_id, payload }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResponseEnvelope {
    pub req_id: u64,
    #[serde(flatten)]
    pub payload: Response,
}

impl ResponseEnvelope {
    pub const fn new(req_id: u64, payload: Response) -> Self {
        Self { req_id, payload }
    }

    pub fn error(req_id: u64, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            req_id,
            payload: Response::Error {
                code,
                message: message.into(),
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Hello {
        protocol_version: u32,
    },
    ListRepos {},
    ListItems {
        #[serde(default)]
        filter: ListItemsFilter,
    },
    GetItem {
        id: i64,
    },
    CreateItem {
        repo: String,
        kind: ItemKind,
        title: String,
        body: String,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        commit_sha: Option<String>,
        #[serde(default)]
        tags: Vec<String>,
        #[serde(default)]
        code_refs: Vec<CodeRefInput>,
    },
    UpdateItem {
        id: i64,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        kind: Option<ItemKind>,
        #[serde(default)]
        code_refs: Option<Vec<CodeRefInput>>,
    },
    DeleteItem {
        id: i64,
    },
    SetItemStatus {
        id: i64,
        status: ItemStatus,
    },
    SetItemPinned {
        id: i64,
        pinned: bool,
    },
    SetItemTags {
        id: i64,
        tags: Vec<String>,
    },
    AddComment {
        item_id: i64,
        body: String,
        #[serde(default)]
        code_refs: Vec<CodeRefInput>,
    },
    UpdateComment {
        id: i64,
        body: String,
        #[serde(default)]
        code_refs: Option<Vec<CodeRefInput>>,
    },
    DeleteComment {
        id: i64,
    },
    Digest {
        since_secs: u64,
        #[serde(default)]
        repo: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    HelloOk {
        server_version: u32,
        user: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        allowed_origin_hosts: Vec<String>,
    },
    Repos {
        repos: Vec<String>,
    },
    Items {
        items: Vec<ItemSummary>,
    },
    ItemDetail {
        detail: ThreadDetail,
    },
    CommentDetail {
        comment: CommentDetail,
    },
    Deleted {
        id: i64,
    },
    Digest {
        report: DigestReport,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
}

/// Serializes `value` as a single compact JSON line terminated by `\n`.
pub fn encode_ndjson_line<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    Ok(line)
}

/// Parses a single NDJSON line, stripping any trailing `\r` or `\n`.
pub fn decode_ndjson_line<T: DeserializeOwned>(line: &str) -> Result<T, serde_json::Error> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    serde_json::from_str(trimmed)
}
