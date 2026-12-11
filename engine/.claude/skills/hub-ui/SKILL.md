---
name: hub-ui
description: Build, change or review x86Sim's web hub (tools/launcher/web, Rust + Dioxus 0.7 to WebAssembly, Tailwind 4 defaults, strict CSP) so it stays accessible (WCAG 2.2 AA, a clean accessibility tree for people and AI agents), consistent in layout and spacing, and idiomatic Dioxus. Use for any edit to tools/launcher/web (pages, components, style.css, js/), for a UI review or audit of the hub, or when tests/hub-web/a11y.mjs or run.mjs fail.
---

# The hub's UI

The hub is x86Sim's only GUI. People drive it with a mouse, a keyboard or a screen reader, and AI agents drive it
through Chrome's accessibility tree (names, roles, states), the same tree a screen reader reads. A control without a
unique name, a state only shown in colour, or a list that is only `div`s is invisible or ambiguous to both. Treat
every finding as a real bug.

## House rules (the user's, they win over generic advice)

- **No explanatory text on screen.** Titles, labels, terse ` · ` facts, badges, buttons. Explanations go in a short
  `Tip` (hover / focus tooltip). Errors: one line plus an action button. Text only assistive technology reads
  (`aria-label`, `sr-only`, `aria-describedby`) is not an on-screen note and is encouraged.
- **Tailwind defaults only**: zinc neutrals, red / amber / green / blue for states, Tailwind's spacing, radii, type.
  No theme, brand colours or custom fonts. No Node, npm or React.
- **Strict CSP** (the hub handles Apple ID credentials): no inline `<script>`, no `eval` (so no `document::eval`),
  no `style="…"` attribute in HTML. Dioxus style props (`left: "{x}px"`) are applied through the CSSOM and are fine.
- **No hub keyboard shortcuts.** Keys go to the focused device screen and to the browser's own keys (Tab, Enter,
  Space, Esc, arrows inside widgets). The device screen must still never trap focus (see Keyboard).
- **Conventional Dioxus**: component state, signals, context, `onmounted` / `MountedData`. No page-wide `web_sys`
  listeners, observers, timers or DOM patching where Dioxus has a way.

## Accessibility floor (every change)

Semantics first, ARIA only to fill gaps.

- **Names** (4.1.2, 2.4.6, 2.5.3): every control has an accessible name, and no two controls on one page share role
  and name. A per-row action names its row: `aria-label: "More for {name}"`, `"Start {name}"`. Icon-only buttons
  get `aria-label`; when a visible label exists the accessible name starts with it.
- **Structure** (1.3.1): one `h1` per route (the device page too: the device's name), no skipped levels, sections
  as `section` with a heading, lists of things as `ul`/`li` (devices, versions, pools), key/value facts as `dl`.
  Landmarks: `nav` (labelled), `header`, `main`; two `aside`s get distinct `aria-label`s.
- **Title** (2.4.2): `document::Title` per route: `"{page} · x86Sim"`.
- **State** (4.1.2, 1.4.1): toggles `aria-pressed`, switches `role=switch aria-checked`, disclosures
  `aria-expanded` + `aria-controls`, current nav link `aria-current="page"`, busy regions `aria-busy`. A coloured dot
  is never the only carrier of state: text or `sr-only` text beside it.
- **Status** (4.1.3): toasts in the one `role=status` region (errors in a `role=alert` one); progress bars have
  `aria-valuenow` / `aria-valuemin` / `aria-valuemax` or `aria-valuetext` and a name; live logs are `role=log`.
- **Focus** (2.4.3, 2.4.7, 2.4.11): the global `:focus-visible` outline (style.css) is the focus style; never
  `outline-none` without an equal replacement. Dialogs: native `<dialog>` + `showModal()`, `aria-labelledby` its
  title, initial focus inside, focus back to the opener on close (`MountedData::set_focus`). Menus: popover with
  `role=menu` / `menuitem`, the opener `aria-haspopup="menu"` + `aria-expanded`, arrow keys inside, Esc back to the
  opener. Route change: focus the new page's `h1` (`tabindex=-1`).
- **Keyboard** (2.1.1, 2.1.2): everything works with Tab / Shift+Tab / Enter / Space / Esc; arrow keys move inside a
  toolbar, radio group or menu (the ARIA widget patterns, not hub shortcuts). The device screen takes keys only while
  the device runs; Tab / Shift+Tab always leave it, except while the "Send Tab" tool is on (it turns off when the
  screen loses focus; F6 is the browser's way out meanwhile). Press-and-hold controls (hardware buttons) are
  `HoldButton`: Enter / Space hold, an accessibility "click" (no pointer) is a short press.
- **Contrast** (1.4.3, 1.4.11): body text zinc-950 / zinc-50; secondary text no lighter than zinc-600 on white or
  zinc-100 surfaces (zinc-500 fails at 4.39:1 on zinc-100) and zinc-400 on zinc-900 / zinc-950; placeholders
  zinc-500 / zinc-400; focus outline zinc-950 / zinc-50; switch tracks give the thumb 3:1.
- **Targets** (2.5.8): 24 × 24 CSS px minimum (`size-6`), or spaced so 24 px circles don't overlap.
- **Reflow** (1.4.10): nothing scrolls sideways at 320 px; toolbars wrap or become a scroller of their own with
  every item reachable.
- **Hover/focus content** (1.4.13): tooltips show on focus as on hover, Esc hides them, the pointer can move onto
  them; their text is also in the accessible description of what they explain.
- **Motion** (2.3.3): `motion-safe:` on `animate-*` and transitions; nothing spins forever under reduced motion.
- **Forms** (1.3.5, 3.3.1–3.3.3, 3.3.8): a `label` (or `aria-label`) per field, `autocomplete` on account fields,
  `inputmode` / `type` right, errors next to the field via `aria-describedby` + `aria-invalid`, paste allowed.

## Layout and spacing (Operate mode: precision and restraint)

- Spacing comes from Tailwind's 4 px scale and the roles below; don't invent one-offs:
  page `px-4 py-6 sm:px-6`; page header to content `mb-5`; between sections `mb-6`/`gap-6`; section title to card
  `mb-2`; row padding `px-4 py-2.5` (dense lists) or `px-4 py-3` (rows with a detail line); inline control gaps
  `gap-2`; icon-to-label `gap-1.5`/`gap-2`.
- More space above a heading than below it; group by proximity before adding borders or cards; no nested cards.
- Type scale: `text-xl` page title, `text-sm font-medium` section titles and row titles, `text-sm` body,
  `text-xs` secondary facts. `tabular-nums` on changing numbers. Long names `truncate` with `min-w-0` on the flex
  child, and the full name in the accessible name or a `Tip`.
- One primary (filled) button per view; `outline` for secondary, `ghost` for tool icons, `danger` for destructive
  (behind a confirm dialog).
- Every interactive component has hover, focus, active, disabled, loading and error states; lists have an empty
  state (`Empty`) and a loading state; errors use `ErrorLine` with an action.
- Responsive is structural: the sidebar becomes a drawer below `md`, toolbars wrap, side panels stack under the
  screen. Check 320, 390, 768 and 1280 px.

## Dioxus (0.7.10; read `~/.cargo/registry/src/*/dioxus-*-0.7.10` before assuming an API)

- **Routes**: `src/route.rs` (`dioxus-router` on the address's fragment, `#/settings`, `#/phone/<id>`; HubHistory
  keeps the query). Navigate with `go(Route::Settings {})` / `go(Route::phone(&id))`, link with
  `Link { to: Route::…, … }`, read the page with `use_route::<Route>()` (components) or `crate::current()`
  (handlers). A new page: a `Route` variant, its component with a `document::Title`.
- **Title**: `document::Title { "{page} · x86Sim" }` (route.rs's CspDocument sets it without eval).
- **State**: `hub()` (context: the device list, hub state, dialogs) and GlobalSignals for page-wide UI (TOASTS,
  TIP). Derived values with `use_memo`; fetches with `use_resource` (+ `restart()` to poll); event-style async with
  `spawn`. Read live values in render with `()`/`.read()`, in handlers and tasks with `.peek()`.
- **Elements**: `onmounted` → `MountedData` (`set_focus`, `get_client_rect`, `scroll_to`), `onresize`, `e.files()`;
  no `getElementById` for what Dioxus renders. A web_sys call only where Dioxus has nothing (popover show/hide,
  `<dialog>.showModal()`, `document.hidden`, the canvas engine).
- **Attributes**: an optional attribute is an `Option` (`"aria-label": label_opt`); a boolean ARIA attribute is a
  string (`"aria-expanded": "{open}"`); `inert` / `hidden`-style booleans not in Dioxus's list must be
  `cond.then_some(true)` (Dioxus writes `inert="false"`, which is inert).
- **Requests from a dialog or form**: `use_action` (busy while pending, its error shown in the dialog, the dialog
  closed from its result: pages/dialogs.rs `use_request`); a text-entry dialog is `Modal { onsubmit }` with a
  `r#type: "submit"` button, so Enter submits.
- **Building blocks** (`src/ui.rs`): Toolbar + `use_tool_item` (one Tab stop, arrow keys), Page, PageHeader / PageTitle (the h1, focused after a page move), Section
  (`list: true` → `ul`) and Row (`item: true` → `li`), FormRow (`for_id` → a real `label`), Facts + KV (`dl`),
  Modal (named, `alert` for destructive, `onsubmit` makes it a form, focus returns), MenuButton + MenuItem + MenuSep
  (role menu, arrow keys), Tip (its text becomes the control's `aria-describedby`; Esc hides it), Badge,
  DeviceState, Busy (status), Bar (`label`, value), Seg (DioxusLabs radio group), Pick (`id`, `autofocus`), Switch
  (`id`), Range (`valuetext`), Fold (heading + disclosure), Empty (`action`), ErrorLine (`id`, alert), Skeleton,
  SrOnly (`live`), `use_id(prefix)` for ids, `.muted` for secondary text.
- **DioxusLabs primitives** (vendored, `vendor/dioxus-components`): radio group, collapsible, toolbar work under
  the CSP; anything calling `document::eval` or setting a `style:` string doesn't. Their ARIA is the model for ours.
- rsx props that are conditionals need parentheses: `prop: (if … { rsx!{…} } else { rsx!{} })`.

## Verify (every change)

```sh
build/web.sh                                   # page → core/src/share/dist (commit dist)
(cd tools/launcher && cargo build --release)
node tests/hub-web/a11y.mjs [--shots DIR]      # accessibility: tree, names, contrast, targets, reflow, focus, dialogs
node tests/hub-web/run.mjs                     # behaviour
node tests/hub-web/frames.mjs                  # device frames
build/web.sh --check                           # dist is what the source builds
```

Look at the screenshots (`--shots`) at 1280 and 390 px, light and dark, before calling a change done. Automated
checks catch a third of accessibility failures: also Tab through what you changed and read its part of the
accessibility tree (`Accessibility.getFullAXTree`, or the a11y test's output).

References: WCAG 2.2 criteria and method (`~/.claude/skills/wcag-2.2-aa` when installed), Vercel's Web Interface
Guidelines, Tailwind's defaults (`tailwindcss/theme.css`).
