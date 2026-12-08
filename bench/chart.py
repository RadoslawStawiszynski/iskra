#!/usr/bin/env python3
"""Generate a horizontal grouped bar-chart SVG from the Benchmark table in README.

Reads the Markdown table (columns: Workload, Conns, Server, Tool, Req/s),
keeps rows where Tool == "oha" and Conns == "64", groups by Workload, and
writes a deterministic SVG to docs/bench.svg.

Only the Python standard library is used.
"""
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
README = os.path.join(ROOT, "README.md")
OUT = os.path.join(ROOT, "docs", "bench.svg")

# ── layout constants ──────────────────────────────────────────────────────
BAR_H = 24
BAR_GAP = 4
GROUP_GAP = 28
GROUP_LABEL_H = 22
TITLE_H = 42
LABEL_W = 150  # px reserved for server-name labels (right-aligned)
CHART_W = 480  # px max bar width
VALUE_SPACE = 90  # px after bar for the numeric label
BOTTOM_PAD = 16

COLORS = ["#3b82f6", "#ef4444", "#22c55e", "#f59e0b", "#8b5cf6"]


def _esc(s: str) -> str:
    """Escape XML special characters."""
    return (
        s.replace("&", "&amp;")
        .replace("<", "&lt;")
        .replace(">", "&gt;")
        .replace('"', "&quot;")
    )


def _parse_table(text: str) -> list:
    """Return data rows (list of cell lists) from the first Markdown table
    whose header starts with '| Workload |'."""
    rows = []
    in_table = False
    for line in text.splitlines():
        s = line.strip()
        if s.startswith("| Workload |"):
            in_table = True
            continue
        if not in_table:
            continue
        if s.startswith("|---"):
            continue
        if not s.startswith("|"):
            break
        cells = [c.strip() for c in s.split("|")[1:-1]]
        if len(cells) >= 5:
            rows.append(cells)
    return rows


def _build_groups(rows: list) -> list:
    """Filter to oha/64-conns and group by workload (preserving order).

    Returns [(workload, [(server, rps_float), ...]), ...]
    """
    filtered = []
    for cells in rows:
        workload, conns, server, tool, rps_str = cells[0], cells[1], cells[2], cells[3], cells[4]
        if tool == "oha" and conns == "64":
            rps = float(rps_str.replace(",", ""))
            filtered.append((workload, server, rps))

    groups = []
    index = {}
    for wl, server, rps in filtered:
        if wl not in index:
            index[wl] = len(groups)
            groups.append((wl, []))
        groups[index[wl]][1].append((server, rps))
    return groups


def _render(groups: list) -> str:
    """Render the SVG string."""
    max_rps = max(rps for _, bars in groups for _, rps in bars)
    total_w = LABEL_W + 6 + CHART_W + VALUE_SPACE + 10
    total_h = TITLE_H
    for _, bars in groups:
        total_h += GROUP_LABEL_H + len(bars) * (BAR_H + BAR_GAP) + GROUP_GAP
    total_h += BOTTOM_PAD

    p = []
    p.append(f'<svg xmlns="http://www.w3.org/2000/svg" width="{total_w}" height="{total_h}" viewBox="0 0 {total_w} {total_h}">')
    p.append(f'  <rect width="{total_w}" height="{total_h}" fill="#ffffff"/>')
    p.append(f'  <text x="{total_w // 2}" y="26" text-anchor="middle" font-family="sans-serif" font-size="15" font-weight="bold" fill="#1e293b">Benchmark — req/s (oha, 64 connections)</text>')

    y = TITLE_H
    for wl, bars in groups:
        p.append(f'  <text x="10" y="{y + 15}" font-family="sans-serif" font-size="13" font-weight="bold" fill="#475569">{_esc(wl)}</text>')
        y += GROUP_LABEL_H
        for i, (server, rps) in enumerate(bars):
            bar_w = max(2, round(CHART_W * rps / max_rps))
            color = COLORS[i % len(COLORS)]
            cy = y + BAR_H // 2 + 4  # vertical centre for text baseline
            p.append(f'  <text x="{LABEL_W}" y="{cy}" text-anchor="end" font-family="sans-serif" font-size="12" fill="#334155">{_esc(server)}</text>')
            p.append(f'  <rect x="{LABEL_W + 6}" y="{y}" width="{bar_w}" height="{BAR_H}" fill="{color}" rx="3"/>')
            p.append(f'  <text x="{LABEL_W + 6 + bar_w + 8}" y="{cy}" font-family="sans-serif" font-size="12" fill="#334155">{rps:,.0f}</text>')
            y += BAR_H + BAR_GAP
        y += GROUP_GAP

    p.append("</svg>")
    return "\n".join(p)


def main() -> None:
    with open(README, encoding="utf-8") as f:
        text = f.read()
    rows = _parse_table(text)
    groups = _build_groups(rows)
    if not groups:
        print("ERROR: no oha/64-conns rows found in README table", file=sys.stderr)
        sys.exit(1)
    svg = _render(groups)
    os.makedirs(os.path.dirname(OUT), exist_ok=True)
    with open(OUT, "w", encoding="utf-8") as f:
        f.write(svg + "\n")
    print(f"Wrote {OUT}")


if __name__ == "__main__":
    main()
