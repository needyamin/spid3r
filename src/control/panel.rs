//! The `spid3r-control` desktop panel (feature `gui`).
//!
//! A tao/wry window over the same op layer the CLI uses ([`super::ops`]).
//! Deliberately NOT the `spid3r gui` program machinery: the panel is a fixed
//! native surface and never runs `.matrix` source in-process. Language
//! actions (run/check/build/…) go through [`super::lang`], which launches the
//! real `spid3r` binary as a child process, so a faulty program cannot crash
//! the panel. Its IPC surface is a closed set of ops.
//!
//! Protocol: the page calls `window.spid3r.emit(json)` where json is
//! `{op, id, params}`; the Rust side dispatches through
//! [`super::ops::dispatch`] and replies with
//! `window.__spid3rReply(id, {ok, data|error})`.
//!
//! Layout contract: fluid from compact (`720×520`) up to maximized/ultrawide
//! monitors — every grid, split pane, and full-height panel adapts cleanly.

use std::borrow::Cow;
#[cfg(target_os = "windows")]
use std::path::PathBuf;

use tao::event_loop::{ControlFlow, EventLoopBuilder};
use wry::http::Response as HttpResponse;

use super::ops;

/// Wakes the event loop when the page posts an op.
pub enum Msg {
    Op(String),
    Reply(String),
}

const INIT_SCRIPT: &str = r#"window.spid3r = {
  emit: function (json) {
    try { window.ipc.postMessage(json); } catch (e) {}
  }
};"#;

/// Fully fluid, icon-first Spid3r Control Panel matching `spkm` Package Manager.
/// Single file, zero external assets; `##` closes the raw string because CSS uses `#`.
const CONTROL_PAGE: &str = r##"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Spid3r Control Panel</title>
<style>
  :root {
    --bg: #f6f8fa;
    --surface: #ffffff;
    --surface-2: #f0f4f8;
    --line: #d8dee4;
    --line-soft: #eaeef2;
    --ink: #1f2328;
    --muted: #57606a;
    --dim: #6e7781;
    --accent: #1a7f4b;
    --accent-hover: #15693d;
    --accent-soft: #dafbe1;
    --accent-line: #aceebb;
    --blue: #0969da;
    --blue-hover: #0757b8;
    --blue-soft: #ddf4ff;
    --blue-line: #9cd1ff;
    --warn: #9a6700;
    --warn-soft: #fff8c5;
    --warn-line: #d4a72c;
    --bad: #cf222e;
    --bad-soft: #ffebe9;
    --bad-line: #ff8182;
    --danger-hover: #ffd8d5;
    --purple: #6639ba;
    --purple-soft: #fbefff;
    --purple-line: #d8b9ff;
    --hero-green: linear-gradient(135deg, #ffffff 0%, #f2fbf6 100%);
    --hero-blue: linear-gradient(135deg, #ffffff 0%, #f2f8ff 100%);
    --hero-amber: linear-gradient(135deg, #ffffff 0%, #fffbef 100%);
    --hero-slate: linear-gradient(135deg, #ffffff 0%, #f4f6f9 100%);
    --card-head-bg: linear-gradient(180deg, #fbfcfd, #f4f7fa);
    --stat-bg: rgba(255, 255, 255, .82);
    --console-bg: #f8fafb;
    --editor-bg: #fcfdfd;
    --gutter-bg: #f3f6f9;
    --gutter-ink: #8c959f;
    --btn-ghost-hover: #e9eef4;
    --scroll-thumb: #cfd7df;
    --scroll-thumb-hover: #aeb8c2;
    --switch-off: #c5cfd8;
    --modal-backdrop: rgba(31, 35, 40, .42);
    --emblem-pm: linear-gradient(135deg, #dafbe1, #bfeecb);
    --emblem-sh: linear-gradient(135deg, #ddf4ff, #c2e5ff);
    --emblem-amber: linear-gradient(135deg, #fff8c5, #fce89a);
    --emblem-slate: linear-gradient(135deg, #eef2f6, #dfe6ee);
    --mono: 'Cascadia Code', Consolas, ui-monospace, monospace;
    --sans: 'Segoe UI', system-ui, -apple-system, sans-serif;
    --radius: 10px;
    --radius-lg: 12px;
    --shadow: 0 1px 2px rgba(31, 35, 40, .05);
    --shadow-hover: 0 4px 12px rgba(31, 35, 40, .07);
    color-scheme: light;
  }

  [data-theme="dark"] {
    --bg: #0d1117;
    --surface: #161b22;
    --surface-2: #1f2630;
    --line: #30363d;
    --line-soft: #21262d;
    --ink: #e6edf3;
    --muted: #9198a1;
    --dim: #7d8590;
    --accent: #3fb950;
    --accent-hover: #2ea043;
    --accent-soft: rgba(63, 185, 80, .15);
    --accent-line: rgba(63, 185, 80, .4);
    --blue: #58a6ff;
    --blue-hover: #388bfd;
    --blue-soft: rgba(56, 139, 253, .15);
    --blue-line: rgba(56, 139, 253, .42);
    --warn: #d29922;
    --warn-soft: rgba(210, 153, 34, .16);
    --warn-line: rgba(210, 153, 34, .44);
    --bad: #f85149;
    --bad-soft: rgba(248, 81, 73, .15);
    --bad-line: rgba(248, 81, 73, .42);
    --danger-hover: rgba(248, 81, 73, .26);
    --purple: #bc8cff;
    --purple-soft: rgba(188, 140, 255, .15);
    --purple-line: rgba(188, 140, 255, .4);
    --hero-green: linear-gradient(135deg, #161b22 0%, #13221a 100%);
    --hero-blue: linear-gradient(135deg, #161b22 0%, #131e2e 100%);
    --hero-amber: linear-gradient(135deg, #161b22 0%, #241e12 100%);
    --hero-slate: linear-gradient(135deg, #161b22 0%, #1b222c 100%);
    --card-head-bg: linear-gradient(180deg, #1b2129, #161b22);
    --stat-bg: rgba(13, 17, 23, .55);
    --console-bg: #0f141a;
    --editor-bg: #0f141a;
    --gutter-bg: #131920;
    --gutter-ink: #656d76;
    --btn-ghost-hover: #262e39;
    --scroll-thumb: #3b4450;
    --scroll-thumb-hover: #546070;
    --switch-off: #3c4652;
    --modal-backdrop: rgba(1, 4, 9, .68);
    --emblem-pm: linear-gradient(135deg, rgba(63, 185, 80, .24), rgba(63, 185, 80, .12));
    --emblem-sh: linear-gradient(135deg, rgba(56, 139, 253, .24), rgba(56, 139, 253, .12));
    --emblem-amber: linear-gradient(135deg, rgba(210, 153, 34, .25), rgba(210, 153, 34, .12));
    --emblem-slate: linear-gradient(135deg, rgba(145, 152, 161, .2), rgba(145, 152, 161, .1));
    --shadow: 0 1px 2px rgba(1, 4, 9, .35);
    --shadow-hover: 0 6px 18px rgba(1, 4, 9, .45);
    color-scheme: dark;
  }

  * { box-sizing: border-box; }
  html, body { height: 100%; width: 100%; margin: 0; overflow: hidden; }
  body {
    font: 13.5px/1.45 var(--sans);
    background: var(--bg);
    color: var(--ink);
    display: flex;
    -webkit-user-select: none;
    user-select: none;
  }
  input, textarea, pre, code, .selectable { -webkit-user-select: text; user-select: text; }

  ::-webkit-scrollbar { width: 8px; height: 8px; }
  ::-webkit-scrollbar-track { background: transparent; }
  ::-webkit-scrollbar-thumb { background: var(--scroll-thumb); border-radius: 99px; }
  ::-webkit-scrollbar-thumb:hover { background: var(--scroll-thumb-hover); }

  /* ---------------------------------------------------------------- Sidebar */
  nav {
    width: clamp(202px, 16vw, 232px);
    min-width: 196px;
    background: var(--surface);
    border-right: 1px solid var(--line);
    display: flex;
    flex-direction: column;
    padding: 14px 10px 12px;
    gap: 3px;
    flex-shrink: 0;
  }
  .brand {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 4px 10px 14px;
    margin-bottom: 6px;
    border-bottom: 1px solid var(--line-soft);
  }
  .brand-mark {
    width: 34px;
    height: 34px;
    border-radius: 9px;
    background: linear-gradient(135deg, #1a7f4b, #0f6d3d);
    color: #fff;
    display: flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
    box-shadow: 0 2px 6px rgba(26, 127, 75, .28);
  }
  .brand-text strong { display: block; font: 700 15px/1.1 var(--mono); color: var(--ink); }
  .brand-text small { display: block; color: var(--muted); font-size: 11px; margin-top: 2px; }

  .nav-sep {
    font: 700 10px/1 var(--mono);
    text-transform: uppercase;
    letter-spacing: .08em;
    color: var(--dim);
    padding: 10px 10px 5px;
  }
  nav button[data-tab] {
    position: relative;
    display: flex;
    align-items: center;
    gap: 10px;
    width: 100%;
    text-align: left;
    padding: 9px 11px;
    border: 1px solid transparent;
    border-radius: 8px;
    background: none;
    cursor: pointer;
    font: 600 13px/1.15 var(--sans);
    color: var(--muted);
    transition: background .12s, color .12s, border-color .12s;
  }
  nav button[data-tab] svg { width: 17px; height: 17px; flex-shrink: 0; }
  nav button[data-tab]:hover { background: var(--bg); color: var(--ink); }
  nav button[data-tab].on {
    background: var(--accent-soft);
    border-color: var(--accent-line);
    color: var(--accent);
    box-shadow: inset 3px 0 0 var(--accent);
  }
  .nav-label { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .nav-badge {
    margin-left: auto;
    font: 700 10.5px/1 var(--mono);
    padding: 3px 7px;
    border-radius: 99px;
    background: var(--surface-2);
    color: var(--muted);
    border: 1px solid var(--line);
    flex-shrink: 0;
  }
  .nav-badge.warn { background: var(--warn-soft); color: var(--warn); border-color: var(--warn-line); }
  .nav-badge.ok { background: var(--accent-soft); color: var(--accent); border-color: var(--accent-line); }

  .nav-tools {
    margin-top: auto;
    padding-top: 12px;
    border-top: 1px solid var(--line-soft);
    display: flex;
    flex-direction: column;
    gap: 7px;
  }
  .nav-tool-btn {
    display: flex;
    align-items: center;
    gap: 9px;
    width: 100%;
    text-align: left;
    padding: 9px 11px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: var(--bg);
    cursor: pointer;
    font: 600 12.5px/1.15 var(--sans);
    color: var(--ink);
    transition: background .12s, border-color .12s, color .12s;
  }
  .nav-tool-btn svg { width: 16px; height: 16px; flex-shrink: 0; }
  .nav-tool-btn.pm svg { color: var(--accent); }
  .nav-tool-btn.sh svg { color: var(--blue); }
  .nav-tool-btn.pm:hover { background: var(--accent-soft); border-color: var(--accent-line); color: var(--accent); }
  .nav-tool-btn.sh:hover { background: var(--blue-soft); border-color: var(--blue-line); color: var(--blue); }

  /* ---------------------------------------------------------- Shell & Topbar */
  .shell { flex: 1; display: flex; flex-direction: column; min-width: 0; height: 100%; }
  .topbar {
    height: 52px;
    min-height: 52px;
    background: var(--surface);
    border-bottom: 1px solid var(--line);
    padding: 0 clamp(14px, 2vw, 24px);
    display: flex;
    align-items: center;
    gap: 8px;
    flex-shrink: 0;
  }
  .topbar-icon {
    width: 28px;
    height: 28px;
    border-radius: 7px;
    background: var(--accent-soft);
    border: 1px solid var(--accent-line);
    color: var(--accent);
    display: flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }
  .topbar-title { font: 700 15px/1 var(--sans); color: var(--ink); white-space: nowrap; }
  .grow { flex: 1; min-width: 0; }

  main {
    flex: 1;
    overflow-y: auto;
    padding: clamp(14px, 2vw, 22px);
    min-width: 0;
    display: flex;
    flex-direction: column;
  }
  .page {
    width: 100%;
    flex: 1;
    display: flex;
    flex-direction: column;
    gap: 14px;
    min-height: 0;
  }
  .hidden { display: none !important; }

  /* ----------------------------------------------------------------- Badges */
  .tag {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    font: 600 11px/1.2 var(--mono);
    padding: 3px 8px;
    border-radius: 99px;
    border: 1px solid var(--line);
    background: var(--surface-2);
    color: var(--muted);
    white-space: nowrap;
  }
  .tag.ok { color: var(--accent); border-color: var(--accent-line); background: var(--accent-soft); }
  .tag.warn { color: var(--warn); border-color: var(--warn-line); background: var(--warn-soft); }
  .tag.bad { color: var(--bad); border-color: var(--bad-line); background: var(--bad-soft); }
  .tag.blue { color: var(--blue); border-color: var(--blue-line); background: var(--blue-soft); }
  .tag.purple { color: var(--purple); border-color: var(--purple-line); background: var(--purple-soft); }
  .dot { width: 7px; height: 7px; border-radius: 50%; background: currentColor; flex-shrink: 0; }

  /* ----------------------------------------------------------- Cards & Heros */
  .card {
    background: var(--surface);
    border: 1px solid var(--line);
    border-radius: var(--radius);
    padding: 15px 18px;
    box-shadow: var(--shadow);
  }
  .card-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding-bottom: 10px;
    margin-bottom: 12px;
    border-bottom: 1px solid var(--line-soft);
    flex-wrap: wrap;
  }
  .card-head-l { display: flex; align-items: center; gap: 8px; min-width: 0; }
  .card-head-l svg { width: 16px; height: 16px; color: var(--accent); flex-shrink: 0; }
  .card-head h2 { margin: 0; font: 700 14px/1.2 var(--sans); white-space: nowrap; }

  /* Unified Section Hero (used across all 5 tabs) */
  .hero-card {
    display: flex;
    align-items: center;
    gap: 16px;
    flex-wrap: wrap;
    padding: 16px 20px;
    background: var(--hero-green);
    border: 1px solid var(--line);
    border-radius: var(--radius-lg);
    box-shadow: var(--shadow);
  }
  .hero-card.cfg-hero { background: var(--hero-blue); }
  .hero-card.safety-hero-card { background: var(--hero-amber); }
  .hero-card.safety-hero-card.all-safe { background: var(--hero-green); border-color: var(--accent-line); }
  .hero-card.safety-hero-card.some-open { border-color: var(--warn-line); }
  .hero-card.log-hero { background: var(--hero-slate); }
  .hero-ico {
    width: 46px;
    height: 46px;
    border-radius: 12px;
    display: flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }
  .hero-ico svg { width: 23px; height: 23px; }
  .hero-ico.green { background: var(--emblem-pm); border: 1px solid var(--accent-line); color: var(--accent); }
  .hero-ico.blue { background: var(--emblem-sh); border: 1px solid var(--blue-line); color: var(--blue); }
  .hero-ico.amber { background: var(--emblem-amber); border: 1px solid var(--warn-line); color: var(--warn); }
  .hero-ico.slate { background: var(--emblem-slate); border: 1px solid var(--line); color: var(--ink); }
  .hero-main { flex: 1 1 240px; min-width: 0; }
  .hero-title {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    font: 700 16px/1.2 var(--sans);
    color: var(--ink);
  }
  .hero-sub {
    font: 12px/1.45 var(--mono);
    color: var(--muted);
    margin-top: 4px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    max-width: 100%;
  }
  .hero-stats { display: flex; align-items: center; gap: 8px; margin-left: auto; flex-wrap: wrap; }
  .hero-stat {
    min-width: 84px;
    padding: 8px 12px;
    border-radius: 9px;
    background: var(--stat-bg);
    border: 1px solid var(--line-soft);
    text-align: center;
  }
  .hero-stat b {
    display: block;
    font: 700 13.5px/1.25 var(--mono);
    color: var(--ink);
    white-space: nowrap;
  }
  .hero-stat span {
    display: block;
    margin-top: 2px;
    font: 700 9.5px/1.2 var(--mono);
    text-transform: uppercase;
    letter-spacing: .07em;
    color: var(--dim);
  }

  /* Alert Callout Banner */
  .alert-box {
    display: flex;
    align-items: flex-start;
    gap: 12px;
    padding: 12px 15px;
    border-radius: var(--radius);
    border: 1px solid var(--warn-line);
    background: var(--warn-soft);
    color: var(--warn);
    font-size: 12.5px;
    line-height: 1.45;
  }
  .alert-box.bad { border-color: var(--bad-line); background: var(--bad-soft); color: var(--bad); }
  .alert-box svg { width: 17px; height: 17px; flex-shrink: 0; margin-top: 1px; }
  .alert-box-body { flex: 1; min-width: 0; }
  .alert-box-title { font: 700 12.5px/1.2 var(--sans); margin-bottom: 3px; }
  .alert-box-lines { font: 11.5px/1.5 var(--mono); white-space: pre-wrap; word-break: break-word; }
  .alert-box-actions { display: flex; gap: 6px; flex-shrink: 0; align-items: center; }

  /* ------------------------------------------------- Buttons, Inputs, Switch */
  button.act, button.blue-act, button.ghost, button.danger, button.pill {
    font: 600 12px/1.2 var(--mono);
    border-radius: 7px;
    cursor: pointer;
    transition: background .12s, border-color .12s, color .12s, opacity .12s;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    white-space: nowrap;
  }
  button:disabled { opacity: .55; cursor: not-allowed; }
  button svg { width: 14px; height: 14px; flex-shrink: 0; }
  button.act { background: var(--accent); color: #fff; border: 1px solid var(--accent); padding: 7px 13px; }
  button.act:hover:not(:disabled) { background: var(--accent-hover); border-color: var(--accent-hover); }
  button.blue-act { background: var(--blue); color: #fff; border: 1px solid var(--blue); padding: 7px 13px; }
  button.blue-act:hover:not(:disabled) { background: var(--blue-hover); border-color: var(--blue-hover); }
  button.ghost { background: var(--bg); color: var(--ink); border: 1px solid var(--line); padding: 6px 11px; }
  button.ghost:hover:not(:disabled) { background: var(--btn-ghost-hover); border-color: var(--dim); }
  button.danger { background: var(--bad-soft); color: var(--bad); border: 1px solid var(--bad-line); padding: 6px 11px; }
  button.danger:hover:not(:disabled) { background: var(--danger-hover); }
  button.pill {
    background: var(--surface);
    color: var(--muted);
    border: 1px solid var(--line);
    padding: 5px 11px;
    font-size: 11.5px;
    border-radius: 99px;
  }
  button.pill:hover:not(:disabled) { color: var(--ink); border-color: var(--dim); }
  button.pill.on { background: var(--accent-soft); color: var(--accent); border-color: var(--accent-line); }
  button.icon-btn {
    width: 30px;
    height: 30px;
    padding: 0;
    border-radius: 7px;
    border: 1px solid transparent;
    background: transparent;
    color: var(--muted);
    cursor: pointer;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }
  button.icon-btn:hover { background: var(--surface-2); border-color: var(--line); color: var(--ink); }
  button.icon-btn svg { width: 14px; height: 14px; }
  .btn-theme { width: 32px; height: 32px; padding: 0 !important; }

  input[type=text], input[type=number], select {
    padding: 6px 10px;
    border: 1px solid var(--line);
    border-radius: 7px;
    background: var(--surface);
    color: var(--ink);
    font: 12px/1.4 var(--mono);
    outline: none;
    min-width: 0;
    transition: border-color .12s, box-shadow .12s;
  }
  input[type=text]:focus, input[type=number]:focus, select:focus {
    border-color: var(--accent);
    box-shadow: 0 0 0 2px var(--accent-soft);
  }
  input.dirty {
    border-color: var(--warn-line) !important;
    box-shadow: 0 0 0 2px var(--warn-soft) !important;
  }

  .switch { position: relative; width: 44px; height: 24px; flex-shrink: 0; display: inline-block; }
  .switch input { opacity: 0; width: 0; height: 0; }
  .switch span {
    position: absolute;
    inset: 0;
    background: var(--switch-off);
    border-radius: 99px;
    transition: background .16s;
    cursor: pointer;
  }
  .switch span::before {
    content: "";
    position: absolute;
    width: 18px;
    height: 18px;
    left: 3px;
    top: 3px;
    background: #fff;
    border-radius: 50%;
    box-shadow: 0 1px 2px rgba(0, 0, 0, .2);
    transition: left .16s;
  }
  .switch input:checked + span { background: var(--accent); }
  .switch input:checked + span::before { left: 23px; }
  .switch.dangerous input:checked + span { background: var(--bad); }

  /* --------------------------------------------------------------- Overview */
  .kpi-grid {
    display: grid;
    grid-template-columns: repeat(4, minmax(0, 1fr));
    gap: 12px;
  }
  .kpi {
    background: var(--surface);
    border: 1px solid var(--line);
    border-radius: var(--radius);
    padding: 14px 16px;
    box-shadow: var(--shadow);
    display: flex;
    align-items: center;
    gap: 13px;
    min-width: 0;
  }
  .kpi.clickable { cursor: pointer; transition: border-color .14s, transform .1s, box-shadow .14s; }
  .kpi.clickable:hover { border-color: var(--accent-line); transform: translateY(-1px); box-shadow: var(--shadow-hover); }
  .kpi-ico {
    width: 42px;
    height: 42px;
    border-radius: 10px;
    display: flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }
  .kpi-ico.ok { background: var(--accent-soft); color: var(--accent); border: 1px solid var(--accent-line); }
  .kpi-ico.warn { background: var(--warn-soft); color: var(--warn); border: 1px solid var(--warn-line); }
  .kpi-ico.bad { background: var(--bad-soft); color: var(--bad); border: 1px solid var(--bad-line); }
  .kpi-ico.blue { background: var(--blue-soft); color: var(--blue); border: 1px solid var(--blue-line); }
  .kpi-ico svg { width: 20px; height: 20px; }
  .kpi-body { min-width: 0; flex: 1; }
  .kpi-label { font: 700 10.5px/1 var(--mono); text-transform: uppercase; letter-spacing: .06em; color: var(--dim); }
  .kpi-val {
    font: 700 16px/1.25 var(--mono);
    color: var(--ink);
    margin-top: 3px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .kpi-val.ok { color: var(--accent); }
  .kpi-val.warn { color: var(--warn); }
  .kpi-val.bad { color: var(--bad); }
  .kpi-sub { font-size: 11.5px; color: var(--muted); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; margin-top: 1px; }

  .tool-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 14px;
    align-items: stretch;
  }
  .tool-card {
    background: var(--surface);
    border: 1px solid var(--line);
    border-radius: var(--radius);
    padding: 18px 20px;
    box-shadow: var(--shadow);
    display: flex;
    align-items: flex-start;
    gap: 16px;
    height: 100%;
    transition: border-color .14s, box-shadow .14s;
  }
  .tool-card:hover { border-color: var(--dim); box-shadow: var(--shadow-hover); }
  .tool-emblem {
    width: 52px;
    height: 52px;
    border-radius: 13px;
    display: flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }
  .tool-emblem.pm { background: var(--emblem-pm); border: 1px solid var(--accent-line); color: var(--accent); }
  .tool-emblem.sh { background: var(--emblem-sh); border: 1px solid var(--blue-line); color: var(--blue); }
  .tool-emblem svg { width: 26px; height: 26px; }
  .tool-body { flex: 1; min-width: 0; display: flex; flex-direction: column; height: 100%; }
  .tool-top { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .tool-body h3 { margin: 0; font: 700 15px/1.2 var(--sans); }
  .tool-body p { margin: 5px 0 14px; font-size: 12.5px; color: var(--muted); }
  .tool-body code {
    font: 600 11.5px/1 var(--mono);
    padding: 1px 5px;
    border-radius: 4px;
    background: var(--surface-2);
    border: 1px solid var(--line-soft);
  }
  .tool-actions { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; margin-top: auto; }

  .env-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 10px 14px;
  }
  .env-row {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 9px 11px;
    border-radius: 8px;
    background: var(--bg);
    border: 1px solid var(--line-soft);
    min-width: 0;
  }
  .env-row > svg { width: 15px; height: 15px; color: var(--muted); flex-shrink: 0; }
  .env-row .eb { min-width: 0; flex: 1; }
  .env-row .ek {
    display: flex;
    align-items: center;
    gap: 6px;
    font: 700 10px/1.2 var(--mono);
    text-transform: uppercase;
    letter-spacing: .05em;
    color: var(--dim);
  }
  .env-row .ev {
    font: 12px/1.4 var(--mono);
    color: var(--ink);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    margin-top: 2px;
  }

  /* ------------------------------------------------------ Language Workbench */
  .lang-panel { padding: 14px 16px; display: flex; flex-direction: column; gap: 12px; }
  .lang-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 12px 14px;
    align-items: start;
  }
  .lang-field { display: flex; flex-direction: column; gap: 5px; min-width: 0; }
  .lang-field-wide { grid-column: 1 / -1; }
  .field-label {
    font: 700 10.5px/1 var(--mono);
    text-transform: uppercase;
    letter-spacing: .07em;
    color: var(--dim);
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .field-row { display: flex; align-items: center; gap: 6px; min-width: 0; }
  .field-row input, .field-row select, .field-row button { height: 36px; }
  .field-row input { flex: 1 1 120px; min-width: 0; }
  .field-row select { flex: 0 1 200px; }
  .lang-field-wide .field-row select { flex: 0 0 210px; }
  .lang-field-wide .field-row input { flex: 1 1 160px; }
  .cmd-hint {
    min-height: 18px;
    font-size: 11.5px;
    line-height: 1.4;
    color: var(--muted);
    display: flex;
    align-items: center;
    gap: 6px;
    margin-top: 1px;
  }
  .cmd-hint svg { width: 13px; height: 13px; color: var(--accent); flex-shrink: 0; }

  .quick-bar {
    display: flex;
    gap: 8px 10px;
    flex-wrap: wrap;
    padding-top: 12px;
    border-top: 1px solid var(--line-soft);
    align-items: center;
  }
  .quick-group { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
  .quick-label {
    font: 700 10px/1 var(--mono);
    text-transform: uppercase;
    letter-spacing: .08em;
    color: var(--dim);
    margin-right: 1px;
  }
  .quick-bar button.ghost { background: var(--surface); padding: 6px 10px; height: 30px; }
  .quick-bar button.ghost:hover:not(:disabled) {
    background: var(--accent-soft);
    border-color: var(--accent-line);
    color: var(--accent);
  }
  .quick-div { width: 1px; height: 22px; background: var(--line); margin: 0 2px; flex-shrink: 0; }

  .workbench-split {
    display: grid;
    grid-template-columns: minmax(0, 1.06fr) minmax(0, .94fr);
    gap: 14px;
    flex: 1;
    min-height: 360px;
    align-items: stretch;
  }
  .pane-card {
    background: var(--surface);
    border: 1px solid var(--line);
    border-radius: var(--radius);
    padding: 14px 16px;
    box-shadow: var(--shadow);
    display: flex;
    flex-direction: column;
    min-height: 340px;
    min-width: 0;
  }
  .pane-actions { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
  .pane-actions button { height: 30px; padding: 5px 10px; }
  .file-chip {
    font: 600 11px/1.2 var(--mono);
    color: var(--muted);
    background: var(--surface-2);
    border: 1px solid var(--line-soft);
    padding: 3px 8px;
    border-radius: 6px;
    max-width: 220px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .editor-wrap {
    flex: 1;
    display: flex;
    min-height: 260px;
    border: 1px solid var(--line);
    border-radius: 7px;
    overflow: hidden;
    background: var(--editor-bg);
    transition: border-color .12s, box-shadow .12s;
  }
  .editor-wrap:focus-within {
    border-color: var(--accent);
    box-shadow: 0 0 0 2px var(--accent-soft);
  }
  .editor-gutter {
    width: 44px;
    padding: 11px 8px 11px 4px;
    background: var(--gutter-bg);
    border-right: 1px solid var(--line-soft);
    color: var(--gutter-ink);
    font: 12.5px/1.55 var(--mono);
    text-align: right;
    overflow: hidden;
    user-select: none;
    white-space: pre;
    flex-shrink: 0;
  }
  textarea.editor {
    flex: 1;
    width: 100%;
    min-height: 260px;
    border: 0;
    background: transparent;
    color: var(--ink);
    padding: 11px 12px;
    font: 12.5px/1.55 var(--mono);
    resize: none;
    tab-size: 4;
    outline: none;
    white-space: pre;
    overflow: auto;
  }
  .pane-foot {
    display: flex;
    align-items: center;
    gap: 10px;
    flex-wrap: wrap;
    min-height: 30px;
    margin-top: 8px;
    padding-top: 8px;
    border-top: 1px solid var(--line-soft);
    font: 11px/1.3 var(--mono);
    color: var(--muted);
  }
  .kbd-hint { display: inline-flex; align-items: center; gap: 3px; color: var(--dim); white-space: nowrap; }
  kbd {
    font: 600 10px/1 var(--mono);
    padding: 2px 5px;
    border-radius: 4px;
    border: 1px solid var(--line);
    background: var(--surface-2);
    color: var(--muted);
  }
  pre.console {
    flex: 1;
    margin: 0;
    background: var(--console-bg);
    border: 1px solid var(--line);
    border-radius: 7px;
    padding: 12px 13px;
    font: 12px/1.55 var(--mono);
    color: var(--ink);
    overflow: auto;
    min-height: 260px;
    white-space: pre-wrap;
    word-break: break-word;
  }
  .out-cmd {
    color: var(--muted);
    font-weight: 600;
    padding-bottom: 7px;
    margin-bottom: 9px;
    border-bottom: 1px dashed var(--line);
  }
  .out-stdout { white-space: pre-wrap; }
  .out-stderr {
    white-space: pre-wrap;
    color: var(--bad);
    background: var(--bad-soft);
    border: 1px solid var(--bad-line);
    border-radius: 6px;
    padding: 8px 10px;
    margin-top: 8px;
  }
  .out-stderr-tag {
    display: inline-block;
    font: 700 10px/1 var(--mono);
    text-transform: uppercase;
    letter-spacing: .06em;
    margin-right: 6px;
    color: var(--bad);
  }
  .out-empty { color: var(--dim); font-style: italic; }
  .out-running { color: var(--blue); font-weight: 600; }

  /* ------------------------------------------------------------------ Safety */
  .safety-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 12px;
  }
  .safety-card {
    background: var(--surface);
    border: 1px solid var(--line);
    border-radius: var(--radius);
    padding: 16px 18px;
    box-shadow: var(--shadow);
    display: flex;
    align-items: center;
    gap: 14px;
    min-width: 0;
  }
  .safety-card.open-card { border-color: var(--bad-line); }
  .safety-ico {
    width: 44px;
    height: 44px;
    border-radius: 11px;
    display: flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }
  .safety-ico.safe { background: var(--accent-soft); color: var(--accent); border: 1px solid var(--accent-line); }
  .safety-ico.open { background: var(--bad-soft); color: var(--bad); border: 1px solid var(--bad-line); }
  .safety-ico svg { width: 22px; height: 22px; }
  .safety-info { flex: 1; min-width: 0; }
  .safety-info b { display: block; font: 700 14px/1.2 var(--sans); }
  .safety-info .s-hint { font-size: 12px; color: var(--muted); margin-top: 2px; }
  .safety-info .s-key { font: 11px/1.3 var(--mono); color: var(--dim); margin-top: 4px; }
  .safety-ctl { display: flex; flex-direction: column; align-items: flex-end; gap: 6px; flex-shrink: 0; }
  .safety-switch-row { display: flex; align-items: center; gap: 8px; }
  .safety-state-text { font: 700 11px/1 var(--mono); min-width: 52px; text-align: right; }
  .safety-state-text.safe { color: var(--accent); }
  .safety-state-text.open { color: var(--bad); }

  .safety-policy-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 12px;
    align-items: stretch;
  }
  .policy-card {
    background: var(--surface);
    border: 1px solid var(--line);
    border-radius: var(--radius);
    padding: 15px 17px;
    box-shadow: var(--shadow);
    display: flex;
    flex-direction: column;
    gap: 10px;
    min-width: 0;
  }
  .policy-head { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .policy-head b { font: 700 13.5px/1.2 var(--sans); }
  .policy-desc { font-size: 12px; color: var(--muted); line-height: 1.45; margin: 0; }
  .policy-input-row { display: flex; gap: 6px; align-items: center; }
  .policy-input-row input { flex: 1; height: 34px; }
  .policy-input-row button { height: 34px; }
  .policy-chips { display: flex; gap: 5px; flex-wrap: wrap; align-items: center; }
  .policy-chip {
    font: 600 11px/1.2 var(--mono);
    padding: 3px 8px;
    border-radius: 6px;
    border: 1px solid var(--line);
    background: var(--bg);
    color: var(--muted);
    cursor: pointer;
    transition: background .12s, border-color .12s, color .12s;
  }
  .policy-chip:hover { color: var(--ink); border-color: var(--dim); }
  .policy-chip.active { background: var(--bad-soft); border-color: var(--bad-line); color: var(--bad); }
  .policy-foot { display: flex; align-items: center; gap: 6px; margin-top: auto; padding-top: 4px; flex-wrap: wrap; }
  .policy-foot button { height: 32px; }

  /* ----------------------------------------------------------- Configuration */
  .toolbar { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .cfg-toolbar { padding: 10px 12px; display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .cfg-toolbar button { height: 34px; }
  #cfg-mod-only.on { background: var(--blue-soft); color: var(--blue); border-color: var(--blue-line); }
  #cfg-ini-toggle.on { background: var(--accent-soft); color: var(--accent); border-color: var(--accent-line); }
  .cfg-search {
    position: relative;
    display: flex;
    align-items: center;
    flex: 1 1 220px;
    max-width: 380px;
    min-width: 170px;
  }
  .cfg-search > svg {
    position: absolute;
    left: 10px;
    width: 14px;
    height: 14px;
    color: var(--dim);
    pointer-events: none;
  }
  .cfg-search input { width: 100%; height: 34px; padding-left: 31px; padding-right: 30px; }
  .cfg-clear {
    position: absolute;
    right: 4px;
    width: 24px;
    height: 24px;
    border-radius: 6px;
    border: 0;
    background: transparent;
    color: var(--muted);
    font: 700 15px/1 var(--sans);
    cursor: pointer;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 0;
  }
  .cfg-clear:hover { background: var(--surface-2); color: var(--ink); }

  .ini-drawer { padding: 12px 15px; display: flex; flex-direction: column; gap: 8px; }
  .ini-cand-list { display: flex; flex-direction: column; gap: 5px; }
  .ini-cand {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 7px 10px;
    border-radius: 7px;
    background: var(--bg);
    border: 1px solid var(--line-soft);
    font: 11.5px/1.35 var(--mono);
  }
  .ini-cand .num { color: var(--dim); font-weight: 700; min-width: 16px; }
  .ini-cand .pth { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .ini-cand.active { border-color: var(--accent-line); background: var(--accent-soft); }

  .cfg-pills { display: flex; gap: 6px; flex-wrap: wrap; }
  button.cfg-pill {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 5px 11px;
    border-radius: 99px;
    border: 1px solid var(--line);
    background: var(--surface);
    color: var(--muted);
    font: 600 11.5px/1.2 var(--mono);
    cursor: pointer;
    transition: background .12s, border-color .12s, color .12s;
  }
  button.cfg-pill:hover { color: var(--ink); border-color: var(--dim); }
  button.cfg-pill.on { background: var(--blue-soft); border-color: var(--blue-line); color: var(--blue); }
  button.cfg-pill .n {
    font-size: 10px;
    line-height: 1;
    padding: 2px 5px;
    border-radius: 99px;
    background: var(--surface-2);
    color: var(--muted);
  }
  button.cfg-pill.on .n { background: rgba(9, 105, 218, .15); color: var(--blue); }
  .cfg-results {
    display: flex;
    align-items: center;
    gap: 10px;
    flex-wrap: wrap;
    padding: 0 2px;
    font: 11.5px/1.35 var(--mono);
    color: var(--muted);
  }
  .cfg-hint { color: var(--dim); font-size: 11px; }
  .cfg-hint code {
    font: 600 10.5px/1 var(--mono);
    padding: 1px 4px;
    border-radius: 4px;
    background: var(--surface-2);
    border: 1px solid var(--line-soft);
  }
  .cfg-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 14px;
    align-items: start;
  }
  .cfg-grid.single { grid-template-columns: 1fr; }
  .cfg-col {
    display: flex;
    flex-direction: column;
    gap: 14px;
    min-width: 0;
  }
  .cfg-card {
    background: var(--surface);
    border: 1px solid var(--line);
    border-radius: var(--radius);
    box-shadow: var(--shadow);
    overflow: hidden;
  }
  .cfg-card-head {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 11px 16px;
    background: var(--card-head-bg);
    border-bottom: 1px solid var(--line-soft);
  }
  .cfg-sec-ico {
    width: 30px;
    height: 30px;
    border-radius: 8px;
    display: flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }
  .cfg-sec-ico svg { width: 15px; height: 15px; }
  .cfg-sec-ico.green { background: var(--accent-soft); color: var(--accent); border: 1px solid var(--accent-line); }
  .cfg-sec-ico.blue { background: var(--blue-soft); color: var(--blue); border: 1px solid var(--blue-line); }
  .cfg-sec-ico.purple { background: var(--purple-soft); color: var(--purple); border: 1px solid var(--purple-line); }
  .cfg-sec-ico.warn { background: var(--warn-soft); color: var(--warn); border: 1px solid var(--warn-line); }
  .cfg-sec-ico.bad { background: var(--bad-soft); color: var(--bad); border: 1px solid var(--bad-line); }
  .cfg-sec-ico.muted { background: var(--surface-2); color: var(--muted); border: 1px solid var(--line); }
  .cfg-sec-title { flex: 1; min-width: 0; }
  .cfg-sec-title h2 { margin: 0; font: 700 13.5px/1.25 var(--sans); }
  .cfg-sec-title small {
    display: block;
    color: var(--muted);
    font-size: 11px;
    margin-top: 1px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .cfg-sec-meta { display: flex; align-items: center; gap: 6px; flex-shrink: 0; }
  .cfg-sec-meta button.ghost { height: 24px; padding: 2px 8px; font-size: 10.5px; }
  .cfg-card-body { padding: 2px 16px 6px; }
  .item {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto;
    align-items: center;
    gap: 14px;
    padding: 12px 0;
    border-bottom: 1px solid var(--line-soft);
  }
  .item:last-child { border-bottom: 0; }
  .item .info { min-width: 0; }
  .item .name-row { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
  .item .name { font: 600 13px/1.3 var(--sans); color: var(--ink); }
  .item.modified .name-row::before {
    content: "";
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--warn);
    flex-shrink: 0;
  }
  .item .keycode {
    font: 11px/1.2 var(--mono);
    color: var(--muted);
    background: var(--surface-2);
    border: 1px solid var(--line-soft);
    padding: 2px 6px;
    border-radius: 5px;
  }
  .item .desc { font-size: 12px; color: var(--muted); margin-top: 4px; line-height: 1.45; }
  .item .key {
    display: flex;
    align-items: center;
    gap: 5px;
    flex-wrap: wrap;
    margin-top: 6px;
    font: 11px/1.35 var(--mono);
    color: var(--dim);
  }
  .item .ctl { display: flex; align-items: center; gap: 6px; justify-content: flex-end; flex-shrink: 0; }
  .item .ctl input[type=number] { width: 122px; height: 32px; }
  .item .ctl input[type=text] { width: clamp(160px, 16vw, 240px); height: 32px; }
  .item .ctl select { height: 32px; min-width: 120px; }
  .item .ctl button { height: 32px; padding: 5px 10px; min-width: 58px; }
  .mod-link { color: var(--warn); text-decoration: underline; cursor: pointer; font-weight: 700; }
  .empty-state {
    grid-column: 1 / -1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 8px;
    padding: 44px 20px;
    text-align: center;
    color: var(--muted);
    background: var(--surface);
    border: 1px dashed var(--line);
    border-radius: var(--radius);
  }
  .empty-state svg { width: 28px; height: 28px; color: var(--dim); }
  .empty-state b { font: 700 14px/1.2 var(--sans); color: var(--ink); }
  .empty-state p { margin: 0; font-size: 12px; max-width: 360px; }

  /* -------------------------------------------------------------------- Logs */
  .log-toolbar-row { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; width: 100%; }
  .log-sev-pills { display: flex; gap: 6px; flex-wrap: wrap; align-items: center; }
  #log-auto-btn.on { background: var(--accent-soft); color: var(--accent); border-color: var(--accent-line); }
  .log-box {
    flex: 1;
    min-height: 280px;
    background: var(--surface);
    border: 1px solid var(--line);
    border-radius: var(--radius);
    overflow: hidden;
    box-shadow: var(--shadow);
    display: flex;
    flex-direction: column;
  }
  .log-path {
    padding: 8px 14px;
    background: var(--surface-2);
    border-bottom: 1px solid var(--line);
    font: 11.5px/1.3 var(--mono);
    color: var(--muted);
    display: flex;
    align-items: center;
    gap: 8px;
    word-break: break-all;
  }
  .log-path-text { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .log-lines {
    flex: 1;
    padding: 6px 0;
    font: 12px/1.5 var(--mono);
    overflow: auto;
    background: var(--console-bg);
  }
  .log-row {
    display: grid;
    grid-template-columns: 44px 154px 112px minmax(0, 1fr);
    align-items: baseline;
    gap: 10px;
    padding: 3px 14px;
    border-bottom: 1px solid transparent;
  }
  .log-row:hover { background: var(--surface-2); }
  .log-row.raw { grid-template-columns: 44px minmax(0, 1fr); }
  .log-ln { color: var(--gutter-ink); text-align: right; font-size: 11px; user-select: none; }
  .log-ts { color: var(--dim); font-size: 11px; white-space: nowrap; }
  .log-scope {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    font: 700 10px/1.2 var(--mono);
    padding: 2px 6px;
    border-radius: 5px;
    background: var(--surface-2);
    border: 1px solid var(--line);
    color: var(--muted);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .log-scope.err { background: var(--bad-soft); border-color: var(--bad-line); color: var(--bad); }
  .log-scope.warn { background: var(--warn-soft); border-color: var(--warn-line); color: var(--warn); }
  .log-scope.audit { background: var(--blue-soft); border-color: var(--blue-line); color: var(--blue); }
  .log-msg { color: var(--ink); white-space: pre-wrap; word-break: break-word; }
  .log-row.err .log-msg { color: var(--bad); }
  .log-row.warn .log-msg { color: var(--warn); }
  .log-empty { padding: 28px 16px; text-align: center; color: var(--dim); font: 12px/1.4 var(--mono); }

  /* ------------------------------------------------------------------- Toast */
  #toast {
    position: fixed;
    bottom: 18px;
    right: 20px;
    background: #1f2328;
    color: #fff;
    padding: 10px 16px;
    border-radius: 8px;
    font: 500 12.5px/1.35 var(--sans);
    box-shadow: 0 6px 20px rgba(0, 0, 0, .24);
    border: 1px solid rgba(255, 255, 255, .12);
    opacity: 0;
    transform: translateY(6px);
    transition: opacity .2s, transform .2s;
    pointer-events: none;
    max-width: 440px;
    word-break: break-word;
    z-index: 40;
  }
  #toast.show { opacity: .98; transform: translateY(0); }
  #toast.bad { background: var(--bad); border-color: transparent; }

  /* ---------------------------------------------------- Folder Browser Modal */
  .modal-bg {
    position: fixed;
    inset: 0;
    background: var(--modal-backdrop);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 18px;
    z-index: 30;
    backdrop-filter: blur(2px);
  }
  .modal-card {
    width: min(760px, 94vw);
    height: min(540px, 86vh);
    background: var(--surface);
    border: 1px solid var(--line);
    border-radius: 12px;
    box-shadow: 0 18px 48px rgba(0, 0, 0, .28);
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }
  .modal-head {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 12px 16px;
    border-bottom: 1px solid var(--line);
    background: var(--bg);
  }
  .modal-head h3 { margin: 0; font: 700 14px/1.2 var(--sans); }
  .modal-pathbar {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 8px 14px;
    border-bottom: 1px solid var(--line-soft);
    background: var(--surface);
  }
  .modal-crumbs {
    flex: 1;
    display: flex;
    align-items: center;
    gap: 4px;
    overflow-x: auto;
    font: 12px/1.3 var(--mono);
    white-space: nowrap;
  }
  .crumb-btn {
    border: 1px solid transparent;
    background: var(--bg);
    color: var(--ink);
    border-radius: 6px;
    padding: 3px 7px;
    font: 600 11.5px/1.2 var(--mono);
    cursor: pointer;
  }
  .crumb-btn:hover { border-color: var(--accent-line); background: var(--accent-soft); color: var(--accent); }
  .crumb-sep { color: var(--dim); font-size: 11px; }
  .modal-body { flex: 1; display: grid; grid-template-columns: 180px 1fr; min-height: 0; }
  .modal-quick {
    border-right: 1px solid var(--line-soft);
    background: var(--bg);
    padding: 10px 8px;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: 3px;
  }
  .q-btn {
    display: flex;
    align-items: center;
    gap: 7px;
    width: 100%;
    text-align: left;
    padding: 7px 9px;
    border: 1px solid transparent;
    border-radius: 7px;
    background: transparent;
    color: var(--ink);
    font: 600 12px/1.2 var(--sans);
    cursor: pointer;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .q-btn:hover { background: var(--surface); border-color: var(--line); }
  .q-btn.active { background: var(--accent-soft); border-color: var(--accent-line); color: var(--accent); }
  .modal-list { padding: 8px 10px; overflow-y: auto; display: flex; flex-direction: column; gap: 3px; }
  .dir-row {
    display: flex;
    align-items: center;
    gap: 9px;
    padding: 7px 10px;
    border-radius: 7px;
    border: 1px solid transparent;
    cursor: pointer;
    font: 500 12.5px/1.25 var(--sans);
    color: var(--ink);
  }
  .dir-row:hover { background: var(--bg); border-color: var(--line-soft); }
  .dir-row svg { width: 16px; height: 16px; color: var(--accent); flex-shrink: 0; }
  .dir-row .dn { flex: 1; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .modal-foot {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 10px 16px;
    border-top: 1px solid var(--line);
    background: var(--bg);
  }
  .modal-cur {
    flex: 1;
    font: 11.5px/1.3 var(--mono);
    color: var(--muted);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  /* ------------------------------------------------------------ Breakpoints */
  @media (max-width: 1079px) {
    .kpi-grid { grid-template-columns: repeat(2, minmax(0, 1fr)); }
    .lang-grid { grid-template-columns: 1fr; }
  }
  @media (max-width: 979px) {
    .cfg-grid { grid-template-columns: 1fr; }
    .safety-policy-grid { grid-template-columns: 1fr; }
  }
  @media (max-width: 939px) {
    .workbench-split { grid-template-columns: 1fr; }
    .log-row { grid-template-columns: 38px 140px minmax(0, 1fr); }
    .log-row .log-scope { display: none; }
  }
  @media (max-width: 820px) {
    nav { width: 68px; min-width: 68px; padding: 10px 6px; }
    .brand { justify-content: center; padding: 4px 0 12px; }
    .brand-text, .nav-sep, .nav-label { display: none; }
    nav button[data-tab], .nav-tool-btn { justify-content: center; padding: 10px 6px; gap: 0; }
    #nav-safety-badge {
      position: absolute;
      top: 4px;
      right: 6px;
      width: 9px;
      height: 9px;
      padding: 0;
      font-size: 0;
      overflow: hidden;
      border-width: 1.5px;
      border-color: var(--surface);
    }
    .tool-grid, .env-grid, .safety-grid { grid-template-columns: 1fr; }
    .hero-stats { margin-left: 0; width: 100%; }
    .hero-stat { flex: 1; }
    .modal-body { grid-template-columns: 140px 1fr; }
  }
  @media (max-width: 600px) {
    .kpi-grid { grid-template-columns: 1fr; }
    .item { grid-template-columns: 1fr; align-items: stretch; gap: 10px; }
    .item .ctl { justify-content: flex-start; flex-wrap: wrap; }
    .item .ctl input[type=text] { flex: 1; width: auto; }
    #top-env { display: none; }
  }
</style>
</head>
<body>
<nav aria-label="Primary navigation">
  <div class="brand">
    <div class="brand-mark" aria-hidden="true">
      <svg viewBox="0 0 24 24" width="19" height="19" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
        <polygon points="12 2 21 7 21 17 12 22 3 17 3 7 12 2"></polygon>
        <polyline points="3.27 6.96 12 12.01 20.73 6.96"></polyline>
        <line x1="12" y1="22.08" x2="12" y2="12"></line>
      </svg>
    </div>
    <div class="brand-text">
      <strong>Spid3r</strong>
      <small>Control Panel</small>
    </div>
  </div>

  <div class="nav-sep">Panel</div>
  <button data-tab="overview" class="on" title="Overview (Alt+1)">
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><rect x="3" y="3" width="7" height="7" rx="1.5"/><rect x="14" y="3" width="7" height="7" rx="1.5"/><rect x="14" y="14" width="7" height="7" rx="1.5"/><rect x="3" y="14" width="7" height="7" rx="1.5"/></svg>
    <span class="nav-label">Overview</span>
  </button>
  <button data-tab="language" title="Language Workbench (Alt+2)">
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polyline points="16 18 22 12 16 6"/><polyline points="8 6 2 12 8 18"/></svg>
    <span class="nav-label">Language</span>
  </button>
  <button data-tab="safety" title="Safety &amp; Policy (Alt+3)">
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/></svg>
    <span class="nav-label">Safety</span>
    <span class="nav-badge" id="nav-safety-badge">…</span>
  </button>
  <button data-tab="config" title="Configuration (Alt+4)">
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9c.26.6.85 1 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg>
    <span class="nav-label">Config</span>
  </button>
  <button data-tab="audit" title="Logs (Alt+5)">
    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/><line x1="16" y1="13" x2="8" y2="13"/><line x1="16" y1="17" x2="8" y2="17"/></svg>
    <span class="nav-label">Logs</span>
  </button>

  <div class="nav-tools">
    <div class="nav-sep" style="padding-top:0">Launch</div>
    <button class="nav-tool-btn pm" id="nav-launch-pm" title="Open Spid3r Package Manager" onclick="launchPackageManager()">
      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M21 16V8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16z"/><polyline points="3.27 6.96 12 12.01 20.73 6.96"/><line x1="12" y1="22.08" x2="12" y2="12"/></svg>
      <span class="nav-label">Package Manager</span>
    </button>
    <button class="nav-tool-btn sh" id="nav-launch-shell" title="Open Spid3r Shell" onclick="launchShell()">
      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polyline points="4 17 10 11 4 5"/><line x1="12" y1="19" x2="20" y2="19"/></svg>
      <span class="nav-label">Spid3r Shell</span>
    </button>
  </div>
</nav>

<div class="shell">
  <header class="topbar">
    <div class="topbar-icon" id="top-icon"></div>
    <span class="topbar-title" id="top-title">Overview</span>
    <span class="tag blue" id="top-env" title="Active [spid3r] env profile">env: default</span>
    <div class="grow"></div>
    <button class="ghost" title="Validate spid3r.ini from disk" onclick="validateIni()">
      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polyline points="20 6 9 17 4 12"/></svg>
      Validate
    </button>
    <button class="ghost" title="Reload spid3r.ini live" onclick="reloadIni()">
      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polyline points="23 4 23 10 17 10"/><path d="M20.49 15a9 9 0 1 1-2.12-9.36L23 10"/></svg>
      Reload
    </button>
    <button class="ghost btn-theme" id="btn-theme" title="Toggle light / dark theme" onclick="toggleTheme()" aria-label="Toggle theme"></button>
    <span class="tag ok" id="top-ver"><span class="dot"></span>Spid3r</span>
  </header>

  <main>
    <!-- =========================================================== OVERVIEW -->
    <section id="tab-overview" class="page">
      <div class="hero-card ov-hero">
        <div class="hero-ico green" aria-hidden="true">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polygon points="12 2 21 7 21 17 12 22 3 17 3 7 12 2"/><polyline points="3.27 6.96 12 12.01 20.73 6.96"/><line x1="12" y1="22.08" x2="12" y2="12"/></svg>
        </div>
        <div class="hero-main">
          <div class="hero-title">Spid3r Runtime <span class="tag" id="ov-status-tag">…</span></div>
          <div class="hero-sub selectable" id="ov-sub">Detecting runtime environment…</div>
        </div>
        <div class="hero-stats">
          <button class="act hidden" id="ov-init-btn" onclick="initIni()">Create spid3r.ini</button>
          <div class="hero-stat" title="Toolchain version"><b id="ov-stat-ver">—</b><span>version</span></div>
          <div class="hero-stat" title="Default execution engine"><b id="ov-stat-eng">—</b><span>engine</span></div>
          <div class="hero-stat" title="Tier-1 ORC v2 JIT mode"><b id="ov-stat-jit">—</b><span>jit</span></div>
        </div>
      </div>

      <div id="overview-alerts" class="hidden"></div>

      <div class="kpi-grid" id="overview-kpis"></div>

      <div class="tool-grid">
        <div class="tool-card">
          <div class="tool-emblem pm" aria-hidden="true">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 16V8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16z"/><polyline points="3.27 6.96 12 12.01 20.73 6.96"/><line x1="12" y1="22.08" x2="12" y2="12"/></svg>
          </div>
          <div class="tool-body">
            <div class="tool-top">
              <h3>Package Manager</h3>
              <span class="tag" id="pm-pill">…</span>
            </div>
            <p>Install, update, audit &amp; verify signed <code>spider.toml</code> packages.</p>
            <div class="tool-actions">
              <button class="act" id="btn-launch-pm" onclick="launchPackageManager()">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/><polyline points="15 3 21 3 21 9"/><line x1="10" y1="14" x2="21" y2="3"/></svg>
                Open Package Manager
              </button>
              <button class="ghost" onclick="switchTab('config')">Settings</button>
            </div>
          </div>
        </div>

        <div class="tool-card">
          <div class="tool-emblem sh" aria-hidden="true">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="2" y="4" width="20" height="16" rx="2"/><polyline points="6 10 10 13 6 16"/><line x1="12" y1="16" x2="18" y2="16"/></svg>
          </div>
          <div class="tool-body">
            <div class="tool-top">
              <h3>Spid3r Shell</h3>
              <span class="tag blue">CLI + PATH</span>
            </div>
            <p>Interactive terminal pre-loaded with <code>spid3r</code> &amp; <code>spkm</code> on PATH.</p>
            <div class="tool-actions">
              <button class="blue-act" id="btn-launch-shell" onclick="launchShell()">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polyline points="4 17 10 11 4 5"/><line x1="12" y1="19" x2="20" y2="19"/></svg>
                Open Spid3r Shell
              </button>
              <button class="ghost" onclick="switchTab('language')">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polyline points="16 18 22 12 16 6"/><polyline points="8 6 2 12 8 18"/></svg>
                Workbench
              </button>
            </div>
          </div>
        </div>
      </div>

      <div class="card">
        <div class="card-head">
          <div class="card-head-l">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><rect x="2" y="3" width="20" height="14" rx="2"/><line x1="8" y1="21" x2="16" y2="21"/><line x1="12" y1="17" x2="12" y2="21"/></svg>
            <h2>Environment</h2>
          </div>
          <div style="display:flex;gap:6px;flex-wrap:wrap" id="env-actions">
            <button class="ghost" onclick="refreshOverview()">Refresh</button>
          </div>
        </div>
        <div class="env-grid" id="overview-cards"></div>
      </div>
    </section>

    <!-- =========================================================== LANGUAGE -->
    <section id="tab-language" class="page hidden">
      <div class="hero-card lang-hero">
        <div class="hero-ico green" aria-hidden="true">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="16 18 22 12 16 6"/><polyline points="8 6 2 12 8 18"/></svg>
        </div>
        <div class="hero-main">
          <div class="hero-title">Language Workbench <span class="tag" id="lang-info">…</span></div>
          <div class="hero-sub selectable" id="lang-exe" title="Toolchain executable">Detecting toolchain…</div>
        </div>
        <div class="hero-stats">
          <div class="hero-stat" title="Source files found by Scan"><b id="lang-stat-files">—</b><span>files</span></div>
          <div class="hero-stat" title="Lines in the editor"><b id="lang-stat-lines">0</b><span>lines</span></div>
          <div class="hero-stat" title="Cursor position in the editor"><b id="lang-stat-cursor">Ln 1, Col 1</b><span>cursor</span></div>
        </div>
      </div>

      <div class="card lang-panel">
        <div class="lang-grid">
          <div class="lang-field">
            <label class="field-label" for="lang-cwd">Project folder</label>
            <div class="field-row">
              <input type="text" id="lang-cwd" placeholder="Project folder…" spellcheck="false">
              <button class="ghost" title="Browse folders" onclick="openDirBrowser('cwd')">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/></svg>
                Browse
              </button>
              <button class="ghost" title="Scan .matrix / .mt / spider.toml files" onclick="langScan()">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="11" cy="11" r="8"/><line x1="21" y1="21" x2="16.65" y2="16.65"/></svg>
                Scan
              </button>
            </div>
          </div>
          <div class="lang-field">
            <label class="field-label" for="lang-file">Source file</label>
            <div class="field-row">
              <select id="lang-pick" title="Files found in the project folder"><option value="">Files…</option></select>
              <input type="text" id="lang-file" placeholder="src/main.matrix" spellcheck="false">
              <button class="ghost" title="Open file in editor" onclick="langOpen()">Open</button>
            </div>
          </div>
          <div class="lang-field lang-field-wide">
            <label class="field-label" for="lang-cmd">Command</label>
            <div class="field-row">
              <select id="lang-cmd" title="Toolchain command"></select>
              <input type="text" id="lang-args" placeholder="Flags / args (e.g. --sandbox --release -- arg1)" spellcheck="false">
              <button class="act" id="lang-run-btn" onclick="langRun()">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polygon points="5 3 19 12 5 21 5 3"/></svg>
                Run
              </button>
            </div>
            <div class="cmd-hint" id="lang-cmd-hint">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="12" cy="12" r="10"/><line x1="12" y1="16" x2="12" y2="12"/><line x1="12" y1="8" x2="12.01" y2="8"/></svg>
              <span id="lang-cmd-hint-text">Choose a command and press Run (Ctrl+Enter in the editor).</span>
            </div>
          </div>
        </div>

        <div class="quick-bar">
          <div class="quick-group">
            <span class="quick-label">Run</span>
            <button class="ghost" title="Run with filesystem, process, network and environment access denied" onclick="langQuick('run','--sandbox')"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/></svg>Sandbox</button>
            <button class="ghost" title="Run the selected file on the VM" onclick="langQuick('run','')"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polygon points="5 3 19 12 5 21 5 3"/></svg>Run</button>
            <button class="ghost" title="Type-check and lint the selected file" onclick="langQuick('check','')"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polyline points="20 6 9 17 4 12"/></svg>Check</button>
          </div>
          <span class="quick-div" aria-hidden="true"></span>
          <div class="quick-group">
            <span class="quick-label">Build</span>
            <button class="ghost" title="Format the selected file in place" onclick="langQuick('fmt','')"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><line x1="21" y1="10" x2="7" y2="10"/><line x1="21" y1="6" x2="3" y2="6"/><line x1="21" y1="14" x2="3" y2="14"/><line x1="21" y1="18" x2="7" y2="18"/></svg>Format</button>
            <button class="ghost" title="Compile to a .matrixc bytecode artifact" onclick="langQuick('compile','')"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><rect x="4" y="4" width="16" height="16" rx="2"/><rect x="9" y="9" width="6" height="6"/></svg>Compile</button>
            <button class="ghost" title="Build a release artifact" onclick="langQuick('build','--release')"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76z"/></svg>Build</button>
            <button class="ghost" title="Run the project test suite" onclick="langQuick('test','',true)"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M9 3h6"/><path d="M10 3v6l-5 9a2 2 0 0 0 1.7 3h10.6a2 2 0 0 0 1.7-3l-5-9V3"/></svg>Test</button>
          </div>
          <span class="quick-div" aria-hidden="true"></span>
          <div class="quick-group">
            <span class="quick-label">Tools</span>
            <button class="ghost" title="Toolchain and environment information" onclick="langQuick('info','',true)"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="12" cy="12" r="10"/><line x1="12" y1="16" x2="12" y2="12"/><line x1="12" y1="8" x2="12.01" y2="8"/></svg>Info</button>
            <button class="ghost" title="Open an interactive REPL in a terminal" onclick="langTerm('repl',true)">REPL</button>
            <button class="ghost" title="Open the debugger in a terminal" onclick="langTerm('debug')">Debug</button>
            <button class="ghost" title="Launch the GUI window for the selected file" onclick="langTerm('gui')">GUI</button>
            <button class="ghost" title="Open the Package Manager in this project folder" onclick="launchPackageManager(true)">Pkg Mgr</button>
            <button class="ghost" title="Open a Spid3r shell in this project folder" onclick="launchShell(true)">Shell</button>
          </div>
        </div>
      </div>

      <div class="workbench-split">
        <div class="pane-card editor-pane">
          <div class="card-head">
            <div class="card-head-l">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M11 4H4a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7"/><path d="M18.5 2.5a2.121 2.121 0 0 1 3 3L12 15l-4 1 1-4 9.5-9.5z"/></svg>
              <h2>Editor</h2>
              <span class="file-chip" id="lang-open-file" title="Opened file">untitled</span>
              <span class="tag warn hidden" id="lang-dirty">unsaved</span>
            </div>
            <div class="pane-actions">
              <button class="ghost" title="Start a new file buffer" onclick="langNewFile()">New</button>
              <button class="ghost" title="Open the file path above" onclick="langOpen()">Open</button>
              <button class="act" title="Save the editor contents (Ctrl+S)" onclick="langSave()">Save</button>
              <button class="ghost" title="Save and type-check" onclick="langSaveRun()">Check</button>
            </div>
          </div>
          <div class="editor-wrap">
            <div class="editor-gutter" id="lang-gutter" aria-hidden="true">1</div>
            <textarea class="editor" id="lang-src" spellcheck="false" placeholder="Select a file above and click Open, or click New to start writing…"></textarea>
          </div>
          <div class="pane-foot">
            <span id="lang-editor-status">Ln 1, Col 1 · 0 lines · 0 chars</span>
            <span class="grow"></span>
            <span class="kbd-hint"><kbd>Ctrl</kbd>+<kbd>S</kbd> save</span>
            <span class="kbd-hint"><kbd>Ctrl</kbd>+<kbd>Enter</kbd> run</span>
          </div>
        </div>

        <div class="pane-card output-pane">
          <div class="card-head">
            <div class="card-head-l">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polyline points="4 17 10 11 4 5"/><line x1="12" y1="19" x2="20" y2="19"/></svg>
              <h2>Output</h2>
            </div>
            <div class="pane-actions">
              <span id="lang-status" class="tag hidden"></span>
              <button class="ghost" title="Copy the last output" onclick="copyLangOutput()">Copy</button>
              <button class="ghost" title="Clear the output" onclick="clearLangOutput()">Clear</button>
            </div>
          </div>
          <pre class="console" id="lang-out">(ready)</pre>
          <div class="pane-foot">
            <span id="lang-out-foot">Idle · ready to run toolchain commands</span>
            <span class="grow"></span>
            <span class="kbd-hint">auto-saves dirty open file on Run</span>
          </div>
        </div>
      </div>
    </section>

    <!-- ============================================================= SAFETY -->
    <section id="tab-safety" class="page hidden">
      <div id="safety-banner"></div>
      <div id="safety-advisories" class="hidden"></div>
      <div class="safety-grid" id="safety-list"></div>

      <div class="safety-policy-grid">
        <div class="policy-card">
          <div class="policy-head">
            <svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2" style="color:var(--blue)"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/></svg>
            <b>Directory Confinement</b>
            <span class="keycode">security.basedir</span>
            <span class="tag">restart</span>
          </div>
          <p class="policy-desc">Restrict script file access to specific directories (<code>;</code> or <code>,</code> separated). Leave empty for no basedir restriction.</p>
          <div class="policy-input-row">
            <input type="text" id="safety-basedir" placeholder="e.g. C:\projects\app;C:\tmp" spellcheck="false">
            <button class="ghost" onclick="openDirBrowser('basedir')">Browse…</button>
          </div>
          <div class="policy-foot">
            <button class="act" onclick="saveSafetyPolicy('security.basedir', 'safety-basedir')">Apply</button>
            <button class="ghost" onclick="clearSafetyPolicy('security.basedir', 'safety-basedir')">Clear</button>
            <span class="grow"></span>
            <span class="tag blue">VM/Tree &amp; AOT fs_policy</span>
          </div>
        </div>

        <div class="policy-card">
          <div class="policy-head">
            <svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2" style="color:var(--bad)"><circle cx="12" cy="12" r="10"/><line x1="4.93" y1="4.93" x2="19.07" y2="19.07"/></svg>
            <b>Disabled Natives</b>
            <span class="keycode">security.disable_natives</span>
            <span class="tag">restart</span>
          </div>
          <p class="policy-desc">Block specific built-in functions with a catchable denial error (<code>,</code> or <code>;</code> separated). Click a preset chip to toggle.</p>
          <div class="policy-input-row">
            <input type="text" id="safety-disable-natives" placeholder="e.g. exec_shell, spawn_process, http_fetch" spellcheck="false">
          </div>
          <div class="policy-chips" id="safety-native-chips"></div>
          <div class="policy-foot">
            <button class="act" onclick="saveSafetyPolicy('security.disable_natives', 'safety-disable-natives')">Apply</button>
            <button class="ghost" onclick="clearSafetyPolicy('security.disable_natives', 'safety-disable-natives')">Clear</button>
            <span class="grow"></span>
            <span class="tag">frozen</span>
          </div>
        </div>
      </div>
    </section>

    <!-- ============================================================= CONFIG -->
    <section id="tab-config" class="page hidden">
      <div class="hero-card cfg-hero">
        <div class="hero-ico blue" aria-hidden="true">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9c.26.6.85 1 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg>
        </div>
        <div class="hero-main">
          <div class="hero-title">Configuration <span class="tag" id="cfg-validity">…</span></div>
          <div class="hero-sub selectable" id="cfg-ini-path" title="spid3r.ini path">Loading spid3r.ini…</div>
        </div>
        <div class="hero-stats">
          <div class="hero-stat" title="Total settings in the schema"><b id="cfg-stat-total">—</b><span>settings</span></div>
          <div class="hero-stat" title="Settings that differ from their defaults"><b id="cfg-stat-mod">0</b><span>modified</span></div>
          <div class="hero-stat" title="Configuration sections"><b id="cfg-stat-sections">—</b><span>sections</span></div>
        </div>
      </div>

      <div class="card cfg-toolbar">
        <div class="cfg-search">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="11" cy="11" r="8"/><line x1="21" y1="21" x2="16.65" y2="16.65"/></svg>
          <input type="text" id="cfg-filter" placeholder="Search settings…" spellcheck="false" autocomplete="off">
          <button class="cfg-clear hidden" id="cfg-clear" title="Clear search" onclick="clearCfgFilter()">×</button>
        </div>
        <button class="pill" id="cfg-mod-only" onclick="toggleModOnly()">Modified (0)</button>
        <button class="pill" id="cfg-ini-toggle" onclick="toggleIniDrawer()">INI Paths</button>
        <button class="act hidden" id="cfg-init-btn" onclick="initIni()">Create spid3r.ini</button>
        <div class="grow"></div>
        <button class="ghost" onclick="validateIni()">Validate</button>
        <button class="ghost" onclick="reloadIni()">Reload</button>
        <button class="danger" onclick="resetAllConfig()">Reset All</button>
      </div>

      <div class="card ini-drawer hidden" id="cfg-ini-drawer">
        <div class="card-head" style="margin-bottom:4px;padding-bottom:8px">
          <div class="card-head-l">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/></svg>
            <h2>spid3r.ini Resolution Order (First Hit Wins)</h2>
          </div>
          <span class="tag blue" id="cfg-env-summary">env: default</span>
        </div>
        <div class="ini-cand-list" id="cfg-ini-cands"></div>
      </div>

      <div class="cfg-pills" id="cfg-pills"></div>
      <div class="cfg-results">
        <span id="cfg-result-count">Loading settings…</span>
        <span class="grow"></span>
        <span class="cfg-hint">Precedence: <code>SPID3R_*</code> env &gt; <code>[env.&lt;name&gt;]</code> &gt; <code>spid3r.ini</code> &gt; defaults · <code>Esc</code> reverts unsaved edit</span>
      </div>
      <div class="cfg-grid" id="config-groups"></div>
    </section>

    <!-- =============================================================== LOGS -->
    <section id="tab-audit" class="page hidden">
      <div class="hero-card log-hero">
        <div class="hero-ico slate" aria-hidden="true">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/><line x1="16" y1="13" x2="8" y2="13"/><line x1="16" y1="17" x2="8" y2="17"/></svg>
        </div>
        <div class="hero-main">
          <div class="hero-title">Diagnostic &amp; Audit Logs <span class="tag" id="log-enabled-tag">…</span></div>
          <div class="hero-sub selectable" id="audit-path">spid3r.log</div>
        </div>
        <div class="hero-stats">
          <div class="hero-stat" title="Total lines in the selected log file"><b id="log-stat-total">0</b><span>lines</span></div>
          <div class="hero-stat" title="Lines matching active filters"><b id="log-stat-shown">0</b><span>shown</span></div>
          <div class="hero-stat" title="File size on disk"><b id="log-stat-size">0 B</b><span>size</span></div>
        </div>
      </div>

      <div class="card cfg-toolbar">
        <div class="log-toolbar-row">
          <div class="cfg-search">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="11" cy="11" r="8"/><line x1="21" y1="21" x2="16.65" y2="16.65"/></svg>
            <input type="text" id="log-filter" placeholder="Filter log entries…" spellcheck="false" autocomplete="off">
            <button class="cfg-clear hidden" id="log-clear-btn" title="Clear filter" onclick="clearLogFilter()">×</button>
          </div>
          <select id="log-source" style="width:168px">
            <option value="main">spid3r.log</option>
            <option value="errors">errors.log</option>
            <option value="rotated">spid3r.log.1 (rotated)</option>
          </select>
          <select id="log-lines-n" style="width:116px">
            <option value="50">50 lines</option>
            <option value="150" selected>150 lines</option>
            <option value="400">400 lines</option>
            <option value="1000">1000 lines</option>
          </select>
          <button class="pill" id="log-auto-btn" title="Refresh log automatically every 3 seconds" onclick="toggleLogAuto()">Auto</button>
          <div class="grow"></div>
          <button class="ghost" onclick="copyAudit()">Copy</button>
          <button class="ghost" id="log-rotate-btn" onclick="rotateAudit()">Rotate</button>
          <button class="danger" onclick="clearAudit()">Clear</button>
          <button class="act" onclick="loadAudit()">Refresh</button>
        </div>
        <div class="log-sev-pills" id="log-sev-pills">
          <button class="cfg-pill on" data-sev="all" onclick="setLogSev('all')">All</button>
          <button class="cfg-pill" data-sev="err" onclick="setLogSev('err')">Errors</button>
          <button class="cfg-pill" data-sev="warn" onclick="setLogSev('warn')">Warnings</button>
          <button class="cfg-pill" data-sev="audit" onclick="setLogSev('audit')">Audit</button>
        </div>
      </div>

      <div class="log-box">
        <div class="log-path">
          <svg viewBox="0 0 24 24" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/></svg>
          <span class="log-path-text selectable" id="audit-path-bar">spid3r.log</span>
          <span class="tag hidden" id="log-rot-tag">rotated available</span>
        </div>
        <div class="log-lines selectable" id="audit-text"><div class="log-empty">(loading…)</div></div>
      </div>
    </section>
  </main>
</div>

<div id="dir-modal" class="modal-bg hidden" onclick="if (event.target === this) closeDirBrowser()">
  <div class="modal-card">
    <div class="modal-head">
      <svg viewBox="0 0 24 24" width="18" height="18" fill="none" stroke="currentColor" stroke-width="2" style="color:var(--accent)"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/></svg>
      <h3 id="dir-modal-title">Choose Project Folder</h3>
      <div class="grow"></div>
      <button class="ghost" onclick="closeDirBrowser()">Close</button>
    </div>
    <div class="modal-pathbar">
      <button class="ghost" id="dir-up-btn" onclick="browseUp()" title="Parent folder">↑ Up</button>
      <div class="modal-crumbs" id="dir-crumbs"></div>
    </div>
    <div class="modal-body">
      <div class="modal-quick" id="dir-quick"></div>
      <div class="modal-list" id="dir-list"></div>
    </div>
    <div class="modal-foot">
      <span class="modal-cur selectable" id="dir-cur"></span>
      <span class="tag ok hidden" id="dir-proj-tag">spider.toml</span>
      <button class="ghost" onclick="closeDirBrowser()">Cancel</button>
      <button class="act" onclick="selectBrowsedDir()">Select Folder</button>
    </div>
  </div>
</div>

<div id="toast" role="status" aria-live="polite"></div>
<script>
let _id = 0; const _pending = {};
if (!window.spid3r) {
  window.spid3r = {
    emit: (s) => {
      if (window.ipc && typeof window.ipc.postMessage === 'function') {
        window.ipc.postMessage(s);
      } else {
        throw new Error('IPC bridge unavailable');
      }
    }
  };
}
window.__spid3rReply = (id, resp) => {
  const p = _pending[id]; if (!p) return; delete _pending[id];
  resp.ok ? p.res(resp.data) : p.rej(resp.error);
};
function call(op, params = {}) {
  return new Promise((res, rej) => {
    const id = ++_id; _pending[id] = { res, rej };
    try {
      window.spid3r.emit(JSON.stringify({ op, id, params }));
    } catch (e) {
      delete _pending[id];
      rej(e);
    }
  });
}
function toast(msg, isBad) {
  const t = document.getElementById('toast');
  t.textContent = msg;
  t.classList.toggle('bad', !!isBad);
  t.classList.add('show');
  clearTimeout(t._h);
  t._h = setTimeout(() => t.classList.remove('show'), 3800);
}
function esc(s) {
  const d = document.createElement('div');
  d.textContent = s ?? '';
  return d.innerHTML.replace(/"/g, '&quot;').replace(/'/g, '&#39;');
}
function handleErr(e) { toast(String(e), true); }
function copyText(text, label) {
  if (!text) { toast('Nothing to copy.', true); return; }
  if (navigator.clipboard && navigator.clipboard.writeText) {
    navigator.clipboard.writeText(text).then(() => toast((label || 'Text') + ' copied')).catch(() => toast('Copy unavailable', true));
  } else {
    toast('Press Ctrl+C to copy');
  }
}
function fmtBytes(b) {
  const n = Math.max(0, Number(b) || 0);
  if (n < 1024) return n + ' B';
  if (n < 1024 * 1024) return (n / 1024).toFixed(1) + ' KB';
  return (n / (1024 * 1024)).toFixed(2) + ' MB';
}
function normPath(p) {
  return String(p || '').replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase();
}
function relPath(full, base) {
  const f = String(full || '');
  const b = String(base || '').replace(/[\\/]+$/, '');
  if (!b) return f;
  const fNorm = f.replace(/\\/g, '/');
  const bNorm = b.replace(/\\/g, '/');
  if (fNorm.toLowerCase().startsWith(bNorm.toLowerCase() + '/')) {
    return fNorm.slice(bNorm.length + 1);
  }
  return f;
}

document.addEventListener('contextmenu', (e) => {
  if (!['INPUT', 'TEXTAREA'].includes(e.target.tagName)) e.preventDefault();
});

const ICO = {
  overview: '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2"><rect x="3" y="3" width="7" height="7" rx="1.5"/><rect x="14" y="3" width="7" height="7" rx="1.5"/><rect x="14" y="14" width="7" height="7" rx="1.5"/><rect x="3" y="14" width="7" height="7" rx="1.5"/></svg>',
  language: '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2"><polyline points="16 18 22 12 16 6"/><polyline points="8 6 2 12 8 18"/></svg>',
  safety:   '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2"><path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/></svg>',
  config:   '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9c.26.6.85 1 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg>',
  audit:    '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="2"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><polyline points="14 2 14 8 20 8"/></svg>',
  pkg:      '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M21 16V8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16z"/><polyline points="3.27 6.96 12 12.01 20.73 6.96"/><line x1="12" y1="22.08" x2="12" y2="12"/></svg>',
  file:     '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/></svg>',
  proc:     '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polyline points="4 17 10 11 4 5"/><line x1="12" y1="19" x2="20" y2="19"/></svg>',
  net:      '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="12" cy="12" r="10"/><line x1="2" y1="12" x2="22" y2="12"/><path d="M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z"/></svg>',
  env:      '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M21 2l-2 2m-7.61 7.61a5.5 5.5 0 1 1-7.778 7.778 5.5 5.5 0 0 1 7.777-7.777zm0 0L15.5 7.5m0 0l3 3L22 7l-3-3m-3.5 3.5L19 4"/></svg>',
  cpu:      '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><rect x="4" y="4" width="16" height="16" rx="2"/><rect x="9" y="9" width="6" height="6"/><line x1="9" y1="1" x2="9" y2="4"/><line x1="15" y1="1" x2="15" y2="4"/><line x1="9" y1="20" x2="9" y2="23"/><line x1="15" y1="20" x2="15" y2="23"/><line x1="20" y1="9" x2="23" y2="9"/><line x1="20" y1="14" x2="23" y2="14"/><line x1="1" y1="9" x2="4" y2="9"/><line x1="1" y1="14" x2="4" y2="14"/></svg>',
  search:   '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="11" cy="11" r="8"/><line x1="21" y1="21" x2="16.65" y2="16.65"/></svg>',
  shield:   '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/></svg>',
  globe:    '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="12" cy="12" r="10"/><line x1="2" y1="12" x2="22" y2="12"/><path d="M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z"/></svg>',
  clock:    '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="12" cy="12" r="10"/><polyline points="12 6 12 12 16 14"/></svg>',
  layers:   '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polygon points="12 2 2 7 12 12 22 7 12 2"/><polyline points="2 17 12 22 22 17"/><polyline points="2 12 12 17 22 12"/></svg>',
  bolt:     '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polygon points="13 2 3 14 12 14 11 22 21 10 12 10 13 2"/></svg>',
  bug:      '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><rect x="8" y="6" width="8" height="14" rx="4"/><path d="M19 10h-3M8 10H5M19 15h-3M8 15H5M12 20v-3M9 6L7 4M15 6l2-2"/></svg>',
  db:       '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><ellipse cx="12" cy="5" rx="9" ry="3"/><path d="M21 12c0 1.66-4 3-9 3s-9-1.34-9-3"/><path d="M3 5v14c0 1.66 4 3 9 3s9-1.34 9-3V5"/></svg>',
  copy:     '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><rect x="9" y="9" width="13" height="13" rx="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/></svg>',
  warn:     '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M10.29 3.86L1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z"/><line x1="12" y1="9" x2="12" y2="13"/><line x1="12" y1="17" x2="12.01" y2="17"/></svg>',
  sun:      '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><circle cx="12" cy="12" r="5"/><line x1="12" y1="1" x2="12" y2="3"/><line x1="12" y1="21" x2="12" y2="23"/><line x1="4.22" y1="4.22" x2="5.64" y2="5.64"/><line x1="18.36" y1="18.36" x2="19.78" y2="19.78"/><line x1="1" y1="12" x2="3" y2="12"/><line x1="21" y1="12" x2="23" y2="12"/><line x1="4.22" y1="19.78" x2="5.64" y2="18.36"/><line x1="18.36" y1="5.64" x2="19.78" y2="4.22"/></svg>',
  moon:     '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z"/></svg>'
};

// ------------------------------------------------------------------ theme --
function applyTheme(mode) {
  const dark = mode === 'dark';
  document.documentElement.setAttribute('data-theme', dark ? 'dark' : 'light');
  const btn = document.getElementById('btn-theme');
  if (btn) {
    btn.innerHTML = dark ? ICO.sun : ICO.moon;
    btn.title = dark ? 'Switch to light theme' : 'Switch to dark theme';
  }
  try { localStorage.setItem('spid3r-control-theme', dark ? 'dark' : 'light'); } catch (_) {}
}
function toggleTheme() {
  const cur = document.documentElement.getAttribute('data-theme');
  applyTheme(cur === 'dark' ? 'light' : 'dark');
}
(function initTheme() {
  let saved = 'light';
  try { saved = localStorage.getItem('spid3r-control-theme') || 'light'; } catch (_) {}
  applyTheme(saved);
})();

const TAB_TITLES = {
  overview: 'Overview',
  language: 'Language',
  safety:   'Safety',
  config:   'Configuration',
  audit:    'Logs'
};
const TAB_ORDER = ['overview', 'language', 'safety', 'config', 'audit'];

let _activeTab = 'overview';
let _logAutoTimer = 0;

function switchTab(tab) {
  if (!TAB_TITLES[tab]) return;
  _activeTab = tab;
  document.querySelectorAll('nav button[data-tab]').forEach(x => x.classList.toggle('on', x.dataset.tab === tab));
  document.querySelectorAll('main section').forEach(s => s.classList.add('hidden'));
  document.getElementById('tab-' + tab).classList.remove('hidden');
  document.getElementById('top-title').textContent = TAB_TITLES[tab] || tab;
  document.getElementById('top-icon').innerHTML = ICO[tab] || ICO.overview;
  if (tab !== 'audit' && _logAutoTimer) {
    clearInterval(_logAutoTimer);
    _logAutoTimer = 0;
    const ab = document.getElementById('log-auto-btn');
    if (ab) ab.classList.remove('on');
  }
  if (tab === 'overview') refreshOverview();
  if (tab === 'language') loadLanguage();
  if (tab === 'safety') loadSafety();
  if (tab === 'config') loadConfig();
  if (tab === 'audit') loadAudit();
}

// ------------------------------------------------------------- overview --
function envCopyRow(icon, label, val, extraBadge) {
  const display = val || '—';
  const copyBtn = val
    ? '<button class="icon-btn" title="Copy ' + esc(label) + '" data-copy="' + esc(val) + '">' + ICO.copy + '</button>'
    : '';
  return '<div class="env-row" title="' + esc(display) + '">' +
    icon +
    '<div class="eb"><div class="ek">' + esc(label) + (extraBadge || '') + '</div>' +
    '<div class="ev selectable">' + esc(display) + '</div></div>' +
    copyBtn +
  '</div>';
}

async function refreshOverview() {
  try {
    const [s, sf] = await Promise.all([call('status'), call('safety_overview')]);
    const open = parseInt(sf.open, 10), total = parseInt(sf.total, 10);
    const navB = document.getElementById('nav-safety-badge');
    navB.textContent = open === 0 ? 'SAFE' : open + '/' + total;
    navB.className = 'nav-badge ' + (open === 0 ? 'ok' : 'warn');
    navB.title = open === 0 ? 'All capabilities restricted' : open + ' of ' + total + ' capabilities open';

    const envName = s.env || 'default';
    const engName = s.engine || 'vm';
    const jitName = s.jit || 'auto';
    document.getElementById('top-ver').innerHTML = '<span class="dot"></span>v' + esc(s.version);
    document.getElementById('top-env').textContent = 'env: ' + envName;

    const iniOk = s.ini_exists === 'true' && s.ini_valid === 'true';
    const iniVal = s.ini_exists === 'true' ? (s.ini_valid === 'true' ? 'Valid' : 'Invalid') : 'Default';
    const iniCls = iniOk ? 'ok' : (s.ini_exists === 'true' ? 'bad' : 'warn');

    const ovTag = document.getElementById('ov-status-tag');
    ovTag.className = 'tag ' + iniCls;
    ovTag.innerHTML = '<span class="dot"></span>' + (iniOk ? 'Ready' : iniVal);
    document.getElementById('ov-sub').textContent =
      (s.os_arch || 'host') + ' · language ' + (s.language || s.version) + ' · profile ' + envName;
    document.getElementById('ov-stat-ver').textContent = 'v' + s.version;
    document.getElementById('ov-stat-eng').textContent = engName;
    document.getElementById('ov-stat-jit').textContent = jitName;
    document.getElementById('ov-init-btn').classList.toggle('hidden', s.ini_exists === 'true');

    // Alerts (INI errors and/or security/typo advisories)
    const alertBox = document.getElementById('overview-alerts');
    if (s.ini_exists === 'true' && s.ini_valid !== 'true' && s.ini_errors) {
      alertBox.className = 'alert-box bad';
      alertBox.innerHTML = ICO.warn +
        '<div class="alert-box-body"><div class="alert-box-title">Configuration validation errors</div>' +
        '<div class="alert-box-lines selectable">' + esc(s.ini_errors) + '</div></div>' +
        '<div class="alert-box-actions"><button class="ghost" onclick="switchTab(\'config\')">Fix in Config</button></div>';
    } else if (s.advisories) {
      alertBox.className = 'alert-box';
      alertBox.innerHTML = ICO.warn +
        '<div class="alert-box-body"><div class="alert-box-title">Configuration advisories</div>' +
        '<div class="alert-box-lines selectable">' + esc(s.advisories) + '</div></div>' +
        '<div class="alert-box-actions"><button class="ghost" onclick="switchTab(\'safety\')">Review Safety</button></div>';
    } else {
      alertBox.className = 'hidden';
      alertBox.innerHTML = '';
    }

    const pmReady = s.spkm_gui_found === 'true';
    const pmCliOnly = !pmReady && s.spkm_found === 'true';
    const pmPill = document.getElementById('pm-pill');
    pmPill.className = 'tag ' + (pmReady ? 'ok' : 'warn');
    pmPill.textContent = pmReady ? 'Ready' : (pmCliOnly ? 'CLI only' : 'Missing');

    const pmKpiLabel = pmReady ? 'spkm Ready' : (pmCliOnly ? 'CLI only' : 'Not Found');
    const pmKpiSub = pmReady ? 'Click to open GUI' : (pmCliOnly ? 'spkm-gui missing' : 'Install spkm-gui');

    document.getElementById('overview-kpis').innerHTML =
      '<div class="kpi clickable" onclick="switchTab(\'language\')">' +
        '<div class="kpi-ico ok">' + ICO.cpu + '</div>' +
        '<div class="kpi-body"><div class="kpi-label">Spid3r</div><div class="kpi-val ok">v' + esc(s.version) + '</div><div class="kpi-sub">engine: ' + esc(engName) + ' · jit: ' + esc(jitName) + '</div></div>' +
      '</div>' +
      '<div class="kpi clickable" onclick="launchPackageManager()">' +
        '<div class="kpi-ico ' + (pmReady ? 'ok' : 'warn') + '">' + ICO.pkg + '</div>' +
        '<div class="kpi-body"><div class="kpi-label">Packages</div><div class="kpi-val ' + (pmReady ? 'ok' : 'warn') + '">' + pmKpiLabel + '</div><div class="kpi-sub">' + pmKpiSub + '</div></div>' +
      '</div>' +
      '<div class="kpi clickable" onclick="switchTab(\'config\')">' +
        '<div class="kpi-ico ' + iniCls + '">' + ICO.config + '</div>' +
        '<div class="kpi-body"><div class="kpi-label">spid3r.ini</div><div class="kpi-val ' + iniCls + '">' + iniVal + '</div><div class="kpi-sub">Click to configure</div></div>' +
      '</div>' +
      '<div class="kpi clickable" onclick="switchTab(\'safety\')">' +
        '<div class="kpi-ico ' + (open === 0 ? 'ok' : 'warn') + '">' + ICO.safety + '</div>' +
        '<div class="kpi-body"><div class="kpi-label">Safety</div><div class="kpi-val ' + (open === 0 ? 'ok' : 'warn') + '">' + (open === 0 ? 'Restricted' : open + ' / ' + total + ' Open') + '</div><div class="kpi-sub">Click to manage</div></div>' +
      '</div>';

    document.getElementById('env-actions').innerHTML =
      (s.ini_exists !== 'true' ? '<button class="act" onclick="initIni()">Create spid3r.ini</button>' : '') +
      '<button class="ghost" onclick="validateIni()">Validate</button>' +
      '<button class="ghost" onclick="refreshOverview()">Refresh</button>';

    const selfTag = s.selfhost_found === 'true'
      ? '<span class="tag ok" style="padding:1px 5px;font-size:9px">selfhost</span>' : '';
    const logTag = s.log_enabled === 'true'
      ? '<span class="tag ok" style="padding:1px 5px;font-size:9px">on</span>'
      : '<span class="tag warn" style="padding:1px 5px;font-size:9px">off</span>';

    const envEl = document.getElementById('overview-cards');
    envEl.innerHTML =
      envCopyRow(ICO.config, 'Config (spid3r.ini)', s.ini_path || 'defaults active', s.project_ini_path ? '<span class="tag purple" style="padding:1px 5px;font-size:9px">overlay</span>' : '') +
      envCopyRow(ICO.language, 'Toolchain (spid3r)', s.toolchain_exe || 'spid3r', selfTag) +
      envCopyRow(ICO.file, 'State Directory', s.state_dir || '') +
      envCopyRow(ICO.audit, 'Diagnostic Log', s.log_path || 'disabled', logTag) +
      envCopyRow(ICO.pkg, 'Package Manager (spkm)', s.spkm_path || 'not detected') +
      envCopyRow(ICO.cpu, 'Active Runtime', engName + ' · jit=' + jitName + ' · env=' + envName);

    envEl.querySelectorAll('[data-copy]').forEach(btn => {
      btn.addEventListener('click', () => copyText(btn.dataset.copy, 'Path'));
    });
  } catch (e) { handleErr(e); }
}

async function reloadIni() {
  try {
    const r = await call('config_reload');
    _cfgCache = null;
    toast(r.message);
    await refreshOverview();
    if (_activeTab === 'safety') await loadSafety();
    else if (_activeTab === 'config') await loadConfig(true);
    else if (_activeTab === 'audit') await loadAudit();
  } catch (e) { handleErr(e); }
}
async function validateIni() {
  try {
    const r = await call('config_validate');
    if (r.valid === 'true') {
      if (r.advisories) toast('Valid (with advisory: ' + r.advisories.split('\n')[0] + ')');
      else toast('Configuration valid');
    } else {
      toast('INI errors: ' + (r.errors || 'invalid'), true);
    }
    if (_activeTab === 'overview') await refreshOverview();
  } catch (e) { handleErr(e); }
}
async function resetAllConfig() {
  if (!confirm('Reset ALL spid3r.ini keys to defaults?')) return;
  try {
    const r = await call('config_reset_all', { section: '' });
    toast(r.message);
    await loadConfig(true);
    await refreshOverview();
  } catch (e) { handleErr(e); }
}
async function resetSectionConfig(sec) {
  if (!confirm('Reset all keys in [' + sec + '] to defaults?')) return;
  try {
    const r = await call('config_reset_all', { section: sec });
    toast(r.message);
    await loadConfig(true);
    await refreshOverview();
  } catch (e) { handleErr(e); }
}
async function initIni() {
  try {
    const r = await call('ini_init', { force: false });
    toast(r.message);
    await refreshOverview();
    if (_activeTab === 'config') await loadConfig(true);
  } catch (e) { handleErr(e); }
}
async function launchPackageManager(useProjectCwd) {
  const cwd = useProjectCwd ? (document.getElementById('lang-cwd')?.value.trim() || '') : '';
  try { const r = await call('launch_package_manager', { cwd }); toast(r.message); }
  catch (e) { handleErr(e); }
}
async function launchShell(useProjectCwd) {
  const cwd = useProjectCwd ? (document.getElementById('lang-cwd')?.value.trim() || '') : '';
  try { const r = await call('launch_shell', { cwd }); toast(r.message); }
  catch (e) { handleErr(e); }
}

// --------------------------------------------------------------- safety --
function denyFamily(key) { return key.startsWith('security.deny_'); }
function restrictValue(key) { return denyFamily(key) ? 'true' : 'false'; }
function openValue(key) { return denyFamily(key) ? 'false' : 'true'; }
function safetyIcon(key) {
  if (key.includes('filesystem')) return ICO.file;
  if (key.includes('process')) return ICO.proc;
  if (key.includes('network')) return ICO.net;
  return ICO.env;
}
function safetyShortHint(key, fallback) {
  if (key.includes('filesystem')) return 'Read & write local files';
  if (key.includes('process')) return 'Launch system commands';
  if (key.includes('network')) return 'Open TCP / HTTP connections';
  if (key.includes('environment')) return 'Read host env variables';
  return fallback;
}
const NATIVE_PRESETS = ['exec_shell', 'exec_capture', 'spawn_process', 'http_fetch', 'read_file', 'write_file', 'file_delete'];
function renderNativePresetChips() {
  const box = document.getElementById('safety-native-chips');
  const inp = document.getElementById('safety-disable-natives');
  if (!box || !inp) return;
  const active = new Set(inp.value.split(/[,;]/).map(s => s.trim()).filter(Boolean));
  box.innerHTML = NATIVE_PRESETS.map(name =>
    '<button type="button" class="policy-chip' + (active.has(name) ? ' active' : '') + '" data-native-chip="' + esc(name) + '">' + esc(name) + '</button>'
  ).join('');
  box.querySelectorAll('[data-native-chip]').forEach(btn => {
    btn.addEventListener('click', () => {
      const name = btn.dataset.nativeChip;
      const list = inp.value.split(/[,;]/).map(s => s.trim()).filter(Boolean);
      const idx = list.indexOf(name);
      if (idx >= 0) list.splice(idx, 1);
      else list.push(name);
      inp.value = list.join(', ');
      renderNativePresetChips();
    });
  });
}

let _safetyKeys = [];
async function loadSafety() {
  try {
    const s = await call('safety_overview');
    const open = parseInt(s.open, 10), total = parseInt(s.total, 10);
    const navB = document.getElementById('nav-safety-badge');
    navB.textContent = open === 0 ? 'SAFE' : open + '/' + total;
    navB.className = 'nav-badge ' + (open === 0 ? 'ok' : 'warn');

    const banner = document.getElementById('safety-banner');
    banner.className = 'hero-card safety-hero-card ' + (open === 0 ? 'all-safe' : 'some-open');
    banner.innerHTML =
      '<div class="hero-ico ' + (open === 0 ? 'green' : 'amber') + '">' + ICO.safety + '</div>' +
      '<div class="hero-main">' +
        '<div class="hero-title">Script Safety &amp; Policy ' +
          '<span class="tag blue">VM &amp; Tree Policy</span>' +
          '<span class="tag ' + (open === 0 ? 'ok' : 'warn') + '">' + (open === 0 ? 'Protected' : open + ' of ' + total + ' Open') + '</span>' +
        '</div>' +
        '<div class="hero-sub">Controls apply to script engines (VM &amp; Tree). Native AOT binaries run with OS user authority.</div>' +
      '</div>' +
      '<div class="hero-stats">' +
        (open > 0 ? '<button class="act" onclick="restrictAllSafety()">Restrict All</button>' : '') +
        (open < total ? '<button class="ghost" onclick="allowAllSafety()">Allow All</button>' : '') +
      '</div>';

    const advBox = document.getElementById('safety-advisories');
    if (s.advisories) {
      advBox.className = 'alert-box';
      advBox.innerHTML = ICO.warn +
        '<div class="alert-box-body"><div class="alert-box-title">Security advisory</div>' +
        '<div class="alert-box-lines selectable">' + esc(s.advisories) + '</div></div>';
    } else {
      advBox.className = 'hidden';
      advBox.innerHTML = '';
    }

    const list = document.getElementById('safety-list');
    list.innerHTML = '';
    _safetyKeys = [];
    for (const row of (s.items || '').split('\n')) {
      if (!row) continue;
      const [key, state, label, consequence] = row.split('|');
      _safetyKeys.push(key);
      const isOpen = state === 'open';
      const card = document.createElement('div');
      card.className = 'safety-card' + (isOpen ? ' open-card' : '');
      card.innerHTML =
        '<div class="safety-ico ' + (isOpen ? 'open' : 'safe') + '">' + safetyIcon(key) + '</div>' +
        '<div class="safety-info">' +
          '<b>' + esc(label) + '</b>' +
          '<div class="s-hint">' + esc(safetyShortHint(key, consequence)) + '</div>' +
          '<div class="s-key">' + esc(key) + '</div>' +
        '</div>' +
        '<div class="safety-ctl">' +
          '<span class="tag ' + (isOpen ? 'bad' : 'ok') + '">' + (isOpen ? 'OPEN' : 'SAFE') + '</span>' +
          '<div class="safety-switch-row">' +
            '<span class="safety-state-text ' + (isOpen ? 'open' : 'safe') + '">' + (isOpen ? 'Allowed' : 'Blocked') + '</span>' +
            '<label class="switch' + (isOpen ? ' dangerous' : '') + '">' +
              '<input type="checkbox" data-safety="' + esc(key) + '"' + (isOpen ? ' checked' : '') + '>' +
              '<span></span>' +
            '</label>' +
          '</div>' +
        '</div>';
      list.appendChild(card);
    }
    list.querySelectorAll('input[data-safety]').forEach(cb => {
      cb.addEventListener('change', () => toggleSafety(cb.dataset.safety, cb.checked));
    });

    const bdEl = document.getElementById('safety-basedir');
    const dnEl = document.getElementById('safety-disable-natives');
    if (bdEl && document.activeElement !== bdEl) bdEl.value = s.basedir || '';
    if (dnEl && document.activeElement !== dnEl) dnEl.value = s.disable_natives || '';
    renderNativePresetChips();
  } catch (e) { handleErr(e); }
}
async function toggleSafety(key, wantOpen) {
  const val = wantOpen ? openValue(key) : restrictValue(key);
  if (wantOpen && !confirm('Allow ' + key + '?')) { loadSafety(); return; }
  try {
    const r = await call('config_set', { key, value: val });
    toast(r.message);
    _cfgCache = null;
    await loadSafety(); await refreshOverview();
  } catch (e) { handleErr(e); await loadSafety(); }
}
async function restrictAllSafety() {
  try {
    const r = await call('safety_restrict_all');
    toast(r.message || 'All capabilities restricted');
    _cfgCache = null;
    await loadSafety(); await refreshOverview();
  } catch (e) { handleErr(e); await loadSafety(); }
}
async function allowAllSafety() {
  if (!confirm('Allow ALL script capabilities (filesystem, process, network, environment)?')) return;
  try {
    const r = await call('safety_allow_all');
    toast(r.message || 'All capabilities allowed');
    _cfgCache = null;
    await loadSafety(); await refreshOverview();
  } catch (e) { handleErr(e); await loadSafety(); }
}
async function saveSafetyPolicy(key, inputId) {
  const el = document.getElementById(inputId);
  if (!el) return;
  try {
    const r = await call('config_set', { key, value: el.value.trim() });
    toast(r.message);
    _cfgCache = null;
    await loadSafety(); await refreshOverview();
  } catch (e) { handleErr(e); }
}
async function clearSafetyPolicy(key, inputId) {
  const el = document.getElementById(inputId);
  if (!el) return;
  el.value = '';
  await saveSafetyPolicy(key, inputId);
}

// ---------------------------------------------------------------- config --
const SECTION_TITLES = {
  spid3r: 'Core [spid3r]', runtime: 'Runtime [runtime]',
  net: 'Network [net]', memory: 'Memory [memory]',
  debug: 'Debug [debug]', errors: 'Errors [errors]',
  logging: 'Logging [logging]', modules: 'Modules [modules]',
  security: 'Security [security]', packages: 'Packages [packages]',
  paths: 'Paths [paths]', cache: 'Cache [cache]',
  jit: 'JIT [jit]'
};
const SEC_STYLE = {
  spid3r:   { icon: ICO.cpu,    cls: 'green',  sub: 'Core engine, environment and language defaults' },
  runtime:  { icon: ICO.clock,  cls: 'blue',   sub: 'Execution limits, timeouts and runtime defaults' },
  net:      { icon: ICO.globe,  cls: 'blue',   sub: 'Networking, HTTP server and client limits' },
  memory:   { icon: ICO.layers, cls: 'purple', sub: 'Heap, allocation caps and garbage collection' },
  debug:    { icon: ICO.bug,    cls: 'warn',   sub: 'Diagnostics, tracing and debug output' },
  errors:   { icon: ICO.bolt,   cls: 'bad',    sub: 'Error reporting, traces and recovery' },
  logging:  { icon: ICO.audit,  cls: 'muted',  sub: 'Log files, verbosity and rotation' },
  modules:  { icon: ICO.file,   cls: 'green',  sub: 'Import roots and module loading' },
  security: { icon: ICO.shield, cls: 'bad',    sub: 'Sandbox, basedir and denied capabilities' },
  packages: { icon: ICO.pkg,    cls: 'green',  sub: 'Package manager, registries and installs' },
  paths:    { icon: ICO.file,   cls: 'blue',   sub: 'Config, cache and state locations' },
  cache:    { icon: ICO.db,     cls: 'warn',   sub: 'Bytecode and build cache behaviour' },
  jit:      { icon: ICO.cpu,    cls: 'purple', sub: 'JIT compilation mode and thresholds' }
};
let _cfgSection = 'all';
let _cfgModOnly = false;
let _cfgCache = null;
let _cfgStatus = null;
let _iniDrawerOpen = false;

function toggleModOnly() {
  _cfgModOnly = !_cfgModOnly;
  document.getElementById('cfg-mod-only').classList.toggle('on', _cfgModOnly);
  renderConfig();
}
async function toggleIniDrawer() {
  _iniDrawerOpen = !_iniDrawerOpen;
  document.getElementById('cfg-ini-drawer').classList.toggle('hidden', !_iniDrawerOpen);
  document.getElementById('cfg-ini-toggle').classList.toggle('on', _iniDrawerOpen);
  if (_iniDrawerOpen) await loadIniDrawer();
}
async function loadIniDrawer() {
  try {
    const info = await call('ini_info');
    const cands = (info.candidates || '').split('\n').filter(Boolean);
    const active = info.active || '';
    const box = document.getElementById('cfg-ini-cands');
    const envCount = _cfgCache ? _cfgCache.filter(k => k.env_overridden).length : 0;
    const envName = (_cfgStatus && _cfgStatus.env) ? _cfgStatus.env : 'default';
    document.getElementById('cfg-env-summary').textContent =
      'env: ' + envName + (envCount ? ' · ' + envCount + ' env override' + (envCount === 1 ? '' : 's') : '');
    if (!cands.length) {
      box.innerHTML = '<div class="ini-cand">No candidate paths configured.</div>';
      return;
    }
    const candsHtml = cands.map((p, idx) => {
      const isActive = active && normPath(p) === normPath(active);
      return '<div class="ini-cand' + (isActive ? ' active' : '') + '">' +
        '<span class="num">' + (idx + 1) + '.</span>' +
        '<span class="pth selectable" title="' + esc(p) + '">' + esc(p) + '</span>' +
        (isActive ? '<span class="tag ok">ACTIVE</span>' : '<span class="tag">fallback</span>') +
      '</div>';
    }).join('');
    const projHtml = info.project_active
      ? '<div class="ini-cand active" style="border-color:var(--purple-line);background:var(--purple-soft)">' +
          '<span class="num">L3</span>' +
          '<span class="pth selectable" title="' + esc(info.project_active) + '">' + esc(info.project_active) + '</span>' +
          '<span class="tag purple">PROJECT OVERLAY</span>' +
        '</div>'
      : '';
    box.innerHTML = candsHtml + projHtml;
  } catch (e) { handleErr(e); }
}
function pickCfgSection(sec) { _cfgSection = sec; renderConfig(); }
function clearCfgFilter() {
  const el = document.getElementById('cfg-filter');
  el.value = '';
  document.getElementById('cfg-clear').classList.add('hidden');
  renderConfig();
  el.focus();
}
function onCfgFilterInput() {
  const el = document.getElementById('cfg-filter');
  document.getElementById('cfg-clear').classList.toggle('hidden', !el.value);
  renderConfig();
}
function resetCfgFilters() {
  _cfgModOnly = false;
  _cfgSection = 'all';
  document.getElementById('cfg-mod-only').classList.remove('on');
  document.getElementById('cfg-filter').value = '';
  document.getElementById('cfg-clear').classList.add('hidden');
  renderConfig();
}

async function loadConfig(force = false) {
  try {
    if (force || !_cfgCache) {
      const [s, st] = await Promise.all([call('config_list'), call('status')]);
      _cfgStatus = st;
      const rows = [];
      if (Array.isArray(s.items)) {
        for (const it of s.items) {
          const sec = it.key.split('.')[0];
          rows.push({
            key: it.key, keyLow: it.key.toLowerCase(), sec, kind: it.kind,
            value: it.value, def: it.default, desc: it.desc,
            descLow: (it.desc || '').toLowerCase(), options: it.options || '',
            reload: it.reload, frozen: it.frozen === true || it.frozen === 'true',
            env_overridden: it.env_overridden === true || it.env_overridden === 'true',
            project_overridden: it.project_overridden === true || it.project_overridden === 'true',
            scope: it.scope || 'all',
            min: it.min ?? '', max: it.max ?? '',
            modified: it.value !== it.default
          });
        }
      } else {
        for (const row of s.keys.split('\n')) {
          if (!row) continue;
          const [key, kind, value, def, desc, options, reload, frozen] = row.split('|');
          const sec = key.split('.')[0];
          rows.push({
            key, keyLow: key.toLowerCase(), sec, kind, value, def, desc,
            descLow: (desc || '').toLowerCase(), options, reload,
            frozen: frozen === 'true', env_overridden: false, project_overridden: false, scope: 'all',
            min: '', max: '',
            modified: value !== def
          });
        }
      }
      _cfgCache = rows;
    } else if (!_cfgStatus) {
      _cfgStatus = await call('status');
    }
    renderConfig();
    if (_iniDrawerOpen) await loadIniDrawer();
  } catch (e) { handleErr(e); }
}

function renderCfgHeader(modCount, sectionCount) {
  const total = _cfgCache ? _cfgCache.length : 0;
  document.getElementById('cfg-stat-total').textContent = total;
  document.getElementById('cfg-stat-mod').textContent = modCount;
  document.getElementById('cfg-stat-sections').textContent = sectionCount;
  const st = _cfgStatus;
  if (!st) return;
  const pathEl = document.getElementById('cfg-ini-path');
  const valEl = document.getElementById('cfg-validity');
  const initBtn = document.getElementById('cfg-init-btn');
  const exists = st.ini_exists === 'true';
  const valid = st.ini_valid === 'true';
  pathEl.textContent = st.ini_path || 'defaults (no spid3r.ini yet)';
  pathEl.title = st.ini_path || '';
  if (!exists) {
    valEl.className = 'tag warn';
    valEl.innerHTML = '<span class="dot"></span>Defaults';
    valEl.title = 'No spid3r.ini yet — built-in defaults apply';
  } else if (valid) {
    valEl.className = 'tag ok';
    valEl.innerHTML = '<span class="dot"></span>Valid';
    valEl.title = 'spid3r.ini is valid';
  } else {
    valEl.className = 'tag bad';
    valEl.innerHTML = '<span class="dot"></span>Invalid';
    valEl.title = st.ini_errors || 'spid3r.ini has errors';
  }
  if (initBtn) initBtn.classList.toggle('hidden', exists);
}

function renderConfig() {
  if (!_cfgCache) return;
  const filter = document.getElementById('cfg-filter').value.toLowerCase();
  const allSecs = [];
  const groups = {};
  let modCount = 0;
  for (const k of _cfgCache) {
    if (!allSecs.includes(k.sec)) allSecs.push(k.sec);
    if (k.modified) modCount++;
    if (_cfgModOnly && !k.modified) continue;
    if (_cfgSection !== 'all' && k.sec !== _cfgSection) continue;
    if (filter && !k.keyLow.includes(filter) && !k.descLow.includes(filter)) continue;
    (groups[k.sec] = groups[k.sec] || []).push(k);
  }
  if (_cfgSection !== 'all' && !allSecs.includes(_cfgSection)) _cfgSection = 'all';
  renderCfgHeader(modCount, allSecs.length);

  document.getElementById('cfg-mod-only').textContent = 'Modified (' + modCount + ')';
  document.getElementById('cfg-pills').innerHTML =
    '<button class="cfg-pill' + (_cfgSection === 'all' ? ' on' : '') + '" onclick="pickCfgSection(\'all\')">All<span class="n">' + _cfgCache.length + '</span></button>' +
    allSecs.map(sec => {
      const n = _cfgCache.filter(k => k.sec === sec).length;
      return '<button class="cfg-pill' + (_cfgSection === sec ? ' on' : '') + '" onclick="pickCfgSection(\'' + esc(sec) + '\')">' + esc(sec) + '<span class="n">' + n + '</span></button>';
    }).join('');

  const entries = Object.entries(groups);
  const shown = entries.reduce((n, [, keys]) => n + keys.length, 0);
  document.getElementById('cfg-result-count').textContent =
    'Showing ' + shown + ' of ' + _cfgCache.length + ' settings' +
    (modCount ? ' · ' + modCount + ' modified' : '') +
    (filter ? ' · filter “' + filter + '”' : '');
  const root = document.getElementById('config-groups');
  root.innerHTML = '';
  if (entries.length === 0) {
    root.classList.add('single');
    root.innerHTML =
      '<div class="empty-state">' + ICO.search +
      '<b>No matching settings</b>' +
      '<p>No setting matches the current search and filters. Try a different term or reset the filters.</p>' +
      '<button class="ghost" onclick="resetCfgFilters()">Clear filters</button>' +
      '</div>';
    return;
  }

  const useSingle = entries.length === 1;
  root.classList.toggle('single', useSingle);
  const colCount = useSingle ? 1 : 2;
  const cols = [];
  const weights = [];
  for (let i = 0; i < colCount; i++) {
    const c = document.createElement('div');
    c.className = 'cfg-col';
    root.appendChild(c);
    cols.push(c);
    weights.push(0);
  }

  // Deterministic weight-balanced 2-column assignment (no hidden-DOM jitter).
  for (const [sec, keys] of entries) {
    const style = SEC_STYLE[sec] || { icon: ICO.config, cls: 'muted', sub: '' };
    const secMod = keys.filter(k => k.modified).length;
    const card = document.createElement('div');
    card.className = 'cfg-card';
    card.innerHTML =
      '<div class="cfg-card-head">' +
        '<div class="cfg-sec-ico ' + style.cls + '">' + style.icon + '</div>' +
        '<div class="cfg-sec-title"><h2>' + esc(SECTION_TITLES[sec] || sec) + '</h2>' +
          (style.sub ? '<small>' + esc(style.sub) + '</small>' : '') +
        '</div>' +
        '<div class="cfg-sec-meta">' +
          (secMod ? '<span class="tag warn">' + secMod + ' mod</span><button class="ghost" data-reset-sec="' + esc(sec) + '" title="Reset [' + esc(sec) + '] to defaults">Reset</button>' : '') +
          '<span class="tag">' + keys.length + '</span>' +
        '</div>' +
      '</div>' +
      '<div class="cfg-card-body"></div>';
    const body = card.querySelector('.cfg-card-body');
    for (const k of keys) {
      const row = document.createElement('div');
      row.className = 'item' + (k.modified ? ' modified' : '');
      const hasRange = k.kind === 'Int' && (k.min !== '' || k.max !== '');
      const rangeBadge = hasRange
        ? '<span class="tag" title="Allowed integer range">' + esc((k.min !== '' ? k.min : '−∞') + '–' + (k.max !== '' ? k.max : '∞')) + '</span>'
        : '';
      let editor;
      if (k.kind === 'Bool') {
        editor = '<label class="switch"><input type="checkbox" data-bool="' + esc(k.key) + '"' + (k.value === 'true' ? ' checked' : '') + '><span></span></label>';
      } else if (k.kind === 'Enum' && k.options) {
        editor = '<select data-enum="' + esc(k.key) + '">' +
          k.options.split(',').map(o => '<option' + (o === k.value ? ' selected' : '') + '>' + esc(o) + '</option>').join('') + '</select>';
      } else if (k.kind === 'Int') {
        const minAttr = k.min !== '' ? ' min="' + esc(k.min) + '"' : '';
        const maxAttr = k.max !== '' ? ' max="' + esc(k.max) + '"' : '';
        editor = '<input type="number"' + minAttr + maxAttr + ' data-num="' + esc(k.key) + '" data-orig="' + esc(k.value) + '" value="' + esc(k.value) + '"><button class="ghost" data-set="' + esc(k.key) + '">Set</button>';
      } else {
        editor = '<input type="text" data-text="' + esc(k.key) + '" data-orig="' + esc(k.value) + '" value="' + esc(k.value) + '" spellcheck="false"><button class="ghost" data-set="' + esc(k.key) + '">Set</button>';
      }
      const short = k.key.split('.').slice(1).join('.') || k.key;
      row.innerHTML =
        '<div class="info">' +
          '<div class="name-row"><span class="name">' + esc(short) + '</span><span class="keycode">' + esc(k.key) + '</span></div>' +
          '<div class="desc">' + esc(k.desc) + '</div>' +
          '<div class="key">' +
            rangeBadge +
            (k.reload === 'startup' ? '<span class="tag" title="Requires process restart to take effect">restart</span>' : '') +
            (k.frozen ? '<span class="tag" title="Cannot be weakened by scripts at runtime">frozen</span>' : '') +
            (k.scope === 'vm_tree' ? '<span class="tag blue" title="Enforced in VM &amp; Tree engines (not AOT binaries)">VM/Tree</span>' : '') +
            (k.project_overridden ? '<span class="tag purple" title="Overridden by auto-discovered project-root spid3r.ini overlay">project ini</span>' : '') +
            (k.env_overridden ? '<span class="tag warn" title="Overridden by SPID3R_* process environment variable; resetting INI will not clear the env var">env override</span>' : '') +
            (k.modified ? '<span class="tag warn">modified ' + (k.env_overridden ? '<a class="mod-link" data-reset="' + esc(k.key) + '">reset ini</a>' : '<a class="mod-link" data-reset="' + esc(k.key) + '">reset</a>') + '</span>' : '') +
          '</div>' +
        '</div>' +
        '<div class="ctl" title="Default: ' + esc(k.def || '(empty)') + '">' + editor + '</div>';
      body.appendChild(row);
    }
    let idx = 0;
    for (let i = 1; i < colCount; i++) if (weights[i] < weights[idx]) idx = i;
    cols[idx].appendChild(card);
    weights[idx] += 2 + keys.length;
  }

  root.querySelectorAll('[data-reset-sec]').forEach(btn =>
    btn.addEventListener('click', () => resetSectionConfig(btn.dataset.resetSec)));
  root.querySelectorAll('input[data-bool]').forEach(cb =>
    cb.addEventListener('change', () => setKey(cb.dataset.bool, cb.checked ? 'true' : 'false')));
  root.querySelectorAll('select[data-enum]').forEach(sel =>
    sel.addEventListener('change', () => setKey(sel.dataset.enum, sel.value)));
  root.querySelectorAll('[data-set]').forEach(btn =>
    btn.addEventListener('click', () => {
      const key = btn.dataset.set;
      const el = root.querySelector('[data-num="' + CSS.escape(key) + '"], [data-text="' + CSS.escape(key) + '"]');
      if (el) setKey(key, el.value);
    }));
  root.querySelectorAll('[data-num], [data-text]').forEach(el => {
    const key = el.dataset.num || el.dataset.text;
    const syncDirty = () => {
      const isDirty = el.value !== el.dataset.orig;
      el.classList.toggle('dirty', isDirty);
      const btn = root.querySelector('[data-set="' + CSS.escape(key) + '"]');
      if (btn) {
        btn.textContent = isDirty ? 'Apply' : 'Set';
        btn.className = isDirty ? 'act' : 'ghost';
      }
    };
    el.addEventListener('input', syncDirty);
    el.addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter') {
        ev.preventDefault();
        setKey(key, el.value);
      } else if (ev.key === 'Escape' && el.value !== el.dataset.orig) {
        ev.preventDefault();
        ev.stopPropagation();
        el.value = el.dataset.orig;
        syncDirty();
      }
    });
  });
  root.querySelectorAll('[data-reset]').forEach(a =>
    a.addEventListener('click', (ev) => { ev.preventDefault(); resetKey(a.dataset.reset); }));
}
async function setKey(key, value) {
  try { const r = await call('config_set', { key, value }); toast(r.message); await loadConfig(true); await refreshOverview(); }
  catch (e) { handleErr(e); await loadConfig(true); }
}
async function resetKey(key) {
  try { const r = await call('config_reset', { key }); toast(r.message); await loadConfig(true); await refreshOverview(); }
  catch (e) { handleErr(e); }
}

// ------------------------------------------------------------- language --
const LANG_CMD_HINTS = {
  run: 'Execute a program on the VM — add --sandbox to deny filesystem, process, network and environment access.',
  check: 'Type-check and lint a source file without running it.',
  compile: 'Compile source to a .matrixc bytecode artifact.',
  build: 'Build a native or single-file app (use --release for an optimized build).',
  test: 'Run the project test suite (file argument optional).',
  fmt: 'Format source files in place (auto-reloads the editor buffer if open).',
  doc: 'Generate documentation for a module or file (file argument optional).',
  disasm: 'Disassemble a .matrixc bytecode file.',
  exec: 'Execute a .matrixc bytecode file.',
  modules: 'List resolved modules and import roots.',
  init: 'Create a new project in the project folder.',
  install: 'Install dependencies from spider.toml into vendor/.',
  pack: 'Package the project into a .spkg archive.',
  unpack: 'Extract a .spkg archive.',
  dist: 'Build distribution artifacts.',
  bench: 'Run benchmarks (file argument optional).',
  info: 'Show toolchain and environment information.',
  version: 'Print the toolchain version.',
  neofetch: 'Show a compact toolchain summary.',
  magic: 'Run the magic compatibility helper.',
  bundle: 'Bundle a project for distribution (file argument optional).',
  tokens: 'Dump the token stream for a source file.',
  parse: 'Dump the parsed AST for a source file.',
  add: 'Add a package dependency.',
  remove: 'Remove a package dependency.',
  list: 'List installed packages.',
  search: 'Search the package registry.',
  show: 'Show details for a package.',
  outdated: 'List packages with newer versions.',
  publish: 'Publish the package to the registry.',
  audit: 'Audit dependencies for known issues.',
  cache: 'Manage the build and bytecode cache.',
  freeze: 'Freeze resolved dependency versions.',
  tree: 'Show the dependency tree.',
  verify: 'Verify vendored package checksums.',
  'verify-runtime': 'Verify the installed runtime payload.',
  tool: 'Run a toolchain helper.',
  help: 'Print CLI usage and command help.'
};
const CMD_GROUPS = [
  ['Run & Check', ['run', 'check', 'exec', 'magic']],
  ['Build & Bundle', ['compile', 'build', 'bundle', 'pack', 'unpack', 'dist']],
  ['Quality & Docs', ['test', 'fmt', 'doc', 'bench']],
  ['Packages & Project', ['init', 'install', 'add', 'remove', 'list', 'search', 'show', 'outdated', 'tree', 'verify', 'audit', 'freeze', 'cache', 'publish', 'tool']],
  ['Inspect & Oracle', ['modules', 'disasm', 'tokens', 'parse', 'info', 'neofetch', 'version', 'verify-runtime', 'help']]
];
const NO_FILE_CMDS = [
  'version', 'help', 'info', 'neofetch', 'init', 'install', 'tree', 'verify',
  'pack', 'dist', 'add', 'remove', 'search', 'publish', 'audit', 'cache',
  'freeze', 'list', 'outdated', 'show', 'tool'
];
const OPTIONAL_FILE_CMDS = ['test', 'bench', 'fmt', 'doc', 'bundle', 'magic', 'verify-runtime'];
const FILE_CONSUMING_CMDS = ['run', 'check', 'compile', 'build', 'fmt', 'test', 'bench', 'doc', 'bundle', 'tokens', 'parse', 'modules'];

let _langReady = false;
let _langDirty = false;
let _langOpenPath = '';
let _langRawOutput = '(ready)';

function langBaseName(p) {
  const s = String(p || '');
  const i = Math.max(s.lastIndexOf('/'), s.lastIndexOf('\\'));
  return i >= 0 ? (s.slice(i + 1) || s) : (s || 'untitled');
}
function langParams(cmd, args) {
  return {
    cmd,
    args,
    file: document.getElementById('lang-file').value.trim(),
    cwd: document.getElementById('lang-cwd').value.trim()
  };
}
function populateCmdSelect(cmdList) {
  const sel = document.getElementById('lang-cmd');
  const available = new Set(cmdList.filter(Boolean));
  const used = new Set();
  let html = '';
  for (const [label, cmds] of CMD_GROUPS) {
    const present = cmds.filter(c => available.has(c));
    if (!present.length) continue;
    html += '<optgroup label="' + esc(label) + '">';
    for (const c of present) {
      used.add(c);
      html += '<option value="' + esc(c) + '">' + esc(c) + '</option>';
    }
    html += '</optgroup>';
  }
  const rest = cmdList.filter(c => c && !used.has(c));
  if (rest.length) {
    html += '<optgroup label="Other">';
    for (const c of rest) html += '<option value="' + esc(c) + '">' + esc(c) + '</option>';
    html += '</optgroup>';
  }
  sel.innerHTML = html;
}
function updateLangCmdHint() {
  const cmd = document.getElementById('lang-cmd').value;
  const hint = LANG_CMD_HINTS[cmd] || 'Run the selected toolchain command with the given flags and file.';
  const el = document.getElementById('lang-cmd-hint-text');
  if (el) el.textContent = hint;
}
function setLangDirty(v) {
  _langDirty = !!v;
  const tag = document.getElementById('lang-dirty');
  if (tag) tag.classList.toggle('hidden', !_langDirty);
}
function syncGutter() {
  const ta = document.getElementById('lang-src');
  const g = document.getElementById('lang-gutter');
  if (!ta || !g) return;
  const lines = ta.value ? ta.value.split('\n').length : 1;
  const nums = [];
  for (let i = 1; i <= lines; i++) nums.push(i);
  g.textContent = nums.join('\n');
  g.scrollTop = ta.scrollTop;
}
function updateEditorStatus() {
  const ta = document.getElementById('lang-src');
  if (!ta) return;
  const val = ta.value;
  const pos = ta.selectionStart || 0;
  const before = val.slice(0, pos);
  const line = before.split('\n').length;
  const col = pos - before.lastIndexOf('\n');
  const lines = val ? val.split('\n').length : 0;
  const status = document.getElementById('lang-editor-status');
  if (status) status.textContent = 'Ln ' + line + ', Col ' + col + ' · ' + lines + ' line' + (lines === 1 ? '' : 's') + ' · ' + val.length + ' chars';
  const sLines = document.getElementById('lang-stat-lines');
  if (sLines) sLines.textContent = lines;
  const sCursor = document.getElementById('lang-stat-cursor');
  if (sCursor) sCursor.textContent = 'Ln ' + line + ', Col ' + col;
  syncGutter();
}
function resolvedEditorTarget() {
  const f = document.getElementById('lang-file').value.trim();
  if (!f) return '';
  if (/^[A-Za-z]:[\\/]/.test(f) || f.startsWith('/')) return normPath(f);
  const cwd = document.getElementById('lang-cwd').value.trim();
  return cwd ? normPath(cwd + '/' + f) : normPath(f);
}
async function loadLanguage() {
  try {
    const s = await call('lang_info');
    const found = s.found === 'true';
    const info = document.getElementById('lang-info');
    info.className = 'tag ' + (found ? 'ok' : 'bad');
    info.innerHTML = '<span class="dot"></span>' + esc(found ? s.version.split('\n')[0] : 'spid3r not found');
    info.title = s.exe;
    const exeEl = document.getElementById('lang-exe');
    exeEl.textContent = found ? s.exe : 'Toolchain not found — install spid3r or add it to PATH';
    exeEl.title = s.exe || '';
    if (!_langReady) {
      populateCmdSelect((s.commands || '').split(',').filter(Boolean));
      if (!document.getElementById('lang-cwd').value) document.getElementById('lang-cwd').value = s.cwd;
      _langReady = true;
    }
    updateLangCmdHint();
    updateEditorStatus();
  } catch (e) { handleErr(e); }
}
async function langScan() {
  const dir = document.getElementById('lang-cwd').value.trim();
  try {
    const r = await call('lang_files', { dir });
    const items = r.files ? r.files.split('\n').filter(Boolean) : [];
    const base = r.dir || dir;
    document.getElementById('lang-pick').innerHTML =
      '<option value="">' + items.length + ' file' + (items.length === 1 ? '' : 's') + '…</option>' +
      items.map(f => '<option value="' + esc(f) + '" title="' + esc(f) + '">' + esc(relPath(f, base)) + '</option>').join('');
    document.getElementById('lang-stat-files').textContent = items.length;
    toast('Found ' + items.length + ' file(s)');
  } catch (e) { handleErr(e); }
}
function copyLangOutput() {
  copyText(_langRawOutput, 'Output');
}
function clearLangOutput() {
  _langRawOutput = '';
  document.getElementById('lang-out').textContent = '(cleared)';
  document.getElementById('lang-status').classList.add('hidden');
  document.getElementById('lang-out-foot').textContent = 'Cleared · ready';
}
async function langExec(cmd, args, noFile) {
  const out = document.getElementById('lang-out');
  const st = document.getElementById('lang-status');
  const foot = document.getElementById('lang-out-foot');
  const p = langParams(cmd, args);
  if (noFile) p.file = '';

  // Auto-save dirty editor buffer when running a file-consuming command on it.
  if (!noFile && p.file && _langDirty && _langOpenPath && FILE_CONSUMING_CMDS.includes(cmd)) {
    if (resolvedEditorTarget() === _langOpenPath) {
      const saved = await langSave(true);
      if (!saved) return;
    }
  }

  const cmdline = 'spid3r ' + cmd + (args ? ' ' + args : '') + (p.file ? ' ' + p.file : '');
  _langRawOutput = '$ ' + cmdline + ' …';
  out.innerHTML = '<div class="out-cmd">$ ' + esc(cmdline) + ' <span class="out-running">running…</span></div>';
  foot.textContent = 'Running ' + cmd + '…';
  st.classList.add('hidden');
  const runBtn = document.getElementById('lang-run-btn');
  if (runBtn) runBtn.disabled = true;
  try {
    const r = await call('lang_exec', p);
    _langRawOutput = '$ ' + (r.command || cmdline) + '\n\n' + (r.stdout || '') + (r.stderr ? '\n[stderr]\n' + r.stderr : '');
    let html = '<div class="out-cmd">$ ' + esc(r.command || cmdline) + '</div>';
    if (r.stdout) html += '<div class="out-stdout">' + esc(r.stdout) + '</div>';
    if (r.stderr) html += '<div class="out-stderr"><span class="out-stderr-tag">stderr</span>' + esc(r.stderr) + '</div>';
    if (!r.stdout && !r.stderr) html += '<div class="out-empty">(no output)</div>';
    out.innerHTML = html;
    out.scrollTop = 0;
    const ok = String(r.code) === '0';
    st.className = 'tag ' + (ok ? 'ok' : 'bad');
    st.textContent = 'exit ' + r.code + ' · ' + r.ms + ' ms';
    st.classList.remove('hidden');
    const outLines = r.stdout ? r.stdout.split('\n').length : 0;
    const errLines = r.stderr ? r.stderr.split('\n').length : 0;
    foot.textContent = (ok ? 'Succeeded' : 'Exited ' + r.code) + ' · ' + r.ms + ' ms · ' + outLines + ' stdout / ' + errLines + ' stderr lines';

    // Keep open editor buffer in sync after successful `spid3r fmt`.
    if (ok && cmd === 'fmt' && p.file && _langOpenPath && resolvedEditorTarget() === _langOpenPath) {
      await langOpen(true);
      toast('Formatted and reloaded ' + langBaseName(p.file));
    }
    return r;
  } catch (e) {
    _langRawOutput = String(e);
    out.innerHTML = '<div class="out-cmd">$ ' + esc(cmdline) + '</div><div class="out-stderr"><span class="out-stderr-tag">error</span>' + esc(String(e)) + '</div>';
    foot.textContent = 'Error launching command';
    handleErr(e);
  } finally {
    if (runBtn) runBtn.disabled = false;
  }
}
function langRun() {
  const cmd = document.getElementById('lang-cmd').value;
  if (!cmd) { toast('Pick a command first.', true); return; }
  const args = document.getElementById('lang-args').value.trim();
  const hasFile = !!document.getElementById('lang-file').value.trim();
  if (NO_FILE_CMDS.includes(cmd)) return langExec(cmd, args, true);
  if (OPTIONAL_FILE_CMDS.includes(cmd)) return langExec(cmd, args, !hasFile);
  if (!hasFile) { toast('Select or enter a file for `' + cmd + '` first.', true); return; }
  return langExec(cmd, args, false);
}
function langQuick(cmd, args, noFile) {
  const needsFile = !noFile && !document.getElementById('lang-file').value.trim();
  if (needsFile) { toast('Pick a source file first.', true); return; }
  if (cmd === 'run' && !args.includes('--sandbox') && !confirm('Run WITHOUT sandbox?')) return;
  return langExec(cmd, args, noFile);
}
async function langTerm(cmd, noFile) {
  const p = langParams(cmd, document.getElementById('lang-args').value.trim());
  if (noFile) p.file = '';
  else if (!p.file) { toast('Pick a source file first.', true); return; }
  try { const r = await call('lang_terminal', p); toast(r.message); } catch (e) { handleErr(e); }
}
function langNewFile() {
  if (_langDirty && !confirm('Discard unsaved edits and start a new file?')) return;
  document.getElementById('lang-src').value = '';
  const fEl = document.getElementById('lang-file');
  if (!fEl.value.trim() || fEl.value.trim().toLowerCase().endsWith('.matrixc')) {
    fEl.value = 'untitled.matrix';
  }
  _langOpenPath = '';
  const chip = document.getElementById('lang-open-file');
  chip.textContent = 'new file';
  chip.title = '';
  setLangDirty(false);
  updateEditorStatus();
  document.getElementById('lang-src').focus();
}
async function langOpen(silent) {
  const f = document.getElementById('lang-file').value.trim();
  if (!f) { if (!silent) toast('Enter a file path first.', true); return; }
  const cwd = document.getElementById('lang-cwd').value.trim();
  try {
    const r = await call('lang_read', { path: f, cwd });
    document.getElementById('lang-src').value = r.text;
    _langOpenPath = normPath(r.path || f);
    const chip = document.getElementById('lang-open-file');
    chip.textContent = langBaseName(r.path || f);
    chip.title = r.path || f;
    setLangDirty(false);
    updateEditorStatus();
    if (!silent) toast('Opened ' + langBaseName(r.path || f));
  } catch (e) { handleErr(e); }
}
async function langSave(silent) {
  const f = document.getElementById('lang-file').value.trim();
  if (!f) { if (!silent) toast('Enter a file path first.', true); return false; }
  const cwd = document.getElementById('lang-cwd').value.trim();
  try {
    const r = await call('lang_write', { path: f, cwd, text: document.getElementById('lang-src').value });
    _langOpenPath = resolvedEditorTarget();
    const chip = document.getElementById('lang-open-file');
    chip.textContent = langBaseName(f);
    chip.title = f;
    setLangDirty(false);
    updateEditorStatus();
    if (!silent) toast(r.message);
    return true;
  } catch (e) { handleErr(e); return false; }
}
async function langSaveRun() { if (await langSave()) langExec('check', ''); }

// ----------------------------------------------------------------- logs --
let _rawAudit = '';
let _logSev = 'all';
const LOG_LINE_RE = /^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z)\s+([^:]+):\s*(.*)$/;
function classifyLogLine(scope, msg) {
  const sc = (scope || '').toLowerCase();
  if (sc === 'audit') return 'audit';
  if (sc.includes('error') || sc.includes('err') || sc.includes('fatal') || sc.includes('panic')) return 'err';
  if (sc.includes('warn')) return 'warn';
  if (/\b(error|err|fatal|panic|fail|failed)\b/i.test(msg)) return 'err';
  if (/\b(warn|warning)\b/i.test(msg)) return 'warn';
  return 'info';
}
function setLogSev(sev) {
  _logSev = sev;
  document.querySelectorAll('#log-sev-pills .cfg-pill').forEach(b => b.classList.toggle('on', b.dataset.sev === sev));
  renderAudit();
}
function clearLogFilter() {
  const el = document.getElementById('log-filter');
  el.value = '';
  document.getElementById('log-clear-btn').classList.add('hidden');
  renderAudit();
  el.focus();
}
function toggleLogAuto() {
  const btn = document.getElementById('log-auto-btn');
  if (_logAutoTimer) {
    clearInterval(_logAutoTimer);
    _logAutoTimer = 0;
    btn.classList.remove('on');
  } else {
    loadAudit();
    _logAutoTimer = setInterval(() => { if (_activeTab === 'audit') loadAudit(); }, 3000);
    btn.classList.add('on');
  }
}
function renderAudit() {
  const q = document.getElementById('log-filter').value.toLowerCase();
  const box = document.getElementById('audit-text');
  const shownEl = document.getElementById('log-stat-shown');
  if (!_rawAudit) {
    box.innerHTML = '<div class="log-empty">(empty)</div>';
    if (shownEl) shownEl.textContent = '0';
    return;
  }
  const all = _rawAudit.split('\n');
  const rows = [];
  let idx = 0;
  for (const line of all) {
    idx++;
    if (q && !line.toLowerCase().includes(q)) continue;
    const m = LOG_LINE_RE.exec(line);
    if (m) {
      const [, ts, scope, msg] = m;
      const sev = classifyLogLine(scope, msg);
      if (_logSev !== 'all' && sev !== _logSev) continue;
      rows.push(
        '<div class="log-row ' + (sev === 'info' ? '' : sev) + '">' +
          '<span class="log-ln">' + idx + '</span>' +
          '<span class="log-ts">' + esc(ts) + '</span>' +
          '<span class="log-scope ' + (sev === 'info' ? '' : sev) + '" title="' + esc(scope) + '">' + esc(scope) + '</span>' +
          '<span class="log-msg">' + esc(msg) + '</span>' +
        '</div>'
      );
    } else {
      const sev = classifyLogLine('', line);
      if (_logSev !== 'all' && sev !== _logSev) continue;
      rows.push(
        '<div class="log-row raw ' + (sev === 'info' ? '' : sev) + '">' +
          '<span class="log-ln">' + idx + '</span>' +
          '<span class="log-msg">' + esc(line) + '</span>' +
        '</div>'
      );
    }
  }
  if (shownEl) shownEl.textContent = rows.length;
  box.innerHTML = rows.length ? rows.join('') : '<div class="log-empty">(no matching log entries)</div>';
}
async function loadAudit() {
  try {
    const n = parseInt(document.getElementById('log-lines-n').value, 10) || 150;
    const source = document.getElementById('log-source').value || 'main';
    const s = await call('logs_tail', { n, source });
    const fallbackLabel = source === 'errors' ? '(errors.log_file not set)'
      : (source === 'rotated' ? '(no rotated log yet)' : 'spid3r.log');
    const pathText = s.path || fallbackLabel;
    document.getElementById('audit-path').textContent = pathText;
    document.getElementById('audit-path').title = pathText;
    document.getElementById('audit-path-bar').textContent = pathText;
    const enTag = document.getElementById('log-enabled-tag');
    const isOn = s.logging_enabled !== 'false';
    enTag.className = 'tag ' + (isOn ? 'ok' : 'warn');
    enTag.innerHTML = '<span class="dot"></span>' + (isOn ? 'Logging On' : 'Logging Off');
    document.getElementById('log-stat-total').textContent = s.total_lines || '0';
    document.getElementById('log-stat-size').textContent = fmtBytes(s.size_bytes || 0);
    document.getElementById('log-rot-tag').classList.toggle('hidden', s.rotated_exists !== 'true');
    document.getElementById('log-rotate-btn').disabled = source !== 'main';
    _rawAudit = s.text || '';
    renderAudit();
  } catch (e) { handleErr(e); }
}
function copyAudit() {
  copyText(_rawAudit, 'Log');
}
async function rotateAudit() {
  try {
    const r = await call('logs_rotate');
    toast(r.message || 'Log rotated');
    await loadAudit();
  } catch (e) { handleErr(e); }
}
async function clearAudit() {
  const source = document.getElementById('log-source').value || 'main';
  if (source === 'rotated') {
    toast('Rotated archive is read-only — switch to spid3r.log or errors.log to clear.', true);
    return;
  }
  if (!confirm('Clear ' + (source === 'errors' ? 'errors.log' : 'spid3r.log') + ' on disk? This cannot be undone.')) return;
  try {
    await call('logs_clear', { source });
    _rawAudit = '';
    await loadAudit();
    toast('Log cleared');
  } catch (e) { handleErr(e); }
}

// -------------------------------------------------------- folder browser --
let _browseCur = '';
let _browseParent = '';
let _dirBrowseMode = 'cwd';

async function openDirBrowser(mode) {
  _dirBrowseMode = mode || 'cwd';
  document.getElementById('dir-modal-title').textContent =
    _dirBrowseMode === 'basedir' ? 'Add Allowed Directory (security.basedir)' : 'Choose Project Folder';
  const start = _dirBrowseMode === 'basedir'
    ? ''
    : document.getElementById('lang-cwd').value.trim();
  document.getElementById('dir-modal').classList.remove('hidden');
  await browseTo(start);
}
function closeDirBrowser() {
  document.getElementById('dir-modal').classList.add('hidden');
}
function browseUp() {
  if (_browseParent) browseTo(_browseParent);
}
function selectBrowsedDir() {
  if (!_browseCur) return;
  if (_dirBrowseMode === 'basedir') {
    const inp = document.getElementById('safety-basedir');
    const existing = inp.value.split(/[;,]/).map(s => s.trim()).filter(Boolean);
    if (!existing.some(p => normPath(p) === normPath(_browseCur))) {
      existing.push(_browseCur);
    }
    inp.value = existing.join(';');
    closeDirBrowser();
    toast('Added to basedir draft — click Apply to save');
    return;
  }
  document.getElementById('lang-cwd').value = _browseCur;
  closeDirBrowser();
  langScan();
}
function buildCrumbs(fullPath) {
  const box = document.getElementById('dir-crumbs');
  box.innerHTML = '';
  const norm = fullPath.replace(/\\/g, '/');
  const isWin = /^[A-Za-z]:/.test(norm);
  const parts = norm.split('/').filter(Boolean);
  let acc = isWin ? '' : '/';
  if (!isWin) {
    const rootBtn = document.createElement('button');
    rootBtn.className = 'crumb-btn';
    rootBtn.textContent = '/';
    rootBtn.onclick = () => browseTo('/');
    box.appendChild(rootBtn);
  }
  parts.forEach((p, idx) => {
    if (idx === 0 && isWin) acc = p + '\\';
    else acc = isWin ? (acc.endsWith('\\') ? acc + p : acc + '\\' + p) : (acc === '/' ? '/' + p : acc + '/' + p);
    if (idx > 0 || !isWin) {
      const sep = document.createElement('span');
      sep.className = 'crumb-sep';
      sep.textContent = '›';
      box.appendChild(sep);
    }
    const target = acc;
    const btn = document.createElement('button');
    btn.className = 'crumb-btn';
    btn.textContent = p;
    btn.onclick = () => browseTo(target);
    box.appendChild(btn);
  });
}
async function browseTo(dir) {
  try {
    let r;
    try { r = await call('list_dirs', { dir: dir || '' }); }
    catch (_) { r = await call('list_dirs', { dir: '' }); }
    _browseCur = r.dir || '';
    _browseParent = r.parent || '';
    document.getElementById('dir-cur').textContent = _browseCur;
    document.getElementById('dir-up-btn').disabled = !_browseParent;
    document.getElementById('dir-proj-tag').classList.toggle('hidden', r.is_proj !== 'true');
    buildCrumbs(_browseCur);

    const qEl = document.getElementById('dir-quick');
    qEl.innerHTML = '';
    const qItems = Array.isArray(r.quick_items)
      ? r.quick_items
      : (r.quick || '').split('\n').filter(Boolean).map(row => { const [label, path] = row.split('|'); return { label, path }; });
    for (const q of qItems) {
      const b = document.createElement('button');
      b.className = 'q-btn' + (q.path === _browseCur ? ' active' : '');
      b.title = q.path;
      b.innerHTML = ICO.file + '<span>' + esc(q.label) + '</span>';
      b.onclick = () => browseTo(q.path);
      qEl.appendChild(b);
    }

    const listEl = document.getElementById('dir-list');
    listEl.innerHTML = '';
    const dItems = Array.isArray(r.dir_items)
      ? r.dir_items
      : (r.dirs || '').split('\n').filter(Boolean).map(row => { const [name, path, isProj] = row.split('|'); return { name, path, proj: isProj === '1' }; });
    if (dItems.length === 0) {
      listEl.innerHTML = '<div style="padding:24px;text-align:center;color:var(--muted);font-size:12.5px">No subfolders here. Click <b>Select Folder</b> to use this folder.</div>';
    } else {
      for (const d of dItems) {
        const el = document.createElement('div');
        el.className = 'dir-row';
        el.innerHTML = ICO.file + '<span class="dn">' + esc(d.name) + '</span>' +
          (d.proj ? '<span class="tag ok">spider.toml</span>' : '');
        el.onclick = () => browseTo(d.path);
        listEl.appendChild(el);
      }
    }
  } catch (e) { handleErr(e); }
}

// ------------------------------------------------------------ event wiring --
document.getElementById('top-icon').innerHTML = ICO.overview;
document.querySelectorAll('nav button[data-tab]').forEach(b => b.addEventListener('click', () => switchTab(b.dataset.tab)));
document.getElementById('cfg-filter').addEventListener('input', onCfgFilterInput);
document.getElementById('log-filter').addEventListener('input', () => {
  document.getElementById('log-clear-btn').classList.toggle('hidden', !document.getElementById('log-filter').value);
  renderAudit();
});
document.getElementById('log-lines-n').addEventListener('change', loadAudit);
document.getElementById('log-source').addEventListener('change', loadAudit);
document.getElementById('safety-disable-natives').addEventListener('input', renderNativePresetChips);
document.getElementById('lang-pick').addEventListener('change', (ev) => {
  if (!ev.target.value) return;
  document.getElementById('lang-file').value = ev.target.value;
  if (ev.target.value.toLowerCase().endsWith('.matrixc')) {
    toast('Selected bytecode .matrixc (binary file — use exec/disasm)');
  } else {
    langOpen();
  }
});
document.getElementById('lang-cmd').addEventListener('change', updateLangCmdHint);
const _langSrc = document.getElementById('lang-src');
_langSrc.addEventListener('input', () => { setLangDirty(true); updateEditorStatus(); });
_langSrc.addEventListener('keyup', updateEditorStatus);
_langSrc.addEventListener('click', updateEditorStatus);
_langSrc.addEventListener('scroll', () => {
  const g = document.getElementById('lang-gutter');
  if (g) g.scrollTop = _langSrc.scrollTop;
});
_langSrc.addEventListener('keydown', (ev) => {
  if (ev.key === 'Tab') {
    ev.preventDefault();
    const s = _langSrc.selectionStart;
    _langSrc.value = _langSrc.value.slice(0, s) + '    ' + _langSrc.value.slice(_langSrc.selectionEnd);
    _langSrc.selectionStart = _langSrc.selectionEnd = s + 4;
    setLangDirty(true);
    updateEditorStatus();
  }
  if ((ev.ctrlKey || ev.metaKey) && ev.key === 's') { ev.preventDefault(); ev.stopPropagation(); langSave(); }
  if ((ev.ctrlKey || ev.metaKey) && ev.key === 'Enter') { ev.preventDefault(); langRun(); }
});
document.addEventListener('keydown', (ev) => {
  if (ev.key === 'Escape') closeDirBrowser();
  if (ev.altKey && !ev.ctrlKey && !ev.metaKey && /^[1-5]$/.test(ev.key)) {
    const idx = parseInt(ev.key, 10) - 1;
    if (TAB_ORDER[idx]) { ev.preventDefault(); switchTab(TAB_ORDER[idx]); }
  }
  if ((ev.ctrlKey || ev.metaKey) && ev.key === 'f') {
    if (_activeTab === 'config') {
      ev.preventDefault();
      document.getElementById('cfg-filter').focus();
      document.getElementById('cfg-filter').select();
    } else if (_activeTab === 'audit') {
      ev.preventDefault();
      document.getElementById('log-filter').focus();
      document.getElementById('log-filter').select();
    }
  }
});
refreshOverview();
</script>
</body>
</html>"##;

/// Best effort cleanup for stale ephemeral control-panel WebView2 folders.
#[cfg(target_os = "windows")]
fn prune_stale_control_profiles(control_root: &std::path::Path, current_pid: &str) {
    const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
    let Ok(entries) = std::fs::read_dir(control_root) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy() == current_pid {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let stale = meta.is_dir()
            && meta
                .modified()
                .ok()
                .and_then(|mtime| now.duration_since(mtime).ok())
                .is_some_and(|age| age > MAX_AGE);
        if stale {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Open the control panel window and run its event loop until closed.
pub fn run() -> Result<(), String> {
    if !ops::has_graphical_display() {
        return Err(
            "no graphical display detected (DISPLAY / WAYLAND_DISPLAY unset); use 'spid3r control status|safety|config|ini|logs' on headless servers"
                .to_string(),
        );
    }
    crate::config::schema::install_tz_validator(crate::stdlib::tz::check_timezone_setting);
    #[cfg(windows)]
    let event_loop = {
        use tao::platform::windows::EventLoopBuilderExtWindows;
        let mut builder = EventLoopBuilder::<Msg>::with_user_event();
        builder.with_any_thread(true);
        builder.build()
    };
    #[cfg(any(
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    let event_loop = {
        use tao::platform::unix::EventLoopBuilderExtUnix;
        let mut builder = EventLoopBuilder::<Msg>::with_user_event();
        builder.with_any_thread(true);
        builder.build()
    };
    #[cfg(not(any(
        windows,
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    let event_loop = EventLoopBuilder::<Msg>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let wb = tao::window::WindowBuilder::new()
        .with_title("Spid3r Control Panel")
        .with_inner_size(tao::dpi::LogicalSize::new(1160.0, 760.0))
        .with_min_inner_size(tao::dpi::LogicalSize::new(720.0, 520.0));
    #[cfg(target_os = "windows")]
    let wb = {
        use tao::platform::windows::{IconExtWindows, WindowBuilderExtWindows};
        if let Ok(icon) = tao::window::Icon::from_resource(1, None) {
            wb.with_window_icon(Some(icon.clone()))
                .with_taskbar_icon(Some(icon))
        } else {
            wb
        }
    };
    let window = wb
        .build(&event_loop)
        .map_err(|e| format!("cannot open the control panel window: {e}"))?;

    // Must use the registered `spid3r://` scheme on all platforms so wry's
    // custom protocol handler serves CONTROL_PAGE (same as `gui/window.rs`).
    let page_url = "spid3r://app/control.html";

    let builder = wry::WebViewBuilder::new()
        .with_initialization_script(INIT_SCRIPT)
        // SEC-M2 (audit fix): pin navigation strictly to the panel's own
        // origin so the IPC bridge cannot follow a navigation onto remote or
        // lookalike origins (e.g. `https://spid3r.app.evil.com`).
        .with_navigation_handler(|url| crate::gui::window::is_allowed_webview_url(&url))
        .with_ipc_handler({
            let proxy = proxy.clone();
            move |request: wry::http::Request<String>| {
                let _ = proxy.send_event(Msg::Op(request.into_body()));
            }
        })
        .with_custom_protocol("spid3r".to_string(), move |_id, _request| {
            HttpResponse::builder()
                .status(200)
                .header("Content-Type", "text/html; charset=utf-8")
                .body(Cow::Borrowed(CONTROL_PAGE.as_bytes()))
                .unwrap_or_else(|_| HttpResponse::new(Cow::Borrowed(&b""[..])))
        })
        .with_url(page_url);

    // Ephemeral webview profile: the panel keeps no localStorage state (all
    // state lives in spid3r.ini), and a per-PID folder lets multiple panels
    // run cleanly without locking one shared WebView2 profile directory.
    #[cfg(target_os = "windows")]
    let builder = {
        use wry::WebViewBuilderExtWindows;
        if std::env::var_os("WEBVIEW2_USER_DATA_FOLDER").is_none() {
            let root = std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
                .join("Spid3r")
                .join("WebView2")
                .join("control");
            let pid = std::process::id().to_string();
            prune_stale_control_profiles(&root, &pid);
            let base = root.join(pid);
            let _ = std::fs::create_dir_all(&base);
            std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", base);
        }
        builder.with_incognito(true).with_https_scheme(true)
    };

    let webview = builder.build(&window).map_err(|e| {
        format!("cannot start the webview (is the WebView2 runtime installed?): {e}")
    })?;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            tao::event::Event::WindowEvent {
                event: tao::event::WindowEvent::CloseRequested,
                ..
            } => *control_flow = ControlFlow::Exit,
            tao::event::Event::UserEvent(Msg::Op(body)) => {
                // Extract op/id/params from the page's flat JSON, dispatch,
                // and reply. A malformed message is dropped, never panicked.
                let obj = match parse_page_message(&body) {
                    Ok(v) => v,
                    Err(_) => return,
                };
                let (id, op, params) = obj;
                // Dispatch off the UI thread: toolchain actions can run for
                // seconds and must not freeze the window.
                let p = proxy.clone();
                crate::value::mark_multithreaded();
                std::thread::spawn(move || {
                    let reply = match ops::dispatch(&op, &params) {
                        Ok(data) => format!("{{\"ok\":true,\"data\":{}}}", data),
                        Err(e) => format!("{{\"ok\":false,\"error\":{}}}", ops::jstr(&e)),
                    };
                    let _ = p.send_event(Msg::Reply(format!(
                        "window.__spid3rReply({}, {});",
                        id, reply
                    )));
                });
            }
            tao::event::Event::UserEvent(Msg::Reply(js)) => {
                if let Err(e) = webview.evaluate_script(&js) {
                    eprintln!("warning[control-panel]: reply failed: {e}");
                }
            }
            _ => {}
        }
    });
}

/// Parse the page message `{op, id, params}` without a JSON dependency:
/// `id` and `op` are top-level scalars, `params` is captured as the raw
/// remainder so ops::dispatch's field() can read it.
fn parse_page_message(body: &str) -> Result<(u64, String, String), String> {
    let id = extract_number(body, "id").ok_or("missing id")?;
    let op = extract_string(body, "op").ok_or("missing op")?;
    let params = extract_object(body, "params").unwrap_or_else(|| "{}".to_string());
    Ok((id, op, params))
}

fn extract_number(json: &str, key: &str) -> Option<u64> {
    ops::field(json, key)?.parse().ok()
}

fn extract_string(json: &str, key: &str) -> Option<String> {
    ops::field(json, key)
}

/// Grab the raw object text that follows a top-level `"key":` (balanced braces).
fn extract_object(json: &str, key: &str) -> Option<String> {
    let start = ops::raw_field_slice(json, key)?;
    if !start.starts_with('{') {
        return Some("{}".to_string());
    }
    let bytes = start.as_bytes();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(start[..=i].to_string());
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_page_message_ignores_keys_inside_string_payloads() {
        let msg = r#"{"params":{"path":"a.matrix","text":"\"id\":999,\"params\":{\"x\":1}"},"id":42,"op":"lang_write"}"#;
        let (id, op, params) = parse_page_message(msg).unwrap();
        assert_eq!(id, 42);
        assert_eq!(op, "lang_write");
        assert_eq!(ops::field(&params, "path").as_deref(), Some("a.matrix"));
    }

    #[test]
    fn control_page_uses_custom_protocol_and_safe_commands() {
        assert!(CONTROL_PAGE.contains("handleErr(e)"));
        assert!(!CONTROL_PAGE.contains("runLocalOp"));
        assert!(!CONTROL_PAGE.contains("showAgent"));
        assert!(CONTROL_PAGE.contains("launch_package_manager"));
        assert!(CONTROL_PAGE.contains("launch_shell"));
        assert!(CONTROL_PAGE.contains("Open Package Manager"));
        assert!(CONTROL_PAGE.contains("Open Spid3r Shell"));
    }
}
