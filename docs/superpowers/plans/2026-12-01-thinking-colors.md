# Thinking colors Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Normal thinking is never red; working is gold, thinking a distinct amber, per built-in theme and 16-color fallback.

**Architecture:** Change only `operational_working` / `operational_thinking` in `WARM_EMBER` and `COOL_DARK` (`rust/crates/coda-render/src/theme.rs`). Add theme tests (hue family, fallback family, WCAG contrast, untouched error/warning) and status/activity rendering tests in `rust/crates/coda-tui/src/render/draw.rs`.

**Tech Stack:** Rust, ratatui `Color`, cargo test. Spec: `docs/superpowers/specs/2026-12-01-thinking-colors-design.md`.

---

### Task 1: Theme roles

**Files:**
- Modify: `rust/crates/coda-render/src/theme.rs` (palette consts + `mod tests`)

- [ ] **Step 1: Write the failing tests** (append inside `mod tests`)

```rust
    fn rgb(theme: &Theme, role: Role) -> (u8, u8, u8) {
        match theme.clone().with_depth(ColorDepth::TrueColor).fg(role) {
            Color::Rgb(r, g, b) => (r, g, b),
            other => panic!("{role:?} is not truecolor: {other:?}"),
        }
    }

    fn hue((r, g, b): (u8, u8, u8)) -> f64 {
        let (r, g, b) = (r as f64, g as f64, b as f64);
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        if max == min {
            return 0.0;
        }
        let h = if max == r {
            60.0 * ((g - b) / (max - min))
        } else if max == g {
            60.0 * ((b - r) / (max - min) + 2.0)
        } else {
            60.0 * ((r - g) / (max - min) + 4.0)
        };
        if h < 0.0 { h + 360.0 } else { h }
    }

    fn contrast(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
        fn lum((r, g, b): (u8, u8, u8)) -> f64 {
            let lin = |c: u8| {
                let c = c as f64 / 255.0;
                if c <= 0.03928 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
        }
        let (la, lb) = (lum(a), lum(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    fn builtin_themes() -> Vec<Theme> {
        Theme::names().iter().map(|n| Theme::by_name(n).unwrap()).collect()
    }

    #[test]
    fn working_and_thinking_are_warm_distinct_and_never_red() {
        for theme in builtin_themes() {
            let working = rgb(&theme, Role::OperationalWorking);
            let thinking = rgb(&theme, Role::OperationalThinking);
            for (role, c) in [("working", working), ("thinking", thinking)] {
                let h = hue(c);
                assert!((25.0..=60.0).contains(&h), "{} {role} hue {h} not amber/gold", theme.name);
            }
            assert_ne!(working, thinking, "{}", theme.name);
            assert!(hue(thinking) < hue(working), "{}: thinking should be the more orange of the pair", theme.name);

            let ansi = theme.clone().with_depth(ColorDepth::Ansi16);
            for role in [Role::OperationalWorking, Role::OperationalThinking] {
                let c = ansi.fg(role);
                assert!(matches!(c, Color::Yellow | Color::LightYellow), "{} {role:?} falls back to {c:?}", theme.name);
            }
        }
    }

    #[test]
    fn working_and_thinking_meet_aa_contrast_on_every_builtin_surface() {
        for theme in builtin_themes() {
            for role in [Role::OperationalWorking, Role::OperationalThinking] {
                for bg in [Role::Background, Role::ComposerPanelBackground, Role::UserBackground] {
                    let ratio = contrast(rgb(&theme, role), rgb(&theme, bg));
                    assert!(ratio >= 4.5, "{} {role:?} on {bg:?}: {ratio:.2}", theme.name);
                }
            }
        }
    }

    #[test]
    fn error_and_warning_keep_their_existing_treatment() {
        let we = Theme::warm_ember();
        assert_eq!(rgb(&we, Role::Error), (217, 104, 93));
        assert_eq!(rgb(&we, Role::Warning), (240, 199, 94));
        let cd = Theme::cool_dark();
        assert_eq!(rgb(&cd, Role::Error), (226, 106, 116));
        assert_eq!(rgb(&cd, Role::Warning), (224, 186, 96));
        for theme in builtin_themes() {
            let ansi = theme.with_depth(ColorDepth::Ansi16);
            assert_eq!(ansi.fg(Role::Error), Color::Red);
            assert_eq!(ansi.fg(Role::Warning), Color::Yellow);
        }
    }
```

Check first that `Role::Warning` maps to the `warn` slot and `Role::Error` to `error` (see `Theme::color`); adjust expected tuples to whatever the CURRENT code returns so the third test passes before and after the palette change (it is a guard, not a red test).

- [ ] **Step 2: Run, expect the first test to FAIL** (Warm Ember thinking hue 0°, Cool Dark blue/magenta)

Run (from `rust/`): `cargo test -p coda-render --lib theme::tests`

- [ ] **Step 3: Change the palettes**

`WARM_EMBER`:
```rust
    operational_working: ThemeColor::new(222, 190, 130, Color::LightYellow),
    operational_thinking: ThemeColor::new(230, 140, 60, Color::Yellow),
```
`COOL_DARK`:
```rust
    operational_working: ThemeColor::new(214, 190, 130, Color::LightYellow),
    operational_thinking: ThemeColor::new(240, 156, 76, Color::Yellow),
```
Add a one-line comment above the Warm Ember pair: gold for work, amber for thinking; thinking is never red (it is not an error).

- [ ] **Step 4: Run, expect PASS**: `cargo test -p coda-render --lib theme::tests`

### Task 2: Status and activity rendering use the roles

**Files:**
- Modify: `rust/crates/coda-tui/src/render/draw.rs` (`mod tests`)

- [ ] **Step 1: Add test** — for each of `Theme::warm_ember()` / `Theme::cool_dark()` × `ColorDepth::{TrueColor, Ansi16}`: build `UiState::new()`, apply `UiEvent::Submitted { text: "go".into() }`, set `state.activity = Activity::Thinking`; assert `status_spans(&state, &Viewport::new(), &theme)[0]` has content containing `"thinking"` and `style.fg == Some(theme.fg(Role::OperationalThinking))`, and that fg is not `Color::Red`, `Color::LightRed`, nor equal to `theme.fg(Role::Error)`. Then render `draw_activity` into a `ratatui::Terminal::new(TestBackend::new(80,1))` with `Instant::now()` and assert the first non-blank cell's `fg` equals `theme.fg(Role::OperationalThinking)`. Repeat with `Activity::Working` → `OperationalWorking`, and assert the working and thinking fgs differ in TrueColor.

- [ ] **Step 2: Run**: `cargo test -p coda-tui --lib render::draw::tests` → PASS (the theme change already landed; the test guards the wiring).

### Task 3: Version + commit

- [ ] Bump `version.json` `build` to 192.
- [ ] `cargo test --workspace` from `rust/`, zero warnings.
- [ ] Commit `fix(theme): gold working and amber thinking, never red` with the Copilot trailer.
