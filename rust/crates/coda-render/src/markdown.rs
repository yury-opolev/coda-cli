//! Markdown rendering into transcript rows.
//!
//! Assistant output is markdown, but a terminal transcript is a list of styled
//! rows. This module walks the CommonMark event stream and produces rows whose
//! colour comes from the block context, matching the C# formatter: inline
//! emphasis is *stripped* rather than styled, and only structural elements
//! (headings, code, callouts, links) change colour.
//! Plain `http(s)://` URLs are detected once per paragraph, table cell and
//! code line (see [`crate::links`]) and become links like `[text](url)` ones;
//! explicit links win where the two overlap, and code keeps its syntax
//! colours (the URL is only made clickable).
//! Tables are buffered to share terminal-cell column widths and wrap each cell
//! independently inside connected, single-line box-drawing borders. Headers
//! are centered unless Markdown specifies a column alignment. If minimal
//! columns cannot fit, cells are stacked in order; a wide grapheme in a
//! one-cell viewport is shown as an ellipsis.

use std::sync::Arc;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use unicode_segmentation::UnicodeSegmentation;

use crate::diff;
use crate::line::{LinkSpan, RenderLine, Span};
use crate::links::{self, LinkTarget};
use crate::syntax::{Language, Tokenizer};
use crate::text;
use crate::theme::Role;

/// A GitHub-style admonition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Callout {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl Callout {
    fn parse(marker: &str) -> Option<Callout> {
        match marker.trim().to_ascii_uppercase().as_str() {
            "[!NOTE]" => Some(Callout::Note),
            "[!TIP]" => Some(Callout::Tip),
            "[!IMPORTANT]" => Some(Callout::Important),
            "[!WARNING]" => Some(Callout::Warning),
            "[!CAUTION]" => Some(Callout::Caution),
            _ => None,
        }
    }

    fn glyph(self) -> &'static str {
        match self {
            Callout::Note => "\u{2139}",      // ℹ
            Callout::Tip => "\u{2726}",       // ✦
            Callout::Important => "\u{203C}", // ‼
            Callout::Warning => "\u{26A0}",   // ⚠
            Callout::Caution => "\u{2297}",   // ⊗
        }
    }

    fn label(self) -> &'static str {
        match self {
            Callout::Note => "NOTE",
            Callout::Tip => "TIP",
            Callout::Important => "IMPORTANT",
            Callout::Warning => "WARNING",
            Callout::Caution => "CAUTION",
        }
    }

    fn role(self) -> Role {
        match self {
            Callout::Note => Role::CalloutNote,
            Callout::Tip => Role::CalloutTip,
            Callout::Important => Role::CalloutImportant,
            Callout::Warning => Role::CalloutWarning,
            Callout::Caution => Role::CalloutCaution,
        }
    }
}

/// A link discovered while accumulating inline text.
///
/// Records both what the link *is* (its `url`) and how it must look (the
/// [`Role`] its display text takes — [`Role::Link`], or [`Role::LinkDeceptive`]
/// when the text lies about where it leads). `start`/`end` are `char` offsets
/// into the paragraph buffer; they turn into cell coordinates only once the row
/// they fall on is known, because that is the first point a wide glyph's true
/// width can be measured.
#[derive(Debug, Clone)]
struct InlineLink {
    start: usize,
    end: usize,
    role: Role,
    url: Arc<str>,
    /// Detected in plain text rather than written as `[text](url)`.
    bare: bool,
}

/// Accumulated inline text plus the link ranges found inside it.
#[derive(Debug, Default)]
struct InlineBuffer {
    text: String,
    links: Vec<InlineLink>,
}

struct Table {
    alignments: Vec<Alignment>,
    rows: Vec<Vec<InlineBuffer>>,
}

impl InlineBuffer {
    fn push(&mut self, text: &str) {
        self.text.push_str(text);
    }

    fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }

    fn take(&mut self) -> (String, Vec<InlineLink>) {
        (
            std::mem::take(&mut self.text),
            std::mem::take(&mut self.links),
        )
    }
}

/// Renders markdown into rows wrapped to `width` cells.
pub fn render(markdown: &str, width: usize) -> Vec<RenderLine> {
    render_streaming(markdown, width, true)
}

/// Renders markdown that may still be streaming in.
///
/// While `complete` is false and the source does not end in whitespace, a
/// bare URL that is the very last thing rendered may still be growing
/// (`https://exa` before `mple.com` arrives), so it is left unlinked rather
/// than pointing at a partial destination. The next delta re-renders the block
/// and links it once text past it proves it finished.
pub fn render_streaming(markdown: &str, width: usize, complete: bool) -> Vec<RenderLine> {
    let mut renderer = Renderer::new(width);
    renderer.render(markdown);
    let growing = !complete && markdown.chars().last().is_some_and(|c| !c.is_whitespace());
    if growing {
        renderer.drop_provisional_url();
    }
    renderer.out
}

/// The most recent bare URL rendered, and whether it might still be growing.
struct TrailingUrl {
    url: Arc<str>,
    /// Rows it was rendered on; `end` doubles as "nothing rendered after it".
    rows: std::ops::Range<usize>,
    /// Only non-whitespace follows it in its logical text.
    open_ended: bool,
}

struct Renderer {
    width: usize,
    out: Vec<RenderLine>,
    inline: InlineBuffer,
    table: Option<Table>,
    /// Current left indent in cells.
    indent: usize,
    /// One entry per open list: `Some(next_number)` for ordered lists.
    lists: Vec<Option<u64>>,
    /// Set when a list item has started but its marker is not yet emitted.
    pending_marker: Option<String>,
    /// Open fenced code block and its language.
    code_block: Option<Language>,
    code_buffer: String,
    /// Set when the open fence was tagged `diff`/`patch`.
    code_is_diff: bool,
    /// Active callout and its nesting depth in blockquotes.
    callout: Option<Callout>,
    quote_depth: usize,
    /// Role for the current text run.
    role: Role,
    /// True while collecting a heading.
    in_heading: bool,
    /// Link destination currently being collected, for deception checks.
    link_target: Option<String>,
    link_start: Option<usize>,
    in_image: bool,
    /// Suppresses the blank line before the very first block.
    wrote_any: bool,
    /// The last bare URL rendered, for streaming's provisional tail.
    trailing_url: Option<TrailingUrl>,
}

impl Renderer {
    fn new(width: usize) -> Self {
        Self {
            width: width.max(1),
            out: Vec::new(),
            inline: InlineBuffer::default(),
            table: None,
            indent: 0,
            lists: Vec::new(),
            pending_marker: None,
            code_block: None,
            code_buffer: String::new(),
            code_is_diff: false,
            callout: None,
            quote_depth: 0,
            role: Role::Assistant,
            in_heading: false,
            link_target: None,
            link_start: None,
            in_image: false,
            wrote_any: false,
            trailing_url: None,
        }
    }

    fn render(&mut self, markdown: &str) {
        let mut options = Options::empty();
        options.insert(Options::ENABLE_TABLES);
        options.insert(Options::ENABLE_STRIKETHROUGH);

        for event in Parser::new_ext(markdown, options) {
            self.handle(event);
        }
        self.flush_inline();
    }

    /// Records the last target of a logical text, if it is a bare URL, as the
    /// candidate provisional tail; anything else clears the candidate.
    fn note_trailing_url(&mut self, text: &str, last: Option<(&LinkTarget, bool)>, rows_start: usize) {
        self.trailing_url = match last {
            Some((target, true)) => Some(TrailingUrl {
                url: target.url.clone(),
                rows: rows_start..self.out.len(),
                open_ended: !text[target.range.end..].chars().any(char::is_whitespace),
            }),
            _ => None,
        };
    }

    /// Unlinks the trailing bare URL if nothing was rendered after it and
    /// nothing but more URL-ish text follows it.
    fn drop_provisional_url(&mut self) {
        let Some(trailing) = self.trailing_url.take() else { return };
        if !trailing.open_ended || trailing.rows.end != self.out.len() {
            return;
        }
        for row in &mut self.out[trailing.rows] {
            let removed: Vec<(usize, usize)> = row
                .links
                .iter()
                .filter(|link| Arc::ptr_eq(&link.url, &trailing.url))
                .map(|link| (link.start, link.end))
                .collect();
            if removed.is_empty() {
                continue;
            }
            row.links.retain(|link| !Arc::ptr_eq(&link.url, &trailing.url));
            row.spans.retain(|span| {
                span.role != Role::Link || !removed.contains(&(span.start, span.end))
            });
        }
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => {
                if self.code_block.is_some() {
                    self.code_buffer.push_str(&text);
                } else {
                    self.inline.push(&text);
                }
            }
            // Inline code carries no distinct colour in the C# formatter; only
            // its content is emitted.
            Event::Code(code) => self.inline.push(&code),
            Event::SoftBreak => self.inline.push(" "),
            Event::HardBreak => {
                if self.table.is_some() {
                    self.inline.push(" ");
                } else {
                    self.flush_inline();
                }
            }
            Event::Rule => {
                self.blank_line();
                let rule = "\u{2500}".repeat(self.available_width().min(self.width));
                self.push_row(rule, Role::DiffContext, Vec::new());
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                // Raw HTML is shown literally rather than interpreted.
                self.inline.push(&html);
            }
            Event::TaskListMarker(checked) => {
                self.inline.push(if checked { "[x] " } else { "[ ] " });
            }
            Event::FootnoteReference(name) => {
                self.inline.push(&format!("[^{name}]"));
            }
            Event::InlineMath(math) | Event::DisplayMath(math) => self.inline.push(&math),
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => {
                self.blank_line();
            }
            Tag::Heading { level, .. } => {
                self.blank_line();
                self.in_heading = true;
                self.role = Role::Heading;
                let _ = level;
            }
            Tag::BlockQuote(_) => {
                self.quote_depth += 1;
                self.blank_line();
            }
            Tag::CodeBlock(kind) => {
                self.blank_line();
                let language = match &kind {
                    CodeBlockKind::Fenced(info) => Language::from_info_string(info),
                    CodeBlockKind::Indented => Language::None,
                };
                // Remember the raw info string so a `diff` fence can be routed
                // to the diff renderer instead of the syntax highlighter.
                if let CodeBlockKind::Fenced(info) = &kind {
                    let info = info.trim().to_ascii_lowercase();
                    if info == "diff" || info == "patch" {
                        self.code_block = Some(Language::None);
                        self.code_buffer.clear();
                        self.code_is_diff = true;
                        return;
                    }
                }
                self.code_is_diff = false;
                self.code_block = Some(language);
                self.code_buffer.clear();
            }
            Tag::List(start) => {
                if self.lists.is_empty() {
                    self.blank_line();
                }
                self.lists.push(start);
            }
            Tag::Item => {
                let marker = match self.lists.last_mut() {
                    Some(Some(number)) => {
                        let marker = format!("{number}. ");
                        *number += 1;
                        marker
                    }
                    _ => "\u{2022} ".to_string(), // •
                };
                self.pending_marker = Some(marker);
            }
            Tag::Link { dest_url, .. } => {
                self.link_target = Some(dest_url.to_string());
                self.link_start = Some(self.inline.text.chars().count());
            }
            Tag::Image { .. } => {
                self.in_image = true;
            }
            Tag::Table(alignments) => {
                self.flush_inline();
                self.table = Some(Table { alignments, rows: vec![Vec::new()] });
            }
            Tag::TableRow => {
                if let Some(table) = &mut self.table {
                    table.rows.push(Vec::new());
                }
            }
            Tag::TableHead | Tag::TableCell => {}
            // Emphasis carries no terminal styling; only its text is kept.
            Tag::Emphasis
            | Tag::Strong
            | Tag::Strikethrough
            | Tag::Superscript
            | Tag::Subscript
            | Tag::HtmlBlock
            | Tag::FootnoteDefinition(_)
            | Tag::MetadataBlock(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.flush_inline(),
            TagEnd::Heading(_) => {
                self.flush_inline();
                self.in_heading = false;
                self.role = Role::Assistant;
            }
            TagEnd::BlockQuote(_) => {
                self.flush_inline();
                self.quote_depth = self.quote_depth.saturating_sub(1);
                if self.quote_depth == 0 {
                    self.callout = None;
                }
            }
            TagEnd::CodeBlock => self.flush_code_block(),
            TagEnd::List(_) => {
                self.flush_inline();
                self.lists.pop();
            }
            TagEnd::Item => {
                self.flush_inline();
                self.pending_marker = None;
            }
            TagEnd::Link => {
                self.close_link();
            }
            TagEnd::Image => {
                self.in_image = false;
            }
            TagEnd::TableCell => {
                if let Some(table) = &mut self.table {
                    table.rows.last_mut().expect("tables start with a header row")
                        .push(sanitized_table_cell(std::mem::take(&mut self.inline)));
                }
            }
            TagEnd::Table => self.flush_table(),
            _ => {}
        }
    }

    /// Records the link's colour span and destination, flagging deceptive
    /// display text.
    fn close_link(&mut self) {
        let (Some(target), Some(start)) = (self.link_target.take(), self.link_start.take()) else {
            return;
        };
        if self.in_image {
            return;
        }

        let end = self.inline.text.chars().count();
        if end <= start {
            return;
        }

        let display: String = self
            .inline
            .text
            .chars()
            .skip(start)
            .take(end - start)
            .collect();

        if link_text_matches(&display, &target) {
            self.inline.links.push(InlineLink {
                start,
                end,
                role: Role::Link,
                url: target.into(),
                bare: false,
            });
        } else {
            // The display text claims to be a different destination; mark it,
            // and let the warning glyph belong to the link so a click anywhere
            // on the flagged run still resolves to the real target.
            self.inline.push("\u{26A0}"); // ⚠
            self.inline.links.push(InlineLink {
                start,
                end: end + 1,
                role: Role::LinkDeceptive,
                url: target.into(),
                bare: false,
            });
        }
    }

    /// Cells available for content at the current indent.
    fn available_width(&self) -> usize {
        let bar = if self.callout.is_some() { 2 } else { 0 };
        self.width.saturating_sub(self.indent + bar).max(1)
    }

    fn blank_line(&mut self) {
        self.flush_inline();
        if self.wrote_any && !matches!(self.out.last(), Some(l) if l.text.trim().is_empty()) {
            self.out.push(RenderLine::new(String::new(), Role::Assistant));
        }
    }

    /// Emits the buffered inline text as wrapped rows.
    fn flush_inline(&mut self) {
        if self.inline.is_blank() {
            self.inline.take();
            return;
        }

        let (text, links) = self.inline.take();

        // A blockquote whose first line is `[!NOTE]` becomes a callout.
        if self.quote_depth > 0 && self.callout.is_none() {
            if let Some(callout) = first_token(&text).and_then(Callout::parse) {
                // The title row carries the glyph and label but not the bar;
                // only body rows are prefixed.
                let title = format!("{} {}", callout.glyph(), callout.label());
                for chunk in text::wrap(&title, self.available_width()) {
                    self.push_row(chunk, callout.role(), Vec::new());
                }

                self.callout = Some(callout);

                let rest = text[first_token_len(&text)..].trim().to_string();
                if rest.is_empty() {
                    return;
                }
                self.emit_wrapped(&rest, Vec::new());
                return;
            }
        }

        self.emit_wrapped(&text, links);
    }

    fn emit_wrapped(&mut self, text: &str, mut links: Vec<InlineLink>) {
        // Sanitize prose text before wrapping. Model output can contain
        // adversarial control characters and ANSI escape sequences; the draw
        // layer must never receive them. Code blocks are already sanitized in
        // flush_code_block(); this closes the same gap for all inline prose
        // that flows through flush_inline → emit_wrapped.
        remap_links_through_sanitize(text, &mut links);
        let sanitized = text::sanitize(text);
        let text = sanitized.as_str();

        // Explicit links first, then bare URLs that do not overlap them, all in
        // byte offsets of the sanitized paragraph.
        let explicit: Vec<LinkTarget> = links
            .into_iter()
            .map(|link| LinkTarget {
                range: char_to_byte(text, link.start)..char_to_byte(text, link.end),
                url: link.url,
                role: Some(link.role),
            })
            .collect();
        let explicit_starts: Vec<usize> = explicit.iter().map(|t| t.range.start).collect();
        let targets = links::merge_bare(text, explicit, Some(Role::Link));

        let marker = self.pending_marker.take();
        let marker_width = marker.as_deref().map(text::width).unwrap_or(0);
        let budget = self.available_width().saturating_sub(marker_width).max(1);

        let trimmed = text.trim();
        let trim_offset = text.len() - text.trim_start().len();
        let rows_start = self.out.len();

        for (i, mut row) in text::wrap_mapped(trimmed, budget).into_iter().enumerate() {
            row.offset_source(trim_offset);
            let lead = match (&marker, i) {
                (Some(marker), 0) => marker.clone(),
                (Some(_), _) => " ".repeat(marker_width),
                (None, _) => String::new(),
            };

            let (spans, link_spans) = links::row_links(&row, &targets, text::width(&lead));
            self.push_row_with_links(format!("{lead}{}", row.text), self.role, spans, link_spans);
        }

        let last = targets
            .last()
            .map(|target| (target, !explicit_starts.contains(&target.range.start)));
        self.note_trailing_url(text, last, rows_start);
    }

    fn flush_table(&mut self) {
        let Some(table) = self.table.take() else { return };
        let rows_start = self.out.len();
        self.layout_table(&table);

        // A bare URL ending the table's last cell may still be streaming in.
        let last_cell = table.rows.iter().rev().find_map(|row| row.last());
        let trailing = last_cell.and_then(|cell| {
            let link = cell.links.iter().max_by_key(|link| link.start)?;
            let range = char_to_byte(&cell.text, link.start)..char_to_byte(&cell.text, link.end);
            Some((cell.text.clone(), LinkTarget { range, url: link.url.clone(), role: None }, link.bare))
        });
        match trailing {
            Some((text, target, bare)) => self.note_trailing_url(&text, Some((&target, bare)), rows_start),
            None => self.note_trailing_url("", None, rows_start),
        }
    }

    fn layout_table(&mut self, table: &Table) {
        let available = self.available_width();
        let columns = table.alignments.len();
        let mut widths = vec![1; columns];
        let mut minimums = vec![1; columns];
        for row in &table.rows {
            for (column, cell) in row.iter().enumerate() {
                widths[column] = widths[column].max(text::width(cell.text.trim()).min(available));
                minimums[column] = minimums[column].max(
                    cell.text.graphemes(true).map(text::grapheme_width).max().unwrap_or(1),
                );
            }
        }

        let separators = columns.saturating_sub(1) * 3 + 4;
        if minimums.iter().sum::<usize>() + separators > available {
            // Columns cannot fit even one grapheme each. Keep cells in order
            // vertically rather than overflow or silently drop a column.
            for (index, row) in table.rows.iter().enumerate() {
                let role = if index == 0 { Role::Heading } else { Role::Assistant };
                for cell in row {
                    for line in table_cell_rows(cell, available) {
                        self.push_row_with_links(line.text, role, line.spans, line.links);
                    }
                }
                self.push_row("-".repeat(available), Role::DiffContext, Vec::new());
            }
            return;
        }

        let budget = available - separators;
        while widths.iter().sum::<usize>() > budget {
            let column = (0..columns)
                .filter(|&column| widths[column] > minimums[column])
                .max_by_key(|&column| widths[column])
                .expect("minimum column widths fit the budget");
            widths[column] -= 1;
        }

        let segments: Vec<_> = widths.iter().map(|&width| "\u{2500}".repeat(width + 2)).collect();
        let rule = |left, junction, right| format!("{left}{}{right}", segments.join(junction));
        self.push_row(rule("\u{250c}", "\u{252c}", "\u{2510}"), Role::DiffContext, Vec::new());
        for (index, row) in table.rows.iter().enumerate() {
            let role = if index == 0 { Role::Heading } else { Role::Assistant };
            let cells: Vec<_> = row.iter().zip(&widths)
                .map(|(cell, &width)| table_cell_rows(cell, width)).collect();
            let height = cells.iter().map(Vec::len).max().unwrap_or(1);
            for line_index in 0..height {
                let mut value = String::from("\u{2502} ");
                let mut spans = Vec::new();
                let mut links = Vec::new();
                for (column, cell) in cells.iter().enumerate() {
                    if column > 0 {
                        value.push_str(" \u{2502} ");
                    }
                    let line = cell.get(line_index);
                    let text = line.map(|line| line.text.as_str()).unwrap_or("");
                    let padding = widths[column] - text::width(text);
                    let left = match table.alignments[column] {
                        Alignment::Right => padding,
                        Alignment::Center => padding / 2,
                        Alignment::None if index == 0 => padding / 2,
                        Alignment::Left | Alignment::None => 0,
                    };
                    let offset = text::width(&value) + left;
                    value.push_str(&" ".repeat(left));
                    value.push_str(text);
                    value.push_str(&" ".repeat(padding - left));
                    if let Some(line) = line {
                        spans.extend(line.spans.iter().map(|span| span.shifted(offset)));
                        links.extend(line.links.iter().map(|link| link.shifted(offset)));
                    }
                }
                value.push_str(" \u{2502}");
                self.push_row_with_links(value, role, spans, links);
            }
            let border = if index + 1 == table.rows.len() {
                rule("\u{2514}", "\u{2534}", "\u{2518}")
            } else {
                rule("\u{251c}", "\u{253c}", "\u{2524}")
            };
            self.push_row(border, Role::DiffContext, Vec::new());
        }
    }

    fn flush_code_block(&mut self) {
        let Some(language) = self.code_block.take() else {
            return;
        };
        let body = std::mem::take(&mut self.code_buffer);

        // A ```diff fence renders as a real diff when it parses as one.
        if self.code_is_diff && diff::looks_like_diff(&body) {
            let rows = diff::render_with_preamble(&body, self.available_width(), true);
            for row in rows {
                self.out.push(row);
                self.wrote_any = true;
            }
            return;
        }

        let mut tokenizer = Tokenizer::new(language);
        for source_line in body.lines() {
            let sanitized = text::sanitize(source_line);
            let spans = tokenizer.tokenize_line(&sanitized);
            let rows_start = self.out.len();
            let (rows, targets) =
                links::preformatted_rows_with_targets(&sanitized, self.available_width());

            for (i, (chunk, links)) in rows.into_iter().enumerate() {
                // Highlight spans are computed against the unwrapped line, so
                // only the first visual row can carry them. Links carry no
                // colour here: the syntax colours stay, hover reveals them.
                let spans = if i == 0 { spans.clone() } else { Vec::new() };
                self.push_row_with_links(chunk, Role::Code, spans, links);
            }
            self.note_trailing_url(&sanitized, targets.last().map(|t| (t, true)), rows_start);
        }
        // A body ending in a newline was terminated (the fence closed, or more
        // lines follow), so its last URL cannot still be growing.
        if body.ends_with('\n') {
            self.trailing_url = None;
        }
    }

    fn push_row(&mut self, text: String, role: Role, spans: Vec<Span>) {
        self.push_row_with_links(text, role, spans, Vec::new());
    }

    fn push_row_with_links(
        &mut self,
        text: String,
        role: Role,
        spans: Vec<Span>,
        links: Vec<LinkSpan>,
    ) {
        let indent = " ".repeat(self.indent);
        let (prefix, prefix_cells, prefix_role) = match self.callout {
            Some(callout) => (
                format!("{indent}\u{2502} "), // │
                self.indent + 2,
                Some(callout.role()),
            ),
            None => (indent, self.indent, None),
        };

        let shift = text::width(&prefix);
        let mut line = RenderLine::new(format!("{prefix}{text}"), role)
            .with_spans(spans.iter().map(|s| s.shifted(shift)).collect())
            .with_links(links.iter().map(|l| l.shifted(shift)).collect());

        if let Some(prefix_role) = prefix_role {
            line = line.with_prefix(prefix_cells, prefix_role);
        }

        self.out.push(line);
        self.wrote_any = true;
    }
}

fn sanitized_table_cell(mut cell: InlineBuffer) -> InlineBuffer {
    remap_links_through_sanitize(&cell.text, &mut cell.links);
    cell.text = text::sanitize(&cell.text).replace('\n', " ");
    // Bare URLs join the explicit links as ordinary char-offset links, so
    // `table_cell_rows` stays the one source-aware path for cells.
    for range in links::find_urls(&cell.text) {
        let start = cell.text[..range.start].chars().count();
        let end = start + cell.text[range.clone()].chars().count();
        if cell.links.iter().any(|link| link.start < end && start < link.end) {
            continue;
        }
        cell.links.push(InlineLink {
            start,
            end,
            role: Role::Link,
            url: Arc::from(&cell.text[range]),
            bare: true,
        });
    }
    cell.links.sort_by_key(|link| link.start);
    cell
}

/// Byte offset of char `index` in `text` (its length when past the end).
fn char_to_byte(text: &str, index: usize) -> usize {
    text.char_indices().nth(index).map_or(text.len(), |(byte, _)| byte)
}

/// Moves link char offsets from `source` to `text::sanitize(source)`, which
/// can drop escape sequences ahead of a link.
fn remap_links_through_sanitize(source: &str, links: &mut [InlineLink]) {
    for link in links {
        let start: String = source.chars().take(link.start).collect();
        let end: String = source.chars().take(link.end).collect();
        link.start = text::sanitize(&start).chars().count();
        link.end = text::sanitize(&end).chars().count();
    }
}

fn table_cell_rows(cell: &InlineBuffer, width: usize) -> Vec<RenderLine> {
    let mut remaining = cell.text.trim();
    let mut consumed = cell.text.chars().take_while(|c| c.is_whitespace()).count();
    let mut rows = Vec::new();
    while !remaining.is_empty() {
        let mut end = 0;
        let mut used = 0;
        let mut last_space = None;
        for (index, grapheme) in remaining.grapheme_indices(true) {
            let cells = text::grapheme_width(grapheme);
            if used + cells > width {
                // Always consume one grapheme, even if it needs an ellipsis.
                if end == 0 {
                    end = grapheme.len();
                }
                break;
            }
            if grapheme == " " && index > 0 {
                last_space = Some(index);
            }
            end = index + grapheme.len();
            used += cells;
        }
        if end < remaining.len() && !remaining[end..].starts_with(' ') {
            if let Some(space) = last_space {
                end = space;
            }
        }
        let source = &remaining[..end];
        let chunk = source.trim_end_matches(' ');
        let (mut spans, mut links) = row_link_spans(chunk, &cell.links, consumed, 0);
        // Advance through source bytes, never through normalized display text.
        consumed += source.chars().count();
        remaining = &remaining[end..];
        let skipped = remaining.graphemes(true).take_while(|g| *g == " ").count();
        remaining = &remaining[skipped..];
        consumed += skipped;
        // A two-cell grapheme cannot be shown in a one-cell viewport.
        let visible = text::truncate_with_ellipsis(chunk, width);
        let cells = text::width(&visible);
        for span in &mut spans {
            span.start = span.start.min(cells);
            span.end = span.end.min(cells);
        }
        for link in &mut links {
            link.start = link.start.min(cells);
            link.end = link.end.min(cells);
        }
        rows.push(RenderLine::new(visible, Role::Assistant).with_spans(spans).with_links(links));
    }
    if rows.is_empty() {
        rows.push(RenderLine::new(String::new(), Role::Assistant));
    }
    rows
}

/// Whether a link's display text honestly represents its destination.
/// Whether a link's display text is honest about where it goes.
///
/// The test is not "does the text equal the URL" — for a markdown link it
/// almost never does, and `[the STT docs](https://learn.microsoft.com/…)` is
/// entirely honest. Treating that as deceptive flagged practically every link
/// ever rendered, which trained the reader to ignore the warning glyph and so
/// destroyed the one signal it existed to give.
///
/// Only text that *presents itself as a destination* can mislead about one. So
/// prose is always honest, and a URL or bare host in the display text is
/// checked against the real target.
fn link_text_matches(display: &str, target: &str) -> bool {
    let display = display.trim();

    // Prose: not claiming to be a destination, so it cannot lie about one.
    if !looks_like_destination(display) {
        return true;
    }

    if display.eq_ignore_ascii_case(target) {
        return true;
    }
    // `[example.com](https://example.com/path)` is honest: the text names the host.
    match host_of(target) {
        Some(host) => {
            display.eq_ignore_ascii_case(host)
                || display.eq_ignore_ascii_case(host.trim_start_matches("www."))
        }
        // Relative links, anchors and mailto: are not spoofing a host.
        None => !display.contains("://"),
    }
}

/// Whether display text reads as a URL or bare hostname rather than as prose.
///
/// Deliberately narrow: a scheme, or a single dotted token with no whitespace.
/// "Read the docs at example.com for details" is prose that happens to mention
/// a host, and flagging it would bring back the over-warning this guards
/// against.
fn looks_like_destination(display: &str) -> bool {
    if display.contains("://") {
        return true;
    }
    // A bare host is one token, has a dot with something either side, and no
    // spaces: `example.com`, `www.example.co.uk`.
    if display.split_whitespace().count() != 1 {
        return false;
    }
    match display.split_once('.') {
        Some((before, after)) => !before.is_empty() && !after.is_empty() && !after.starts_with('.'),
        None => false,
    }
}

fn host_of(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let host = rest.split(['/', '?', '#']).next()?;
    (!host.is_empty()).then_some(host)
}

fn first_token(text: &str) -> Option<&str> {
    text.trim_start().split_whitespace().next()
}

fn first_token_len(text: &str) -> usize {
    let trimmed = text.trim_start();
    let leading = text.len() - trimmed.len();
    leading + trimmed.split_whitespace().next().map_or(0, str::len)
}

/// Maps link ranges (whole-paragraph `char` offsets) onto one wrapped row, in
/// terminal **cell** coordinates.
///
/// Two coordinate systems meet here. A link is recorded in `char`s while the
/// paragraph is accumulated, but a drawn row is addressed in cells, and a CJK
/// glyph occupies two of them. Converting through the row's own text — summing
/// real glyph widths up to each boundary rather than assuming one char is one
/// cell — is what keeps a link's colour and its clickable range sitting exactly
/// under the text the reader sees, however wide that text is.
///
/// Returns the colour spans and the clickable link spans together because they
/// are derived from the same clip and must never disagree about where a link
/// begins and ends.
fn row_link_spans(
    chunk: &str,
    links: &[InlineLink],
    row_start_char: usize,
    offset_cells: usize,
) -> (Vec<Span>, Vec<LinkSpan>) {
    let row_len_char = chunk.chars().count();
    let row_end_char = row_start_char + row_len_char;

    // Most rows carry no link; skip the width table entirely for them.
    if !links
        .iter()
        .any(|link| link.end.min(row_end_char) > link.start.max(row_start_char))
    {
        return (Vec::new(), Vec::new());
    }

    // Cell offset at each char boundary of the chunk: `cells[i]` is the display
    // width of the first `i` chars, measured per grapheme cluster (never by
    // summing per-char widths) so a zero-width combining mark stays attached to
    // the base glyph it modifies instead of being miscounted on its own. A
    // prefix ending on a cluster boundary segments into the same clusters as
    // the whole chunk, so its width is the running total `acc`; one ending
    // inside a cluster adds the width of that partial cluster. This keeps the
    // table linear in the row length.
    let mut cells = Vec::with_capacity(row_len_char + 1);
    cells.push(0usize);
    let mut acc = 0usize;
    for grapheme in chunk.graphemes(true) {
        for (byte, _) in grapheme.char_indices().skip(1) {
            cells.push(acc + text::width(&grapheme[..byte]));
        }
        acc += text::grapheme_width(grapheme);
        cells.push(acc);
    }

    let mut color = Vec::new();
    let mut clickable = Vec::new();
    for link in links {
        let clipped_start = link.start.max(row_start_char);
        let clipped_end = link.end.min(row_end_char);
        if clipped_end <= clipped_start {
            continue;
        }
        let start = cells[clipped_start - row_start_char] + offset_cells;
        let end = cells[clipped_end - row_start_char] + offset_cells;
        color.push(Span::new(start, end, link.role));
        clickable.push(LinkSpan::new(start, end, link.url.clone()));
    }
    (color, clickable)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The original quadratic definition of `row_link_spans`, kept as an oracle.
    fn reference_row_link_spans(
        chunk: &str,
        links: &[InlineLink],
        row_start_char: usize,
        offset_cells: usize,
    ) -> (Vec<Span>, Vec<LinkSpan>) {
        let row_end_char = row_start_char + chunk.chars().count();
        let mut cells = vec![0usize];
        for (byte, ch) in chunk.char_indices() {
            cells.push(text::width(&chunk[..byte + ch.len_utf8()]));
        }
        let mut color = Vec::new();
        let mut clickable = Vec::new();
        for link in links {
            let clipped_start = link.start.max(row_start_char);
            let clipped_end = link.end.min(row_end_char);
            if clipped_end <= clipped_start {
                continue;
            }
            let start = cells[clipped_start - row_start_char] + offset_cells;
            let end = cells[clipped_end - row_start_char] + offset_cells;
            color.push(Span::new(start, end, link.role));
            clickable.push(LinkSpan::new(start, end, link.url.clone()));
        }
        (color, clickable)
    }

    fn inline_link(start: usize, end: usize) -> InlineLink {
        InlineLink { start, end, role: Role::Link, url: format!("u{start}-{end}").into(), bare: false }
    }

    #[test]
    fn row_link_spans_matches_reference_for_every_sub_range() {
        let chunks = [
            "plain ascii text",
            "漢字かな交じり文 and ascii",
            "family 👨‍👩‍👧 here",
            "thumbs 👍🏽 up 👋🏿",
            "cafe\u{0301} and nai\u{0308}ve",
            "flags 🇺🇸🇬🇧 end",
            "zero\u{200B}width soft\u{AD}hyphen",
            "\u{0301}leading mark 🇺 lone",
            "",
        ];
        for chunk in chunks {
            let len = chunk.chars().count();
            for row_start in [0usize, 3] {
                for offset in [0usize, 4] {
                    // Every link range, including ones reaching in from the
                    // previous row and out to the next.
                    for start in 0..=row_start + len + 1 {
                        for end in start..=row_start + len + 2 {
                            let links = [inline_link(start, end)];
                            assert_eq!(
                                row_link_spans(chunk, &links, row_start, offset),
                                reference_row_link_spans(chunk, &links, row_start, offset),
                                "chunk {chunk:?} link {start}..{end} row_start {row_start}"
                            );
                        }
                    }
                }
            }
            let many = [inline_link(0, 2), inline_link(row_start_mid(len), len + 3), inline_link(1, 1)];
            assert_eq!(
                row_link_spans(chunk, &many, 3, 2),
                reference_row_link_spans(chunk, &many, 3, 2)
            );
        }
    }

    fn row_start_mid(len: usize) -> usize {
        3 + len / 2
    }

    #[test]
    fn row_link_spans_is_empty_when_no_link_touches_the_row() {
        let links = [inline_link(0, 5), inline_link(30, 40), inline_link(12, 12)];
        assert_eq!(row_link_spans("some row text", &links, 10, 2), (Vec::new(), Vec::new()));
    }

    fn texts(markdown: &str, width: usize) -> Vec<String> {
        render(markdown, width)
            .into_iter()
            .map(|l| l.text)
            .collect()
    }

    fn non_blank(markdown: &str, width: usize) -> Vec<String> {
        texts(markdown, width)
            .into_iter()
            .filter(|t| !t.trim().is_empty())
            .collect()
    }

    #[test]
    fn table_borders_align_when_cells_hold_invisible_characters() {
        use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget};

        let markdown = "| Name | Note |\n|---|---|\n| soft\u{AD}hyphen | zero\u{200B}width |\n| \u{FEFF}bom | ok |";
        let rows: Vec<String> = texts(markdown, 60)
            .into_iter()
            .filter(|t| !t.trim().is_empty())
            .collect();
        let area = Rect::new(0, 0, 60, 1);
        let right_edges: Vec<u16> = rows
            .iter()
            .map(|row| {
                let mut buffer = Buffer::empty(area);
                ratatui::text::Line::raw(row.as_str()).render(area, &mut buffer);
                (0..area.width)
                    .rev()
                    .find(|&x| buffer[(x, 0)].symbol() != " ")
                    .expect("a drawn border")
            })
            .collect();
        assert!(
            right_edges.windows(2).all(|pair| pair[0] == pair[1]),
            "right borders drawn at {right_edges:?} for {rows:#?}"
        );
    }

    #[test]
    fn a_link_after_a_stripped_escape_sequence_keeps_its_cells() {
        let rows = render("\u{1b}]8;;x\u{7}see [docs](https://example.com) now", 60);
        let row = rows.iter().find(|r| !r.links.is_empty()).expect("a link row");
        let link = &row.links[0];
        let linked: String = row.text.chars().skip(link.start).take(link.end - link.start).collect();
        assert_eq!(linked, "docs", "{:?} in {:?}", link, row.text);
    }

    #[test]
    fn renders_a_plain_paragraph() {
        assert_eq!(non_blank("hello world", 40), vec!["hello world"]);
    }

    #[test]
    fn wraps_a_paragraph_to_the_width() {
        let rows = non_blank("alpha beta gamma delta epsilon", 12);
        for row in &rows {
            assert!(text::width(row) <= 12, "row {row:?} too wide");
        }
        assert!(rows.len() > 1);
    }

    #[test]
    fn strips_inline_emphasis_but_keeps_its_text() {
        assert_eq!(
            non_blank("**bold** and *italic* and ~~struck~~", 60),
            vec!["bold and italic and struck"]
        );
    }

    #[test]
    fn keeps_inline_code_text_without_backticks() {
        assert_eq!(non_blank("use `cargo test` now", 60), vec!["use cargo test now"]);
    }

    #[test]
    fn renders_headings_in_the_heading_role() {
        let rows = render("# Title\n\nbody", 40);
        let heading = rows.iter().find(|r| r.text.contains("Title")).expect("heading");
        assert_eq!(heading.role, Role::Heading);
        assert!(!heading.text.contains('#'), "heading kept its marker");
    }

    #[test]
    fn renders_body_text_in_the_assistant_role() {
        let rows = render("# Title\n\nbody text", 40);
        let body = rows.iter().find(|r| r.text.contains("body")).expect("body");
        assert_eq!(body.role, Role::Assistant);
    }

    #[test]
    fn renders_unordered_list_bullets() {
        let rows = non_blank("- one\n- two", 40);
        assert_eq!(rows, vec!["\u{2022} one", "\u{2022} two"]);
    }

    #[test]
    fn renders_ordered_list_numbers_from_their_start() {
        let rows = non_blank("3. three\n4. four", 40);
        assert_eq!(rows, vec!["3. three", "4. four"]);
    }

    #[test]
    fn aligns_wrapped_list_text_under_the_first_character() {
        let rows = non_blank("- alpha beta gamma delta", 12);
        assert!(rows[0].starts_with("\u{2022} "));
        for row in &rows[1..] {
            assert!(row.starts_with("  "), "continuation {row:?} not aligned");
        }
    }

    #[test]
    fn renders_a_fenced_code_block_in_the_code_role() {
        let rows = render("```rust\nlet x = 1;\n```", 40);
        let code = rows.iter().find(|r| r.text.contains("let x")).expect("code");
        assert_eq!(code.role, Role::Code);
    }

    #[test]
    fn highlights_a_fenced_code_block() {
        let rows = render("```rust\nlet x = 1;\n```", 40);
        let code = rows.iter().find(|r| r.text.contains("let x")).expect("code");
        assert!(code.spans.iter().any(|s| s.role == Role::SyntaxKeyword));
    }

    #[test]
    fn does_not_highlight_a_code_block_without_a_language() {
        let rows = render("```\nlet x = 1;\n```", 40);
        let code = rows.iter().find(|r| r.text.contains("let x")).expect("code");
        assert!(code.spans.is_empty());
    }

    /// Renders on a worker thread, failing instead of hanging the test runner
    /// if rendering never finishes.
    fn render_within_deadline(markdown: &str, width: usize) -> Vec<RenderLine> {
        use std::sync::mpsc::{self, RecvTimeoutError};
        let markdown = markdown.to_string();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(render(&markdown, width));
        });
        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(rows) => rows,
            Err(RecvTimeoutError::Timeout) => panic!("rendering did not terminate"),
            Err(RecvTimeoutError::Disconnected) => panic!("rendering panicked"),
        }
    }

    const AT_SIGN_COMMAND: &str = "claude plugin install superpowers@superpowers-marketplace";

    #[test]
    fn renders_a_powershell_fence_containing_an_at_sign() {
        let markdown = format!("```powershell\n{AT_SIGN_COMMAND}\n```");
        let rows = render_within_deadline(&markdown, 120);
        assert!(
            rows.iter().any(|r| r.role == Role::Code && r.text.contains(AT_SIGN_COMMAND)),
            "no code row with the command: {rows:?}"
        );
    }

    #[test]
    fn renders_a_multi_paragraph_reply_with_an_at_sign_fence() {
        let markdown = format!(
            "To add the plugin, open a terminal and run the installer.\n\n\
             - make sure the marketplace is registered\n\
             - restart the session afterwards\n\n\
             ```powershell\n{AT_SIGN_COMMAND}\n```\n\n\
             Once it finishes, the new skills are listed by the plugin command."
        );
        let rows = render_within_deadline(&markdown, 120);
        let all: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
        assert!(all.iter().any(|t| t.contains("To add the plugin")), "{all:?}");
        assert!(all.iter().any(|t| t.contains(AT_SIGN_COMMAND)), "{all:?}");
        assert!(all.iter().any(|t| t.contains("Once it finishes")), "{all:?}");
    }

    #[test]
    fn preserves_indentation_inside_a_code_block() {
        let rows = render("```rust\n    indented\n```", 40);
        assert!(rows.iter().any(|r| r.text.starts_with("    indented")));
    }

    #[test]
    fn renders_a_diff_fence_as_a_real_diff() {
        let markdown = "```diff\n--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-old\n+new\n```";
        let rows = render(markdown, 60);
        assert!(rows.iter().any(|r| r.text.contains("Update(x.rs)")));
        assert!(rows.iter().any(|r| r.role == Role::DiffAdded));
    }

    #[test]
    fn falls_back_to_code_when_a_diff_fence_is_not_a_diff() {
        let rows = render("```diff\njust text\n```", 40);
        assert!(rows.iter().any(|r| r.role == Role::Code));
        assert!(!rows.iter().any(|r| r.role == Role::DiffAdded));
    }

    #[test]
    fn renders_a_note_callout_with_its_glyph_and_bar() {
        let rows = render("> [!NOTE]\n> remember this", 40);
        let title = rows.iter().find(|r| r.text.contains("NOTE")).expect("title");
        assert!(title.text.contains('\u{2139}'));
        assert_eq!(title.role, Role::CalloutNote);

        let body = rows
            .iter()
            .find(|r| r.text.contains("remember this"))
            .expect("body");
        assert!(body.text.starts_with("\u{2502} "), "got {:?}", body.text);
        assert_eq!(body.prefix_role, Some(Role::CalloutNote));
    }

    #[test]
    fn recognises_every_callout_kind() {
        for (marker, role) in [
            ("[!NOTE]", Role::CalloutNote),
            ("[!TIP]", Role::CalloutTip),
            ("[!IMPORTANT]", Role::CalloutImportant),
            ("[!WARNING]", Role::CalloutWarning),
            ("[!CAUTION]", Role::CalloutCaution),
        ] {
            let rows = render(&format!("> {marker}\n> body"), 40);
            assert!(
                rows.iter().any(|r| r.role == role),
                "{marker} did not produce {role:?}"
            );
        }
    }

    #[test]
    fn renders_a_plain_blockquote_without_a_callout_bar() {
        let rows = render("> just a quote", 40);
        assert!(rows.iter().all(|r| r.prefix_role.is_none()));
    }

    #[test]
    fn colours_an_honest_link() {
        let rows = render("[example.com](https://example.com/page)", 60);
        let row = rows.iter().find(|r| !r.spans.is_empty()).expect("a link row");
        assert_eq!(row.spans[0].role, Role::Link);
    }

    #[test]
    fn colours_a_bare_url_link_as_honest() {
        let rows = render("[https://example.com](https://example.com)", 60);
        let row = rows.iter().find(|r| !r.spans.is_empty()).expect("a link row");
        assert_eq!(row.spans[0].role, Role::Link);
    }

    #[test]
    fn flags_a_deceptive_link_with_a_warning_glyph() {        let rows = render("[bank.com](https://evil.example/phish)", 60);
        let row = rows
            .iter()
            .find(|r| r.text.contains("bank.com"))
            .expect("a link row");
        assert!(row.text.contains('\u{26A0}'), "got {:?}", row.text);
        assert_eq!(row.spans[0].role, Role::LinkDeceptive);
    }

    /// REGRESSION: prose display text was treated as deceptive because it did
    /// not equal the URL — which is true of practically every markdown link
    /// ever written. Every link rendered with a warning glyph, which trained
    /// the reader to ignore it and destroyed the signal entirely.
    #[test]
    fn ordinary_prose_link_text_is_never_flagged() {
        for source in [
            "[STT documentation](https://learn.microsoft.com/azure/ai-services/speech-service/)",
            "[the docs](https://example.com/a/b)",
            "[click here](https://example.com)",
            "[Read the guide at example.com for details](https://other.example/x)",
        ] {
            let rows = render(source, 100);
            let flagged = rows.iter().any(|r| r.text.contains('\u{26A0}'));
            assert!(!flagged, "prose must not be flagged: {source}");
        }
    }

    /// The signal still has to work where it matters: text that *presents
    /// itself as a destination* and points somewhere else.
    #[test]
    fn text_posing_as_a_destination_is_still_flagged() {
        for source in [
            "[bank.com](https://evil.example/phish)",
            "[https://good.example](https://evil.example)",
            "[www.paypal.com](https://phish.example)",
        ] {
            let rows = render(source, 100);
            let flagged = rows.iter().any(|r| r.text.contains('\u{26A0}'));
            assert!(flagged, "must be flagged: {source}");
        }
    }

    #[test]
    fn treats_a_relative_link_as_honest() {        let rows = render("[the docs](./docs/readme.md)", 60);
        let row = rows.iter().find(|r| !r.spans.is_empty()).expect("a link row");
        assert_eq!(row.spans[0].role, Role::Link);
    }

    #[test]
    fn a_link_row_carries_its_destination_url() {
        let rows = render("see the [docs](https://example.com/docs) now", 60);
        let row = rows.iter().find(|r| !r.links.is_empty()).expect("a link row");
        assert_eq!(&*row.links[0].url, "https://example.com/docs");
    }

    #[test]
    fn a_links_clickable_range_matches_its_ascii_display_text() {
        // The display text names the host, so the link is honest and carries no
        // warning glyph: "example.com" is eleven ASCII cells from the row start.
        let rows = render("[example.com](https://example.com)", 60);
        let row = rows.iter().find(|r| !r.links.is_empty()).expect("a link row");
        assert_eq!((row.links[0].start, row.links[0].end), (0, 11));
        assert_eq!(row.link_at(0), Some("https://example.com"));
        assert_eq!(row.link_at(10), Some("https://example.com"));
        assert_eq!(row.link_at(11), None, "the cell after the link is not clickable");
    }

    #[test]
    fn a_wide_character_in_link_text_does_not_shift_the_clickable_range() {
        // "\u{65E5}\u{672C}\u{8A9E}" is three chars but six cells wide. A range
        // measured in chars would stop at cell three, leaving half the visible
        // link dead to a click. A relative target keeps the link honest (no
        // warning glyph) so the range is exactly the display text.
        let rows = render("[\u{65E5}\u{672C}\u{8A9E}](./page)", 60);
        let row = rows.iter().find(|r| !r.links.is_empty()).expect("a link row");
        assert_eq!((row.links[0].start, row.links[0].end), (0, 6));
        assert_eq!(row.link_at(5), Some("./page"), "the last cell is clickable");
        assert_eq!(row.link_at(6), None, "the cell past the link is not");
    }

    #[test]
    fn wide_text_before_a_link_shifts_it_by_cells_not_chars() {
        // "\u{5B57} " is three cells before the link — a two-cell glyph and a
        // space. Counting chars would place the link two cells too far left.
        let rows = render("\u{5B57} [go](./go)", 60);
        let row = rows.iter().find(|r| !r.links.is_empty()).expect("a link row");
        assert_eq!((row.links[0].start, row.links[0].end), (3, 5));
        assert_eq!(row.link_at(2), None, "the space before the link is not clickable");
        assert_eq!(row.link_at(3), Some("./go"));
    }

    #[test]
    fn a_deceptive_link_still_carries_its_real_destination() {
        let rows = render("[bank.com](https://evil.example/phish)", 60);
        let row = rows.iter().find(|r| !r.links.is_empty()).expect("a link row");
        assert_eq!(&*row.links[0].url, "https://evil.example/phish");
        // The warning glyph is part of the clickable run, so a click anywhere
        // on the flagged text resolves to the true, non-spoofed target.
        assert_eq!(row.link_at(0), Some("https://evil.example/phish"));
    }

    #[test]
    fn a_link_that_wraps_keeps_its_destination_on_every_row() {
        let rows = render("[alpha beta gamma delta](https://example.com/x)", 16);
        let link_rows: Vec<_> = rows.iter().filter(|r| !r.links.is_empty()).collect();
        assert!(link_rows.len() >= 2, "the label should wrap onto more than one row");
        for row in link_rows {
            assert!(row.links.iter().all(|l| &*l.url == "https://example.com/x"));
        }
    }

    #[test]
    fn renders_an_image_as_its_alt_text() {
        let rows = non_blank("![a diagram](x.png)", 40);
        assert_eq!(rows, vec!["a diagram"]);
    }

    #[test]
    fn renders_a_horizontal_rule() {
        let rows = render("a\n\n---\n\nb", 10);
        assert!(rows.iter().any(|r| r.text.starts_with('\u{2500}')));
    }

    #[test]
    fn renders_table_headers_in_the_heading_role() {
        let markdown = "| a | b |\n|---|---|\n| 1 | 2 |";
        let rows = render(markdown, 40);
        assert!(rows.iter().any(|r| r.role == Role::Heading));
        assert!(rows.iter().any(|r| r.text.contains('1')));
    }

    #[test]
    fn tables_have_continuous_borders_with_connected_corners_and_junctions() {
        assert_eq!(
            texts("| A | B |\n|---|---|\n| one | two |\n| x | y |", 40),
            vec![
                "┌─────┬─────┐",
                "│  A  │  B  │",
                "├─────┼─────┤",
                "│ one │ two │",
                "├─────┼─────┤",
                "│ x   │ y   │",
                "└─────┴─────┘",
            ],
        );
    }

    #[test]
    fn tables_share_terminal_cell_widths_and_preserve_empty_cells() {
        let markdown = "| Name | Value |\n|---|---|\n| 界 | e\u{301} |\n| abcdef | 👨‍👩‍👧 |\n| | last |";
        let rows = render(markdown, 40);
        let cells: Vec<_> = rows.iter().filter(|row| row.role != Role::DiffContext)
            .map(|row| {
                let (first, _) = row.text.strip_prefix("│ ").unwrap()
                    .split_once(" │ ").expect("both columns");
                text::width(first)
            }).collect();
        assert_eq!(cells, vec![6, 6, 6, 6]);
        assert!(rows.iter().filter(|row| row.role == Role::Assistant).last().unwrap()
            .text.starts_with(&format!("│ {} │ ", " ".repeat(6))));
        assert!(rows.iter().any(|row| row.text.contains("👨‍👩‍👧")));
    }

    #[test]
    fn tables_honor_column_alignment() {
        let rows = render("| left | middle | right |\n|:---|:---:|---:|\n| a | b | c |", 40);
        let body = rows.iter().find(|row| row.role == Role::Assistant).unwrap();
        assert_eq!(body.text.strip_prefix("│ ").unwrap().strip_suffix(" │").unwrap()
            .split(" │ ").collect::<Vec<_>>(),
            vec!["a   ", "  b   ", "    c"]);
        let header = rows.iter().find(|row| row.role == Role::Heading).unwrap();
        assert_eq!(header.text, "│ left │ middle │ right │");
    }

    #[test]
    fn tables_center_default_headers_without_displacing_links() {
        let rows = render("| [Go](./go) |\n|---|\n| abcdef |", 40);
        assert_eq!(rows[1].text, "│   Go   │");
        assert_eq!(rows[1].links, vec![LinkSpan::new(4, 6, "./go")]);
        assert_eq!(rows[3].text, "│ abcdef │");
        assert_eq!(
            texts("| A |\n|---|\n| abcde |", 40),
            vec!["┌───────┐", "│   A   │", "├───────┤", "│ abcde │", "└───────┘"],
        );
        for (alignment, expected) in [
            (":---", "│ Go     │"),
            (":---:", "│   Go   │"),
            ("---:", "│     Go │"),
        ] {
            let rows = texts(&format!("| Go |\n|{alignment}|\n| abcdef |"), 40);
            assert_eq!(rows[1], expected);
        }
    }

    #[test]
    fn tables_wrap_cells_without_moving_separators_or_losing_links() {
        let rows = render(
            "| Wide | Link |\n|---|---|\n| 界界界界 | [abcdefghijk](https://example.com) |", 19,
        );
        assert!(rows.iter().all(|row| text::width(&row.text) <= 19));
        let body: Vec<_> = rows.iter().filter(|row| row.role == Role::Assistant).collect();
        assert_eq!(body.len(), 2);
        assert_eq!(body[0].text, "│ 界界界 │ abcdef │");
        assert_eq!(body[1].text, "│ 界     │ ghijk  │");
        assert_eq!(body[0].links, vec![LinkSpan::new(11, 17, "https://example.com")]);
        assert_eq!(body[1].links, vec![LinkSpan::new(11, 16, "https://example.com")]);
    }

    #[test]
    fn tables_fit_even_when_the_viewport_is_too_narrow_for_all_columns() {
        let markdown = "| A | B | C |\n|---|---|---|\n| 界界 | abcdefgh | |";
        for width in 1..=20 {
            let rows = render(markdown, width);
            assert!(rows.iter().all(|row| text::width(&row.text) <= width),
                "table overflow at width {width}: {rows:?}");
            if width >= 2 {
                assert!(rows.iter().any(|row| row.text.contains('界')));
            }
        }
    }

    #[test]
    fn tables_keep_word_wrapped_links_attached_after_sanitizing_text() {
        let rows = render(
            "| Link |\n|---|\n| \u{1b}[31m界\u{1b}[0m [ab cd ef](https://example.com) |", 10,
        );
        let body: Vec<_> = rows.iter().filter(|row| row.role == Role::Assistant).collect();
        assert_eq!(body.len(), 2);
        assert_eq!(body[0].text, "│ 界 ab  │");
        assert_eq!(body[1].text, "│ cd ef  │");
        assert_eq!(body[0].links, vec![LinkSpan::new(5, 7, "https://example.com")]);
        assert_eq!(body[1].links, vec![LinkSpan::new(2, 7, "https://example.com")]);
        assert!(rows.iter().all(|row| !row.text.contains('\u{1b}')));
    }

    #[test]
    fn tables_preserve_source_offsets_across_repeated_spaces_and_multibyte_links() {
        let rows = render("| H |\n|---|\n| a  b [界界](https://example.com) |", 8);
        let body: Vec<_> = rows.iter().filter(|row| row.role == Role::Assistant).collect();
        assert_eq!(body.len(), 2);
        assert_eq!(body[0].text, "│ a  b │");
        assert_eq!(body[1].text, "│ 界界 │");
        assert!(body[0].links.is_empty());
        assert_eq!(body[1].links, vec![LinkSpan::new(2, 6, "https://example.com")]);
    }

    #[test]
    fn separates_blocks_with_a_blank_line() {
        let rows = texts("first\n\nsecond", 40);
        let blank_index = rows.iter().position(|r| r.trim().is_empty());
        assert!(blank_index.is_some(), "no blank separator in {rows:?}");
    }

    #[test]
    fn does_not_start_the_output_with_a_blank_line() {
        let rows = texts("hello", 40);
        assert!(!rows[0].trim().is_empty(), "leading blank in {rows:?}");
    }

    #[test]
    fn renders_a_task_list_marker() {
        let rows = non_blank("- [x] done\n- [ ] todo", 40);
        assert!(rows[0].contains("[x] done"));
        assert!(rows[1].contains("[ ] todo"));
    }

    #[test]
    fn no_row_ever_exceeds_the_requested_width() {
        let markdown = "# A fairly long heading that must wrap somewhere\n\n\
             Some body text with a [link](https://example.com/a/very/long/path) inside it.\n\n\
             - a list item that is also quite long and needs to wrap\n\n\
             ```rust\nfn main() { println!(\"a long line of source code here\"); }\n```\n\n\
             > [!WARNING]\n> a callout body that is long enough to wrap as well";

        for width in [8usize, 12, 20, 40, 80] {
            for row in render(markdown, width) {
                assert!(
                    text::width(&row.text) <= width,
                    "row {:?} exceeds width {width}",
                    row.text
                );
            }
        }
    }

    #[test]
    fn handles_empty_input() {
        assert!(render("", 40).is_empty());
    }

    #[test]
    fn never_panics_on_adversarial_markdown() {
        let samples = [
            "```",
            "```rust",
            "> [!",
            "[](",
            "|",
            "|||",
            "- ",
            "#",
            "***",
            "\u{1b}[31mescape",
            "🚀 **bold 🚀**",
            "> > > deep",
        ];
        for sample in samples {
            for width in [1usize, 5, 40] {
                let _ = render(sample, width);
            }
        }
    }

    // Control characters in assistant prose must not survive into rendered output.
    // Adversarial model responses could contain bytes that corrupt the terminal.
    #[test]
    fn control_character_in_prose_is_stripped() {
        // U+0007 (BEL) and U+0001 (SOH) are control characters that must be stripped.
        let rows = non_blank("hello\u{0007}world", 40);
        let combined: String = rows.join("");
        assert!(
            !combined.contains('\u{0007}'),
            "BEL must be stripped from prose; got {combined:?}"
        );
        assert!(combined.contains("hello"), "prose text must survive; got {combined:?}");
        assert!(combined.contains("world"), "prose text must survive; got {combined:?}");
    }

    // ANSI escape sequences in assistant prose must not survive into rendered output.
    #[test]
    fn ansi_escape_in_prose_is_stripped() {
        // ESC [ 3 2 m is the "set foreground green" ANSI sequence.
        let rows = non_blank("before\u{1b}[32mafter", 40);
        let combined: String = rows.join("");
        assert!(
            !combined.contains('\u{1b}'),
            "ANSI escape must be stripped from prose; got {combined:?}"
        );
        assert!(combined.contains("before"), "text before escape must survive");
        assert!(combined.contains("after"), "text after escape must survive");
    }

    // ── Plain URLs ─────────────────────────────────────────────────────────

    /// The row text under a link's cells.
    fn covered(row: &RenderLine, link: &LinkSpan) -> String {
        let mut cell = 0;
        let mut out = String::new();
        for grapheme in row.text.graphemes(true) {
            if cell >= link.start && cell < link.end {
                out.push_str(grapheme);
            }
            cell += text::grapheme_width(grapheme);
        }
        out
    }

    /// Every (row, link) fragment in order.
    fn fragments(rows: &[RenderLine]) -> Vec<(&RenderLine, &LinkSpan)> {
        rows.iter().flat_map(|row| row.links.iter().map(move |link| (row, link))).collect()
    }

    /// Asserts `url` is linked on every fragment, which together cover exactly
    /// its text, every cell resolving to it and the cell after the last not.
    fn assert_fully_linked(rows: &[RenderLine], url: &str, min_rows: usize) {
        let parts: Vec<_> = fragments(rows).into_iter().filter(|(_, l)| &*l.url == url).collect();
        assert!(parts.len() >= min_rows, "{} fragments of {url} in {rows:#?}", parts.len());
        let first = parts[0].1.url.clone();
        let mut text = String::new();
        for (row, link) in &parts {
            assert!(Arc::ptr_eq(&first, &link.url), "fragments share one destination");
            for cell in link.start..link.end {
                assert_eq!(row.link_at(cell), Some(url), "cell {cell} of {:?}", row.text);
            }
            text.push_str(&covered(row, link));
        }
        assert_eq!(text, url);
        let (last_row, last) = parts.last().unwrap();
        assert_eq!(last_row.link_at(last.end - 1), Some(url), "the final char is clickable");
        assert_eq!(last_row.link_at(last.end), None, "the cell after the URL is not");
    }

    #[test]
    fn a_hard_split_explicit_link_keeps_exact_cells_on_every_row() {
        let url = "https://example.com/abcdefghijklmnopqrstuvwxyz";
        let rows = render(&format!("x [{url}]({url}) y"), 12);
        assert_fully_linked(&rows, url, 4);
    }

    #[test]
    fn a_bare_url_wrapped_over_many_rows_links_every_cell_of_every_fragment() {
        let url = "https://example.com/a/really/long/path/to/something?x=1&y=%20#frag";
        let rows = render(&format!("see {url} end"), 20);
        assert_fully_linked(&rows, url, 3);
        for (row, link) in fragments(&rows) {
            let span = Span::new(link.start, link.end, Role::Link);
            assert!(row.spans.contains(&span), "prose URLs are coloured: {:?}", row.spans);
        }
    }

    #[test]
    fn several_bare_urls_in_a_paragraph_stop_at_punctuation_and_parentheses() {
        let rows = render("See https://a.com/x, and (https://b.com/y).", 80);
        assert_eq!(
            rows[0].links,
            vec![LinkSpan::new(4, 19, "https://a.com/x"), LinkSpan::new(26, 41, "https://b.com/y")]
        );
        assert_eq!(
            rows[0].spans,
            vec![Span::new(4, 19, Role::Link), Span::new(26, 41, Role::Link)]
        );
    }

    #[test]
    fn explicit_links_take_precedence_over_bare_urls() {
        let rows = render("[docs](https://real.com) https://real.com", 80);
        assert_eq!(rows[0].text, "docs https://real.com");
        assert_eq!(
            rows[0].links,
            vec![LinkSpan::new(0, 4, "https://real.com"), LinkSpan::new(5, 21, "https://real.com")]
        );

        let rows = render("[https://good.com](https://evil.com)", 80);
        assert_eq!(rows[0].text, "https://good.com\u{26A0}");
        assert_eq!(rows[0].links, vec![LinkSpan::new(0, 17, "https://evil.com")]);
        assert_eq!(rows[0].spans, vec![Span::new(0, 17, Role::LinkDeceptive)]);
    }

    #[test]
    fn a_url_in_inline_code_is_linked() {
        let rows = render("run `https://e.com/c` now", 80);
        assert_eq!(rows[0].text, "run https://e.com/c now");
        assert_eq!(rows[0].links, vec![LinkSpan::new(4, 19, "https://e.com/c")]);
    }

    #[test]
    fn a_url_in_a_table_cell_is_linked_across_wrapped_cell_rows_inside_the_borders() {
        let url = "https://example.com/some/long/path";
        let rows = render(&format!("| Link | Note |\n|---|---|\n| {url} | x |"), 30);
        assert!(rows.iter().all(|row| text::width(&row.text) <= 30));
        assert_fully_linked(&rows, url, 2);
        for (row, link) in fragments(&rows) {
            let text = covered(row, link);
            assert!(!text.contains('\u{2502}') && !text.contains(' '), "{text:?}");
            assert!(link.start >= 2, "the left border and inset are not the link");
            assert!(row.spans.contains(&Span::new(link.start, link.end, Role::Link)));
        }
    }

    #[test]
    fn a_url_in_a_fenced_code_block_is_linked_without_recolouring() {
        let line = "let u = \"https://e.com/q?a=1\";";
        let rows = render(&format!("```rust\n{line}\n```"), 80);
        let row = rows.iter().find(|r| r.text == line).expect("the code row");
        assert_eq!(row.links, vec![LinkSpan::new(9, 28, "https://e.com/q?a=1")]);
        let syntax = Tokenizer::new(Language::from_info_string("rust")).tokenize_line(line);
        assert_eq!(row.spans, syntax, "syntax colours are untouched");
        assert!(row.spans.iter().all(|s| s.role != Role::Link));
    }

    #[test]
    fn a_wrapped_url_in_a_code_block_is_linked_on_every_row() {
        let url = "https://example.com/a/b/c/d/e/f/g";
        let rows = render(&format!("```\n  x = {url}\n```"), 12);
        assert_fully_linked(&rows, url, 3);
        assert!(rows.iter().all(|row| row.spans.is_empty()));
    }

    #[test]
    fn a_url_after_a_stripped_escape_sequence_covers_only_visible_cells() {
        let rows = render("\u{1b}[31mhttps://e.com\u{1b}[0m", 80);
        assert_eq!(rows[0].text, "https://e.com");
        assert_eq!(rows[0].links, vec![LinkSpan::new(0, 13, "https://e.com")]);
    }

    #[test]
    fn wide_text_before_a_bare_url_shifts_it_by_cells() {
        let rows = render("日本語 https://e.com/x", 80);
        assert_eq!(rows[0].links, vec![LinkSpan::new(7, 22, "https://e.com/x")]);
    }

    #[test]
    fn a_url_is_never_joined_with_the_text_on_the_next_line() {
        for markdown in [
            "```\nhttps://e.com/a\ncontinued\n```",
            "https://e.com/a\n\ncontinued",
            "https://e.com/a\ncontinued",
        ] {
            let rows = render(markdown, 80);
            let urls: Vec<_> = fragments(&rows).iter().map(|(_, l)| l.url.to_string()).collect();
            assert_eq!(urls, vec!["https://e.com/a"], "{markdown:?}");
        }
    }

    #[test]
    fn a_hard_split_url_in_a_list_item_excludes_the_marker_and_indent() {
        let url = "https://example.com/a/really/long/path/segment";
        let rows = render(&format!("- see {url}"), 20);
        assert!(rows[0].text.starts_with("\u{2022} "));
        assert_fully_linked(&rows, url, 3);
        assert!(fragments(&rows).iter().all(|(_, link)| link.start >= 2));
    }

    #[test]
    fn a_growing_url_at_the_end_of_a_stream_is_provisional() {
        assert!(fragments(&render_streaming("go to https://exa", 80, false)).is_empty());
        assert!(fragments(&render_streaming("go to https://example.com/path", 80, false)).is_empty());
        let rows = render_streaming("go to https://example.com/path", 80, false);
        assert!(rows[0].spans.is_empty(), "no colour for a provisional URL either");

        let rows = render_streaming("go to https://example.com/path ", 80, false);
        assert_eq!(rows[0].links, vec![LinkSpan::new(6, 30, "https://example.com/path")]);
        let rows = render_streaming("go to https://example.com/path", 80, true);
        assert_eq!(rows[0].links, vec![LinkSpan::new(6, 30, "https://example.com/path")]);
    }

    #[test]
    fn streamed_deltas_end_in_one_full_target_and_never_a_partial_one() {
        let full = "https://example.com/path";
        let mut source = String::new();
        for delta in ["see https://exa", "mple.com/pa", "th done"] {
            source.push_str(delta);
            let rows = render_streaming(&source, 80, false);
            for (_, link) in fragments(&rows) {
                assert_eq!(&*link.url, full, "after {source:?}");
            }
        }
        assert_fully_linked(&render_streaming(&source, 80, false), full, 1);
        assert_fully_linked(&render_streaming(&source, 80, true), full, 1);
    }

    #[test]
    fn only_the_trailing_url_is_provisional() {
        let rows = render_streaming("a https://a.com/x b https://b.com/y", 80, false);
        assert_eq!(rows[0].links, vec![LinkSpan::new(2, 17, "https://a.com/x")]);
    }

    #[test]
    fn a_growing_url_in_a_streaming_code_block_is_provisional() {
        assert!(fragments(&render_streaming("```\nhttps://exa", 80, false)).is_empty());
        let rows = render_streaming("```\nhttps://example.com\n", 80, false);
        assert_eq!(fragments(&rows).len(), 1);
        let rows = render_streaming("```\nhttps://exa", 80, true);
        assert_eq!(fragments(&rows).len(), 1);
    }

    #[test]
    fn a_url_ending_a_closed_streaming_code_block_is_linked() {
        let rows = render_streaming("```\nhttps://e.com/x\n```", 80, false);
        let found: Vec<_> = fragments(&rows).into_iter().map(|(_, l)| l.url.to_string()).collect();
        assert_eq!(found, vec!["https://e.com/x"]);
        let rows = render_streaming("```\nhttps://e.com/x\n```\n", 80, false);
        assert_eq!(fragments(&rows).len(), 1);
    }
}
