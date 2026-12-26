use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;
use std::thread;
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, TimeDelta, Utc};
use lore_protocol::{
    CodeRef, Comment, CommentDetail, CommitAction, CommitLink, DigestEntry, DigestRepoGroup,
    DigestReport, Item, ItemKind, ItemStatus, ItemSummary, ListItemsFilter, ThreadDetail,
    normalize_tag, normalize_tags, validate_repo_name,
};
use rusqlite::types::Value as SqlValue;
use rusqlite::{
    Connection, ErrorCode as SqliteErrorCode, OpenFlags, OptionalExtension, Transaction,
    TransactionBehavior, params, params_from_iter,
};

use crate::error::ServerError;
use crate::git_ref::ResolvedCodeRef;

pub const SCHEMA_VERSION: i64 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

fn is_sqlite_busy(err: &ServerError) -> bool {
    matches!(
        err,
        ServerError::Database(rusqlite::Error::SqliteFailure(sql_err, _))
            if matches!(
                sql_err.code,
                SqliteErrorCode::DatabaseBusy | SqliteErrorCode::DatabaseLocked
            )
    )
}

const MIGRATION_V1: &str = r#"
CREATE TABLE items (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    repo TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('issue', 'discussion')),
    status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'closed')),
    pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    title TEXT NOT NULL,
    body TEXT NOT NULL DEFAULT '',
    author TEXT NOT NULL,
    branch TEXT,
    commit_sha TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE comments (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    author TEXT NOT NULL,
    body TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE item_tags (
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    tag TEXT NOT NULL,
    PRIMARY KEY (item_id, tag)
);

CREATE TABLE code_refs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    comment_id INTEGER REFERENCES comments(id) ON DELETE CASCADE,
    ref_key TEXT NOT NULL,
    commit_sha TEXT NOT NULL,
    path TEXT NOT NULL,
    start_line INTEGER NOT NULL,
    end_line INTEGER NOT NULL,
    highlight_line INTEGER,
    content TEXT NOT NULL
);

CREATE TABLE commit_links (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    repo TEXT NOT NULL,
    commit_sha TEXT NOT NULL,
    author TEXT NOT NULL,
    summary TEXT NOT NULL,
    action TEXT NOT NULL CHECK (action IN ('refs', 'fixes')),
    created_at TEXT NOT NULL,
    UNIQUE (item_id, repo, commit_sha)
);

CREATE INDEX idx_items_list ON items (pinned DESC, updated_at DESC, id DESC);
CREATE INDEX idx_items_repo_status ON items (repo, status, pinned DESC, updated_at DESC, id DESC);
CREATE INDEX idx_comments_item ON comments (item_id, created_at ASC, id ASC);
CREATE INDEX idx_item_tags_tag ON item_tags (tag, item_id);
CREATE INDEX idx_code_refs_item ON code_refs (item_id, comment_id, id);
CREATE INDEX idx_commit_links_item ON commit_links (item_id, created_at ASC, id ASC);

CREATE VIRTUAL TABLE items_fts USING fts5(
    item_id UNINDEXED,
    repo,
    title,
    body,
    comments_text,
    code_refs_text,
    tokenize = 'unicode61'
);

PRAGMA user_version = 1;
"#;

/// Parsed form of a user-provided full-text search query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FtsQuery {
    Empty,
    NoMatch,
    Match(String),
}

/// Converts arbitrary user input into a safe SQLite FTS5 `MATCH` expression.
///
/// Balanced double-quoted phrases are matched literally; unquoted tokens use
/// prefix matching (`"token"*`). Tokens with no alphanumeric characters are
/// dropped so punctuation-only input never triggers FTS5 syntax errors.
pub fn build_fts_query(raw: &str) -> FtsQuery {
    if raw.trim().is_empty() {
        return FtsQuery::Empty;
    }

    let mut terms = Vec::new();
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }

        if chars[i] == '"' {
            // Look ahead for a matching closing quote.
            let start = i + 1;
            let mut end = start;
            let mut found_close = false;
            while end < chars.len() {
                if chars[end] == '"' {
                    found_close = true;
                    break;
                }
                end += 1;
            }

            if found_close {
                let phrase: String = chars[start..end].iter().collect();
                let trimmed = phrase.trim();
                if trimmed.chars().any(char::is_alphanumeric) {
                    let escaped = trimmed.replace('"', "\"\"");
                    terms.push(format!("\"{escaped}\""));
                }
                i = end + 1;
                continue;
            }
            // Unbalanced quote: skip it and parse the remainder as unquoted tokens.
            i += 1;
            continue;
        }

        let start = i;
        while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '"' {
            i += 1;
        }
        let token: String = chars[start..i].iter().collect();
        if token.chars().any(char::is_alphanumeric) {
            let escaped = token.replace('"', "\"\"");
            terms.push(format!("\"{escaped}\"*"));
        }
    }

    if terms.is_empty() {
        FtsQuery::NoMatch
    } else {
        FtsQuery::Match(terms.join(" "))
    }
}

fn now_utc() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn parse_enum<T: FromStr>(raw: &str, col_name: &str) -> rusqlite::Result<T>
where
    T::Err: std::fmt::Display,
{
    T::from_str(raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid {col_name}: {err}"),
            )),
        )
    })
}

fn sync_item_fts(tx: &Transaction<'_>, item_id: i64) -> Result<(), ServerError> {
    tx.execute("DELETE FROM items_fts WHERE rowid = ?1", params![item_id])?;

    let row: Option<(String, String, String)> = tx
        .query_row(
            "SELECT repo, title, body FROM items WHERE id = ?1",
            params![item_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    let Some((repo, title, body)) = row else {
        return Ok(());
    };

    let comments_text = {
        let mut stmt =
            tx.prepare("SELECT body FROM comments WHERE item_id = ?1 ORDER BY id ASC")?;
        let bodies: Vec<String> = stmt
            .query_map(params![item_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        bodies.join("\n")
    };

    let code_refs_text = {
        let mut stmt =
            tx.prepare("SELECT content FROM code_refs WHERE item_id = ?1 ORDER BY id ASC")?;
        let contents: Vec<String> = stmt
            .query_map(params![item_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        contents.join("\n")
    };

    tx.execute(
        "INSERT INTO items_fts (rowid, item_id, repo, title, body, comments_text, code_refs_text)
         VALUES (?1, ?1, ?2, ?3, ?4, ?5, ?6)",
        params![item_id, repo, title, body, comments_text, code_refs_text],
    )?;

    Ok(())
}

fn insert_code_refs(
    tx: &Transaction<'_>,
    item_id: i64,
    comment_id: Option<i64>,
    refs: &[ResolvedCodeRef],
) -> Result<(), ServerError> {
    let mut stmt = tx.prepare(
        "INSERT INTO code_refs (item_id, comment_id, ref_key, commit_sha, path, start_line, end_line, highlight_line, content)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?;
    for r in refs {
        stmt.execute(params![
            item_id,
            comment_id,
            r.ref_key,
            r.commit_sha,
            r.path,
            r.start_line,
            r.end_line,
            r.highlight_line,
            r.content,
        ])?;
    }
    Ok(())
}

fn replace_item_tags(
    tx: &Transaction<'_>,
    item_id: i64,
    tags: &[String],
) -> Result<(), ServerError> {
    tx.execute("DELETE FROM item_tags WHERE item_id = ?1", params![item_id])?;
    let mut stmt = tx.prepare("INSERT INTO item_tags (item_id, tag) VALUES (?1, ?2)")?;
    for tag in tags {
        stmt.execute(params![item_id, tag])?;
    }
    Ok(())
}

fn map_code_ref_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CodeRef> {
    Ok(CodeRef {
        id: r.get(0)?,
        item_id: r.get(1)?,
        comment_id: r.get(2)?,
        ref_key: r.get(3)?,
        commit_sha: r.get(4)?,
        path: r.get(5)?,
        start_line: r.get(6)?,
        end_line: r.get(7)?,
        highlight_line: r.get(8)?,
        content: r.get(9)?,
    })
}

fn map_comment_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Comment> {
    Ok(Comment {
        id: r.get(0)?,
        item_id: r.get(1)?,
        author: r.get(2)?,
        body: r.get(3)?,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
    })
}

/// A commit-to-item link ready for idempotent ingestion by `lored ingest-hook`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitLinkIngest {
    pub item_id: i64,
    pub commit_sha: String,
    pub author: String,
    pub summary: String,
    pub action: CommitAction,
}

/// Summary counters returned by [`Store::ingest_commit_links`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestStats {
    pub inserted_links: usize,
    pub duplicate_links: usize,
    pub closed_items: usize,
    pub skipped_missing_items: usize,
}

/// Paginated list result returned by [`ReadOnlyStore::list_items_page`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemPage {
    pub items: Vec<ItemSummary>,
    pub total_count: u64,
    pub page: u32,
    pub page_size: u32,
}

fn is_fts5_syntax_error(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(_, Some(msg))
            if msg.to_ascii_lowercase().contains("fts5")
    )
}

struct ListQueryParts {
    joins: String,
    conditions: Vec<String>,
    bind: Vec<SqlValue>,
}

fn build_list_query_parts(filter: &ListItemsFilter) -> Result<Option<ListQueryParts>, ServerError> {
    let mut joins = String::new();
    let mut conditions = Vec::new();
    let mut bind: Vec<SqlValue> = Vec::new();

    if let Some(raw_search) = &filter.search {
        match build_fts_query(raw_search) {
            FtsQuery::Empty => {}
            FtsQuery::NoMatch => return Ok(None),
            FtsQuery::Match(q) => {
                joins.push_str(" JOIN items_fts ON items_fts.rowid = i.id");
                conditions.push("items_fts MATCH ?".to_string());
                bind.push(SqlValue::Text(q));
            }
        }
    }

    if let Some(repo) = &filter.repo {
        let safe_repo = validate_repo_name(repo)?;
        conditions.push("i.repo = ?".to_string());
        bind.push(SqlValue::Text(safe_repo));
    }

    if let Some(status) = filter.status {
        conditions.push("i.status = ?".to_string());
        bind.push(SqlValue::Text(status.as_str().to_string()));
    }

    if let Some(kind) = filter.kind {
        conditions.push("i.kind = ?".to_string());
        bind.push(SqlValue::Text(kind.as_str().to_string()));
    }

    if let Some(raw_tag) = &filter.tag {
        let tag = normalize_tag(raw_tag)?;
        conditions.push(
            "EXISTS (SELECT 1 FROM item_tags t WHERE t.item_id = i.id AND t.tag = ?)".to_string(),
        );
        bind.push(SqlValue::Text(tag));
    }

    Ok(Some(ListQueryParts {
        joins,
        conditions,
        bind,
    }))
}

fn map_item_summary_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ItemSummary> {
    let kind_str: String = r.get(2)?;
    let status_str: String = r.get(3)?;
    let pinned_int: i64 = r.get(4)?;
    let comment_count: i64 = r.get(11)?;
    Ok(ItemSummary {
        id: r.get(0)?,
        repo: r.get(1)?,
        kind: parse_enum(&kind_str, "kind")?,
        status: parse_enum(&status_str, "status")?,
        pinned: pinned_int != 0,
        title: r.get(5)?,
        author: r.get(6)?,
        branch: r.get(7)?,
        commit_sha: r.get(8)?,
        tags: Vec::new(),
        comment_count: u32::try_from(comment_count).unwrap_or(u32::MAX),
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
    })
}

fn hydrate_item_tags(conn: &Connection, items: &mut [ItemSummary]) -> Result<(), ServerError> {
    if items.is_empty() {
        return Ok(());
    }
    let mut tags_map: HashMap<i64, Vec<String>> = HashMap::new();
    let placeholders = std::iter::repeat_n("?", items.len())
        .collect::<Vec<_>>()
        .join(", ");
    let tag_sql = format!(
        "SELECT item_id, tag FROM item_tags WHERE item_id IN ({placeholders}) ORDER BY tag ASC"
    );
    let ids: Vec<SqlValue> = items.iter().map(|it| SqlValue::Integer(it.id)).collect();
    let mut tag_stmt = conn.prepare(&tag_sql)?;
    let rows = tag_stmt.query_map(params_from_iter(ids), |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (item_id, tag) = row?;
        tags_map.entry(item_id).or_default().push(tag);
    }
    for item in items {
        if let Some(tags) = tags_map.remove(&item.id) {
            item.tags = tags;
        }
    }
    Ok(())
}

fn query_repos(conn: &Connection) -> Result<Vec<String>, ServerError> {
    let mut stmt = conn.prepare("SELECT DISTINCT repo FROM items ORDER BY repo ASC")?;
    let repos = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(repos)
}

fn query_item(conn: &Connection, id: i64) -> Result<ThreadDetail, ServerError> {
    let item = conn
        .query_row(
            "SELECT id, repo, kind, status, pinned, title, body, author, branch, commit_sha, created_at, updated_at
             FROM items WHERE id = ?1",
            params![id],
            |r| {
                let kind_str: String = r.get(2)?;
                let status_str: String = r.get(3)?;
                let pinned_int: i64 = r.get(4)?;
                Ok(Item {
                    id: r.get(0)?,
                    repo: r.get(1)?,
                    kind: parse_enum(&kind_str, "kind")?,
                    status: parse_enum(&status_str, "status")?,
                    pinned: pinned_int != 0,
                    title: r.get(5)?,
                    body: r.get(6)?,
                    author: r.get(7)?,
                    branch: r.get(8)?,
                    commit_sha: r.get(9)?,
                    created_at: r.get(10)?,
                    updated_at: r.get(11)?,
                })
            },
        )
        .optional()?
        .ok_or_else(|| ServerError::NotFound(format!("item #{id} not found")))?;

    let tags = {
        let mut stmt =
            conn.prepare("SELECT tag FROM item_tags WHERE item_id = ?1 ORDER BY tag ASC")?;
        stmt.query_map(params![id], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?
    };

    let mut item_code_refs = Vec::new();
    let mut comment_code_refs: HashMap<i64, Vec<CodeRef>> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, item_id, comment_id, ref_key, commit_sha, path, start_line, end_line, highlight_line, content
             FROM code_refs WHERE item_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![id], map_code_ref_row)?;
        for row in rows {
            let code_ref = row?;
            if let Some(cid) = code_ref.comment_id {
                comment_code_refs.entry(cid).or_default().push(code_ref);
            } else {
                item_code_refs.push(code_ref);
            }
        }
    }

    let comments = {
        let mut stmt = conn.prepare(
            "SELECT id, item_id, author, body, created_at, updated_at
             FROM comments WHERE item_id = ?1 ORDER BY created_at ASC, id ASC",
        )?;
        let rows: Vec<Comment> = stmt
            .query_map(params![id], map_comment_row)?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter()
            .map(|comment| {
                let refs = comment_code_refs.remove(&comment.id).unwrap_or_default();
                CommentDetail {
                    comment,
                    code_refs: refs,
                }
            })
            .collect()
    };

    let commit_links = {
        let mut stmt = conn.prepare(
            "SELECT id, item_id, repo, commit_sha, author, summary, action, created_at
             FROM commit_links WHERE item_id = ?1 ORDER BY created_at ASC, id ASC",
        )?;
        stmt.query_map(params![id], |r| {
            let action_str: String = r.get(6)?;
            Ok(CommitLink {
                id: r.get(0)?,
                item_id: r.get(1)?,
                repo: r.get(2)?,
                commit_sha: r.get(3)?,
                author: r.get(4)?,
                summary: r.get(5)?,
                action: parse_enum::<CommitAction>(&action_str, "action")?,
                created_at: r.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };

    Ok(ThreadDetail {
        item,
        tags,
        code_refs: item_code_refs,
        comments,
        commit_links,
    })
}

/// Strictly read-only SQLite handle for companion readers such as `lore-web`.
///
/// Opens with `SQLITE_OPEN_READ_ONLY`, `busy_timeout = 5000`, `foreign_keys = ON`,
/// and `query_only = ON`, never attempting migrations or `journal_mode` changes.
pub struct ReadOnlyStore {
    conn: Connection,
}

impl ReadOnlyStore {
    pub fn open(path: &Path) -> Result<Self, ServerError> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA query_only = ON;")?;

        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version == 0 {
            return Err(ServerError::Internal(
                "database is not initialized (run lored first)".to_string(),
            ));
        }
        if version > SCHEMA_VERSION {
            return Err(ServerError::Internal(format!(
                "database schema version {version} is newer than supported version {SCHEMA_VERSION}"
            )));
        }

        Ok(Self { conn })
    }

    pub fn check_health(&self) -> Result<(), ServerError> {
        let _: i64 = self.conn.query_row("SELECT 1", [], |r| r.get(0))?;
        Ok(())
    }

    pub fn list_repos(&self) -> Result<Vec<String>, ServerError> {
        query_repos(&self.conn)
    }

    pub fn list_items_page(
        &self,
        filter: &ListItemsFilter,
        page: u32,
        page_size: u32,
    ) -> Result<ItemPage, ServerError> {
        let page = page.max(1);
        let page_size = page_size.max(1);

        let Some(ListQueryParts {
            joins,
            conditions,
            bind,
        }) = build_list_query_parts(filter)?
        else {
            return Ok(ItemPage {
                items: Vec::new(),
                total_count: 0,
                page,
                page_size,
            });
        };

        let where_clause = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };

        let count_sql = format!("SELECT COUNT(*) FROM items i{joins}{where_clause}");
        let total_count_i64: i64 =
            match self
                .conn
                .query_row(&count_sql, params_from_iter(bind.iter().cloned()), |r| {
                    r.get(0)
                }) {
                Ok(n) => n,
                Err(err) if is_fts5_syntax_error(&err) => {
                    return Ok(ItemPage {
                        items: Vec::new(),
                        total_count: 0,
                        page,
                        page_size,
                    });
                }
                Err(err) => return Err(err.into()),
            };
        let total_count = u64::try_from(total_count_i64).unwrap_or(0);

        let offset = i64::from(page - 1) * i64::from(page_size);
        let mut list_bind = bind;
        list_bind.push(SqlValue::Integer(i64::from(page_size)));
        list_bind.push(SqlValue::Integer(offset));

        let list_sql = format!(
            "SELECT i.id, i.repo, i.kind, i.status, i.pinned, i.title, i.author, i.branch,
                    i.commit_sha, i.created_at, i.updated_at,
                    (SELECT COUNT(*) FROM comments c WHERE c.item_id = i.id) AS comment_count
             FROM items i{joins}{where_clause}
             ORDER BY i.pinned DESC, i.updated_at DESC, i.id DESC
             LIMIT ? OFFSET ?"
        );

        let mut stmt = match self.conn.prepare(&list_sql) {
            Ok(s) => s,
            Err(err) if is_fts5_syntax_error(&err) => {
                return Ok(ItemPage {
                    items: Vec::new(),
                    total_count: 0,
                    page,
                    page_size,
                });
            }
            Err(err) => return Err(err.into()),
        };

        let mut items: Vec<ItemSummary> = match stmt
            .query_map(params_from_iter(list_bind), map_item_summary_row)
            .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        {
            Ok(items) => items,
            Err(err) if is_fts5_syntax_error(&err) => {
                return Ok(ItemPage {
                    items: Vec::new(),
                    total_count: 0,
                    page,
                    page_size,
                });
            }
            Err(err) => return Err(err.into()),
        };

        hydrate_item_tags(&self.conn, &mut items)?;

        Ok(ItemPage {
            items,
            total_count,
            page,
            page_size,
        })
    }

    pub fn get_item(&self, id: i64) -> Result<ThreadDetail, ServerError> {
        query_item(&self.conn, id)
    }
}

/// SQLite-backed persistence store for `lored`.
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Opens (or creates) the SQLite database at `path`, enables WAL mode,
    /// `busy_timeout = 5000`, `foreign_keys = ON`, and runs pending migrations.
    pub fn open(path: &Path) -> Result<Self, ServerError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let mut conn = Connection::open(path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;

        // Transitioning a newly created DB to WAL requires an exclusive lock; SQLite can
        // return SQLITE_BUSY immediately without honoring busy_timeout when two processes
        // race on startup, so retry boundedly with jitter.
        let deadline = Instant::now() + BUSY_TIMEOUT;
        let mut backoff_ms: u64 = 5;
        let mut attempt: u64 = 0;
        loop {
            let init_res: Result<(), ServerError> = (|| {
                let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
                if !mode.eq_ignore_ascii_case("wal") {
                    let _: String =
                        conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
                }
                migrate(&mut conn)?;
                Ok(())
            })();

            match init_res {
                Ok(()) => break,
                Err(err) if is_sqlite_busy(&err) && Instant::now() < deadline => {
                    let jitter_ms = (u64::from(std::process::id()).wrapping_add(attempt * 7)) % 11;
                    let sleep_dur = Duration::from_millis(backoff_ms + jitter_ms);
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(err);
                    }
                    thread::sleep(sleep_dur.min(remaining));
                    backoff_ms = (backoff_ms * 2).min(100);
                    attempt += 1;
                }
                Err(err) => return Err(err),
            }
        }
        Ok(Self { conn })
    }

    pub fn list_repos(&self) -> Result<Vec<String>, ServerError> {
        query_repos(&self.conn)
    }

    pub fn list_items(&self, filter: &ListItemsFilter) -> Result<Vec<ItemSummary>, ServerError> {
        let Some(ListQueryParts {
            joins,
            conditions,
            mut bind,
        }) = build_list_query_parts(filter)?
        else {
            return Ok(Vec::new());
        };

        let mut sql = format!(
            "SELECT i.id, i.repo, i.kind, i.status, i.pinned, i.title, i.author, i.branch,
                    i.commit_sha, i.created_at, i.updated_at,
                    (SELECT COUNT(*) FROM comments c WHERE c.item_id = i.id) AS comment_count
             FROM items i{joins}"
        );

        if !conditions.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conditions.join(" AND "));
        }

        sql.push_str(" ORDER BY i.pinned DESC, i.updated_at DESC, i.id DESC");

        if let Some(limit) = filter.limit {
            sql.push_str(" LIMIT ?");
            bind.push(SqlValue::Integer(i64::from(limit)));
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let mut items: Vec<ItemSummary> = stmt
            .query_map(params_from_iter(bind), map_item_summary_row)?
            .collect::<rusqlite::Result<_>>()?;

        hydrate_item_tags(&self.conn, &mut items)?;
        Ok(items)
    }

    pub fn get_item(&self, id: i64) -> Result<ThreadDetail, ServerError> {
        query_item(&self.conn, id)
    }

    pub fn get_item_repo_and_author(&self, id: i64) -> Result<(String, String), ServerError> {
        self.conn
            .query_row(
                "SELECT repo, author FROM items WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| ServerError::NotFound(format!("item #{id} not found")))
    }

    pub fn get_comment_item_repo_and_author(
        &self,
        comment_id: i64,
    ) -> Result<(i64, String, String), ServerError> {
        self.conn
            .query_row(
                "SELECT c.item_id, i.repo, c.author
                 FROM comments c
                 JOIN items i ON i.id = c.item_id
                 WHERE c.id = ?1",
                params![comment_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or_else(|| ServerError::NotFound(format!("comment #{comment_id} not found")))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_item(
        &mut self,
        author: &str,
        repo: &str,
        kind: ItemKind,
        title: &str,
        body: &str,
        branch: Option<&str>,
        commit_sha: Option<&str>,
        tags: &[String],
        code_refs: &[ResolvedCodeRef],
    ) -> Result<ThreadDetail, ServerError> {
        let safe_repo = validate_repo_name(repo)?;
        let trimmed_title = title.trim();
        if trimmed_title.is_empty() {
            return Err(ServerError::InvalidRequest(
                "item title cannot be empty".to_string(),
            ));
        }
        let normalized_tags = normalize_tags(tags)?;
        let now = now_utc();

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO items (repo, kind, status, pinned, title, body, author, branch, commit_sha, created_at, updated_at)
             VALUES (?1, ?2, 'open', 0, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
            params![
                safe_repo,
                kind.as_str(),
                trimmed_title,
                body,
                author,
                branch,
                commit_sha,
                now,
            ],
        )?;
        let item_id = tx.last_insert_rowid();

        replace_item_tags(&tx, item_id, &normalized_tags)?;
        insert_code_refs(&tx, item_id, None, code_refs)?;
        sync_item_fts(&tx, item_id)?;
        tx.commit()?;

        self.get_item(item_id)
    }

    pub fn update_item(
        &mut self,
        caller: &str,
        id: i64,
        title: Option<&str>,
        body: Option<&str>,
        kind: Option<ItemKind>,
        code_refs: Option<&[ResolvedCodeRef]>,
    ) -> Result<ThreadDetail, ServerError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(String, String, String, String)> = tx
            .query_row(
                "SELECT author, title, body, kind FROM items WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((author, cur_title, cur_body, cur_kind)) = row else {
            return Err(ServerError::NotFound(format!("item #{id} not found")));
        };
        if author != caller {
            return Err(ServerError::Forbidden(format!(
                "only the author ('{author}') may edit item #{id}"
            )));
        }

        let new_title = match title {
            Some(t) => {
                let trimmed = t.trim();
                if trimmed.is_empty() {
                    return Err(ServerError::InvalidRequest(
                        "item title cannot be empty".to_string(),
                    ));
                }
                trimmed.to_string()
            }
            None => cur_title,
        };
        let new_body = body.map_or(cur_body, str::to_string);
        let new_kind = kind.map_or(cur_kind, |k| k.as_str().to_string());
        let now = now_utc();

        tx.execute(
            "UPDATE items SET title = ?1, body = ?2, kind = ?3, updated_at = ?4 WHERE id = ?5",
            params![new_title, new_body, new_kind, now, id],
        )?;

        if let Some(refs) = code_refs {
            tx.execute(
                "DELETE FROM code_refs WHERE item_id = ?1 AND comment_id IS NULL",
                params![id],
            )?;
            insert_code_refs(&tx, id, None, refs)?;
        }

        sync_item_fts(&tx, id)?;
        tx.commit()?;

        self.get_item(id)
    }

    pub fn delete_item(&mut self, caller: &str, id: i64) -> Result<i64, ServerError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let author: Option<String> = tx
            .query_row("SELECT author FROM items WHERE id = ?1", params![id], |r| {
                r.get(0)
            })
            .optional()?;
        let Some(author) = author else {
            return Err(ServerError::NotFound(format!("item #{id} not found")));
        };
        if author != caller {
            return Err(ServerError::Forbidden(format!(
                "only the author ('{author}') may delete item #{id}"
            )));
        }

        tx.execute("DELETE FROM items_fts WHERE rowid = ?1", params![id])?;
        tx.execute("DELETE FROM items WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(id)
    }

    pub fn set_item_status(
        &mut self,
        id: i64,
        status: ItemStatus,
    ) -> Result<ThreadDetail, ServerError> {
        let now = now_utc();
        let changed = self.conn.execute(
            "UPDATE items SET status = ?1, updated_at = ?2 WHERE id = ?3",
            params![status.as_str(), now, id],
        )?;
        if changed == 0 {
            return Err(ServerError::NotFound(format!("item #{id} not found")));
        }
        self.get_item(id)
    }

    pub fn set_item_pinned(&mut self, id: i64, pinned: bool) -> Result<ThreadDetail, ServerError> {
        let changed = self.conn.execute(
            "UPDATE items SET pinned = ?1 WHERE id = ?2",
            params![i64::from(pinned), id],
        )?;
        if changed == 0 {
            return Err(ServerError::NotFound(format!("item #{id} not found")));
        }
        self.get_item(id)
    }

    pub fn set_item_tags(&mut self, id: i64, tags: &[String]) -> Result<ThreadDetail, ServerError> {
        let normalized = normalize_tags(tags)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists: Option<i64> = tx
            .query_row("SELECT id FROM items WHERE id = ?1", params![id], |r| {
                r.get(0)
            })
            .optional()?;
        if exists.is_none() {
            return Err(ServerError::NotFound(format!("item #{id} not found")));
        }
        replace_item_tags(&tx, id, &normalized)?;
        tx.commit()?;
        self.get_item(id)
    }

    pub fn add_comment(
        &mut self,
        caller: &str,
        item_id: i64,
        body: &str,
        code_refs: &[ResolvedCodeRef],
    ) -> Result<CommentDetail, ServerError> {
        if body.trim().is_empty() {
            return Err(ServerError::InvalidRequest(
                "comment body cannot be empty".to_string(),
            ));
        }

        let now = now_utc();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT id FROM items WHERE id = ?1",
                params![item_id],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Err(ServerError::NotFound(format!("item #{item_id} not found")));
        }

        tx.execute(
            "INSERT INTO comments (item_id, author, body, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)",
            params![item_id, caller, body, now],
        )?;
        let comment_id = tx.last_insert_rowid();

        insert_code_refs(&tx, item_id, Some(comment_id), code_refs)?;
        tx.execute(
            "UPDATE items SET updated_at = ?1 WHERE id = ?2",
            params![now, item_id],
        )?;
        sync_item_fts(&tx, item_id)?;
        tx.commit()?;

        self.get_comment(comment_id)
    }

    pub fn update_comment(
        &mut self,
        caller: &str,
        id: i64,
        body: &str,
        code_refs: Option<&[ResolvedCodeRef]>,
    ) -> Result<CommentDetail, ServerError> {
        if body.trim().is_empty() {
            return Err(ServerError::InvalidRequest(
                "comment body cannot be empty".to_string(),
            ));
        }

        let now = now_utc();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(i64, String)> = tx
            .query_row(
                "SELECT item_id, author FROM comments WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((item_id, author)) = row else {
            return Err(ServerError::NotFound(format!("comment #{id} not found")));
        };
        if author != caller {
            return Err(ServerError::Forbidden(format!(
                "only the author ('{author}') may edit comment #{id}"
            )));
        }

        tx.execute(
            "UPDATE comments SET body = ?1, updated_at = ?2 WHERE id = ?3",
            params![body, now, id],
        )?;
        if let Some(refs) = code_refs {
            tx.execute("DELETE FROM code_refs WHERE comment_id = ?1", params![id])?;
            insert_code_refs(&tx, item_id, Some(id), refs)?;
        }
        tx.execute(
            "UPDATE items SET updated_at = ?1 WHERE id = ?2",
            params![now, item_id],
        )?;
        sync_item_fts(&tx, item_id)?;
        tx.commit()?;

        self.get_comment(id)
    }

    pub fn delete_comment(&mut self, caller: &str, id: i64) -> Result<i64, ServerError> {
        let now = now_utc();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(i64, String)> = tx
            .query_row(
                "SELECT item_id, author FROM comments WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((item_id, author)) = row else {
            return Err(ServerError::NotFound(format!("comment #{id} not found")));
        };
        if author != caller {
            return Err(ServerError::Forbidden(format!(
                "only the author ('{author}') may delete comment #{id}"
            )));
        }

        tx.execute("DELETE FROM comments WHERE id = ?1", params![id])?;
        tx.execute(
            "UPDATE items SET updated_at = ?1 WHERE id = ?2",
            params![now, item_id],
        )?;
        sync_item_fts(&tx, item_id)?;
        tx.commit()?;
        Ok(id)
    }

    fn get_comment(&self, id: i64) -> Result<CommentDetail, ServerError> {
        let comment = self
            .conn
            .query_row(
                "SELECT id, item_id, author, body, created_at, updated_at FROM comments WHERE id = ?1",
                params![id],
                map_comment_row,
            )
            .optional()?
            .ok_or_else(|| ServerError::NotFound(format!("comment #{id} not found")))?;

        let mut stmt = self.conn.prepare(
            "SELECT id, item_id, comment_id, ref_key, commit_sha, path, start_line, end_line, highlight_line, content
             FROM code_refs WHERE comment_id = ?1 ORDER BY id ASC",
        )?;
        let code_refs = stmt
            .query_map(params![id], map_code_ref_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        Ok(CommentDetail { comment, code_refs })
    }

    pub fn digest(&self, since_utc: &str, repo: Option<&str>) -> Result<DigestReport, ServerError> {
        let mut sql = String::from(
            "SELECT i.id, i.repo, i.kind, i.status, i.title, i.author, i.created_at, i.updated_at,
                    (SELECT COUNT(*) FROM comments c WHERE c.item_id = i.id AND c.created_at >= ?1) AS new_comment_count,
                    (SELECT COUNT(*) FROM commit_links cl WHERE cl.item_id = i.id AND cl.created_at >= ?1) AS new_commit_link_count
             FROM items i
             WHERE (i.created_at >= ?1
                 OR i.updated_at >= ?1
                 OR EXISTS (SELECT 1 FROM comments c WHERE c.item_id = i.id AND c.created_at >= ?1))",
        );
        let mut bind: Vec<SqlValue> = vec![SqlValue::Text(since_utc.to_string())];

        if let Some(raw_repo) = repo {
            let safe_repo = validate_repo_name(raw_repo)?;
            sql.push_str(" AND i.repo = ?2");
            bind.push(SqlValue::Text(safe_repo));
        }

        sql.push_str(" ORDER BY i.repo ASC, i.updated_at DESC, i.id DESC");

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(bind), |r| {
            let kind_str: String = r.get(2)?;
            let status_str: String = r.get(3)?;
            let created_at: String = r.get(6)?;
            let updated_at: String = r.get(7)?;
            let new_comment_count: i64 = r.get(8)?;
            let new_commit_link_count: i64 = r.get(9)?;
            let status: ItemStatus = parse_enum(&status_str, "status")?;
            let created_in_window = created_at.as_str() >= since_utc;
            let closed_in_window = status == ItemStatus::Closed && updated_at.as_str() >= since_utc;

            Ok(DigestEntry {
                id: r.get(0)?,
                repo: r.get(1)?,
                kind: parse_enum(&kind_str, "kind")?,
                status,
                title: r.get(4)?,
                author: r.get(5)?,
                created_in_window,
                closed_in_window,
                new_comment_count: u32::try_from(new_comment_count).unwrap_or(u32::MAX),
                new_commit_link_count: u32::try_from(new_commit_link_count).unwrap_or(u32::MAX),
                updated_at,
            })
        })?;

        let mut repos: Vec<DigestRepoGroup> = Vec::new();
        for row in rows {
            let entry = row?;
            if let Some(last) = repos.last_mut()
                && last.repo == entry.repo
            {
                last.entries.push(entry);
            } else {
                let repo_name = entry.repo.clone();
                repos.push(DigestRepoGroup {
                    repo: repo_name,
                    entries: vec![entry],
                });
            }
        }

        Ok(DigestReport {
            since: since_utc.to_string(),
            repos,
        })
    }

    /// Idempotently ingests commit links for `repo`, bumping `items.updated_at` and closing
    /// items on newly inserted `fixes` links. Duplicate `(item_id, repo, commit_sha)` rows
    /// are ignored without modifying `items`, so manually reopened items stay open.
    pub fn ingest_commit_links(
        &mut self,
        repo: &str,
        links: &[CommitLinkIngest],
    ) -> Result<IngestStats, ServerError> {
        let safe_repo = validate_repo_name(repo)?;
        let mut stats = IngestStats::default();
        if links.is_empty() {
            return Ok(stats);
        }

        let now = now_utc();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut exists_stmt = tx.prepare("SELECT 1 FROM items WHERE id = ?1")?;
            let mut insert_stmt = tx.prepare(
                "INSERT OR IGNORE INTO commit_links (item_id, repo, commit_sha, author, summary, action, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            let mut touch_stmt = tx.prepare("UPDATE items SET updated_at = ?1 WHERE id = ?2")?;
            let mut close_stmt =
                tx.prepare("UPDATE items SET status = 'closed', updated_at = ?1 WHERE id = ?2")?;

            for link in links {
                let exists: Option<i64> = exists_stmt
                    .query_row(params![link.item_id], |r| r.get(0))
                    .optional()?;
                if exists.is_none() {
                    stats.skipped_missing_items += 1;
                    continue;
                }

                let changed = insert_stmt.execute(params![
                    link.item_id,
                    safe_repo,
                    link.commit_sha,
                    link.author,
                    link.summary,
                    link.action.as_str(),
                    now,
                ])?;

                if changed == 0 {
                    stats.duplicate_links += 1;
                    continue;
                }

                stats.inserted_links += 1;
                if link.action == CommitAction::Fixes {
                    close_stmt.execute(params![now, link.item_id])?;
                    stats.closed_items += 1;
                } else {
                    touch_stmt.execute(params![now, link.item_id])?;
                }
            }
        }
        tx.commit()?;
        Ok(stats)
    }
}

/// Computes an ISO-8601 UTC cutoff timestamp `since_secs` seconds before now.
pub fn compute_since_utc(since_secs: u64) -> Result<String, ServerError> {
    if since_secs == 0 {
        return Err(ServerError::InvalidRequest(
            "digest duration must be greater than 0".to_string(),
        ));
    }
    let secs = i64::try_from(since_secs)
        .map_err(|_| ServerError::InvalidRequest("digest duration is too large".to_string()))?;
    let delta = TimeDelta::try_seconds(secs).ok_or_else(|| {
        ServerError::InvalidRequest("digest duration is out of range".to_string())
    })?;
    Ok((Utc::now() - delta).to_rfc3339_opts(SecondsFormat::Micros, true))
}

fn migrate(conn: &mut Connection) -> Result<(), ServerError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(ServerError::Internal(format!(
            "database schema version {version} is newer than supported version {SCHEMA_VERSION}"
        )));
    }
    if version == SCHEMA_VERSION {
        return Ok(());
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let inner_version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if inner_version == 0 {
        tx.execute_batch(MIGRATION_V1)?;
    } else if inner_version > SCHEMA_VERSION {
        return Err(ServerError::Internal(format!(
            "database schema version {inner_version} is newer than supported version {SCHEMA_VERSION}"
        )));
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn open_temp_store() -> (TempDir, Store) {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("nested").join("lore.db");
        let store = Store::open(&db_path).expect("open store");
        (dir, store)
    }

    #[test]
    fn pragmas_and_schema_version() {
        let (_dir, store) = open_temp_store();

        let journal_mode: String = store
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .expect("journal_mode");
        let busy_timeout: i64 = store
            .conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .expect("busy_timeout");
        let foreign_keys: i64 = store
            .conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .expect("foreign_keys");
        let user_version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .expect("user_version");

        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        assert_eq!(busy_timeout, 5000);
        assert_eq!(foreign_keys, 1);
        assert_eq!(user_version, 1);
    }

    #[test]
    fn commit_links_constraints_read_and_cascade() {
        let (_dir, mut store) = open_temp_store();

        let detail = store
            .create_item(
                "alice",
                "billing",
                ItemKind::Issue,
                "Retry loop",
                "body text",
                Some("main"),
                Some("abc123"),
                &["Bug".to_string()],
                &[ResolvedCodeRef {
                    ref_key: "src/sync.rs:1".to_string(),
                    commit_sha: "abc123".to_string(),
                    path: "src/sync.rs".to_string(),
                    start_line: 1,
                    end_line: 1,
                    highlight_line: Some(1),
                    content: "fn retry() {}".to_string(),
                }],
            )
            .expect("create item");
        let item_id = detail.item.id;

        store
            .add_comment("bob", item_id, "comment body", &[])
            .expect("add comment");

        store
            .conn
            .execute(
                "INSERT INTO commit_links (item_id, repo, commit_sha, author, summary, action, created_at)
                 VALUES (?1, 'billing', 'sha1', 'bob', 'Refs #1', 'refs', '2026-12-25T10:00:00.000000Z')",
                params![item_id],
            )
            .expect("insert refs commit link");

        store
            .conn
            .execute(
                "INSERT INTO commit_links (item_id, repo, commit_sha, author, summary, action, created_at)
                 VALUES (?1, 'billing', 'sha2', 'bob', 'Fixes #1', 'fixes', '2026-12-25T10:01:00.000000Z')",
                params![item_id],
            )
            .expect("insert fixes commit link");

        // Duplicate (item_id, repo, commit_sha) must fail on plain INSERT.
        let dup = store.conn.execute(
            "INSERT INTO commit_links (item_id, repo, commit_sha, author, summary, action, created_at)
             VALUES (?1, 'billing', 'sha1', 'bob', 'dup', 'refs', '2026-12-25T10:02:00.000000Z')",
            params![item_id],
        );
        assert!(dup.is_err(), "duplicate commit link should fail UNIQUE");

        // INSERT OR IGNORE is idempotent.
        let ignored = store
            .conn
            .execute(
                "INSERT OR IGNORE INTO commit_links (item_id, repo, commit_sha, author, summary, action, created_at)
                 VALUES (?1, 'billing', 'sha1', 'bob', 'dup', 'refs', '2026-12-25T10:02:00.000000Z')",
                params![item_id],
            )
            .expect("insert or ignore");
        assert_eq!(ignored, 0);

        // Invalid action must violate CHECK.
        let bad_action = store.conn.execute(
            "INSERT INTO commit_links (item_id, repo, commit_sha, author, summary, action, created_at)
             VALUES (?1, 'billing', 'sha3', 'bob', 'bad', 'mentions', '2026-12-25T10:03:00.000000Z')",
            params![item_id],
        );
        assert!(bad_action.is_err(), "invalid action should fail CHECK");

        let loaded = store.get_item(item_id).expect("get item");
        assert_eq!(loaded.commit_links.len(), 2);
        assert_eq!(loaded.commit_links[0].action, CommitAction::Refs);
        assert_eq!(loaded.commit_links[1].action, CommitAction::Fixes);

        // Delete cascades across all child tables and FTS5.
        store.delete_item("alice", item_id).expect("delete item");
        for table in ["comments", "item_tags", "code_refs", "commit_links"] {
            let count: i64 = store
                .conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE item_id = ?1"),
                    params![item_id],
                    |r| r.get(0),
                )
                .expect("count");
            assert_eq!(count, 0, "{table} should be emptied by cascade");
        }
        let fts_count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM items_fts WHERE rowid = ?1",
                params![item_id],
                |r| r.get(0),
            )
            .expect("fts count");
        assert_eq!(fts_count, 0);
    }

    #[test]
    fn fts_query_sanitization() {
        assert_eq!(build_fts_query(""), FtsQuery::Empty);
        assert_eq!(build_fts_query("   \t\n "), FtsQuery::Empty);
        assert_eq!(build_fts_query("---"), FtsQuery::NoMatch);
        assert_eq!(build_fts_query("\"\" !!!"), FtsQuery::NoMatch);
        assert_eq!(
            build_fts_query("retry backoff"),
            FtsQuery::Match("\"retry\"* \"backoff\"*".to_string())
        );
        assert_eq!(
            build_fts_query("\"exact phrase\" token"),
            FtsQuery::Match("\"exact phrase\" \"token\"*".to_string())
        );
        assert_eq!(
            build_fts_query("src/sync.rs:112"),
            FtsQuery::Match("\"src/sync.rs:112\"*".to_string())
        );
        assert_eq!(
            build_fts_query("retry-backoff"),
            FtsQuery::Match("\"retry-backoff\"*".to_string())
        );
        assert_eq!(
            build_fts_query("\"unclosed quote"),
            FtsQuery::Match("\"unclosed\"* \"quote\"*".to_string())
        );
    }

    #[test]
    fn digest_window_grouping_counts_and_repo_filter() {
        let (_dir, mut store) = open_temp_store();

        let old_ts = "2020-01-01T00:00:00.000000Z";
        let mid_ts = "2026-06-01T12:00:00.000000Z";
        let new_ts = "2026-06-02T12:00:00.000000Z";

        let item1 = store
            .create_item(
                "alice",
                "alpha",
                ItemKind::Issue,
                "Old untouched",
                "body",
                None,
                None,
                &[],
                &[],
            )
            .unwrap()
            .item
            .id;
        store
            .conn
            .execute(
                "UPDATE items SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
                params![old_ts, item1],
            )
            .unwrap();

        let item2 = store
            .create_item(
                "bob",
                "alpha",
                ItemKind::Issue,
                "Closed with reply and commit",
                "body",
                None,
                None,
                &[],
                &[],
            )
            .unwrap()
            .item
            .id;
        store
            .conn
            .execute(
                "UPDATE items SET created_at = ?1, updated_at = ?2, status = 'closed' WHERE id = ?3",
                params![old_ts, new_ts, item2],
            )
            .unwrap();
        let c_old = store
            .add_comment("alice", item2, "old reply", &[])
            .unwrap()
            .comment
            .id;
        let c_new = store
            .add_comment("carol", item2, "new reply", &[])
            .unwrap()
            .comment
            .id;
        store
            .conn
            .execute(
                "UPDATE comments SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
                params![old_ts, c_old],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE comments SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
                params![new_ts, c_new],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO commit_links (item_id, repo, commit_sha, author, summary, action, created_at)
                 VALUES (?1, 'alpha', 'abc123', 'dave', 'Fixes #2', 'fixes', ?2)",
                params![item2, new_ts],
            )
            .unwrap();

        let item3 = store
            .create_item(
                "alice",
                "beta",
                ItemKind::Discussion,
                "Brand new discussion",
                "body",
                None,
                None,
                &[],
                &[],
            )
            .unwrap()
            .item
            .id;
        store
            .conn
            .execute(
                "UPDATE items SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
                params![new_ts, item3],
            )
            .unwrap();

        let report = store.digest(mid_ts, None).unwrap();
        assert_eq!(report.repos.len(), 2);
        assert_eq!(report.repos[0].repo, "alpha");
        assert_eq!(report.repos[0].entries.len(), 1);
        let e2 = &report.repos[0].entries[0];
        assert_eq!(e2.id, item2);
        assert!(!e2.created_in_window);
        assert!(e2.closed_in_window);
        assert_eq!(e2.new_comment_count, 1);
        assert_eq!(e2.new_commit_link_count, 1);

        assert_eq!(report.repos[1].repo, "beta");
        assert_eq!(report.repos[1].entries.len(), 1);
        assert!(report.repos[1].entries[0].created_in_window);
        assert!(!report.repos[1].entries[0].closed_in_window);

        let filtered = store.digest(mid_ts, Some("beta")).unwrap();
        assert_eq!(filtered.repos.len(), 1);
        assert_eq!(filtered.repos[0].repo, "beta");

        let empty = store.digest("2027-01-01T00:00:00.000000Z", None).unwrap();
        assert!(empty.repos.is_empty());
    }

    #[test]
    fn concurrent_open_initializes_wal_without_busy_error() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("concurrent.db");
        let threads = 6;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));

        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let path = db_path.clone();
                let bar = std::sync::Arc::clone(&barrier);
                thread::spawn(move || {
                    bar.wait();
                    let store = Store::open(&path).expect("concurrent Store::open should succeed");
                    let mode: String = store
                        .conn
                        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                        .expect("query journal_mode");
                    assert_eq!(mode.to_lowercase(), "wal");
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("thread should not panic");
        }
    }

    #[test]
    fn read_only_store_reads_wal_concurrently_and_rejects_writes() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("lore.db");
        let mut writer = Store::open(&db_path).expect("open writer");
        writer
            .create_item(
                "alice",
                "billing",
                ItemKind::Issue,
                "First",
                "body one",
                None,
                None,
                &["bug".to_string()],
                &[],
            )
            .expect("seed first");

        let reader = ReadOnlyStore::open(&db_path).expect("open read-only");
        reader.check_health().expect("health ok");

        // Writes must fail at the SQLite layer on ReadOnlyStore.
        let write_res = reader.conn.execute(
            "INSERT INTO items (repo, kind, status, pinned, title, body, author, created_at, updated_at)
             VALUES ('billing', 'issue', 'open', 0, 'Nope', '', 'mallory', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        );
        assert!(
            write_res.is_err(),
            "read-only connection must reject writes"
        );

        // Writer can still insert while reader is open, and reader sees new rows.
        writer
            .create_item(
                "bob",
                "core",
                ItemKind::Discussion,
                "Second",
                "body two",
                None,
                None,
                &[],
                &[],
            )
            .expect("seed second");
        writer
            .create_item(
                "carol",
                "billing",
                ItemKind::Issue,
                "Third",
                "body three",
                None,
                None,
                &[],
                &[],
            )
            .expect("seed third");

        assert_eq!(reader.list_repos().expect("repos"), vec!["billing", "core"]);

        let page1 = reader
            .list_items_page(&ListItemsFilter::default(), 1, 2)
            .expect("page 1");
        assert_eq!(page1.total_count, 3);
        assert_eq!(page1.page, 1);
        assert_eq!(page1.page_size, 2);
        assert_eq!(page1.items.len(), 2);

        let page2 = reader
            .list_items_page(&ListItemsFilter::default(), 2, 2)
            .expect("page 2");
        assert_eq!(page2.total_count, 3);
        assert_eq!(page2.items.len(), 1);
        assert_eq!(page2.items[0].tags, vec!["bug"]);

        let detail = reader.get_item(page2.items[0].id).expect("get_item");
        assert_eq!(detail.item.title, "First");

        // Punctuation-only query returns empty page without error.
        let nomatch = reader
            .list_items_page(
                &ListItemsFilter {
                    search: Some("--- !!!".to_string()),
                    ..Default::default()
                },
                1,
                25,
            )
            .expect("nomatch");
        assert_eq!(nomatch.total_count, 0);
        assert!(nomatch.items.is_empty());
    }

    #[test]
    fn read_only_store_rejects_uninitialized_db() {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("empty.db");
        let _ = Connection::open(&db_path).expect("create empty db");
        let err = ReadOnlyStore::open(&db_path)
            .err()
            .expect("uninitialized db must fail");
        assert!(
            err.to_string().contains("not initialized"),
            "unexpected error: {err}"
        );
    }
}
