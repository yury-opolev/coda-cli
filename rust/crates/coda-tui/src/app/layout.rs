//! Settled frame geometry shared by transcript reflow, drawing and hit-testing.

use ratatui::layout::Rect;

use super::App;
use crate::render::draw;
use crate::transcript::TranscriptStyle;

impl App {
    pub(super) fn layout_frame(&mut self, area: Rect) -> draw::Regions {
        let composer_lines = self
            .composer
            .visual_line_count(draw::composer_text_width(area.width));
        let pending = self.state.queued.len() + self.state.unsent.len();
        let full_regions =
            draw::layout_with_pending(area, composer_lines, false, self.state.is_busy(), pending);
        let full_width = full_regions.transcript.width as usize;
        // The cached rows depend only on the transcript, the display mode and
        // the width: anything else (usage, activity, the composer) leaves
        // them as they are. Resize and Ctrl+L still force a relayout by
        // zeroing `laid_out_width`.
        let invalid = self.laid_out_width == 0
            || self.frame_width != full_width
            || self.state.transcript.revision() != self.laid_out_revision
            || self.state.display_mode != self.laid_out_mode;
        let style = TranscriptStyle::Cards;
        let full_render = invalid.then(|| {
            self.state.transcript.render_with_block_starts_styled(
                full_width,
                self.state.display_mode,
                style,
            )
        });
        if let Some((rows, _)) = &full_render {
            self.full_width_row_count = rows.len();
            self.frame_width = full_width;
            self.laid_out_revision = self.state.transcript.revision();
            self.laid_out_mode = self.state.display_mode;
        }
        // Narrowing can switch tables to stacked cells and make them fit.
        // Decide from full-width content so the scrollbar cannot oscillate.
        let regions = if self.full_width_row_count > full_regions.transcript.height as usize {
            draw::layout_with_pending(area, composer_lines, true, self.state.is_busy(), pending)
        } else {
            full_regions
        };
        let width = regions.transcript.width as usize;
        let height = regions.transcript.height as usize;

        let reanchor = std::mem::take(&mut self.reanchor_pending);
        if invalid || width != self.laid_out_width {
            let (rows, starts) = full_render
                .filter(|_| width == full_width)
                .unwrap_or_else(|| {
                    self.state.transcript.render_with_block_starts_styled(
                        width,
                        self.state.display_mode,
                        style,
                    )
                });
            self.rows = rows;
            self.block_starts = starts;
            self.laid_out_width = width;
            self.place_viewport(height);
        } else if reanchor {
            self.place_viewport(height);
        } else {
            self.viewport.update(self.rows.len(), height);
        }
        regions
    }

    /// Records the pointer geometry of a laid-out frame, so clicks are
    /// hit-tested against the layout about to be drawn.
    pub(super) fn capture_frame_geometry(&mut self, regions: &draw::Regions, frame_width: u16) {
        self.composer_origin = (
            regions.composer.x + draw::COMPOSER_TEXT_COLUMN,
            regions.composer.y + 1,
        );
        self.composer_text_width = draw::composer_text_width(frame_width);
        self.header_id_rect = regions.header.and_then(|h| draw::header_id_rect(h, &self.state));
        self.scrollbar.area = regions.scrollbar;
    }

    /// Follows the tail, or keeps a detached reader on the row they anchored.
    fn place_viewport(&mut self, height: usize) {
        if self.viewport.is_following() {
            self.viewport.update(self.rows.len(), height);
        } else {
            let anchor_row = self.detached_anchor.and_then(|anchor| {
                self.block_starts
                    .get(anchor.block_index)
                    .map(|&start| start + anchor.row_within_block)
            });
            self.viewport
                .update_with_anchor(self.rows.len(), height, anchor_row.unwrap_or(0));
        }
    }
}
