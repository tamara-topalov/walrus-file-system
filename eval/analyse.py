#!/usr/bin/env python3
"""
Turns eval/results/*.csv into figures and summary statistics.
python3 eval/analyse.py
"""

import csv
import math
import statistics
from collections import defaultdict
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
RESULTS = REPO / "eval" / "results"
FIGURES = REPO / "eval" / "figures"


BLUE, ORANGE, GREEN, GREY = "#0072B2", "#E69F00", "#009E73", "#666666"
KIB, MIB = 1024, 1024 * 1024

DOC_TEXTWIDTH_PT = 468.0

SINGLE = (round(0.75 * DOC_TEXTWIDTH_PT, 2), 234.0)  # standalone figures
PAIR = (round(0.48 * DOC_TEXTWIDTH_PT, 2), 196.0)  # two side by side

# Absolute point sizes, not scaled by figure size -- a tick label needs the
# same physical size whether it sits in a wide standalone figure or a
# narrow half-width one. This is what actually fixes the readability
# complaint: the previous version authored everything at a fixed pixel
# canvas and let LaTeX shrink it to fit, which shrank the text along with
# the canvas.
F_TITLE, F_AXIS, F_TICK, F_LEGEND = 10, 9, 8, 8
# Left padding has to fit two separate columns without them crossing: the
# rotated y-axis title (its own ~18pt band near the edge) and the
# right-aligned tick-label numbers (up to ~7 digits with commas, ~31pt at
# F_TICK) sitting between that band and the axis line. 64pt clears both
# with room to spare -- an earlier, tighter value (36pt) let the two
# columns overlap, which showed up as the axis title slicing through the
# tick numbers on every figure.
PAD = {"l": 64, "r": 10, "t": 26, "b": 30}


# ── Helvetica metrics, for centring/right-aligning text without a layout
#    engine. Standard Adobe Core-14 AFM widths (per 1000 em), codes 32-126.
#    Only needed for positioning -- doesn't affect what the numbers say.
HELV = {
    32: 278, 33: 278, 34: 355, 35: 556, 36: 556, 37: 889, 38: 667, 39: 191,
    40: 333, 41: 333, 42: 389, 43: 584, 44: 278, 45: 333, 46: 278, 47: 278,
    48: 556, 49: 556, 50: 556, 51: 556, 52: 556, 53: 556, 54: 556, 55: 556,
    56: 556, 57: 556, 58: 278, 59: 278, 60: 584, 61: 584, 62: 584, 63: 556,
    64: 1015, 65: 667, 66: 667, 67: 722, 68: 722, 69: 667, 70: 611, 71: 778,
    72: 722, 73: 278, 74: 500, 75: 667, 76: 556, 77: 833, 78: 722, 79: 778,
    80: 667, 81: 778, 82: 722, 83: 667, 84: 611, 85: 722, 86: 667, 87: 944,
    88: 667, 89: 667, 90: 611, 91: 278, 92: 278, 93: 278, 94: 469, 95: 556,
    96: 333, 97: 556, 98: 556, 99: 500, 100: 556, 101: 556, 102: 278,
    103: 556, 104: 556, 105: 222, 106: 222, 107: 500, 108: 222, 109: 833,
    110: 556, 111: 556, 112: 556, 113: 556, 114: 333, 115: 500, 116: 278,
    117: 556, 118: 500, 119: 722, 120: 500, 121: 500, 122: 500, 123: 334,
    124: 260, 125: 334, 126: 584,
}
HELV_BOLD = {
    32: 278, 33: 333, 34: 474, 35: 556, 36: 556, 37: 889, 38: 722, 39: 238,
    40: 333, 41: 333, 42: 389, 43: 584, 44: 278, 45: 333, 46: 278, 47: 278,
    48: 556, 49: 556, 50: 556, 51: 556, 52: 556, 53: 556, 54: 556, 55: 556,
    56: 556, 57: 556, 58: 333, 59: 333, 60: 584, 61: 584, 62: 584, 63: 611,
    64: 975, 65: 722, 66: 722, 67: 722, 68: 722, 69: 667, 70: 611, 71: 778,
    72: 722, 73: 278, 74: 556, 75: 722, 76: 611, 77: 833, 78: 722, 79: 778,
    80: 667, 81: 778, 82: 722, 83: 667, 84: 611, 85: 722, 86: 667, 87: 944,
    88: 667, 89: 667, 90: 611, 91: 333, 92: 278, 93: 333, 94: 584, 95: 556,
    96: 333, 97: 556, 98: 611, 99: 556, 100: 611, 101: 556, 102: 333,
    103: 611, 104: 611, 105: 278, 106: 278, 107: 556, 108: 278, 109: 889,
    110: 611, 111: 611, 112: 611, 113: 611, 114: 389, 115: 556, 116: 333,
    117: 611, 118: 556, 119: 778, 120: 556, 121: 556, 122: 500, 123: 389,
    124: 280, 125: 389, 126: 584,
}


def _text_width(s, size, bold=False):
    table = HELV_BOLD if bold else HELV
    return sum(table.get(ord(c), 556) for c in str(s)) * size / 1000.0


def _pdf_escape(s):
    return str(s).replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")


def _hex_rgb(h):
    h = h.lstrip("#")
    return tuple(int(h[i : i + 2], 16) / 255 for i in (0, 2, 4))


# ── a minimal vector-PDF writer ─────────────────────────────────────────

class PdfCanvas:
    def __init__(self, w, h):
        self.w, self.h = w, h
        self.ops = []

    def _op(self, s):
        self.ops.append(s)

    def rect(self, x, y, w, h, fill=None, stroke=None, width=1.0):
        if fill:
            r, g, b = _hex_rgb(fill)
            self._op(f"{r:.3f} {g:.3f} {b:.3f} rg")
        if stroke:
            r, g, b = _hex_rgb(stroke)
            self._op(f"{r:.3f} {g:.3f} {b:.3f} RG")
            self._op(f"{width:.2f} w")
        self._op(f"{x:.2f} {y:.2f} {w:.2f} {h:.2f} re")
        self._op("B" if (fill and stroke) else "f" if fill else "S")

    def rect_alpha(self, x, y, w, h, fill, alpha, stroke=None, width=1.0):
        self._op("q")
        self._op(f"/GS{_alpha_id(alpha)} gs")
        self.rect(x, y, w, h, fill=fill, stroke=stroke, width=width)
        self._op("Q")

    def line(self, x1, y1, x2, y2, colour, width=1.0, dash=None):
        r, g, b = _hex_rgb(colour)
        self._op(f"{r:.3f} {g:.3f} {b:.3f} RG")
        self._op(f"{width:.2f} w")
        self._op(f"[{dash[0]} {dash[1]}] 0 d" if dash else "[] 0 d")
        self._op(f"{x1:.2f} {y1:.2f} m {x2:.2f} {y2:.2f} l S")

    def polyline(self, pts, colour, width=1.0, dash=None):
        if not pts:
            return
        r, g, b = _hex_rgb(colour)
        self._op(f"{r:.3f} {g:.3f} {b:.3f} RG")
        self._op(f"{width:.2f} w")
        self._op(f"[{dash[0]} {dash[1]}] 0 d" if dash else "[] 0 d")
        self._op(f"{pts[0][0]:.2f} {pts[0][1]:.2f} m")
        for x, y in pts[1:]:
            self._op(f"{x:.2f} {y:.2f} l")
        self._op("S")

    def circle_alpha(self, cx, cy, r, colour, alpha):
        k = r * 0.5522847498
        rr, g, b = _hex_rgb(colour)
        self._op("q")
        self._op(f"/GS{_alpha_id(alpha)} gs")
        self._op(f"{rr:.3f} {g:.3f} {b:.3f} rg")
        self._op(f"{cx + r:.2f} {cy:.2f} m")
        self._op(f"{cx + r:.2f} {cy + k:.2f} {cx + k:.2f} {cy + r:.2f} {cx:.2f} {cy + r:.2f} c")
        self._op(f"{cx - k:.2f} {cy + r:.2f} {cx - r:.2f} {cy + k:.2f} {cx - r:.2f} {cy:.2f} c")
        self._op(f"{cx - r:.2f} {cy - k:.2f} {cx - k:.2f} {cy - r:.2f} {cx:.2f} {cy - r:.2f} c")
        self._op(f"{cx + k:.2f} {cy - r:.2f} {cx + r:.2f} {cy - k:.2f} {cx + r:.2f} {cy:.2f} c")
        self._op("f")
        self._op("Q")

    def text(self, x, y, s, size, bold=False, align="left", colour="#222222"):
        if not s:
            return
        font = "F2" if bold else "F1"
        w = _text_width(s, size, bold)
        tx = x - w / 2 if align == "center" else x - w if align == "right" else x
        r, g, b = _hex_rgb(colour)
        self._op("BT")
        self._op(f"{r:.3f} {g:.3f} {b:.3f} rg")
        self._op(f"/{font} {size:.2f} Tf")
        self._op(f"1 0 0 1 {tx:.2f} {y:.2f} Tm")
        self._op(f"({_pdf_escape(s)}) Tj")
        self._op("ET")

    def text_vertical(self, x, y_center, s, size, colour="#222222"):
        """Reads bottom-to-top, centred on y_center -- the y-axis title."""
        if not s:
            return
        w = _text_width(s, size, bold=False)
        fy = y_center - w / 2
        r, g, b = _hex_rgb(colour)
        self._op("BT")
        self._op(f"{r:.3f} {g:.3f} {b:.3f} rg")
        self._op(f"/F1 {size:.2f} Tf")
        self._op(f"0 1 -1 0 {x:.2f} {fy:.2f} Tm")
        self._op(f"({_pdf_escape(s)}) Tj")
        self._op("ET")


_ALPHA_IDS = {0.30: "30", 0.62: "62", 0.85: "85"}


def _alpha_id(a):
    return _ALPHA_IDS[a]


def write_pdf(path, canvas):
    """Serialises a PdfCanvas to a single-page PDF. Hand-rolled (see module
    docstring on PdfCanvas), so this is deliberately minimal but spec-exact:
    fixed 20-byte xref lines, standard Type1 base-font refs, no compression
    (files are a few KB of vector ops -- not worth the complexity)."""
    content = "\n".join(canvas.ops).encode("latin-1", errors="replace")
    objects = {
        1: b"<< /Type /Catalog /Pages 2 0 R >>",
        2: b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        3: (
            f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {canvas.w:.2f} {canvas.h:.2f}] "
            f"/Resources << /Font << /F1 5 0 R /F2 6 0 R >> "
            f"/ExtGState << /GS30 7 0 R /GS62 8 0 R /GS85 9 0 R >> >> "
            f"/Contents 4 0 R >>"
        ).encode("latin-1"),
        4: f"<< /Length {len(content)} >>\nstream\n".encode("latin-1") + content + b"\nendstream",
        5: b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        6: b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold >>",
        7: b"<< /Type /ExtGState /ca 0.30 >>",
        8: b"<< /Type /ExtGState /ca 0.62 >>",
        9: b"<< /Type /ExtGState /ca 0.85 >>",
    }

    out = bytearray(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n")
    offsets = {}
    for num in range(1, 10):
        offsets[num] = len(out)
        out += f"{num} 0 obj\n".encode("latin-1")
        out += objects[num]
        out += b"\nendobj\n"
    xref_offset = len(out)
    out += b"xref\n0 10\n0000000000 65535 f \n"
    for num in range(1, 10):
        out += f"{offsets[num]:010d} 00000 n \n".encode("latin-1")
    out += f"trailer\n<< /Size 10 /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF".encode("latin-1")
    path.write_bytes(bytes(out))
    print(f"  wrote {path.relative_to(REPO)}")


# ── the chart layer ──────────────────────────────────────────────────────


class Plot:
    """Line/scatter/bar/box chart -> print-sized vector PDF. Same public
    API regardless of what's plotted, so every fig_* function below reads
    the same way it always did; only the rendering target changed."""

    def __init__(self, title, xlabel, ylabel, size=SINGLE, logx=False):
        self.title, self.xlabel, self.ylabel = title, xlabel, ylabel
        self.w, self.h = size
        self.logx = logx
        self.pad = PAD
        self.items, self.legend = [], []
        self.xmin = self.xmax = self.ymin = self.ymax = None
        self.xticks = self.xtick_labels = None

    def _fx(self, x):
        lo, hi = self.xmin, self.xmax
        if self.logx:
            x, lo, hi = math.log10(max(x, 1e-9)), math.log10(lo), math.log10(hi)
        span = (hi - lo) or 1
        inner = self.w - self.pad["l"] - self.pad["r"]
        return self.pad["l"] + (x - lo) / span * inner

    def _fy(self, y):
        span = (self.ymax - self.ymin) or 1
        inner = self.h - self.pad["t"] - self.pad["b"]
        return self.pad["b"] + (y - self.ymin) / span * inner

    def limits(self, xs, ys):
        xs, ys = [x for x in xs if x is not None], [y for y in ys if y is not None]
        if not xs or not ys:
            return
        self.xmin = min(xs) if self.xmin is None else min(self.xmin, min(xs))
        self.xmax = max(xs) if self.xmax is None else max(self.xmax, max(xs))
        self.ymin = 0
        top = max(ys) * 1.12
        self.ymax = top if self.ymax is None else max(self.ymax, top)
        if self.logx:
            self.xmin, self.xmax = self.xmin / 1.6, self.xmax * 1.6
        elif self.xmax == self.xmin:
            self.xmin, self.xmax = self.xmin - 1, self.xmax + 1
        else:
            # Zero-origin x-axis. Previously this padded a margin on *both*
            # sides of the data range, which for a plot with no manual
            # xmin/xmax override (only fig8) left the data floating with a
            # large, misleading gap between the axis and the first point.
            self.xmin = 0
            self.xmax = self.xmax * 1.08

    def line(self, pts, colour, label=None, dashed=False):
        self.items.append(("line", pts, colour, dashed))
        if label:
            self.legend.append((label, colour))

    def points(self, pts, colour, label=None, r=2.0):
        self.items.append(("points", pts, colour, r))
        if label:
            self.legend.append((label, colour))

    def bars(self, pts, colour, label=None, width_frac=0.34):
        self.items.append(("bars", pts, colour, width_frac))
        if label:
            self.legend.append((label, colour))

    def box(self, x, stats, colour, half_width=0.17):
        self.items.append(("box", x, stats, colour, half_width))

    def set_xticks(self, ticks, labels):
        self.xticks, self.xtick_labels = ticks, labels

    def render(self, path):
        if self.xmin is None:
            return
        c = PdfCanvas(self.w, self.h)
        c.rect(0, 0, self.w, self.h, fill="#ffffff")

        c.text(self.w / 2, self.h - 16, self.title, F_TITLE, bold=True, align="center", colour="#111111")

        for i in range(6):
            v = self.ymin + (self.ymax - self.ymin) * i / 5
            gy = self._fy(v)
            c.line(self.pad["l"], gy, self.w - self.pad["r"], gy, "#e6e6e6", width=0.4)
            c.text(self.pad["l"] - 6, gy - F_TICK * 0.32, fmt_num(v), F_TICK, align="right", colour=GREY)

        ticks, labels = self.xticks, self.xtick_labels
        if ticks is None:
            ticks = [self.xmin + (self.xmax - self.xmin) * i / 4 for i in range(5)]
            labels = [fmt_num(t) for t in ticks]
        for t, lab in zip(ticks, labels):
            x = self._fx(t)
            c.line(x, self.pad["b"], x, self.pad["b"] - 4, GREY, width=0.6)
            c.text(x, self.pad["b"] - 13, lab, F_TICK, align="center", colour=GREY)

        c.line(self.pad["l"], self.pad["b"], self.w - self.pad["r"], self.pad["b"], "#333333", width=0.75)
        c.line(self.pad["l"], self.pad["t"], self.pad["l"], self.h - self.pad["t"], "#333333", width=0.75)
        c.text(self.pad["l"] + (self.w - self.pad["l"] - self.pad["r"]) / 2, 9, self.xlabel, F_AXIS, align="center", colour="#333333")
        c.text_vertical(14, self.h / 2, self.ylabel, F_AXIS, colour="#333333")

        for item in self.items:
            self._draw(c, item)

        if self.legend:
            max_w = max(_text_width(lbl, F_LEGEND) for lbl, _ in self.legend)
            lx = self.w - self.pad["r"] - (max_w + 16)
            ly0 = self.h - self.pad["t"] - 6
            for i, (label, colour) in enumerate(self.legend):
                ly = ly0 - i * 11
                c.rect(lx, ly - 6, 8, 8, fill=colour)
                c.text(lx + 12, ly - 3, label, F_LEGEND, align="left", colour="#333333")

        write_pdf(path, c)

    def _draw(self, c, item):
        kind = item[0]
        if kind == "line":
            _, pts, colour, dashed = item
            mapped = [(self._fx(x), self._fy(y)) for x, y in pts]
            c.polyline(mapped, colour, width=1.4, dash=(6, 4) if dashed else None)
        elif kind == "points":
            _, pts, colour, r = item
            for x, y in pts:
                c.circle_alpha(self._fx(x), self._fy(y), r, colour, 0.62)
        elif kind == "bars":
            _, pts, colour, frac = item
            for x, y in pts:
                half = abs(self._fx(self.xmin + frac) - self._fx(self.xmin)) / 2
                x0, y0, y1 = self._fx(x) - half, self._fy(0), self._fy(y)
                c.rect_alpha(x0, min(y0, y1), half * 2, abs(y1 - y0), colour, 0.85)
        else:  # box-and-whisker
            _, x, st, colour, hw = item
            half = abs(self._fx(self.xmin + hw) - self._fx(self.xmin)) / 2
            cx = self._fx(x)
            q1, med, q3, lo, hi = st["q1"], st["median"], st["q3"], st["min"], st["max"]
            c.line(cx, self._fy(lo), cx, self._fy(hi), colour, width=1.0)
            y_lo, y_hi = self._fy(q1), self._fy(q3)
            c.rect_alpha(cx - half, min(y_lo, y_hi), half * 2, max(1, abs(y_hi - y_lo)), colour, 0.30, stroke=colour, width=1.2)
            c.line(cx - half, self._fy(med), cx + half, self._fy(med), colour, width=2.0)


def fmt_num(v):
    if v >= 1000:
        return f"{v:,.0f}"
    if v >= 10:
        return f"{v:.0f}"
    return f"{v:.1f}"


def fmt_size(b):
    b = int(b)
    if b >= MIB:
        return f"{b // MIB} MiB"
    if b >= KIB:
        return f"{b // KIB} KiB"
    return f"{b} B"


# ── stats (unchanged: no figure-quality fix touches these numbers) ───────


def describe(values):
    vals = sorted(v for v in values if v is not None)
    if not vals:
        return None
    n = len(vals)
    if n >= 4:
        q1, _, q3 = statistics.quantiles(vals, n=4)
    else:
        q1 = q3 = statistics.median(vals)
    return {
        "n": n,
        "min": vals[0],
        "q1": q1,
        "median": statistics.median(vals),
        "mean": statistics.fmean(vals),
        "q3": q3,
        "p95": vals[min(n - 1, int(round(0.95 * (n - 1))))],
        "max": vals[-1],
        "stdev": statistics.stdev(vals) if n > 1 else 0.0,
    }


def load(name):
    path = RESULTS / f"{name}.csv"
    if not path.exists():
        return []
    with path.open() as fh:
        rows = list(csv.DictReader(fh))
    for r in rows:
        r["duration_ms"] = int(r["duration_ms"])
        r["bytes"] = int(r["bytes"])
        r["ok"] = r["success"] == "true"
    return rows


def dump_csv(path, header, rows):
    with path.open("w", newline="") as fh:
        w = csv.writer(fh)
        w.writerow(header)
        w.writerows(rows)


# ── figures ───────────────────────────────────────────────────────────────



def fig_latency(report):
    rows = [r for r in load("latency") if r["ok"]]
    if not rows:
        return
    groups = {
        "content_store": [r["duration_ms"] for r in rows if r["operation"] == "content_store"],
        "notebook_publish": [
            r["duration_ms"] for r in rows if r["operation"] == "notebook_publish"
        ],
    }
    groups = {k: v for k, v in groups.items() if v}
    if not groups:
        return

    p = Plot(
        "Store latency distribution (256 KiB files)",
        "operation",
        "duration (ms)",
        size=SINGLE,
    )
    stats = {k: describe(v) for k, v in groups.items()}
    p.limits([0, len(groups) - 1], [s["max"] for s in stats.values()])
    p.xmin, p.xmax = -0.6, len(groups) - 0.4
    for i, (name, st) in enumerate(stats.items()):
        colour = BLUE if name == "content_store" else ORANGE
        p.box(i, st, colour)
        p.points(
            [(i + (j % 5 - 2) * 0.045, v) for j, v in enumerate(groups[name])],
            colour,
            r=1.8,
        )
    p.set_xticks(range(len(groups)), list(groups))
    p.render(FIGURES / "fig1_latency_distribution.pdf")
    dump_csv(
        FIGURES / "fig1_latency_distribution.csv",
        ["operation", "n", "min", "q1", "median", "mean", "q3", "p95", "max", "stdev"],
        [[k] + [round(v[m], 1) for m in list(v)[1:]] for k, v in stats.items()],
    )
    report.append(("E1 store latency (256 KiB)", stats))


def fig_sizes(report):
    rows = [r for r in load("sizes") if r["ok"]]
    if not rows:
        return
    by_size = defaultdict(lambda: defaultdict(list))
    for r in rows:
        if r["operation"] in ("content_store", "notebook_publish"):
            by_size[int(r["file_bytes"])][r["operation"]].append(r["duration_ms"])
    sizes = sorted(by_size)
    if not sizes:
        return

    content = [(s, statistics.median(by_size[s]["content_store"])) for s in sizes if by_size[s]["content_store"]]
    notebook = [(s, statistics.median(by_size[s]["notebook_publish"])) for s in sizes if by_size[s]["notebook_publish"]]

    p = Plot(
        "Store latency vs file size",
        "file size (log scale)",
        "median duration (ms)",
        size=PAIR,
        logx=True,
    )
    p.limits([s for s, _ in content], [v for _, v in content] + [v for _, v in notebook])
    p.line(content, BLUE, "content_store")
    p.points(content, BLUE)
    p.line(notebook, ORANGE, "notebook_publish", dashed=True)
    p.points(notebook, ORANGE)
    p.set_xticks(sizes, [fmt_size(s) for s in sizes])
    p.render(FIGURES / "fig2_latency_vs_size.pdf")

    overhead = []
    for s in sizes:
        c, nb = by_size[s]["content_store"], by_size[s]["notebook_publish"]
        if c and nb:
            overhead.append((s, statistics.median(nb) / statistics.median(c) * 100))
    if overhead:
        q = Plot(
            "Notebook-as-blob overhead vs size",
            "file size (log scale)",
            "notebook publish as % of store",
            size=PAIR,
            logx=True,
        )
        q.limits([s for s, _ in overhead], [v for _, v in overhead])
        q.line(overhead, GREEN, "overhead %")
        q.points(overhead, GREEN)
        q.set_xticks(sizes, [fmt_size(s) for s in sizes])
        q.render(FIGURES / "fig3_overhead_curve.pdf")

    dump_csv(
        FIGURES / "fig2_latency_vs_size.csv",
        ["file_bytes", "content_store_median_ms", "notebook_publish_median_ms", "overhead_pct"],
        [
            [
                s,
                round(statistics.median(by_size[s]["content_store"]), 1) if by_size[s]["content_store"] else "",
                round(statistics.median(by_size[s]["notebook_publish"]), 1) if by_size[s]["notebook_publish"] else "",
                round(dict(overhead).get(s, float("nan")), 1),
            ]
            for s in sizes
        ],
    )
    report.append(
        (
            "E2 latency vs size (median ms)",
            {fmt_size(s): describe(by_size[s]["content_store"]) for s in sizes},
        )
    )


def fig_batching(report):
    rows = [r for r in load("batching") if r["ok"]]
    if not rows:
        return
    per = defaultdict(lambda: defaultdict(list))
    for r in rows:
        per[int(r["batch_width"])][r["operation"]].append(r["duration_ms"])
    widths = sorted(per)
    if not widths:
        return

    per_file = []
    fraction = []
    for w in widths:
        nb = per[w]["notebook_publish"]
        flush = per[w]["batch_flush"]
        if nb:
            per_file.append((w, statistics.median(nb) / w))
        if nb and flush:
            fraction.append((w, statistics.median(nb) / statistics.median(flush) * 100))

    p = Plot(
        "Batching amortises the notebook publish",
        "files per batch",
        "notebook cost per file (ms)",
        size=PAIR,
    )
    p.limits([w for w, _ in per_file], [v for _, v in per_file])
    p.xmin, p.xmax = 0, max(widths) + 1
    p.bars(per_file, BLUE, "per-file notebook cost", width_frac=0.55)
    p.set_xticks(widths, [str(w) for w in widths])
    p.render(FIGURES / "fig4_batching.pdf")

    if fraction:
        q = Plot(
            "Notebook share of batch time",
            "files per batch",
            "% of batch wall time",
            size=PAIR,
        )
        q.limits([w for w, _ in fraction], [v for _, v in fraction])
        q.xmin, q.xmax = 0, max(widths) + 1
        q.line(fraction, ORANGE, "notebook share")
        q.points(fraction, ORANGE)
        q.set_xticks(widths, [str(w) for w in widths])
        q.render(FIGURES / "fig5_batch_share.pdf")

    dump_csv(
        FIGURES / "fig4_batching.csv",
        ["batch_width", "notebook_per_file_ms", "notebook_share_pct", "batch_flush_median_ms"],
        [
            [
                w,
                round(dict(per_file).get(w, float("nan")), 1),
                round(dict(fraction).get(w, float("nan")), 1),
                round(statistics.median(per[w]["batch_flush"]), 1) if per[w]["batch_flush"] else "",
            ]
            for w in widths
        ],
    )
    report.append(
        ("E3 batching (notebook ms per file)", {str(w): describe(per[w]["notebook_publish"]) for w in widths})
    )


def fig_reads(report):
    rows = [r for r in load("reads") if r["ok"]]
    if not rows:
        return
    groups = {
        "content_store (write)": [r["duration_ms"] for r in rows if r["operation"] == "content_store"],
        "content_fetch (read)": [r["duration_ms"] for r in rows if r["operation"] == "content_fetch"],
    }
    groups = {k: v for k, v in groups.items() if v}
    if len(groups) < 1:
        return
    stats = {k: describe(v) for k, v in groups.items()}

    p = Plot("Read / write asymmetry (256 KiB)", "operation", "duration (ms)", size=SINGLE)
    p.limits([0, len(groups) - 1], [s["max"] for s in stats.values()])
    p.xmin, p.xmax = -0.6, len(groups) - 0.4
    for i, (name, st) in enumerate(stats.items()):
        colour = BLUE if "write" in name else GREEN
        p.box(i, st, colour)
        p.points([(i + (j % 5 - 2) * 0.045, v) for j, v in enumerate(groups[name])], colour, r=1.8)
    p.set_xticks(range(len(groups)), list(groups))
    p.render(FIGURES / "fig6_read_write.pdf")
    dump_csv(
        FIGURES / "fig6_read_write.csv",
        ["operation", "n", "min", "q1", "median", "mean", "q3", "p95", "max", "stdev"],
        [[k] + [round(v[m], 1) for m in list(v)[1:]] for k, v in stats.items()],
    )
    report.append(("E4 read vs write", stats))


def fig_mutations(report):
    rows = load("mutations")
    if not rows:
        return
    groups = defaultdict(list)
    for r in rows:
        if r["operation"] == "notebook_publish" and r["ok"]:
            groups[r["command"]].append(r["duration_ms"])
    groups = {k: v for k, v in groups.items() if v}
    if not groups:
        return
    stats = {k: describe(v) for k, v in groups.items()}
    report.append(("E5 namespace mutation cost", stats))
    dump_csv(
        FIGURES / "fig7_mutations.csv",
        ["command", "n", "min", "q1", "median", "mean", "q3", "p95", "max", "stdev"],
        [[k] + [round(v[m], 1) for m in list(v)[1:]] for k, v in stats.items()],
    )
    
    p = Plot("Namespace mutation cost", "command", "duration (ms)", size=SINGLE)
    p.limits([0, len(groups) - 1], [s["max"] for s in stats.values()])
    p.xmin, p.xmax = -0.6, len(groups) - 0.4
    for i, (name, st) in enumerate(stats.items()):
        colour = BLUE if name == "mkdir" else ORANGE
        p.box(i, st, colour)
        p.points([(i + (j % 5 - 2) * 0.045, v) for j, v in enumerate(groups[name])], colour, r=1.8)
    p.set_xticks(range(len(groups)), list(groups))
    p.render(FIGURES / "fig7_mutations.pdf")


def fig_notebook_growth():
    """Does publishing the notebook get slower as the namespace grows?"""
    rows = []
    for name in ("latency", "sizes", "batching", "reads", "mutations"):
        rows += [r for r in load(name) if r["ok"] and r["operation"] == "notebook_publish"]
    if len(rows) < 4:
        return
    pts = sorted((r["bytes"], r["duration_ms"]) for r in rows)
    p = Plot(
        "Notebook publish time vs notebook size",
        "notebook blob size (bytes)",
        "duration (ms)",
        size=SINGLE,
    )
    p.limits([x for x, _ in pts], [y for _, y in pts])
    p.points(pts, ORANGE, "notebook_publish")
    p.render(FIGURES / "fig8_notebook_growth.pdf")
    dump_csv(FIGURES / "fig8_notebook_growth.csv", ["notebook_bytes", "duration_ms"], pts)


# ── report ────────────────────────────────────────────────────────────────


def write_report(report):
    lines = ["wfs evaluation summary", "=" * 70, ""]
    for title, stats in report:
        lines.append(title)
        lines.append("-" * len(title))
        lines.append(
            f"{'group':<24}{'n':>4}{'min':>9}{'median':>9}{'mean':>9}{'p95':>9}{'max':>9}{'sd':>9}"
        )
        for name, st in stats.items():
            if not st:
                continue
            lines.append(
                f"{name:<24}{st['n']:>4}{st['min']:>9.0f}{st['median']:>9.0f}"
                f"{st['mean']:>9.0f}{st['p95']:>9.0f}{st['max']:>9.0f}{st['stdev']:>9.0f}"
            )
        lines.append("")

    text = "\n".join(lines)
    (FIGURES / "summary.txt").write_text(text)
    print("\n" + text)

    latex = [
        r"\begin{tabular}{lrrrrrr}",
        r"\toprule",
        r"Operation & $n$ & Min & Median & Mean & P95 & Max \\",
        r"\midrule",
    ]
    for title, stats in report:
        latex.append(rf"\multicolumn{{7}}{{l}}{{\textit{{{title}}}}} \\")
        for name, st in stats.items():
            if st:
                latex.append(
                    f"\\quad {name.replace('_', chr(92) + '_')} & {st['n']} & {st['min']:.0f} & "
                    f"{st['median']:.0f} & {st['mean']:.0f} & {st['p95']:.0f} & {st['max']:.0f} \\\\"
                )
    latex += [r"\bottomrule", r"\end{tabular}"]
    (FIGURES / "summary_table.tex").write_text("\n".join(latex))
    print(f"  wrote {(FIGURES / 'summary_table.tex').relative_to(REPO)}")


def main():
    if not RESULTS.exists() or not any(RESULTS.glob("*.csv")):
        print(f"no results in {RESULTS} - run eval/run_eval.py first")
        return
    FIGURES.mkdir(parents=True, exist_ok=True)
    # Figures are now PDF, not SVG -- clear out the old format so a stale,
    # unreadable .svg can't be mistaken for current output.
    for stale in FIGURES.glob("*.svg"):
        stale.unlink()
    print(f"reading {RESULTS}\n")
    report = []
    fig_latency(report)
    fig_sizes(report)
    fig_batching(report)
    fig_reads(report)
    fig_mutations(report)
    fig_notebook_growth()
    if report:
        write_report(report)
    else:
        print("no usable rows found")


if __name__ == "__main__":
    main()
