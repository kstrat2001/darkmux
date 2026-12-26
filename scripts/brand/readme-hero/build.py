#!/usr/bin/env python3
"""Draw the README's animated hero: docs/media/hero.svg and hero-mobile.svg.

GitHub shows an SVG through <img>, so it runs no script and loads no file: the
motion is CSS, and the letters it uses are embedded. Needs fonttools and brotli.
"""
import base64, io, re
from pathlib import Path

from fontTools import subset
from fontTools.ttLib import TTFont

ROOT = Path(__file__).resolve().parents[3]
MEDIA = ROOT / "docs/media"
LOOP = 14.0

BG, CARD, LINE = "#0b0e17", "#131826", "#263045"
TEXT, MUTED = "#e8eaf0", "#8f98ad"
TEAL, GREEN, AMBER = "#4fd1c5", "#4ade80", "#ffb86b"

# The built-in `coder-phase` mission: its steps run in this order, on one Mac.
STEPS = [  # name, what it does, start, end (seconds)
    ("Worktree", "clean copy", 2.6, 3.8),
    ("Coder", "writes the fix", 4.3, 6.8),
    ("Reviewer", "checks the fix", 7.3, 9.0),
]
GATE, CLICK, RECORD, END = 9.5, 11.1, 11.5, 13.6


def pct(t):
    return f"{max(0.0, min(100.0, t / LOOP * 100)):.2f}%"


class Sheet:
    """Collects keyframes. An element's plain style is the finished picture."""

    def __init__(self):
        self.css, self.n = [], 0

    def window(self, start, end, prop="opacity", on="1", off="0", fade=0.25):
        """Shows something from `start` to `end`; `end=None` keeps it to the end of the loop."""
        self.n += 1
        name = f"k{self.n}"
        stop = END if end is None else end
        frames = [(0, off), (max(0, start), off), (start + fade, on), (stop, on), (stop + fade, off), (LOOP, off)]
        body = "".join(f"{pct(t)}{{{prop}:{v}}}" for t, v in frames)
        self.css.append(f"@keyframes {name}{{{body}}}.{name}{{animation:{name} {LOOP}s linear infinite}}")
        return name

    def before(self, end):
        """Shows something from the start of the loop until `end`."""
        self.n += 1
        name = f"k{self.n}"
        self.css.append(f"@keyframes {name}{{0%,{pct(end)}{{opacity:1}}{pct(end + .25)},{pct(END)}{{opacity:0}}{pct(END + .25)},100%{{opacity:1}}}}"
                        f".{name}{{animation:{name} {LOOP}s linear infinite}}")
        return name

    def draw(self, start, seconds):
        """Draws a line whose pathLength is 1."""
        self.n += 1
        name = f"k{self.n}"
        self.css.append(
            f"@keyframes {name}{{0%,{pct(start)}{{stroke-dashoffset:1;opacity:1}}{pct(start + seconds)},{pct(END)}"
            f"{{stroke-dashoffset:0;opacity:1}}{pct(END + .25)},100%{{stroke-dashoffset:0;opacity:0}}}}"
            f".{name}{{stroke-dasharray:1;animation:{name} {LOOP}s ease-in-out infinite}}"
        )
        return name

    def raw(self, text):
        self.css.append(text)


def text(x, y, s, size=13, fill=TEXT, weight=500, cls="", anchor="start", hidden=False):
    attrs = f' class="{cls}"' if cls else ""
    if anchor != "start":
        attrs += f' text-anchor="{anchor}"'
    if hidden:
        attrs += ' opacity="0"'
    return f'<text x="{x}" y="{y}" font-size="{size}" font-weight="{weight}" fill="{fill}"{attrs}>{s}</text>'


def card(x, y, w, h, stroke=LINE, cls="", extra=""):
    c = f' class="{cls}"' if cls else ""
    return f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="10" fill="{CARD}" stroke="{stroke}"{c}{extra}/>'


def mark(x, y, size):
    art = (MEDIA / "icon/mark-full.svg").read_text()
    art = re.sub(r"<!--.*?-->", "", art, flags=re.S)
    inner = re.search(r"<svg[^>]*>(.*)</svg>", art, re.S).group(1)
    inner = re.sub(r"\s*\n\s*", " ", inner)
    return f'<svg x="{x}" y="{y}" width="{size}" height="{size}" viewBox="0 0 64 64" fill="none">{inner}</svg>'


def scope(s, cx, cy, r, start, end):
    """The viewer's scope: a green circle at rest, teal rings while a model works."""
    busy = s.window(start, end)
    k = r * 0.68
    ring = (
        f"M{k:.1f} 0C{k:.1f} {k*.62:.1f} {k*.5:.1f} {k*1.08:.1f} 0 {k*.96:.1f}"
        f"S{-k*1.04:.1f} {k*.5:.1f} {-k*.98:.1f} 0S{-k*.56:.1f} {-k:.1f} 0 {-k*1.04:.1f}S{k:.1f} {-k*.58:.1f} {k:.1f} 0Z"
    )
    rings = "".join(
        f'<path d="{ring}" class="spin{i}" fill="none" stroke="{TEAL}" stroke-width="1.6" opacity="{o}"/>'
        for i, o in ((1, 1), (2, .7), (3, .45))
    )
    rest = s.window(start, end, on="0", off="1")
    check = s.window(end, None)
    c = r * .3
    return (
        f'<g transform="translate({cx} {cy})"><circle r="{r}" fill="#040806" stroke="#1d2a24" stroke-width="2"/>'
        f'<circle r="{k:.1f}" fill="none" stroke="{GREEN}" stroke-width="1.6" class="{rest}"/>'
        f'<g class="{busy}" opacity="0">{rings}</g>'
        f'<path d="M{-c:.1f} 0L{-c*.25:.1f} {c*.75:.1f}L{c:.1f} {-c*.7:.1f}" fill="none" stroke="{GREEN}" stroke-width="2.6"'
        f' stroke-linecap="round" stroke-linejoin="round" class="{check}"/></g>'
    )


def states(s, x, y, start, end, size=12, anchor="start"):
    waiting = s.before(start)
    return (
        text(x, y, "waiting", size, MUTED, cls=waiting, anchor=anchor, hidden=True)
        + text(x, y, "working", size, TEAL, cls=s.window(start, end), anchor=anchor, hidden=True)
        + text(x, y, "done", size, GREEN, cls=s.window(end, None), anchor=anchor)
    )


def wire(s, d, start, seconds=.6, color=TEAL, rail=True):
    return (
        (f'<path d="{d}" fill="none" stroke="{LINE}" stroke-width="2"/>' if rail else "")
        +
        f'<path d="{d}" pathLength="1" fill="none" stroke="{color}" stroke-width="2" stroke-linecap="round" class="{s.draw(start, seconds)}"/>'
    )


def mission(s, x, y, w):
    lines = ["Fix the failing", "parser test"]
    out = [card(x, y, w, 92), text(x + 16, y + 25, "MISSION", 11, MUTED, 700)]
    for i, line in enumerate(lines):
        out.append(text(x + 16, y + 50 + i * 21, line, 15, cls=s.window(.3 + i * .6, None, fade=.5)))
    return "".join(out)


def gate(s, x, y, w):
    asks = s.window(GATE, CLICK)
    ok = s.window(CLICK, None)
    lit = s.window(GATE, CLICK, "stroke", AMBER, LINE)
    bw = 104
    return (
        card(x, y, w, 104, GREEN, lit)
        + text(x + 16, y + 25, "SIGN-OFF", 11, MUTED, 700)
        + text(x + 16, y + 49, "Nothing ships yet", 15, MUTED, cls=s.before(GATE), hidden=True)
        + text(x + 16, y + 49, "Waiting for you", 15, AMBER, cls=asks, hidden=True)
        + text(x + 16, y + 49, "You signed off", 15, cls=ok)
        + f'<g class="{asks}" opacity="0"><rect x="{x+16}" y="{y+62}" width="{bw}" height="28" rx="7" fill="{AMBER}"/>'
        + text(x + 16 + bw / 2, y + 81, "Approve", 13, "#1b1206", 700, anchor="middle") + "</g>"
        + f'<g class="{ok}"><rect x="{x+16}" y="{y+62}" width="{bw}" height="28" rx="7" fill="{GREEN}"/>'
        + text(x + 16 + bw / 2, y + 81, "Approved", 13, "#06170c", 700, anchor="middle") + "</g>"
        + f'<g class="tap" opacity="0"><path transform="translate({x+16+bw*.72:.0f} {y+78})" d="M0 0V17L4.4 13.2L7.4 19.6L10.4 18.2L7.5 12H13Z" fill="#fff" stroke="#0b0e17" stroke-width="1.2" stroke-linejoin="round"/></g>'
    )


def record(s, x, y, w):
    show = s.window(RECORD, None)
    rows = [("machine", "MacBook Pro"), ("model", "local, 35B"), ("role", "coder")]
    out = [f'<g class="{show}">', card(x, y, w, 104), text(x + 16, y + 25, "RECORD", 11, MUTED, 700)]
    for i, (k, v) in enumerate(rows):
        out.append(text(x + 16, y + 48 + i * 19, k, 12, MUTED) + text(x + 84, y + 48 + i * 19, v, 12))
    return "".join(out) + "</g>"


def common(s):
    s.raw("text{font-family:'dm',ui-monospace,SFMono-Regular,Menlo,monospace}")
    s.raw("@keyframes spin{to{transform:rotate(360deg)}}.spin1{animation:spin 3s linear infinite}"
          ".spin2{animation:spin 4.4s linear infinite reverse}.spin3{animation:spin 6s linear infinite}")
    s.raw(f"@keyframes tap{{0%,{pct(GATE+.5)}{{opacity:0;transform:translate(46px,34px)}}{pct(GATE+.8)}{{opacity:1;transform:translate(46px,34px)}}"
          f"{pct(CLICK-.3)}{{opacity:1;transform:none}}{pct(CLICK-.12)}{{transform:translateY(2px)}}{pct(CLICK+.1)}{{opacity:1;transform:none}}{pct(CLICK+.4)},100%{{opacity:0}}}}"
          f".tap{{animation:tap {LOOP}s ease-in-out infinite}}")


def desktop():
    s = Sheet()
    common(s)
    W, H = 880, 470
    b = [mark(28, 22, 46), text(82, 54, "darkmux", 27, TEAL, 700),
         text(32, 108, "The AI runtime built for Apple Silicon", 25, weight=700),
         text(32, 136, "Local models do the work on the Macs you own. You approve what ships.", 14, MUTED)]
    mid = 299
    b.append(wire(s, f"M212 {mid}H254", 1.6, .4))
    ys = [178, 262, 346]
    for i, (name, role, start, end) in enumerate(STEPS):
        cy = ys[i] + 37
        bend = f"M338 {mid}C372 {mid} 366 {cy} 400 {cy}"
        back = f"M610 {cy}C640 {cy} 628 232 658 232"
        b += [wire(s, bend, start - .5, .5), wire(s, back, end, .5, GREEN)]
    b += [mission(s, 32, 253, 180), mark(246, mid - 48, 96)]
    for i, (name, role, start, end) in enumerate(STEPS):
        y = ys[i]
        b += [card(400, y, 210, 74, LINE, s.window(start, end, "stroke", TEAL, LINE)), scope(s, 437, y + 37, 26, start, end),
              text(476, y + 25, name, 14, weight=700), text(476, y + 43, role, 12, MUTED), states(s, 476, y + 61, start, end)]
    b += [wire(s, "M753 284V316", RECORD - .3, .3, GREEN, rail=False), gate(s, 658, 180, 190), record(s, 658, 316, 190)]
    b.append(text(32, 448, "Same engine: Mux Bot for everyone, darkmux evals for model and engine builders", 12, MUTED))
    return s, W, H, "".join(b)


def mobile():
    s = Sheet()
    common(s)
    W, H = 400, 690
    b = [mark(18, 18, 44), text(70, 49, "darkmux", 26, TEAL, 700),
         text(22, 98, "The AI runtime built", 25, weight=700), text(22, 129, "for Apple Silicon", 25, weight=700),
         text(22, 158, "Local models work. You approve.", 15, MUTED)]
    mid = 226
    b.append(wire(s, f"M206 {mid}H244", 1.6, .4))
    xs = [22, 144, 266]
    for i, (name, role, start, end) in enumerate(STEPS):
        cx = xs[i] + 56
        b += [wire(s, f"M326 {mid}C390 {mid} 380 304 340 304H{cx + 14}Q{cx} 304 {cx} 326", start - .5, .5),
              wire(s, f"M{cx} 476V492Q{cx} 506 {cx + 14 if cx < 111 else cx - 14} 506H111V526", end, .5, GREEN)]
    b += [mission(s, 22, 180, 184), mark(236, mid - 48, 96)]
    for i, (name, role, start, end) in enumerate(STEPS):
        x = xs[i]
        b += [card(x, 326, 112, 150, LINE, s.window(start, end, "stroke", TEAL, LINE)), scope(s, x + 56, 370, 32, start, end),
              text(x + 56, 424, name, 13, weight=700, anchor="middle"), text(x + 56, 442, role, 11, MUTED, anchor="middle"),
              states(s, x + 56, 462, start, end, 12, "middle")]
    b += [wire(s, "M206 578H214", RECORD - .3, .3, GREEN, rail=False), gate(s, 22, 526, 176), record(s, 206, 526, 172)]
    b += [text(22, 656, "Same engine: Mux Bot for everyone,", 12, MUTED), text(22, 673, "darkmux evals for model and engine builders", 12, MUTED)]
    return s, W, H, "".join(b)


def font(weight, chars):
    f = TTFont(MEDIA / f"fonts/jetbrains-mono-{weight}.woff2")
    if "fvar" in f:
        from fontTools.varLib.instancer import instantiateVariableFont
        f = instantiateVariableFont(f, {"wght": weight})
    options = subset.Options(flavor="woff2", hinting=False, layout_features=[])
    sub = subset.Subsetter(options)
    sub.populate(text=chars)
    sub.subset(f)
    f.flavor = "woff2"
    out = io.BytesIO()
    f.save(out)
    data = base64.b64encode(out.getvalue()).decode()
    return f"@font-face{{font-family:'dm';font-weight:{weight};src:url(data:font/woff2;base64,{data}) format('woff2')}}"


def write(name, made):
    s, w, h, body = made
    used = {}
    for size_weight, words in re.findall(r'font-weight="(\d+)"[^>]*>([^<]*)</text>', body):
        used.setdefault(int(size_weight), set()).update(words)
    fonts = "".join(font(weight, "".join(sorted(chars))) for weight, chars in sorted(used.items()))
    still = "@media (prefers-reduced-motion:reduce){*{animation:none!important}}"
    desc = ("A mission, fix the failing parser test, goes into darkmux. darkmux makes a clean worktree, a coder writes the fix and a "
            "reviewer checks it. The result waits for your sign-off, you approve it, and a record keeps the machine, model and role.")
    svg = (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}" role="img" aria-labelledby="t d">'
           f'<title id="t">darkmux: the AI runtime built for Apple Silicon</title><desc id="d">{desc}</desc>'
           f"<style>{fonts}{''.join(s.css)}{still}</style>"
           f'<rect x=".5" y=".5" width="{w-1}" height="{h-1}" rx="16" fill="{BG}" stroke="{LINE}"/>{body}</svg>\n')
    path = MEDIA / name
    path.write_text(svg)
    print(path.relative_to(ROOT), f"{len(svg) / 1024:.0f} KB")


if __name__ == "__main__":
    write("hero.svg", desktop())
    write("hero-mobile.svg", mobile())
