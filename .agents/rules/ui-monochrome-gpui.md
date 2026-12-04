---
trigger: model_decision
description: "Apply whenever creating or editing UI components, layouts, themes, typography, or GPUI views in ratrix-theme or ratrix-ui."
---

# Ratrix Pure Monochrome Dark GPUI Rules

## Strict Grayscale Palette (`ratrix-theme` ONLY)
Every surface, border, and text color must be a pure neutral gray (`R == G == B`). Zero hue saturation anywhere.
- `BG_VOID`: `#000000` (deepest canvas / video stage backdrop)
- `BG_BASE`: `#0A0A0A` (primary window surface)
- `BG_ELEVATED`: `#141414` (sidebars, panels, composer box, modals)
- `BG_HOVER`: `#1F1F1F` (subtle structural hover fill)
- `BORDER_SUBTLE`: `#262626` (1px layout grid seams)
- `BORDER_STRONG`: `#525252` (focused inputs, active containers, buttons)
- `BORDER_BRIGHT`: `#FFFFFF` (active selection frames, critical focus)
- `TEXT_MUTED`: `#7A7A7A` (timestamps, secondary metadata)
- `TEXT_SECONDARY`: `#B5B5B5` (channel names, subtitles, helper descriptions)
- `TEXT_PRIMARY`: `#F2F2F2` (message body copy — avoids harsh halation on long reads)
- `PURE_WHITE`: `#FFFFFF` (active inverted surfaces, bold headers, focus indicators)
- `INVERT_FG`: `#000000` (text/icons rendered on `#FFFFFF` inverted surfaces)

## Visual & Layout Mechanics
- **Corners:** `0px` default (`2px` absolute max). Zero pills or rounded cards.
- **Zero Blur / Zero Gradients / Zero Soft Shadows:** Use crisp `1px–2px` solid borders and optional zero-blur hard offset shadows (`2px 2px 0px #525252` or `#FFFFFF`) on tactile buttons/soundboard pads that snap on press.
- **State Signalling Without Color:** Differentiate states via hard inversion (`#FFFFFF` bg / `#000000` fg), border weight (`1px` vs `2px`), solid vs hollow glyphs, and explicit monospace tags (`[E2EE: VERIFIED]`, `[E2EE: UNVERIFIED]`, `[LIVE]`, `[MUTED]`, `[DEAFENED]`).
- **Chat Feed Ergonomics:** Do NOT box individual messages in bordered cards. Keep the message stream clean and open; reserve heavy grid lines for chrome, settings, encoder rack, and soundboard pads.
- **Typography:** Clean geometric grotesque sans-serif for chat body; strict tabular monospace for timestamps, bitrates, FPS, codecs, E2EE fingerprints, and status bars.
- **Switchable Layouts:** Support runtime switching in Settings between Layout A (Default: 3-Pane Split), Layout B (Voice-First Stage + Collapsible Chat Drawer), and Layout C (Zero-Sidebar Top Bar + `Ctrl+K` Quick Switcher).
