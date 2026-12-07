//! Turning a link click into an action.
//!
//! A link in the transcript is model-generated content, so acting on one is an
//! action with real consequences — a browser opens, a URL reaches the OS. This
//! module owns the whole gesture on the application side: finding the link
//! under a pointer, opening a validated URL, copying it, and raising the
//! right-click menu. The security boundary — scheme validation and argv-only
//! process spawning — lives one layer down in [`coda_boot::browser`], so this
//! file only routes to it and reports the outcome, and the menu that drives it
//! stays a pure [`Surface`](crate::surface::Surface).

use coda_boot::browser::{self, BrowserLaunchError, LinkOpenMode};

use super::App;
use crate::surface::context_menu::{LinkAction, LinkMenuSurface};
use crate::transcript::NoticeLevel;

/// The side effects acting on a link has: launching a browser and writing
/// the clipboard.
///
/// A seam so tests drive the real gesture routing without opening a browser
/// or clobbering the user's clipboard. Production uses [`SystemLinkEffects`].
pub(crate) trait LinkEffects: Send {
    fn open(&mut self, url: &str, mode: LinkOpenMode) -> Result<(), BrowserLaunchError>;
    fn copy(&mut self, text: &str) -> Result<(), String>;
}

/// The real browser launch ([`coda_boot::browser::open_link`], which owns
/// validation) and the system clipboard.
pub(crate) struct SystemLinkEffects;

impl LinkEffects for SystemLinkEffects {
    fn open(&mut self, url: &str, mode: LinkOpenMode) -> Result<(), BrowserLaunchError> {
        browser::open_link(url, mode)
    }

    fn copy(&mut self, text: &str) -> Result<(), String> {
        arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.set_text(text))
            .map_err(|err| err.to_string())
    }
}

/// The link a left press landed on: the URL and the exact rendered run, so a
/// release on a different link — or on a transcript that reflowed under the
/// pointer — is not taken for the same click.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LinkTarget {
    url: String,
    row: usize,
    start: usize,
}

impl App {
    /// The link run under a pointer position, identified precisely enough to
    /// match a press against its release.
    pub(super) fn link_target_at(&self, column: u16, row: u16) -> Option<LinkTarget> {
        let pos = self.mouse_to_selection(column, row)?;
        let line = self.rows.get(pos.row)?;
        let span = line.link_span_at(pos.col)?;
        Some(LinkTarget { url: span.url.to_string(), row: pos.row, start: span.start })
    }

    /// Abandons any link click in progress, so its release opens nothing.
    pub(super) fn cancel_link_press(&mut self) {
        self.link_press = None;
    }

    /// Completes a link click on a left release that selected nothing.
    ///
    /// Opens only when the release lands on the very link run the press did
    /// and no surface has come up in between. A release with no press behind
    /// it is not a click — the terminal may have owned the press (Windows
    /// Terminal launches a Ctrl+clicked URL itself and forwards only the
    /// release) — so it opens nothing and leaves the next click untouched.
    pub(super) fn release_link_press(&mut self, column: u16, row: u16) {
        let pressed = self.link_press.take();
        let target = self.link_target_at(column, row);
        let ignored = match (pressed, target) {
            (None, Some(_)) => Some("unmatched_release"),
            (Some(_), _) if !self.surfaces.is_empty() => Some("intercepted"),
            (Some(pressed), Some(target)) if pressed == target => {
                self.open_link(&target.url, LinkOpenMode::Default, "click");
                None
            }
            (Some(_), _) => Some("target_changed"),
            (None, None) => None,
        };
        if let Some(reason) = ignored {
            coda_diagnostics::record(coda_diagnostics::Event::LinkGestureIgnored { reason });
        }
    }

    /// The hyperlink under a pointer position, if the click landed on one.
    ///
    /// Reuses the existing screen-cell → transcript-row mapping, then asks the
    /// row itself whether that cell is inside a link. Returns an owned URL so
    /// the caller is not tied to the row borrow while it acts on the result.
    /// A click on ordinary, non-link text yields `None`, which is what makes a
    /// plain click there do nothing.
    pub(super) fn link_at_pointer(&self, column: u16, row: u16) -> Option<String> {
        let pos = self.mouse_to_selection(column, row)?;
        self.rows.get(pos.row)?.link_at(pos.col).map(str::to_string)
    }

    /// Opens a validated link, reporting any refusal to the user.
    ///
    /// The URL is never handed to the OS without validation: [`coda_boot`]
    /// checks the scheme and spawns an argv process with no shell. A refusal —
    /// a dangerous scheme, or private mode with no private-capable browser — is
    /// surfaced as a notice rather than swallowed, so the user is never told a
    /// window is private when it is not.
    pub(super) fn open_link(&mut self, url: &str, mode: LinkOpenMode, trigger: &'static str) {
        let result = self.link_effects.open(url, mode);
        let outcome = match &result {
            Ok(()) => "launched",
            Err(
                BrowserLaunchError::PrivateModeUnavailable
                | BrowserLaunchError::SchemeNotAllowed(_)
                | BrowserLaunchError::UnsafeUrl
                | BrowserLaunchError::InvalidUrl,
            ) => "refused",
            Err(
                BrowserLaunchError::LauncherUnavailable
                | BrowserLaunchError::RuntimeUnavailable
                | BrowserLaunchError::Launch(_),
            ) => "failed",
        };
        coda_diagnostics::record(coda_diagnostics::Event::LinkActivation { trigger, outcome });
        match result {
            Ok(()) => {
                let destination = match mode {
                    LinkOpenMode::Default => "browser",
                    LinkOpenMode::Private => "private window",
                };
                self.hint(format!("Opening link in {destination}."));
            }
            Err(BrowserLaunchError::PrivateModeUnavailable) => self.notice(
                "No browser that supports a private window was found, so the link was \
                 not opened. Open it in a normal window instead.",
                NoticeLevel::Warning,
            ),
            Err(BrowserLaunchError::SchemeNotAllowed(scheme)) => self.notice(
                format!(
                    "Refused to open a {scheme} link — only http, https and mailto are allowed."
                ),
                NoticeLevel::Warning,
            ),
            Err(err) => self.notice(
                format!("Could not open the link: {err}"),
                NoticeLevel::Warning,
            ),
        }
    }

    /// Copies a link's destination to the clipboard.
    ///
    /// Uses the same clipboard path as every other copy in the app rather than
    /// introducing a second mechanism.
    pub(super) fn copy_link(&mut self, url: &str) {
        match self.link_effects.copy(url) {
            Ok(()) => self.hint(format!("Copied link — {} characters.", url.chars().count())),
            Err(err) => self.notice(
                format!("Could not access the clipboard: {err}"),
                NoticeLevel::Warning,
            ),
        }
    }

    /// Opens the right-click context menu for a link.
    ///
    /// The link's capabilities are resolved here, where filesystem access is
    /// allowed, and handed to the surface, which must stay pure. So the menu
    /// can disable an entry it could only have had refused. The `anchor` is the
    /// pointer cell the click landed on, so the menu opens beside it like a
    /// native context menu rather than centred on the screen.
    pub(super) fn open_link_menu(&mut self, url: String, anchor: (u16, u16)) {
        let capabilities = browser::link_capabilities(&url);
        self.surfaces.push(Box::new(
            LinkMenuSurface::new(url, capabilities.openable, capabilities.private)
                .at(anchor.0, anchor.1),
        ));
        self.dirty = true;
    }

    /// The link under a pointer position, with its on-row bounds, for hover.
    ///
    /// Like [`link_at_pointer`](Self::link_at_pointer) but keeps the cell
    /// range, which is what the draw layer underlines. The row index is into
    /// the cached `rows`, matching what the draw layer is handed, so the two
    /// never disagree about which run to mark.
    pub(super) fn hovered_link_at_pointer(
        &self,
        column: u16,
        row: u16,
    ) -> Option<crate::draw::HoveredLink> {
        let pos = self.mouse_to_selection(column, row)?;
        let span = self.rows.get(pos.row)?.link_span_at(pos.col)?;
        Some(crate::draw::HoveredLink { row: pos.row, start: span.start, end: span.end })
    }

    /// Recomputes the hovered link after a pointer move, redrawing on change.
    ///
    /// A mouse-move fires for every cell the pointer crosses, so redrawing on
    /// each one would make the whole TUI crawl. The frame is marked dirty only
    /// when the hovered link actually changes — crossing into, out of, or
    /// between links — which happens a handful of times per gesture, not once
    /// per cell. A link beneath an open surface is never hovered: the surface
    /// owns the pointer, so the underline is cleared while one is up.
    pub(super) fn update_hovered_link(&mut self, column: u16, row: u16) {
        let next = self
            .surfaces
            .is_empty()
            .then(|| self.hovered_link_at_pointer(column, row))
            .flatten();
        if next != self.hovered_link {
            self.hovered_link = next;
            self.dirty = true;
        }
    }

    /// Performs the action a link context menu emitted, closing the menu first.
    pub(super) fn perform_link_action(&mut self, url: String, action: LinkAction) {
        // The menu is done the moment a choice is made; close it before acting
        // so a notice or hint is not drawn underneath a stale overlay.
        self.surfaces.pop();
        match action {
            LinkAction::Copy => self.copy_link(&url),
            LinkAction::Open => self.open_link(&url, LinkOpenMode::Default, "menu_open"),
            LinkAction::OpenPrivate => {
                self.open_link(&url, LinkOpenMode::Private, "menu_private")
            }
        }
    }
}
