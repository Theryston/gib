# Gib design system

Use this guide for the CLI, terminal UI, web UI, documentation and brand materials. The [token source](../../assets/brand/tokens.json) records the values. The [web stylesheet](../../assets/brand/tokens.css) exposes the same values as CSS custom properties.

![The same Explore view in light and dark themes, the four brand colors and the terminal mark](specimen.png)

## Brand

Gib helps people find and recover earlier versions of their files. Put the file, its revision and the consequence of the next action first. Use warm neutral surfaces, violet for focus and selection, and color with text for status.

The approved symbol consists of two curved shapes separated by an open diagonal seam. Its terminal version uses the same two shapes on a cell grid. The wordmark is drawn in lowercase. Use `Gib` in prose and `gib` for the executable.

| Asset | Use |
| --- | --- |
| [Light logo](../../assets/brand/gib-light.svg) | Header or title on a pale background |
| [Dark logo](../../assets/brand/gib-dark.svg) | Header or title on a dark background |
| [Light icon](../../assets/brand/gib-mark.svg) and [dark icon](../../assets/brand/gib-mark-dark.svg) | Favicon, avatar, app icon or other compact placement |
| [Single-ink logo](../../assets/brand/gib-mono.svg) | Print and one-color materials |
| [Terminal logo](../../assets/brand/gib-terminal.txt) | Interactive welcome or About screen |

- Use the original SVG paths. Keep the proportions, spacing and diagonal opening. Leave at least one eighth of the symbol's height clear on each side.
- Set the full logo at 96 CSS px or wider for screens and 24 mm or wider for print. Use the icon between 16 and 95 CSS px, or plain `Gib` text if the symbol would be smaller than 16 px.
- On photos or uneven backgrounds, place the logo on a clean light or dark field. Use a solid ink and preserve the open seam in monochrome.
- Give a standalone logo the accessible name `Gib`. If adjacent text already names Gib, treat the symbol as decorative.

## Foundations

### Color

The four identity colors are **Paper** `#FAF7F1`, **Ink** `#221E28`, **Violet** `#5540DA` and **Lilac** `#B2A7FF`. Violet is the accent on light surfaces. Lilac is the accent on dark surfaces.

| Role | Light | Dark | Use |
| --- | --- | --- | --- |
| Canvas | `#FAF7F1` | `#221E28` | Main page or app background |
| Surface | `#FFFDF9` | `#2D2734` | Panel, form or dialog |
| Text | `#221E28` | `#FAF7F1` | Primary text |
| Muted | `#655B6B` | `#BEB1C7` | Paths, times and secondary labels |
| Border | `#8D8192` | `#877B91` | Input or control outline |
| Divider | `#DDD5DF` | `#413849` | Decorative separation |
| Accent / focus | `#5540DA` | `#B2A7FF` | Links, focus rings and primary actions |
| On accent | `#FAF7F1` | `#221E28` | Text and icons in primary actions |
| Selected | `#EFEAFF` | `#3A3157` | Selected row or active timeline entry |

| Status | Light text / fill | Dark text / fill | Use |
| --- | --- | --- | --- |
| Success | `#256644` / `#E9F4EC` | `#9BDEAE` / `#25372D` | `Snapshot saved`, `Restore complete` |
| Warning | `#805007` / `#FFF1DC` | `#FFD18A` / `#40331F` | `3 conflicts`, `Catalog catching up` |
| Danger | `#A32840` / `#FBE9EB` | `#FFABB8` / `#492935` | `Restore failed`, irreversible actions |
| Info | `#315C9F` / `#EAF0FD` | `#ADC9FF` / `#24334C` | `Queued`, `Waiting for network` |

Use the muted role with the label `Deleted` for a historical file. Red applies when an action will delete data or an operation failed. Use a selection marker and a label alongside the selected fill. Put accent text or control text on its measured counterpart. The accent foreground/background pairs measure 6.27:1 in light mode and 7.68:1 in dark mode. The token file also provides hover and pressed fills.

For new combinations, check 4.5:1 for normal text, 3:1 for large text and 3:1 for the visual information needed to identify controls and states. Use the stronger border for control outlines. Use consistent labels, shapes or symbols in addition to color. The ratios describe the tested pairs. Review each component in context. [WCAG 2.2 color and contrast](https://www.w3.org/TR/WCAG22/#distinguishable), [use of color](https://www.w3.org/TR/WCAG22/#use-of-color)

### Typography

| Surface | Font | Use |
| --- | --- | --- |
| Web, docs and print | **Geist**, then system sans | Headings, labels and reading text |
| Commands and technical data | **JetBrains Mono**, then system monospace | Paths, hashes, key hints, CLI examples and comparable columns |
| CLI and terminal UI | The user's configured monospace font | JetBrains Mono is the reference font for Gib screenshots |
| Brand wordmark | Supplied SVG outlines | Import the SVG for official materials |

Serve webfont files with the product when they are available and retain the supplied fallback stack. The SVG paths carry their own lettering. Both recommended fonts have upstream license files for redistribution. [Geist fonts](https://github.com/vercel/geist-font), [JetBrains Mono fonts](https://www.jetbrains.com/lp/mono/)

Use a reading scale of **12** for captions, **14** for metadata and compact labels, **16** for body, **24** for section headings, **32** for page titles and **48 px** for display headings. The CSS tokens express these sizes in rem. Use weights 400 for paragraphs, 500 for actions, 600 for headings and 700 for occasional emphasis. Use 1.5 line height for body, 1.25 for headings and 1.15 for display text. For paths and identifiers, preserve meaningful punctuation. In command examples, turn off coding ligatures where a sequence needs to be read literally.

### Space, shape and motion

- **Space.** Use the 4, 8, 12, 16, 24, 32, 48 and 64 px steps at the default root size. Start at 8 px between related controls, 16 px within a panel and 32 px between sections. Keep reading text within 68 characters and the web workspace within 72 rem.
- **Shape.** Use 6 px radii on compact elements, 8 px on controls and 12 px on panels. Use pill corners for compact status labels. Use the 1 px border token and the 2 px focus ring with a 2 px offset.
- **Icons.** Start with a 24-unit outline drawing grid and a 1.75-unit stroke. Render at 16, 20 or 24 px. Use a consistent family in each view. Pair unfamiliar and meaningful action icons with visible labels or accessible names.
- **Motion.** Use 120 ms for feedback on controls and 180 ms for panel transitions. Keep keyboard focus stable. Under reduced motion, switch directly to the new state. Keep progress available in text, including when animation is reduced. [WCAG guidance on motion](https://www.w3.org/WAI/WCAG22/Techniques/css/C39)

## Interaction

The [Gib glossary](../../GLOSSARY.md) defines snapshot, repository, historical catalog, Live and Explore. Use those names across screens, help, docs and logs.

| Pattern | Design |
| --- | --- |
| Primary action | One visually dominant action per view. Use a verb and object such as `Create snapshot`, `Review restore` or `Restore 2 files`. Use neutral secondary actions and underline inline links. |
| Forms | Keep labels visible. Put optional hints and errors next to the field. Keep entered values when an action can be retried. Use monospace for a destination path or repository identifier. |
| File and revision lists | Show name, dated revision and status first. Keep numeric columns aligned and paths readable. Allow selection across directories and snapshots. Show selected count and the exact revision in the review. |
| Progress and result | Name the phase and report meaningful counts or bytes when available. Use a phase label for work with an unknown total. On completion, report restored, skipped and failed items accurately. For partial failures, surface affected paths and the next available action. |
| Empty and unavailable states | State the condition in plain language and give the relevant action. Examples include `No snapshots yet`, `No matching paths` and `Repository unavailable`. |
| Review and confirmation | Before replacing or deleting files, show the destination, selected revisions and collisions. Provide a way to inspect affected paths and cancel. Keep target and consequences visible beside the final confirmation. |
| Keyboard and focus | Keep logical tab order and visible focus. Label the focused, selected and current rows distinctly. Return focus to the triggering control after a dialog closes, or to the logical next action after a completed operation. |

Use aligned data and restrained styling to support the task. Let paths wrap or reveal the full path on demand. When dates matter, make the exact timestamp and time zone available. Keep status text stable enough to read and report progress at useful intervals. [Explore and restore interaction decision](../adr/0001-complete-snapshots-with-incremental-storage.md#migration-and-interaction)

## Terminal and CLI

```text
 ▄██▀
█▀  ▄█  gib
 ▄██▀
```

The symbol occupies six display cells across three rows and uses `▄`, `█` and `▀`. Use it once in an interactive welcome or About view. Let the terminal supply the background, foreground and font. Use an accent permitted by the user's theme or the default foreground. Keep the logo legible in monochrome.

- Use plain `gib` on one line, in logs and when the terminal is too narrow, lacks the glyphs or renders the blocks wider than one cell. Measure alignment in display cells.
- Honor a non-empty `NO_COLOR` for colored output. In pipes, redirects, noninteractive sessions and structured output, keep output free of logo art and decorative escape sequences.
- In Explore, use a compact header with the repository and selected date. Give the file list the available width. Expand revisions inline or move detail to its own view when narrow. Keep selection and the restore action available as the user navigates.
- Reserve the footer for keys that work in the current view. Use visible markers and labels for focus, selection, deletion and conflicts. Keep short labels readable in an ANSI 16-color palette and without color.
- Update progress by phase or at a readable cadence. Print a stable final summary. On an output stream read by scripts, keep machine-readable events separate from interactive display.

[NO_COLOR convention](https://no-color.org/), [Unicode character width](https://www.unicode.org/reports/tr11/)

## Web and native apps

- Import [tokens.css](../../assets/brand/tokens.css). The default theme follows the system. Set `data-gib-theme="light"` or `data-gib-theme="dark"` on the application root when the user chooses a theme. Match the logo asset to the active surface. Map the equivalent native system preference to the JSON color roles.
- Start with a title and status, followed by task controls and the content. Use a single column on narrow views. At about 60 rem, place the list and related details side by side when both remain readable. Keep the restore selection across views and move its review to a full-width screen if needed.
- Use neutral surfaces and functional borders for inputs. Use the accent for the main action, focus and the active date or selection. Set body text at the reading size and paths in monospace. On touch surfaces use controls at least 44 CSS px high where practical.
- Keep destructive review keyboard-accessible. Use native controls and semantics where available. Check zoom, reduced motion, system high contrast and the tab sequence. Use text for progress and meaningful button or icon labels. Test at a 320 CSS px reflow width except for content that genuinely needs two-dimensional layout. [WCAG minimum target size](https://www.w3.org/TR/WCAG22/#target-size-minimum), [WCAG reflow](https://www.w3.org/TR/WCAG22/#reflow), [system color scheme](https://developer.mozilla.org/en-US/docs/Web/CSS/Reference/At-rules/@media/prefers-color-scheme)
- Associate field errors with their inputs, for example with `aria-describedby`. Announce meaningful progress phases and completion in a `role="status"` region when focus stays on the current control. Keep frequent byte and percentage changes out of that announcement stream. [WCAG status messages](https://www.w3.org/WAI/WCAG22/Understanding/status-messages.html)

Use the literal `60rem` in a CSS media query, or generate the query at build time using `breakpoint.split` from the JSON tokens. CSS custom properties resolve inside declarations. [CSS custom properties](https://developer.mozilla.org/en-US/docs/Web/CSS/Guides/Cascading_variables/Using_custom_properties)

```css
@import url("./tokens.css");

.gib-app {
  background: var(--gib-color-canvas);
  color: var(--gib-color-text);
  font-family: var(--gib-font-family-sans);
  font-size: var(--gib-font-size-body);
  line-height: var(--gib-font-leading-body);
}

.gib-app code {
  font-family: var(--gib-font-family-mono);
  font-variant-ligatures: none;
}

.gib-primary {
  min-block-size: var(--gib-size-control-min);
  padding-inline: var(--gib-space-4);
  border: var(--gib-stroke-border) solid transparent;
  border-radius: var(--gib-radius-control);
  background: var(--gib-color-accent);
  color: var(--gib-color-on-accent);
  font: inherit;
  font-weight: var(--gib-font-weight-medium);
}

.gib-primary:hover { background: var(--gib-color-accent-hover); }
.gib-primary:active { background: var(--gib-color-accent-pressed); }

.gib-app :focus-visible {
  outline: var(--gib-stroke-focus) solid var(--gib-color-focus);
  outline-offset: var(--gib-stroke-focus-offset);
}
```

## Docs, social, presentations and print

| Surface | Recipe |
| --- | --- |
| README and documentation | Start with the title and purpose. Use the appropriate SVG for the background, real screenshots of the feature and short captions. Use the terminal mark in an interactive screenshot when it belongs to the view. |
| Avatar and favicon | Use the standalone icon on a flat neutral background. Keep the symbol inside the safe area of a circle crop and validate it at 16 and 32 px. |
| Release cards and slides | Use a Paper or Ink field, Geist for the title and one content hierarchy. Use one brand accent and a relevant screenshot or file-history example. Set technical strings in JetBrains Mono. |
| Print and stickers | Keep the original path geometry. Send the single-ink SVG for one-color work, or the proper light/dark SVG for full color. Check the diagonal opening and type size in the print proof. |

## Maintaining the system

Use the JSON role names as the canonical token keys. To update tokens, edit [tokens.json](../../assets/brand/tokens.json) and regenerate CSS from the repository root.

```sh
node assets/brand/build-tokens.mjs > assets/brand/tokens.css
```

Before shipping a new Gib surface, verify the mark at its smallest intended size, the light and dark token pairs, the same states in monochrome, one narrow view, keyboard focus, and a full path from selection to review and completion. Add new patterns here when more than one surface needs them.
