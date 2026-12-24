# HTML email CSS subset

Snail deliberately implements a small, deterministic email CSS model. Sanitization happens before
layout, and unsupported declarations are discarded instead of guessed.

## Supported

- `color`, `background-color`, and a single `background-image: url(...)`
- `font-family`, `font-size`, `font-weight`, `font-style`, and the common `font` shorthand
- `text-align`, underline via `text-decoration`, and `line-height`
- `margin`, `margin-top`, `margin-bottom`, horizontal `auto` margins, and all four `padding` sides
- `border`, `border-width`, the four directional borders, and `border-color`
- `width`, `height`, and `max-width` in pixels or percentages
- `display: block | inline | inline-block | table | table-row-group | table-row | table-cell | none`
- `vertical-align: top | middle | bottom | baseline`
- `list-style` / `list-style-type`: `none`, `disc`, and `decimal`
- `visibility: hidden | collapse` as `display: none`, for hidden email preheaders
- `float: left | right` and `clear`, with text wrapping beside the float. `overflow` other than
  `visible` makes a box cover its floats, and so does the usual `:after { clear: both }` rule
- `direction` and `unicode-bidi`
- `@media` with `min-width`, `max-width` and `prefers-color-scheme`. The width is the reading
  pane's, so a newsletter takes its narrow layout in a narrow pane

Legacy email attributes are resolved before CSS: `bgcolor`, `align`, `valign`, `width`, `height`,
`cellpadding`, `cellspacing`, `border`, `colspan`, `rowspan`, `dir`, `<br clear>`,
`<img align hspace vspace>`, and `<font size color face>`.

## Right-to-left text

Lines are ordered with the Unicode bidirectional algorithm, starting from `dir` or `direction`
(also on `<html>` and `<body>`; `dir="auto"` looks at the first letter). Right-to-left tables run
from the right, and list markers hang on the right. Plain-text mail has no direction to declare,
so each of its lines takes the direction of its first letter.

## Dark themes

Mail is drawn on white paper, except when the theme is dark and the sender supplied dark colours:

- `prefers-color-scheme: dark` rules apply, and a background they give `body` colours the page.
- The page itself is dark only if the message declares `color-scheme` with `dark`, in a `<meta>` or
  its stylesheet. Text and links with no colour of their own then use the theme's.
- If any text would be hard to read, usually because the dark rules rely on CSS this renderer does
  not have, the whole message goes back to its light colours on white.

Colours are never inverted or guessed. Printing always uses the light ones.

## Defaults and units follow WebKit

Unstyled text matches Apple Mail rather than Snail's own UI:

- The base size is 16px. `em` resolves against the element's own font size, or the parent's for
  `font-size` itself; `rem` against 16px; `%` font sizes against the parent. The absolute
  keywords (`x-small` … `xxx-large`) and `smaller` / `larger` are supported.
- `<font size>` uses WebKit's legacy scale — 1–7 map to 10, 13, 16, 18, 24, 32 and 48px — and
  accepts relative sizes such as `+1`.
- Headings take WebKit's relative sizes and are bold; `<small>` / `<big>` are `smaller` / `larger`.
- `font-family` keeps the whole stack. CSS generics and system aliases (`sans-serif`, `serif`,
  `monospace`, `-apple-system`, `system-ui`, `BlinkMacSystemFont`) are expanded to concrete
  families, and the first one installed is used; with none installed, Helvetica.
- `line-height: normal` is per font — e.g. 1.15 for Helvetica and Arial, 1.136 for Georgia, 1.215
  for Verdana — as WebKit computes it on macOS, and 1.2 for fonts it does not know.

## Intentionally unsupported

`position`, flexbox, grid, transforms, pseudo-elements and animation are dropped. Width
`@media` rules apply at the reading pane's width. `@font-face` fonts load only with remote content. Selectors support the final tag/id/class compound used by common email templates;
Snail does not implement a general browser CSSOM.

The executable fixture is
[`crates/snail-ui/tests/fixtures/e6-css-subset.css`](../crates/snail-ui/tests/fixtures/e6-css-subset.css).

## Measuring what is missing

`snail render-report` reads the mail stored on this machine and reports how many messages use
something the renderer lacks, and how many of those look different because of it. It changes
nothing and prints only counts.

```
snail render-report                     # 20,000 messages, spread over all your mail
snail render-report --all               # every stored message
snail render-report --width 400         # as in a narrow reading pane
snail render-report --examples 3        # also a few local message ids for each finding
snail render-report --json report.json
snail render-report --eml some/folder   # .eml files instead of the store
```

"Visible" is a judgement made from the CSS, not a comparison of pictures: two blocks in a flex row
count, since they stack here, and a lone one does not. Text is measured with approximate widths,
so the count of messages too slow to lay out is approximate too. Use a release build for that one.
