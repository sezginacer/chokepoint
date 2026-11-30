#!/usr/bin/env python3
"""Turns results/naive.csv and results/tuned.csv into retry-storm.svg (no dependencies)."""
import csv
import os

HERE = os.path.dirname(os.path.abspath(__file__))
SLOWDOWN = (20, 30)
SERIES = [("naive", "Naive: 3 immediate retries", "#d1495b"), ("tuned", "Tuned: 1 retry, backoff + jitter", "#2e86ab")]
PANELS = [
    ("arrived", "rate", "Requests reaching the dependency (per second)"),
    ("queued", "level", "Requests waiting in the dependency's queue"),
    ("ok", "rate", "Successful responses (per second)"),
]
W, PANEL_H, TOP, LEFT, RIGHT, GAP = 820, 170, 70, 60, 20, 60
MAX_GAP_S = 1.0


def load(name):
    with open(os.path.join(HERE, "results", f"{name}.csv")) as f:
        return [{k: float(v) for k, v in r.items()} for r in csv.DictReader(f)]


def series(rows, key, kind):
    """(t, value) points; rates use a one-second window."""
    if kind == "level":
        return [(r["t"], r[key]) for r in rows]
    out, j = [], 0
    for r in rows:
        while rows[j]["t"] < r["t"] - 1.0:
            j += 1
        dt = r["t"] - rows[j]["t"]
        if dt > 0.5:
            out.append((r["t"], (r[key] - rows[j][key]) / dt))
    return out


def nice_max(v):
    for step in (10, 20, 50, 100, 200, 250, 500, 1000):
        if v <= step * 5:
            return step * ((int(v) // step) + 1), step
    return v, v / 5


def main():
    data = {name: load(name) for name, _, _ in SERIES}
    t_max = max(r["t"] for rows in data.values() for r in rows)
    plot_w = W - LEFT - RIGHT
    height = TOP + len(PANELS) * (PANEL_H + GAP) + 10
    x = lambda t: LEFT + plot_w * t / t_max
    svg = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{height}" viewBox="0 0 {W} {height}" '
           'font-family="-apple-system, Segoe UI, Helvetica, Arial, sans-serif" font-size="12">',
           f'<rect width="{W}" height="{height}" fill="#ffffff"/>',
           f'<text x="{LEFT}" y="24" font-size="16" font-weight="600" fill="#1f2328">'
           'A 10-second slowdown of the dependency, with two retry policies</text>']
    lx = LEFT
    for _, label, color in SERIES:
        svg.append(f'<rect x="{lx}" y="38" width="14" height="4" fill="{color}"/>'
                   f'<text x="{lx + 20}" y="44" fill="#1f2328">{label}</text>')
        lx += 250
    svg.append(f'<rect x="{lx}" y="34" width="14" height="12" fill="#f4d35e" opacity="0.35"/>'
               f'<text x="{lx + 20}" y="44" fill="#1f2328">dependency slowed down</text>')

    for p, (key, kind, title) in enumerate(PANELS):
        y0 = TOP + p * (PANEL_H + GAP) + 20
        lines = {name: series(rows, key, kind) for name, rows in data.items()}
        vmax, step = nice_max(max(v for pts in lines.values() for _, v in pts) or 1)
        y = lambda v: y0 + PANEL_H - PANEL_H * v / vmax
        svg.append(f'<text x="{LEFT}" y="{y0 - 8}" font-weight="600" fill="#1f2328">{title}</text>')
        svg.append(f'<rect x="{x(SLOWDOWN[0]):.1f}" y="{y0}" width="{x(SLOWDOWN[1]) - x(SLOWDOWN[0]):.1f}" '
                   f'height="{PANEL_H}" fill="#f4d35e" opacity="0.35"/>')
        v = 0
        while v <= vmax:
            svg.append(f'<line x1="{LEFT}" x2="{W - RIGHT}" y1="{y(v):.1f}" y2="{y(v):.1f}" stroke="#d0d7de" stroke-width="0.6"/>'
                       f'<text x="{LEFT - 6}" y="{y(v) + 4:.1f}" text-anchor="end" fill="#57606a">{int(v)}</text>')
            v += step
        for t in range(0, int(t_max) + 1, 10):
            svg.append(f'<text x="{x(t):.1f}" y="{y0 + PANEL_H + 16}" text-anchor="middle" fill="#57606a">{t}s</text>')
        for name, _, color in SERIES:
            # A gap between samples (the poller was late) is left blank, not bridged.
            segments, current, last_t = [], [], None
            for t, val in lines[name]:
                if last_t is not None and t - last_t > MAX_GAP_S:
                    segments.append(current)
                    current = []
                current.append((t, val))
                last_t = t
            segments.append(current)
            for seg in segments:
                pts = " ".join(f"{x(t):.1f},{y(val):.1f}" for t, val in seg)
                svg.append(f'<polyline points="{pts}" fill="none" stroke="{color}" stroke-width="2"/>')
    svg.append("</svg>")
    out = os.path.join(HERE, "retry-storm.svg")
    with open(out, "w") as f:
        f.write("\n".join(svg) + "\n")
    print("wrote", out)


if __name__ == "__main__":
    main()
