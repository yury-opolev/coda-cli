# Plain http/https URLs as native Coda links — design

Source: "REQUEST CODA TUI", part 1 (2026-12-01).

## Goal

Any fully qualified `http://` / `https://` URL in transcript content — assistant
and thinking Markdown (prose, inline code, tables, fenced code), user messages,
tool output and local command output — gets the same `LinkSpan` metadata an
explicit Markdown link gets, on every wrapped fragment, so the existing
`link_at` → click / hover underline / context menu (Open, Open privately,
Copy link) → validated browser launch / clipboard path works unchanged.

## Decisions

### Recognition: `linkify` 0.12 (MIT/Apache-2.0, one dep: `memchr`)

Evaluated against a hand-written bounded scanner. `linkify` already implements
the boundary rules the request lists (trailing `.,:;!?` and quotes excluded,
balanced `()[]{}` kept, IRIs, never crossing whitespace) and is maintained and
widely used. A scanner would re-grow exactly the ad hoc exception list the
request warns about. We configure `LinkFinder` for `LinkKind::Url` with
`url_must_have_scheme(true)` and then accept only matches whose scheme is
`http`/`https` (ASCII case-insensitive) with a non-empty remainder after `://`.
No bare domains, paths, emails or other schemes.

`linkify` only stops at ASCII whitespace, so each match is also cut at the
first Unicode whitespace (`char::is_whitespace`: U+3000, U+2003, U+2028, ...),
invisible/bidi formatting character (U+00AD, U+200B–U+200F, U+202A–U+202E,
U+2060–U+2064, U+2066–U+2069, U+FEFF — a destination can never hide or reorder
characters) or CJK/fullwidth/typographic terminator
(`。、，．：；！？（）「」『』【】〈〉《》…—`). The cut slice is re-matched with the
same finder so trailing punctuation and bracket balancing apply again, and
scanning resumes at the cut, so a URL after it is still found.

One policy, one function: `coda_render::links::find_urls(&str) -> Vec<Range<usize>>`
over **sanitized logical text** (a whole paragraph / table cell / source line),
called once per block render. Never in `RenderLine::new`, draw, or pointer move.

### Shared destination: `LinkSpan.url: Arc<str>`

`LinkSpan::new(start, end, impl Into<Arc<str>>)`; `link_at` still returns
`&str`. One `Arc<str>` is allocated per logical link; every row fragment,
gutter shift (`with_gutter` now shifts in place) and table offset clones the
`Arc` (refcount bump), so storage is O(L + R) rather than O(L·R). No global
interning. The action layer keeps receiving `String` copies only when the user
acts.

### Source-aware wrapping

`text::wrap_mapped` / `text::wrap_preformatted_mapped` return `WrappedRow { text,
pieces }`, where each piece records a verbatim run copied from the source
(`display byte`, `source byte`, `len`). `wrap` is a thin wrapper and
`wrap_preformatted` a piece-free twin (used when a line has no URL), so
existing output is byte-identical. A source byte range maps to a
display byte range through the pieces (first and last intersecting piece, so
an explicit link spanning a collapsed space stays one span), then to cells with
`text::width` of the row prefix. This replaces the `chunk.chars().count() + 1`
estimate in `emit_wrapped` (wrong for hard-split words and repeated spaces) and
the `chars().skip(head)` re-wrap in `render_user`.

### Precedence, safety, styling

* Explicit Markdown links (`InlineLink`) are collected first; a bare match that
  overlaps any explicit range is dropped. Deceptive-link detection is untouched.
* Detection runs on `text::sanitize` output, so control/OSC sequences can never
  contribute to a destination, and existing scheme validation still happens at
  open time in `coda_boot::browser`.
* Prose (Markdown paragraphs, tables, user messages): bare URLs get the
  `Role::Link` colour span like explicit links. Code blocks, tool output and
  command output: **no colour span** — syntax/error colours stay; only the
  `LinkSpan` is attached, and the existing hover underline reveals it.

### Streaming

`markdown::render_streaming(md, width, complete)`; `render` = complete. When the
block is not complete and the source does not end in whitespace, the last bare
URL in the document is provisional if nothing but non-whitespace follows it in
its logical text and no rows were emitted after it: its `LinkSpan`s (and colour
spans) are removed. The next delta re-renders the block (the transcript
re-renders on content change already), so no stale partial target survives;
completion attaches the final destination. Assistant and thinking blocks pass
their `complete` flag. A fenced code body ending in a newline (closed fence, or
more lines follow) never has a provisional URL.

### Agent messages and user messages

`Block::AgentMessage` text (with its `[source: label]` badge) and its context
line are message content: they are wrapped with `wrap_mapped` and linked like
user messages (`Role::Link` colour), with row texts identical to `text::wrap`.
User message bodies are sanitized before wrapping, so detection and display
agree and no control sequence reaches the draw layer.

### Out of scope

Diff rendering, notices, task cards, tool header JSON, bare domains,
per-block render caching (the separate responsiveness request).

## Testing (acceptance criteria → tests)

1. Long URL ≥3 rows: every cell of every fragment, incl. the final char,
   resolves to the full URL (render + App harness clicks).
2. Copy link via menu (mocked clipboard) yields exact URL with query, fragment,
   `%20`.
3. Punctuation/parentheses/quotes boundaries (`find_urls` unit tests + cells).
4. Wide glyphs / CJK / emoji before a link; multiple URLs per paragraph; one
   test per content type (prose, inline code, table, fence, user, tool,
   command output).
5. Re-render at several widths; scrolled viewport click; table offsets.
6. Explicit link precedence + deceptive warning intact; drag-select over a link
   never opens a browser (mocked).
7. URL, newline, continuation text: not joined.
8. Streaming: deltas `https://exa` → `…mple.com/pa` → `…th done`; provisional
   while growing, single full target after, no partial target in rows.
9. Synthetic allocation test (counting global allocator, separate test binary):
   20 000-char URL over hundreds of rows allocates < a bound far below L·R;
   plus `Arc::ptr_eq` across all fragments after gutter shift.
10. Spans exclude gutters, borders, padding, neighbouring text, after sanitize
    (escape before URL), trimming and the narrow-width ellipsis placeholder.
