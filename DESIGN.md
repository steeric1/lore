# lore-web Design System & UI Specification

`lore-web` is a **strictly read-only, mobile-first** companion interface to the `lore` terminal UI. It exists so developers can comfortably read issues, discussions, `@ref` code snapshots, and commit links on a phone (and follow links from Slack digests), while remaining clean and fast on desktop.

## 1. Core Principles

- **Mobile-first, single-column reading:** Design for `375px–430px` viewports first. On desktop (`>= 840px`), center content inside a `max-width: 800px` reading column rather than adding multi-column sidebars.
- **Zero JavaScript required:** Every filter, search, and navigation flow works with plain HTML `<a href>` links and `<form method="GET">` submissions. Zero JS frameworks, zero client-side routing, zero build step.
- **Zero external requests:** Embed all CSS directly in the `lore-web` binary. No external CDNs, icon packs, or web fonts.
- **Consistent with the TUI:** Preserve `lore`'s visual vocabulary—charcoal dark surface, teal brand accent, rounded borders, color-coded kind/status badges, and crisp monospace metadata.

## 2. Color Tokens & Theming

Define all colors via CSS custom properties in `:root`. Default to dark mode (matching the TUI) and automatically support light mode via `@media (prefers-color-scheme: light)`.

```css
:root {
  --bg: #16181a;
  --bg-surface: #1e2124;
  --bg-subtle: #262a2f;
  --border: #343a42;
  --border-strong: #4b535e;

  --text: #e6eaf0;
  --text-muted: #8f98a6;

  --accent: #4fd1c5;         /* lore brand badge, active borders, links */
  --accent-fg: #0f171a;      /* text on filled --accent badges */
  --id-color: #e5c07b;       /* #ID highlight */

  --status-open: #68d391;
  --status-closed: #8f98a6;
  --kind-issue: #f2777a;
  --kind-discussion: #c792ea;

  --code-bg: #111315;
  --code-text: #e6eaf0;
  --code-hl-bg: rgba(79, 209, 197, 0.16);
  --warn-bg: rgba(229, 192, 123, 0.14);
  --warn-text: #e5c07b;

  --radius: 8px;
  --radius-sm: 4px;
}

@media (prefers-color-scheme: light) {
  :root {
    --bg: #f7f8fa;
    --bg-surface: #ffffff;
    --bg-subtle: #eef1f5;
    --border: #d8dee6;
    --border-strong: #b8c2cf;

    --text: #1a202c;
    --text-muted: #5a6577;

    --accent: #0d9488;
    --accent-fg: #ffffff;
    --id-color: #b45309;

    --status-open: #15803d;
    --status-closed: #64748b;
    --kind-issue: #dc2626;
    --kind-discussion: #7e22ce;

    /* Keep code blocks dark in both themes so syntect's dark theme
       retains crisp contrast without maintaining two highlight stylesheets. */
    --code-bg: #16181a;
    --code-text: #e6eaf0;
    --code-hl-bg: rgba(79, 209, 197, 0.20);
    --warn-bg: #fef3c7;
    --warn-text: #92400e;
  }
}
```

## 3. Typography & Spacing

- **Prose font:** `system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif`
  - Body text: `16px` (`1rem`), `line-height: 1.6`.
  - Item title (Thread View): `1.25rem`, `font-weight: 650`, `line-height: 1.3`.
  - List item title: `1rem`, `font-weight: 600`, `line-height: 1.35`.
- **Monospace font:** `ui-monospace, SFMono-Regular, Menlo, Consolas, "Liberation Mono", monospace`
  - Use for `#ID`, repo/branch/SHA metadata, code spans, `<pre>` blocks, `@ref` line numbers, and commit SHAs (`0.8125rem` / `13px`, `line-height: 1.5`).
- **Page gutters:** `12px–16px` horizontal padding on mobile; `24px` on desktop.

## 4. Mobile & Touch Ergonomics (Mandatory)

- **No horizontal page scroll:** The document root must never overflow horizontally at `375px` width.
  - Set `min-width: 0` on flex/grid children containing prose, titles, or code.
  - Apply `overflow-wrap: anywhere` on titles, Markdown paragraphs, links, and inline `<code>`.
  - Wrap `<pre>` blocks, `@ref` code cards, and Markdown `<table>` elements in horizontally scrollable containers (`overflow-x: auto; -webkit-overflow-scrolling: touch;`).
- **iOS Safari zoom prevention:** Search `<input>` elements MUST use `font-size: 16px` (never smaller).
- **Touch targets:** Interactive controls (list cards, filter pills, search submit, back link, pagination links) must have a minimum tap target height of `44px` (or generous padding achieving `>= 44px` hit area).
- **No hover-only UI:** Never hide metadata, timestamps, or links behind `:hover`.

## 5. Page Layouts

### Global Header (Sticky, Compact)
- Single clean bar (`height: 48px–52px`, `border-bottom: 1px solid var(--border)`):
  - Left: filled teal `lore` badge linking to `/` (resets filters).
  - Middle/Right: subtle breadcrumb or active repo name, plus a quiet `read-only` indicator (only if space permits).

### List View (`/`)
1. **Search Bar:** Full-width `<form method="GET">` with `<input type="search">` preserving active filters as hidden inputs, plus a clear link when a query is active.
2. **Filter Strip:** Compact, horizontally scrollable single row (`overflow-x: auto; white-space: nowrap; scrollbar-width: none;`) of pill links:
   - Status: `Open` | `Closed` | `All`
   - Kind: `All kinds` | `Issues` | `Discussions`
   - Repo selector (pills when `<= 5` repos, compact `<select>` or repo pill bar if more)
   - Active tag chip with an `×` link to clear when filtered by a tag.
3. **Item Cards:** Full-width stacked cards (`border: 1px solid var(--border)`, `border-radius: var(--radius)`, `padding: 12px 14px`) where the entire card is easily tappable:
   - **Row 1:** `#ID` (`--id-color`), kind badge (`ISS` / `DISC`), pinned indicator (if pinned), and title (wraps naturally up to 2–3 lines—never truncated mid-word into an unreadable sliver).
   - **Row 2 (muted metadata):** `repo`, clickable or visual tag chips (wrap cleanly), author, reply count (`3r`), and **unlabeled relative `updated_at`** (e.g., `14m ago`, matching TUI List View rules).
   - Visually dim closed items slightly (or show a subtle `closed` pill) so open items stand out when viewing `All`.
4. **Pagination & Empty States:** Simple `Previous` / `Next` links at bottom when needed, and a helpful empty state with a "Reset filters" link if a search/filter returns zero items.

### Thread View (`/items/{id}`)
1. **Back Navigation:** Simple `← Back to list` link at top (preserving prior filter query string when passed, falling back to `/`).
2. **Header Block:**
   - Title with `#ID` (`#42 Fix retry backoff`).
   - Metadata line: kind badge (`[ISS]`/`[DISC]`), status badge (`[open]`/`[closed]`), `repo: <name>`, `by <author>`, `branch: <branch> @<short_sha>` (if present), and timestamps following TUI rules:
     - Always display `created <relative>` (with full ISO timestamp in HTML `title` attribute).
     - Display `· updated <relative>` **only** when `updated_at > created_at` and its relative label differs from `created`.
   - Tag chips row (each tag links to `/?tag=<tag>`).
3. **Item Body:** Rendered, sanitized Markdown inside a clean surface container with generous padding (`14px–16px`). Style headings, lists, blockquotes (`border-left: 3px solid var(--accent)`), inline code, fenced code blocks, and Markdown tables cleanly.
4. **`@ref` Code Cards:**
   - Distinct bordered card (`border: 1px solid var(--border-strong)`, `border-radius: var(--radius)`).
   - **Card Header (`--bg-subtle`):** Monospace `path/to/file.rs:12-28`, short commit SHA (`@a46c1ab`), and an amber staleness badge (`changed since a46c1ab`) when stale.
   - **Card Body (`--code-bg`):** Horizontally scrollable monospace block with muted right-aligned line numbers (`user-select: none`) and a subtle teal tint (`--code-hl-bg`) on `highlight_line` when present.
5. **Commit Links Section (if any):** Compact list showing `Refs` / `Fixes` badge, monospace short SHA, commit subject, author, and relative date.
6. **Comments Stream:** Separated by full-width subtle dividers (`1px solid var(--border)`). Each comment shows `<author>` (bold, accent-tinted) · `<relative time>` (ISO in `title`), followed by its rendered Markdown body and any inline `@ref` cards.

## 6. Security & Rendering Rules

- **Strict HTML sanitization:** User-written Markdown must be sanitized before rendering (escape raw HTML in `pulldown-cmark` or sanitize output with `ammonia`). Never render unsanitized HTML from the database.
- **Read-only SQLite connection:** Open the database strictly in read-only mode (`SQLITE_OPEN_READ_ONLY` + `busy_timeout = 5000`) so `lore-web` can never block or mutate `lored`'s database.

## 7. Explicit Anti-Patterns (Do Not Add)

- No JavaScript libraries, HTMX, Tailwind CDN, or npm/node toolchains.
- No gradients, glassmorphism, drop-shadow bloat, or decorative animations.
- No write buttons, comment forms, login screens, or settings panels.
- No fixed multi-column layouts that squash code cards on narrow phones.

