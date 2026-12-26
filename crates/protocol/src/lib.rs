pub mod digest;
pub mod error;
pub mod hook;
pub mod types;
pub mod validation;
pub mod wire;

pub use digest::{format_digest, parse_duration_secs};
pub use error::ProtocolError;
pub use hook::{
    HOOK_PROTOCOL_VERSION, HookCommit, HookIngestStats, HookPushRequest, HookPushResponse,
    MAX_HOOK_AUTHOR_BYTES, MAX_HOOK_COMMITS_PER_BATCH, MAX_HOOK_LINE_BYTES, MAX_HOOK_MESSAGE_BYTES,
    MAX_HOOK_SUMMARY_BYTES, RefUpdate, is_valid_hex_oid, is_zero_oid, parse_post_receive_lines,
    truncate_utf8_bytes, validate_hook_push_request,
};
pub use types::{
    CodeRef, CodeRefInput, Comment, CommentDetail, CommitAction, CommitLink, DigestEntry,
    DigestFormat, DigestRepoGroup, DigestReport, ErrorCode, Item, ItemKind, ItemStatus,
    ItemSummary, ListItemsFilter, MAX_CODE_REF_LINES, MAX_REPO_NAME_LEN, MAX_TAG_LEN,
    PROTOCOL_VERSION, ParsedRefSpec, RefRange, ThreadDetail,
};
pub use validation::{
    SlicedCodeRef, normalize_tag, normalize_tags, parse_ref_spec, slice_code_ref_lines,
    validate_code_ref_input, validate_repo_name, validate_repo_relative_path,
};
pub use wire::{
    Request, RequestEnvelope, Response, ResponseEnvelope, decode_ndjson_line, encode_ndjson_line,
};

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use serde_json::Value;

    use super::*;

    fn sample_item() -> Item {
        Item {
            id: 42,
            repo: "billing".to_string(),
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            pinned: true,
            title: "Retry loop drops backoff".to_string(),
            body: "Details\n@ref src/sync.rs:10-12".to_string(),
            author: "alice".to_string(),
            branch: Some("feat/retry".to_string()),
            commit_sha: Some("abcdef123456".to_string()),
            created_at: "2026-12-25T10:00:00.000000Z".to_string(),
            updated_at: "2026-12-25T10:05:00.000000Z".to_string(),
        }
    }

    fn sample_code_ref() -> CodeRef {
        CodeRef {
            id: 7,
            item_id: 42,
            comment_id: None,
            ref_key: "src/sync.rs:10-12".to_string(),
            commit_sha: "abcdef1234567890".to_string(),
            path: "src/sync.rs".to_string(),
            start_line: 10,
            end_line: 12,
            highlight_line: None,
            content: "let mut delay = 1;\nloop {\n    delay *= 2;\n}".to_string(),
        }
    }

    fn sample_comment_detail() -> CommentDetail {
        CommentDetail {
            comment: Comment {
                id: 9,
                item_id: 42,
                author: "bob".to_string(),
                body: "Good catch".to_string(),
                created_at: "2026-12-25T10:02:00.000000Z".to_string(),
                updated_at: "2026-12-25T10:02:00.000000Z".to_string(),
            },
            code_refs: vec![CodeRef {
                id: 8,
                item_id: 42,
                comment_id: Some(9),
                ref_key: "src/sync.rs:11".to_string(),
                commit_sha: "abcdef1234567890".to_string(),
                path: "src/sync.rs".to_string(),
                start_line: 8,
                end_line: 14,
                highlight_line: Some(11),
                content: "line".to_string(),
            }],
        }
    }

    fn assert_compact_ndjson(line: &str) -> Value {
        assert!(line.ends_with('\n'), "line must end with newline: {line:?}");
        let body = &line[..line.len() - 1];
        assert!(
            !body.contains('\n') && !body.contains('\r'),
            "NDJSON payload must be single-line: {line:?}"
        );
        serde_json::from_str(body).expect("valid JSON")
    }

    #[test]
    fn round_trip_all_request_variants() {
        let requests = vec![
            (
                "hello",
                Request::Hello {
                    protocol_version: PROTOCOL_VERSION,
                },
            ),
            ("list_repos", Request::ListRepos {}),
            (
                "list_items",
                Request::ListItems {
                    filter: ListItemsFilter {
                        repo: Some("billing".to_string()),
                        status: Some(ItemStatus::Open),
                        kind: Some(ItemKind::Issue),
                        tag: Some("backend".to_string()),
                        search: Some("retry".to_string()),
                        limit: Some(50),
                    },
                },
            ),
            ("get_item", Request::GetItem { id: 42 }),
            (
                "create_item",
                Request::CreateItem {
                    repo: "billing".to_string(),
                    kind: ItemKind::Discussion,
                    title: "Title".to_string(),
                    body: "Body".to_string(),
                    branch: Some("main".to_string()),
                    commit_sha: Some("deadbeef".to_string()),
                    tags: vec!["ops".to_string()],
                    code_refs: vec![
                        CodeRefInput::Resolved {
                            ref_key: "src/lib.rs:1-2".to_string(),
                            commit_sha: "deadbeef".to_string(),
                            path: "src/lib.rs".to_string(),
                            start_line: 1,
                            end_line: 2,
                            highlight_line: None,
                            content: "a\nb".to_string(),
                        },
                        CodeRefInput::Unresolved {
                            ref_key: "HEAD:src/lib.rs:5".to_string(),
                            commit_spec: Some("HEAD".to_string()),
                            path: "src/lib.rs".to_string(),
                            range: RefRange::SingleLine { line: 5 },
                        },
                    ],
                },
            ),
            (
                "update_item",
                Request::UpdateItem {
                    id: 42,
                    title: Some("New".to_string()),
                    body: None,
                    kind: Some(ItemKind::Issue),
                    code_refs: Some(vec![]),
                },
            ),
            ("delete_item", Request::DeleteItem { id: 42 }),
            (
                "set_item_status",
                Request::SetItemStatus {
                    id: 42,
                    status: ItemStatus::Closed,
                },
            ),
            (
                "set_item_pinned",
                Request::SetItemPinned {
                    id: 42,
                    pinned: true,
                },
            ),
            (
                "set_item_tags",
                Request::SetItemTags {
                    id: 42,
                    tags: vec!["bug".to_string(), "urgent".to_string()],
                },
            ),
            (
                "add_comment",
                Request::AddComment {
                    item_id: 42,
                    body: "Reply".to_string(),
                    code_refs: vec![],
                },
            ),
            (
                "update_comment",
                Request::UpdateComment {
                    id: 9,
                    body: "Edited".to_string(),
                    code_refs: None,
                },
            ),
            ("delete_comment", Request::DeleteComment { id: 9 }),
            (
                "digest",
                Request::Digest {
                    since_secs: 86_400,
                    repo: Some("billing".to_string()),
                },
            ),
        ];

        for (idx, (expected_type, payload)) in requests.into_iter().enumerate() {
            let req_id = idx as u64 + 1;
            let env = RequestEnvelope::new(req_id, payload);
            let encoded = encode_ndjson_line(&env).expect("encode request");
            let json = assert_compact_ndjson(&encoded);
            assert_eq!(json["req_id"], req_id);
            assert_eq!(json["type"], expected_type);

            let decoded: RequestEnvelope = decode_ndjson_line(&encoded).expect("decode request");
            assert_eq!(decoded, env);
        }
    }

    #[test]
    fn round_trip_all_response_variants() {
        let responses = vec![
            (
                "hello_ok",
                Response::HelloOk {
                    server_version: PROTOCOL_VERSION,
                    user: "alice".to_string(),
                    allowed_origin_hosts: vec![],
                },
            ),
            (
                "repos",
                Response::Repos {
                    repos: vec!["billing".to_string(), "core".to_string()],
                },
            ),
            (
                "items",
                Response::Items {
                    items: vec![ItemSummary {
                        id: 42,
                        repo: "billing".to_string(),
                        kind: ItemKind::Issue,
                        status: ItemStatus::Open,
                        pinned: false,
                        title: "Retry loop".to_string(),
                        author: "alice".to_string(),
                        branch: None,
                        commit_sha: None,
                        tags: vec!["bug".to_string()],
                        comment_count: 3,
                        created_at: "2026-12-25T10:00:00.000000Z".to_string(),
                        updated_at: "2026-12-25T10:05:00.000000Z".to_string(),
                    }],
                },
            ),
            (
                "item_detail",
                Response::ItemDetail {
                    detail: ThreadDetail {
                        item: sample_item(),
                        tags: vec!["bug".to_string()],
                        code_refs: vec![sample_code_ref()],
                        comments: vec![sample_comment_detail()],
                        commit_links: vec![CommitLink {
                            id: 1,
                            item_id: 42,
                            repo: "billing".to_string(),
                            commit_sha: "9f4a21c".to_string(),
                            author: "bob".to_string(),
                            summary: "Fixes #42".to_string(),
                            action: CommitAction::Fixes,
                            created_at: "2026-12-25T10:06:00.000000Z".to_string(),
                        }],
                    },
                },
            ),
            (
                "comment_detail",
                Response::CommentDetail {
                    comment: sample_comment_detail(),
                },
            ),
            ("deleted", Response::Deleted { id: 42 }),
            (
                "digest",
                Response::Digest {
                    report: DigestReport {
                        since: "2026-12-24T10:00:00.000000Z".to_string(),
                        repos: vec![DigestRepoGroup {
                            repo: "billing".to_string(),
                            entries: vec![DigestEntry {
                                id: 42,
                                repo: "billing".to_string(),
                                kind: ItemKind::Issue,
                                status: ItemStatus::Open,
                                title: "Retry loop".to_string(),
                                author: "alice".to_string(),
                                created_in_window: true,
                                closed_in_window: false,
                                new_comment_count: 2,
                                new_commit_link_count: 1,
                                updated_at: "2026-12-25T10:05:00.000000Z".to_string(),
                            }],
                        }],
                    },
                },
            ),
            (
                "error",
                Response::Error {
                    code: ErrorCode::VersionMismatch,
                    message: "expected version 1".to_string(),
                },
            ),
        ];

        for (idx, (expected_type, payload)) in responses.into_iter().enumerate() {
            let req_id = idx as u64 + 1;
            let env = ResponseEnvelope::new(req_id, payload);
            let encoded = encode_ndjson_line(&env).expect("encode response");
            let json = assert_compact_ndjson(&encoded);
            assert_eq!(json["req_id"], req_id);
            assert_eq!(json["type"], expected_type);
            if expected_type == "error" {
                assert_eq!(json["code"], "version_mismatch");
            }

            let decoded: ResponseEnvelope = decode_ndjson_line(&encoded).expect("decode response");
            assert_eq!(decoded, env);
        }
    }

    #[test]
    fn decode_handles_crlf_and_defaults_optional_fields() {
        let raw = r#"{"req_id":7,"type":"list_items"}"#.to_string() + "\r\n";
        let decoded: RequestEnvelope = decode_ndjson_line(&raw).expect("decode");
        assert_eq!(decoded.req_id, 7);
        assert_eq!(
            decoded.payload,
            Request::ListItems {
                filter: ListItemsFilter::default(),
            }
        );
    }

    #[test]
    fn enum_string_conversions() {
        assert_eq!(ItemKind::from_str("issue").unwrap(), ItemKind::Issue);
        assert_eq!(
            ItemKind::from_str("discussion").unwrap(),
            ItemKind::Discussion
        );
        assert_eq!(ItemKind::Issue.as_str(), "issue");
        assert!(ItemKind::from_str("epic").is_err());

        assert_eq!(ItemStatus::from_str("open").unwrap(), ItemStatus::Open);
        assert_eq!(ItemStatus::from_str("closed").unwrap(), ItemStatus::Closed);
        assert_eq!(ItemStatus::Closed.as_str(), "closed");
        assert!(ItemStatus::from_str("wontfix").is_err());

        assert_eq!(CommitAction::from_str("refs").unwrap(), CommitAction::Refs);
        assert_eq!(
            CommitAction::from_str("fixes").unwrap(),
            CommitAction::Fixes
        );
        assert_eq!(CommitAction::Fixes.as_str(), "fixes");
        assert!(CommitAction::from_str("mentions").is_err());

        assert_eq!(ErrorCode::VersionMismatch.as_str(), "version_mismatch");
        assert_eq!(ErrorCode::RefTooLarge.as_str(), "ref_too_large");
    }

    #[test]
    fn tag_normalization_and_validation() {
        assert_eq!(normalize_tag("  BackEnd_2-X  ").unwrap(), "backend_2-x");
        assert_eq!(
            normalize_tags(["API", " api ", "db", "DB"]).unwrap(),
            vec!["api", "db"]
        );

        assert!(normalize_tag("").is_err());
        assert!(normalize_tag("   ").is_err());
        assert!(normalize_tag("has space").is_err());
        assert!(normalize_tag("bad/slash").is_err());
        assert!(normalize_tag(&"a".repeat(MAX_TAG_LEN)).is_ok());
        assert!(normalize_tag(&"a".repeat(MAX_TAG_LEN + 1)).is_err());
    }

    #[test]
    fn repo_name_validation() {
        assert_eq!(
            validate_repo_name("  billing-v2.0_core ").unwrap(),
            "billing-v2.0_core"
        );
        for bad in ["", "   ", ".", "..", "a/b", "a\\b", "bad name", "repo:1"] {
            assert!(
                validate_repo_name(bad).is_err(),
                "expected invalid repo name for {bad:?}"
            );
        }
        assert!(validate_repo_name(&"r".repeat(MAX_REPO_NAME_LEN)).is_ok());
        assert!(validate_repo_name(&"r".repeat(MAX_REPO_NAME_LEN + 1)).is_err());
    }

    #[test]
    fn repo_relative_path_validation() {
        assert!(validate_repo_relative_path("src/sync.rs").is_ok());
        assert!(validate_repo_relative_path("README.md").is_ok());
        for bad in [
            "",
            "/abs/path.rs",
            "trailing/",
            "../escape.rs",
            "src/../escape.rs",
            "src/./sync.rs",
            "src//sync.rs",
            "src\\sync.rs",
            "src/bad\0.rs",
        ] {
            assert!(
                validate_repo_relative_path(bad).is_err(),
                "expected invalid path for {bad:?}"
            );
        }
    }

    #[test]
    fn parse_ref_spec_cases() {
        assert_eq!(
            parse_ref_spec("src/sync.rs:12").unwrap(),
            ParsedRefSpec {
                ref_key: "src/sync.rs:12".to_string(),
                commit_spec: None,
                path: "src/sync.rs".to_string(),
                range: RefRange::SingleLine { line: 12 },
            }
        );

        assert_eq!(
            parse_ref_spec("src/sync.rs:10-69").unwrap(),
            ParsedRefSpec {
                ref_key: "src/sync.rs:10-69".to_string(),
                commit_spec: None,
                path: "src/sync.rs".to_string(),
                range: RefRange::Range {
                    start_line: 10,
                    end_line: 69,
                },
            }
        );

        assert_eq!(
            parse_ref_spec("9f4a21c:src/sync.rs:10-15").unwrap(),
            ParsedRefSpec {
                ref_key: "9f4a21c:src/sync.rs:10-15".to_string(),
                commit_spec: Some("9f4a21c".to_string()),
                path: "src/sync.rs".to_string(),
                range: RefRange::Range {
                    start_line: 10,
                    end_line: 15,
                },
            }
        );

        assert_eq!(
            parse_ref_spec("HEAD:src/sync.rs:4").unwrap(),
            ParsedRefSpec {
                ref_key: "HEAD:src/sync.rs:4".to_string(),
                commit_spec: Some("HEAD".to_string()),
                path: "src/sync.rs".to_string(),
                range: RefRange::SingleLine { line: 4 },
            }
        );

        assert_eq!(
            parse_ref_spec("src/sync.rs:10-70"),
            Err(ProtocolError::RefTooLarge { count: 61, max: 60 })
        );

        for bad in [
            "",
            "src/sync.rs",
            "src/sync.rs:0",
            "src/sync.rs:0-5",
            "src/sync.rs:20-10",
            "src/sync.rs:1-2-3",
            "-flag:src/sync.rs:1",
            "bad ref:src/sync.rs:1",
            ":src/sync.rs:1",
            "../evil.rs:1",
            "/etc/passwd:1",
        ] {
            assert!(
                parse_ref_spec(bad).is_err(),
                "expected invalid ref spec for {bad:?}"
            );
        }
    }

    #[test]
    fn validate_code_ref_input_cases() {
        let sixty_lines = (1..=60)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let sixty_one_lines = (1..=61)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            validate_code_ref_input(&CodeRefInput::Resolved {
                ref_key: "src/a.rs:1-60".to_string(),
                commit_sha: "abc123".to_string(),
                path: "src/a.rs".to_string(),
                start_line: 1,
                end_line: 60,
                highlight_line: Some(30),
                content: sixty_lines.clone(),
            })
            .is_ok()
        );

        assert_eq!(
            validate_code_ref_input(&CodeRefInput::Resolved {
                ref_key: "src/a.rs:1-61".to_string(),
                commit_sha: "abc123".to_string(),
                path: "src/a.rs".to_string(),
                start_line: 1,
                end_line: 61,
                highlight_line: None,
                content: sixty_lines.clone(),
            }),
            Err(ProtocolError::RefTooLarge { count: 61, max: 60 })
        );

        assert_eq!(
            validate_code_ref_input(&CodeRefInput::Resolved {
                ref_key: "src/a.rs:1-10".to_string(),
                commit_sha: "abc123".to_string(),
                path: "src/a.rs".to_string(),
                start_line: 1,
                end_line: 10,
                highlight_line: None,
                content: sixty_one_lines,
            }),
            Err(ProtocolError::RefTooLarge { count: 61, max: 60 })
        );

        assert!(
            validate_code_ref_input(&CodeRefInput::Resolved {
                ref_key: "src/a.rs:5-10".to_string(),
                commit_sha: "abc123".to_string(),
                path: "src/a.rs".to_string(),
                start_line: 5,
                end_line: 10,
                highlight_line: Some(4),
                content: "line".to_string(),
            })
            .is_err()
        );

        assert!(
            validate_code_ref_input(&CodeRefInput::Unresolved {
                ref_key: "src/a.rs:5".to_string(),
                commit_spec: None,
                path: "src/a.rs".to_string(),
                range: RefRange::SingleLine { line: 5 },
            })
            .is_ok()
        );

        assert_eq!(
            validate_code_ref_input(&CodeRefInput::Unresolved {
                ref_key: "src/a.rs:1-61".to_string(),
                commit_spec: Some("HEAD".to_string()),
                path: "src/a.rs".to_string(),
                range: RefRange::Range {
                    start_line: 1,
                    end_line: 61,
                },
            }),
            Err(ProtocolError::RefTooLarge { count: 61, max: 60 })
        );

        assert!(
            validate_code_ref_input(&CodeRefInput::Unresolved {
                ref_key: "src/a.rs:0".to_string(),
                commit_spec: Some("-bad".to_string()),
                path: "src/a.rs".to_string(),
                range: RefRange::SingleLine { line: 1 },
            })
            .is_err()
        );
    }

    #[test]
    fn digest_format_enum_and_duration_parsing() {
        assert_eq!(DigestFormat::from_str("text").unwrap(), DigestFormat::Text);
        assert_eq!(
            DigestFormat::from_str("slack-mrkdwn").unwrap(),
            DigestFormat::SlackMrkdwn
        );
        assert_eq!(DigestFormat::Text.as_str(), "text");
        assert_eq!(DigestFormat::SlackMrkdwn.as_str(), "slack-mrkdwn");
        assert!(DigestFormat::from_str("json").is_err());

        assert_eq!(parse_duration_secs("30s").unwrap(), 30);
        assert_eq!(parse_duration_secs("15m").unwrap(), 900);
        assert_eq!(parse_duration_secs("24h").unwrap(), 86_400);
        assert_eq!(parse_duration_secs("7d").unwrap(), 604_800);
        assert_eq!(parse_duration_secs("2w").unwrap(), 1_209_600);
        assert_eq!(parse_duration_secs(" 1D12H ").unwrap(), 129_600);

        for bad in [
            "",
            "   ",
            "0h",
            "0s0m",
            "24",
            "h",
            "-5h",
            "5x",
            "9999999999999999999w",
        ] {
            assert!(
                parse_duration_secs(bad).is_err(),
                "expected invalid duration for {bad:?}"
            );
        }
    }

    #[test]
    fn format_digest_text_slack_and_empty() {
        let empty = DigestReport {
            since: "2026-12-24T10:00:00.000000Z".to_string(),
            repos: vec![],
        };
        assert_eq!(format_digest(&empty, DigestFormat::Text), "");
        assert_eq!(format_digest(&empty, DigestFormat::SlackMrkdwn), "");

        let report = DigestReport {
            since: "2026-12-24T10:00:00.000000Z".to_string(),
            repos: vec![DigestRepoGroup {
                repo: "billing&ops".to_string(),
                entries: vec![
                    DigestEntry {
                        id: 1,
                        repo: "billing&ops".to_string(),
                        kind: ItemKind::Issue,
                        status: ItemStatus::Closed,
                        title: "Fix <a & b>".to_string(),
                        author: "alice".to_string(),
                        created_in_window: true,
                        closed_in_window: true,
                        new_comment_count: 1,
                        new_commit_link_count: 1,
                        updated_at: "2026-12-25T10:00:00.000000Z".to_string(),
                    },
                    DigestEntry {
                        id: 2,
                        repo: "billing&ops".to_string(),
                        kind: ItemKind::Discussion,
                        status: ItemStatus::Open,
                        title: "Notes".to_string(),
                        author: "bob".to_string(),
                        created_in_window: false,
                        closed_in_window: false,
                        new_comment_count: 0,
                        new_commit_link_count: 0,
                        updated_at: "2026-12-25T09:00:00.000000Z".to_string(),
                    },
                ],
            }],
        };

        let text = format_digest(&report, DigestFormat::Text);
        assert!(text.contains("Lore digest (since 2026-12-24T10:00:00.000000Z)"));
        assert!(text.contains("[billing&ops]"));
        assert!(
            text.contains("#1 [ISS] Fix <a & b> — opened & closed, +1 reply, +1 commit (alice)")
        );
        assert!(text.contains("#2 [DISC] Notes — updated (bob)"));

        let slack = format_digest(&report, DigestFormat::SlackMrkdwn);
        assert!(slack.contains("*Lore digest* (since 2026-12-24T10:00:00.000000Z)"));
        assert!(slack.contains("*billing&amp;ops*"));
        assert!(slack.contains(
            "• `#1` [ISS] Fix &lt;a &amp; b&gt; — opened & closed, +1 reply, +1 commit (alice)"
        ));
    }

    #[test]
    fn slice_code_ref_lines_edge_cases() {
        let crlf_text = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\r\n")
            + "\r\n";

        let start = slice_code_ref_lines(&crlf_text, "a.rs", RefRange::SingleLine { line: 1 })
            .expect("start clamp");
        assert_eq!(start.start_line, 1);
        assert_eq!(start.end_line, 4);
        assert_eq!(start.highlight_line, Some(1));
        assert_eq!(start.content, "line 1\nline 2\nline 3\nline 4");

        let end = slice_code_ref_lines(&crlf_text, "a.rs", RefRange::SingleLine { line: 10 })
            .expect("end clamp");
        assert_eq!(end.start_line, 7);
        assert_eq!(end.end_line, 10);
        assert_eq!(end.highlight_line, Some(10));
        assert_eq!(end.content, "line 7\nline 8\nline 9\nline 10");

        let range = slice_code_ref_lines(
            &crlf_text,
            "a.rs",
            RefRange::Range {
                start_line: 3,
                end_line: 5,
            },
        )
        .expect("range");
        assert_eq!(range.highlight_line, None);
        assert_eq!(range.content, "line 3\nline 4\nline 5");

        assert!(matches!(
            slice_code_ref_lines("", "empty.rs", RefRange::SingleLine { line: 1 }),
            Err(ProtocolError::CodeRefOutOfRange { .. })
        ));
        assert!(matches!(
            slice_code_ref_lines(&crlf_text, "a.rs", RefRange::SingleLine { line: 11 }),
            Err(ProtocolError::CodeRefOutOfRange { .. })
        ));
        assert!(matches!(
            slice_code_ref_lines(
                &crlf_text,
                "a.rs",
                RefRange::Range {
                    start_line: 1,
                    end_line: 11,
                },
            ),
            Err(ProtocolError::CodeRefOutOfRange { .. })
        ));

        let big_file = (1..=65)
            .map(|i| format!("L{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            slice_code_ref_lines(
                &big_file,
                "big.rs",
                RefRange::Range {
                    start_line: 1,
                    end_line: 60,
                },
            )
            .is_ok()
        );
        assert_eq!(
            slice_code_ref_lines(
                &big_file,
                "big.rs",
                RefRange::Range {
                    start_line: 1,
                    end_line: 61,
                },
            ),
            Err(ProtocolError::RefTooLarge { count: 61, max: 60 })
        );
    }

    #[test]
    fn hello_ok_allowed_origin_hosts_backwards_compat() {
        // Empty list is omitted on the wire.
        let empty = ResponseEnvelope::new(
            1,
            Response::HelloOk {
                server_version: PROTOCOL_VERSION,
                user: "alice".to_string(),
                allowed_origin_hosts: vec![],
            },
        );
        let encoded_empty = encode_ndjson_line(&empty).expect("encode empty");
        assert!(!encoded_empty.contains("allowed_origin_hosts"));
        let decoded_empty: ResponseEnvelope =
            decode_ndjson_line(&encoded_empty).expect("decode empty");
        assert_eq!(decoded_empty, empty);

        // Legacy HelloOk JSON without the field defaults to empty Vec.
        let legacy = r#"{"req_id":1,"type":"hello_ok","server_version":1,"user":"alice"}"#;
        let decoded_legacy: ResponseEnvelope = decode_ndjson_line(legacy).expect("decode legacy");
        assert_eq!(decoded_legacy, empty);

        // Non-empty list round-trips cleanly.
        let populated = ResponseEnvelope::new(
            2,
            Response::HelloOk {
                server_version: PROTOCOL_VERSION,
                user: "bob".to_string(),
                allowed_origin_hosts: vec!["git.example.com".to_string()],
            },
        );
        let encoded_pop = encode_ndjson_line(&populated).expect("encode populated");
        assert!(encoded_pop.contains("\"allowed_origin_hosts\":[\"git.example.com\"]"));
        let decoded_pop: ResponseEnvelope =
            decode_ndjson_line(&encoded_pop).expect("decode populated");
        assert_eq!(decoded_pop, populated);
    }
}
