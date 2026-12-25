---
description: Permanent owner preference for minimal monochrome checkbox-per-phase HTML execution plans (plan.html).
---

# HTML Plan Style (`plan.html`) — Permanent Owner Preference

Whenever creating an HTML execution plan (`plan.html` or any phased plan HTML) in this repository:

- **Only create an HTML plan/tracker when the owner explicitly asks for one.** Do **not** create unrequested extra root HTML files (such as `master_plan.html` or stale `plan.html` trackers); keep persistent rules and contracts in `.agents/rules/` and `AGENTS.md`.
- Use a **plain, minimal monochrome layout** with neutral light/dark colors only (white/light-gray or dark-gray backgrounds, 1px neutral borders, neutral text).
- **No gradients, no bright accent colors, no rainbow badges/pills, no decorative KPI cards.** Use plain monospace tags like `[P0]`, `[P1]`, `[P2]` or neutral bordered tags.
- Include an interactive `<input type="checkbox">` on **every phase heading AND every individual task/gate item**, each with a unique `id`.
- Include inline JS for:
  - `localStorage` persistence (preserving HTML `checked` defaults when no explicit entry is saved in `localStorage`).
  - Live plain-text completion counter (`Completed: X / Y tasks (Z / N phases)`).
  - Phase-header checkbox toggling/syncing its child tasks (with `indeterminate` state when partially checked).
  - Strikethrough styling when checked and a plain `Reset all checkboxes` button.
