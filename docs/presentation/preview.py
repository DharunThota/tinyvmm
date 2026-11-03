#!/usr/bin/env python3
"""
Build a rough local preview of the deck: deck.json + slides/*.html -> preview.html

This is an APPROXIMATION for checking text, spacing and overflow while editing.
The live deck page is the source of truth for layout. Known differences:
  - x-connector / x-shape are re-drawn here by a small JS shim, not by the real
    runtime, so arrowheads and routing are close but not identical.
  - Only route="straight" connectors are drawn (all of this deck's are).
  - Fit-to-slide text shrinking is not simulated: if text overflows here, it
    overflows on the real slide too, which is exactly what you want to catch.

Usage:  python3 preview.py  &&  xdg-open preview.html
"""
import json
import pathlib
import re
import sys

HERE = pathlib.Path(__file__).parent
SECTION_RE = re.compile(r"<section\b.*?</section>", re.S)
ASIDE_RE = re.compile(r"<aside>(.*?)</aside>", re.S)


def main() -> int:
    deck = json.loads((HERE / "deck.json").read_text())
    order = deck.get("order", [])
    faces = deck.get("faces", {})

    font_links = "\n".join(
        f'<link rel="stylesheet" href="{f["href"]}">'
        for f in faces.values()
        if "href" in f
    )

    blocks, missing = [], []
    for n, slide_id in enumerate(order, start=1):
        path = HERE / "slides" / f"{slide_id}.html"
        if not path.exists():
            missing.append(slide_id)
            continue

        raw = path.read_text()
        match = SECTION_RE.search(raw)
        if not match:
            print(f"  !! {slide_id}: no <section> found", file=sys.stderr)
            continue
        section = match.group(0)

        note = ASIDE_RE.search(section)
        notes_text = note.group(1).strip() if note else ""
        section = ASIDE_RE.sub("", section)

        notes_html = (
            f"<details><summary>Speaker notes</summary><pre>{notes_text}</pre></details>"
            if notes_text
            else '<p class="nonotes">No speaker notes.</p>'
        )

        blocks.append(
            f'<section class="slide-wrap">'
            f'<h2 class="label">{n}. {slide_id}</h2>'
            f'<div class="frame"><div class="stage">{section}</div></div>'
            f"{notes_html}"
            f"</section>"
        )

    extra = sorted(
        p.stem for p in (HERE / "slides").glob("*.html") if p.stem not in order
    )
    warn = ""
    if missing:
        warn += f'<p class="warn">In deck.json order but no file: {", ".join(missing)}</p>'
    if extra:
        warn += f'<p class="warn">File exists but not in deck.json order (renders last on the real deck): {", ".join(extra)}</p>'

    html = PAGE.format(
        title=deck.get("title", "Deck preview"),
        fonts=font_links,
        warn=warn,
        count=len(blocks),
        slides="\n".join(blocks),
    )
    (HERE / "preview.html").write_text(html)
    print(f"preview.html written — {len(blocks)} slides")
    for m in missing:
        print(f"  missing file: slides/{m}.html", file=sys.stderr)
    for e in extra:
        print(f"  not in order: slides/{e}.html", file=sys.stderr)
    return 0


PAGE = """<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<title>{title} — preview</title>
{fonts}
<style>
  body {{ margin:0; padding:32px 24px 96px; background:#E7E9E6;
          font-family:'IBM Plex Sans',Arial,sans-serif; color:#16202A; }}
  .head {{ max-width:1200px; margin:0 auto 28px; }}
  .head h1 {{ font-size:26px; margin:0 0 6px; }}
  .head p {{ font-size:14px; color:#5A6670; margin:0; }}
  .warn {{ background:#FDEEE6; border-left:4px solid #C2410C; padding:10px 14px;
           font-size:14px; margin:12px 0 0; }}
  .slide-wrap {{ max-width:1200px; margin:0 auto 44px; }}
  .label {{ font-size:13px; font-weight:600; letter-spacing:.12em; text-transform:uppercase;
            color:#6A7179; margin:0 0 8px; }}
  .frame {{ width:100%; overflow:hidden; box-shadow:0 2px 14px rgba(0,0,0,.16);
            background:#fff; }}
  .stage {{ width:1920px; height:1080px; transform-origin:top left; position:relative; }}
  .stage > section {{ width:1920px; height:1080px; box-sizing:border-box; position:relative; }}
  details {{ margin-top:10px; font-size:14px; }}
  summary {{ cursor:pointer; color:#1D6E63; font-weight:600; }}
  details pre {{ white-space:pre-wrap; font-family:'IBM Plex Sans',Arial,sans-serif;
                 background:#fff; border:1px solid #D8DDD9; padding:14px 16px;
                 line-height:1.5; margin:8px 0 0; }}
  .nonotes {{ font-size:13px; color:#8A9199; margin:8px 0 0; }}
</style></head><body>
<div class="head">
  <h1>{title} — local preview</h1>
  <p>{count} slides. Approximate: the live deck page is the source of truth for layout.
     Diagrams are redrawn by a shim, so arrowheads differ slightly. If text overflows
     here it overflows there too.</p>
  {warn}
</div>
{slides}
<script>
// Scale each 1920x1080 stage down to the frame width.
function fit() {{
  document.querySelectorAll('.frame').forEach(function (frame) {{
    var stage = frame.querySelector('.stage');
    var s = frame.clientWidth / 1920;
    stage.style.transform = 'scale(' + s + ')';
    frame.style.height = (1080 * s) + 'px';
  }});
}}

// Stand-ins for the runtime's custom elements.
function shim() {{
  document.querySelectorAll('x-shape').forEach(function (el) {{
    var kind = el.getAttribute('kind') || 'rect';
    el.style.display = 'block';
    if (kind === 'ellipse') el.style.borderRadius = '50%';
    if (kind === 'rounded') el.style.borderRadius = '8px';
    if (kind === 'line') {{
      el.style.height = el.style.height || '2px';
      el.style.background = el.style.background || 'currentColor';
    }}
  }});

  document.querySelectorAll('x-connector[x1]').forEach(function (el) {{
    var host = el.offsetParent || el.parentElement;
    if (!host) return;
    if (getComputedStyle(host).position === 'static') host.style.position = 'relative';

    var x1 = parseFloat(el.getAttribute('x1')), y1 = parseFloat(el.getAttribute('y1'));
    var x2 = parseFloat(el.getAttribute('x2')), y2 = parseFloat(el.getAttribute('y2'));
    var cs = getComputedStyle(el);
    var stroke = cs.color || '#16202A';
    var w = parseFloat(cs.borderTopWidth) || 2;
    var head = el.getAttribute('head') || 'end';

    var W = host.clientWidth || 1664, H = host.clientHeight || 600;
    var uid = 'ah' + Math.random().toString(36).slice(2, 9);
    var svg =
      '<svg style="position:absolute;left:0;top:0;pointer-events:none" width="' + W +
      '" height="' + H + '" viewBox="0 0 ' + W + ' ' + H + '">' +
      '<defs><marker id="' + uid + '" viewBox="0 0 10 10" refX="9" refY="5" ' +
      'markerWidth="6" markerHeight="6" orient="auto">' +
      '<path d="M0 1 L9 5 L0 9 z" fill="' + stroke + '"/></marker></defs>' +
      '<line x1="' + x1 + '" y1="' + y1 + '" x2="' + x2 + '" y2="' + y2 +
      '" stroke="' + stroke + '" stroke-width="' + w + '" stroke-linecap="round"' +
      (head === 'none' ? '' : ' marker-end="url(#' + uid + ')"') + '/></svg>';

    var holder = document.createElement('div');
    holder.innerHTML = svg;
    host.appendChild(holder.firstChild);
    el.remove();
  }});
}}

shim();
fit();
addEventListener('resize', fit);
</script>
</body></html>
"""

if __name__ == "__main__":
    raise SystemExit(main())
