// Shared header controls for the Fluid dashboard pages:
//  - FluidUI.sticky(bar): sticky filter bar with a divider once it is stuck
//  - FluidUI.rangePicker(select, opts): presets + calendar for a custom date range
//  - FluidUI.multiSelect(select, opts): searchable checklist ("Select all", "Only")
// Dates are UTC days. A custom range is { range: "custom", from, to } in unix seconds,
// `from` at 00:00 UTC of the first day and `to` at 00:00 UTC of the day after the last (exclusive).
(function () {
  const DAY = 86400;
  const MONTHS = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
  const MON = MONTHS.map(m => m.slice(0, 3));

  function h(tag, attrs, ...kids) {
    const e = document.createElement(tag);
    for (const [k, v] of Object.entries(attrs || {})) {
      if (v == null || v === false) continue;
      if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
      else if (k === "class") e.className = v;
      else e.setAttribute(k, v === true ? "" : v);
    }
    for (const k of kids.flat()) if (k != null) e.append(k);
    return e;
  }
  const dayStart = ts => Math.floor(ts / DAY) * DAY;
  const fmtDay = (ts, year) => { const d = new Date(ts * 1000); return `${MON[d.getUTCMonth()]} ${d.getUTCDate()}${year ? ", " + d.getUTCFullYear() : ""}`; };

  // ---------- popover plumbing ----------
  let open = null;
  function closeOpen() { if (open) { open.root.classList.remove("fx-open"); open.btn.setAttribute("aria-expanded", "false"); open = null; } }
  document.addEventListener("mousedown", e => { if (open && !open.root.contains(e.target)) closeOpen(); });
  document.addEventListener("keydown", e => { if (e.key === "Escape" && open) { const b = open.btn; closeOpen(); b.focus(); } });
  function dropdown(cls, id, label) {
    const btn = h("button", { type: "button", class: "fx-btn", id, "aria-haspopup": "true", "aria-expanded": "false" }, h("span", { class: "fx-txt" }));
    const pop = h("div", { class: "fx-pop", role: "dialog", "aria-label": label || "" });
    const root = h("div", { class: "fx-dd " + cls }, btn, pop);
    const dd = {
      root, btn, pop, onOpen: null,
      setText(t, active) { btn.firstChild.textContent = t; btn.title = t; btn.classList.toggle("fx-active", !!active); },
      toggle() {
        if (open === dd) return closeOpen();
        closeOpen();
        open = dd; root.classList.add("fx-open"); btn.setAttribute("aria-expanded", "true");
        pop.classList.remove("fx-right");
        if (dd.onOpen) dd.onOpen();
        const r = pop.getBoundingClientRect();
        if (r.right > document.documentElement.clientWidth - 8) pop.classList.add("fx-right");
      },
      close: closeOpen,
    };
    btn.addEventListener("click", dd.toggle);
    return dd;
  }

  // ---------- sticky filter bar ----------
  function sticky(bar) {
    if (!bar || bar.previousElementSibling?.classList.contains("fx-sentinel")) return;
    const s = h("div", { class: "fx-sentinel", "aria-hidden": "true" });
    bar.before(s);
    new IntersectionObserver(([e]) => bar.classList.toggle("fx-stuck", !e.isIntersecting), { threshold: 0 }).observe(s);
  }

  // ---------- date-range picker ----------
  // opts: { onChange(value), anchor(): unix seconds "now" for presets (default Date.now), min(): earliest day (optional) }
  // value: { range: "<preset>" } or { range: "custom", from, to }
  function rangePicker(select, opts = {}) {
    const presets = [...select.options].map(o => ({ value: o.value, label: o.textContent.trim() }));
    const def = select.value;
    const anchor = () => (opts.anchor ? opts.anchor() : Date.now() / 1000);
    const dd = dropdown("fx-range", select.id, "Period");
    select.replaceWith(dd.root);
    let value = { range: def };
    let pick = null, hover = null; // first clicked day while choosing a custom range
    let view; // {y, m} month on screen
    let days = [], foot = null;

    const list = h("div", { class: "fx-presets" });
    const cal = h("div", { class: "fx-cal" });
    dd.pop.append(list, cal);

    const presetBounds = v => {
      const end = dayStart(anchor()) + DAY;
      if (v === "all") { const m = opts.min ? opts.min() : null; return m != null ? [dayStart(m), end] : null; }
      return [end - Number(v) * DAY, end];
    };
    const bounds = () => value.range === "custom" ? [value.from, value.to] : presetBounds(value.range);
    const label = () => value.range === "custom"
      ? (value.to - value.from === DAY ? fmtDay(value.from, true)
        : `${fmtDay(value.from, new Date(value.from * 1000).getUTCFullYear() !== new Date((value.to - DAY) * 1000).getUTCFullYear())} – ${fmtDay(value.to - DAY, true)}`)
      : (presets.find(p => p.value === value.range) || {}).label;

    function emit() { dd.setText(label(), value.range !== def); if (opts.onChange) opts.onChange({ ...value }); urlState.write(); syncSliders(); }
    function setView(ts) { const d = new Date(ts * 1000); view = { y: d.getUTCFullYear(), m: d.getUTCMonth() }; }

    function drawPresets() {
      list.replaceChildren(
        ...presets.map(p => h("button", { type: "button", class: value.range === p.value ? "on" : null, onclick: () => { value = { range: p.value }; pick = null; urlState.chose(true); emit(); dd.close(); } }, p.label)),
        h("button", { type: "button", class: "fx-reset", onclick: () => { value = { range: def }; pick = null; urlState.chose(false); emit(); drawAll(); } }, "Reset"),
      );
    }
    function drawCal() {
      const today = dayStart(Date.now() / 1000);
      const minDay = opts.min ? dayStart(opts.min()) : null;
      const first = Date.UTC(view.y, view.m, 1) / 1000;
      const start = first - new Date(first * 1000).getUTCDay() * DAY; // Sunday on or before the 1st
      const prevDisabled = minDay != null && first <= minDay;
      const nextDisabled = Date.UTC(view.y, view.m + 1, 1) / 1000 > today;
      const grid = h("div", { class: "fx-grid" }, ...["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"].map(d => h("div", { class: "fx-dow" }, d)));
      const lastOfMonth = Date.UTC(view.y, view.m + 1, 0) / 1000;
      const cells = Math.ceil(((lastOfMonth - start) / DAY + 1) / 7) * 7; // whole weeks only
      days = [];
      for (let i = 0; i < cells; i++) {
        const t = start + i * DAY;
        const d = new Date(t * 1000);
        const dis = t > today || (minDay != null && t < minDay);
        const btn = h("button", {
          type: "button", class: "fx-day", disabled: dis, "aria-label": fmtDay(t, true),
          onclick: () => choose(t),
          onmouseenter: () => { if (pick != null) { hover = t; paint(); } },
        }, String(d.getUTCDate()));
        btn._t = t; btn._out = d.getUTCMonth() !== view.m; btn._today = t === today;
        days.push(btn); grid.append(btn);
      }
      cal.replaceChildren(
        h("div", { class: "fx-cal-h" },
          h("b", {}, `${MONTHS[view.m]} ${view.y}`),
          h("button", { type: "button", "aria-label": "Previous month", disabled: prevDisabled, onclick: () => { view.m--; if (view.m < 0) { view.m = 11; view.y--; } drawCal(); } }, "‹"),
          h("button", { type: "button", "aria-label": "Next month", disabled: nextDisabled, onclick: () => { view.m++; if (view.m > 11) { view.m = 0; view.y++; } drawCal(); } }, "›")),
        grid,
        foot = h("div", { class: "fx-cal-f" }),
      );
      paint();
    }
    // range highlight, updated in place so a click is never lost to a redraw
    function paint() {
      let a, b;
      if (pick != null) { const o = hover ?? pick; a = Math.min(pick, o); b = Math.max(pick, o) + DAY; }
      else { const bd = bounds(); if (bd) [a, b] = bd; }
      for (const btn of days) {
        const t = btn._t;
        btn.className = ["fx-day", btn._out && "fx-out", a != null && t >= a && t < b && "fx-in", t === a && "fx-start",
          a != null && t === b - DAY && "fx-end", btn._today && "fx-today"].filter(Boolean).join(" ");
      }
      foot.textContent = pick != null ? `From ${fmtDay(pick, true)}: pick the last day` : value.range === "custom" ? label() : "Click a first and a last day for a custom period";
    }
    function choose(t) {
      if (pick == null) { pick = t; hover = t; paint(); return; }
      const from = Math.min(pick, t), to = Math.max(pick, t) + DAY;
      pick = hover = null;
      value = { range: "custom", from, to };
      urlState.chose(true); emit(); drawAll(); dd.close();
    }
    function drawAll() { drawPresets(); drawCal(); }
    dd.onOpen = () => { pick = hover = null; const bd = bounds(); setView(bd ? bd[1] - DAY : Date.now() / 1000); drawAll(); };
    dd.setText(label(), false);

    // The period lives in the URL (?range=90, or ?from=2026-01-01&to=2026-03-31 with both days included).
    // A number of days this page has no preset for becomes the same number of days ending at this page's data date.
    const fromUrl = urlState.readRange(presets.map(p => p.value), n => { const e = dayStart(anchor()) + DAY; return { range: "custom", from: e - n * DAY, to: e }; });
    if (fromUrl) urlState.explicit = true;
    const api = {
      get: () => ({ ...value }),
      set(v, silent) { value = typeof v === "string" ? { range: v } : { ...v }; if (silent) { dd.setText(label(), value.range !== def); urlState.write(); syncSliders(); } else emit(); },
      label,
      def,
      anchor,
      bounds,
      presets: presets.map(p => p.value),
      // the whole span the page has data for: [first day, day after the data date], or null before the data is known
      span() {
        const hi = dayStart(anchor()) + DAY, m = opts.min ? opts.min() : null;
        return m != null && isFinite(m) && m < hi ? [dayStart(m), hi] : null;
      },
    };
    urlState.picker = api;
    // the page binds its toggles right after creating the picker: restore both once it has
    setTimeout(() => { if (fromUrl) { value = fromUrl; emit(); } urlState.restoreToggles(); }, 0);
    return api;
  }

  // ---------- page state in the URL ----------
  // Shared and bookmarkable: the period, and the chosen button of every toggle group with an id (.seg, .mtabs),
  // written only when it differs from the page's default. replaceState: no history entry per click.
  const isoDay = ts => new Date(ts * 1000).toISOString().slice(0, 10);
  const parseDay = s => /^\d{4}-\d{2}-\d{2}$/.test(s || "") ? Date.parse(s + "T00:00:00Z") / 1000 : NaN;
  const RANGE_KEYS = ["range", "from", "to"];
  const urlState = {
    picker: null,
    explicit: false, // the period came from the URL or the user: keep it in the URL even when it equals this page's default
    carryRange: null, // "last N days" that this page shows as dates: links keep passing "range=N"
    chose(explicit) { this.explicit = explicit; this.carryRange = null; },
    groups: null, // Map id -> default value, taken once the page has bound its toggles
    readRange(presetValues, daysToCustom) {
      const q = new URLSearchParams(location.search);
      const from = parseDay(q.get("from")), to = parseDay(q.get("to"));
      if (isFinite(from) && isFinite(to) && to >= from) return { range: "custom", from, to: to + DAY };
      const r = q.get("range");
      if (r == null) return null;
      if (presetValues.includes(r)) return { range: r };
      if (!/^\d+$/.test(r) || !(+r > 0)) return null;
      this.carryRange = r;
      return daysToCustom(+r);
    },
    groupEls() { return [...document.querySelectorAll(".seg[id], .mtabs[id]")]; },
    current(g) { const b = g.querySelector("button.on"); return b ? b.dataset.v : null; },
    restoreToggles() {
      if (this.groups) return;
      this.groups = new Map();
      for (const g of this.groupEls()) { const v = this.current(g); if (v != null && !RANGE_KEYS.includes(g.id)) this.groups.set(g.id, v); }
      const q = new URLSearchParams(location.search);
      // DOM order: a metric tab is applied before the modes it enables or disables
      for (const g of this.groupEls()) {
        const want = this.groups.has(g.id) ? q.get(g.id) : null;
        if (want == null || this.current(g) === want) continue;
        const b = [...g.querySelectorAll("button")].find(x => x.dataset.v === want);
        if (b && !b.disabled) b.click();
      }
      this.write();
    },
    write() {
      const q = new URLSearchParams(location.search);
      for (const k of RANGE_KEYS) q.delete(k);
      const v = this.picker && this.picker.get();
      if (v && v.range === "custom") { q.set("from", isoDay(v.from)); q.set("to", isoDay(v.to - DAY)); }
      else if (v && (this.explicit || v.range !== this.picker.def)) q.set("range", v.range);
      if (this.groups) for (const [id, def] of this.groups) {
        const g = document.getElementById(id), cur = g && this.current(g);
        if (cur != null && cur !== def) q.set(id, cur); else q.delete(id);
      }
      const qs = q.toString();
      const url = location.pathname + (qs ? "?" + qs : "") + location.hash;
      if (url !== location.pathname + location.search + location.hash) history.replaceState(history.state, "", url);
      this.carry();
    },
    // links to the other dashboard pages carry the period (and the chain), not this page's toggles
    carry() {
      const src = new URLSearchParams(location.search), keep = new URLSearchParams();
      const cid = window.FluidChain ? FluidChain.id : src.get("chain");
      if (cid && cid !== "1") keep.set("chain", cid);
      if (this.carryRange) keep.set("range", this.carryRange);
      else for (const k of RANGE_KEYS) if (src.has(k)) keep.set(k, src.get(k));
      for (const a of document.querySelectorAll("a[href]")) {
        if (a.closest(".chain-sw")) continue; // the chain switch builds its own targets (ui/chain.js)
        if (a.dataset.base == null) {
          const raw = a.getAttribute("href");
          if (!/^[\w-]+\.html(#.*)?$/.test(raw)) continue; // relative page links only
          a.dataset.base = raw;
        }
        const [path, hash] = a.dataset.base.split("#");
        const qs = keep.toString();
        a.setAttribute("href", path + (qs ? "?" + qs : "") + (hash != null ? "#" + hash : ""));
      }
    },
  };
  // a toggle click is handled by the page first (bubbling reaches the document last), then recorded
  document.addEventListener("click", e => {
    if (!urlState.groups) return;
    const b = e.target instanceof Element && e.target.closest(".seg[id] button, .mtabs[id] button");
    if (b) setTimeout(() => urlState.write(), 0);
  });

  // ---------- searchable checklist ----------
  // opts: { label: "Collateral", options: [{value, label, note?}] | [[value, label]], onChange(selected: Set|null), search?: bool }
  // selected === null means everything is selected (no filter).
  function multiSelect(select, opts = {}) {
    const dd = dropdown("fx-multi", select.id, opts.label);
    select.replaceWith(dd.root);
    let options = [], sel = new Set(), query = "";
    const norm = o => Array.isArray(o) ? { value: String(o[0]), label: String(o[1]), note: o[2] } : { ...o, value: String(o.value) };
    const search = h("input", { type: "search", class: "fx-search", placeholder: "Search...", "aria-label": `Search ${opts.label || ""}`.trim() });
    const listEl = h("div", { class: "fx-list", role: "group", "aria-label": opts.label || "Options" });
    dd.pop.append(search, listEl);
    search.addEventListener("input", () => { query = search.value.trim().toLowerCase(); draw(); });
    search.addEventListener("keydown", e => {
      if (e.key !== "Enter") return;
      const vis = visible();
      if (vis.length === 1) { sel = new Set([vis[0].value]); changed(); }
    });

    const allSelected = () => options.length > 0 && sel.size === options.length;
    const visible = () => query ? options.filter(o => (o.label + " " + (o.note || "")).toLowerCase().includes(query)) : options;
    function text() {
      if (allSelected()) return opts.allText || "All";
      if (sel.size === 0) return "None";
      if (sel.size === 1) { const v = [...sel][0]; return (options.find(o => o.value === v) || {}).label || v; }
      return `${sel.size} of ${options.length}`;
    }
    function changed() { dd.setText(text(), !allSelected()); draw(); if (opts.onChange) opts.onChange(allSelected() ? null : new Set(sel)); }
    // A row is a checkbox (the label) plus an "Only" button beside it; neither is nested in the other.
    const keyToggle = e => { if (e.key === " " || e.key === "Enter") { e.preventDefault(); e.currentTarget.click(); } };
    function row(o) {
      const cb = h("input", { type: "checkbox", tabindex: "-1", "aria-hidden": "true" });
      cb.checked = sel.has(o.value);
      return h("div", {
        class: "fx-row", "data-v": o.value,
        onclick: e => { if (e.target.closest(".fx-only")) return; sel.has(o.value) ? sel.delete(o.value) : sel.add(o.value); changed(); },
      },
        h("span", { class: "fx-lbl", role: "checkbox", tabindex: "0", "aria-checked": String(cb.checked), onkeydown: keyToggle },
          o.label, o.note ? h("span", { class: "fx-note" }, o.note) : null),
        h("button", { type: "button", class: "fx-only", "aria-label": `Only ${o.label}`, onclick: () => { sel = new Set([o.value]); changed(); } }, "Only"),
        cb);
    }
    function draw() {
      // keep keyboard focus on the same row (or its Only button) across the redraw
      const a = document.activeElement, fr = a && listEl.contains(a) ? a.closest(".fx-row") : null;
      const fv = fr ? fr.dataset.v : null, fOnly = !!(a && a.classList && a.classList.contains("fx-only"));
      const vis = visible();
      const on = vis.filter(o => sel.has(o.value)).length;
      const allCb = h("input", { type: "checkbox", tabindex: "-1", "aria-hidden": "true" });
      allCb.checked = vis.length > 0 && on === vis.length;
      allCb.indeterminate = on > 0 && on < vis.length;
      const allRow = h("div", {
        class: "fx-row fx-all", "data-v": "__all__",
        onclick: () => { const set = !(on === vis.length); for (const o of vis) set ? sel.add(o.value) : sel.delete(o.value); changed(); },
      }, h("span", { class: "fx-lbl", role: "checkbox", tabindex: "0", onkeydown: keyToggle,
        "aria-checked": on === 0 ? "false" : on === vis.length ? "true" : "mixed" }, query ? `Select all ${vis.length} shown` : "Select all"), allCb);
      listEl.replaceChildren(...(vis.length ? [allRow, ...vis.map(row)] : [h("div", { class: "fx-empty" }, "No match")]));
      if (fv != null) {
        const r = [...listEl.children].find(x => x.dataset.v === fv);
        const t = r && (fOnly ? r.querySelector(".fx-only") : r.querySelector(".fx-lbl"));
        if (t) t.focus();
      }
    }
    dd.onOpen = () => {
      search.value = ""; query = "";
      search.style.display = opts.search === false || (opts.search !== true && options.length <= 6) ? "none" : "";
      draw();
      if (search.style.display !== "none") setTimeout(() => search.focus(), 0);
    };
    const api = {
      setOptions(list, keep) {
        const prev = allSelected() ? null : sel;
        options = list.map(norm);
        sel = new Set(options.map(o => o.value));
        if (keep && prev) sel = new Set(options.map(o => o.value).filter(v => prev.has(v)));
        dd.setText(text(), !allSelected());
        if (open === dd) draw();
      },
      // values: null/undefined = everything, or an iterable of values
      set(values, silent) {
        sel = values == null ? new Set(options.map(o => o.value)) : new Set([...values].map(String));
        if (silent) { dd.setText(text(), !allSelected()); if (open === dd) draw(); } else changed();
      },
      get: () => allSelected() ? null : new Set(sel),
      text,
    };
    api.setOptions(opts.options || [...select.options].filter(o => o.value !== "").map(o => [o.value, o.textContent.trim()]));
    return api;
  }

  // ---------- accessibility of the page's own controls ----------
  // Toggle groups (.seg, .mtabs) mark the chosen button with the class "on": mirror it in aria-pressed.
  function syncPressed(root) {
    for (const b of root.querySelectorAll(".seg button, .mtabs button")) {
      const v = String(b.classList.contains("on"));
      if (b.getAttribute("aria-pressed") !== v) b.setAttribute("aria-pressed", v);
    }
  }
  // Chart hit areas (focusable SVG shapes): one Tab stop per chart, arrow keys move between them.
  // Pages mark hit areas that only answer the mouse with data-kb (one shape per bar) or data-steps="N"
  // (one shape over the whole plot, N positions across it): focus and arrow keys then replay the page's
  // own pointer handler at the matching spot, so keyboard and mouse show the same tooltip.
  const HIT = "svg [tabindex], [data-kb][tabindex], [data-steps][tabindex]";
  const hitsOf = el => [...el.parentNode.children].filter(x => x.matches("[tabindex]"));
  const fire = (t, type, x, y) => {
    const init = { bubbles: false, clientX: x, clientY: y };
    t.dispatchEvent(new PointerEvent("pointer" + type, init));
    t.dispatchEvent(new MouseEvent("mouse" + type, init));
  };
  function replay(t) {
    const r = t.getBoundingClientRect(), n = +t.dataset.steps;
    if (n > 0) {
      const i = Math.max(0, Math.min(n - 1, t.dataset.i != null && t.dataset.i !== "" ? +t.dataset.i : n - 1));
      t.dataset.i = i;
      fire(t, "move", r.left + (t.kbX ? t.kbX(i) : (i + 0.5) / n) * r.width, r.top + r.height / 2); // kbX(i): 0..1, for unevenly spaced points
    } else fire(t, "move", r.left + r.width / 2, r.top + Math.min(r.height / 2, 40));
  }
  const tipText = () => {
    const tip = [...document.querySelectorAll(".tip")].find(x => getComputedStyle(x).display !== "none");
    return tip ? tip.innerText.replace(/\s+/g, " ").trim() : "";
  };
  let live = null;
  function announce(txt) {
    if (!live) {
      live = document.createElement("div");
      live.setAttribute("aria-live", "polite");
      live.style.cssText = "position:absolute;width:1px;height:1px;overflow:hidden;clip:rect(0 0 0 0);white-space:nowrap";
      document.body.append(live);
    }
    live.textContent = txt;
  }
  function rove(root) {
    const groups = new Set([...root.querySelectorAll(HIT)].map(x => x.parentNode));
    for (const g of groups) {
      const hits = [...g.children].filter(x => x.matches("[tabindex]"));
      if (hits.length < 2) continue;
      let cur = hits.find(x => x.getAttribute("tabindex") === "0" && x.dataset.rove === "1") || hits[0];
      for (const x of hits) { const v = x === cur ? "0" : "-1"; if (x.getAttribute("tabindex") !== v) x.setAttribute("tabindex", v); x.dataset.rove = x === cur ? "1" : ""; }
    }
  }
  document.addEventListener("keydown", e => {
    const t = e.target;
    if (!(t instanceof Element) || !t.matches(HIT)) return;
    const n = +t.dataset.steps;
    if (n > 0) {
      const i = +t.dataset.i, big = Math.max(1, Math.round(n / 10));
      const j = { ArrowRight: i + 1, ArrowUp: i + 1, ArrowLeft: i - 1, ArrowDown: i - 1, PageUp: i + big, PageDown: i - big, Home: 0, End: n - 1 }[e.key];
      if (j == null) return;
      e.preventDefault();
      t.dataset.i = Math.max(0, Math.min(n - 1, j));
      replay(t);
      const txt = tipText();
      if (txt) { t.setAttribute("aria-label", txt); announce(txt); }
      return;
    }
    const hits = hitsOf(t), i = hits.indexOf(t);
    const j = { ArrowRight: i + 1, ArrowDown: i + 1, ArrowLeft: i - 1, ArrowUp: i - 1, Home: 0, End: hits.length - 1 }[e.key];
    if (j == null || j < 0 || j >= hits.length || j === i) return;
    e.preventDefault();
    hits[j].focus();
  });
  // On focus, the page fills its tooltip: give the focused shape that text as its accessible name.
  document.addEventListener("focusin", e => {
    const t = e.target;
    if (!(t instanceof Element) || !t.matches(HIT)) return;
    for (const x of hitsOf(t)) { x.setAttribute("tabindex", x === t ? "0" : "-1"); x.dataset.rove = x === t ? "1" : ""; }
    if (t.matches("[data-kb], [data-steps]")) replay(t);
    const txt = tipText();
    t.setAttribute("role", "img");
    if (txt) t.setAttribute("aria-label", txt); else t.removeAttribute("aria-label");
  });
  document.addEventListener("focusout", e => {
    const t = e.target;
    if (t instanceof Element && t.matches("[data-kb], [data-steps]")) fire(t, "leave", 0, 0);
  });
  // Legends and toggle groups are redrawn after a click: put keyboard focus back on the same entry.
  document.addEventListener("click", e => {
    const b = e.target instanceof Element && e.target.closest(".legend button, .seg button, .mtabs button");
    if (!b || e.detail > 0) return; // mouse clicks keep their own focus behaviour
    const host = b.parentNode, key = b.dataset.v || b.textContent;
    setTimeout(() => {
      if (document.activeElement && document.activeElement !== document.body) return;
      const same = host.isConnected && [...host.querySelectorAll("button")].find(x => (x.dataset.v || x.textContent) === key);
      if (same) same.focus();
    }, 0);
  }, true);
  // Table rows that open a detail (tr.click) and sortable headers (th.sort) are drawn as plain cells with a
  // click handler: make them reachable by Tab, activable with Enter / Space, and state the sort order.
  function tables(root) {
    for (const x of root.querySelectorAll("tr.click:not([tabindex]), th.sort:not([tabindex])")) {
      x.setAttribute("tabindex", "0"); x.dataset.kbact = "1";
    }
    for (const th of root.querySelectorAll("th.sort")) {
      const v = th.classList.contains("asc") ? "ascending" : th.classList.contains("desc") ? "descending" : null;
      if (v) { if (th.getAttribute("aria-sort") !== v) th.setAttribute("aria-sort", v); } else if (th.hasAttribute("aria-sort")) th.removeAttribute("aria-sort");
    }
  }
  // what identifies a header or a row again once its table is redrawn
  const keyOf = x => x.tagName === "TH" ? x.textContent.replace(/[▲▼↑↓]/g, "").trim() : (x.cells[0] ? x.cells[0].textContent.trim() : "");
  document.addEventListener("keydown", e => {
    const t = e.target;
    if (!(t instanceof Element) || !t.matches("[data-kbact]") || (e.key !== "Enter" && e.key !== " ")) return;
    e.preventDefault();
    const tag = t.tagName, key = keyOf(t);
    let host = t.parentNode;
    while (host && host !== document.body && !host.id) host = host.parentNode;
    const hostId = host && host.id;
    t.click();
    // the page redraws its table: put focus back on the same header or row
    setTimeout(() => {
      if (t.isConnected && document.activeElement === t) return;
      const scope = (hostId && document.getElementById(hostId)) || document;
      const same = [...scope.querySelectorAll(tag === "TH" ? "th.sort" : "tr.click")].find(x => keyOf(x) === key);
      if (same) same.focus({ preventScroll: true });
    }, 0);
  });
  function a11y() {
    const root = document.querySelector(".viz-root") || document.body;
    const run = () => { syncPressed(root); rove(root); tables(root); };
    run();
    let queued = false;
    new MutationObserver(() => { if (queued) return; queued = true; queueMicrotask(() => { queued = false; run(); }); })
      .observe(root, { subtree: true, childList: true, attributes: true, attributeFilter: ["class"] });
  }

  // ---------- incomplete last bucket ----------
  // The data stops at the page's data date (the picker's anchor), or earlier at the end of a custom period.
  // A bar chart whose last week / month / quarter runs past that point draws it lighter and says so in its tooltip.
  // `end` (optional): when this chart's own data stops, for pages that mix sources of different dates
  function dataEnd(end) {
    const p = urlState.picker;
    const a = end != null && isFinite(end) ? end : p ? p.anchor() : Date.now() / 1000;
    const v = p && p.get();
    return v && v.range === "custom" ? Math.min(v.to, a) : a;
  }
  // end of bucket i, from the spacing of the columns (they carry their start in .t)
  function bucketEndOf(cols, i) {
    if (cols.length < 2) return null;
    const t = cols[i].t, gap = (i ? t - cols[i - 1].t : cols[1].t - t) / DAY;
    const d = new Date(t * 1000), y = d.getUTCFullYear(), m = d.getUTCMonth();
    if (gap <= 1.5) return t + DAY;
    if (gap <= 8) return t + 7 * DAY;
    if (gap <= 32) return Date.UTC(y, m + 1, 1) / 1000;
    if (gap <= 93) return Date.UTC(y, m + 3, 1) / 1000;
    return null;
  }
  // index of the last column when it is incomplete, else -1
  function partialIndex(cols, stopAt) {
    if (!cols || cols.length < 2 || !(cols[0].t > 1e9)) return -1; // time columns only (unix seconds)
    const i = cols.length - 1, end = bucketEndOf(cols, i), stop = dataEnd(stopAt);
    return end != null && end > stop + 60 && cols[i].t < stop ? i : -1;
  }
  const partialTitle = (title, on, stopAt) => on ? `${title} · partial, data to ${fmtDay(dataEnd(stopAt) - 1, true)}` : title;
  // after a column's bars are drawn: mark the shapes added to g since `from` (child count before drawing)
  function markPartial(g, from) {
    for (const n of [...g.childNodes].slice(from)) if (n.tagName === "path" || n.tagName === "rect") n.classList.add("fx-partial");
  }

  // ---------- time slider under a chart ----------
  // FluidUI.timeSlider(chartEl, { series: () => [[ts, value], ...], sum: bool, after: el })
  // A brush over the page's whole history (the period picker's min() up to its data date) that shows and sets the
  // page's period: every slider of the page moves with the picker. Dragging an edge, the window, or across the
  // track sets a custom period on release; a span that matches a preset becomes that preset. Double-click: all time.
  // `series` (optional): the all-time values drawn as a silhouette behind the brush (`sum`: flows, added up by week).
  // Call slider.refresh() when they change.
  const sliders = new Set();
  function syncSliders() { for (const s of sliders) s.sync(); }
  function timeSlider(chart, opts = {}) {
    if (!chart) return null;
    if (chart._fxSlider) return chart._fxSlider;
    const NS = "http://www.w3.org/2000/svg";
    const svg = document.createElementNS(NS, "svg");
    svg.setAttribute("viewBox", "0 0 1000 100"); svg.setAttribute("preserveAspectRatio", "none");
    svg.setAttribute("aria-hidden", "true"); svg.setAttribute("class", "fx-ts-spark");
    const area = document.createElementNS(NS, "path"), line = document.createElementNS(NS, "path");
    area.setAttribute("class", "fx-ts-area"); line.setAttribute("class", "fx-ts-line"); line.setAttribute("vector-effect", "non-scaling-stroke");
    svg.append(area, line);
    const shadeL = h("div", { class: "fx-ts-shade" }), shadeR = h("div", { class: "fx-ts-shade" });
    const frame = h("div", { class: "fx-ts-frame" });
    const bar = h("div", { class: "fx-ts-bar", role: "slider", tabindex: "0", "aria-label": "Move the period" }, h("span", { class: "fx-ts-grip" }));
    const hl = h("div", { class: "fx-ts-h", role: "slider", tabindex: "0", "aria-label": "First day of the period" });
    const hr = h("div", { class: "fx-ts-h", role: "slider", tabindex: "0", "aria-label": "Last day of the period" });
    const lbl = h("span", { class: "fx-ts-lbl" });
    const track = h("div", { class: "fx-ts-track" }, svg, shadeL, shadeR, frame);
    const root = h("div", { class: "fx-ts", role: "group", "aria-label": "Period of the charts", title: "Drag to change the period · double-click for all time" },
      h("div", { class: "fx-ts-strip" }), track, bar, hl, hr, lbl);
    (opts.after || chart).after(root);

    let span = null, sel = null, series = undefined, timer = null;
    const pct = t => ((t - span[0]) / (span[1] - span[0])) * 100;
    const snap = t => Math.round(t / DAY) * DAY;
    const clamp = (x, a, b) => Math.max(a, Math.min(b, x));

    function drawSeries() {
      if (series === undefined) {
        series = opts.series ? opts.series() : null;
        // flows (volume, revenue): weekly totals read better than a jagged daily line
        if (series && opts.sum) {
          const wk = new Map();
          for (const [t, v] of series) if (isFinite(t) && isFinite(v)) { const k = Math.floor(t / (7 * DAY)) * 7 * DAY; wk.set(k, (wk.get(k) || 0) + v); }
          series = [];
          if (wk.size) { // weeks without any flow count as zero, so the silhouette does not bridge them
            const ks = [...wk.keys()], W = 7 * DAY;
            for (let k = Math.min(...ks), hi = Math.max(...ks); k <= hi; k += W) series.push([k, wk.get(k) || 0]);
          }
        }
      }
      const pts = (series || []).filter(p => p && isFinite(p[0]) && isFinite(p[1]) && p[0] >= span[0] && p[0] <= span[1]).sort((a, b) => a[0] - b[0]);
      if (pts.length < 2) { if (series) series = undefined; area.removeAttribute("d"); line.removeAttribute("d"); return; } // data still loading: try again next time
      let v0 = 0, v1 = -Infinity;
      for (const p of pts) { if (p[1] < v0) v0 = p[1]; if (p[1] > v1) v1 = p[1]; }
      const k = v1 > v0 ? 88 / (v1 - v0) : 0;
      const xy = pts.map(p => `${(pct(p[0]) * 10).toFixed(1)},${(100 - (p[1] - v0) * k).toFixed(1)}`);
      line.setAttribute("d", "M" + xy.join("L"));
      area.setAttribute("d", `M${(pct(pts[0][0]) * 10).toFixed(1)},100L${xy.join("L")}L${(pct(pts[pts.length - 1][0]) * 10).toFixed(1)},100Z`);
    }
    function render() {
      const a = pct(sel[0]), b = pct(sel[1]);
      shadeL.style.cssText = `left:0;width:${a}%`;
      shadeR.style.cssText = `left:${b}%;right:0`;
      frame.style.cssText = `left:${a}%;width:${b - a}%`;
      bar.style.cssText = `left:${a}%;width:${b - a}%`;
      hl.style.left = a + "%"; hr.style.left = b + "%";
      const f = fmtDay(sel[0], true), l = fmtDay(sel[1] - DAY, true);
      // one label over the window, kept inside the slider
      lbl.textContent = sel[1] - sel[0] === DAY ? f : `${f} – ${l}`;
      // a window too narrow for it: beside the window, on the side with room
      const W = root.clientWidth, lw = lbl.offsetWidth, xa = (a / 100) * W, xb = (b / 100) * W;
      const x = lw + 24 <= xb - xa ? (xa + xb - lw) / 2 : xa - lw - 10 >= 0 ? xa - lw - 10 : xb + 10;
      lbl.style.left = clamp(x, 0, Math.max(0, W - lw)) + "px";
      for (const [el, now, txt] of [[hl, sel[0], f], [hr, sel[1] - DAY, l]]) {
        el.setAttribute("aria-valuemin", span[0]); el.setAttribute("aria-valuemax", span[1] - DAY);
        el.setAttribute("aria-valuenow", now); el.setAttribute("aria-valuetext", txt);
      }
      bar.setAttribute("aria-valuemin", span[0]); bar.setAttribute("aria-valuemax", span[1] - DAY);
      bar.setAttribute("aria-valuenow", sel[0]); bar.setAttribute("aria-valuetext", `${f} to ${l}`);
    }
    function sync() {
      if (timer) return; // a keyboard change is waiting to be applied
      const p = urlState.picker;
      span = p && p.span();
      root.hidden = !span;
      if (!span) return;
      const b = p.bounds() || span;
      const from = clamp(b[0], span[0], span[1] - DAY);
      sel = [from, clamp(b[1], from + DAY, span[1])];
      drawSeries(); render();
    }
    function commit() {
      clearTimeout(timer); timer = null;
      const p = urlState.picker;
      if (!p || !span) return;
      const [from, to] = sel, cur = p.bounds();
      if (cur && cur[0] === from && cur[1] === to) return sync();
      let v = null;
      if (from <= span[0] && to >= span[1] && p.presets.includes("all")) v = { range: "all" };
      else if (to === span[1] && p.presets.includes(String((to - from) / DAY))) v = { range: String((to - from) / DAY) };
      urlState.chose(true);
      p.set(v || { range: "custom", from, to });
    }

    // ---- pointer: an edge, the window (pan), or the track outside the window (draw a new one; a click centers it)
    let drag = null;
    const tAt = x => { const r = root.getBoundingClientRect(); return span[0] + clamp((x - r.left) / r.width, 0, 1) * (span[1] - span[0]); };
    root.addEventListener("pointerdown", e => {
      if (!span || e.button !== 0) return;
      const t = tAt(e.clientX);
      const mode = e.target === hl ? "l" : e.target === hr ? "r" : e.target.closest(".fx-ts-bar") || (t > sel[0] && t < sel[1]) ? "pan" : "new";
      drag = { mode, t0: t, x0: e.clientX, sel0: sel.slice(), moved: false };
      root.setPointerCapture(e.pointerId);
      root.classList.add("fx-act");
      e.preventDefault();
    });
    root.addEventListener("pointermove", e => {
      if (!drag) return;
      if (Math.abs(e.clientX - drag.x0) > 2) drag.moved = true;
      if (!drag.moved) return;
      const t = tAt(e.clientX), [a, b] = drag.sel0, w = b - a;
      if (drag.mode === "l") sel = [clamp(snap(t), span[0], b - DAY), b];
      else if (drag.mode === "r") sel = [a, clamp(snap(t), a + DAY, span[1])];
      else if (drag.mode === "pan") { const f = clamp(snap(a + t - drag.t0), span[0], span[1] - w); sel = [f, f + w]; }
      else {
        const p = snap(drag.t0), q = snap(t), f = clamp(Math.min(p, q), span[0], span[1] - DAY);
        sel = [f, clamp(Math.max(p, q), f + DAY, span[1])];
      }
      render();
    });
    const end = e => {
      if (!drag) return;
      if (!drag.moved && drag.mode === "new") { // click outside the window: center the same window there
        const w = sel[1] - sel[0], f = clamp(snap(drag.t0 - w / 2), span[0], span[1] - w);
        sel = [f, f + w]; render();
      }
      drag = null;
      root.classList.remove("fx-act");
      if (e.type === "pointerup") commit(); else sync();
    };
    root.addEventListener("pointerup", end);
    root.addEventListener("pointercancel", end);
    root.addEventListener("dblclick", () => { if (span) { sel = span.slice(); render(); commit(); } });

    // ---- keyboard: arrows move a day (Shift: a week), Page Up / Down a month, Home / End to the bounds
    function onKey(e, which) {
      if (!span) return;
      const step = { ArrowRight: 1, ArrowUp: 1, ArrowLeft: -1, ArrowDown: -1, PageUp: 30, PageDown: -30 }[e.key];
      const [a, b] = sel, w = b - a;
      let n = null;
      if (step != null) {
        const d = step * (e.shiftKey && Math.abs(step) === 1 ? 7 : 1) * DAY;
        n = which === "l" ? [clamp(a + d, span[0], b - DAY), b] : which === "r" ? [a, clamp(b + d, a + DAY, span[1])]
          : (f => [f, f + w])(clamp(a + d, span[0], span[1] - w));
      } else if (e.key === "Home") n = which === "r" ? [a, a + DAY] : which === "l" ? [span[0], b] : [span[0], span[0] + w];
      else if (e.key === "End") n = which === "l" ? [b - DAY, b] : which === "r" ? [a, span[1]] : [span[1] - w, span[1]];
      else if (e.key === "Enter") { commit(); return; }
      if (!n) return;
      e.preventDefault();
      sel = n; render();
      clearTimeout(timer); timer = setTimeout(commit, 600);
    }
    hl.addEventListener("keydown", e => onKey(e, "l"));
    hr.addEventListener("keydown", e => onKey(e, "r"));
    bar.addEventListener("keydown", e => onKey(e, "pan"));
    for (const x of [hl, hr, bar]) x.addEventListener("blur", () => { if (timer) commit(); });

    const api = { el: root, sync, refresh() { series = undefined; sync(); }, remove() { sliders.delete(api); root.remove(); chart._fxSlider = null; } };
    chart._fxSlider = api;
    sliders.add(api);
    sync();
    return api;
  }

  window.FluidUI = { DAY, sticky, rangePicker, multiSelect, fmtDay, partialIndex, partialTitle, markPartial, timeSlider };
  // every page: stick the top-level filter bar, keep toggle and chart semantics in step
  // a nav that scrolls sideways starts with the current page in view
  function showCurrentTab() {
    for (const nav of document.querySelectorAll(".tabs, .subnav")) {
      const on = nav.querySelector('[aria-current="page"], [aria-current="true"], .on');
      if (on && nav.scrollWidth > nav.clientWidth) nav.scrollLeft = on.offsetLeft - nav.offsetLeft - (nav.clientWidth - on.offsetWidth) / 2;
    }
  }
  const go = () => { document.querySelectorAll(".wrap > .filters").forEach(sticky); a11y(); urlState.carry(); showCurrentTab(); };
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", go); else go();
})();
