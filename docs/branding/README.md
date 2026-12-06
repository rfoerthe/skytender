# Skytender brand

<img src="skytender-mark.svg" width="96" alt="Skytender mark">

The mark is three stacked, fully rounded bars. Together they form a cloud, and they read as
snapshots over time: the lightest bar at the top is the newest.

## Files

| File | Use |
|---|---|
| [`skytender-mark.svg`](skytender-mark.svg) | Full color, on light and dark backgrounds (default) |
| [`skytender-mark-mono.svg`](skytender-mark-mono.svg) | One color (navy), for print and one-color uses |
| [`skytender-mark-white.svg`](skytender-mark-white.svg) | White, on brand blue or photos |
| [`skytender-app-icon.svg`](skytender-app-icon.svg) | App icon: the mark on a navy rounded square |

The web UI's favicon is a copy of `skytender-mark.svg`
(`crates/skytender-server/static/favicon.svg`); the sidebar, login and error pages draw the same
shapes from a `<symbol id="brand-mark">` in `templates/base.html`. Change all three together.

## Construction

- Grid of 64 × 64 units; the mark is optically centered on 32 / 32.
- Bars are 10 units high and fully rounded (radius 5), with 3 units between them.
- From top to bottom: widths 22 · 38 · 38, left edges at 22 · 10 · 16, top edges at 14 · 27 · 40.
- Clear space: one bar height (10 units) on every side.
- Minimum size: 16 px.

## Colors

| Role | Hex |
|---|---|
| Top bar | `#7dd3fc` |
| Middle bar | `#38bdf8` (also the sidebar accent in the web UI) |
| Bottom bar | `#2563eb` (the web UI's accent) |
| Navy (dark backgrounds, mono mark) | `#0f172a` (the web UI's sidebar) |

## Wordmark

"Skytender" set in [Outfit](https://fonts.google.com/specimen/Outfit) SemiBold (600), letter
spacing −2 %, next to the mark with a gap of about a quarter of the mark's height. Outfit is
licensed under the SIL Open Font License. The web UI does not load web fonts, so its sidebar keeps
the system font next to the mark.
