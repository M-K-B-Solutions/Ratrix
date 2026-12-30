# Custom Theming (`colors.toml`)

By default, Ratrix ships with its locked sharp dark monochrome palette (`#000000` / `#FFFFFF`, strict `R == G == B`) paired with restrained green (`OK`), amber (`WARN`), and red (`DANGER`) semantic accents. No theme file is required to run Ratrix, and whenever no `colors.toml` file exists, the locked default palette is used with zero runtime overhead.

If you want Ratrix to follow your desktop palette or wallpaper generator (for example **Noctalia**, **Matugen**, **Luciole**, or **Wallust**), you can provide an optional external `colors.toml` file.

---

## File Locations

Ratrix checks for the theme file in this order:

| Platform / Mode | Path |
| :--- | :--- |
| **Custom override (all OSes)** | `$RATRIX_THEME_FILE` (when set and non-empty; non-UTF-8 Linux paths are preserved verbatim) |
| **Linux** | `~/.config/ratrix/colors.toml` (respects `$XDG_CONFIG_HOME/ratrix/colors.toml`) |
| **Windows** | `%APPDATA%\ratrix\colors.toml` |

---

## Parsing Rules

- Reads **top-level** entries and entries inside the **`[colors]`** section. Other sections such as `[dark]` and `[light]` are ignored.
- Strips a leading UTF-8 BOM if present, and strips `#` comments outside quotes.
- Keys and values may be unquoted, single-quoted (`'...'`), or double-quoted (`"..."`); mismatched quotes are rejected.
- Supported hex formats (leading `#` is optional):
  - `#RGB` (3-digit shorthand, expanded per nibble)
  - `#RRGGBB` (6-digit RGB)
  - `#RRGGBBAA` (8-digit RGBA; the alpha channel is ignored)
- Unknown, omitted, or invalid entries safely fall back to their derived or locked default values.
- **Direct Ratrix token overrides always win verbatim** over Material 3 keys and derived values.

---

## Supported Keys

Every key below is optional and maps directly to `ThemeOverridePalette` in [`crates/ratrix-theme/src/runtime.rs`](../crates/ratrix-theme/src/runtime.rs).

### Material 3 Keys

Standard keys emitted by wallpaper/theme generators. When a surface anchor (`surface`, `surface_container_low`, or `surface_container`) is provided, Ratrix automatically derives stepped elevation layers and enforces WCAG contrast floors (including light-palette support).

| Key | Maps To | Fallback / Auto-Derivation |
| :--- | :--- | :--- |
| `surface` | `bg_void` | Uses the surface anchor (`surface_container_low` / `surface_container`); otherwise `#000000`. |
| `surface_container_low` | `bg_base` | Blends `bg_void` 4% toward `#FFFFFF` (dark) or `#000000` (light). |
| `surface_container` | `bg_elevated` | Blends `bg_base` 5% toward lift color (`#FFFFFF` / `#000000`). |
| `surface_container_high` | `bg_hover` | Falls back to `surface_container_highest`, else blends `bg_elevated` 7% toward lift color. |
| `surface_container_highest` | `border_subtle` | Falls back to `outline_variant` blended 45% with `bg_base`, else blends `bg_hover` 8% toward lift color. |
| `outline` | `border_strong` | Falls back to `outline_variant`, else blends `bg_base` 30% toward lift color. |
| `outline_variant` | `border_subtle`, `border_strong`, `text_muted` | Secondary fallback: blended 45% with `bg_base` for `border_subtle`, direct fallback for `border_strong`, and fallback for `text_muted` when `on_surface_variant` is omitted (WCAG `>= 3.0:1` against `bg_base` when a surface anchor is set). |
| `primary` | `border_bright`, `pure_white` | Defaults to `#FFFFFF` (dark) or `#181818` (light) when a surface anchor is set; otherwise `#FFFFFF`. |
| `on_primary` | `invert_fg` | When omitted (and `primary` or a surface anchor is set), auto-derived as `#000000` or `#FFFFFF` by highest WCAG contrast ratio against resolved `pure_white`. |
| `on_surface` | `text_primary` | When omitted with a surface anchor, starts from `#F2F2F2` (dark) or `#181818` (light) and enforces WCAG `>= 7.0:1` against `bg_base`. |
| `on_surface_variant` | `text_secondary`, `text_muted` | `text_muted` blends `on_surface_variant` 65% with `bg_base`. When omitted with a surface anchor, `text_secondary` blends `text_primary` 72% with `bg_base` (`>= 4.5:1`), and `text_muted` uses `outline_variant` or blends `text_primary` 50% with `bg_base` (`>= 3.0:1`). |
| `error` | `danger_fg` (+ derived `danger_border`, `danger_bg`, `danger_bg_hover`) | Derives border (55%), tint (14%), and hover tint (24%) against `bg_base`. With a surface anchor, `ok`, `warn`, and `danger` all use dark/light base hues (`#166534` / `#8A5300` / `#B42318` on light surfaces) and enforce WCAG `>= 4.5:1` against both `bg_base` and their own tinted `*_bg`. |

### Direct Ratrix Token Overrides

Direct keys are applied in the final pass and override both Material 3 mappings and derived values verbatim.

#### Base & Inverted Surface Tokens

| Key | Alias | Default | Role |
| :--- | :--- | :--- | :--- |
| `bg_void` | — | `#000000` | Deepest canvas, video stage backdrop, Space rail background |
| `bg_base` | — | `#0A0A0A` | Primary window surface, chat feed background |
| `bg_elevated` | — | `#141414` | Sidebars, composer box, panels, modals |
| `bg_hover` | — | `#1F1F1F` | Structural hover fill |
| `border_subtle` | — | `#262626` | `1px` grid seams and structural dividers |
| `border_strong` | — | `#525252` | Focused inputs, active containers, buttons |
| `border_bright` | — | `#FFFFFF` | Active selection frames, critical focus borders |
| `text_muted` | — | `#7A7A7A` | Timestamps, secondary metadata, disabled labels |
| `text_secondary` | — | `#B5B5B5` | Channel names, subtitles, settings descriptions |
| `text_primary` | — | `#F2F2F2` | Message body text |
| `pure_white` | `accent_bg` | `#FFFFFF` | Active inverted surfaces, bold headers, primary focus |
| `invert_fg` | `accent_fg` | `#000000` | Text and icons on inverted (`pure_white`) surfaces |

> If both a key and its alias (for example `pure_white` and `accent_bg`) are present in the same file, the later line wins.

#### Semantic Accent Tokens

| Key | Default | Role |
| :--- | :--- | :--- |
| `ok_fg` | `#58C487` | Connected, live, low-ping, and verified E2EE foreground |
| `ok_border` | `#2D6A47` | `OK` badge/button border |
| `ok_bg` | `#0D1C14` | `OK` dark surface tint |
| `ok_bg_hover` | `#132A1E` | `OK` hover surface tint |
| `warn_fg` | `#E0B050` | Degraded, medium-ping, unverified, and warning foreground |
| `warn_border` | `#7A5C22` | `WARN` badge/button border |
| `warn_bg` | `#1C160B` | `WARN` dark surface tint |
| `warn_bg_hover` | `#2A2010` | `WARN` hover surface tint |
| `danger_fg` | `#EB7474` | Danger actions, errors, high-ping, and mute alert foreground |
| `danger_border` | `#7F3232` | `DANGER` badge/button border |
| `danger_bg` | `#1C0D0D` | `DANGER` dark surface tint |
| `danger_bg_hover` | `#2B1414` | `DANGER` hover surface tint |

---

## Automatic Contrast & Inverted Button States

- **Auto `on_primary` / `INVERT_FG`:** When `on_primary` is omitted (and `primary` or a surface anchor is set), Ratrix computes the WCAG relative-luminance contrast ratio of both `#000000` and `#FFFFFF` against the resolved `pure_white` color and selects whichever yields higher contrast.
- **Inverted button hover/active (`inverted_hover_bg` / `inverted_active_bg`):** In `ratrix-ui`, inverted button hover states blend `PURE_WHITE` 95% toward `INVERT_FG` (exact `#F2F2F2` on the default `#FFFFFF` / `#000000` palette), and active/pressed states blend `PURE_WHITE` 85% toward `INVERT_FG`. This keeps button labels readable across dark, mid-tone, and light palettes without requiring extra hover keys.

---

## Examples

### Minimal Example

Useful for quick accent tweaks or letting Ratrix derive elevation tiers and readable contrast automatically:

```toml
[colors]
surface = "#12162b"
primary = "#677de4"
```

### Full Material 3 + Direct Override Example

Compatible with output generated by Matugen, Noctalia, Luciole, or Wallust (any extra `[dark]` or `[light]` sections in the same file are ignored):

```toml
[colors]
surface = "#12162b"
surface_container_low = "#151a33"
surface_container = "#181e3a"
surface_container_high = "#1e2548"
surface_container_highest = "#242d57"
outline = "#606374"
outline_variant = "#474a5c"
primary = "#677de4"
on_primary = "#181b25"
on_surface = "#f2f2f3"
on_surface_variant = "#afb0b6"
error = "#fd4663"

# Optional direct Ratrix overrides (always win verbatim over [colors] mappings)
# bg_void = "#0e1120"
# bg_base = "#151a33"
# bg_elevated = "#181e3a"
# bg_hover = "#1e2548"
# border_subtle = "#242d57"
# border_strong = "#606374"
# border_bright = "#677de4"
# text_muted = "#7c8094"
# text_secondary = "#afb0b6"
# text_primary = "#f2f2f3"
# accent_bg = "#677de4"   # alias for pure_white
# accent_fg = "#181b25"   # alias for invert_fg
# ok_fg = "#58c487"
# ok_border = "#2d6a47"
# ok_bg = "#0d1c14"
# ok_bg_hover = "#132a1e"
# warn_fg = "#e0b050"
# warn_border = "#7a5c22"
# warn_bg = "#1c160b"
# warn_bg_hover = "#2a2010"
# danger_fg = "#eb7474"
# danger_border = "#7f3232"
# danger_bg = "#1c0d0d"
# danger_bg_hover = "#2b1414"
```

---

## Live Hot-Reload, Safety Limits & Reverting

- **Startup load:** If `colors.toml` exists at launch, Ratrix loads it synchronously before the first paint so there is no monochrome flash.
- **Hot-reload:** Edits (including same-length atomic replacements) reload automatically across both main and popout windows while any Ratrix window is visible. The watcher polls every `750 ms` when the file exists and every `10 s` when absent, running all filesystem checks inside `spawn_blocking`.
- **Zero-CPU tray pause:** When all Ratrix windows are hidden to the system tray, the watcher pauses completely (zero timer wakeups, zero syscalls) and checks immediately when a window is restored.
- **File validation:** Only **regular UTF-8 files `<= 64 KiB`** (`65536` bytes) are accepted. Directories, FIFOs, and device nodes are rejected without blocking startup (`O_NONBLOCK` + `is_file()` checks on Linux; `is_file()` checks before and after open on Windows). Oversized or non-UTF-8 files are rejected with a warning instead of being silently truncated.
- **Revert to default monochrome:** Delete `colors.toml` (or unset `$RATRIX_THEME_FILE`). Ratrix immediately restores its locked monochrome default palette.
