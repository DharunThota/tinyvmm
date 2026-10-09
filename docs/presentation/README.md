# Proposal deck — editable source

The 7-slide project proposal. These files are the deck's source; editing them
here and publishing pushes the change to the live deck.

Live deck: https://claude.ai/artifact/A3SbNQzc9N6b8h9BcBMgfA

```
deck.json          index: title, slide order, section outline, typefaces
slides/<id>.html   one slide per file; the file name IS the slide id
```

## Slide order

| # | File | Answers |
|---|---|---|
| 1 | `cover.html` | — |
| 2 | `problem.html` | What is the problem being solved? |
| 3 | `prior-art.html` | Literature survey |
| 4 | `architecture.html` | Which techniques will be used? |
| 5 | `plan.html` | What work will be done? (SRS milestones) |
| 6 | `evaluation.html` | What will be submitted? |
| 7 | `thanks.html` | — |

## Editing rules

Each file holds **exactly one** `<section id="...">` and nothing outside it. The
`id` must match the file name, and the file name must appear in `deck.json`'s
`order` or the slide renders last.

Slides are a fixed **1920 x 1080** canvas. Every style is inline — no classes,
no `<style>` block, no external CSS. The usable area inside the standard
`padding:128px` is **1664 x 824**; slides with a footer line use
`padding:128px 128px 160px`, which leaves 792px of height.

Only a restricted CSS subset is accepted. Notably **no** `margin`, `z-index`,
`em`/`rem`, or `var()`. Use flex/grid with `gap` for spacing. Minimum font size
is **24px** anywhere, including footers and table cells.

Speaker notes are plain text inside one `<aside>`, which must be the **last
child** of the `<section>`. Anyone who opens the deck can read them.

## Table of content decisions

A few content calls are easy to re-break by accident when editing. Noted here
so a future edit doesn't silently undo them:

- **The plan table has no ID column.** The milestones are still M0, M6L, M1,
  M3, M6 and M7 in that exact order, and the speaker notes say so explicitly —
  the IDs are just not printed on the slide itself. If the row order changes,
  update the notes to match.
- **Slides 5 (plan) and 6 (evaluation) carry no footer line.** Both used to
  pin a sentence to the bottom of the slide; that content now lives only in
  the speaker notes, reworded as something to say aloud rather than read off
  the slide. Padding on both was reverted from `128px 128px 160px` (the
  footer-band padding) to plain `128px` accordingly — don't add a footer back
  without restoring that padding too.

## House style

| Role | Value |
|---|---|
| Ink / dark panels | `#16202A` |
| Page background | `#F7F8F6` |
| Card background | `#FFFFFF` |
| Card border | `#DDE2E0` |
| Muted body text | `#4A5568` |
| Footer text | `#6A7179` |
| Accent — safe / done | `#1D6E63` (on dark: `#5FB3A5`) |
| Accent — unsafe / risk | `#C2410C` (on dark: `#E8A08A`) |
| Wash — safe | `#E6F0EE` |
| Wash — unsafe | `#FDEEE6` |

Type scale: 112 / 68 / 40 / 30 / 26 / 24 px. Headings 68px weight 600.
Body `IBM Plex Sans`; identifiers and transcripts `JetBrains Mono`.
Labels are 24px, weight 600, `letter-spacing:2px`, uppercase.

## Previewing locally

There is no build step in the usual sense: these files are not a standalone web
page. Each slide is a bare `<section>` in a restricted subset that the Slides
runtime renders, and `<x-connector>` / `<x-shape>` are custom elements that
runtime implements. Opening `slides/cover.html` directly in a browser shows
unstyled text with no diagrams.

For editing, build the approximate preview:

```bash
python3 docs/presentation/preview.py   # writes preview.html beside it
xdg-open docs/presentation/preview.html
```

It stitches the slides together in `deck.json` order on a scaled 1920x1080
stage, loads the real fonts, moves each `<aside>` into a collapsible notes
block, and redraws the connectors and shapes with a small JS shim. No
dependencies beyond python3.

It is approximate, and the live deck page is the source of truth for layout.
Arrowheads and connector routing are close but not identical, and the runtime's
fit-to-slide text shrinking is not simulated — which is the useful part: **if
text overflows in the preview, it overflows on the real slide too.**

`preview.html` is generated and gitignored; rerun the script after editing.

## Publishing a change

Ask Claude to publish the files changed, naming them. The deck URL stays the
same. `deck.json` only needs sending when the title, slide order, outline or
typefaces change — not for text edits inside a slide.

Export to PowerPoint or PDF from the deck page's Share menu.

## LaTeX / Beamer version

`latex/proposal.tex` is the same seven slides as a Beamer deck — same content,
same palette, same speaker notes. Verified: every word on every HTML slide also
appears in the compiled PDF.

```bash
cd docs/presentation/latex
latexmk -pdf proposal.tex        # -> proposal.pdf, 7 pages, 16:9
```

Needs `beamer`, `tikz`, `booktabs` and the `plex` fonts, all in TeX Live.
Speaker notes are attached with `\note{}` and hidden by default; uncomment one
of the `\setbeameroption` lines near the top to render them.

Two traps worth knowing before editing it:

- The class is top-aligned (`[t]`). **Do not add a custom `frametitle`
  template** — under `[t]` it silently swallows the first paragraph of every
  frame, which is why the file styles the title with `\setbeamerfont` and
  `\setbeamercolor` instead. Beamer also centres frame content by default, so
  an overfull frame spills off the *top* as well as the bottom and loses text
  with no error.
- The two dense frames carry `[shrink]`, which auto-scales them to fit. After
  editing, check the build log for `Overfull \vbox` — any hit means content is
  being cut off the slide.

Keep this version and the HTML slides in step; they are two renderings of one
deck, not two decks.

## Wording conventions in force

- Impersonal throughout: "what will be built", "the gap", "how it will be
  built". No first person on any slide.
- The readiness barrier is **not** claimed as novel. It was proposed in Brooker
  et al., *Restoring Uniqueness in MicroVM Snapshots* (AWS, 2021) §3.3. The
  claim is building it in the VMM, where the party that creates the clone can
  enforce it, and measuring its cost.
- Trace-guided prefetch is never claimed — that is REAP (ASPLOS'21).
- `plan.html` uses the SRS milestone IDs. It shows M0, M6L, M1, M3, M6, M7;
  M2, M4 and M5 are out of scope and treated as future work.

Background reading, built from the same material:
https://claude.ai/artifact/25zVdLxBcdJZ8mmnzz3zVX
