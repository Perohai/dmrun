import * as vscode from "vscode";
import * as crypto from "crypto";

export interface CallGraphNode {
  id: string;
  label: string;
  kind: "proc" | "signal" | "component" | "type";
  type_path?: string;
  proc_name?: string;
  file?: string;
  line?: number;
  column?: number;
  direction?: "root" | "incoming" | "outgoing";
}

export interface CallGraphEdge {
  from: string;
  to: string;
  kind: "call" | "override" | "proc_ref" | "signal" | "component";
  label?: string;
}

export interface CallGraphResponse {
  root: string;
  root_label: string;
  nodes: CallGraphNode[];
  edges: CallGraphEdge[];
  truncated?: boolean;
}

interface CallGraphSession {
  panel: vscode.WebviewPanel;
  ready: boolean;
  depth: number;
  latestGraph: CallGraphResponse | null;
  fetchGraph: (depth: number) => Promise<CallGraphResponse | null>;
  onJumpToLocation: (file: string, line: number, column?: number) => Promise<void>;
}

let activeSession: CallGraphSession | null = null;

export async function openCallGraphPanel(
  fetchGraph: (depth: number) => Promise<CallGraphResponse | null>,
  onJumpToLocation: (file: string, line: number, column?: number) => Promise<void>
): Promise<void> {
  const initialDepth = activeSession?.depth ?? 1;
  let initialGraph: CallGraphResponse | null = null;
  try {
    initialGraph = await fetchGraph(initialDepth);
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    void vscode.window.showErrorMessage(`DMRun Call & Signal Graph failed: ${msg}`);
    return;
  }

  if (!initialGraph && !activeSession) {
    void vscode.window.showInformationMessage(
      "DMRun: No proc, signal, or type found at the cursor for Call & Signal Graph."
    );
    return;
  }

  const titleLabel = initialGraph?.root_label || initialGraph?.root || "Call & Signal Graph";
  const panelTitle = `Call Graph: ${titleLabel}`;

  if (activeSession) {
    activeSession.fetchGraph = fetchGraph;
    activeSession.onJumpToLocation = onJumpToLocation;
    activeSession.latestGraph = initialGraph;
    activeSession.panel.title = panelTitle;
    activeSession.panel.reveal(vscode.ViewColumn.Beside, false);
    if (activeSession.ready) {
      void activeSession.panel.webview.postMessage({
        type: "graph",
        graph: initialGraph,
        depth: activeSession.depth
      });
    }
    return;
  }

  const panel = vscode.window.createWebviewPanel(
    "dmrun.callGraph",
    panelTitle,
    vscode.ViewColumn.Beside,
    { enableScripts: true, retainContextWhenHidden: true }
  );

  const session: CallGraphSession = {
    panel,
    ready: false,
    depth: initialDepth,
    latestGraph: initialGraph,
    fetchGraph,
    onJumpToLocation
  };
  activeSession = session;

  panel.webview.html = buildCallGraphHtml(panel.webview);

  const reloadGraph = async (depth: number) => {
    const clamped = Math.max(1, Math.min(3, Math.round(depth) || 1));
    session.depth = clamped;
    void panel.webview.postMessage({ type: "loading", depth: clamped });
    try {
      const next = await session.fetchGraph(clamped);
      if (activeSession !== session) {
        return;
      }
      session.latestGraph = next;
      if (next) {
        panel.title = `Call Graph: ${next.root_label || next.root}`;
      }
      void panel.webview.postMessage({ type: "graph", graph: next, depth: clamped });
    } catch (err) {
      if (activeSession !== session) {
        return;
      }
      void panel.webview.postMessage({
        type: "error",
        message: err instanceof Error ? err.message : String(err)
      });
    }
  };

  const msgSub = panel.webview.onDidReceiveMessage(async (raw: unknown) => {
    if (!raw || typeof raw !== "object") {
      return;
    }
    const msg = raw as Record<string, unknown>;
    switch (msg.type) {
      case "ready":
        session.ready = true;
        void panel.webview.postMessage({
          type: "graph",
          graph: session.latestGraph,
          depth: session.depth
        });
        break;
      case "setDepth":
        await reloadGraph(Number(msg.depth) || 1);
        break;
      case "refresh":
        await reloadGraph(session.depth);
        break;
      case "jump": {
        const file = String(msg.file ?? "").trim();
        const line = Number(msg.line) || 1;
        const column = typeof msg.column === "number" ? msg.column : undefined;
        if (file) {
          try {
            await session.onJumpToLocation(file, line, column);
          } catch (err) {
            const errMsg = err instanceof Error ? err.message : String(err);
            void vscode.window.showWarningMessage(`DMRun: Failed to open ${file}:${line}: ${errMsg}`);
          }
        }
        break;
      }
    }
  });

  panel.onDidDispose(() => {
    msgSub.dispose();
    if (activeSession === session) {
      activeSession = null;
    }
  });
}

function buildCallGraphHtml(webview: vscode.Webview): string {
  const nonce = crypto.randomBytes(16).toString("hex");
  const csp = [
    "default-src 'none'",
    `img-src ${webview.cspSource} data:`,
    "style-src 'unsafe-inline'",
    `script-src 'nonce-${nonce}'`
  ].join("; ");

  return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8" />
<meta http-equiv="Content-Security-Policy" content="${csp}" />
<title>DMRun Call &amp; Signal Graph</title>
<style>
  :root {
    --bg: var(--vscode-editor-background, #181a1f);
    --surface: var(--vscode-sideBar-background, #21252b);
    --border: var(--vscode-panel-border, #383c44);
    --fg: var(--vscode-foreground, #dcdfe4);
    --muted: var(--vscode-descriptionForeground, #8b949e);
    --accent: var(--vscode-button-background, #2b67d5);
    --accent-fg: var(--vscode-button-foreground, #ffffff);
    --input-bg: var(--vscode-input-background, #2c313a);
    --input-fg: var(--vscode-input-foreground, #dcdfe4);
    --hover: var(--vscode-list-hoverBackground, rgba(128, 128, 128, 0.16));
    --c-call: #4ea1ff;
    --c-signal: #f59e0b;
    --c-component: #22c55e;
    --c-override: #a855f7;
    --c-proc-ref: #ec4899;
    --c-type: #a855f7;
  }
  * { box-sizing: border-box; }
  html, body {
    margin: 0; padding: 0; width: 100%; height: 100%; overflow: hidden;
    background: var(--bg); color: var(--fg);
    font-family: var(--vscode-font-family, system-ui, -apple-system, sans-serif);
    font-size: 12px;
  }
  .shell {
    display: flex; flex-direction: column; width: 100%; height: 100%;
  }
  .toolbar {
    display: flex; flex-wrap: wrap; align-items: center; gap: 6px;
    padding: 7px 10px;
    background: var(--surface);
    border-bottom: 1px solid var(--border);
  }
  .root-pill {
    display: inline-flex; align-items: center; gap: 6px;
    max-width: 340px; padding: 3px 8px;
    border: 1px solid var(--border); border-radius: 3px;
    background: var(--bg);
    font-family: var(--vscode-editor-font-family, monospace);
    font-weight: 600; font-size: 11.5px;
    overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
  }
  .root-dot {
    width: 7px; height: 7px; border-radius: 50%; flex: none;
    background: var(--c-call);
  }
  .trunc-pill {
    display: none; padding: 2px 6px; border-radius: 3px; font-size: 10.5px;
    border: 1px solid rgba(245, 158, 11, 0.5); color: #f59e0b;
    background: rgba(245, 158, 11, 0.08);
  }
  .trunc-pill.show { display: inline-block; }
  .divider {
    width: 1px; height: 18px; background: var(--border); margin: 0 2px;
  }
  .seg-group {
    display: inline-flex; align-items: center; border: 1px solid var(--border);
    border-radius: 3px; overflow: hidden;
  }
  .seg-label {
    padding: 3px 6px; font-size: 11px; color: var(--muted);
    background: var(--bg); border-right: 1px solid var(--border);
  }
  .seg-btn {
    border: 0; border-right: 1px solid var(--border); border-radius: 0;
    padding: 3px 8px; background: transparent; color: var(--fg);
    cursor: pointer; font-size: 11.5px;
  }
  .seg-btn:last-child { border-right: 0; }
  .seg-btn:hover { background: var(--hover); }
  .seg-btn.active { background: var(--accent); color: var(--accent-fg); }

  .filter-chip {
    display: inline-flex; align-items: center; gap: 5px;
    padding: 3px 8px; border-radius: 3px;
    border: 1px solid var(--border); background: var(--bg); color: var(--muted);
    cursor: pointer; user-select: none; font-size: 11px;
  }
  .filter-chip:hover { border-color: var(--fg); color: var(--fg); }
  .filter-chip.active {
    color: var(--fg); border-color: var(--chip-color, var(--accent));
    background: rgba(128, 128, 128, 0.12);
  }
  .chip-dot {
    width: 7px; height: 7px; border-radius: 2px; flex: none;
    background: var(--chip-color, var(--muted));
    opacity: 0.35;
  }
  .filter-chip.active .chip-dot { opacity: 1; }

  .btn {
    background: var(--input-bg); color: var(--input-fg);
    border: 1px solid var(--border); border-radius: 3px;
    padding: 3px 8px; font-size: 11.5px; cursor: pointer;
  }
  .btn:hover { border-color: var(--accent); }
  .search-input {
    width: 148px; padding: 3px 7px; font-size: 11.5px;
    background: var(--input-bg); color: var(--input-fg);
    border: 1px solid var(--border); border-radius: 3px;
    outline: none;
  }
  .search-input:focus { border-color: var(--accent); }
  .spacer { flex: 1; }

  .stage {
    position: relative; flex: 1; overflow: hidden;
    background-color: var(--bg);
    background-image: radial-gradient(rgba(128, 128, 128, 0.18) 1px, transparent 1px);
    background-size: 20px 20px;
  }
  #graphSvg {
    display: block; width: 100%; height: 100%;
    cursor: grab; user-select: none; -webkit-user-select: none;
  }
  #graphSvg.dragging { cursor: grabbing; }

  .col-header {
    font-size: 10px; font-weight: 600; letter-spacing: 0.06em;
    text-transform: uppercase; fill: var(--muted);
    pointer-events: none;
  }
  .edge-path {
    fill: none; stroke-width: 1.5; opacity: 0.78;
    transition: opacity 0.12s ease, stroke-width 0.12s ease;
  }
  .edge-path.dim { opacity: 0.14; }
  .edge-path.hi { opacity: 1; stroke-width: 2.4; }
  .edge-label-bg {
    fill: var(--surface); stroke: var(--border); stroke-width: 0.8;
    rx: 3; ry: 3;
  }
  .edge-label-text {
    font-size: 9.5px; fill: var(--muted);
    font-family: var(--vscode-editor-font-family, monospace);
    pointer-events: none;
  }
  .node-g {
    cursor: pointer;
    transition: opacity 0.12s ease;
  }
  .node-g.no-loc { cursor: default; }
  .node-g.dim { opacity: 0.22; }
  .node-rect {
    fill: var(--surface); stroke: var(--border); stroke-width: 1;
    rx: 4; ry: 4;
  }
  .node-g:hover .node-rect { stroke: var(--fg); stroke-width: 1.5; }
  .node-g.is-root .node-rect {
    stroke: var(--c-call); stroke-width: 2;
  }
  .node-g.is-match .node-rect {
    stroke: #f59e0b; stroke-width: 2;
  }
  .node-title {
    font-family: var(--vscode-editor-font-family, monospace);
    font-size: 11.5px; font-weight: 600; fill: var(--fg);
    pointer-events: none;
  }
  .node-sub {
    font-family: var(--vscode-editor-font-family, monospace);
    font-size: 10px; fill: var(--muted);
    pointer-events: none;
  }
  .node-badge-text {
    font-size: 8.5px; font-weight: 700; letter-spacing: 0.04em;
    fill: #ffffff; pointer-events: none;
  }

  .tooltip {
    position: absolute; pointer-events: none; z-index: 20;
    display: none; max-width: 360px;
    background: var(--surface); color: var(--fg);
    border: 1px solid var(--border); border-radius: 4px;
    padding: 6px 9px; font-size: 11px; line-height: 1.45;
  }
  .tooltip.show { display: block; }
  .tt-title {
    font-family: var(--vscode-editor-font-family, monospace);
    font-weight: 600; word-break: break-all;
  }
  .tt-meta { color: var(--muted); margin-top: 2px; word-break: break-all; }
  .tt-hint { color: var(--c-call); margin-top: 4px; font-size: 10.5px; }

  .overlay-state {
    position: absolute; inset: 0; display: none;
    align-items: center; justify-content: center;
    background: rgba(0, 0, 0, 0.22); color: var(--muted);
    font-size: 12.5px; pointer-events: none;
  }
  .overlay-state.show { display: flex; }

  .statusbar {
    display: flex; align-items: center; gap: 12px; flex-wrap: wrap;
    padding: 4px 10px; font-size: 11px; color: var(--muted);
    background: var(--surface); border-top: 1px solid var(--border);
  }
  .legend-pair { display: inline-flex; align-items: center; gap: 4px; }
  .legend-line {
    display: inline-block; width: 14px; height: 2px; vertical-align: middle;
  }
</style>
</head>
<body>
<div class="shell">
  <div class="toolbar">
    <div class="root-pill" id="rootLabel" title="">
      <span class="root-dot"></span>
      <span id="rootText">Loading...</span>
    </div>
    <span class="trunc-pill" id="truncBadge">Truncated</span>
    <div class="divider"></div>
    <div class="seg-group" role="group" aria-label="Graph depth">
      <span class="seg-label">Depth</span>
      <button class="seg-btn active" data-depth="1">1</button>
      <button class="seg-btn" data-depth="2">2</button>
      <button class="seg-btn" data-depth="3">3</button>
    </div>
    <div class="divider"></div>
    <button class="filter-chip active" data-edge="call" style="--chip-color:var(--c-call)"><span class="chip-dot"></span>Calls</button>
    <button class="filter-chip active" data-edge="signal" style="--chip-color:var(--c-signal)"><span class="chip-dot"></span>Signals</button>
    <button class="filter-chip active" data-edge="component" style="--chip-color:var(--c-component)"><span class="chip-dot"></span>Components</button>
    <button class="filter-chip active" data-edge="override" style="--chip-color:var(--c-override)"><span class="chip-dot"></span>Overrides</button>
    <button class="filter-chip active" data-edge="proc_ref" style="--chip-color:var(--c-proc-ref)"><span class="chip-dot"></span>PROC_REF</button>
    <span class="spacer"></span>
    <input class="search-input" id="filterInput" type="text" placeholder="Filter nodes..." />
    <button class="btn" id="btnFit" title="Fit graph to view">Fit</button>
    <button class="btn" id="btnRefresh" title="Refresh graph">Refresh</button>
  </div>

  <div class="stage" id="stage">
    <svg id="graphSvg" xmlns="http://www.w3.org/2000/svg">
      <defs id="svgDefs"></defs>
      <g id="viewport">
        <g id="headersLayer"></g>
        <g id="edgesLayer"></g>
        <g id="nodesLayer"></g>
      </g>
    </svg>
    <div class="tooltip" id="tooltip"></div>
    <div class="overlay-state show" id="overlayState">Loading call &amp; signal graph...</div>
  </div>

  <div class="statusbar">
    <span id="statsText">0 nodes · 0 edges</span>
    <span id="zoomText">100%</span>
    <span class="spacer"></span>
    <span class="legend-pair"><span class="legend-line" style="background:var(--c-call)"></span>Call</span>
    <span class="legend-pair"><span class="legend-line" style="border-top:2px dashed var(--c-signal)"></span>Signal</span>
    <span class="legend-pair"><span class="legend-line" style="border-top:2px dotted var(--c-component)"></span>Component</span>
    <span class="legend-pair"><span class="legend-line" style="background:var(--c-override)"></span>Override</span>
    <span class="legend-pair"><span class="legend-line" style="border-top:2px dotted var(--c-proc-ref)"></span>PROC_REF</span>
    <span>Wheel: zoom · Drag: pan · Click node: jump to DM</span>
  </div>
</div>

<script nonce="${nonce}">
(function () {
  const SVG_NS = "http://www.w3.org/2000/svg";
  const vscode = acquireVsCodeApi();

  const stage = document.getElementById("stage");
  const svg = document.getElementById("graphSvg");
  const svgDefs = document.getElementById("svgDefs");
  const viewport = document.getElementById("viewport");
  const headersLayer = document.getElementById("headersLayer");
  const edgesLayer = document.getElementById("edgesLayer");
  const nodesLayer = document.getElementById("nodesLayer");
  const rootLabel = document.getElementById("rootLabel");
  const rootText = document.getElementById("rootText");
  const truncBadge = document.getElementById("truncBadge");
  const statsText = document.getElementById("statsText");
  const zoomText = document.getElementById("zoomText");
  const tooltip = document.getElementById("tooltip");
  const overlayState = document.getElementById("overlayState");
  const filterInput = document.getElementById("filterInput");
  const depthBtns = Array.from(document.querySelectorAll(".seg-btn"));
  const filterChips = Array.from(document.querySelectorAll(".filter-chip"));

  const EDGE_STYLE = {
    call:      { color: "#4ea1ff", dash: "",      label: "call" },
    signal:    { color: "#f59e0b", dash: "6 3",   label: "signal" },
    component: { color: "#22c55e", dash: "3 3",   label: "component" },
    override:  { color: "#a855f7", dash: "",      label: "override" },
    proc_ref:  { color: "#ec4899", dash: "2 3",   label: "proc_ref" }
  };

  const NODE_KIND_STYLE = {
    proc:      { color: "#4ea1ff", tag: "PROC" },
    signal:    { color: "#f59e0b", tag: "SIG" },
    component: { color: "#22c55e", tag: "COMP" },
    type:      { color: "#a855f7", tag: "TYPE" }
  };

  const enabledEdges = new Set(["call", "signal", "component", "override", "proc_ref"]);
  let currentGraph = null;
  let currentDepth = 1;
  let searchQuery = "";
  let layoutBounds = { minX: 0, maxX: 300, minY: 0, maxY: 200 };
  let cam = { tx: 40, ty: 40, scale: 1 };
  let dragState = null;

  function svgEl(tag, attrs) {
    const el = document.createElementNS(SVG_NS, tag);
    if (attrs) {
      for (const [k, v] of Object.entries(attrs)) {
        el.setAttribute(k, String(v));
      }
    }
    return el;
  }

  function buildArrowMarkers() {
    svgDefs.innerHTML = "";
    for (const [kind, st] of Object.entries(EDGE_STYLE)) {
      const marker = svgEl("marker", {
        id: "arrow-" + kind,
        viewBox: "0 0 10 8",
        refX: "9",
        refY: "4",
        markerWidth: "7",
        markerHeight: "7",
        orient: "auto"
      });
      marker.appendChild(svgEl("path", { d: "M 0 0.8 L 9.5 4 L 0 7.2 z", fill: st.color }));
      svgDefs.appendChild(marker);
    }
  }
  buildArrowMarkers();

  function applyTransform() {
    viewport.setAttribute("transform", "translate(" + cam.tx.toFixed(1) + "," + cam.ty.toFixed(1) + ") scale(" + cam.scale.toFixed(4) + ")");
    zoomText.textContent = Math.round(cam.scale * 100) + "%";
  }

  function fitToView() {
    const rect = stage.getBoundingClientRect();
    const w = Math.max(120, rect.width);
    const h = Math.max(120, rect.height);
    const gw = Math.max(1, layoutBounds.maxX - layoutBounds.minX);
    const gh = Math.max(1, layoutBounds.maxY - layoutBounds.minY);
    const pad = 44;
    const scale = Math.max(0.25, Math.min(1.25, Math.min((w - pad * 2) / gw, (h - pad * 2) / gh)));
    cam.scale = scale;
    cam.tx = w / 2 - ((layoutBounds.minX + layoutBounds.maxX) / 2) * scale;
    cam.ty = h / 2 - ((layoutBounds.minY + layoutBounds.maxY) / 2) * scale;
    applyTransform();
  }

  function truncateStr(s, maxLen) {
    if (!s) return "";
    return s.length <= maxLen ? s : s.slice(0, maxLen - 1) + "…";
  }

  function shortFile(file, line) {
    if (!file) return "";
    const norm = String(file).replace(/\\\\/g, "/");
    const parts = norm.split("/");
    const base = parts.length > 2 ? parts.slice(-2).join("/") : norm;
    return line ? base + ":" + line : base;
  }

  function computeLayeredLayout(graph) {
    const nodeById = new Map();
    for (const n of graph.nodes || []) {
      nodeById.set(n.id, n);
    }

    const activeEdges = (graph.edges || []).filter(
      (e) => enabledEdges.has(e.kind) && nodeById.has(e.from) && nodeById.has(e.to)
    );

    const rootId = graph.root;
    const visibleIds = new Set();
    if (nodeById.has(rootId)) {
      visibleIds.add(rootId);
    }
    for (const e of activeEdges) {
      visibleIds.add(e.from);
      visibleIds.add(e.to);
    }
    if (activeEdges.length === 0) {
      for (const n of graph.nodes || []) {
        visibleIds.add(n.id);
      }
    }

    // Build adjacency lists for BFS column placement centered at root (col 0).
    const incomingAdj = new Map();
    const outgoingAdj = new Map();
    for (const id of visibleIds) {
      incomingAdj.set(id, []);
      outgoingAdj.set(id, []);
    }
    for (const e of activeEdges) {
      outgoingAdj.get(e.from)?.push(e.to);
      incomingAdj.get(e.to)?.push(e.from);
    }

    const colOf = new Map();
    if (visibleIds.has(rootId)) {
      colOf.set(rootId, 0);
      // Outgoing BFS -> positive columns (+1, +2, ...)
      const qOut = [rootId];
      while (qOut.length > 0) {
        const cur = qOut.shift();
        const curCol = colOf.get(cur) || 0;
        for (const nxt of outgoingAdj.get(cur) || []) {
          if (!colOf.has(nxt)) {
            colOf.set(nxt, curCol + 1);
            qOut.push(nxt);
          }
        }
      }
      // Incoming BFS -> negative columns (-1, -2, ...)
      const qIn = [rootId];
      while (qIn.length > 0) {
        const cur = qIn.shift();
        const curCol = colOf.get(cur) || 0;
        for (const prev of incomingAdj.get(cur) || []) {
          if (!colOf.has(prev)) {
            colOf.set(prev, curCol - 1);
            qIn.push(prev);
          }
        }
      }
    }

    for (const id of visibleIds) {
      if (!colOf.has(id)) {
        const n = nodeById.get(id);
        if (n?.direction === "root") colOf.set(id, 0);
        else if (n?.direction === "incoming") colOf.set(id, -1);
        else colOf.set(id, 1);
      }
    }

    // Group nodes by column index
    const cols = new Map();
    for (const id of visibleIds) {
      const c = colOf.get(id) ?? 0;
      if (!cols.has(c)) cols.set(c, []);
      cols.get(c).push(nodeById.get(id));
    }

    const kindRank = { proc: 0, type: 1, signal: 2, component: 3 };
    const sortedColKeys = Array.from(cols.keys()).sort((a, b) => a - b);
    for (const c of sortedColKeys) {
      cols.get(c).sort((a, b) => {
        if (a.id === rootId) return -1;
        if (b.id === rootId) return 1;
        const ka = kindRank[a.kind] ?? 9;
        const kb = kindRank[b.kind] ?? 9;
        if (ka !== kb) return ka - kb;
        return String(a.label || a.id).localeCompare(String(b.label || b.id));
      });
    }

    // Compute per-node box dimensions and per-column widths
    const nodeH = 48;
    const rowGap = 16;
    const colGap = 96;
    const colWidths = new Map();
    const nodeWidths = new Map();

    for (const c of sortedColKeys) {
      let maxW = 180;
      for (const n of cols.get(c)) {
        const titleLen = Math.min(34, (n.label || n.id).length);
        const subText = n.type_path || shortFile(n.file, n.line);
        const subLen = Math.min(36, subText.length);
        const estW = Math.max(180, Math.min(286, Math.max(titleLen * 7.2 + 64, subLen * 6.2 + 24)));
        nodeWidths.set(n.id, Math.round(estW));
        if (estW > maxW) maxW = Math.round(estW);
      }
      colWidths.set(c, maxW);
    }

    // Assign X positions for each column
    const colX = new Map();
    let cursorX = 0;
    for (const c of sortedColKeys) {
      colX.set(c, cursorX);
      cursorX += (colWidths.get(c) || 200) + colGap;
    }

    // Initial Y positions centered around 0
    const pos = new Map();
    for (const c of sortedColKeys) {
      const list = cols.get(c);
      const totalH = list.length * nodeH + Math.max(0, list.length - 1) * rowGap;
      const startY = -totalH / 2;
      const cx = colX.get(c) || 0;
      const cw = colWidths.get(c) || 200;
      list.forEach((n, idx) => {
        const nw = nodeWidths.get(n.id) || cw;
        pos.set(n.id, {
          x: cx + Math.round((cw - nw) / 2),
          y: startY + idx * (nodeH + rowGap),
          w: nw,
          h: nodeH,
          col: c
        });
      });
    }

    // One barycenter ordering pass outward from column 0 to reduce crossings
    const orderByNeighborY = (c, neighborMap) => {
      const list = cols.get(c);
      if (!list || list.length <= 1) return;
      const scores = new Map();
      for (const n of list) {
        const nbrs = (neighborMap.get(n.id) || []).filter((id) => pos.has(id));
        if (nbrs.length === 0) {
          scores.set(n.id, pos.get(n.id).y);
        } else {
          let sum = 0;
          for (const nid of nbrs) sum += pos.get(nid).y;
          scores.set(n.id, sum / nbrs.length);
        }
      }
      list.sort((a, b) => (scores.get(a.id) ?? 0) - (scores.get(b.id) ?? 0));
      const totalH = list.length * nodeH + Math.max(0, list.length - 1) * rowGap;
      const startY = -totalH / 2;
      const cx = colX.get(c) || 0;
      const cw = colWidths.get(c) || 200;
      list.forEach((n, idx) => {
        const nw = nodeWidths.get(n.id) || cw;
        pos.set(n.id, {
          x: cx + Math.round((cw - nw) / 2),
          y: startY + idx * (nodeH + rowGap),
          w: nw,
          h: nodeH,
          col: c
        });
      });
    };

    for (const c of sortedColKeys.filter((k) => k > 0)) {
      orderByNeighborY(c, incomingAdj);
    }
    for (const c of sortedColKeys.filter((k) => k < 0).reverse()) {
      orderByNeighborY(c, outgoingAdj);
    }

    return {
      nodes: Array.from(visibleIds).map((id) => nodeById.get(id)),
      edges: activeEdges,
      pos,
      sortedColKeys,
      cols,
      colX,
      colWidths
    };
  }

  function colLabel(c) {
    if (c === 0) return "ROOT";
    if (c < 0) return c === -1 ? "CALLERS / INCOMING" : "INCOMING (" + Math.abs(c) + ")";
    return c === 1 ? "CALLEES / SIGNALS / COMPS" : "OUTGOING (" + c + ")";
  }

  function renderGraph(shouldFit) {
    headersLayer.innerHTML = "";
    edgesLayer.innerHTML = "";
    nodesLayer.innerHTML = "";

    if (!currentGraph || !Array.isArray(currentGraph.nodes) || currentGraph.nodes.length === 0) {
      rootText.textContent = "No graph";
      rootLabel.title = "";
      truncBadge.classList.remove("show");
      statsText.textContent = "0 nodes · 0 edges";
      overlayState.textContent = "No callers, callees, signals, or components found.";
      overlayState.classList.add("show");
      return;
    }

    overlayState.classList.remove("show");
    rootText.textContent = currentGraph.root_label || currentGraph.root;
    rootLabel.title = currentGraph.root;
    truncBadge.classList.toggle("show", Boolean(currentGraph.truncated));

    const layout = computeLayeredLayout(currentGraph);
    statsText.textContent = layout.nodes.length + " nodes · " + layout.edges.length + " edges";

    let minX = Infinity, maxX = -Infinity, minY = Infinity, maxY = -Infinity;
    for (const box of layout.pos.values()) {
      if (box.x < minX) minX = box.x;
      if (box.x + box.w > maxX) maxX = box.x + box.w;
      if (box.y < minY) minY = box.y;
      if (box.y + box.h > maxY) maxY = box.y + box.h;
    }
    if (!Number.isFinite(minX)) {
      minX = 0; maxX = 240; minY = 0; maxY = 120;
    }

    // Column headers above topmost node in each column
    for (const c of layout.sortedColKeys) {
      const list = layout.cols.get(c) || [];
      if (list.length === 0) continue;
      let colTop = Infinity;
      for (const n of list) {
        const b = layout.pos.get(n.id);
        if (b && b.y < colTop) colTop = b.y;
      }
      const headerY = colTop - 16;
      if (headerY - 14 < minY) minY = headerY - 14;
      const cx = (layout.colX.get(c) || 0) + (layout.colWidths.get(c) || 200) / 2;
      const lbl = svgEl("text", {
        x: cx,
        y: headerY,
        "text-anchor": "middle",
        class: "col-header"
      });
      lbl.textContent = colLabel(c);
      headersLayer.appendChild(lbl);
    }

    layoutBounds = { minX, maxX, minY, maxY };

    // Render edges
    const edgeEls = [];
    const showEdgeLabels = layout.edges.length <= 28;
    for (const e of layout.edges) {
      const a = layout.pos.get(e.from);
      const b = layout.pos.get(e.to);
      if (!a || !b) continue;

      const st = EDGE_STYLE[e.kind] || EDGE_STYLE.call;
      let d;
      let midX;
      let midY;

      if (e.from === e.to) {
        // Self-loop above the node
        const x1 = a.x + a.w * 0.35;
        const x2 = a.x + a.w * 0.65;
        const y0 = a.y;
        d = "M " + x1 + " " + y0 + " C " + (x1 - 14) + " " + (y0 - 34) + ", " + (x2 + 14) + " " + (y0 - 34) + ", " + x2 + " " + y0;
        midX = a.x + a.w / 2;
        midY = y0 - 26;
      } else if (a.col === b.col) {
        // Same-column arc on the right side
        const x1 = a.x + a.w;
        const y1 = a.y + a.h / 2;
        const x2 = b.x + b.w;
        const y2 = b.y + b.h / 2;
        const bulge = Math.max(42, Math.abs(y2 - y1) * 0.32);
        d = "M " + x1 + " " + y1 + " C " + (x1 + bulge) + " " + y1 + ", " + (x2 + bulge) + " " + y2 + ", " + x2 + " " + y2;
        midX = Math.max(x1, x2) + bulge * 0.72;
        midY = (y1 + y2) / 2;
      } else {
        const leftToRight = a.x < b.x;
        const x1 = leftToRight ? a.x + a.w : a.x;
        const y1 = a.y + a.h / 2;
        const x2 = leftToRight ? b.x : b.x + b.w;
        const y2 = b.y + b.h / 2;
        const dx = Math.max(36, Math.abs(x2 - x1) * 0.48);
        const cx1 = leftToRight ? x1 + dx : x1 - dx;
        const cx2 = leftToRight ? x2 - dx : x2 + dx;
        d = "M " + x1 + " " + y1 + " C " + cx1 + " " + y1 + ", " + cx2 + " " + y2 + ", " + x2 + " " + y2;
        midX = (x1 + x2) / 2;
        midY = (y1 + y2) / 2;
      }

      const pathAttrs = {
        d,
        class: "edge-path",
        stroke: st.color,
        "marker-end": "url(#arrow-" + (EDGE_STYLE[e.kind] ? e.kind : "call") + ")"
      };
      if (st.dash) {
        pathAttrs["stroke-dasharray"] = st.dash;
      }
      const p = svgEl("path", pathAttrs);
      edgesLayer.appendChild(p);

      let labelGroup = null;
      if (e.label && showEdgeLabels) {
        const txt = truncateStr(e.label, 22);
        const lw = txt.length * 5.8 + 10;
        labelGroup = svgEl("g", {});
        labelGroup.appendChild(svgEl("rect", {
          x: midX - lw / 2,
          y: midY - 8,
          width: lw,
          height: 15,
          class: "edge-label-bg"
        }));
        const t = svgEl("text", {
          x: midX,
          y: midY + 3,
          "text-anchor": "middle",
          class: "edge-label-text"
        });
        t.textContent = txt;
        labelGroup.appendChild(t);
        edgesLayer.appendChild(labelGroup);
      }

      edgeEls.push({ edge: e, path: p, labelGroup });
    }

    // Render nodes
    const qLower = searchQuery.trim().toLowerCase();
    const nodeEls = new Map();

    for (const n of layout.nodes) {
      const box = layout.pos.get(n.id);
      if (!box) continue;
      const ks = NODE_KIND_STYLE[n.kind] || NODE_KIND_STYLE.proc;
      const isRoot = n.id === currentGraph.root || n.direction === "root";
      const hasLoc = Boolean(n.file);
      const isMatch = Boolean(
        qLower &&
        (String(n.label || "").toLowerCase().includes(qLower) ||
          String(n.type_path || "").toLowerCase().includes(qLower) ||
          String(n.file || "").toLowerCase().includes(qLower))
      );

      const classes = ["node-g"];
      if (isRoot) classes.push("is-root");
      if (!hasLoc) classes.push("no-loc");
      if (isMatch) classes.push("is-match");

      const g = svgEl("g", {
        class: classes.join(" "),
        transform: "translate(" + box.x + "," + box.y + ")"
      });

      // Main card
      g.appendChild(svgEl("rect", { x: 0, y: 0, width: box.w, height: box.h, class: "node-rect" }));

      // Left kind accent bar
      g.appendChild(svgEl("rect", {
        x: 0, y: 0, width: 4, height: box.h, rx: 2, ry: 2,
        fill: ks.color
      }));

      // Kind mini-badge
      const badgeW = ks.tag.length * 6.2 + 8;
      g.appendChild(svgEl("rect", {
        x: box.w - badgeW - 7, y: 7, width: badgeW, height: 15, rx: 3, ry: 3,
        fill: ks.color, opacity: "0.88"
      }));
      const badgeText = svgEl("text", {
        x: box.w - badgeW / 2 - 7, y: 17.5, "text-anchor": "middle",
        class: "node-badge-text"
      });
      badgeText.textContent = ks.tag;
      g.appendChild(badgeText);

      // Node title
      const maxTitleChars = Math.max(10, Math.floor((box.w - badgeW - 22) / 7));
      const titleEl = svgEl("text", { x: 11, y: 19, class: "node-title" });
      titleEl.textContent = truncateStr(n.label || n.id, maxTitleChars);
      g.appendChild(titleEl);

      // Node subtitle (type_path or file:line)
      const subRaw = n.file ? shortFile(n.file, n.line) : (n.type_path || n.kind);
      const maxSubChars = Math.max(14, Math.floor((box.w - 20) / 6.2));
      const subEl = svgEl("text", { x: 11, y: 37, class: "node-sub" });
      subEl.textContent = truncateStr(subRaw, maxSubChars);
      g.appendChild(subEl);

      // Hover highlight + tooltip
      g.addEventListener("mouseenter", (ev) => {
        highlightNode(n.id, nodeEls, edgeEls);
        showTooltip(n, ev);
      });
      g.addEventListener("mousemove", (ev) => {
        moveTooltip(ev);
      });
      g.addEventListener("mouseleave", () => {
        clearHighlight(nodeEls, edgeEls);
        hideTooltip();
      });
      g.addEventListener("click", (ev) => {
        ev.stopPropagation();
        if (dragState && dragState.moved) return;
        if (n.file) {
          vscode.postMessage({
            type: "jump",
            file: n.file,
            line: n.line || 1,
            column: n.column
          });
        }
      });

      nodesLayer.appendChild(g);
      nodeEls.set(n.id, g);
    }

    if (shouldFit) {
      fitToView();
    } else {
      applyTransform();
    }
  }

  function highlightNode(nodeId, nodeEls, edgeEls) {
    const connected = new Set([nodeId]);
    for (const item of edgeEls) {
      const hit = item.edge.from === nodeId || item.edge.to === nodeId;
      item.path.classList.toggle("hi", hit);
      item.path.classList.toggle("dim", !hit);
      if (hit) {
        connected.add(item.edge.from);
        connected.add(item.edge.to);
      }
    }
    for (const [id, el] of nodeEls.entries()) {
      el.classList.toggle("dim", !connected.has(id));
    }
  }

  function clearHighlight(nodeEls, edgeEls) {
    for (const item of edgeEls) {
      item.path.classList.remove("hi", "dim");
    }
    for (const el of nodeEls.values()) {
      el.classList.remove("dim");
    }
  }

  function showTooltip(node, ev) {
    tooltip.innerHTML = "";
    const tEl = document.createElement("div");
    tEl.className = "tt-title";
    tEl.textContent = node.label || node.id;
    tooltip.appendChild(tEl);

    if (node.type_path) {
      const m1 = document.createElement("div");
      m1.className = "tt-meta";
      m1.textContent = "Type: " + node.type_path + (node.proc_name ? " / " + node.proc_name : "");
      tooltip.appendChild(m1);
    }
    if (node.file) {
      const m2 = document.createElement("div");
      m2.className = "tt-meta";
      m2.textContent = node.file + (node.line ? ":" + node.line : "");
      tooltip.appendChild(m2);

      const hint = document.createElement("div");
      hint.className = "tt-hint";
      hint.textContent = "Click to open in editor";
      tooltip.appendChild(hint);
    }
    tooltip.classList.add("show");
    moveTooltip(ev);
  }

  function moveTooltip(ev) {
    const rect = stage.getBoundingClientRect();
    let x = ev.clientX - rect.left + 14;
    let y = ev.clientY - rect.top + 14;
    const tw = tooltip.offsetWidth || 220;
    const th = tooltip.offsetHeight || 60;
    if (x + tw > rect.width - 8) x = Math.max(8, ev.clientX - rect.left - tw - 12);
    if (y + th > rect.height - 8) y = Math.max(8, ev.clientY - rect.top - th - 12);
    tooltip.style.left = x + "px";
    tooltip.style.top = y + "px";
  }

  function hideTooltip() {
    tooltip.classList.remove("show");
  }

  // Pan & zoom interactions
  svg.addEventListener("wheel", (ev) => {
    ev.preventDefault();
    const rect = svg.getBoundingClientRect();
    const mx = ev.clientX - rect.left;
    const my = ev.clientY - rect.top;
    const factor = ev.deltaY < 0 ? 1.16 : 1 / 1.16;
    const nextScale = Math.max(0.2, Math.min(2.6, cam.scale * factor));
    const ratio = nextScale / cam.scale;
    cam.tx = mx - (mx - cam.tx) * ratio;
    cam.ty = my - (my - cam.ty) * ratio;
    cam.scale = nextScale;
    applyTransform();
  }, { passive: false });

  svg.addEventListener("mousedown", (ev) => {
    if (ev.button !== 0 && ev.button !== 1) return;
    dragState = {
      startX: ev.clientX,
      startY: ev.clientY,
      origTx: cam.tx,
      origTy: cam.ty,
      moved: false
    };
  });

  window.addEventListener("mousemove", (ev) => {
    if (!dragState) return;
    const dx = ev.clientX - dragState.startX;
    const dy = ev.clientY - dragState.startY;
    if (Math.abs(dx) > 4 || Math.abs(dy) > 4) {
      dragState.moved = true;
      svg.classList.add("dragging");
    }
    if (dragState.moved) {
      cam.tx = dragState.origTx + dx;
      cam.ty = dragState.origTy + dy;
      applyTransform();
    }
  });

  window.addEventListener("mouseup", () => {
    if (!dragState) return;
    const wasMoved = dragState.moved;
    svg.classList.remove("dragging");
    // Delay clearing dragState by one tick so node click handler can see dragState.moved
    setTimeout(() => {
      if (dragState && dragState.moved === wasMoved) {
        dragState = null;
      }
    }, 0);
  });

  // Toolbar controls
  for (const btn of depthBtns) {
    btn.onclick = () => {
      const d = Number(btn.dataset.depth) || 1;
      currentDepth = d;
      depthBtns.forEach((b) => b.classList.toggle("active", Number(b.dataset.depth) === d));
      vscode.postMessage({ type: "setDepth", depth: d });
    };
  }

  for (const chip of filterChips) {
    chip.onclick = () => {
      const kind = chip.dataset.edge;
      if (!kind) return;
      if (enabledEdges.has(kind)) {
        enabledEdges.delete(kind);
        chip.classList.remove("active");
      } else {
        enabledEdges.add(kind);
        chip.classList.add("active");
      }
      renderGraph(false);
    };
  }

  filterInput.addEventListener("input", () => {
    searchQuery = filterInput.value;
    renderGraph(false);
  });

  document.getElementById("btnFit").onclick = () => fitToView();
  document.getElementById("btnRefresh").onclick = () => {
    vscode.postMessage({ type: "refresh" });
  };

  window.addEventListener("message", (event) => {
    const msg = event.data;
    if (!msg) return;
    if (msg.type === "loading") {
      if (typeof msg.depth === "number") {
        currentDepth = msg.depth;
        depthBtns.forEach((b) => b.classList.toggle("active", Number(b.dataset.depth) === currentDepth));
      }
      overlayState.textContent = "Loading call & signal graph (depth " + currentDepth + ")...";
      overlayState.classList.add("show");
    } else if (msg.type === "graph") {
      currentGraph = msg.graph || null;
      if (typeof msg.depth === "number") {
        currentDepth = msg.depth;
        depthBtns.forEach((b) => b.classList.toggle("active", Number(b.dataset.depth) === currentDepth));
      }
      renderGraph(true);
    } else if (msg.type === "error") {
      overlayState.textContent = "Error: " + (msg.message || "Failed to load call graph");
      overlayState.classList.add("show");
    }
  });

  vscode.postMessage({ type: "ready" });
})();
</script>
</body>
</html>`;
}
