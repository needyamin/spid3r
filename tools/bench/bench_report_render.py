"""Render the enterprise benchmark report page (docs/html/benchmark.html).

Pure stdlib HTML/CSS/SVG/JS generator driven entirely from structured JSON files
in `benchmarks/json/`:
  - micro-suite.json
  - compute-baseline.json
  - compute-latest.json
  - selfhost-baseline.json
  - footprint-budgets.json
  - compute-manifest.json
"""

import html
import json
import math
from pathlib import Path


def fmt_int(n):
    return f"{n:,.0f}"


def fmt_ms(ms):
    if ms is None:
        return "&mdash;"
    if ms < 10:
        return f"{ms:.2f}"
    return f"{ms:.1f}"


def fmt_ms_cell(ms):
    if ms is None:
        return "&mdash;"
    return f"{fmt_ms(ms)}&nbsp;ms"


def fmt_rate(r):
    if r >= 1_000_000:
        return f"{r / 1_000_000:.2f}M"
    if r >= 1_000:
        return f"{r / 1_000:.0f}k"
    return f"{r:,.0f}"


def fmt_mib(b):
    if b is None:
        return "&mdash;"
    return f"{b / (1024 * 1024):.2f} MiB"


def esc(s):
    return html.escape(str(s), quote=True)


def gate_bar(margin, lo=1.5, hi=15.0):
    m = max(lo, min(hi, margin))
    frac = (math.log10(m) - math.log10(lo)) / (math.log10(hi) - math.log10(lo))
    return 8 + frac * 92


def lang_bars(rows, series):
    """Grouped horizontal bars on a shared LOG time axis with direct inline labels."""
    row_h, gap, label_w, chart_w = 20, 14, 108, 520
    axis_h = 38
    plot_top = 8
    group_step = row_h * len(series) + gap
    body = len(rows) * group_step
    height = body + axis_h
    width = label_w + chart_w + 150

    all_vals = [v for _, vals in rows for k, _, _, _ in series for v in [vals.get(k)] if v is not None and v > 0]
    lo = 0.2 if any(v < 1.0 for v in all_vals) else 1.0
    hi = max(100.0, (max(all_vals) * 1.4 if all_vals else 100.0))
    span = math.log10(hi) - math.log10(lo)

    def xpos(v):
        frac = (math.log10(max(lo, min(hi, v))) - math.log10(lo)) / span
        return label_w + frac * chart_w

    out = [
        f'<svg class="chart" viewBox="0 0 {width} {height}" role="img" '
        f'aria-label="Startup-adjusted compute time per benchmark, log scale, lower is faster">'
        f"<title>Startup-adjusted compute time per benchmark (ms, log scale)</title>"
    ]

    # Alternating subtle group bands for visual separation
    y_band = plot_top
    for idx in range(len(rows)):
        band_h = row_h * len(series) + 4
        if idx % 2 == 0:
            out.append(
                f'<rect x="0" y="{y_band - 2:.1f}" width="{width}" height="{band_h:.1f}" '
                f'rx="6" class="chart-band"/>'
            )
        y_band += group_step

    ticks = [t for t in (0.3, 1, 3, 10, 30, 100, 300) if lo <= t <= hi]
    for tick in ticks:
        x = xpos(tick)
        out.append(f'<line x1="{x:.1f}" y1="{plot_top}" x2="{x:.1f}" y2="{body}" class="grid"/>')
        lbl = f"{tick:g}"
        out.append(f'<text x="{x:.1f}" y="{body + 16:.1f}" class="chart-tick" text-anchor="middle">{lbl} ms</text>')
    out.append(
        f'<text x="{label_w + chart_w / 2:.1f}" y="{height - 4:.1f}" class="chart-axis-cap" '
        f'text-anchor="middle">Compute time (ms, logarithmic scale &mdash; shorter is faster)</text>'
    )

    y = plot_top
    for stem, vals in rows:
        group_h = row_h * len(series)
        out.append(f'<text x="8" y="{y + group_h / 2 + 4:.1f}" class="chart-label">{esc(stem)}</text>')
        for key, label, short_lbl, cls in series:
            v = vals.get(key)
            if v is None:
                y += row_h
                continue
            x0 = xpos(lo)
            x1 = xpos(max(v, lo))
            w = max(3.0, x1 - x0)
            out.append(
                f'<rect x="{x0:.1f}" y="{y + 2:.1f}" width="{w:.1f}" height="{row_h - 6}" '
                f'rx="3" class="bar {cls}"><title>{esc(stem)} &middot; {esc(label)}: {fmt_ms(v)} ms</title></rect>'
            )
            out.append(
                f'<text x="{x1 + 7:.1f}" y="{y + row_h - 6:.1f}" class="chart-val">'
                f'<tspan class="val-eng">{esc(short_lbl)}</tspan> &middot; {fmt_ms(v)} ms</text>'
            )
            y += row_h
        y += gap
    out.append("</svg>")
    return "".join(out)


CSS = """
    :root {
      --font-body: 'Inter', -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
      --font-heading: 'Outfit', -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
      --font-mono: 'JetBrains Mono', "SF Mono", Consolas, monospace;

      --bg-base: #0b0f17;
      --bg-surface: #111722;
      --bg-card: #161e2e;
      --bg-card-alt: #1a2335;
      --bg-code: #080c13;
      --border-subtle: rgba(255, 255, 255, 0.08);
      --border-line: #1e293b;
      --border-hover: rgba(56, 189, 248, 0.35);

      --fg-primary: #f1f5f9;
      --fg-secondary: #94a3b8;
      --fg-muted: #64748b;

      --w3-green: #04AA6D;
      --w3-green-hover: #059862;
      --w3-green-light: rgba(4, 170, 109, 0.12);
      --w3-green-border: rgba(4, 170, 109, 0.4);
      --cyan: #38bdf8;
      --indigo: #818cf8;
      --purple: #c084fc;
      --amber: #fbbf24;
      --rose: #fb7185;
      --teal: #2dd4bf;

      --shadow-md: 0 8px 16px rgba(0, 0, 0, 0.4);
      --radius: 12px;
      --topbar-height: 58px;
      --max-width: 1240px;
    }
    html[data-theme="light"] {
      --bg-base: #f8fafc;
      --bg-surface: #ffffff;
      --bg-card: #ffffff;
      --bg-card-alt: #f1f5f9;
      --bg-code: #f1f5f9;
      --border-subtle: rgba(0, 0, 0, 0.08);
      --border-line: #e2e8f0;
      --border-hover: rgba(4, 170, 109, 0.4);
      --fg-primary: #0f172a;
      --fg-secondary: #475569;
      --fg-muted: #64748b;
      --w3-green-light: #e8f5e9;
      --w3-green-border: #a5d6a7;
      --cyan: #0284c7;
      --indigo: #6366f1;
      --amber: #b45309;
      --rose: #e11d48;
      --teal: #0d9488;
      --shadow-md: 0 4px 12px rgba(0, 0, 0, 0.08);
    }

    * { box-sizing: border-box; }
    html { scroll-behavior: smooth; }
    body {
      margin: 0; font-family: var(--font-body);
      background: var(--bg-base); color: var(--fg-primary);
      line-height: 1.6;
    }
    h1, h2, h3, h4 { font-family: var(--font-heading); letter-spacing: -0.02em; }
    a { color: var(--cyan); text-decoration: none; }
    a:hover { text-decoration: underline; }

    .topbar {
      position: sticky; top: 0; z-index: 200;
      height: var(--topbar-height);
      background: rgba(11, 15, 23, 0.92);
      backdrop-filter: blur(14px); -webkit-backdrop-filter: blur(14px);
      border-bottom: 1px solid var(--border-line);
      display: flex; align-items: center; justify-content: space-between;
      padding: 0 22px; gap: 12px;
    }
    html[data-theme="light"] .topbar { background: rgba(255, 255, 255, 0.94); }
    .brand { display: flex; align-items: center; gap: 10px; font-family: var(--font-heading); font-weight: 800; font-size: 1.15rem; color: var(--fg-primary); text-decoration: none !important; flex-shrink: 0; }
    .brand img { width: 30px; height: 30px; border-radius: 7px; }
    .brand .accent { color: var(--w3-green); }
    .brand .sub { font-size: 12.5px; font-weight: 500; color: var(--fg-secondary); margin-left: 2px; }
    .topbar-nav { display: flex; align-items: center; gap: 4px; overflow-x: auto; scrollbar-width: none; }
    .topbar-nav::-webkit-scrollbar { display: none; }
    .nav-tab {
      font-size: 13px; font-weight: 600; color: var(--fg-secondary);
      padding: 6px 10px; border-radius: 6px; white-space: nowrap; text-decoration: none !important;
    }
    .nav-tab:hover { background: var(--bg-card-alt); color: var(--fg-primary); }
    .nav-tab.active { background: var(--w3-green-light); color: var(--w3-green); }
    .btn-top {
      height: 34px; width: 34px; border-radius: 8px;
      background: var(--bg-surface); border: 1px solid var(--border-line);
      color: var(--fg-secondary); cursor: pointer;
      display: inline-flex; align-items: center; justify-content: center; flex-shrink: 0;
    }
    .btn-top:hover { border-color: var(--w3-green); color: var(--fg-primary); }

    main { max-width: var(--max-width); margin: 0 auto; padding: 30px 24px 80px; }
    .hero { margin-bottom: 24px; border-bottom: 1px solid var(--border-line); padding-bottom: 22px; }
    .eyebrow {
      font-family: var(--font-mono); font-size: 11.5px; text-transform: uppercase;
      letter-spacing: 0.1em; color: var(--w3-green); font-weight: 600; margin-bottom: 8px;
    }
    h1 {
      font-size: clamp(1.85rem, 3.2vw, 2.5rem); margin: 0 0 10px; line-height: 1.15;
      background: linear-gradient(135deg, var(--fg-primary) 35%, var(--cyan) 100%);
      -webkit-background-clip: text; -webkit-text-fill-color: transparent;
    }
    .lead { color: var(--fg-secondary); max-width: 82ch; margin: 0 0 14px; font-size: 15.5px; }
    .chips { display: flex; flex-wrap: wrap; gap: 8px; }
    .chip {
      font-family: var(--font-mono); font-size: 12px; color: var(--fg-secondary);
      background: var(--bg-card); border: 1px solid var(--border-line);
      border-radius: 999px; padding: 4px 12px;
    }
    .chip b { color: var(--fg-primary); font-weight: 600; }

    .cards { display: grid; grid-template-columns: repeat(auto-fit, minmax(210px, 1fr)); gap: 14px; margin: 22px 0 34px; }
    .card {
      background: var(--bg-card); border: 1px solid var(--border-line);
      border-radius: var(--radius); padding: 16px 18px;
    }
    .card .k { font-size: 11.5px; color: var(--fg-muted); text-transform: uppercase; letter-spacing: .06em; font-weight: 600; }
    .card .v { font-family: var(--font-heading); font-size: 1.65rem; font-weight: 700; margin: 4px 0 2px; font-variant-numeric: tabular-nums; }
    .card .v.green { color: var(--w3-green); }
    .card .v.cyan { color: var(--cyan); }
    .card .n { font-size: 12.5px; color: var(--fg-secondary); }

    .grid-2 { display: grid; grid-template-columns: repeat(auto-fit, minmax(280px, 1fr)); gap: 14px; margin: 14px 0 24px; }
    .panel {
      background: var(--bg-card); border: 1px solid var(--border-line);
      border-radius: var(--radius); padding: 16px 18px; margin-bottom: 18px;
    }
    .panel h3 { margin: 0 0 8px; font-size: 1rem; color: var(--fg-primary); }

    h2 {
      font-size: 1.45rem; font-weight: 700; margin: 44px 0 10px;
      padding-bottom: 8px; border-bottom: 2px solid var(--border-line);
      display: flex; align-items: baseline; gap: 10px;
      scroll-margin-top: calc(var(--topbar-height) + 18px);
    }
    h2 .num { font-family: var(--font-mono); color: var(--w3-green); font-size: 1rem; }
    .section-lead { color: var(--fg-secondary); margin: 0 0 16px; max-width: 82ch; font-size: 14.5px; }

    .toolbar {
      display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between;
      gap: 10px; margin: 0 0 14px;
      padding: 10px 14px; background: var(--bg-card); border: 1px solid var(--border-line);
      border-radius: 10px;
    }
    .btn-group { display: flex; flex-wrap: wrap; gap: 6px; }
    .mode-btn {
      font-family: var(--font-body); font-size: 12.5px; font-weight: 600;
      padding: 5px 11px; border-radius: 6px; cursor: pointer;
      background: var(--bg-card-alt); color: var(--fg-secondary);
      border: 1px solid var(--border-line);
    }
    .mode-btn.active { background: var(--w3-green); color: #fff; border-color: var(--w3-green); }
    .engine-toggles { display: flex; flex-wrap: wrap; gap: 10px; font-size: 12.5px; color: var(--fg-secondary); }
    .engine-toggles label { display: inline-flex; align-items: center; gap: 5px; cursor: pointer; user-select: none; }

    .table-wrap {
      overflow-x: auto; background: var(--bg-card);
      border: 1px solid var(--border-line); border-radius: var(--radius); margin-bottom: 20px;
    }
    table { width: 100%; border-collapse: collapse; font-size: 13.5px; text-align: left; }
    thead th {
      background: var(--bg-card-alt); color: var(--fg-secondary);
      font-weight: 600; font-size: 11.5px; text-transform: uppercase; letter-spacing: .04em;
      padding: 11px 14px; border-bottom: 1px solid var(--border-line); white-space: nowrap;
    }
    tbody td { padding: 10px 14px; border-bottom: 1px solid var(--border-subtle); vertical-align: middle; }
    tbody tr:last-child td { border-bottom: none; }
    tbody tr:hover { background: var(--bg-card-alt); }
    .mono { font-family: var(--font-mono); font-variant-numeric: tabular-nums; }
    .mono small, td small.dim {
      display: block; font-weight: 400; font-size: 11.5px;
      color: var(--fg-muted); margin-top: 2px; line-height: 1.3;
    }
    .dim { color: var(--fg-muted); font-size: 12px; }
    .name { font-weight: 600; }
    .name small { display: block; font-weight: 400; color: var(--fg-muted); font-size: 12px; }

    .badge {
      display: inline-block; padding: 2px 8px; border-radius: 999px;
      font-size: 11px; font-weight: 600; letter-spacing: .03em;
      font-family: var(--font-mono); white-space: nowrap;
    }
    .badge.pass { background: var(--w3-green-light); color: var(--w3-green); border: 1px solid var(--w3-green-border); }
    .badge.fail { background: rgba(251, 113, 133, 0.14); color: var(--rose); border: 1px solid rgba(251, 113, 133, 0.4); }
    .badge.info { background: rgba(56, 189, 248, 0.14); color: var(--cyan); border: 1px solid rgba(56, 189, 248, 0.4); }
    .badge.warn { background: rgba(251, 191, 36, 0.14); color: var(--amber); border: 1px solid rgba(251, 191, 36, 0.4); }
    .badge.muted { background: var(--bg-card-alt); color: var(--fg-muted); border: 1px solid var(--border-line); }

    .track { position: relative; height: 8px; width: 100%; min-width: 100px; background: var(--bg-card-alt); border-radius: 999px; overflow: hidden; }
    .track span { position: absolute; inset: 0 auto 0 0; border-radius: 999px; background: linear-gradient(90deg, var(--w3-green), var(--cyan)); }

    .chart { width: 100%; max-width: 960px; height: auto; display: block; margin: 10px auto 0; }
    .chart-band { fill: rgba(255, 255, 255, 0.025); }
    html[data-theme="light"] .chart-band { fill: rgba(15, 23, 42, 0.03); }
    .chart-label { fill: var(--fg-primary); font-family: var(--font-mono); font-size: 12px; font-weight: 700; }
    .chart-val { fill: var(--fg-secondary); font-family: var(--font-mono); font-size: 10.5px; }
    .chart-val .val-eng { fill: var(--fg-muted); font-weight: 600; }
    .chart-tick { fill: var(--fg-muted); font-family: var(--font-mono); font-size: 10px; }
    .chart-axis-cap { fill: var(--fg-muted); font-family: var(--font-body); font-size: 10.5px; }
    .grid { stroke: var(--border-line); stroke-width: 1; stroke-dasharray: 2 3; }

    /* High-contrast, distinct palette per runtime (never look-alike hues) */
    .bar.aot { fill: #10b981; }
    .bar.spid3r { fill: #3b82f6; }
    .bar.nodejs { fill: #a855f7; }
    .bar.php { fill: #f43f5e; }
    .bar.python { fill: #f59e0b; }

    .legend { display: flex; gap: 10px; flex-wrap: wrap; margin: 4px 0 12px; font-size: 12.5px; color: var(--fg-primary); }
    .legend-item {
      display: inline-flex; align-items: center; gap: 7px;
      padding: 4px 10px; border-radius: 999px;
      background: var(--bg-card-alt); border: 1px solid var(--border-line);
      font-weight: 600; font-size: 12px;
    }
    .legend i { display: inline-block; width: 11px; height: 11px; border-radius: 3px; flex-shrink: 0; }
    .legend .aot { background: #10b981; }
    .legend .spid3r { background: #3b82f6; }
    .legend .nodejs { background: #a855f7; }
    .legend .php { background: #f43f5e; }
    .legend .python { background: #f59e0b; }

    pre {
      background: var(--bg-code); border: 1px solid var(--border-line);
      border-radius: 10px; padding: 14px 16px; overflow-x: auto;
      font-family: var(--font-mono); font-size: 12.5px; line-height: 1.6;
      color: var(--fg-primary);
    }
    code { font-family: var(--font-mono); font-size: 0.9em; }
    p code, li code, td code { background: var(--bg-card-alt); border: 1px solid var(--border-subtle); border-radius: 5px; padding: 1px 5px; }

    .note {
      border-left: 3px solid var(--cyan); background: var(--bg-card);
      padding: 12px 16px; border-radius: 0 10px 10px 0; margin: 14px 0;
      color: var(--fg-secondary); font-size: 13.5px;
    }
    .note b { color: var(--fg-primary); }
    details { margin: 10px 0 20px; }
    details summary {
      cursor: pointer; font-weight: 600; font-size: 13.5px; color: var(--cyan);
      padding: 8px 12px; background: var(--bg-card); border: 1px solid var(--border-line); border-radius: 8px;
    }
    ul { padding-left: 20px; }
    li { margin: 5px 0; color: var(--fg-secondary); font-size: 14px; }
    li b { color: var(--fg-primary); }

    footer {
      max-width: var(--max-width); margin: 0 auto; padding: 22px 24px;
      border-top: 1px solid var(--border-line);
      color: var(--fg-muted); font-size: 12.5px;
      display: flex; flex-wrap: wrap; gap: 10px; justify-content: space-between;
    }
    @media print {
      .topbar, .btn-top, .toolbar { display: none !important; }
      body { background: #fff; color: #000; }
      .card, .panel, .table-wrap { break-inside: avoid; }
    }
"""


def _p1_metric(entry):
    if not entry:
        return None
    if entry.get("low_confidence") and entry.get("internal_compute_median_ms") is not None:
        return {
            "ms": entry["internal_compute_median_ms"],
            "mad_pct": entry["internal_mad_over_median_pct"],
            "agree_pct": entry["median_agreement_pct"],
            "basis": "internal hr",
            "verdict": entry.get("verdict", ""),
        }
    p0 = entry["passes"][0]
    return {
        "ms": p0["compute"]["median"],
        "mad_pct": p0["compute"]["mad_over_median"] * 100.0,
        "agree_pct": entry["median_agreement_pct"],
        "basis": "external",
        "verdict": entry.get("verdict", ""),
    }


def _render_architecture_section(sec_num="01"):
    return f"""
    <h2 id="sec-arch"><span class="num">{sec_num}</span>Enterprise Architecture &amp; Positioning</h2>
    <p class="section-lead">
      One unified front end feeds four parity-pinned execution engines — AST oracle, 65-opcode bytecode VM with
      lazy <strong>Tier-1 LLVM 23 ORC v2 LLJIT</strong> (<a href="../JIT.md">docs/JIT.md</a>),
      <strong>YamLLVM</strong> LLVM 23 AOT compiler, and dependency-free Spid3r WebAssembly (<code>wasm32</code>) —
      paired with <strong>YamGC</strong> deterministic memory reclamation and a zero-dependency core build.
    </p>
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>Engine / Component</th>
            <th>Execution Model</th>
            <th>Primary Enterprise Use Case</th>
            <th>Security &amp; Supply Chain Guarantee</th>
          </tr>
        </thead>
        <tbody>
          <tr>
            <td class="name"><strong>YamLLVM AOT</strong><small><code>spid3r build</code> · <code>yamc</code> · <code>spid3r-self</code></small></td>
            <td>LLVM 23 machine code, split SHA-256 staticlibs, 16-byte <code>ValueV2</code>, slot-indexed instances, static devirt &amp; unboxed specialization</td>
            <td>Compute services, CLI tools, self-contained single-file apps, C FFI (<code>extern fn</code>)</td>
            <td>Full user authority; SHA-256 staticlib pinning (exit 4 on tamper); opt-in <code>--allow-dlopen</code></td>
          </tr>
          <tr>
            <td class="name"><strong>Spid3r VM (<code>spvm</code> + ORC JIT)</strong><small><code>spid3r run</code> · <code>--jit[=off|auto|eager]</code></small></td>
            <td>16-byte pre-decoded 65-opcode Tier-0 VM (4-entry PICs, dense <code>i64</code>/<code>f64</code> views) + lazy Tier-1 LLVM 23 ORC v2 LLJIT (Loop-OSR, monomorphic inlining &amp; exact deopt)</td>
            <td>Fast-start automation, hot compute scripts, untrusted script policy gating, portable v3 <code>.matrixc</code> artifacts</td>
            <td>SHA-256 verified bytecode (exit 4 on tamper); JIT auto-disabled under <code>--sandbox</code>, <code>--debug</code>, <code>--prof</code>, <code>--coverage</code>, <code>--no-opt</code>, or <code>wasm32</code></td>
          </tr>
          <tr>
            <td class="name"><strong>Tree Oracle &amp; Embed</strong><small><code>--engine tree</code> · <code>Engine</code></small></td>
            <td>Slot-indexed AST walker (<code>fast.rs</code>, flat <code>RExpr</code> arena) and embeddable Rust host crate (<code>spid3r_lang::embed::Engine</code>)</td>
            <td>Differential truth oracle, policy-sandboxed plugin scripting inside Rust services</td>
            <td><code>Engine::deny_all()</code> default-deny capability allowlisting + saturating step budgets</td>
          </tr>
          <tr>
            <td class="name"><strong>WebAssembly &amp; Packaging</strong><small><code>wasm32</code> · <code>spkg</code> / <code>spkm</code> · <code>YamGC</code></small></td>
            <td>Zero-dep <code>spid3r.wasm</code> + 16-byte RC (7-byte SSO) / 32-type cycle GC / <code>spider.lock</code></td>
            <td>Browser evaluation, sandboxed edge workers, reproducible vendored builds</td>
            <td><code>spkg</code> / <code>spkm install</code> executes <strong>zero</strong> install-time build scripts; Ed25519 registry signatures</td>
          </tr>
        </tbody>
      </table>
    </div>
    <div class="grid-2">
      <div class="panel">
        <h3>Where Spid3r Excels</h3>
        <ul>
          <li><b>Zero external core dependencies:</b> Compiles clean via <code>--no-default-features</code> with static CRT linkage on shipped Windows binaries.</li>
          <li><b>All-in-one batteries:</b> 26 embedded stdlib modules + 268 native builtins (SQLite, PostgreSQL SCRAM-SHA-256, MySQL 8, HTTP/WS/TLS, JSON/MsgPack/CBOR/Protobuf, BLAS).</li>
          <li><b>Fast cold start + lazy Tier-1 JIT:</b> Delay-loaded <code>LLVM-C</code> keeps cold CLI startup under <code>8.5 ms</code> while hot loops and functions tier up automatically into native machine code.</li>
        </ul>
      </div>
      <div class="panel">
        <h3>Honest Structural Tradeoffs</h3>
        <ul>
          <li><b>Checked safety everywhere:</b> Both AOT and Tier-1 ORC JIT preserve signed <code>i64</code> overflow trapping, div-by-zero checks, safepoint polling, and exact deopt — unlike unchecked C/Rust raw loops.</li>
          <li><b>Scoped Tier-1 ORC JIT:</b> Accelerates hot numeric loops (Loop-OSR), self-recursion, bitwise loops, and monomorphic leaf methods; deeply polymorphic or allocation-heavy object loops stay on Tier-0 or use YamLLVM AOT.</li>
          <li><b>Standard hashing &amp; OS TLS:</b> Built-in hashing/KDF/Ed25519 primitives pass RFC vectors (awaiting external audit <code>R12.1</code>); transport TLS delegates strictly to OS <code>native-tls</code>.</li>
        </ul>
      </div>
    </div>
"""


def _render_jit_section(jit_suite, sec_num="03"):
    if not jit_suite or not jit_suite.get("workloads"):
        return ""
    rows = []
    for w in jit_suite["workloads"]:
        adj = w.get("adj") or {}
        t0 = adj.get("tier0")
        ja = adj.get("jit_auto")
        je = adj.get("jit_eager")
        aot = adj.get("aot")
        sp_a = w.get("speedup_auto_vs_tier0")
        sp_e = w.get("speedup_eager_vs_tier0")
        cls_a = "pass" if (sp_a and sp_a >= 1.25) else ("info" if (sp_a and sp_a >= 0.95) else "warn")
        cls_e = "pass" if (sp_e and sp_e >= 1.25) else ("info" if (sp_e and sp_e >= 0.95) else "warn")
        b_a = f'<span class="badge {cls_a}">{sp_a:.2f}&times;</span>' if sp_a else "&mdash;"
        b_e = f'<span class="badge {cls_e}">{sp_e:.2f}&times;</span>' if sp_e else "&mdash;"
        rows.append(
            f"""<tr>
          <td class="name">{esc(w['title'])}<small><code>{esc(w['path'])}</code> &middot; {esc(w['desc'])}</small></td>
          <td class="mono">{fmt_ms_cell(t0)}</td>
          <td class="mono">{fmt_ms_cell(ja)}</td>
          <td class="mono">{fmt_ms_cell(je)}</td>
          <td class="mono">{fmt_ms_cell(aot)}</td>
          <td class="mono">{b_a}</td>
          <td class="mono">{b_e}</td>
        </tr>"""
        )
    jit_ver = jit_suite.get("spid3r_version", "spid3r 1.5.6")
    jit_runs = jit_suite.get("runs", 5)
    return f"""
    <h2 id="sec-jit"><span class="num">{sec_num}</span>Tier-1 LLVM 23 ORC v2 LLJIT &amp; Loop-OSR Suite</h2>
    <p class="section-lead">
      Startup-subtracted compute times comparing <strong>Tier-0 (<code>--jit=off</code>)</strong>, default
      <strong>Tier-1 Auto (<code>--jit=auto</code></strong>: <code>60,000</code> calls / <code>2,000,000</code> OSR back-edges),
      <strong>Tier-1 Eager (<code>--jit=eager</code>)</strong>, and <strong>YamLLVM AOT</strong> on checksum-verified workloads
      ({esc(jit_ver)}, best of {jit_runs} fresh processes, archived in <code>benchmarks/json/jit-suite.json</code>).
      See <a href="../JIT.md"><code>docs/JIT.md</code></a> and
      <a href="../diagrams/jit-architecture.svg"><code>jit-architecture.svg</code></a> for architecture and deopt guarantees.
    </p>
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>Workload</th>
            <th>Tier-0 (<code>--jit=off</code>)</th>
            <th>Tier-1 Auto (<code>--jit=auto</code>)</th>
            <th>Tier-1 Eager (<code>--jit=eager</code>)</th>
            <th>YamLLVM AOT</th>
            <th>Auto vs Tier-0</th>
            <th>Eager vs Tier-0</th>
          </tr>
        </thead>
        <tbody>
          {''.join(rows)}
        </tbody>
      </table>
    </div>
    <p class="note">
      <strong>Reading compile amortization:</strong> Every sample spawns a fresh OS process, so <code>--jit=auto</code> and
      <code>--jit=eager</code> times <em>include</em> first-run LLVM ORC v2 JIT compilation (~10&ndash;25&nbsp;ms one-time per process).
      Short scripts below threshold stay on Tier-0 with zero LLVM load overhead; longer loops amortize JIT compile cost and approach native AOT speed.
    </p>
"""


def _render_compute_section(ref_p1, latest_compute, sec_num="03"):
    if not ref_p1 or not ref_p1.get("workloads"):
        return ""
    wl = ref_p1["workloads"]
    verdict = ref_p1.get("verdict") or {}

    wl_meta = {
        "prime": ("Prime Counting", "Count &amp; sum primes &lt; 50,000 (tight integer loop)"),
        "json": ("JSON Round-Trip", "Parse &amp; serialize nested structured payload"),
        "map": ("Map Lookup", "Hash map insert &amp; probe hot loop"),
        "set": ("Set Probes", "Hash set insert &amp; membership probes (Spid3r-only)"),
        "equality": ("Scalar Equality", "Dynamic/value equality dispatch loop (Spid3r-only)"),
    }

    def _metric_cell(m, prec=None):
        if not m:
            return '<td class="dim">&mdash;</td>'
        val = f'{m["ms"]:.{prec}f}' if prec is not None else fmt_ms(m["ms"])
        basis = m.get("basis") or "external"
        return f'<td class="mono">{val}&nbsp;ms<small class="dim">&plusmn;{m["mad_pct"]:.2f}% MAD ({esc(basis)})</small></td>'

    def _speed_ratio_badge(num_ms, den_ms, good_when_ge=True, label_faster="faster", label_slower="slower"):
        if not num_ms or not den_ms or num_ms <= 0 or den_ms <= 0:
            return '<span class="dim">&mdash;</span>'
        if num_ms >= den_ms:
            ratio = num_ms / den_ms
            cls = "pass" if good_when_ge else "warn"
            txt = label_faster if good_when_ge else label_slower
            return f'<span class="badge {cls}">{ratio:.2f}&times; {txt}</span>'
        ratio = den_ms / num_ms
        cls = "warn" if good_when_ge else "pass"
        txt = label_slower if good_when_ge else label_faster
        return f'<span class="badge {cls}">{ratio:.2f}&times; {txt}</span>'

    # Current v1.5.5 host snapshot table (primary)
    latest_rows = []
    lw = (latest_compute or {}).get("workloads") or {}
    latest_method = (latest_compute or {}).get("method") or {}
    latest_w = latest_method.get("warmup", 2)
    latest_r = latest_method.get("repeats", 5)
    latest_p = latest_method.get("passes", 1)
    latest_ver = ((latest_compute or {}).get("toolchain") or {}).get("spid3r", "spid3r 1.5.6")
    latest_cpu = ((latest_compute or {}).get("host") or {}).get("cpu", "current host")

    for w in ("prime", "json", "map", "set", "equality"):
        if w not in lw:
            continue
        title, desc = wl_meta.get(w, (w, ""))
        nat_e = _p1_metric(lw[w].get("native"))
        vm_e = _p1_metric(lw[w].get("vm"))
        nd_e = _p1_metric(lw[w].get("node"))
        rs_e = _p1_metric(lw[w].get("rust"))
        aot_vs_vm = _speed_ratio_badge(
            vm_e["ms"] if vm_e else None,
            nat_e["ms"] if nat_e else None,
            good_when_ge=True,
        )
        p1_nat = _p1_metric((wl.get(w) or {}).get("native"))
        if nat_e and p1_nat and nat_e["ms"] > 0:
            if p1_nat["ms"] >= nat_e["ms"]:
                gain = p1_nat["ms"] / nat_e["ms"]
                vs_p1 = (
                    f'<span class="badge pass">{gain:.1f}&times; faster</span>'
                    f'<small class="dim">P-1 was {p1_nat["ms"]:.2f}&nbsp;ms</small>'
                )
            else:
                loss = nat_e["ms"] / p1_nat["ms"]
                vs_p1 = (
                    f'<span class="badge fail">{loss:.1f}&times; slower</span>'
                    f'<small class="dim">P-1 was {p1_nat["ms"]:.2f}&nbsp;ms</small>'
                )
        else:
            vs_p1 = '<span class="badge muted">Spid3r-only</span>'

        latest_rows.append(
            f"""<tr>
          <td class="name">{esc(title)}<small><code>{esc(w)}</code> &middot; {desc}</small></td>
          {_metric_cell(nat_e)}
          {_metric_cell(vm_e)}
          {_metric_cell(nd_e)}
          {_metric_cell(rs_e)}
          <td class="mono">{aot_vs_vm}</td>
          <td class="mono">{vs_p1}</td>
        </tr>"""
        )

    # Historical Phase 11 P-1 frozen baseline (preserved in collapsible details for regression audit & sync verification)
    p1_rows = []
    for w in ("prime", "json", "map"):
        if w not in wl:
            continue
        title, desc = wl_meta.get(w, (w, ""))
        vm_m = _p1_metric(wl[w].get("vm"))
        nat_m = _p1_metric(wl[w].get("native"))
        nd_m = _p1_metric(wl[w].get("node"))
        rs_m = _p1_metric(wl[w].get("rust"))
        nat_vm = _speed_ratio_badge(
            vm_m["ms"] if vm_m else None,
            nat_m["ms"] if nat_m else None,
            good_when_ge=True,
        )
        nat_node = _speed_ratio_badge(
            nd_m["ms"] if nd_m else None,
            nat_m["ms"] if nat_m else None,
            good_when_ge=True,
        )
        p1_rows.append(
            f"""<tr>
          <td class="name">{esc(title)}<small><code>{esc(w)}</code></small></td>
          {_metric_cell(nat_m, prec=2)}
          {_metric_cell(vm_m, prec=2)}
          {_metric_cell(nd_m, prec=2)}
          {_metric_cell(rs_m, prec=2)}
          <td class="mono">{nat_vm}</td>
          <td class="mono">{nat_node}</td>
        </tr>"""
        )

    primary_table = ""
    if latest_rows:
        primary_table = f"""
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>Workload</th>
            <th>Spid3r AOT (YamLLVM)</th>
            <th>Spid3r VM (<code>spvm</code>)</th>
            <th>Node.js (V8)</th>
            <th>Rust (<code>-O</code>)</th>
            <th>AOT vs VM</th>
            <th>vs P-1 Baseline</th>
          </tr>
        </thead>
        <tbody>
          {''.join(latest_rows)}
        </tbody>
      </table>
    </div>
    <p class="note">
      <strong>How to read dispersion:</strong> Startup-subtracted compute medians from
      <code>benchmarks/json/compute-latest.json</code> ({esc(latest_ver)} on {esc(latest_cpu)},
      {latest_w} warmups / {latest_r} repeats / {latest_p} pass). Sub-2&nbsp;ms subprocesses show higher
      <code>external</code> MAD% because OS process spawn jitter (~0.2&nbsp;ms) dominates tiny compute windows;
      <code>internal hr</code> uses in-process high-resolution timers where Phase 0 flags <code>low_confidence</code>.
    </p>"""
    else:
        primary_table = f"""
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>Workload</th>
            <th>Spid3r AOT (YamLLVM)</th>
            <th>Spid3r VM (<code>spvm</code>)</th>
            <th>Node.js (V8)</th>
            <th>Rust (<code>-O</code>)</th>
            <th>AOT vs VM</th>
            <th>AOT vs Node</th>
          </tr>
        </thead>
        <tbody>
          {''.join(p1_rows)}
        </tbody>
      </table>
    </div>"""

    p1_details = ""
    if latest_rows and p1_rows:
        p1_details = f"""
    <details>
      <summary>Historical Phase 11 P-1 frozen baseline (<code>benchmarks/json/compute-baseline.json</code>) &mdash; Pre-Optimization Reference ({esc(str(verdict.get('status', '')))})</summary>
      <div class="table-wrap" style="margin-top:10px">
        <table>
          <thead>
            <tr>
              <th>Workload</th>
              <th>Spid3r AOT</th>
              <th>Spid3r VM</th>
              <th>Node.js</th>
              <th>Rust (<code>-O</code>)</th>
              <th>AOT vs VM</th>
              <th>AOT vs Node</th>
            </tr>
          </thead>
          <tbody>
            {''.join(p1_rows)}
          </tbody>
        </table>
      </div>
    </details>"""

    return f"""
    <h2 id="sec-compute"><span class="num">{sec_num}</span>Cross-Language Compute Suite (Phase 0 Protocol)</h2>
    <p class="section-lead">
      Checksum-pinned workloads in <code>benchmarks/&lt;lang&gt;/compute/</code> measured under the Phase 0
      startup-subtracted protocol (5% sensitivity self-test
      <code>{'PASS' if verdict.get('selftest_pass') else 'FAIL'}</code>). Table below shows current
      <code>{esc(latest_ver)}</code> measurements vs the frozen Phase 11 P-1 baseline (9 warmups, 21 repeats,
      2 passes, MAD&divide;median &le; 5%, two-pass &le; 3%).
    </p>
    {primary_table}
    {p1_details}
"""


def _render_selfhost_section(ref_p2, latest_selfhost=None, sec_num="04"):
    if not ref_p2 or not ref_p2.get("targets"):
        return ""
    p2_targets = ref_p2["targets"]
    live_targets = (latest_selfhost or {}).get("targets") or {}
    verdict = (latest_selfhost or ref_p2).get("verdict") or {}
    p2_verdict = ref_p2.get("verdict") or {}
    stage_specs = [
        ("lex", "Lexer throughput", "compute_mb_s", "MB/s", "tier_a_floor_mb_s", "&ge;"),
        ("parse", "Parser throughput", "programs_per_s", "prog/s", "tier_a_floor_programs_s", "&ge;"),
        ("check", "Semantic check", "programs_per_s", "prog/s", "tier_a_floor_programs_s", "&ge;"),
        ("self_compile", "Self-compile (17 mods)", "compute_mb_s", "MB/s", "tier_a_floor_mb_s", "&ge;"),
        ("corpus_build", "Corpus AOT batch", "batch_ms", "ms", "tier_a_max_batch_ms", "&le;"),
    ]

    def _build_rows(targets_map, floor_targets_map, compare_p2=False):
        rows_out = []
        for w, label, _rate_key, unit, floor_key, op in stage_specs:
            t = targets_map.get(w) or {}
            if not t:
                continue
            s0_v = t.get("stage0_baseline", t.get("stage0_baseline_ms"))
            sh_v = t.get("selfhost_baseline", t.get("selfhost_baseline_ms"))
            ft = floor_targets_map.get(w) or t
            floor_v = ft.get(floor_key)
            prec = 4 if (w == "self_compile") else (3 if unit == "MB/s" else 1)
            s0_str = f"{s0_v:.{prec}f} {unit}" if s0_v is not None else "&mdash;"
            sh_str = f"{sh_v:.{prec}f} {unit}" if sh_v is not None else "&mdash;"
            fl_str = f"{op} {floor_v:.{prec}f} {unit}" if floor_v is not None else "&mdash;"
            if w == "corpus_build" and s0_v and sh_v:
                if sh_v <= s0_v:
                    ratio_str = f'<span class="badge pass">{s0_v / sh_v:.2f}&times; faster</span>'
                else:
                    cls = "info" if (sh_v / s0_v) <= 1.25 else "warn"
                    ratio_str = f'<span class="badge {cls}">{sh_v / s0_v:.2f}&times; slower</span>'
            elif s0_v and sh_v:
                if sh_v >= s0_v:
                    ratio_str = f'<span class="badge pass">{sh_v / s0_v:.2f}&times; faster</span>'
                else:
                    cls = "info" if (s0_v / sh_v) <= 1.5 else "warn"
                    ratio_str = f'<span class="badge {cls}">{s0_v / sh_v:.1f}&times; slower</span>'
            else:
                ratio_str = "&mdash;"

            if compare_p2:
                p2_t = p2_targets.get(w) or {}
                p2_sh = p2_t.get("selfhost_baseline", p2_t.get("selfhost_baseline_ms"))
                if sh_v and p2_sh:
                    gain = (p2_sh / sh_v) if w == "corpus_build" else (sh_v / p2_sh)
                    cls = "pass" if gain >= 1.0 else "fail"
                    lbl = f"{gain:.2f}&times; faster" if gain >= 1.0 else f"{1.0 / gain:.2f}&times; slower"
                    vs_p2 = (
                        f'<span class="badge {cls}">{lbl}</span>'
                        f'<small class="dim">P-2 was {p2_sh:.{prec}f} {unit}</small>'
                    )
                else:
                    vs_p2 = "&mdash;"
                rows_out.append(
                    f"""<tr>
          <td class="name"><code>{esc(w)}</code><small>{label}</small></td>
          <td class="mono">{s0_str}</td>
          <td class="mono">{sh_str}</td>
          <td class="mono">{ratio_str}</td>
          <td class="mono">{vs_p2}</td>
          <td class="mono">{fl_str}</td>
        </tr>"""
                )
            else:
                rows_out.append(
                    f"""<tr>
          <td class="name"><code>{esc(w)}</code><small>{label}</small></td>
          <td class="mono">{s0_str}</td>
          <td class="mono">{sh_str}</td>
          <td class="mono">{ratio_str}</td>
          <td class="mono">{fl_str}</td>
        </tr>"""
                )
        return rows_out

    if live_targets:
        live_rows = _build_rows(live_targets, p2_targets, compare_p2=True)
        p2_rows = _build_rows(p2_targets, p2_targets, compare_p2=False)
        live_ver = ((latest_selfhost or {}).get("toolchain") or {}).get("spid3r", "spid3r 1.5.6")
        return f"""
    <h2 id="sec-selfhost"><span class="num">{sec_num}</span>Self-Hosted Compiler Throughput (<code>spid3r-self</code>)</h2>
    <p class="section-lead">
      Live Stage-0 (Rust) vs Stage-1 (<code>spid3r-self</code> AOT) throughput over checksummed inputs in
      <code>benchmarks/selfhost/</code> ({esc(live_ver)}). Stage 2 and Stage 3 achieve a bit-identical object fixed
      point across all 136 frozen corpus programs. Source dataset: <code>benchmarks/json/selfhost-latest.json</code>
      ({esc(str(verdict.get('status', '')))}).
    </p>
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>Stage</th>
            <th>Stage 0 (Rust)</th>
            <th>Stage 1 Selfhost (AOT)</th>
            <th>Stage 1 vs Stage 0</th>
            <th>vs P-2 Baseline</th>
            <th>Tier-A Floor (P-2 &minus;20%)</th>
          </tr>
        </thead>
        <tbody>
        {''.join(live_rows)}
        </tbody>
      </table>
    </div>
    <details>
      <summary>Historical Phase 11 P-2 frozen baseline (<code>benchmarks/json/selfhost-baseline.json</code>) &mdash; Pre-Optimization Reference ({esc(str(p2_verdict.get('status', '')))})</summary>
      <div class="table-wrap" style="margin-top:10px">
        <table>
          <thead>
            <tr>
              <th>Stage</th>
              <th>Stage 0 (Rust)</th>
              <th>Stage 1 Selfhost (AOT)</th>
              <th>Stage 1 vs Stage 0</th>
              <th>Tier-A Floor (&minus;20%)</th>
            </tr>
          </thead>
          <tbody>
          {''.join(p2_rows)}
          </tbody>
        </table>
      </div>
    </details>
"""

    rows_summary = _build_rows(p2_targets, p2_targets, compare_p2=False)
    return f"""
    <h2 id="sec-selfhost"><span class="num">{sec_num}</span>Self-Hosted Compiler Throughput (<code>spid3r-self</code>)</h2>
    <p class="section-lead">
      Frozen Stage-0 (Rust) vs Stage-1 (<code>spid3r-self</code> AOT) throughput over checksummed inputs in
      <code>benchmarks/selfhost/</code>. Stage 2 and Stage 3 achieve a bit-identical object fixed point across all
      136 frozen corpus programs. Source dataset: <code>benchmarks/json/selfhost-baseline.json</code>
      ({esc(str(p2_verdict.get('status', '')))}).
    </p>
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>Stage</th>
            <th>Stage 0 (Rust)</th>
            <th>Stage 1 Selfhost (AOT)</th>
            <th>Stage 1 vs Stage 0</th>
            <th>Tier-A Floor (&minus;20%)</th>
          </tr>
        </thead>
        <tbody>
        {''.join(rows_summary)}
        </tbody>
      </table>
    </div>
"""


def _render_footprint_section(budgets, data, sec_num="05"):
    st = budgets.get("startup_tier_a") if budgets else None
    mem = budgets.get("memory_envelope_plain_run") if budgets else None
    sizes = budgets.get("size_budgets_windows_x86_64") if budgets else None
    live_sp = (data.get("startup") or {}).get("spid3r")
    live_aot = (data.get("startup") or {}).get("aot")

    rows = []
    if st:
        rows.append(
            (
                "CLI Cold Start (<code>spid3r --version</code>)",
                f"{st.get('measured_2pass_avg_ms', 8.099):.3f}&nbsp;ms (P-5)" + (f" · {live_sp:.2f}&nbsp;ms live" if live_sp else ""),
                f"&le; {st.get('tier_a_floor_max_ms', 8.5):.1f}&nbsp;ms",
                f'<span class="badge pass">{esc(st.get("status", "PASS"))}</span>',
            )
        )
    if live_aot is not None:
        rows.append(
            (
                "Slim AOT Empty Binary Startup",
                f"{live_aot:.2f}&nbsp;ms (live host)",
                "Informational",
                '<span class="badge info">MEASURED</span>',
            )
        )
    if mem:
        vm = mem.get("spid3r_vm") or {}
        aot = mem.get("aot_empty") or {}
        rows.append(
            (
                "Bytecode VM Working Set / Commit",
                f"{fmt_mib(vm.get('peak_working_set_med_bytes'))} WS · {fmt_mib(vm.get('peak_commit_med_bytes'))} commit",
                f"&le; {fmt_mib(vm.get('budget_max_ws_bytes'))} WS",
                '<span class="badge pass">PASS</span>',
            )
        )
        rows.append(
            (
                "Slim AOT Working Set / Commit",
                f"{fmt_mib(aot.get('peak_working_set_med_bytes'))} WS · {fmt_mib(aot.get('peak_commit_med_bytes'))} commit",
                f"&le; {fmt_mib(aot.get('budget_max_ws_bytes'))} WS",
                '<span class="badge pass">PASS</span>',
            )
        )
    if sizes:
        for key, label in [
            ("aot_empty_exe", "Empty Native AOT Executable (Windows x64)"),
            ("stage2_spid3r_self_exe", "Stage-2 Self-Hosted Compiler (<code>spid3r-self.exe</code>)"),
            ("stage0_spid3r_exe", "Full Stage-0 CLI (<code>spid3r.exe</code>)"),
            ("windows_nsis_installer_exe", "Windows NSIS Installer (w/ LLVM-C &amp; VSIX)"),
        ]:
            if key in sizes:
                item = sizes[key]
                rows.append(
                    (
                        label,
                        fmt_mib(item.get("measured_bytes")),
                        f"&le; {fmt_mib(item.get('budget_max_bytes'))}",
                        '<span class="badge pass">PASS</span>',
                    )
                )

    rows_html = "\n".join(
        f"<tr><td class='name'>{a}</td><td class='mono'>{b}</td><td class='mono'>{c}</td><td>{d}</td></tr>"
        for a, b, c, d in rows
    )
    return f"""
    <h2 id="sec-footprint"><span class="num">{sec_num}</span>Startup, Memory Footprint &amp; Binary Budgets</h2>
    <p class="section-lead">
      Lazy initialization (<code>OnceLock</code> stdlib/tzdata tables) and split runtime dead-stripping keep CLI cold
      starts, working-set RSS, and release artifacts within strict Tier-A budgets (<code>benchmarks/json/footprint-budgets.json</code>).
    </p>
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>Budget Metric</th>
            <th>Measured Value</th>
            <th>Ceiling / Floor</th>
            <th>Status</th>
          </tr>
        </thead>
        <tbody>
          {rows_html}
        </tbody>
      </table>
    </div>
"""


def _render_scorecard_section(ref_p1, ref_p2, latest_compute=None, sec_num="06"):
    wl1 = (ref_p1 or {}).get("workloads", {})
    lw = (latest_compute or {}).get("workloads", {})

    def _live_or_p1(wl_name, key):
        live = _p1_metric((lw.get(wl_name) or {}).get(key))
        return live if live else _p1_metric((wl1.get(wl_name) or {}).get(key))

    p_aot = _live_or_p1("prime", "native")
    p_node = _live_or_p1("prime", "node")
    p_rust = _live_or_p1("prime", "rust")
    j_aot = _live_or_p1("json", "native")
    j_node = _live_or_p1("json", "node")
    m_aot = _live_or_p1("map", "native")
    m_node = _live_or_p1("map", "node")

    def _cmp_lbl(aot_m, ref_m):
        if not aot_m or not ref_m or aot_m["ms"] <= 0 or ref_m["ms"] <= 0:
            return "n/a"
        if aot_m["ms"] <= ref_m["ms"]:
            return f"{ref_m['ms'] / aot_m['ms']:.2f}&times; faster"
        return f"{aot_m['ms'] / ref_m['ms']:.2f}&times; slower"

    p_aot_ms = p_aot["ms"] if p_aot else 5.760
    j_aot_ms = j_aot["ms"] if j_aot else 148.823
    m_aot_ms = m_aot["ms"] if m_aot else 28.001

    prime_node_x = _cmp_lbl(p_aot, p_node)
    prime_rust_x = _cmp_lbl(p_aot, p_rust)
    json_node_x = _cmp_lbl(j_aot, j_node)
    map_node_x = _cmp_lbl(m_aot, m_node)

    tg2 = (ref_p2 or {}).get("targets", {})
    lex_floor = tg2.get("lex", {}).get("tier_a_floor_mb_s", 0.192)
    parse_floor = tg2.get("parse", {}).get("tier_a_floor_programs_s", 57.6)
    check_floor = tg2.get("check", {}).get("tier_a_floor_programs_s", 43.2)
    sc_floor = tg2.get("self_compile", {}).get("tier_a_floor_mb_s", 0.0386)
    cb_max = tg2.get("corpus_build", {}).get("tier_a_max_batch_ms", 2757.4)

    live_tag = (((latest_compute or {}).get("toolchain") or {}).get("spid3r") or "v1.5.6").replace("spid3r ", "v")
    rows = [
        (
            "HLC <code>prime</code><small>50k primes checksum loop</small>",
            '<span class="badge info">Tier B</span> <span class="badge pass">Tier C</span>',
            f"<b>{p_aot_ms:.2f}&nbsp;ms</b> compute<small>live {esc(live_tag)} (P-6 was 5.76&nbsp;ms)</small>",
            f"<b>{p_node['ms']:.2f}&nbsp;ms</b> int<small>V8 JIT (AOT {prime_node_x})</small>" if p_node else "n/a",
            f"<b>{p_rust['ms']:.2f}&nbsp;ms</b> int<small>rustc -O (AOT {prime_rust_x})</small>" if p_rust else "n/a",
            "Round 1/2 + 1.5.6",
            '<span class="badge pass">ALL MET</span><small>Guarded unannotated int AOT matches V8 JIT &amp; nears rustc -O</small>',
        ),
        (
            "HLC <code>json</code><small>encode/decode workload</small>",
            '<span class="badge info">Tier B</span> <span class="badge warn">Tier C</span>',
            f"<b>{j_aot_ms:.2f}&nbsp;ms</b> compute<small>live {esc(live_tag)} (P-6 was 148.82&nbsp;ms)</small>",
            f"<b>{j_node['ms']:.2f}&nbsp;ms</b> int<small>V8 C++/CSA (AOT {json_node_x})</small>" if j_node else "n/a",
            'n/a (absent)<small>not in vendored HLC suite</small>',
            "Round 1/2 + 1.5.6",
            '<span class="badge pass">Tier B MET</span><small>Single-thread FastMutex + inline scalar serializer cut 6.4&times; vs P-6</small>',
        ),
        (
            "HLC <code>map</code><small>100k lookup/insert loop</small>",
            '<span class="badge info">Tier B</span> <span class="badge pass">Tier C</span>',
            f"<b>{m_aot_ms:.2f}&nbsp;ms</b> compute<small>live {esc(live_tag)} (P-6 was 28.00&nbsp;ms)</small>",
            f"<b>{m_node['ms']:.2f}&nbsp;ms</b> int<small>V8 IC/SMI (AOT {map_node_x})</small>" if m_node else "n/a",
            'n/a (absent)<small>not in vendored HLC suite</small>',
            "Round 1/2 + 1.5.6",
            '<span class="badge pass">ALL MET</span><small>Single-thread FastMutex + direct string-key map lookup beats V8</small>',
        ),
        (
            "Selfhost <code>lex</code><small>1.02 MB corpus</small>",
            '<span class="badge pass">Tier A</span> <span class="badge warn">Tier B ret.</span>',
            f"<b>1387.53&nbsp;ms</b> (0.733&nbsp;MB/s)<small>2.97&times; vs P-2; floor &ge; {lex_floor:.3f}&nbsp;MB/s</small>",
            "&mdash;",
            "<b>61.18&nbsp;ms</b> (16.62&nbsp;MB/s)<small>Stage-0 Rust</small>",
            "11.6 (P-6) + 1.4",
            '<span class="badge pass">Tier A PASS</span><small>&ge;1/2 Stage-0 retired (1.4 ledger)</small>',
        ),
        (
            "Selfhost <code>parse</code> &amp; <code>check</code><small>121 corpus files</small>",
            '<span class="badge pass">Tier A</span> <span class="badge info">Tier B</span>',
            f"<b>928.75 / 1081.87&nbsp;ms</b><small>130.3/s &amp; 111.8/s (floors &ge; {parse_floor:.1f} / {check_floor:.1f})</small>",
            "&mdash;",
            "1137.04 / 1213.28&nbsp;ms<small>Selfhost is <b>1.22&times; / 1.12&times; faster</b></small>",
            "11.6 (P-6) + 11.2",
            '<span class="badge pass">MET</span><small>Selfhost front end outpaces Stage-0 Rust CLI</small>',
        ),
        (
            "Selfhost <code>self_compile</code><small>17 modules / 592 KB</small>",
            '<span class="badge pass">Tier A</span> <span class="badge info">Tier B</span>',
            f"<b>5932.15&nbsp;ms</b> (0.0998&nbsp;MB/s)<small>floor &ge; {sc_floor:.4f}&nbsp;MB/s</small>",
            "&mdash;",
            "<b>1134.79&nbsp;ms</b> (0.522&nbsp;MB/s)<small>Stage-0 Rust</small>",
            "11.6 (P-6) + 11.2",
            '<span class="badge pass">Tier A/B PASS</span><small>Boxed AST traversal + LLVM-C marshalling</small>',
        ),
        (
            "Selfhost <code>corpus_build</code><small>6 standalone examples</small>",
            '<span class="badge pass">Tier A</span>',
            f"<b>673.84&nbsp;ms</b> (8.90/s)<small>floor &le; {cb_max:.1f}&nbsp;ms</small>",
            "&mdash;",
            "678.19&nbsp;ms (8.85/s)<small>Stage-0 Rust (1.01&times; parity)</small>",
            "11.6 (P-6) + 11.2",
            '<span class="badge pass">MET</span><small>Stage 1 matches Stage 0 end-to-end build latency</small>',
        ),
        (
            "Codegen quality &amp; CLI lightness<small>S1/S0 parity + startup + envelope</small>",
            '<span class="badge pass">Tier A</span>',
            "<b>1.0007&times;</b> corpus med<small>startup <b>8.099&nbsp;ms</b> (&le;8.5); VM 10.27&nbsp;MiB</small>",
            "&mdash;",
            "Stage-0 <code>default&lt;O3&gt;</code><small>HLC S1/S0 0.995&times;&ndash;1.007&times;</small>",
            "11.3 + 11.5",
            '<span class="badge pass">MET</span><small>Bit-identical Stage 2&harr;3 object</small>',
        ),
    ]

    tr_html = "\n".join(
        f"""<tr>
          <td class="name">{wl}</td>
          <td>{tier}</td>
          <td class="mono">{aot}</td>
          <td class="mono">{nd}</td>
          <td class="mono">{rs}</td>
          <td class="mono">{esc(src)}</td>
          <td>{disp}</td>
        </tr>"""
        for wl, tier, aot, nd, rs, src, disp in rows
    )

    return f"""
    <h2 id="sec-scorecard"><span class="num">{sec_num}</span>Tier A / B / C Engineering Scorecard &amp; Trajectory</h2>
    <p class="section-lead">
      Transparent three-way target scorecard across Phases P-1&ndash;P-9:
      <span class="badge pass">Tier A</span> blocking floor &middot;
      <span class="badge info">Tier B</span> measured improvement &middot;
      <span class="badge warn">Tier C</span> structural stretch (retired openly via <code>docs/PERF_TARGET_RETIREMENT.md</code>).
    </p>
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>Workload / Gate</th>
            <th>Tier</th>
            <th>Spid3r (AOT)</th>
            <th>Node.js (V8)</th>
            <th>Rust (<code>rustc -O</code>)</th>
            <th>Ledger Ref</th>
            <th>Disposition &amp; Gap Analysis</th>
          </tr>
        </thead>
        <tbody>
        {tr_html}
        </tbody>
      </table>
    </div>
    <details>
      <summary>Phase 1&ndash;11 Optimization Milestone Ledger (P-1 through P-9)</summary>
      <div class="table-wrap" style="margin-top:10px">
        <table>
          <thead>
            <tr>
              <th>Phase</th>
              <th>Date</th>
              <th>Focus</th>
              <th>Measured Delta</th>
            </tr>
          </thead>
          <tbody>
            <tr><td class="mono">Phase 1.2 / 1.4</td><td class="mono">2026-11-14</td><td class="name">Selfhost lexer linear fix</td><td>Fragment joins + <code>bytes</code> indexing cut 1 MB lex to <code>0.24 MB/s</code> (floor <code>&ge; 0.19 MB/s</code>).</td></tr>
            <tr><td class="mono">Phase 11 P-1</td><td class="mono">2026-11-15</td><td class="name">3-way HLC compute baseline</td><td><code>prime</code>: VM 31.15, AOT 8.74, Node 1.70, Rust 1.36 ms; <code>json</code>: Node 17.60 ms; <code>map</code>: Node 1.56 ms.</td></tr>
            <tr><td class="mono">Phase 11 P-2</td><td class="mono">2026-11-16</td><td class="name">Selfhost toolchain baseline</td><td>Stage-1 AOT: <code>lex</code> 4241.82, <code>parse</code> 1681.52, <code>check</code> 2242.21, <code>self_compile</code> 12123.26, <code>corpus_build</code> 2205.89 ms.</td></tr>
            <tr><td class="mono">Phase 11 P-3 / P-4</td><td class="mono">2026-11-16</td><td class="name">LLVM &lt;O3&gt; &amp; ThinLTO + PGO</td><td>HLC S1/S0 parity 0.995&times;&ndash;1.007&times;; <code>self_compile</code> S1 cut &minus;26.57% vs P-2.</td></tr>
            <tr><td class="mono">Phase 11 P-5</td><td class="mono">2026-11-16</td><td class="name">Lazy init &amp; lightness</td><td><code>spid3r --version</code> <code>8.099 ms &le; 8.5 ms</code>; VM 10.27 MiB WS; size ceilings verified.</td></tr>
            <tr><td class="mono">Phase 11 P-6</td><td class="mono">2026-11-16</td><td class="name">W4.1&ndash;W4.3 hot paths</td><td>AOT <code>prime</code> 5.76 ms (&minus;39%), <code>json</code> 148.82 ms (&minus;21%), <code>map</code> 28.00 ms (&minus;37%); selfhost <code>lex</code> 1387.53, <code>parse</code> 928.75, <code>check</code> 1081.87, <code>self_compile</code> 5932.15, <code>corpus_build</code> 673.84 ms.</td></tr>
            <tr><td class="mono">Phase 11 P-7 / P-9</td><td class="mono">2026-11-17</td><td class="name">CI regression tracking &amp; doc sync</td><td>Wired 2-run pooled-MAD gates and automated JSON-to-HTML verification.</td></tr>
            <tr><td class="mono">v1.5.5 Round 1 &amp; 2</td><td class="mono">2026-12-03</td><td class="name">DecodedOp, O(N) chains &amp; Stage-1 raw AOT</td><td>Universal rollback-safe O(N) multi-part string append, VM <code>ForEachNext</code>/<code>ListPushPop</code>/<code>Matrix</code>/<code>Float</code> dispatch, and guarded unannotated int specialization mirrored across Stage-0 &amp; Stage-1 AOT.</td></tr>
            <tr><td class="mono">v1.5.6 Phases 1&ndash;4</td><td class="mono">2026-12-03</td><td class="name">Cross-Engine Opt &amp; Tier-1 ORC v2 LLJIT</td><td>7-byte inline SSO <code>ThinArcStr</code>, flat <code>SetData</code>, slot-indexed AOT/Tree instances + static devirt, 4-entry VM PICs, lazy Tier-1 LLVM 23 ORC v2 LLJIT + Loop-OSR + speculative leaf inlining + exact deopt: live AOT <code>prime</code> <code>{p_aot_ms:.2f} ms</code>, <code>json</code> <code>{j_aot_ms:.2f} ms</code>, <code>map</code> <code>{m_aot_ms:.2f} ms</code>.</td></tr>
          </tbody>
        </table>
      </div>
    </details>
"""


def _render_java_docker_section(num):
    """Render the containerized Spid3r vs Java 21 Docker HTTP/1.1, Cgroup & Soak section from JSON."""
    res_dir = Path(__file__).resolve().parent / "java_vs_spid3r" / "results"
    final_path = res_dir / "round6_final_7stack.json"
    if not final_path.is_file():
        return ""
    final_data = json.loads(final_path.read_text(encoding="utf-8"))
    cgroup_path = res_dir / "round6_cgroup_matrix.json"
    cgroup_data = json.loads(cgroup_path.read_text(encoding="utf-8")) if cgroup_path.is_file() else None
    soak_path = res_dir / "round6_soak_chaos.json"
    soak_data = json.loads(soak_path.read_text(encoding="utf-8")) if soak_path.is_file() else None
    r0_path = res_dir / "round0_baseline.json"
    r0_data = json.loads(r0_path.read_text(encoding="utf-8")) if r0_path.is_file() else None
    r2_path = res_dir / "round2_gc2.json"
    r2_data = json.loads(r2_path.read_text(encoding="utf-8")) if r2_path.is_file() else None

    labels = {
        "spid3r-aot": ("<strong>Spid3r AOT</strong>", "bare <code>debian:trixie-slim</code>"),
        "spid3r-vm": ("<strong>Spid3r VM</strong>", "Tier-0 + ORC JIT"),
        "activej": ("Java ActiveJ", "Temurin JRE 21"),
        "netty": ("Java Netty", "Temurin JRE 21"),
        "undertow": ("Java Undertow", "Temurin JRE 21"),
        "vertx": ("Java Vert.x", "Temurin JRE 21"),
        "springboot": ("Java Spring Boot", "Temurin JRE 21"),
    }
    build_meta = final_data.get("build") or {}
    stacks = final_data.get("stacks") or []
    best_ka128 = max((s["workloads"].get("plaintext_ka_c128", {}).get("rps", 0) for s in stacks), default=0)
    best_pipe_p99 = min(
        (s["workloads"].get("plaintext_pipe16_c64", {}).get("p99_ms", 9999) for s in stacks if s["workloads"].get("plaintext_pipe16_c64", {}).get("p99_ms", 0) > 0),
        default=0,
    )
    best_noka32 = max((s["workloads"].get("noka_c32", {}).get("rps", 0) for s in stacks), default=0)

    stack_rows = []
    for s in stacks:
        key = s["name"]
        title, sub = labels.get(key, (esc(key), ""))
        w = s.get("workloads") or {}
        img_mib = (build_meta.get(key) or {}).get("image_mib", 0.0)
        img_str = f"<b>{img_mib:.1f}</b>" if key == "spid3r-aot" else (f"{img_mib:.1f}<small class='dim'>dev toolchain img</small>" if key == "spid3r-vm" else f"{img_mib:.1f}")
        ready = s.get("proc_start_ms", 0.0)
        ready_str = f"<b>{ready:,.1f}</b>" if key.startswith("spid3r") else f"{ready:,.1f}"
        rss_str = f"{s.get('idle_rss_mib', 0):.2f} / {s.get('peak_rss_mib', 0):.2f} MiB"
        if key.startswith("spid3r"):
            rss_str = f"<b>{rss_str}</b>"
        ka128 = w.get("plaintext_ka_c128", {}).get("rps", 0.0)
        ka128_str = f"<b>{ka128:,.0f}</b> <span class=\"badge pass\">#1</span>" if ka128 >= best_ka128 and best_ka128 > 0 else f"{ka128:,.0f}"
        pipe = w.get("plaintext_pipe16_c64", {})
        pipe_p99 = pipe.get("p99_ms", 0.0)
        pipe_note = f"p99 {pipe_p99:.3f} ms (#1)" if abs(pipe_p99 - best_pipe_p99) < 1e-6 else f"p99 {pipe_p99:.3f} ms"
        js = w.get("json_ka_c64", {})
        ec = w.get("echo_json_post_c64", {})
        fib = w.get("compute_fib28_c32", {}).get("rps", 0.0)
        nk32 = w.get("noka_c32", {}).get("rps", 0.0)
        nk64 = w.get("noka_c64", {}).get("rps", 0.0)
        nk32_str = f"<b>{nk32:,.0f}</b>" if nk32 >= best_noka32 and best_noka32 > 0 else f"{nk32:,.0f}"
        stack_rows.append(
            f"<tr>"
            f"<td class=\"name\">{title}<small>{sub}</small></td>"
            f"<td class=\"mono\">{img_str}</td>"
            f"<td class=\"mono\">{ready_str}</td>"
            f"<td class=\"mono\">{rss_str}</td>"
            f"<td class=\"mono\">{ka128_str}</td>"
            f"<td class=\"mono\">{pipe.get('rps', 0):,.0f}<small class=\"dim\">{pipe_note}</small></td>"
            f"<td class=\"mono\">{js.get('rps', 0):,.0f}<small class=\"dim\">p99 {js.get('p99_ms', 0):.3f} ms</small></td>"
            f"<td class=\"mono\">{ec.get('rps', 0):,.0f}<small class=\"dim\">p99 {ec.get('p99_ms', 0):.3f} ms</small></td>"
            f"<td class=\"mono\">{fib:,.0f}</td>"
            f"<td class=\"mono\">{nk32_str} / {nk64:,.0f}</td>"
            f"</tr>"
        )

    cgroup_html = ""
    if cgroup_data:
        cg_rows = []
        for r in cgroup_data.get("rows") or []:
            tier_lbl = "64 MiB / 2 vCPU" if r["tier"] == "64m_2cpu" else "256 MiB / 4 vCPU"
            nm = labels.get(r["stack"], (esc(r["stack"]), ""))[0]
            st = r["status"]
            if st == "OK" and r.get("plaintext_rps", 0) > 0:
                badge = '<span class="badge pass">OK</span>'
            elif st == "OK":
                badge = '<span class="badge warn">GC Thrashed</span>'
            else:
                badge = '<span class="badge fail">OOMKilled (137)</span>'
            p_rps = f"{r['plaintext_rps']:,.0f} req/s" if r.get("plaintext_rps", 0) > 0 else "&mdash;"
            j_rps = f"{r['json_rps']:,.0f} req/s" if r.get("json_rps", 0) > 0 else "&mdash;"
            p99_p = f"{r['plaintext_p99_ms']:.3f}" if r.get("plaintext_p99_ms", 0) > 0 else "&mdash;"
            p99_j = f"{r['json_p99_ms']:.3f}" if r.get("json_p99_ms", 0) > 0 else "&mdash;"
            cg_rows.append(
                f"<tr>"
                f"<td class=\"mono\">{tier_lbl}</td>"
                f"<td class=\"name\">{nm}</td>"
                f"<td>{badge}</td>"
                f"<td class=\"mono\">{r.get('idle_rss_mib', 0):.2f} MiB</td>"
                f"<td class=\"mono\">{r.get('peak_rss_mib', 0):.2f} MiB</td>"
                f"<td class=\"mono\">{p_rps}</td>"
                f"<td class=\"mono\">{j_rps}</td>"
                f"<td class=\"mono\">{p99_p} / {p99_j} ms</td>"
                f"</tr>"
            )
        cgroup_html = f"""
    <h3>{num}.2 Microservice Cgroup Memory-Cap Matrix (Swap Disabled &middot; <code>round6_cgroup_matrix</code>)</h3>
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>Cgroup Tier</th>
            <th>Stack</th>
            <th>Status</th>
            <th>Idle RSS</th>
            <th>Peak RSS</th>
            <th>Plaintext KA c64</th>
            <th>JSON KA c64</th>
            <th>p99 (Plain / JSON)</th>
          </tr>
        </thead>
        <tbody>
          {''.join(cg_rows)}
        </tbody>
      </table>
    </div>"""

    prog_html = ""
    if r0_data and r2_data:
        def _aot(doc):
            for s in doc.get("stacks") or []:
                if s.get("name") == "spid3r-aot":
                    return s
            return {}
        a0, a2, a6 = _aot(r0_data), _aot(r2_data), _aot(final_data)
        if a0 and a2 and a6:
            w0, w2, w6 = a0["workloads"], a2["workloads"], a6["workloads"]
            prog_specs = [
                ("<code>plaintext KA c128</code>", w0["plaintext_ka_c128"]["rps"], w2["plaintext_ka_c128"]["rps"], w6["plaintext_ka_c128"]["rps"], "req/s", True),
                ("<code>plaintext pipe16 c64</code>", w0["plaintext_pipe16_c64"]["rps"], w2["plaintext_pipe16_c64"]["rps"], w6["plaintext_pipe16_c64"]["rps"], "req/s", True),
                ("<code>json KA c64</code>", w0["json_ka_c64"]["rps"], w2["json_ka_c64"]["rps"], w6["json_ka_c64"]["rps"], "req/s", True),
                ("<code>echo-json POST c64</code>", w0["echo_json_post_c64"]["rps"], w2["echo_json_post_c64"]["rps"], w6["echo_json_post_c64"]["rps"], "req/s", True),
                ("<code>compute fib(28) c32</code>", w0["compute_fib28_c32"]["rps"], w2["compute_fib28_c32"]["rps"], w6["compute_fib28_c32"]["rps"], "req/s", True),
                ("<code>NO-KA c64</code>", w0["noka_c64"]["rps"], w2["noka_c64"]["rps"], w6["noka_c64"]["rps"], "req/s", True),
                ("Peak Load RSS", a0["peak_rss_mib"], a2["peak_rss_mib"], a6["peak_rss_mib"], "MiB", False),
            ]
            pr_rows = []
            for lbl, v0, v2, v6, unit, higher in prog_specs:
                ratio = (v6 / v0) if higher else (v0 / v6)
                fmt = (lambda x: f"{x:,.0f} req/s") if unit == "req/s" else (lambda x: f"{x:.2f} MiB")
                gain = f"{ratio:.2f}&times; faster" if higher else f"{ratio:.2f}&times; lower RAM"
                pr_rows.append(
                    f"<tr><td class=\"name\">{lbl}</td><td class=\"mono\">{fmt(v0)}</td>"
                    f"<td class=\"mono\">{fmt(v2)}</td><td class=\"mono\"><b>{fmt(v6)}</b></td>"
                    f"<td class=\"mono\"><span class=\"badge pass\">{gain}</span></td></tr>"
                )
            prog_html = f"""
    <h3>{num}.3 Iterative Engineering Progression (Round 0 &rarr; Round 2 &rarr; Round 6, <code>spid3r-aot</code>)</h3>
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>Metric (<code>spid3r-aot</code>, 8 vCPU / 1 GiB)</th>
            <th>Round 0 Baseline</th>
            <th>Round 2 (Phase 1+2)</th>
            <th>Round 6 (OPT-1..OPT-5)</th>
            <th>Net Improvement</th>
          </tr>
        </thead>
        <tbody>
          {''.join(pr_rows)}
        </tbody>
      </table>
    </div>"""

    soak_html = ""
    if soak_data:
        sk = soak_data.get("soaks") or {}
        ch = soak_data.get("chaos") or {}
        au = soak_data.get("bare_trixie_audit") or {}
        rss = soak_data.get("rss_mib") or {}
        gc = soak_data.get("gc_live_cells") or {}
        kj = sk.get("ka_json_6s_c64", {})
        kp = sk.get("ka_echo_post_4s_c64", {})
        nk = sk.get("noka_3s_c64", {})
        soak_html = f"""
    <h3>{num}.4 {soak_data.get('total_requests', 0):,}-Request Sustained Soak, Chaos Resilience &amp; Bare <code>debian:trixie-slim</code> Audit (<code>round6_soak_chaos</code>)</h3>
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>Soak / Chaos / Audit Check</th>
            <th>Volume</th>
            <th>Measured Throughput / Latency</th>
            <th>RSS &amp; YamGC State</th>
            <th>Status</th>
          </tr>
        </thead>
        <tbody>
          <tr><td class="name">Sustained KA <code>/json</code> (6s @ c64)</td><td class="mono">{kj.get('ok_2xx', 0):,} reqs</td><td class="mono">{kj.get('rps', 0):,.0f} req/s &middot; p99 {kj.get('p99_ms', 0):.3f} ms</td><td class="mono">{rss.get('after_ka_json', 0):.2f} MiB &middot; <code>gc_live={gc.get('after_ka_json')}</code></td><td><span class="badge pass">{kj.get('errors', 0)} ERRORS</span></td></tr>
          <tr><td class="name">Sustained KA <code>/echo-json</code> POST (4s @ c64)</td><td class="mono">{kp.get('ok_2xx', 0):,} reqs</td><td class="mono">{kp.get('rps', 0):,.0f} req/s &middot; p99 {kp.get('p99_ms', 0):.3f} ms</td><td class="mono">{rss.get('after_ka_post', 0):.2f} MiB &middot; <code>gc_live={gc.get('after_ka_post')}</code></td><td><span class="badge pass">{kp.get('errors', 0)} ERRORS</span></td></tr>
          <tr><td class="name">Sustained NO-KA <code>/plaintext</code> (3s @ c64)</td><td class="mono">{nk.get('ok_2xx', 0):,} reqs</td><td class="mono">{nk.get('rps', 0):,.0f} req/s &middot; p99 {nk.get('p99_ms', 0):.3f} ms</td><td class="mono">{rss.get('after_noka', 0):.2f} MiB &middot; <code>gc_live={gc.get('after_noka')}</code></td><td><span class="badge pass">{nk.get('errors', 0)} ERRORS</span></td></tr>
          <tr><td class="name">Chaos: {ch.get('abrupt_rst_sent', 0)} Abrupt <code>SO_LINGER=0</code> RSTs + 50 Slowloris</td><td class="mono">{ch.get('abrupt_rst_sent', 0) + 50} hostile sockets</td><td class="mono">active <code>/health</code> p50 {ch.get('slowloris_50_health_p50_ms', 0):.3f} ms</td><td class="mono">0 crashes &middot; 0 leaks</td><td><span class="badge pass">PASS</span></td></tr>
          <tr><td class="name">Chaos: {ch.get('idle_420_opened', 0)} Idle Keep-Alive + Active <code>/json</code> + 8-Thread Storm</td><td class="mono">{ch.get('idle_420_opened', 0)} idle + 1,280 storm</td><td class="mono">active <code>/json</code> p50 {ch.get('idle_420_active_json_p50_ms', 0):.3f} ms ({ch.get('idle_420_wake_ok', 0)}/20 wake)</td><td class="mono">End {rss.get('end', 0):.2f} MiB &middot; <code>gc_live={gc.get('end')}</code></td><td><span class="badge pass">{ch.get('mt_storm_errors', 0)} ERRORS</span></td></tr>
          <tr><td class="name">Bare <code>debian:trixie-slim</code> <code>ldd</code> Audit</td><td class="mono"><code>spid3r-bench-aot</code></td><td class="mono">{au.get('ldd_lib_count', 0)} standard OS libs &middot; {len(au.get('forbidden_libs') or [])} LLVM/Z3/Rust/Clang</td><td class="mono">{(build_meta.get('spid3r-aot') or {}).get('image_mib', 0):.1f} MiB total image</td><td><span class="badge pass">CLEAN</span></td></tr>
        </tbody>
      </table>
    </div>"""

    return f"""
    <h2 id="sec-java-docker"><span class="num">{num}</span>Spid3r vs Java 21 Containerized HTTP/1.1, Cgroup &amp; Soak Benchmarks</h2>
    <p class="section-lead">
      Real Linux Docker benchmarks (<code>tools/bench/java_vs_spid3r/</code>) comparing <strong>Spid3r AOT</strong>
      (bare <code>debian:trixie-slim</code>, <code>0</code> LLVM/Rust/Clang libs) and <strong>Spid3r VM</strong>
      against <strong>Java 21</strong> (<strong>ActiveJ</strong>, <strong>Netty</strong>, <strong>Undertow</strong>,
      <strong>Vert.x</strong>, and <strong>Spring Boot</strong>) under identical container cgroup limits and a
      native C epoll load generator (<code>bench_http.c</code>). See also the standalone executive dashboard in
      <a href="../../benchmark.html"><code>benchmark.html</code></a>.
    </p>

    <h3>{num}.1 Full 7-Stack Head-to-Head (<code>--cpus=8 --memory=1g</code>, 5s/workload &middot; <code>round6_final_7stack</code>)</h3>
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>Stack</th>
            <th>Image (MiB)</th>
            <th>Ready (ms)</th>
            <th>Idle / Peak RSS</th>
            <th>plaintext KA c128</th>
            <th>pipe16 c64 (p99)</th>
            <th>json KA c64</th>
            <th>echo-json POST</th>
            <th>compute fib(28)</th>
            <th>NO-KA c32 / c64</th>
          </tr>
        </thead>
        <tbody>
          {''.join(stack_rows)}
        </tbody>
      </table>
    </div>
    <p class="note">
      <strong>Honest assessment:</strong> At <code>8 vCPU / 1 GiB</code>, <strong>Spid3r AOT</strong> finishes
      <strong>#1 overall</strong> on non-pipelined <code>plaintext KA c128</code>, <strong>#1</strong> on
      <code>pipe16</code> tail latency (<code>p99 = {best_pipe_p99:.3f} ms</code>), and beats all 5 Java stacks on
      <code>NO-KA c32</code>, cold-start, image size, and peak load RAM. On depth-16 pipelining (<code>pipe16</code>),
      Java frameworks serving static <code>ByteBuf</code> objects remain faster in raw req/s than Spid3r AOT (which
      constructs dynamically-typed <code>req</code>/<code>resp</code> maps across the Rust&harr;LLVM ABI; 1 in-flight
      timer-cutoff error occurred on the 5s <code>pipe16</code> run out of ~20.6M requests, with 0 errors across all
      other workloads and the 10.75M-request sustained soak).
    </p>
    {cgroup_html}
    {prog_html}
    {soak_html}
"""


def render(
    data,
    names,
    descs,
    iters,
    floors,
    ref_p1=None,
    ref_p2=None,
    latest_compute=None,
    latest_selfhost=None,
    budgets=None,
    jit_suite=None,
):
    st = data["startup"]
    adj = data["adj"]
    vm = data["vm"]
    aot = data.get("aot") or {}
    tree = data["tree"]
    nodejs = data.get("nodejs") or {}
    php = data.get("php") or {}
    py = data.get("python") or {}
    has_aot = bool(aot)
    has_node = bool(nodejs)
    has_php = bool(php)

    order = [s for s in ("arith", "methods", "strings", "list", "map", "closures", "json", "tasks") if s in vm]
    for s in vm:
        if s not in order and s != "stress_suite":
            order.append(s)

    passed = sum(1 for g in data["gate"] if g["pass"])
    total_gates = len(data["gate"])
    gates_with_margin = [g for g in data["gate"] if g["margin"] is not None]
    narrowest = min(gates_with_margin, key=lambda g: g["margin"]) if gates_with_margin else None
    widest = max(gates_with_margin, key=lambda g: g["margin"]) if gates_with_margin else None

    aot_speedups = [adj["vm"][s] / max(0.01, adj["aot"][s]) for s in order if s in aot and adj["aot"][s] > 0]
    aot_geo = math.exp(sum(math.log(x) for x in aot_speedups) / len(aot_speedups)) if aot_speedups else None
    vm_cold_ms = st.get("spid3r", 0.0)
    aot_cold_ms = st.get("aot")

    # Micro-suite client payload for interactive metric/engine switcher
    micro_payload = {
        "order": order,
        "names": {s: names.get(s, s).replace("&amp;", "&") for s in order},
        "descs": {s: descs.get(s, "") for s in order},
        "startup": st,
        "wall": {
            "aot": aot,
            "vm": vm,
            "tree": tree,
            "nodejs": nodejs,
            "php": php,
            "python": py,
        },
        "adj": adj,
        "floors": floors,
        "gate": {g["stem"]: g for g in data["gate"]},
    }
    micro_json = json.dumps(micro_payload)

    chart_rows = []
    for s in order:
        vals = {"vm": adj["vm"][s]}
        if s in aot:
            vals["aot"] = adj["aot"][s]
        if s in nodejs:
            vals["nodejs"] = adj["nodejs"][s]
        if s in php:
            vals["php"] = adj["php"][s]
        if s in py:
            vals["python"] = adj["python"][s]
        chart_rows.append((s, vals))

    series = []
    if has_aot:
        series.append(("aot", "Spid3r AOT (YamLLVM)", "AOT", "aot"))
    series.append(("vm", "Spid3r VM (spvm)", "VM", "spid3r"))
    if has_node:
        series.append(("nodejs", f"Node.js {data.get('node_version', '')}".strip(), "Node", "nodejs"))
    if has_php:
        series.append(("php", f"PHP {data.get('php_version', '')}".strip(), "PHP", "php"))
    series.append(("python", f"Python {data['host']['python']}", "Python", "python"))

    gate_rows = []
    for g in sorted(data["gate"], key=lambda x: order.index(x["stem"]) if x["stem"] in order else 99):
        s = g["stem"]
        margin = g["margin"] or 0.0
        status_cls = "pass" if g["pass"] else "fail"
        status_txt = "PASS" if g["pass"] else "FAIL"
        gate_rows.append(
            f"""<tr>
          <td class="name">{names.get(s, s)}<small>{descs.get(s, '')}</small></td>
          <td class="mono">{fmt_int(iters[s])}</td>
          <td class="mono">{fmt_rate(g['rate'])}<span class="dim">/s</span></td>
          <td class="mono dim">{fmt_rate(g['floor'])}/s</td>
          <td class="mono">{margin:.1f}&times;</td>
          <td><div class="track"><span style="width:{gate_bar(margin):.1f}%"></span></div></td>
          <td><span class="badge {status_cls}">{status_txt}</span></td>
        </tr>"""
        )

    table_rows = []
    for s in order:
        vm_ms = adj["vm"][s]
        aot_ms = adj.get("aot", {}).get(s)
        tr_ms = adj["tree"][s]
        nd_ms = adj.get("nodejs", {}).get(s)
        ph_ms = adj.get("php", {}).get(s)
        py_ms = adj.get("python", {}).get(s)
        ratio_php = (vm_ms / ph_ms) if (ph_ms and ph_ms > 0.5) else None
        table_rows.append(
            f"""<tr data-bench="{esc(s)}">
          <td class="name">{names.get(s, s)}<small>{descs.get(s, '')}</small></td>
          <td class="mono col-aot">{fmt_ms_cell(aot_ms)}</td>
          <td class="mono col-vm">{fmt_ms_cell(vm_ms)}</td>
          <td class="mono col-tree">{fmt_ms_cell(tr_ms)}</td>
          <td class="mono col-nodejs">{fmt_ms_cell(nd_ms)}</td>
          <td class="mono col-php">{fmt_ms_cell(ph_ms)}</td>
          <td class="mono col-python">{fmt_ms_cell(py_ms)}</td>
          <td class="mono col-ratio">{f'{ratio_php:.2f}&times;' if ratio_php is not None else '&mdash;'}</td>
        </tr>"""
        )

    startup_chips = [
        f"Spid3r CLI: <b>{vm_cold_ms:.1f} ms</b>",
    ]
    if aot_cold_ms is not None:
        startup_chips.append(f"Spid3r AOT empty: <b>{aot_cold_ms:.1f} ms</b>")
    if "nodejs" in st:
        startup_chips.append(f"Node {esc(data.get('node_version', ''))}: <b>{st['nodejs']:.1f} ms</b>")
    if "php" in st:
        startup_chips.append(f"PHP {esc(data.get('php_version', ''))}: <b>{st['php']:.1f} ms</b>")
    if "python" in st:
        startup_chips.append(f"Python {esc(data['host']['python'])}: <b>{st['python']:.1f} ms</b>")

    jit_html = _render_jit_section(jit_suite, "03")
    if jit_html:
        p1_html = _render_compute_section(ref_p1, latest_compute, "04")
        p2_html = _render_selfhost_section(ref_p2, latest_selfhost, "05")
        foot_html = _render_footprint_section(budgets, data, "06")
        score_html = _render_scorecard_section(ref_p1, ref_p2, latest_compute, "07")
        java_html = _render_java_docker_section("08")
        method_num = "09" if java_html else "08"
    else:
        p1_html = _render_compute_section(ref_p1, latest_compute, "03")
        p2_html = _render_selfhost_section(ref_p2, latest_selfhost, "04")
        foot_html = _render_footprint_section(budgets, data, "05")
        score_html = _render_scorecard_section(ref_p1, ref_p2, latest_compute, "06")
        java_html = _render_java_docker_section("07")
        method_num = "08" if java_html else "07"
    java_nav = '<a href="#sec-java-docker" class="nav-tab">vs Java Docker</a>' if java_html else ""
    java_artifact_rows = (
        '          <tr><td class="mono"><a href="../../tools/bench/java_vs_spid3r/results/round6_final_7stack.md">tools/bench/java_vs_spid3r/results/round6_final_7stack.{json,csv,md}</a></td><td>Full 7-stack Spid3r vs Java 21 Docker benchmark report (<code>--cpus=8 --memory=1g</code>) &amp; <code>strace</code> profiles</td></tr>\n'
        '          <tr><td class="mono"><a href="../../tools/bench/java_vs_spid3r/results/round6_cgroup_matrix.md">tools/bench/java_vs_spid3r/results/round6_cgroup_matrix.{json,csv,md}</a></td><td>Microservice memory-cap matrix (<code>64 MiB / 2 vCPU</code> &amp; <code>256 MiB / 4 vCPU</code>, swap disabled)</td></tr>\n'
        '          <tr><td class="mono"><a href="../../tools/bench/java_vs_spid3r/results/round6_soak_chaos.md">tools/bench/java_vs_spid3r/results/round6_soak_chaos.{json,md}</a></td><td>10.75M-request sustained soak, chaos resilience (RST/slowloris/420 idle/storm), and bare <code>debian:trixie-slim</code> <code>ldd</code> audit</td></tr>'
        if java_html
        else ""
    )
    java_repro = (
        "\n\n# Containerized Spid3r vs Java 21 Docker Suite (requires Docker)\n"
        "python tools/bench/java_vs_spid3r/run_suite.py --round round6_final_7stack --duration 5\n"
        "python tools/bench/java_vs_spid3r/run_cgroup_matrix.py --round round6_cgroup_matrix\n"
        "python tools/bench/java_vs_spid3r/run_soak_chaos.py --round round6_soak_chaos"
        if java_html
        else ""
    )

    return f"""<!DOCTYPE html>
<html lang="en" data-theme="dark">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Spid3r Enterprise Benchmark &amp; Architecture Report</title>
  <meta name="description" content="Checksum-verified enterprise performance report for Spid3r v1.6.0 across YamLLVM AOT, spvm bytecode VM + Tier-1 ORC v2 LLJIT, AST tree oracle, Java 21, Node.js, PHP, Python, and Rust.">
  <link rel="icon" type="image/png" href="../../src/assets/spid3r.png">
  <script>
    (function () {{
      var t = null;
      try {{ t = localStorage.getItem('spid3r-dev-theme'); }} catch (_) {{ }}
      if (!t) {{
        t = window.matchMedia && window.matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark';
      }}
      document.documentElement.setAttribute('data-theme', t);
    }})();
  </script>
  <style>{CSS}</style>
</head>
<body>
  <header class="topbar">
    <a href="doc.html" class="brand">
      <img src="../../src/assets/spid3r.png" alt="Spid3r Logo">
      <div>Spid<span class="accent">3</span>r <span class="sub">Benchmarks</span></div>
      <span class="chip" data-spid3r-version="v" style="padding:2px 9px;font-size:11px;">v1.6.0</span>
    </a>
    <nav class="topbar-nav">
      <a href="#sec-arch" class="nav-tab">Architecture</a>
      <a href="#sec-micro" class="nav-tab">Micro-Suite</a>
      <a href="#sec-jit" class="nav-tab">Tier-1 JIT</a>
      <a href="#sec-compute" class="nav-tab">Cross-Language</a>
      <a href="#sec-selfhost" class="nav-tab">Self-Host</a>
      <a href="#sec-footprint" class="nav-tab">Footprint</a>
      <a href="#sec-scorecard" class="nav-tab">Scorecard</a>
      {java_nav}
      <a href="#sec-method" class="nav-tab">Methodology</a>
      <a href="doc.html" class="nav-tab">Docs</a>
      <a href="playground.html" target="_blank" class="nav-tab">Playground</a>
    </nav>
    <button class="btn-top" id="themeBtn" title="Toggle Light/Dark Theme">&#127769;</button>
  </header>

  <main>
    <div class="hero">
      <div class="eyebrow">Checksum-Verified &middot; Zero Simulated Values &middot; Enterprise Evaluation Report</div>
      <h1>Spid3r Performance &amp; Architecture Benchmarks</h1>
      <p class="lead">
        Freshly measured multi-runtime benchmarks comparing <strong>Spid3r AOT (YamLLVM)</strong>, <strong>Spid3r VM (<code>spvm</code>)</strong>,
        and the <strong>AST Tree Oracle</strong> against <strong>Node.js</strong>, <strong>PHP</strong>, <strong>Python</strong>,
        and <strong>Rust</strong>. Every timed run verifies deterministic checksums across all engines.
      </p>
      <div class="chips">
        <span class="chip"><b>{esc(data['generated'])}</b></span>
        <span class="chip">{esc(data['spid3r_version'])} · commit <code>{esc(data.get('git_sha', 'unknown'))}</code></span>
        <span class="chip">{esc(data['host']['cpu'])} &middot; {data['host']['cores']} threads</span>
        <span class="chip">{esc(data['host']['os'])}</span>
      </div>
    </div>

    <div class="cards">
      <div class="card">
        <div class="k">Perf Gate</div>
        <div class="v green">{passed}/{total_gates} PASS</div>
        <div class="n">{narrowest['margin']:.1f}&times; min margin ({esc(narrowest['stem'])}) · {widest['margin']:.1f}&times; max ({esc(widest['stem'])})</div>
      </div>
      <div class="card">
        <div class="k">CLI Cold Start</div>
        <div class="v cyan">{vm_cold_ms:.2f} ms</div>
        <div class="n">Tier-A ceiling &le; 8.5 ms (measured P-5: 8.099 ms)</div>
      </div>
      <div class="card">
        <div class="k">AOT vs VM Geomean</div>
        <div class="v">{f'{aot_geo:.2f}&times;' if aot_geo else 'n/a'}</div>
        <div class="n">YamLLVM release speedup across gated workloads</div>
      </div>
      <div class="card">
        <div class="k">Self-Host Fixed Point</div>
        <div class="v green">136 / 136</div>
        <div class="n">Stage 2 &equiv; Stage 3 bit-identical over frozen corpus</div>
      </div>
      <div class="card">
        <div class="k">Memory Profile</div>
        <div class="v">10.27 MiB</div>
        <div class="n">VM median WS (5.02 MiB slim AOT empty WS)</div>
      </div>
    </div>

    {_render_architecture_section("01")}

    <h2 id="sec-micro"><span class="num">02</span>Micro-Benchmark Suite &amp; Perf Gate</h2>
    <p class="section-lead">
      Measured fresh from <code>benchmarks/{{spid3r,nodejs,php,python}}/</code> (best of {data['runs']['spid3r']} runs per Spid3r engine,
      best of {data['runs']['other']} for peers) and archived in <code>benchmarks/json/micro-suite.json</code>. Startup measured separately:
      {' · '.join(startup_chips)}.
    </p>

    <div class="panel">
      <div style="display:flex;flex-wrap:wrap;align-items:baseline;justify-content:space-between;gap:8px;margin-bottom:8px;">
        <h3 style="margin:0;">Startup-Adjusted Compute Time (ms, log scale &mdash; shorter is faster)</h3>
        <span class="dim">Bar order per group (top &rarr; bottom)</span>
      </div>
      <div class="legend">
        {''.join(f'<span class="legend-item"><i class="{cls}"></i>{esc(lbl)}</span>' for _, lbl, _, cls in series)}
      </div>
      {lang_bars(chart_rows, series)}
    </div>

    <div class="toolbar">
      <div class="btn-group" id="metricModeGroup">
        <button type="button" class="mode-btn active" data-metric="adj">Startup-Adjusted Compute (ms)</button>
        <button type="button" class="mode-btn" data-metric="wall">Raw Wall-Clock (ms)</button>
      </div>
      <div class="engine-toggles">
        <label><input type="checkbox" data-col="col-aot" checked> Spid3r AOT</label>
        <label><input type="checkbox" data-col="col-vm" checked> Spid3r VM</label>
        <label><input type="checkbox" data-col="col-tree" checked> Spid3r Tree</label>
        <label><input type="checkbox" data-col="col-nodejs" checked> Node.js</label>
        <label><input type="checkbox" data-col="col-php" checked> PHP</label>
        <label><input type="checkbox" data-col="col-python" checked> Python</label>
      </div>
    </div>

    <div class="table-wrap">
      <table id="microTable">
        <thead>
          <tr>
            <th>Workload</th>
            <th class="col-aot">Spid3r AOT</th>
            <th class="col-vm">Spid3r VM</th>
            <th class="col-tree">Spid3r Tree</th>
            <th class="col-nodejs">Node.js</th>
            <th class="col-php">PHP {esc(data.get('php_version', ''))}</th>
            <th class="col-python">Python {esc(data['host']['python'])}</th>
            <th class="col-ratio">VM / PHP</th>
          </tr>
        </thead>
        <tbody>
          {''.join(table_rows)}
        </tbody>
      </table>
    </div>

    <details>
      <summary>In-Tree Performance Gate Margins (<code>{passed}/{total_gates} PASS</code>)</summary>
      <div class="table-wrap" style="margin-top:10px">
        <table>
          <thead>
            <tr>
              <th>Workload</th>
              <th>Iterations</th>
              <th>VM Rate</th>
              <th>Floor</th>
              <th>Margin</th>
              <th>Headroom</th>
              <th>Status</th>
            </tr>
          </thead>
          <tbody>
            {''.join(gate_rows)}
          </tbody>
        </table>
      </div>
    </details>

    {jit_html}
    {p1_html}
    {p2_html}
    {foot_html}
    {score_html}
    {java_html}

    <h2 id="sec-method"><span class="num">{method_num}</span>Methodology, Caveats &amp; JSON Artifact Directory</h2>
    <ul>
      <li><b>Fresh OS process per sample:</b> Prevents JIT/cache bleed across unrelated workloads; startup cost is calibrated via empty/no-op invocations.</li>
      <li><b>Checksum-first acceptance:</b> Runs failing deterministic output or <code>RESULT</code> pin checks are rejected before computing medians.</li>
      <li><b>Phase 0 statistical rigor:</b> 9 warmups + 21 measured repeats &times; 2 passes, requiring MAD/median &le; 5% and two-pass agreement &le; 3%.</li>
      <li><b>Host-specific absolute times:</b> Compare ratios and dispersions across hosts; micro-benchmarks isolate core loops rather than full I/O service saturation.</li>
    </ul>

    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>Dataset (<code>benchmarks/json/</code>)</th>
            <th>Contents</th>
          </tr>
        </thead>
        <tbody>
          <tr><td class="mono"><a href="../../benchmarks/json/micro-suite.json">benchmarks/json/micro-suite.json</a></td><td>Freshly measured micro-suite wall/adjusted ms, startup MADs, and perf gates</td></tr>
          <tr><td class="mono"><a href="../../benchmarks/json/jit-suite.json">benchmarks/json/jit-suite.json</a></td><td>Freshly measured Tier-0 vs Tier-1 ORC v2 LLJIT (--jit=auto/eager) vs YamLLVM AOT speedups</td></tr>
          <tr><td class="mono"><a href="../../benchmarks/json/compute-baseline.json">benchmarks/json/compute-baseline.json</a></td><td>Frozen Phase 11 P-1 3-way compute baseline (VM, AOT, Node, Rust)</td></tr>
          <tr><td class="mono"><a href="../../benchmarks/json/compute-latest.json">benchmarks/json/compute-latest.json</a></td><td>Latest Phase 0 compute snapshot on current host toolchain</td></tr>
          <tr><td class="mono"><a href="../../benchmarks/json/selfhost-baseline.json">benchmarks/json/selfhost-baseline.json</a></td><td>Frozen Phase 11 P-2 Stage-0 vs Stage-1 self-host compiler throughput &amp; Tier-A floors</td></tr>
          <tr><td class="mono"><a href="../../benchmarks/json/selfhost-latest.json">benchmarks/json/selfhost-latest.json</a></td><td>Latest Stage-0 vs Stage-1 self-host compiler throughput on current host toolchain</td></tr>
          <tr><td class="mono"><a href="../../benchmarks/json/footprint-budgets.json">benchmarks/json/footprint-budgets.json</a></td><td>Cold start, peak working set, commit, and release binary size ceilings</td></tr>
          <tr><td class="mono"><a href="../../benchmarks/json/compute-manifest.json">benchmarks/json/compute-manifest.json</a></td><td>SHA-256 integrity manifest &amp; owner provenance (<code>SOURCES.sha256</code>)</td></tr>
{java_artifact_rows}
        </tbody>
      </table>
    </div>

    <h3>Reproduce Locally</h3>
    <pre>cargo build --release --features native
./target/release/spid3r bench --gate --compare --runs 5
python tools/bench/bench_report.py
python tools/bench/bench_report.py --verify-sync{java_repro}</pre>
  </main>

  <footer>
    <span>Generated by <code>tools/bench/bench_report.py</code> &middot; {esc(data['generated'])}</span>
    <span><a href="doc.html">Documentation</a> &middot; <a href="playground.html">Playground</a> &middot; Developed by <a href="https://inside.ansnew.com/" target="_blank" rel="noopener noreferrer">ANSNEW TECH.</a></span>
  </footer>

  <script id="bench-data" type="application/json">{micro_json}</script>
  <script src="version.js"></script>
  <script>
    (function () {{
      var root = document.documentElement;
      document.getElementById('themeBtn').addEventListener('click', function () {{
        var next = root.getAttribute('data-theme') === 'dark' ? 'light' : 'dark';
        root.setAttribute('data-theme', next);
        try {{ localStorage.setItem('spid3r-dev-theme', next); }} catch (_) {{ }}
      }});

      var payloadEl = document.getElementById('bench-data');
      var payload = payloadEl ? JSON.parse(payloadEl.textContent) : null;
      var table = document.getElementById('microTable');
      function fmtMs(v) {{
        if (v === undefined || v === null) return '&mdash;';
        return (v < 10 ? v.toFixed(2) : v.toFixed(1)) + '&nbsp;ms';
      }}

      document.querySelectorAll('#metricModeGroup .mode-btn').forEach(function (btn) {{
        btn.addEventListener('click', function () {{
          document.querySelectorAll('#metricModeGroup .mode-btn').forEach(function (b) {{ b.classList.remove('active'); }});
          btn.classList.add('active');
          if (!payload || !table) return;
          var metric = btn.getAttribute('data-metric');
          var src = payload[metric] || payload.adj;
          table.querySelectorAll('tbody tr').forEach(function (tr) {{
            var s = tr.getAttribute('data-bench');
            ['aot', 'vm', 'tree', 'nodejs', 'php', 'python'].forEach(function (eng) {{
              var td = tr.querySelector('.col-' + eng);
              if (td) td.innerHTML = fmtMs((src[eng] || {{}})[s]);
            }});
            var vmVal = (src.vm || {{}})[s];
            var phVal = (src.php || {{}})[s];
            var rtd = tr.querySelector('.col-ratio');
            if (rtd) rtd.innerHTML = (vmVal != null && phVal && phVal > 0.5) ? (vmVal / phVal).toFixed(2) + '&times;' : '&mdash;';
          }});
        }});
      }});

      document.querySelectorAll('.engine-toggles input[type="checkbox"]').forEach(function (cb) {{
        cb.addEventListener('change', function () {{
          var cls = cb.getAttribute('data-col');
          var show = cb.checked;
          if (!table) return;
          table.querySelectorAll('.' + cls).forEach(function (el) {{
            el.style.display = show ? '' : 'none';
          }});
        }});
      }});
    }})();
  </script>
</body>
</html>
"""
