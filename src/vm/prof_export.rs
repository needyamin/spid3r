//! Built-in CPU, Allocation & YamGC Pause Flamegraph Profiler exporters (Phase 5, DX-01 `p5_2`).
//!
//! Emits:
//! - Folded stack samples (`func1;func2 <samples>`)
//! - Standalone interactive HTML/SVG flamegraph (zero CDN, zero external crates)
//! - Chrome DevTools / Perfetto / Speedscope Trace Event JSON (`traceEvents`)
//!
//! Zero external crates, zero `unsafe`.

use std::collections::BTreeMap;

/// One recorded call-frame span or GC event for Chrome Trace JSON export.
#[derive(Clone, Debug)]
pub struct ProfTraceEvent {
    pub name: String,
    pub cat: &'static str,
    pub ts_us: u64,
    pub dur_us: u64,
    pub self_insts: u64,
}

/// Self-contained snapshot emitted after a profiled VM or AOT run.
#[derive(Clone, Debug, Default)]
pub struct ProfSnapshot {
    pub engine: String,
    pub script: String,
    pub total_insts: u64,
    pub wall_us: u64,
    /// `(semicolon_stack, self_insts, self_us)`
    pub folded: Vec<(String, u64, u64)>,
    /// `(func_name, calls, self_insts, incl_insts, self_us)`
    pub funcs: Vec<(String, u64, u64, u64, u64)>,
    /// `(file, line, alloc_count)` sorted descending by count
    pub line_allocs: Vec<(String, u32, u64)>,
    pub trace_events: Vec<ProfTraceEvent>,
    pub gc_minor_delta: usize,
    pub gc_full_delta: usize,
    pub gc_minor_us: u64,
    pub gc_full_us: u64,
    pub gc_total_us: u64,
    pub gc_share_pct: f64,
    pub gc_max_minor_us: u64,
    pub gc_max_full_us: u64,
    pub gc_live_cells: usize,
}

fn json_esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn html_esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Emit standard Brendan-Gregg folded stack format (`a;b;c <weight>\n`).
pub fn render_folded(snap: &ProfSnapshot) -> String {
    let mut out = String::new();
    for (stack, insts, us) in &snap.folded {
        let weight = if *insts > 0 { *insts } else { (*us).max(1) };
        out.push_str(&format!("{} {}\n", stack, weight));
    }
    out
}

/// Emit Chrome DevTools / Perfetto / Speedscope Trace Event JSON (`traceEvents`).
pub fn render_chrome_trace_json(snap: &ProfSnapshot) -> String {
    let mut events: Vec<String> = Vec::with_capacity(snap.trace_events.len() + 8);
    // Process/Thread metadata
    events.push(format!(
        "{{\"name\":\"process_name\",\"ph\":\"M\",\"pid\":1,\"tid\":1,\"args\":{{\"name\":{}}}}}",
        json_esc(&format!("spid3r ({})", snap.engine))
    ));
    events.push(
        "{\"name\":\"thread_name\",\"ph\":\"M\",\"pid\":1,\"tid\":1,\"args\":{\"name\":\"main\"}}"
            .to_string(),
    );
    for ev in &snap.trace_events {
        events.push(format!(
            "{{\"name\":{},\"cat\":{},\"ph\":\"X\",\"ts\":{},\"dur\":{},\"pid\":1,\"tid\":1,\"args\":{{\"self_insts\":{}}}}}",
            json_esc(&ev.name),
            json_esc(ev.cat),
            ev.ts_us,
            ev.dur_us.max(1),
            ev.self_insts
        ));
    }
    // YamGC pause telemetry event
    if snap.gc_minor_delta > 0 || snap.gc_full_delta > 0 {
        events.push(format!(
            "{{\"name\":\"YamGC summary\",\"cat\":\"gc\",\"ph\":\"i\",\"s\":\"g\",\"ts\":{},\"pid\":1,\"tid\":1,\"args\":{{\"minor_collections\":{},\"full_collections\":{},\"minor_us\":{},\"full_us\":{},\"total_us\":{},\"share_pct\":{:.2},\"max_minor_us\":{},\"max_full_us\":{},\"live_cells\":{}}}}}",
            snap.wall_us,
            snap.gc_minor_delta,
            snap.gc_full_delta,
            snap.gc_minor_us,
            snap.gc_full_us,
            snap.gc_total_us,
            snap.gc_share_pct,
            snap.gc_max_minor_us,
            snap.gc_max_full_us,
            snap.gc_live_cells
        ));
    }
    // Allocation hotspot counters
    for (idx, (file, line, count)) in snap.line_allocs.iter().take(50).enumerate() {
        events.push(format!(
            "{{\"name\":\"alloc_hotspot\",\"cat\":\"alloc\",\"ph\":\"C\",\"ts\":{},\"pid\":1,\"tid\":1,\"args\":{{\"loc\":{},\"allocs\":{}}}}}",
            idx as u64,
            json_esc(&format!("{}:{}", file, line)),
            count
        ));
    }
    let folded_arr: Vec<String> = snap
        .folded
        .iter()
        .map(|(s, i, us)| {
            format!(
                "{{\"stack\":{},\"self_insts\":{},\"self_us\":{}}}",
                json_esc(s),
                i,
                us
            )
        })
        .collect();
    format!(
        "{{\"displayTimeUnit\":\"ms\",\"traceEvents\":[{}],\"spid3r\":{{\"engine\":{},\"script\":{},\"total_insts\":{},\"wall_us\":{},\"gc\":{{\"minor\":{},\"full\":{},\"minor_us\":{},\"full_us\":{},\"total_us\":{},\"share_pct\":{:.2},\"max_minor_us\":{},\"max_full_us\":{},\"live_cells\":{}}},\"folded\":[{}]}}}}",
        events.join(","),
        json_esc(&snap.engine),
        json_esc(&snap.script),
        snap.total_insts,
        snap.wall_us,
        snap.gc_minor_delta,
        snap.gc_full_delta,
        snap.gc_minor_us,
        snap.gc_full_us,
        snap.gc_total_us,
        snap.gc_share_pct,
        snap.gc_max_minor_us,
        snap.gc_max_full_us,
        snap.gc_live_cells,
        folded_arr.join(",")
    )
}

#[derive(Default)]
struct FlameNode {
    self_weight: u64,
    total_weight: u64,
    self_us: u64,
    children: BTreeMap<String, FlameNode>,
}

impl FlameNode {
    fn insert(&mut self, path: &[&str], weight: u64, us: u64) {
        self.total_weight = self.total_weight.saturating_add(weight);
        if let Some((&head, rest)) = path.split_first() {
            let child = self.children.entry(head.to_string()).or_default();
            child.insert(rest, weight, us);
        } else {
            self.self_weight = self.self_weight.saturating_add(weight);
            self.self_us = self.self_us.saturating_add(us);
        }
    }

    fn max_depth(&self) -> usize {
        self.children
            .values()
            .map(|c| 1 + c.max_depth())
            .max()
            .unwrap_or(0)
    }
}

fn frame_color(name: &str) -> String {
    let mut h = 2166136261u32;
    for b in name.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(16777619);
    }
    let r = 205 + (h % 45);
    let g = 80 + ((h >> 8) % 130);
    let b = 45 + ((h >> 16) % 55);
    format!("rgb({},{},{})", r, g, b)
}

/// Emit a standalone interactive HTML + inline SVG flamegraph with hover
/// tooltips, search filter, function breakdown, per-line allocation hotspots,
/// and YamGC pause telemetry.
pub fn render_flamegraph_html(snap: &ProfSnapshot) -> String {
    let mut root = FlameNode::default();
    for (stack, insts, us) in &snap.folded {
        let w = if *insts > 0 { *insts } else { (*us).max(1) };
        let parts: Vec<&str> = stack.split(';').filter(|s| !s.is_empty()).collect();
        if !parts.is_empty() {
            root.insert(&parts, w, *us);
        }
    }
    if root.total_weight == 0 {
        let w = snap.total_insts.max(snap.wall_us).max(1);
        root.insert(&["<root>"], w, snap.wall_us);
    }
    let total_w = root.total_weight.max(1) as f64;
    let depth = root.max_depth().max(1);
    let row_h = 22usize;
    let svg_w = 1160.0f64;
    let svg_h = (depth + 2) * row_h + 24;

    let mut rects = String::new();
    #[allow(clippy::too_many_arguments)]
    fn emit_node(
        name: &str,
        node: &FlameNode,
        level: usize,
        x: f64,
        scale: f64,
        total_w: f64,
        svg_h: usize,
        row_h: usize,
        out: &mut String,
    ) {
        let w = (node.total_weight as f64) * scale;
        if w < 0.8 {
            return;
        }
        let y = svg_h.saturating_sub((level + 1) * row_h + 12);
        let pct = 100.0 * (node.total_weight as f64) / total_w;
        let fill = frame_color(name);
        let tip = format!(
            "{} — {:.1}% ({} samples, {:.3} ms self)",
            name,
            pct,
            node.total_weight,
            (node.self_us as f64) / 1000.0
        );
        let max_chars = ((w - 8.0) / 7.0).floor().max(0.0) as usize;
        let label = if max_chars >= 3 {
            if name.len() <= max_chars {
                name.to_string()
            } else {
                format!("{}…", &name[..max_chars.saturating_sub(1)])
            }
        } else {
            String::new()
        };
        out.push_str(&format!(
            "<g class=\"fg-frame\" data-name=\"{dn}\" data-tip=\"{tip}\">\
             <rect x=\"{x:.2}\" y=\"{y}\" width=\"{w:.2}\" height=\"{rh}\" rx=\"2\" fill=\"{fill}\" stroke=\"#0f172a\" stroke-width=\"0.6\"/>\
             <text x=\"{tx:.2}\" y=\"{ty}\" fill=\"#0b0f17\" font-size=\"11\" font-family=\"ui-monospace,monospace\">{lbl}</text>\
             </g>\n",
            dn = html_esc(&name.to_ascii_lowercase()),
            tip = html_esc(&tip),
            x = x,
            y = y,
            w = w,
            rh = row_h - 2,
            fill = fill,
            tx = x + 4.0,
            ty = y + 14,
            lbl = html_esc(&label),
        ));
        let mut child_x = x;
        for (cname, child) in &node.children {
            let cw = (child.total_weight as f64) * scale;
            emit_node(
                cname,
                child,
                level + 1,
                child_x,
                scale,
                total_w,
                svg_h,
                row_h,
                out,
            );
            child_x += cw;
        }
    }

    let scale = svg_w / total_w;
    emit_node(
        "all", &root, 0, 0.0, scale, total_w, svg_h, row_h, &mut rects,
    );

    let mut fn_rows = String::new();
    let denom = snap.total_insts.max(1) as f64;
    for (name, calls, self_i, incl_i, self_us) in snap.funcs.iter().take(40) {
        fn_rows.push_str(&format!(
            "<tr><td><code>{}</code></td><td>{}</td><td>{}</td><td>{:.1}%</td><td>{}</td><td>{:.3} ms</td></tr>\n",
            html_esc(name),
            calls,
            self_i,
            100.0 * (*self_i as f64) / denom,
            incl_i,
            (*self_us as f64) / 1000.0
        ));
    }

    let mut alloc_rows = String::new();
    for (file, line, cnt) in snap.line_allocs.iter().take(30) {
        alloc_rows.push_str(&format!(
            "<tr><td><code>{}:{}</code></td><td>{}</td></tr>\n",
            html_esc(file),
            line,
            cnt
        ));
    }
    if alloc_rows.is_empty() {
        alloc_rows
            .push_str("<tr><td colspan=\"2\">No container/closure allocations recorded.</td></tr>");
    }

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Spid3r Flamegraph — {script}</title>
<style>
  body {{ margin: 0; padding: 24px; background: #0b0f17; color: #e2e8f0; font: 14px/1.5 system-ui,-apple-system,sans-serif; }}
  h1 {{ margin: 0 0 8px; color: #38bdf8; font-size: 1.35rem; }}
  .meta {{ display: flex; flex-wrap: wrap; gap: 12px; margin-bottom: 16px; }}
  .pill {{ background: #161f30; border: 1px solid #26344d; border-radius: 6px; padding: 6px 12px; font-size: 13px; }}
  .controls {{ display: flex; gap: 10px; align-items: center; margin-bottom: 12px; }}
  input {{ background: #0f172a; border: 1px solid #334155; color: #f8fafc; padding: 6px 10px; border-radius: 6px; width: 280px; }}
  #tip {{ min-height: 20px; color: #facc15; font-family: ui-monospace,monospace; font-size: 12.5px; margin-bottom: 8px; }}
  .svg-wrap {{ overflow-x: auto; background: #05080e; border: 1px solid #1e293b; border-radius: 8px; padding: 12px; }}
  .fg-frame {{ cursor: pointer; }}
  .fg-frame.dim rect {{ opacity: 0.25; }}
  .fg-frame.hit rect {{ stroke: #38bdf8; stroke-width: 1.6; }}
  .grid {{ display: grid; grid-template-columns: 2fr 1fr; gap: 16px; margin-top: 20px; }}
  table {{ width: 100%; border-collapse: collapse; background: #0f172a; border: 1px solid #1e293b; border-radius: 8px; overflow: hidden; }}
  th, td {{ padding: 6px 10px; border-bottom: 1px solid #1e293b; text-align: left; font-size: 12.5px; }}
  th {{ background: #162033; color: #94a3b8; }}
  @media (max-width: 900px) {{ .grid {{ grid-template-columns: 1fr; }} }}
</style>
</head>
<body>
<h1>Spid3r Profiler Flamegraph — {script}</h1>
<div class="meta">
  <div class="pill"><b>Engine:</b> {engine}</div>
  <div class="pill"><b>Wall:</b> {wall_ms:.3} ms</div>
  <div class="pill"><b>Instructions:</b> {insts}</div>
  <div class="pill"><b>YamGC:</b> {gc_min} minor ({gc_min_tot} us, max {gc_min_us} us) · {gc_full} full ({gc_full_tot} us, max {gc_full_us} us) · {gc_tot} us ({gc_pct:.1}% of wall) · {gc_live} live cells</div>
</div>
<div class="controls">
  <input id="q" type="search" placeholder="Filter function name...">
  <span id="tip">Hover any frame to inspect wall/self time and sample share.</span>
</div>
<div class="svg-wrap">
  <svg width="{svg_w}" height="{svg_h}" viewBox="0 0 {svg_w} {svg_h}" xmlns="http://www.w3.org/2000/svg">
{rects}
  </svg>
</div>
<div class="grid">
  <div>
    <h3>Top Functions (Self Time)</h3>
    <table><thead><tr><th>Function</th><th>Calls</th><th>Self Insts</th><th>Share</th><th>Incl Insts</th><th>Self Time</th></tr></thead><tbody>
{fn_rows}
    </tbody></table>
  </div>
  <div>
    <h3>Container / Closure Allocations by Line</h3>
    <table><thead><tr><th>Location</th><th>Allocs</th></tr></thead><tbody>
{alloc_rows}
    </tbody></table>
  </div>
</div>
<script>
(function(){{
  var tip = document.getElementById('tip');
  var frames = document.querySelectorAll('.fg-frame');
  frames.forEach(function(g){{
    g.addEventListener('mouseenter', function(){{ tip.textContent = g.getAttribute('data-tip'); }});
  }});
  document.getElementById('q').addEventListener('input', function(e){{
    var q = e.target.value.trim().toLowerCase();
    frames.forEach(function(g){{
      g.classList.remove('dim','hit');
      if (!q) return;
      var n = g.getAttribute('data-name') || '';
      g.classList.add(n.indexOf(q) >= 0 ? 'hit' : 'dim');
    }});
  }});
}})();
</script>
</body>
</html>"#,
        script = html_esc(&snap.script),
        engine = html_esc(&snap.engine),
        wall_ms = (snap.wall_us as f64) / 1000.0,
        insts = snap.total_insts,
        gc_min = snap.gc_minor_delta,
        gc_min_tot = snap.gc_minor_us,
        gc_min_us = snap.gc_max_minor_us,
        gc_full = snap.gc_full_delta,
        gc_full_tot = snap.gc_full_us,
        gc_full_us = snap.gc_max_full_us,
        gc_tot = snap.gc_total_us,
        gc_pct = snap.gc_share_pct,
        gc_live = snap.gc_live_cells,
        svg_w = svg_w as usize,
        svg_h = svg_h,
        rects = rects,
        fn_rows = fn_rows,
        alloc_rows = alloc_rows,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_folded_chrome_json_and_interactive_svg_flamegraph() {
        let snap = ProfSnapshot {
            engine: "vm".to_string(),
            script: "demo.matrix".to_string(),
            total_insts: 1000,
            wall_us: 2500,
            folded: vec![
                ("<script>;main".to_string(), 200, 500),
                ("<script>;main;work".to_string(), 800, 2000),
            ],
            funcs: vec![
                ("work".to_string(), 10, 800, 800, 2000),
                ("main".to_string(), 1, 200, 1000, 500),
            ],
            line_allocs: vec![("demo.matrix".to_string(), 12, 40)],
            trace_events: vec![ProfTraceEvent {
                name: "work".to_string(),
                cat: "vm",
                ts_us: 100,
                dur_us: 2000,
                self_insts: 800,
            }],
            gc_minor_delta: 2,
            gc_full_delta: 1,
            gc_minor_us: 200,
            gc_full_us: 450,
            gc_total_us: 650,
            gc_share_pct: 26.0,
            gc_max_minor_us: 120,
            gc_max_full_us: 450,
            gc_live_cells: 15,
        };
        let folded = render_folded(&snap);
        assert!(folded.contains("<script>;main;work 800\n"));

        let json = render_chrome_trace_json(&snap);
        assert!(json.contains("\"traceEvents\":["));
        assert!(json.contains("\"YamGC summary\""));
        assert!(json.contains("\"alloc_hotspot\""));
        // Verify JSON parses cleanly with Spid3r's own JSON parser.
        assert!(crate::stdlib::json_parse_text(&json).is_ok(), "{json}");

        let html = render_flamegraph_html(&snap);
        assert!(html.contains("<svg "));
        assert!(html.contains("demo.matrix:12"));
        assert!(html.contains("YamGC:"));
    }
}
