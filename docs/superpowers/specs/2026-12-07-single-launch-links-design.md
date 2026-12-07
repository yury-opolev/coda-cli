# Single-launch link activation

Request: "REQUEST CODA urls" (2026-12-07). Clicking a URL in Coda 0.1.198 in
Windows Terminal opens the browser twice, for plain and Ctrl+left-click.

## Evidence (live, this machine)

- Windows Terminal 1.24.12741.0 (`Get-AppxPackage`). `experimental.detectURLs`
  is not set in `settings.json`, so the default applies: URL detection on.
- Coda's Windows backend (`windows-vt`) receives mouse input from Terminal
  as SGR VT reports only. A diagnostic reader with Coda's exact console mode,
  inside a real Terminal window, recorded no native `MOUSE_EVENT` records.
- Plain click: `ESC[<0;51;12M` then `ESC[<0;51;12m`, one press and one
  release. Real Coda 0.1.198 opened a loopback probe URL once.
- Ctrl+click on a detected URL: Terminal opened the URL itself and forwarded
  only the release, `ESC[<16;52;12m` (Ctrl+Up). There was no press. Real Coda
  0.1.198 caused two probe hits. The visible fragment
  (`.../abcdefghijklmno`) came from Terminal. The full URL
  (`.../abcdefghijklmnop`) came from Coda, triggered by the unmatched release.
- Root cause: `App::decide_pointer_action` opens a link on any left release
  that selected nothing. Activation is not gated on a matching press, so a
  host-owned gesture's forwarded release triggers a second launch.
  This is microsoft/terminal#20630 behaviour, fixed upstream in later builds.
- Plain-click duplication did not reproduce with synthetic clicks. The
  remaining duplicate-delivery paths are covered below: duplicate or
  unmatched releases, and dual native plus VT transport.

## Approaches considered

1. **Gesture-owned activation plus a single mouse transport (chosen).** A
   link opens only when a left press and release land on the same link
   target, with nothing invalidating in between. The decoder keeps one mouse
   transport. It needs no timers and no change to host settings.
2. Ignore Ctrl-modified releases. Rejected: this blindly suppresses Ctrl+click.
   With `detectURLs: false`, or a newer Terminal, Coda is the only owner and
   Ctrl+click must still work.
3. Debounce launches by time. Forbidden; it hides the cause.
4. Tell Terminal to stop detecting URLs for Coda. There is no
   application-scoped mechanism, and the global setting must not be edited.

## Design

### Link gesture (coda-tui `app`)

`App.link_press: Option<LinkTarget>`. `LinkTarget` holds the URL, the
transcript row index and the link span's start cell.

- `Down(Left)` reaching transcript selection with no surface open: record
  the target under the pointer, or `None`.
- `Up(Left)`: `take()` the press. Open only when all of these hold:
  - a press exists;
  - the target under the release equals it;
  - no surface is open;
  - nothing is selected.
  A missing press is an unmatched release; it opens nothing and records a
  diagnostic.
- Cancel the press on: any `Drag`, a button-less `Moved` (the button must
  already be up), another button's press, a wheel scroll, `FocusLost`,
  `FocusGained`, resize, a paste, a scrollbar or header gesture, a surface
  being open while input is applied (modal interception), and a session
  reset (new/resumed session).
- A host-owned press followed by a forwarded release has no press, so it
  opens nothing. The next real press records a fresh target, so later clicks
  are never swallowed.
- The context menu (`perform_link_action`) is unchanged: Open and Open
  private launch once, Copy launches nothing.

### Transport (coda-tui `input::decoder`)

The decoder latches the VT transport on its first SGR mouse report. After
that it drops native `MOUSE_EVENT` records, so one physical click cannot
arrive twice. Native records are accepted until a VT report is seen, so the
legacy conhost path is unaffected. The latch (and the native button state)
is reset when input is re-taken after a suspension, since another program
may have left the console using a different transport.

If a console ever delivered a whole click natively before its SGR copy, that
first click could still be seen twice. This has not been observed: Windows
Terminal delivers SGR reports only.

### Diagnostics (coda-diagnostics)

`Event::LinkActivation { trigger, outcome }`:

- `trigger`: `click`, `menu_open` or `menu_private`.
- `outcome`: `launched`, `refused` or `failed`.

`Event::LinkGestureIgnored { reason }`:

- `reason`: `unmatched_release`, `target_changed` or `intercepted`.
  `intercepted` is recorded only when a release reaches the transcript while
  a surface is up; normally the surface or the input guard cancels the press
  first, so the release logs as `unmatched_release`.

These carry no URL. With diagnostics on, a live session counts launch calls
per physical gesture.

## Testing

Each case below runs through the real routing, with a recording
`LinkEffects`:

- plain click and Ctrl+click each launch once;
- a lone release, and a duplicated release after a click, add no launch;
- two clicks launch twice;
- a drag opens nothing;
- every wrapped fragment opens the full URL;
- context-menu Open and Open private launch once, and Copy launches nothing;
- a host-owned Ctrl+click (release only) launches nothing, and the next plain
  click launches once;
- press, then focus loss, resize or an opened surface, then release: no
  launch;
- press on link A, release on link B: no launch.

Decoder tests:

- native plus SGR dual delivery yields one press and one release;
- native-only input still decodes.

Live: rerun the Terminal probe with the fixed build; expect exactly one
probe hit per plain click and per Ctrl+click.
