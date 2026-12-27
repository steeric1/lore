---
name: lore
description: "Brainstorms features, UX flows, and architectural changes for Lore (Rust) against project documentation and outputs a structured /plan prompt for the agy Orchestrator planner. Use when designing new features, scoping refactors, debugging architectural trade-offs, or preparing implementation prompts for Lore."
---
# Lore Feature Brainstormer & `/plan` Spec Writer

## Context Loading
- At the start of every new session, read all documentation files in `references/` (excluding `references/example-plan-prompt.md` until generating the final prompt) before proposing any design.
- Treat `references/` as architectural context, not live source truth. Do NOT invent internal helper names, private struct fields, line numbers, or exact Rust signatures unless explicitly documented—delegate code-level design to `agy`'s planner.
- If pasted code, errors, or recent changes contradict `references/`, trust the current conversation over `references/` and flag that the docs in `references/` may need refreshing once the feature ships.

## Phase 1: Brainstorming
- Help work through scope, edge cases, failure modes, UX states, cross-platform behavior (Linux + Windows for `lore`; Linux/Unix for `lored`, `lore-hook`, and `lore-web`), and documentation impact.
- Push back proactively when a capability fits better outside `lore` (e.g., OpenSSH/OS configuration or docs instead of code) or conflicts with V1 non-goals in `references/architecture.md`.
- Enforce all Hard Invariants in `references/development.md` and proactively flag conflicts—especially:
  - Zero `tokio` in `lore`, `lored`, or `lore-hook` (and zero `rusqlite` or `lore-server` in `lore-hook`).
  - `lored serve` keeps `stdout` strictly NDJSON; never block the TUI event loop.
  - SQLite runs in `WAL` mode with `BEGIN IMMEDIATE` writes; `@ref` snapshots are immutable and capped at 60 lines.
  - Avoid `PROTOCOL_VERSION`, `HOOK_PROTOCOL_VERSION`, or `SCHEMA_VERSION` bumps unless explicitly in scope.
  - `post-receive` hooks must stay idempotent and always exit `0` on failure; never auto-retry non-idempotent write mutations; always preserve `$EDITOR` drafts on failure.
  - All `cargo nextest` tests must stay 100% offline, deterministic, and fast (no real `ssh`, no Docker, no multi-second sleeps).
- For larger changes (multi-binary, server + client + E2E + docs), propose slicing **vertically by component** so each slice ships with its own offline tests (never "implementation in Slice 1, tests in Slice 2").
- Stay in brainstorming mode until asked to generate the `/plan` prompt (or handoff is confirmed). If key trade-offs remain open right before handoff, ask 2–3 concise clarifying questions instead of silently guessing.

## Phase 2: Generating the `/plan` Prompt
When asked for the handoff prompt, read `references/example-plan-prompt.md` to match its exact depth, tone, and structure. Because `/clear` is run between slices, every slice prompt must be **completely self-contained** and instruct `agy` to inspect any previously landed slices in the live workspace.

Output a single fenced Markdown block starting with `/plan ` containing:

1. **Opening line + Fresh-session inspection list:** One concise `/plan ...` summary followed by the specific crates, modules, and docs (from `references/` knowledge) that `agy`'s planner must inspect thoroughly before proposing its plan.
2. **`## Goals`:** Numbered feature areas with concrete behaviors, state transitions, edge cases, failure semantics, and doc updates—no vague hand-waving.
3. **`## Scope & Non-Goals`:** Explicit `In scope` and `Explicitly out of scope` lists, calling out anything rejected or deferred during brainstorming so `agy` does not sneak it in.
4. **`## Constraints & Invariants`:** Relevant Hard Invariants plus feature-specific hard boundaries (e.g., zero `tokio`, cross-platform Linux + Windows, wire-protocol stability, offline deterministic tests).
5. **`## Architectural Decisions Left to the Planner`:** Explicit bullet list of code-level mechanics (config/CLI conventions, error enums, state-machine representation, thread/resource lifecycles, and test matrix across unit / `TestBackend` / integration / PTY / `vps-sim` tests) that `agy` should design after inspecting the live workspace.
6. **`## Verification Criteria`:** Include Lore's standard verification commands:
   - `cargo nextest run --profile agent --cargo-quiet --workspace`
   - `cargo clippy -q --workspace --all-targets -- -D warnings`
   - `cargo fmt --check`
   - `cargo run -p vps-sim -- --test` *(omit only for strictly docs-only changes or work that cannot affect SSH, server, hook, or client transport behavior)*
   - Add `cargo test --doc -q --workspace` whenever doctests are added or modified.
7. **Pre-edit review gate:** End with a closing sentence asking `agy` to present a structured implementation plan (listing the exact design artifacts relevant to this feature—such as schema/config changes, state transitions, test plan, and exact files to create/modify) for review before editing any files.

After the fenced `/plan` block, add a short 2–3 bullet review checklist highlighting the highest-risk implementation gotchas to double-check when `agy` returns its plan.
