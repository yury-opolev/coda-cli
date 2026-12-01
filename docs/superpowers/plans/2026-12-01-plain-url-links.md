# Plain URL links Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Plain `http(s)://` URLs in every transcript content type become native Coda links (click, hover, context menu, copy) on every wrapped fragment, sharing one `Arc<str>` destination.

**Architecture:** Detect with `linkify` on sanitized logical text once per block render (`coda_render::links`), wrap with source-aware `text::wrap_mapped` / `wrap_preformatted_mapped`, map source byte ranges to cell ranges per row, attach `LinkSpan { url: Arc<str> }`. TUI action layer is reused; a small effects seam makes browser/clipboard mockable in the App harness.

**Tech Stack:** Rust, ratatui, pulldown-cmark, linkify 0.12, unicode-segmentation. Spec: `docs/superpowers/specs/2026-12-01-plain-url-links-design.md`.

All commands run from `rust/`. Test discipline: TDD — write the failing test, run it, see it fail for the expected reason, implement, re-run.

---

### Task 1: Shared destinations (`Arc<str>`)

**Files:** `rust/crates/coda-render/src/line.rs`, `rust/crates/coda-render/src/markdown.rs` (InlineLink.url)

- [ ] Test (line.rs): a row with `LinkSpan::new(0, 5, Arc::<str>::from("https://e.com/x"))` passed through `.with_gutter(Gutter::AgentActive)` keeps `Arc::ptr_eq` with the original and is shifted by 3; `link_at` still returns `&str`.
- [ ] Change `LinkSpan.url: String` → `Arc<str>`; `LinkSpan::new(start, end, url: impl Into<Arc<str>>)`; `shifted` clones the Arc; `with_gutter` shifts spans/links in place; `link_at` returns `link.url.as_ref()`. `InlineLink.url: Arc<str>`; `row_link_spans` clones the Arc. Update docs ("links never overlap, because each comes from one `[text](url)` span" → also from one detected URL).
- [ ] `cargo test -p coda-render` green.

### Task 2: Source-aware wrapping

**Files:** `rust/crates/coda-render/src/text.rs`

- [ ] Add:
```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Piece { pub display: usize, pub source: usize, pub len: usize }
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WrappedRow { pub text: String, pub pieces: Vec<Piece> }
impl WrappedRow {
    /// Source byte range the row consumed (first piece start .. last piece end); None when empty.
    pub fn source_range(&self) -> Option<std::ops::Range<usize>>;
    /// Display *cell* range covering `source ∩ row`, or None if disjoint/empty.
    pub fn cells_for(&self, source: std::ops::Range<usize>) -> Option<std::ops::Range<usize>>;
    /// Adds `by` to every piece's source offset (rows wrapped from a sub-slice).
    pub fn offset_source(&mut self, by: usize);
}
pub fn wrap_mapped(text: &str, max_width: usize) -> Vec<WrappedRow>;
pub fn wrap_preformatted_mapped(text: &str, max_width: usize) -> Vec<WrappedRow>;
```
`wrap` / `wrap_preformatted` become `…_mapped(..).into_iter().map(|r| r.text).collect()`; the algorithms are otherwise unchanged so every existing test passes byte-identically. Pieces are verbatim source runs (adjacent runs merged); separator/collapsed spaces inserted by `wrap` are not pieces. `cells_for`: display start = first intersecting piece's mapped start, display end = last intersecting piece's mapped end (so a range spanning an inserted separator is one range); convert with `width(&text[..b])`.
- [ ] Tests: hard-split 3-row word maps each row's source range contiguously with no +1 gap; repeated spaces `"a   b c"` map correctly; wide glyphs (`"日本 https://x.y"`) give cell ranges in cells; `wrap(x)` equals texts of `wrap_mapped(x)` for a table of inputs incl. empty, zero width, leading/trailing spaces.

### Task 3: URL recognition module

**Files:** create `rust/crates/coda-render/src/links.rs`; `lib.rs` (`pub mod links;`); `rust/crates/coda-render/Cargo.toml` (`linkify = "0.12"`; add to workspace deps in `rust/Cargo.toml` if the workspace pins versions there, following existing style).

```rust
/// Byte ranges of http/https URLs in `text`, in order, non-overlapping.
pub fn find_urls(text: &str) -> Vec<std::ops::Range<usize>>;
/// A destination attached to a source byte range, with optional colour.
#[derive(Debug, Clone)]
pub struct LinkTarget { pub range: std::ops::Range<usize>, pub url: Arc<str>, pub role: Option<Role> }
/// Bare URLs as targets (role = `role`), skipping any overlapping `explicit`; result sorted, explicit included.
pub fn merge_bare(text: &str, explicit: Vec<LinkTarget>, role: Option<Role>) -> Vec<LinkTarget>;
/// Colour spans (targets with a role) and LinkSpans for one wrapped row, shifted by `offset_cells`.
pub fn row_links(row: &WrappedRow, targets: &[LinkTarget], offset_cells: usize) -> (Vec<Span>, Vec<LinkSpan>);
/// Sanitized single source line → preformatted rows with LinkSpans only (no colour).
pub fn preformatted_rows(sanitized_line: &str, width: usize) -> Vec<(String, Vec<LinkSpan>)>;
```
`find_urls`: `LinkFinder::new()` with `kinds(&[LinkKind::Url])`, `url_must_have_scheme(true)`; keep a match only if it starts with `http://` or `https://` (ASCII case-insensitive) and has ≥1 char after `://`.
- [ ] Tests: trailing `. , ; : ! ?` and closing quote excluded; `(see https://e.com/a)` excludes `)`; `https://en.wikipedia.org/wiki/Rust_(programming_language)` keeps `)`; `ftp://`, `mailto:`, `www.e.com`, `e.com/x`, `javascript:` → none; `HTTPS://E.COM` → match; two URLs in one line → two ranges; `https://e.com/a\nhttps://f.com` → two separate ranges, neither crossing `\n`; query/fragment/`%20` kept; Unicode text before is fine (byte ranges valid char boundaries).

### Task 4: Markdown integration

**Files:** `rust/crates/coda-render/src/markdown.rs`

- [ ] `pub fn render_streaming(markdown: &str, width: usize, complete: bool) -> Vec<RenderLine>`; `render` calls it with `true`.
- [ ] `emit_wrapped`: sanitize; convert explicit `InlineLink`s (char offsets after `remap_links_through_sanitize`) to byte `LinkTarget`s with their role; `merge_bare(.., Some(Role::Link))`; wrap the trimmed text with `wrap_mapped` and `offset_source(trim_offset)`; per row `row_links(row, &targets, lead_width)`. Delete the `consumed += chunk.chars().count() + 1` estimate.
- [ ] Tables: in `sanitized_table_cell`, after sanitizing, add bare URLs as `InlineLink { role: Role::Link }` (char offsets) skipping overlaps with explicit links; `table_cell_rows` stays the source-aware path. Keep the ellipsis clamp.
- [ ] Code blocks (non-diff): per source line use `links::preformatted_rows`; keep syntax spans on row 0 as today; attach links on every row; no colour spans for links.
- [ ] Provisional tail: track the most recent bare URL emitted (`Arc` + `out.len()` after its rows + whether only non-whitespace follows it in its logical text). At the end of `run`, if `!complete`, the source does not end in whitespace, that URL is still the last emitted content (`out.len()` unchanged) and only non-whitespace followed it, remove its LinkSpans (ptr_eq) and the colour spans with identical ranges from those rows.
- [ ] Tests (each must fail before): (a) 3+-row bare URL at width 20: every cell of every fragment `link_at` == full URL, last char clickable, cell after not; (b) paragraph with two URLs and punctuation `See https://a.com/x, and (https://b.com/y).` → exact ranges; (c) `[docs](https://real.com) https://real.com` explicit keeps its range, bare separately linked; `[https://good.com](https://evil.com)` stays one deceptive link to evil.com, no bare link on the display text; (d) inline code `` `https://e.com/c` `` linked; (e) table cell URL across wrapped cell rows, links exclude `│` borders and padding; (f) fenced code ```` ```rust ```` line `let u = "https://e.com/q?a=1";` → LinkSpan on the URL cells, row spans still the syntax spans (no Role::Link span); (g) `\u{1b}[31mhttps://e.com\u{1b}[0m` → link covers exactly the 13 visible cells; (h) `日本語 https://e.com/x` link cells start at 7; (i) URL then newline in a fenced block / two paragraphs: not joined; (j) streaming: `render_streaming("go to https://exa", 80, false)` has no links; `"go to https://example.com/path"` incomplete → no links; `"go to https://example.com/path "` incomplete → linked; complete → linked full; (k) hard-split URL inside a list item with marker: links exclude the marker/indent.

### Task 5: Other content paths

**Files:** `rust/crates/coda-render/src/tool.rs` (`render_full` result body), `rust/crates/coda-tui/src/transcript.rs` (`render_user`, `render_assistant`, `render_thinking` markdown calls, `Block::CommandOutput`)

- [ ] Tool result body and CommandOutput: use `links::preformatted_rows` per sanitized line, keep role (`Role::Error`/`Role::Code`) and gutters; links only.
- [ ] `render_user`: compute bare targets on the body (`merge_bare(body, vec![], Some(Role::Link))`), wrap first row with `wrap_mapped(body, first_budget)`, then the remainder from the first row's `source_range().end` (skip leading spaces, `offset_source`) at full width; attach `row_links` per row before `with_gutter`. Row texts must stay identical to today.
- [ ] `render_assistant` / thinking body: `markdown::render_streaming(text, content, complete)`.
- [ ] Tests in transcript.rs: user message URL wrapped over ≥3 rows at width 30, each fragment resolves after the gutter (cells < 3 none); tool result URL with `is_error` keeps `Role::Error` and no Link span; resize: same transcript rendered at widths 30/50/120 → every link cell resolves to the full URL and the row text at those cells is part of the URL; streamed assistant `Block::Assistant { complete: false }` deltas end in one correct target when complete.

### Task 6: App harness (mocked browser + clipboard)

**Files:** `rust/crates/coda-tui/src/app/link.rs`, `rust/crates/coda-tui/src/app/mod.rs` (field), new `rust/crates/coda-tui/src/app/link_tests.rs` (registered `#[cfg(test)] mod link_tests;` like `repaint_tests`).

- [ ] Add an effects seam: `pub(crate) trait LinkEffects { fn open(&mut self, url: &str, mode: LinkOpenMode) -> Result<(), BrowserLaunchError>; fn copy(&mut self, text: &str) -> Result<(), String>; }` with a `SystemLinkEffects` default (calls `coda_boot::browser::open_link` / `arboard`), stored on `App` as `Box<dyn LinkEffects + Send>` (check `App` Send requirements); `open_link`/`copy_link` route through it. Tests install a recorder (Arc<Mutex<Vec<…>>>).
- [ ] Tests using `serve::tests::app_with`: push `Block::Assistant { text: "<long URL>", complete: true }` into `app.state.transcript`, call `app.layout_frame(Rect::new(0,0,40,20))` (or whatever lays out rows and sets `transcript` region used by `mouse_to_selection`; read `mouse_to_selection` to set state correctly), then: left Down+Up on each fragment row (first, middle, last char) → recorder gets `open(full, Default)`; right-click → top surface is the link menu with the full URL; choose Copy (drive via `perform_link_action(url, LinkAction::Copy)` or the surface's keyboard) → recorder `copy(full)`; drag from one URL cell to another row → selection, no `open`; click on a neighbouring non-URL word → nothing; scroll the viewport by 1 and click → still the full URL.

### Task 7: Allocation/retention check

**Files:** new `rust/crates/coda-render/tests/link_allocation.rs`

- [ ] A counting `#[global_allocator]` (wrapping `System`, `AtomicUsize` bytes) in this test binary only. Build a 20 000-byte URL (`https://example.com/` + path segments + `?q=…#frag`), render `markdown::render` at width 40 (≈500 rows); assert all LinkSpans across rows `Arc::ptr_eq` one another, the URL text appears once in storage terms, and total bytes allocated during render < 40 × L (an L·R design would be ≈ 500 × L). Also apply `with_gutter` to every row and assert bytes allocated by that step < 64 × rows + total row text length (no per-row URL copies).

### Task 8: Ship

- [ ] `version.json` build = origin/main build + 1 (193 after the colors PR).
- [ ] `cargo test --workspace`, `cargo test -p coda-proto --features schema --lib`, engine contract tests with a release `coda.exe`, zero warnings.
- [ ] Commit with the Copilot trailer.
