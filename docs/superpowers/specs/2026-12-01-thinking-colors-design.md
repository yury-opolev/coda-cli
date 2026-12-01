# Theme-aware thinking colors — design

Source: "REQUEST CODA TUI", part 2 (2026-12-01).

## Problem

Warm Ember paints `OperationalThinking` RGB (216, 94, 94) with a `LightRed`
fallback, so healthy reasoning reads as an error. Cool Dark uses blue/magenta,
which is not red but is also not the requested warm "activity" family.

## Decision

Change only the `operational_working` and `operational_thinking` entries of
the two built-in palettes in `coda-render/src/theme.rs`. Working is gold,
thinking a distinct, more orange amber. Nothing else changes: activity enum,
`Activity::role`, effort label (notification style), warning, error, failure,
diff and context colors are untouched.

| Theme | Role | Truecolor | Hue | Contrast vs background | 16-color |
|---|---|---|---|---|---|
| Warm Ember | working | (222, 190, 130) pale gold | 39° | 10.37:1 | `LightYellow` |
| Warm Ember | thinking | (230, 140, 60) amber | 28° | 7.19:1 | `Yellow` |
| Cool Dark | working | (214, 190, 130) pale gold | 43° | 10.29:1 | `LightYellow` |
| Cool Dark | thinking | (240, 156, 76) amber | 29° | 8.53:1 | `Yellow` |

Warm Ember's previous working orange (229, 139, 54) moves to gold so that
thinking can take the amber slot without the two colliding. Both are also
≥ 4.5:1 against each palette's composer panel and user-message backgrounds.

Working is deliberately paler than the warning yellow (RGB distance ≥ 30 in
both themes; review found a first, saturated gold nearly identical to it), so
busy and needs-attention stay apart by colour as well as label.

Fallbacks are yellow-family named colors. `Yellow` is shared with warnings in
the limited palette; warnings stay identifiable by their labels (the status
line always prints "thinking" / "working" / "disconnected"), as requested.

## Alternatives considered

* Add a new "heavy thinking" role or effort-dependent scale — rejected by the
  request (no escalation feature).
* Retint the whole operational group — out of scope; only two entries change.

## Testing

* Per theme × depth: thinking/working resolve to warm hues (25°–60°) in
  truecolor and to `Yellow`/`LightYellow` in 16-color; never `Red`/`LightRed`;
  working ≠ thinking.
* WCAG contrast computation ≥ 4.5:1 against background, composer panel and
  user background for both roles in both themes.
* Error/warning roles keep their prior values.
* Status line (`status_spans`) and the pinned activity row style "thinking"
  with the thinking role in both themes and both depths.
