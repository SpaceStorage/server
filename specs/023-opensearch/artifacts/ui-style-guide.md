# UI style guide — `023-opensearch` search console

**Generated**, do not edit. Source: `crates/admin-ui/src/ui_components.rs`
(`TOKENS`, `COMPONENTS`, `CONTRAST_PAIRS`) and `crates/admin-ui/src/assets/ui.css`.
Regenerate and gate with:

```text
cargo run -p spacestorage-admin-ui --bin ui-style-guide -- --check
cargo run -p spacestorage-admin-ui --bin ui-style-guide -- --write
```

## 1. Rules

- maud server-rendered markup, vanilla JS, one stylesheet (`ui.css`) — no framework, no bundler, no CDN (`FR-OS-1601`).
- A page never names a colour, size or radius literally: it uses a token through a component class (`FR-OS-1619`).
- Light and dark are token sets; the explicit toggle writes `data-theme` on `<html>` and persists it, `prefers-color-scheme` is the default (`FR-OS-1619`).
- Every chart has a table twin in the same region (`FR-OS-1611`, `FR-OS-1617`).
- Every page carries a freshness stamp; a failed refresh turns it stale instead of showing old data as live (`FR-OS-1626`).
- Polling updates go through the keyed renderer; a whole-view `innerHTML` assignment is forbidden (`FR-OS-1621`).
- Focus is always visible (`:focus-visible`), the minimum target is 24 × 24 px, and the layout holds at 360 px and 200 % zoom (`FR-OS-1617`, `FR-OS-1618`).

## 2. Tokens

### color

| Token | Light | Dark | Usage |
|---|---|---|---|
| `--ss-bg` | `#f7f6f2` | `#101318` | page background |
| `--ss-surface` | `#ffffff` | `#171b22` | panel background |
| `--ss-surface-2` | `#f0eee8` | `#1e242d` | nested/raised surface, table header |
| `--ss-ink` | `#16181d` | `#e8eaf0` | primary text |
| `--ss-ink-muted` | `#565d6b` | `#a5adbd` | secondary text; still ≥ 4.5:1 |
| `--ss-line` | `#d9d6cf` | `#333b48` | borders and rules |
| `--ss-accent` | `#0b4fd1` | `#8fb0ff` | links, focus, primary action |
| `--ss-accent-ink` | `#ffffff` | `#0d1017` | text on accent fill |
| `--ss-ok` | `#17663a` | `#79d29b` | health green / success |
| `--ss-warn` | `#7a5b00` | `#e3c266` | health yellow / caution |
| `--ss-bad` | `#a01a1a` | `#ff9c9c` | health red / failure |
| `--ss-info` | `#0d4b7a` | `#8fc9f0` | neutral information |
| `--ss-ok-soft` | `#ddf2e5` | `#12291c` | status pill fill |
| `--ss-warn-soft` | `#f8eec6` | `#2b2410` | status pill fill |
| `--ss-bad-soft` | `#f9dede` | `#2e1414` | status pill fill |
| `--ss-info-soft` | `#ddebf6` | `#12222e` | status pill fill |

### space

| Token | Light | Dark | Usage |
|---|---|---|---|
| `--ss-space-1` | `0.25rem` | — | icon/table gutter |
| `--ss-space-2` | `0.5rem` | — | control gap |
| `--ss-space-3` | `0.75rem` | — | panel inner gap |
| `--ss-space-4` | `1rem` | — | panel padding |
| `--ss-space-5` | `1.5rem` | — | section separation |
| `--ss-space-6` | `2rem` | — | page padding |

### type

| Token | Light | Dark | Usage |
|---|---|---|---|
| `--ss-font-sans` | `"IBM Plex Sans", system-ui, -apple-system, "Segoe UI", sans-serif` | — | body face |
| `--ss-font-mono` | `"IBM Plex Mono", ui-monospace, SFMono-Regular, monospace` | — | code/JSON editor, ids, sizes |
| `--ss-text-xs` | `0.75rem` | — | table header caps |
| `--ss-text-sm` | `0.85rem` | — | secondary text |
| `--ss-text-md` | `1rem` | — | body |
| `--ss-text-lg` | `1.15rem` | — | panel title |
| `--ss-text-xl` | `1.4rem` | — | page title |
| `--ss-text-2xl` | `1.9rem` | — | single big metric |
| `--ss-leading` | `1.45` | — | line height |

### elevation

| Token | Light | Dark | Usage |
|---|---|---|---|
| `--ss-elev-1` | `0 1px 2px rgba(16,19,24,0.08)` | `0 1px 2px rgba(0,0,0,0.6)` | panel |
| `--ss-elev-2` | `0 4px 12px rgba(16,19,24,0.12)` | `0 6px 18px rgba(0,0,0,0.7)` | drawer, dialog |
| `--ss-elev-3` | `0 12px 28px rgba(16,19,24,0.18)` | `0 14px 34px rgba(0,0,0,0.8)` | toast |

### radius

| Token | Light | Dark | Usage |
|---|---|---|---|
| `--ss-radius-sm` | `4px` | — | control |
| `--ss-radius-md` | `6px` | — | panel |
| `--ss-radius-lg` | `10px` | — | dialog |
| `--ss-radius-pill` | `999px` | — | status pill |

### focus

| Token | Light | Dark | Usage |
|---|---|---|---|
| `--ss-focus-width` | `3px` | — | focus-visible outline width |
| `--ss-focus-offset` | `2px` | — | outline offset |
| `--ss-focus-ring` | `var(--ss-accent)` | — | outline color |

### motion

| Token | Light | Dark | Usage |
|---|---|---|---|
| `--ss-motion-fast` | `90ms` | — | hover/press |
| `--ss-motion-base` | `160ms` | — | drawer/dialog/toast |
| `--ss-ease` | `cubic-bezier(.2,.7,.3,1)` | — | standard easing |

### density

| Token | Light | Dark | Usage |
|---|---|---|---|
| `--ss-row-pad-y` | `0.45rem` | — | comfortable table row |
| `--ss-row-pad-y-compact` | `0.2rem` | — | compact table row |

### Measured contrast (WCAG 2.2 AA, ≥ 4.5:1)

| Foreground | Background | Ratio | Minimum |
|---|---|---|---|
| `--ss-ink` | `--ss-bg` | light 16.42:1 / dark 15.47:1 | 4.5 |
| `--ss-ink` | `--ss-surface` | light 17.76:1 / dark 14.35:1 | 4.5 |
| `--ss-ink-muted` | `--ss-bg` | light 6.12:1 / dark 8.25:1 | 4.5 |
| `--ss-ink-muted` | `--ss-surface` | light 6.62:1 / dark 7.66:1 | 4.5 |
| `--ss-accent` | `--ss-surface` | light 6.88:1 / dark 8.08:1 | 4.5 |
| `--ss-ok` | `--ss-ok-soft` | light 5.97:1 / dark 8.46:1 | 4.5 |
| `--ss-warn` | `--ss-warn-soft` | light 5.43:1 / dark 8.94:1 | 4.5 |
| `--ss-bad` | `--ss-bad-soft` | light 6.22:1 / dark 8.55:1 | 4.5 |
| `--ss-info` | `--ss-info-soft` | light 7.50:1 / dark 9.10:1 | 4.5 |
| `--ss-accent-ink` | `--ss-accent` | light 6.88:1 / dark 8.90:1 | 4.5 |

### Generated CSS block

`assets/ui.css` embeds exactly this block between `BEGIN GENERATED TOKENS` and
`END GENERATED TOKENS`; a test fails when the two disagree.

```css
:root {
  color-scheme: light dark;
  --ss-bg: #f7f6f2;
  --ss-surface: #ffffff;
  --ss-surface-2: #f0eee8;
  --ss-ink: #16181d;
  --ss-ink-muted: #565d6b;
  --ss-line: #d9d6cf;
  --ss-accent: #0b4fd1;
  --ss-accent-ink: #ffffff;
  --ss-ok: #17663a;
  --ss-warn: #7a5b00;
  --ss-bad: #a01a1a;
  --ss-info: #0d4b7a;
  --ss-ok-soft: #ddf2e5;
  --ss-warn-soft: #f8eec6;
  --ss-bad-soft: #f9dede;
  --ss-info-soft: #ddebf6;
  --ss-space-1: 0.25rem;
  --ss-space-2: 0.5rem;
  --ss-space-3: 0.75rem;
  --ss-space-4: 1rem;
  --ss-space-5: 1.5rem;
  --ss-space-6: 2rem;
  --ss-font-sans: "IBM Plex Sans", system-ui, -apple-system, "Segoe UI", sans-serif;
  --ss-font-mono: "IBM Plex Mono", ui-monospace, SFMono-Regular, monospace;
  --ss-text-xs: 0.75rem;
  --ss-text-sm: 0.85rem;
  --ss-text-md: 1rem;
  --ss-text-lg: 1.15rem;
  --ss-text-xl: 1.4rem;
  --ss-text-2xl: 1.9rem;
  --ss-leading: 1.45;
  --ss-elev-1: 0 1px 2px rgba(16,19,24,0.08);
  --ss-elev-2: 0 4px 12px rgba(16,19,24,0.12);
  --ss-elev-3: 0 12px 28px rgba(16,19,24,0.18);
  --ss-radius-sm: 4px;
  --ss-radius-md: 6px;
  --ss-radius-lg: 10px;
  --ss-radius-pill: 999px;
  --ss-focus-width: 3px;
  --ss-focus-offset: 2px;
  --ss-focus-ring: var(--ss-accent);
  --ss-motion-fast: 90ms;
  --ss-motion-base: 160ms;
  --ss-ease: cubic-bezier(.2,.7,.3,1);
  --ss-row-pad-y: 0.45rem;
  --ss-row-pad-y-compact: 0.2rem;
}
@media (prefers-color-scheme: dark) {
  :root:not([data-theme="light"]) {
    --ss-bg: #101318;
    --ss-surface: #171b22;
    --ss-surface-2: #1e242d;
    --ss-ink: #e8eaf0;
    --ss-ink-muted: #a5adbd;
    --ss-line: #333b48;
    --ss-accent: #8fb0ff;
    --ss-accent-ink: #0d1017;
    --ss-ok: #79d29b;
    --ss-warn: #e3c266;
    --ss-bad: #ff9c9c;
    --ss-info: #8fc9f0;
    --ss-ok-soft: #12291c;
    --ss-warn-soft: #2b2410;
    --ss-bad-soft: #2e1414;
    --ss-info-soft: #12222e;
    --ss-elev-1: 0 1px 2px rgba(0,0,0,0.6);
    --ss-elev-2: 0 6px 18px rgba(0,0,0,0.7);
    --ss-elev-3: 0 14px 34px rgba(0,0,0,0.8);
  }
}
:root[data-theme="dark"] {
  --ss-bg: #101318;
  --ss-surface: #171b22;
  --ss-surface-2: #1e242d;
  --ss-ink: #e8eaf0;
  --ss-ink-muted: #a5adbd;
  --ss-line: #333b48;
  --ss-accent: #8fb0ff;
  --ss-accent-ink: #0d1017;
  --ss-ok: #79d29b;
  --ss-warn: #e3c266;
  --ss-bad: #ff9c9c;
  --ss-info: #8fc9f0;
  --ss-ok-soft: #12291c;
  --ss-warn-soft: #2b2410;
  --ss-bad-soft: #2e1414;
  --ss-info-soft: #12222e;
  --ss-elev-1: 0 1px 2px rgba(0,0,0,0.6);
  --ss-elev-2: 0 6px 18px rgba(0,0,0,0.7);
  --ss-elev-3: 0 14px 34px rgba(0,0,0,0.8);
}
```

## 3. Components

| Component | Entry point | Classes | Purpose |
|---|---|---|---|
| Density-aware table | `ui_components::density_table` | `.ss-table` `.ss-table--compact` `.ss-chart-twin` | Data tables; `compact` is persisted per user and never hides a column. |
| Status pill | `ui_components::status_pill` | `.ss-pill` `.ss-pill--ok` `.ss-pill--warn` `.ss-pill--bad` `.ss-pill--info` | Health/shard/node state; the state name is the text, never a colour alone. |
| Key/value panel | `ui_components::kv_panel` | `.ss-kv` | Settings, aliases, mappings, node facts. |
| Tabs | `ui_components::tabs` | `.ss-tabs` `.ss-tab` `.ss-tab--active` | Index detail sections with `role=tablist`, roving focus and arrow keys. |
| Drawer | `ui_components::drawer` | `.ss-drawer` | Non-modal detail/edit surface; Escape closes and focus returns. |
| Dialog | `ui_components::dialog` | `.ss-dialog` | Destructive confirmation and the reroute preview. |
| Toast | `ui_components::toast_region` | `.ss-toast` `.ss-toast--ok` `.ss-toast--bad` | Action outcome; announced through `aria-live=polite`. |
| Form controls | `ui_components::text_field` | `.ss-field` `.ss-input` `.ss-select` `.ss-check` | Every control has a visible `<label for>`; no placeholder-only label. |
| JSON/code editor | `ui_components::json_editor` | `.ss-code` `.ss-code-status` | Monospace textarea plus a live parse result; invalid JSON blocks submit. |
| Chart primitives | `ui_components::chart_bars` | `.ss-chart` `.ss-chart-twin` | Server-rendered inline SVG with a table twin for every chart. |
| Freshness stamp | `ui_components::freshness` | `.ss-fresh` | Last successful refresh time; goes stale on a failed refresh (`FR-OS-1626`). |
| UX state surfaces | `ui_components::skeleton` | `.ss-skeleton` `.ss-empty` `.ss-error` `.ss-unavailable` | Loading, empty, server error (`error.type`/`reason`) and not-available-in-build. |

## 4. JavaScript budget

Declared ceiling: **256 KiB** over every asset served by `ui_asset`.
No asset is downloaded at runtime and there is no CDN origin in the CSP.
The ceiling covers one `search-ui.js` bundle for all thirteen console pages;
it was raised when the data-management, workbench, Discover, visualise,
dashboard, snapshot, security and settings pages shipped their renderers.

| Asset | Bytes |
|---|---|
| `ui.css` | 14400 |
| `shell.css` | 2429 |
| `console.css` | 256 |
| `shell.js` | 45557 |
| `keyed.js` | 11943 |
| `search-ui.js` | 150815 |
| `search-ui.css` | 5631 |
| `cluster-map.js` | 5647 |
| `console.js` | 3582 |
| **total** | **240260** |

## 5. States

| State | Component | Behaviour |
|---|---|---|
| loading | `skeleton` | fixed-height shimmer, `aria-busy=true`, never a spinner-only view |
| empty | `empty_state` | names what would appear and which endpoint would produce it |
| error | `error_surface` | prints the server's `error.type` and `reason` verbatim |
| unavailable | `unavailable_panel` | a page the capability matrix does not back, or a control the server refuses |
| stale | `freshness` | the previous timestamp stays visible and marked stale after a failed refresh |
