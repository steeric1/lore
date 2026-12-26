//! Safe Markdown rendering, `syntect` HTML highlighting, and `@ref` body segmentation.

use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

use lore_protocol::CodeRef;
use pulldown_cmark::{CodeBlockKind, CowStr, Event, Options, Parser, Tag, TagEnd, html};
use syntect::easy::HighlightLines;
use syntect::highlighting::{Style as SynStyle, Theme, ThemeSet};
use syntect::html::{IncludeBackground, styled_line_to_highlighted_html};
use syntect::parsing::{SyntaxReference, SyntaxSet};

struct SyntaxAssets {
    syntax_set: SyntaxSet,
    theme: Theme,
}

fn syntax_assets() -> &'static SyntaxAssets {
    static ASSETS: OnceLock<SyntaxAssets> = OnceLock::new();
    ASSETS.get_or_init(|| {
        let syntax_set = SyntaxSet::load_defaults_newlines();
        let mut themes = ThemeSet::load_defaults().themes;
        let theme = themes
            .remove("base16-ocean.dark")
            .or_else(|| themes.into_values().next())
            .expect("syntect default themes must contain at least one theme");
        SyntaxAssets { syntax_set, theme }
    })
}

/// Pre-initializes the global `syntect` syntax and theme assets off the async executor.
pub fn prewarm_syntax_assets() {
    let _ = syntax_assets();
}

fn escape_html_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn resolve_syntax_by_path<'a>(assets: &'a SyntaxAssets, path: &str) -> &'a SyntaxReference {
    let p = Path::new(path);
    if let Some(ext) = p.extension().and_then(|e| e.to_str())
        && let Some(syntax) = assets.syntax_set.find_syntax_by_extension(ext)
    {
        return syntax;
    }
    if let Some(name) = p.file_name().and_then(|n| n.to_str())
        && let Some(syntax) = assets.syntax_set.find_syntax_by_extension(name)
    {
        return syntax;
    }
    assets.syntax_set.find_syntax_plain_text()
}

fn extract_fence_lang_token(info: &str) -> Option<String> {
    let trimmed = info.trim();
    if trimmed.is_empty() {
        return None;
    }
    let first = trimmed
        .split(|c: char| c.is_whitespace() || c == ',' || c == '{')
        .next()
        .unwrap_or("")
        .trim_start_matches('.');
    if first.is_empty() {
        return None;
    }
    let token = first.to_ascii_lowercase();
    match token.as_str() {
        "text" | "txt" | "plain" | "plaintext" => None,
        _ => Some(token),
    }
}

fn resolve_syntax_by_token<'a>(
    assets: &'a SyntaxAssets,
    token: Option<&str>,
) -> &'a SyntaxReference {
    let Some(token) = token else {
        return assets.syntax_set.find_syntax_plain_text();
    };
    if let Some(syntax) = assets.syntax_set.find_syntax_by_token(token) {
        return syntax;
    }
    let alias = match token {
        "shell" | "console" => Some("sh"),
        "c++" => Some("cpp"),
        "c#" | "csharp" => Some("cs"),
        _ => None,
    };
    if let Some(alias) = alias
        && let Some(syntax) = assets.syntax_set.find_syntax_by_token(alias)
    {
        return syntax;
    }
    assets.syntax_set.find_syntax_plain_text()
}

fn highlight_single_line_html(
    highlighter: &mut HighlightLines<'_>,
    syntax_set: &SyntaxSet,
    line: &str,
) -> String {
    let with_nl = format!("{line}\n");
    match highlighter.highlight_line(&with_nl, syntax_set) {
        Ok(ranges) => {
            let cleaned: Vec<(SynStyle, &str)> = ranges
                .into_iter()
                .filter_map(|(style, slice)| {
                    let s = slice.strip_suffix('\n').unwrap_or(slice);
                    let s = s.strip_suffix('\r').unwrap_or(s);
                    (!s.is_empty()).then_some((style, s))
                })
                .collect();
            styled_line_to_highlighted_html(&cleaned, IncludeBackground::No)
                .unwrap_or_else(|_| escape_html_text(line))
        }
        Err(_) => escape_html_text(line),
    }
}

fn highlight_fenced_block(info: &str, content: &str) -> String {
    let assets = syntax_assets();
    let token = extract_fence_lang_token(info);
    let syntax = resolve_syntax_by_token(assets, token.as_deref());
    let mut highlighter = HighlightLines::new(syntax, &assets.theme);

    let mut lines_html = Vec::new();
    for line in content.lines() {
        lines_html.push(highlight_single_line_html(
            &mut highlighter,
            &assets.syntax_set,
            line,
        ));
    }
    format!(
        "<div class=\"code-scroll\"><pre class=\"code-block\"><code>{}</code></pre></div>",
        lines_html.join("\n")
    )
}

/// A single syntax-highlighted line inside an `@ref` code snippet card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedCodeLine {
    pub line_no: u32,
    pub is_highlight: bool,
    pub html: String,
}

/// Highlights an immutable `@ref` snapshot using `syntect` based on `code_ref.path`.
pub fn highlight_code_ref_lines(code_ref: &CodeRef) -> Vec<RenderedCodeLine> {
    let assets = syntax_assets();
    let syntax = resolve_syntax_by_path(assets, &code_ref.path);
    let mut highlighter = HighlightLines::new(syntax, &assets.theme);

    code_ref
        .content
        .lines()
        .enumerate()
        .map(|(idx, line)| {
            let line_no = code_ref.start_line.saturating_add(idx as u32);
            let html = highlight_single_line_html(&mut highlighter, &assets.syntax_set, line);
            RenderedCodeLine {
                line_no,
                is_highlight: code_ref.highlight_line == Some(line_no),
                html,
            }
        })
        .collect()
}

/// A parsed segment of an item or comment body: Markdown prose or an inline `@ref` snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodySegment<'a> {
    Markdown(String),
    CodeRef(&'a CodeRef),
}

fn parse_fence_marker(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    (count >= 3).then_some((first, count))
}

/// Splits `body` into Markdown blocks and inline `@ref` code snippet cards,
/// matching `lore-client`'s `split_body_segments` behavior.
pub fn split_body_segments<'a>(body: &str, code_refs: &'a [CodeRef]) -> Vec<BodySegment<'a>> {
    let mut segments = Vec::new();
    let mut md_lines: Vec<&str> = Vec::new();
    let mut used = HashSet::new();
    let mut active_fence: Option<(char, usize)> = None;

    for line in body.lines() {
        let trimmed = line.trim();
        if let Some((fence_char, fence_len)) = active_fence {
            if let Some((ch, len)) = parse_fence_marker(trimmed)
                && ch == fence_char
                && len >= fence_len
                && trimmed[len..].trim().is_empty()
            {
                active_fence = None;
            }
            md_lines.push(line);
            continue;
        }

        if let Some(fence) = parse_fence_marker(trimmed) {
            active_fence = Some(fence);
            md_lines.push(line);
            continue;
        }

        let spec = trimmed
            .strip_prefix("@ref ")
            .or_else(|| trimmed.strip_prefix("@ref\t"))
            .map(str::trim);

        if let Some(target) = spec
            && let Some((idx, code_ref)) = code_refs
                .iter()
                .enumerate()
                .find(|(_, r)| r.ref_key == target)
        {
            if !md_lines.is_empty() {
                segments.push(BodySegment::Markdown(md_lines.join("\n")));
                md_lines.clear();
            }
            used.insert(idx);
            segments.push(BodySegment::CodeRef(code_ref));
            continue;
        }

        md_lines.push(line);
    }

    if !md_lines.is_empty() {
        segments.push(BodySegment::Markdown(md_lines.join("\n")));
    }

    for (idx, code_ref) in code_refs.iter().enumerate() {
        if !used.contains(&idx) {
            segments.push(BodySegment::CodeRef(code_ref));
        }
    }

    segments
}

/// Renders untrusted Markdown to strictly sanitized HTML while preserving `syntect`-highlighted
/// fenced code blocks.
///
/// Safety order: `ammonia` sanitizes all Markdown HTML *before* `syntect` HTML blocks are
/// spliced in at collision-free sentinel locations, so untrusted prose can never inject
/// `style="..."`, `<script>`, `<img>`, `on*` handlers, or `javascript:` URLs.
pub fn render_markdown_safe(md: &str) -> String {
    if md.trim().is_empty() {
        return String::new();
    }

    let mut sentinel_prefix = String::from("LORE_CODE_SENTINEL_");
    while md.contains(&sentinel_prefix) {
        sentinel_prefix.push('_');
    }

    let opts = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES;
    let mut parser = Parser::new_ext(md, opts);
    let mut transformed: Vec<Event<'_>> = Vec::new();
    let mut code_blocks: Vec<String> = Vec::new();

    while let Some(event) = parser.next() {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                let mut content = String::new();
                for inner in parser.by_ref() {
                    match inner {
                        Event::End(TagEnd::CodeBlock) => break,
                        Event::Text(chunk) => content.push_str(&chunk),
                        _ => {}
                    }
                }
                let idx = code_blocks.len();
                code_blocks.push(highlight_fenced_block(&info, &content));
                let sentinel = format!("{sentinel_prefix}{idx}_END");
                transformed.push(Event::Start(Tag::CodeBlock(CodeBlockKind::Indented)));
                transformed.push(Event::Text(CowStr::from(sentinel)));
                transformed.push(Event::End(TagEnd::CodeBlock));
            }
            Event::TaskListMarker(true) => {
                transformed.push(Event::Text(CowStr::Borrowed("☑ ")));
            }
            Event::TaskListMarker(false) => {
                transformed.push(Event::Text(CowStr::Borrowed("☐ ")));
            }
            other => transformed.push(other),
        }
    }

    let mut raw_html = String::new();
    html::push_html(&mut raw_html, transformed.into_iter());

    let mut sanitized = ammonia::Builder::default()
        .rm_tags(["img"])
        .clean(&raw_html)
        .to_string();

    sanitized = sanitized
        .replace("<table>", "<div class=\"table-scroll\"><table>")
        .replace("</table>", "</table></div>");

    for (idx, block_html) in code_blocks.into_iter().enumerate() {
        let with_nl = format!("<pre><code>{sentinel_prefix}{idx}_END\n</code></pre>");
        let without_nl = format!("<pre><code>{sentinel_prefix}{idx}_END</code></pre>");
        if sanitized.contains(&with_nl) {
            sanitized = sanitized.replacen(&with_nl, &block_html, 1);
        } else {
            sanitized = sanitized.replacen(&without_nl, &block_html, 1);
        }
    }

    sanitized
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_ref(id: i64, ref_key: &str, path: &str, content: &str) -> CodeRef {
        CodeRef {
            id,
            item_id: 1,
            comment_id: None,
            ref_key: ref_key.to_string(),
            commit_sha: "abcdef1234567890".to_string(),
            path: path.to_string(),
            start_line: 10,
            end_line: 11,
            highlight_line: Some(11),
            content: content.to_string(),
        }
    }

    #[test]
    fn markdown_sanitizes_xss_payloads() {
        let md = "\
Hello <script>alert(1)</script>

<img src=x onerror=alert(1)>

[click](javascript:alert(1))

[encoded](&#106;avascript:alert(1))

<div style=\"color:red\" onclick=\"alert(1)\">styled</div>
";
        let html = render_markdown_safe(md);
        let lower = html.to_ascii_lowercase();
        assert!(!lower.contains("<script"), "script tag leaked: {html}");
        assert!(!lower.contains("<img"), "img tag leaked: {html}");
        assert!(!lower.contains("onerror="), "onerror leaked: {html}");
        assert!(!lower.contains("onclick="), "onclick leaked: {html}");
        assert!(!lower.contains("javascript:"), "javascript: leaked: {html}");
        assert!(!lower.contains("style="), "inline style leaked: {html}");
        assert!(html.contains("Hello"));
        assert!(html.contains("click"));
    }

    #[test]
    fn markdown_highlights_fenced_code_and_escapes_html_inside() {
        let md = "```rust\nlet tag = \"<script>alert(1)</script>\";\n```";
        let html = render_markdown_safe(md);
        assert!(html.contains("class=\"code-scroll\""));
        assert!(html.contains("<span style=\"color:#"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn markdown_highlights_fenced_code_inside_blockquote_and_wraps_tables() {
        let md = "\
> ```rust
> fn ok() {}
> ```

| A | B |
| - | - |
| 1 | 2 |

- [x] done
- [ ] todo
";
        let html = render_markdown_safe(md);
        assert!(html.contains("<blockquote>"));
        assert!(html.contains("class=\"code-block\""));
        assert!(html.contains("class=\"table-scroll\""));
        assert!(html.contains("☑ "));
        assert!(html.contains("☐ "));
        assert!(!html.contains("<input"));
    }

    #[test]
    fn split_body_segments_skips_fences_and_appends_unused_refs() {
        let r1 = sample_ref(1, "src/a.rs:10", "src/a.rs", "let a = 1;\nlet b = 2;");
        let r2 = sample_ref(2, "src/b.rs:10", "src/b.rs", "let c = 3;\nlet d = 4;");
        let body = "Intro\n```md\n@ref src/a.rs:10\n```\n@ref src/a.rs:10\nOutro";
        let refs = [r1, r2];
        let segs = split_body_segments(body, &refs);
        assert_eq!(segs.len(), 4);
        assert!(matches!(&segs[0], BodySegment::Markdown(s) if s.contains("Intro")));
        assert!(matches!(&segs[1], BodySegment::CodeRef(r) if r.id == 1));
        assert!(matches!(&segs[2], BodySegment::Markdown(s) if s == "Outro"));
        assert!(matches!(&segs[3], BodySegment::CodeRef(r) if r.id == 2));
    }

    #[test]
    fn highlight_code_ref_lines_sets_numbers_highlight_and_escapes() {
        let code_ref = sample_ref(
            1,
            "src/a.rs:10-11",
            "src/a.rs",
            "fn a() {}\nlet x = \"<b>\";",
        );
        let lines = highlight_code_ref_lines(&code_ref);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].line_no, 10);
        assert!(!lines[0].is_highlight);
        assert!(lines[0].html.contains("<span style=\"color:#"));
        assert!(!lines[0].html.contains('\n'));
        assert_eq!(lines[1].line_no, 11);
        assert!(lines[1].is_highlight);
        assert!(lines[1].html.contains("&lt;b&gt;"));
    }
}
