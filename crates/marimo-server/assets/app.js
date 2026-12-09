"use strict";
(() => {
  const cfgEl = document.getElementById("marimo-config");
  const CFG = cfgEl ? JSON.parse(cfgEl.textContent) : { app_mode: false, token: "", wasm_hex: "", offline: false };
  const APP_MODE = Boolean(CFG.app_mode);
  const OFFLINE = Boolean(CFG.offline);
  const API_TOKEN = String(CFG.token || "");
  const WASM_HEX = String(CFG.wasm_hex || "");
  const PALETTE = ["#3b6ea5","#e07a22","#d14949","#5aa7a0","#4d924b","#d9b232","#9a6394","#e08ca2","#8b614b","#9c938c"];

  const cellsEl = document.getElementById("cells");
  const dagList = document.getElementById("dag-list");
  const dagErr = document.getElementById("dag-error");
  const apiErr = document.getElementById("api-error");
  const layoutEl = document.getElementById("layout");
  const dagPanel = document.getElementById("dag-panel");

  if (APP_MODE) {
    layoutEl.classList.add("app-mode");
    dagPanel.hidden = true;
  } else {
    ["btn-runtime","btn-run-stale","btn-run","btn-add","btn-save"].forEach(id => {
      const el = document.getElementById(id);
      if (el) el.hidden = false;
    });
  }

  let snap = null;
  let wasmModule = null;
  const cellNodes = new Map(); // cell_id -> { card, meta, ta, outEl, dirty, lastCode, lastOutKey, observers }

  function showError(msg) {
    if (!apiErr) return;
    apiErr.textContent = msg || "";
    apiErr.hidden = !msg;
  }

  async function initWasm() {
    if (!WASM_HEX || typeof WebAssembly !== "object") return;
    const bytes = new Uint8Array(WASM_HEX.length >> 1);
    for (let i = 0; i < bytes.length; i++) bytes[i] = parseInt(WASM_HEX.slice(i * 2, i * 2 + 2), 16);
    try {
      wasmModule = await WebAssembly.compile(bytes);
    } catch (_) {
      wasmModule = null;
    }
  }

  // Per-scatter isolated WASM instance so multiple scatter widgets never clobber one another!
  function instantiateScatterWasm() {
    if (!wasmModule) return null;
    try {
      const inst = new WebAssembly.Instance(wasmModule, {});
      return inst.exports;
    } catch (_) {
      return null;
    }
  }

  function renderMarkdown(md) {
    const div = document.createElement("div");
    for (const block of String(md).split(/\n\n+/)) {
      const t = block.trim();
      if (!t) continue;
      let el;
      if (t.startsWith("### ")) { el = document.createElement("h3"); el.textContent = t.slice(4); }
      else if (t.startsWith("## ")) { el = document.createElement("h2"); el.textContent = t.slice(3); }
      else if (t.startsWith("# ")) { el = document.createElement("h1"); el.textContent = t.slice(2); }
      else { el = document.createElement("p"); el.textContent = t; }
      div.appendChild(el);
    }
    return div;
  }

  function renderTable(tbl) {
    const table = document.createElement("table");
    table.className = "data-table";
    const thead = document.createElement("thead");
    const hr = document.createElement("tr");
    for (const c of tbl.columns || []) {
      const th = document.createElement("th"); th.textContent = c; hr.appendChild(th);
    }
    thead.appendChild(hr); table.appendChild(thead);
    const tbody = document.createElement("tbody");
    for (const r of (tbl.rows || []).slice(0, 120)) {
      const tr = document.createElement("tr");
      for (const cell of r) {
        const td = document.createElement("td"); td.textContent = cell === null ? "" : String(cell); tr.appendChild(td);
      }
      tbody.appendChild(tr);
    }
    table.appendChild(tbody);
    return table;
  }

  function renderUiControl(u) {
    const row = document.createElement("div");
    row.className = "ui-row";
    const lbl = document.createElement("label");
    lbl.textContent = u.label || u.id || "control";
    if (u.kind === "slider") {
      const inp = document.createElement("input");
      inp.type = "range"; inp.min = u.min; inp.max = u.max; inp.step = u.step || 1; inp.value = u.value;
      inp.disabled = OFFLINE;
      const val = document.createElement("span"); val.textContent = String(u.value);
      inp.addEventListener("input", () => { val.textContent = inp.value; });
      inp.addEventListener("change", () => !OFFLINE && postJson("/api/ui", { var_name: u.id, value: Number(inp.value) }));
      row.append(lbl, inp, val);
    } else if (u.kind === "dropdown") {
      const sel = document.createElement("select");
      sel.disabled = OFFLINE;
      for (const opt of u.options || []) {
        const o = document.createElement("option");
        o.value = opt; o.textContent = opt; o.selected = opt === u.value;
        sel.appendChild(o);
      }
      sel.addEventListener("change", () => !OFFLINE && postJson("/api/ui", { var_name: u.id, value: sel.value }));
      row.append(lbl, sel);
    } else if (u.kind === "checkbox") {
      const inp = document.createElement("input");
      inp.type = "checkbox";
      inp.checked = Boolean(u.value);
      inp.disabled = OFFLINE;
      inp.addEventListener("change", () => !OFFLINE && postJson("/api/ui", { var_name: u.id, value: Boolean(inp.checked) }));
      row.append(inp, lbl);
    } else {
      const inp = document.createElement("input");
      inp.type = "text"; inp.value = u.value ?? "";
      inp.disabled = OFFLINE;
      inp.addEventListener("change", () => !OFFLINE && postJson("/api/ui", { var_name: u.id, value: inp.value }));
      row.append(lbl, inp);
    }
    if (OFFLINE) {
      const note = document.createElement("span");
      note.className = "ui-note";
      note.textContent = "(static snapshot)";
      row.appendChild(note);
    }
    return row;
  }

  function renderEmbeddingScatter(spec, observersOut) {
    const pts = spec.points || [];
    const wrap = document.createElement("div");
    const bar = document.createElement("div"); bar.className = "scatter-bar";
    const status = document.createElement("span");
    const clearBtn = document.createElement("button"); clearBtn.type = "button"; clearBtn.textContent = "Clear brush"; clearBtn.hidden = true;
    bar.append(status, clearBtn);
    wrap.appendChild(bar);

    const grid = document.createElement("div"); grid.className = "scatter-wrap";
    const box = document.createElement("div"); box.className = "scatter-box";
    const canvas = document.createElement("canvas"); canvas.className = "scatter-canvas";
    box.appendChild(canvas);
    const legend = document.createElement("div"); legend.className = "scatter-legend";
    grid.append(box, legend);
    wrap.appendChild(grid);

    const tblWrap = document.createElement("div");
    wrap.appendChild(tblWrap);

    let minX = Infinity, maxX = -Infinity, minY = Infinity, maxY = -Infinity;
    const clusters = new Map();
    for (const p of pts) {
      if (!Number.isFinite(p.x) || !Number.isFinite(p.y)) continue;
      minX = Math.min(minX, p.x); maxX = Math.max(maxX, p.x);
      minY = Math.min(minY, p.y); maxY = Math.max(maxY, p.y);
      const cid = p.cluster ?? 0;
      if (!clusters.has(cid)) clusters.set(cid, { name: p.cluster_name || String(cid), count: 0 });
      clusters.get(cid).count++;
    }
    if (!Number.isFinite(minX)) { minX = -2.5; maxX = 2.5; minY = -2.5; maxY = 2.5; }
    const padX = Math.max(0.25, (maxX - minX) * 0.08);
    const padY = Math.max(0.25, (maxY - minY) * 0.08);
    minX -= padX; maxX += padX; minY -= padY; maxY += padY;

    let activeCluster = null;
    let brush = null;
    let dragStart = null;
    let hoveredIdx = -1;

    // Dedicated WASM engine instance per scatter widget — drives real selection & spatial picking!
    const w = instantiateScatterWasm();
    if (w && pts.length > 0) {
      w.marimo_reset(pts.length, 0);
      for (let i = 0; i < pts.length; i++) {
        const p = pts[i];
        w.marimo_set_point(i, p.x, p.y, p.cluster ?? 0, 0, p.year ?? 2025, 0.5, p.weight ?? 1.0);
      }
      w.marimo_finalize();
    }

    const PAD = { l: 48, r: 18, t: 18, b: 36 };
    function toScreen(x, y, cw, ch) {
      const sx = PAD.l + ((x - minX) / (maxX - minX)) * (cw - PAD.l - PAD.r);
      const sy = ch - PAD.b - ((y - minY) / (maxY - minY)) * (ch - PAD.t - PAD.b);
      return [sx, sy];
    }
    function toWorld(sx, sy, cw, ch) {
      const x = minX + ((sx - PAD.l) / (cw - PAD.l - PAD.r)) * (maxX - minX);
      const y = minY + ((ch - PAD.b - sy) / (ch - PAD.t - PAD.b)) * (maxY - minY);
      return [x, y];
    }

    function evaluateSelection() {
      if (w && pts.length > 0) {
        const maskLo = activeCluster === null ? 0xffffffff : (activeCluster < 32 ? (1 << activeCluster) >>> 0 : 0);
        const maskHi = activeCluster === null ? 0xffffffff : (activeCluster >= 32 ? (1 << (activeCluster - 32)) >>> 0 : 0);
        w.marimo_set_filters_64(maskLo, maskHi, 0xffffffff, 9999, 0);
        if (brush) w.marimo_set_brush(1, brush.minX, brush.minY, brush.maxX, brush.maxY);
        else w.marimo_set_brush(0, 0, 0, 0, 0);
        const count = w.marimo_recompute();
        // Always re-derive typed array views from fresh `w.memory.buffer` after WASM call!
        const buf = w.memory.buffer;
        const selMask = new Uint8Array(buf, w.marimo_selected_mask_ptr(), pts.length);
        const selIdx = new Uint32Array(buf, w.marimo_selected_indices_ptr(), count);
        return { selMask, selIdx, engine: "marimo-wasm" };
      }
      const selMask = new Uint8Array(pts.length);
      const selIdx = [];
      for (let i = 0; i < pts.length; i++) {
        const p = pts[i];
        const cid = p.cluster ?? 0;
        const cOk = activeCluster === null || cid === activeCluster;
        const bOk = !brush || (p.x >= brush.minX && p.x <= brush.maxX && p.y >= brush.minY && p.y <= brush.maxY);
        if (cOk && bOk) { selMask[i] = 1; selIdx.push(i); }
      }
      return { selMask, selIdx, engine: "js" };
    }

    let lastSelection = evaluateSelection();

    function draw(recompute) {
      if (recompute) lastSelection = evaluateSelection();
      const { selMask, selIdx, engine } = lastSelection;
      const rect = canvas.getBoundingClientRect();
      const dpr = window.devicePixelRatio || 1;
      const cw = Math.max(300, rect.width || 680);
      const ch = 460;
      if (canvas.width !== Math.round(cw * dpr) || canvas.height !== Math.round(ch * dpr)) {
        canvas.width = Math.round(cw * dpr); canvas.height = Math.round(ch * dpr);
      }
      const ctx = canvas.getContext("2d");
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      const cs = getComputedStyle(document.documentElement);
      ctx.fillStyle = cs.getPropertyValue("--panel").trim();
      ctx.fillRect(0, 0, cw, ch);

      ctx.strokeStyle = cs.getPropertyValue("--line").trim();
      ctx.lineWidth = 1;
      ctx.font = "11px ui-monospace,monospace";
      ctx.fillStyle = cs.getPropertyValue("--muted").trim();
      for (let t = 0; t <= 4; t++) {
        const wx = minX + (maxX - minX) * (t / 4);
        const [sx] = toScreen(wx, minY, cw, ch);
        ctx.beginPath(); ctx.moveTo(sx, PAD.t); ctx.lineTo(sx, ch - PAD.b); ctx.stroke();
        ctx.textAlign = "center"; ctx.fillText(wx.toFixed(1), sx, ch - 14);
        const wy = minY + (maxY - minY) * (t / 4);
        const [, sy] = toScreen(minX, wy, cw, ch);
        ctx.beginPath(); ctx.moveTo(PAD.l, sy); ctx.lineTo(cw - PAD.r, sy); ctx.stroke();
        ctx.textAlign = "right"; ctx.fillText(wy.toFixed(1), PAD.l - 8, sy + 4);
      }

      for (let i = 0; i < pts.length; i++) {
        const p = pts[i];
        const cid = p.cluster ?? 0;
        const isSel = selMask[i] !== 0;
        const [sx, sy] = toScreen(p.x, p.y, cw, ch);
        ctx.fillStyle = PALETTE[cid % PALETTE.length];
        ctx.globalAlpha = isSel ? 0.85 : 0.14;
        ctx.beginPath();
        ctx.arc(sx, sy, i === hoveredIdx ? 4.8 : (isSel ? 2.8 : 1.9), 0, Math.PI * 2);
        ctx.fill();
      }
      ctx.globalAlpha = 1;

      if (hoveredIdx >= 0 && hoveredIdx < pts.length) {
        const hp = pts[hoveredIdx];
        const [sx, sy] = toScreen(hp.x, hp.y, cw, ch);
        ctx.strokeStyle = cs.getPropertyValue("--ink").trim();
        ctx.lineWidth = 1.6;
        ctx.beginPath(); ctx.arc(sx, sy, 6.5, 0, Math.PI * 2); ctx.stroke();
      }

      if (brush) {
        const [x0, y0] = toScreen(brush.minX, brush.maxY, cw, ch);
        const [x1, y1] = toScreen(brush.maxX, brush.minY, cw, ch);
        ctx.fillStyle = "rgba(46,111,94,0.12)";
        ctx.strokeStyle = cs.getPropertyValue("--accent").trim();
        ctx.lineWidth = 1.5;
        ctx.fillRect(x0, y0, x1 - x0, y1 - y0);
        ctx.strokeRect(x0, y0, x1 - x0, y1 - y0);
      }

      clearBtn.hidden = !brush;
      const hoverTag = hoveredIdx >= 0 && pts[hoveredIdx] ? (" · " + pts[hoveredIdx].label) : "";
      status.textContent = (spec.title || "Embedding") + " · " + selIdx.length + " of " + pts.length +
        " selected (" + engine + ")" + (brush ? " (brushed)" : " · drag to brush") + hoverTag;

      if (recompute) {
        const rows = [];
        for (let k = 0; k < Math.min(30, selIdx.length); k++) {
          const p = pts[selIdx[k]];
          rows.push([p.label, p.cluster_name || String(p.cluster), p.x.toFixed(2), p.y.toFixed(2), p.summary || ""]);
        }
        tblWrap.replaceChildren(renderTable({ columns: ["Label", "Cluster", "X", "Y", "Summary"], rows }));
      }
    }

    for (const [cid, info] of clusters.entries()) {
      const btn = document.createElement("button");
      btn.type = "button"; btn.className = "legend-btn";
      const dot = document.createElement("span"); dot.className = "legend-dot"; dot.style.background = PALETTE[cid % PALETTE.length];
      const lbl = document.createElement("span"); lbl.textContent = info.name + " (" + info.count + ")";
      btn.append(dot, lbl);
      btn.addEventListener("click", () => {
        activeCluster = activeCluster === cid ? null : cid;
        [...legend.children].forEach((b, idx) => {
          const k = [...clusters.keys()][idx];
          b.classList.toggle("active", activeCluster === k);
          b.classList.toggle("off", activeCluster !== null && activeCluster !== k);
        });
        draw(true);
      });
      legend.appendChild(btn);
    }

    canvas.addEventListener("pointerdown", ev => {
      const r = canvas.getBoundingClientRect();
      dragStart = toWorld(ev.clientX - r.left, ev.clientY - r.top, r.width, 460);
      canvas.setPointerCapture(ev.pointerId);
    });
    canvas.addEventListener("pointermove", ev => {
      const r = canvas.getBoundingClientRect();
      const cur = toWorld(ev.clientX - r.left, ev.clientY - r.top, r.width, 460);
      if (dragStart) {
        brush = {
          minX: Math.min(dragStart[0], cur[0]), maxX: Math.max(dragStart[0], cur[0]),
          minY: Math.min(dragStart[1], cur[1]), maxY: Math.max(dragStart[1], cur[1]),
        };
        draw(true);
        return;
      }
      if (w && pts.length > 0) {
        const rad = ((12 / Math.max(100, r.width - PAD.l - PAD.r)) * (maxX - minX));
        const hit = w.marimo_pick(cur[0], cur[1], rad);
        if (hit !== hoveredIdx) { hoveredIdx = hit; draw(false); }
      }
    });
    canvas.addEventListener("pointerup", () => { dragStart = null; });
    canvas.addEventListener("pointerleave", () => { if (hoveredIdx >= 0) { hoveredIdx = -1; draw(false); } });
    clearBtn.addEventListener("click", () => { brush = null; draw(true); });

    if (typeof ResizeObserver === "function") {
      const ro = new ResizeObserver(() => draw(false));
      ro.observe(box);
      observersOut.push(ro);
    }
    requestAnimationFrame(() => draw(true));
    return wrap;
  }

  function renderOutputEl(out, observersOut) {
    const outEl = document.createElement("div");
    outEl.className = "cell-out";
    if (out.kind.type === "markdown") outEl.appendChild(renderMarkdown(out.kind.data));
    else if (out.kind.type === "html") {
      // Render raw HTML inside a sandboxed iframe so notebook HTML cannot break CSP or hijack the IDE.
      const frame = document.createElement("iframe");
      frame.className = "html-frame";
      frame.setAttribute("sandbox", "");
      frame.setAttribute("srcdoc", String(out.kind.data || ""));
      outEl.appendChild(frame);
    } else if (out.kind.type === "table") outEl.appendChild(renderTable(out.kind.data));
    else if (out.kind.type === "embedding_scatter") outEl.appendChild(renderEmbeddingScatter(out.kind.data, observersOut));
    else if (out.kind.type === "ui") outEl.appendChild(renderUiControl(out.kind.data));
    else if (out.kind.type === "error") {
      const pre = document.createElement("div"); pre.className = "cell-err"; pre.textContent = out.kind.data; outEl.appendChild(pre);
    } else if (out.kind.type === "text") {
      const pre = document.createElement("pre"); pre.textContent = out.kind.data; outEl.appendChild(pre);
    }

    // Also render any UI elements defined in the cell that were not the primary expression output.
    const primaryUiId = out.kind.type === "ui" ? out.kind.data?.id : null;
    for (const u of out.ui_elements || []) {
      if (u.kind === "embedding_scatter" || (primaryUiId && u.id === primaryUiId)) continue;
      outEl.appendChild(renderUiControl(u));
    }

    if (out.stdout) {
      const pre = document.createElement("pre"); pre.textContent = out.stdout; outEl.appendChild(pre);
    }
    if (out.stderr) {
      const pre = document.createElement("pre"); pre.className = "cell-stderr"; pre.textContent = out.stderr; outEl.appendChild(pre);
    }
    return outEl;
  }

  async function postJson(url, body) {
    showError("");
    const headers = { "Content-Type": "application/json" };
    if (API_TOKEN) headers["X-Marimo-Token"] = API_TOKEN;
    try {
      const res = await fetch(url, { method: "POST", headers, body: JSON.stringify(body) });
      if (!res.ok) {
        const msg = await res.text();
        showError(url + " (" + res.status + "): " + msg);
        return false;
      }
      snap = await res.json();
      render();
      return true;
    } catch (err) {
      showError("Network error: " + String(err));
      return false;
    }
  }

  function render() {
    if (!snap) return;
    const rtBtn = document.getElementById("btn-runtime");
    if (rtBtn) rtBtn.textContent = "Runtime: " + (snap.dag.mode === "lazy" ? "Lazy" : "Autorun");

    const liveIds = new Set();
    for (const cell of snap.notebook.cells) {
      const out = snap.outputs[cell.id];
      if (APP_MODE && cell.hide_code && !out) continue;
      liveIds.add(cell.id);

      let entry = cellNodes.get(cell.id);
      if (!entry) {
        const card = document.createElement("section");
        card.className = "cell";
        let meta = null, ta = null;
        if (!APP_MODE) {
          const head = document.createElement("div"); head.className = "cell-head";
          meta = document.createElement("span");
          const actions = document.createElement("span");
          const runBtn = document.createElement("button"); runBtn.type = "button"; runBtn.textContent = "Run";
          const delBtn = document.createElement("button"); delBtn.type = "button"; delBtn.textContent = "Delete";
          ta = document.createElement("textarea"); ta.className = "cell-code"; ta.value = cell.code;
          ta.addEventListener("input", () => { entry.dirty = true; });
          runBtn.addEventListener("click", async () => {
            entry.dirty = false;
            await postJson("/api/cell/update", { cell_id: cell.id, code: ta.value });
          });
          delBtn.addEventListener("click", () => postJson("/api/cell/delete", { cell_id: cell.id }));
          actions.append(runBtn, " ", delBtn);
          head.append(meta, actions);
          card.append(head, ta);
        }
        entry = { card, meta, ta, outEl: null, dirty: false, lastCode: cell.code, lastOutKey: "", observers: [] };
        cellNodes.set(cell.id, entry);
      }

      const st = snap.dag.statuses[cell.id] || "fresh";
      entry.card.className = "cell" + (st === "stale" ? " stale" : st === "error" ? " error" : "");
      if (entry.meta) {
        entry.meta.textContent = "cell " + cell.id + " (" + st + ") · defs:[" + cell.analysis.defs.join(",") +
          "] · refs:[" + cell.analysis.refs.join(",") + "]";
      }
      if (entry.ta && !entry.dirty && entry.lastCode !== cell.code) {
        entry.ta.value = cell.code;
        entry.lastCode = cell.code;
      }

      const outKey = out ? JSON.stringify(out) : "";
      if (outKey !== entry.lastOutKey) {
        entry.observers.forEach(o => o.disconnect());
        entry.observers = [];
        if (entry.outEl) { entry.outEl.remove(); entry.outEl = null; }
        if (out) {
          const nextOut = renderOutputEl(out, entry.observers);
          if (nextOut.childNodes.length > 0) {
            entry.card.appendChild(nextOut);
            entry.outEl = nextOut;
          }
        }
        entry.lastOutKey = outKey;
      }
      if (entry.card.parentElement !== cellsEl) cellsEl.appendChild(entry.card);
    }

    // Remove deleted cell cards & disconnect their ResizeObservers cleanly.
    for (const [cid, entry] of cellNodes.entries()) {
      if (!liveIds.has(cid)) {
        entry.observers.forEach(o => o.disconnect());
        entry.card.remove();
        cellNodes.delete(cid);
      }
    }

    if (!APP_MODE) {
      dagErr.hidden = !snap.dag_error;
      dagErr.textContent = snap.dag_error || "";
      dagList.replaceChildren();
      for (const cid of snap.dag.topo_order) {
        const item = document.createElement("div"); item.className = "dag-item";
        const strong = document.createElement("strong"); strong.textContent = "Cell " + cid;
        item.append(strong, document.createTextNode(" (" + (snap.dag.statuses[cid] || "fresh") + ")"));
        const edges = snap.dag.edges.filter(e => e.from === cid);
        if (edges.length) {
          const sub = document.createElement("div"); sub.className = "dag-vars";
          sub.textContent = "-> " + edges.map(e => "cell " + e.to + " (" + e.variables.join(",") + ")").join("; ");
          item.appendChild(sub);
        }
        dagList.appendChild(item);
      }
    }
  }

  document.getElementById("btn-theme")?.addEventListener("click", () => {
    const cur = document.documentElement.getAttribute("data-theme");
    document.documentElement.setAttribute("data-theme", cur === "dark" ? "light" : "dark");
  });
  document.getElementById("btn-run")?.addEventListener("click", () => postJson("/api/run", {}));
  document.getElementById("btn-run-stale")?.addEventListener("click", () => postJson("/api/run-stale", {}));
  document.getElementById("btn-add")?.addEventListener("click", () => postJson("/api/cell/add", { code: "# new reactive cell\n", hide_code: false }));
  document.getElementById("btn-runtime")?.addEventListener("click", () => {
    const next = snap && snap.dag.mode === "lazy" ? "autorun" : "lazy";
    postJson("/api/mode", { mode: next });
  });
  document.getElementById("btn-save")?.addEventListener("click", async () => {
    const headers = API_TOKEN ? { "X-Marimo-Token": API_TOKEN } : {};
    const r = await fetch("/api/save", { method: "POST", headers });
    const txt = await r.text();
    if (!r.ok) showError("Save refused: " + txt);
    else showError("");
    const btn = document.getElementById("btn-save");
    btn.textContent = r.ok ? "Saved" : "Refused";
    setTimeout(() => { btn.textContent = "Save .py"; }, 1800);
  });

  function connectWs() {
    if (OFFLINE) return;
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    const qs = API_TOKEN ? ("?token=" + encodeURIComponent(API_TOKEN)) : "";
    const ws = new WebSocket(proto + "//" + location.host + "/ws" + qs);
    ws.onmessage = ev => { snap = JSON.parse(ev.data); render(); };
    ws.onclose = () => { setTimeout(connectWs, 1500); };
  }

  (async () => {
    await initWasm();
    const embedded = document.getElementById("marimo-snapshot");
    if (embedded) {
      snap = JSON.parse(embedded.textContent);
      render();
    } else {
      const headers = API_TOKEN ? { "X-Marimo-Token": API_TOKEN } : {};
      const res = await fetch("/api/state", { headers });
      if (!res.ok) { showError("Auth/state error (" + res.status + "): " + (await res.text())); return; }
      snap = await res.json();
      render();
      connectWs();
    }
  })();
})();
