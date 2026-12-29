import * as vscode from "vscode";
import * as crypto from "crypto";
import * as fs from "fs";
import * as path from "path";
import {
  AtelierBridge,
  DmiInspectFullResponse,
  DmiStateDto,
  workspaceRelativeOrBase
} from "./dmiBridge";
import { getWebviewMessages, t } from "./i18n";

export interface DmiSavePayload {
  width: number;
  height: number;
  states: DmiStateDto[];
  png_base64: string;
}

export class DmiCustomDocument implements vscode.CustomDocument {
  readonly uri: vscode.Uri;
  data: DmiInspectFullResponse;
  latestPayload: DmiSavePayload | null = null;
  private readonly _onDidDispose = new vscode.EventEmitter<void>();
  readonly onDidDispose = this._onDidDispose.event;

  constructor(uri: vscode.Uri, data: DmiInspectFullResponse) {
    this.uri = uri;
    this.data = data;
  }

  dispose(): void {
    this._onDidDispose.fire();
    this._onDidDispose.dispose();
  }
}

export interface DmiEditorHost {
  bridge: AtelierBridge;
  getWorkspaceRoots: () => string[];
  onHotReloadRequested: (filePath: string) => Promise<void>;
}

export class DmiEditorProvider implements vscode.CustomEditorProvider<DmiCustomDocument> {
  static readonly viewType = "dmrun.dmiEditor";

  private readonly _onDidChangeCustomDocument = new vscode.EventEmitter<
    vscode.CustomDocumentEditEvent<DmiCustomDocument>
  >();
  readonly onDidChangeCustomDocument = this._onDidChangeCustomDocument.event;

  private readonly panels = new Map<string, Set<vscode.WebviewPanel>>();
  private readonly pendingSaveResolvers = new Map<
    string,
    { resolve: (p: DmiSavePayload) => void; reject: (err: Error) => void }
  >();
  private readonly host: DmiEditorHost;

  constructor(host: DmiEditorHost) {
    this.host = host;
  }

  async openCustomDocument(
    uri: vscode.Uri,
    openContext: vscode.CustomDocumentOpenContext,
    _token: vscode.CancellationToken
  ): Promise<DmiCustomDocument> {
    const targetPath = openContext.backupId && fs.existsSync(openContext.backupId)
      ? openContext.backupId
      : uri.fsPath;
    const data = await this.host.bridge.inspectDmi(targetPath);
    return new DmiCustomDocument(uri, data);
  }

  async resolveCustomEditor(
    document: DmiCustomDocument,
    webviewPanel: vscode.WebviewPanel,
    _token: vscode.CancellationToken
  ): Promise<void> {
    const key = document.uri.toString();
    let set = this.panels.get(key);
    if (!set) {
      set = new Set();
      this.panels.set(key, set);
    }
    set.add(webviewPanel);

    webviewPanel.webview.options = {
      enableScripts: true
    };
    webviewPanel.webview.html = buildDmiWebviewHtml(webviewPanel.webview);

    const relPath = workspaceRelativeOrBase(document.uri.fsPath, this.host.getWorkspaceRoots());

    const sendInit = () => {
      void webviewPanel.webview.postMessage({
        type: "init",
        filePath: document.uri.fsPath,
        relPath,
        meta: document.data.meta,
        pngBase64: document.data.png_base64,
        sizeBytes: document.data.size_bytes
      });
    };

    const msgSub = webviewPanel.webview.onDidReceiveMessage(async (raw: unknown) => {
      if (!raw || typeof raw !== "object") {
        return;
      }
      const msg = raw as Record<string, unknown>;
      switch (msg.type) {
        case "ready":
          sendInit();
          break;
        case "edited": {
          const editId = typeof msg.editId === "number" ? msg.editId : Date.now();
          const label = typeof msg.label === "string" ? msg.label : "Edit DMI";
          if (msg.payload && typeof msg.payload === "object") {
            document.latestPayload = msg.payload as DmiSavePayload;
          }
          this._onDidChangeCustomDocument.fire({
            document,
            label,
            undo: () => {
              void webviewPanel.webview.postMessage({ type: "undo", editId });
            },
            redo: () => {
              void webviewPanel.webview.postMessage({ type: "redo", editId });
            }
          });
          break;
        }
        case "exportState": {
          const requestId = String(msg.requestId ?? "");
          const pending = this.pendingSaveResolvers.get(requestId);
          if (pending) {
            this.pendingSaveResolvers.delete(requestId);
            if (msg.error) {
              pending.reject(new Error(String(msg.error)));
            } else {
              const payload = msg.payload as DmiSavePayload;
              document.latestPayload = payload;
              pending.resolve(payload);
            }
          }
          break;
        }
        case "copySnippet": {
          const stateName = String(msg.stateName ?? "");
          const snippet = stateName
            ? `icon = '${relPath}'\nicon_state = "${stateName}"`
            : `icon = '${relPath}'`;
          await vscode.env.clipboard.writeText(snippet);
          void vscode.window.showInformationMessage(
            t("dmi.copiedSnippet", { target: stateName || relPath })
          );
          break;
        }
        case "saveAndHotReload": {
          try {
            if (msg.payload && typeof msg.payload === "object") {
              document.latestPayload = msg.payload as DmiSavePayload;
            }
            await this.saveCustomDocument(document, {
              isCancellationRequested: false,
              onCancellationRequested: () => ({ dispose: () => {} })
            });
            await this.host.onHotReloadRequested(document.uri.fsPath);
          } catch (err) {
            void vscode.window.showErrorMessage(
              t("dmi.saveReloadFailed", { error: err instanceof Error ? err.message : String(err) })
            );
          }
          break;
        }
        case "importPngRequest": {
          const picked = await vscode.window.showOpenDialog({
            canSelectMany: false,
            filters: { "PNG / DMI Images": ["png", "dmi"] },
            openLabel: t("dmi.importLabel")
          });
          if (picked && picked[0]) {
            try {
              const rawBytes = fs.readFileSync(picked[0].fsPath);
              void webviewPanel.webview.postMessage({
                type: "importPngData",
                dataUrl: `data:image/png;base64,${rawBytes.toString("base64")}`,
                fileName: path.basename(picked[0].fsPath)
              });
            } catch (err) {
              void vscode.window.showErrorMessage(
                t("dmi.importFailed", { error: err instanceof Error ? err.message : String(err) })
              );
            }
          }
          break;
        }
        case "exportPngRequest": {
          const base64 = String(msg.pngBase64 ?? "");
          const defaultName = String(msg.suggestedName ?? "sprite.png");
          const dest = await vscode.window.showSaveDialog({
            defaultUri: vscode.Uri.file(path.join(path.dirname(document.uri.fsPath), defaultName)),
            filters: { "PNG Image": ["png"] },
            saveLabel: t("dmi.exportLabel")
          });
          if (dest) {
            try {
              const stripped = base64.replace(/^data:image\/png;base64,/, "");
              fs.writeFileSync(dest.fsPath, Buffer.from(stripped, "base64"));
              void vscode.window.showInformationMessage(
                t("dmi.exportedPng", { file: path.basename(dest.fsPath) })
              );
            } catch (err) {
              void vscode.window.showErrorMessage(
                t("dmi.exportFailed", { error: err instanceof Error ? err.message : String(err) })
              );
            }
          }
          break;
        }
      }
    });

    webviewPanel.onDidDispose(() => {
      msgSub.dispose();
      const s = this.panels.get(key);
      if (s) {
        s.delete(webviewPanel);
        if (s.size === 0) {
          this.panels.delete(key);
        }
      }
    });
  }

  private async requestPayloadFromPanel(document: DmiCustomDocument): Promise<DmiSavePayload> {
    const set = this.panels.get(document.uri.toString());
    const panel = set ? Array.from(set)[0] : undefined;
    if (!panel) {
      if (document.latestPayload) {
        return document.latestPayload;
      }
      return {
        width: document.data.meta.width,
        height: document.data.meta.height,
        states: document.data.meta.states,
        png_base64: document.data.png_base64
      };
    }

    const requestId = crypto.randomBytes(8).toString("hex");
    return new Promise<DmiSavePayload>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pendingSaveResolvers.delete(requestId);
        if (document.latestPayload) {
          resolve(document.latestPayload);
        } else {
          reject(new Error("Timed out collecting DMI sheet data from editor webview"));
        }
      }, 10_000);

      this.pendingSaveResolvers.set(requestId, {
        resolve: (payload) => {
          clearTimeout(timer);
          resolve(payload);
        },
        reject: (err) => {
          clearTimeout(timer);
          reject(err);
        }
      });

      void panel.webview.postMessage({ type: "requestExport", requestId });
    });
  }

  async saveCustomDocument(
    document: DmiCustomDocument,
    _cancellation: vscode.CancellationToken
  ): Promise<void> {
    const payload = await this.requestPayloadFromPanel(document);
    const res = await this.host.bridge.saveDmi(document.uri.fsPath, payload);
    document.data = await this.host.bridge.inspectDmi(document.uri.fsPath);
    const set = this.panels.get(document.uri.toString());
    if (set) {
      for (const p of set) {
        void p.webview.postMessage({
          type: "saved",
          bytesWritten: res.bytes_written,
          stateCount: res.state_count
        });
      }
    }
  }

  async saveCustomDocumentAs(
    document: DmiCustomDocument,
    destination: vscode.Uri,
    _cancellation: vscode.CancellationToken
  ): Promise<void> {
    const payload = await this.requestPayloadFromPanel(document);
    await this.host.bridge.saveDmi(destination.fsPath, payload);
  }

  async revertCustomDocument(
    document: DmiCustomDocument,
    _cancellation: vscode.CancellationToken
  ): Promise<void> {
    document.data = await this.host.bridge.inspectDmi(document.uri.fsPath);
    document.latestPayload = null;
    const relPath = workspaceRelativeOrBase(document.uri.fsPath, this.host.getWorkspaceRoots());
    const set = this.panels.get(document.uri.toString());
    if (set) {
      for (const p of set) {
        void p.webview.postMessage({
          type: "init",
          filePath: document.uri.fsPath,
          relPath,
          meta: document.data.meta,
          pngBase64: document.data.png_base64,
          sizeBytes: document.data.size_bytes
        });
      }
    }
  }

  async backupCustomDocument(
    document: DmiCustomDocument,
    context: vscode.CustomDocumentBackupContext,
    _cancellation: vscode.CancellationToken
  ): Promise<vscode.CustomDocumentBackup> {
    const payload = await this.requestPayloadFromPanel(document);
    await this.host.bridge.saveDmi(context.destination.fsPath, payload);
    return {
      id: context.destination.fsPath,
      delete: () => {
        try {
          fs.unlinkSync(context.destination.fsPath);
        } catch {
          // ignore
        }
      }
    };
  }
}

function escHtml(s: string): string {
  return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
}

export function buildDmiWebviewHtml(webview: vscode.Webview): string {
  const nonce = crypto.randomBytes(16).toString("hex");
  const i18n = getWebviewMessages("web.dmi.");
  const i18nJson = JSON.stringify(i18n).replace(/</g, "\\u003c");
  const csp = [
    "default-src 'none'",
    `img-src ${webview.cspSource} data: blob:`,
    "style-src 'unsafe-inline'",
    `script-src 'nonce-${nonce}'`
  ].join("; ");

  return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8" />
<meta http-equiv="Content-Security-Policy" content="${csp}" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>DMRun DMI Studio</title>
<style>
  :root {
    --bg: var(--vscode-editor-background, #1e1e1e);
    --panel: var(--vscode-sideBar-background, #252526);
    --border: var(--vscode-panel-border, #3c3c3c);
    --fg: var(--vscode-editor-foreground, #d4d4d4);
    --muted: var(--vscode-descriptionForeground, #9aa0a6);
    --accent: var(--vscode-button-background, #0e639c);
    --accent-fg: var(--vscode-button-foreground, #ffffff);
    --accent-hover: var(--vscode-button-hoverBackground, #1177bb);
    --input-bg: var(--vscode-input-background, #3c3c3c);
    --input-fg: var(--vscode-input-foreground, #cccccc);
    --input-border: var(--vscode-input-border, #4c4c4c);
    --list-active: var(--vscode-list-activeSelectionBackground, #094771);
    --list-hover: var(--vscode-list-hoverBackground, #2a2d2e);
  }
  * { box-sizing: border-box; }
  html, body {
    margin: 0; padding: 0; width: 100%; height: 100%; overflow: hidden;
    background: var(--bg); color: var(--fg);
    font-family: var(--vscode-font-family, system-ui, sans-serif);
    font-size: 12px;
    user-select: none;
  }
  .app {
    display: grid;
    grid-template-columns: 230px 1fr 250px;
    grid-template-rows: 38px 1fr;
    width: 100%; height: 100%;
  }
  .topbar {
    grid-column: 1 / 4;
    display: flex; align-items: center; gap: 8px; padding: 0 10px;
    background: var(--panel); border-bottom: 1px solid var(--border);
    overflow-x: auto;
  }
  .topbar .title { font-weight: 600; font-family: var(--vscode-editor-font-family, monospace); white-space: nowrap; }
  .topbar .meta-badge {
    font-size: 11px; color: var(--muted); padding: 2px 6px;
    border: 1px solid var(--border); border-radius: 3px; white-space: nowrap;
  }
  .spacer { flex: 1; }
  button, select, input[type="text"], input[type="number"] {
    background: var(--input-bg); color: var(--input-fg);
    border: 1px solid var(--input-border); border-radius: 3px;
    padding: 3px 7px; font-size: 12px; font-family: inherit;
  }
  button { cursor: pointer; display: inline-flex; align-items: center; gap: 4px; white-space: nowrap; }
  button:hover { background: var(--list-hover); }
  button.primary { background: var(--accent); color: var(--accent-fg); border-color: transparent; }
  button.primary:hover { background: var(--accent-hover); }
  button.active { background: var(--accent); color: var(--accent-fg); border-color: var(--accent); }
  button:disabled { opacity: 0.45; cursor: default; }

  .sidebar-left {
    background: var(--panel); border-right: 1px solid var(--border);
    display: flex; flex-direction: column; overflow: hidden;
  }
  .pane-header {
    padding: 6px 8px; border-bottom: 1px solid var(--border);
    display: flex; flex-direction: column; gap: 6px;
  }
  .row { display: flex; align-items: center; gap: 4px; flex-wrap: wrap; }
  .state-list { flex: 1; overflow-y: auto; padding: 4px; }
  .state-item {
    display: flex; align-items: center; gap: 8px; padding: 4px 6px;
    border-radius: 4px; cursor: pointer; margin-bottom: 2px;
  }
  .state-item:hover { background: var(--list-hover); }
  .state-item.selected { background: var(--list-active); color: #fff; }
  .state-thumb {
    width: 32px; height: 32px; flex-shrink: 0;
    image-rendering: pixelated; border: 1px solid var(--border);
    background-image: linear-gradient(45deg, #444 25%, transparent 25%),
      linear-gradient(-45deg, #444 25%, transparent 25%),
      linear-gradient(45deg, transparent 75%, #444 75%),
      linear-gradient(-45deg, transparent 75%, #444 75%);
    background-size: 8px 8px; background-position: 0 0, 0 4px, 4px -4px, -4px 0;
    background-color: #2a2a2a;
  }
  .state-info { min-width: 0; flex: 1; }
  .state-name { font-weight: 600; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .state-sub { font-size: 10px; opacity: 0.8; }

  .center {
    display: flex; flex-direction: column; overflow: hidden; background: var(--bg);
  }
  .toolbar {
    padding: 6px 8px; border-bottom: 1px solid var(--border);
    display: flex; align-items: center; gap: 5px; flex-wrap: wrap;
    background: var(--panel);
  }
  .sep { width: 1px; height: 18px; background: var(--border); margin: 0 2px; }
  .canvas-stage {
    flex: 1; overflow: auto; display: flex; align-items: center; justify-content: center;
    position: relative; padding: 20px;
  }
  .board-wrap {
    position: relative; display: inline-block;
    box-shadow: 0 4px 20px rgba(0, 0, 0, 0.45);
    border: 1px solid var(--border);
    background-image: linear-gradient(45deg, #3c3c3c 25%, transparent 25%),
      linear-gradient(-45deg, #3c3c3c 25%, transparent 25%),
      linear-gradient(45deg, transparent 75%, #3c3c3c 75%),
      linear-gradient(-45deg, transparent 75%, #3c3c3c 75%);
    background-size: 16px 16px; background-position: 0 0, 0 8px, 8px -8px, -8px 0;
    background-color: #252526;
  }
  .board-wrap canvas {
    display: block; image-rendering: pixelated; image-rendering: crisp-edges;
  }
  #onionCanvas, #overlayCanvas {
    position: absolute; top: 0; left: 0; pointer-events: none;
  }
  #onionCanvas { opacity: 0.35; }
  .grid-overlay {
    position: absolute; inset: 0; pointer-events: none;
    background-image:
      linear-gradient(to right, rgba(255,255,255,0.14) 1px, transparent 1px),
      linear-gradient(to bottom, rgba(255,255,255,0.14) 1px, transparent 1px);
  }
  .statusbar {
    padding: 4px 10px; border-top: 1px solid var(--border);
    background: var(--panel); display: flex; align-items: center; gap: 12px;
    font-family: var(--vscode-editor-font-family, monospace); font-size: 11px; color: var(--muted);
  }
  .filmstrip {
    height: 92px; border-top: 1px solid var(--border); background: var(--panel);
    display: flex; align-items: center; gap: 6px; padding: 6px 8px; overflow-x: auto;
  }
  .frame-card {
    display: flex; flex-direction: column; align-items: center; gap: 3px;
    padding: 4px; border: 1px solid var(--border); border-radius: 4px; cursor: pointer;
    flex-shrink: 0; background: var(--bg);
  }
  .frame-card.selected { border-color: var(--accent); box-shadow: 0 0 0 1px var(--accent); }
  .frame-card canvas {
    width: 44px; height: 44px; image-rendering: pixelated;
    background-color: #252526;
  }
  .frame-delay { width: 46px; padding: 1px 3px; font-size: 10px; text-align: center; }

  .sidebar-right {
    background: var(--panel); border-left: 1px solid var(--border);
    overflow-y: auto; padding: 8px; display: flex; flex-direction: column; gap: 10px;
  }
  .card {
    border: 1px solid var(--border); border-radius: 4px; padding: 8px;
    background: var(--bg); display: flex; flex-direction: column; gap: 6px;
  }
  .card-title { font-weight: 600; font-size: 11px; text-transform: uppercase; letter-spacing: 0.4px; color: var(--muted); }
  .preview-box {
    display: flex; align-items: center; justify-content: center; padding: 8px;
    border: 1px solid var(--border); border-radius: 4px; min-height: 84px;
    background-image: linear-gradient(45deg, #3c3c3c 25%, transparent 25%),
      linear-gradient(-45deg, #3c3c3c 25%, transparent 25%),
      linear-gradient(45deg, transparent 75%, #3c3c3c 75%),
      linear-gradient(-45deg, transparent 75%, #3c3c3c 75%);
    background-size: 12px 12px; background-position: 0 0, 0 6px, 6px -6px, -6px 0;
    background-color: #252526;
  }
  #previewCanvas { image-rendering: pixelated; }
  .compass { display: grid; grid-template-columns: repeat(3, 1fr); gap: 3px; }
  .compass button { justify-content: center; padding: 3px 0; font-size: 11px; }
  .swatches { display: flex; flex-wrap: wrap; gap: 3px; }
  .swatch {
    width: 18px; height: 18px; border-radius: 3px; border: 1px solid rgba(255,255,255,0.25);
    cursor: pointer;
  }
  .swatch.selected { outline: 2px solid #fff; outline-offset: 1px; }
  label.check { display: inline-flex; align-items: center; gap: 4px; cursor: pointer; }
  .prop-grid { display: grid; grid-template-columns: 64px 1fr; gap: 5px; align-items: center; }
  .prop-grid input[type="text"], .prop-grid input[type="number"], .prop-grid select { width: 100%; }
</style>
</head>
<body>
<div class="app">
  <div class="topbar">
    <span class="title" id="fileTitle">${escHtml(i18n.loading)}</span>
    <span class="meta-badge" id="dimBadge">—</span>
    <span class="meta-badge" id="stateCountBadge">—</span>
    <span class="spacer"></span>
    <button id="btnCopySnippet" title="${escHtml(i18n.copySnippetTip)}">${escHtml(i18n.copySnippet)}</button>
    <button id="btnImportPng" title="${escHtml(i18n.importPngTip)}">${escHtml(i18n.importPng)}</button>
    <button id="btnExportPng" title="${escHtml(i18n.exportPngTip)}">${escHtml(i18n.exportPng)}</button>
    <button id="btnSaveReload" class="primary" title="${escHtml(i18n.saveReloadTip)}">${escHtml(i18n.saveReload)}</button>
  </div>

  <div class="sidebar-left">
    <div class="pane-header">
      <input type="text" id="stateSearch" placeholder="${escHtml(i18n.filterPlaceholder)}" style="width:100%" />
      <div class="row">
        <button id="btnAddState">${escHtml(i18n.addState)}</button>
        <button id="btnDupState">${escHtml(i18n.dupState)}</button>
        <button id="btnDelState">${escHtml(i18n.delState)}</button>
        <button id="btnMoveUp" title="${escHtml(i18n.moveUp)}">↑</button>
        <button id="btnMoveDown" title="${escHtml(i18n.moveDown)}">↓</button>
      </div>
    </div>
    <div class="state-list" id="stateList"></div>
  </div>

  <div class="center">
    <div class="toolbar">
      <button data-tool="pencil" class="active" title="${escHtml(i18n.pencil)} (B)">${escHtml(i18n.pencil)}</button>
      <button data-tool="eraser" title="${escHtml(i18n.eraser)} (E)">${escHtml(i18n.eraser)}</button>
      <button data-tool="fill" title="${escHtml(i18n.fill)} (G)">${escHtml(i18n.fill)}</button>
      <button data-tool="dropper" title="${escHtml(i18n.dropper)} (I)">${escHtml(i18n.dropper)}</button>
      <button data-tool="line" title="${escHtml(i18n.line)} (L)">${escHtml(i18n.line)}</button>
      <button data-tool="rect" title="${escHtml(i18n.rect)} (R)">${escHtml(i18n.rect)}</button>
      <span class="sep"></span>
      <button id="btnUndo" title="${escHtml(i18n.undo)} (Ctrl+Z)">${escHtml(i18n.undo)}</button>
      <button id="btnRedo" title="${escHtml(i18n.redo)} (Ctrl+Y)">${escHtml(i18n.redo)}</button>
      <span class="sep"></span>
      <button id="btnMirrorX">${escHtml(i18n.mirrorX)}</button>
      <button id="btnMirrorY">${escHtml(i18n.mirrorY)}</button>
      <button id="btnGrid" class="active">${escHtml(i18n.grid)}</button>
      <button id="btnOnion">${escHtml(i18n.onion)}</button>
      <span class="sep"></span>
      <button id="btnFlipH">${escHtml(i18n.flipH)}</button>
      <button id="btnFlipV">${escHtml(i18n.flipV)}</button>
      <button id="btnRotCW">${escHtml(i18n.rotCW)}</button>
      <button id="btnClear">${escHtml(i18n.clear)}</button>
      <span class="sep"></span>
      <label style="display:inline-flex;align-items:center;gap:4px">
        ${escHtml(i18n.zoom)} <input type="range" id="zoomRange" min="1" max="28" value="10" style="width:76px" />
        <span id="zoomLabel">10×</span>
      </label>
    </div>

    <div class="canvas-stage" id="canvasStage">
      <div class="board-wrap" id="boardWrap">
        <canvas id="onionCanvas"></canvas>
        <canvas id="mainCanvas"></canvas>
        <canvas id="overlayCanvas"></canvas>
        <div class="grid-overlay" id="gridOverlay"></div>
      </div>
    </div>

    <div class="filmstrip" id="filmstrip"></div>

    <div class="statusbar">
      <span id="cursorReadout">x:— y:—</span>
      <span id="colorReadout">rgba(0,0,0,0)</span>
      <span id="slotReadout">slot:—</span>
      <span class="spacer"></span>
      <span id="saveStatus">${escHtml(i18n.ready)}</span>
    </div>
  </div>

  <div class="sidebar-right">
    <div class="card">
      <div class="row" style="justify-content:space-between">
        <span class="card-title">${escHtml(i18n.animPreview)}</span>
        <button id="btnPlayPause">${escHtml(i18n.pause)}</button>
      </div>
      <div class="preview-box">
        <canvas id="previewCanvas"></canvas>
      </div>
      <div class="row" style="justify-content:space-between;font-size:11px;color:var(--muted)">
        <span id="animInfo">—</span>
        <span id="dirInfo">—</span>
      </div>
    </div>

    <div class="card">
      <div class="row" style="justify-content:space-between">
        <span class="card-title">${escHtml(i18n.direction)}</span>
        <select id="dirsSelect">
          <option value="1">${escHtml(i18n.dir1)}</option>
          <option value="4">${escHtml(i18n.dir4)}</option>
          <option value="8">${escHtml(i18n.dir8)}</option>
        </select>
      </div>
      <div class="compass" id="compass"></div>
    </div>

    <div class="card">
      <span class="card-title">${escHtml(i18n.stateProps)}</span>
      <div class="prop-grid">
        <span>${escHtml(i18n.name)}</span>
        <input type="text" id="propName" />
        <span>${escHtml(i18n.loop)}</span>
        <input type="number" id="propLoop" min="0" max="999" value="0" />
        <span>${escHtml(i18n.hotspot)}</span>
        <div class="row">
          <input type="number" id="propHotX" placeholder="x" style="width:52px" />
          <input type="number" id="propHotY" placeholder="y" style="width:52px" />
        </div>
      </div>
      <div class="row">
        <label class="check"><input type="checkbox" id="propRewind" /> ${escHtml(i18n.rewind)}</label>
        <label class="check"><input type="checkbox" id="propMovement" /> ${escHtml(i18n.movement)}</label>
      </div>
      <div class="row">
        <button id="btnAddFrame">${escHtml(i18n.addFrame)}</button>
        <button id="btnDupFrame">${escHtml(i18n.dupFrame)}</button>
        <button id="btnDelFrame">${escHtml(i18n.delFrame)}</button>
      </div>
    </div>

    <div class="card">
      <span class="card-title">${escHtml(i18n.colorPalette)}</span>
      <div class="row">
        <input type="color" id="colorPicker" value="#f59e0b" style="width:36px;height:26px;padding:1px" />
        <input type="text" id="colorHex" value="#f59e0b" style="width:76px;font-family:monospace" />
        <span style="font-size:11px">A:</span>
        <input type="range" id="alphaRange" min="0" max="255" value="255" style="width:62px" />
        <span id="alphaVal" style="font-size:11px;width:24px">255</span>
      </div>
      <div class="swatches" id="defaultPalette"></div>
      <span class="card-title" style="margin-top:4px">${escHtml(i18n.sheetColors)}</span>
      <div class="swatches" id="sheetPalette"></div>
    </div>
  </div>
</div>

<script nonce="${nonce}">
(function () {
  const I18N = ${i18nJson};
  function fmt(key, vars) {
    let s = I18N[key] || key;
    if (vars) {
      for (const [k, v] of Object.entries(vars)) s = s.replaceAll("{" + k + "}", String(v));
    }
    return s;
  }
  const vscode = acquireVsCodeApi();

  const DIR_META_1 = [{ label: I18N.dirS, byond: 2, idx: 0, cell: 4 }];
  const DIR_META_4 = [
    { label: I18N.dirN, byond: 1, idx: 1, cell: 1 },
    { label: I18N.dirW, byond: 8, idx: 3, cell: 3 },
    { label: I18N.dirS, byond: 2, idx: 0, cell: 4 },
    { label: I18N.dirE, byond: 4, idx: 2, cell: 5 }
  ];
  const DIR_META_8 = [
    { label: I18N.dirNW, byond: 9, idx: 7, cell: 0 },
    { label: I18N.dirN, byond: 1, idx: 1, cell: 1 },
    { label: I18N.dirNE, byond: 5, idx: 6, cell: 2 },
    { label: I18N.dirW, byond: 8, idx: 3, cell: 3 },
    { label: I18N.dirS, byond: 2, idx: 0, cell: 4 },
    { label: I18N.dirE, byond: 4, idx: 2, cell: 5 },
    { label: I18N.dirSW, byond: 10, idx: 5, cell: 6 },
    { label: I18N.dirSE, byond: 6, idx: 4, cell: 8 }
  ];

  const DEFAULT_PALETTE = [
    "#ffffff", "#cbd5e1", "#64748b", "#1e293b", "#000000",
    "#ef4444", "#f97316", "#f59e0b", "#eab308", "#84cc16",
    "#22c55e", "#14b8a6", "#06b6d4", "#3b82f6", "#6366f1",
    "#a855f7", "#ec4899", "#f43f5e", "#78350f", "#fde68a"
  ];

  let meta = null;
  let relPath = "";
  let sheetCanvas = document.createElement("canvas");
  let sheetCtx = sheetCanvas.getContext("2d", { willReadFrequently: true });
  let sheetImage = null; // ImageData of entire sprite sheet

  let selState = 0;
  let selDir = 0;
  let selFrame = 0;
  let tool = "pencil";
  let mirrorX = false;
  let mirrorY = false;
  let showGrid = true;
  let onionSkin = false;
  let zoom = 10;
  let playing = true;
  let animTimer = null;
  let animStep = 0;
  let colorRgba = [245, 158, 11, 255];

  const undoStack = [];
  const redoStack = [];
  let editSeq = 1;

  // DOM refs
  const fileTitle = document.getElementById("fileTitle");
  const dimBadge = document.getElementById("dimBadge");
  const stateCountBadge = document.getElementById("stateCountBadge");
  const stateSearch = document.getElementById("stateSearch");
  const stateList = document.getElementById("stateList");
  const mainCanvas = document.getElementById("mainCanvas");
  const mainCtx = mainCanvas.getContext("2d", { willReadFrequently: true });
  const onionCanvas = document.getElementById("onionCanvas");
  const onionCtx = onionCanvas.getContext("2d", { willReadFrequently: true });
  const overlayCanvas = document.getElementById("overlayCanvas");
  const overlayCtx = overlayCanvas.getContext("2d", { willReadFrequently: true });
  const gridOverlay = document.getElementById("gridOverlay");
  const previewCanvas = document.getElementById("previewCanvas");
  const previewCtx = previewCanvas.getContext("2d", { willReadFrequently: true });
  const filmstrip = document.getElementById("filmstrip");
  const compass = document.getElementById("compass");
  const dirsSelect = document.getElementById("dirsSelect");
  const propName = document.getElementById("propName");
  const propLoop = document.getElementById("propLoop");
  const propHotX = document.getElementById("propHotX");
  const propHotY = document.getElementById("propHotY");
  const propRewind = document.getElementById("propRewind");
  const propMovement = document.getElementById("propMovement");
  const zoomRange = document.getElementById("zoomRange");
  const zoomLabel = document.getElementById("zoomLabel");
  const colorPicker = document.getElementById("colorPicker");
  const colorHex = document.getElementById("colorHex");
  const alphaRange = document.getElementById("alphaRange");
  const alphaVal = document.getElementById("alphaVal");
  const cursorReadout = document.getElementById("cursorReadout");
  const colorReadout = document.getElementById("colorReadout");
  const slotReadout = document.getElementById("slotReadout");
  const saveStatus = document.getElementById("saveStatus");
  const animInfo = document.getElementById("animInfo");
  const dirInfo = document.getElementById("dirInfo");
  const btnPlayPause = document.getElementById("btnPlayPause");

  function activeState() {
    if (!meta || !meta.states.length) return null;
    selState = Math.max(0, Math.min(selState, meta.states.length - 1));
    return meta.states[selState];
  }

  function slotIndex(st, dirIdx, frameIdx) {
    return st.first_slot + frameIdx * st.dirs + dirIdx;
  }

  function slotRect(slot) {
    const cols = Math.max(1, meta.cols);
    return {
      x: (slot % cols) * meta.width,
      y: Math.floor(slot / cols) * meta.height,
      w: meta.width,
      h: meta.height
    };
  }

  function readCell(slot) {
    const r = slotRect(slot);
    const out = new Uint8ClampedArray(r.w * r.h * 4);
    const sw = sheetImage.width;
    const sh = sheetImage.height;
    const src = sheetImage.data;
    for (let y = 0; y < r.h; y++) {
      const sy = r.y + y;
      if (sy >= sh) continue;
      for (let x = 0; x < r.w; x++) {
        const sx = r.x + x;
        if (sx >= sw) continue;
        const si = (sy * sw + sx) * 4;
        const di = (y * r.w + x) * 4;
        out[di] = src[si];
        out[di + 1] = src[si + 1];
        out[di + 2] = src[si + 2];
        out[di + 3] = src[si + 3];
      }
    }
    return new ImageData(out, r.w, r.h);
  }

  function writeCell(slot, cell) {
    const r = slotRect(slot);
    const sw = sheetImage.width;
    const sh = sheetImage.height;
    const dst = sheetImage.data;
    for (let y = 0; y < r.h; y++) {
      const sy = r.y + y;
      if (sy >= sh) continue;
      for (let x = 0; x < r.w; x++) {
        const sx = r.x + x;
        if (sx >= sw) continue;
        const di = (sy * sw + sx) * 4;
        const si = (y * r.w + x) * 4;
        dst[di] = cell.data[si];
        dst[di + 1] = cell.data[si + 1];
        dst[di + 2] = cell.data[si + 2];
        dst[di + 3] = cell.data[si + 3];
      }
    }
  }

  function cloneSnapshot() {
    return {
      meta: JSON.parse(JSON.stringify(meta)),
      pixels: new Uint8ClampedArray(sheetImage.data),
      sw: sheetImage.width,
      sh: sheetImage.height,
      selState, selDir, selFrame
    };
  }

  function restoreSnapshot(snap) {
    meta = JSON.parse(JSON.stringify(snap.meta));
    sheetImage = new ImageData(new Uint8ClampedArray(snap.pixels), snap.sw, snap.sh);
    sheetCanvas.width = snap.sw;
    sheetCanvas.height = snap.sh;
    sheetCtx.putImageData(sheetImage, 0, 0);
    selState = snap.selState;
    selDir = snap.selDir;
    selFrame = snap.selFrame;
    renderAll();
  }

  function exportPayload() {
    sheetCanvas.width = sheetImage.width;
    sheetCanvas.height = sheetImage.height;
    sheetCtx.putImageData(sheetImage, 0, 0);
    const dataUrl = sheetCanvas.toDataURL("image/png");
    return {
      width: meta.width,
      height: meta.height,
      states: meta.states,
      png_base64: dataUrl
    };
  }

  function commitEdit(label, beforeSnap) {
    undoStack.push(beforeSnap);
    if (undoStack.length > 40) undoStack.shift();
    redoStack.length = 0;
    const editId = editSeq++;
    saveStatus.textContent = fmt("unsaved");
    vscode.postMessage({
      type: "edited",
      editId,
      label,
      payload: exportPayload()
    });
    updateUndoButtons();
  }

  function performUndo() {
    if (!undoStack.length) return;
    const prev = undoStack.pop();
    redoStack.push(cloneSnapshot());
    restoreSnapshot(prev);
    updateUndoButtons();
  }

  function performRedo() {
    if (!redoStack.length) return;
    const next = redoStack.pop();
    undoStack.push(cloneSnapshot());
    restoreSnapshot(next);
    updateUndoButtons();
  }

  function updateUndoButtons() {
    document.getElementById("btnUndo").disabled = undoStack.length === 0;
    document.getElementById("btnRedo").disabled = redoStack.length === 0;
  }

  function repackSheet(newStates, slotCellMap) {
    let cursor = 0;
    for (const st of newStates) {
      st.first_slot = cursor;
      cursor += st.dirs * st.frames;
    }
    const totalSlots = Math.max(1, cursor);
    const cols = Math.max(1, Math.ceil(Math.sqrt(totalSlots)));
    const rows = Math.max(1, Math.ceil(totalSlots / cols));
    const sw = cols * meta.width;
    const sh = rows * meta.height;
    meta.cols = cols;
    meta.rows = rows;
    meta.sheet_width = sw;
    meta.sheet_height = sh;
    meta.states = newStates;
    sheetImage = new ImageData(new Uint8ClampedArray(sw * sh * 4), sw, sh);
    sheetCanvas.width = sw;
    sheetCanvas.height = sh;
    for (const [slot, cell] of slotCellMap.entries()) {
      if (cell) writeCell(slot, cell);
    }
    sheetCtx.putImageData(sheetImage, 0, 0);
  }

  function captureAllStateCells() {
    const map = new Map();
    for (let si = 0; si < meta.states.length; si++) {
      const st = meta.states[si];
      const cells = [];
      for (let f = 0; f < st.frames; f++) {
        for (let d = 0; d < st.dirs; d++) {
          cells.push({ f, d, cell: readCell(slotIndex(st, d, f)) });
        }
      }
      map.set(si, cells);
    }
    return map;
  }

  function applyRepackFromStateCells(newStates, cellsByNewIdx) {
    const slotMap = new Map();
    let cursor = 0;
    for (let i = 0; i < newStates.length; i++) {
      const st = newStates[i];
      st.first_slot = cursor;
      const entries = cellsByNewIdx.get(i) || [];
      for (const e of entries) {
        if (e.f < st.frames && e.d < st.dirs) {
          slotMap.set(cursor + e.f * st.dirs + e.d, e.cell);
        }
      }
      cursor += st.dirs * st.frames;
    }
    repackSheet(newStates, slotMap);
  }

  function rgbaToHex(r, g, b) {
    return "#" + [r, g, b].map(v => v.toString(16).padStart(2, "0")).join("");
  }

  function setColor(r, g, b, a = 255) {
    colorRgba = [r, g, b, a];
    const h = rgbaToHex(r, g, b);
    colorPicker.value = h;
    colorHex.value = h;
    alphaRange.value = String(a);
    alphaVal.textContent = String(a);
  }

  function renderPalette() {
    const defEl = document.getElementById("defaultPalette");
    defEl.innerHTML = "";
    for (const hex of DEFAULT_PALETTE) {
      const sw = document.createElement("div");
      sw.className = "swatch";
      sw.style.background = hex;
      sw.title = hex;
      sw.onclick = () => {
        setColor(parseInt(hex.slice(1,3),16), parseInt(hex.slice(3,5),16), parseInt(hex.slice(5,7),16), Number(alphaRange.value));
      };
      defEl.appendChild(sw);
    }

    const sheetEl = document.getElementById("sheetPalette");
    sheetEl.innerHTML = "";
    if (!sheetImage) return;
    const counts = new Map();
    const d = sheetImage.data;
    const step = d.length > 262144 ? 16 : 4;
    for (let i = 0; i < d.length; i += step) {
      if (d[i + 3] < 16) continue;
      const key = (d[i] << 16) | (d[i + 1] << 8) | d[i + 2];
      counts.set(key, (counts.get(key) || 0) + 1);
    }
    const sorted = Array.from(counts.entries()).sort((a, b) => b[1] - a[1]).slice(0, 24);
    for (const [key] of sorted) {
      const r = (key >> 16) & 255, g = (key >> 8) & 255, b = key & 255;
      const hex = rgbaToHex(r, g, b);
      const sw = document.createElement("div");
      sw.className = "swatch";
      sw.style.background = hex;
      sw.title = hex;
      sw.onclick = () => setColor(r, g, b, 255);
      sheetEl.appendChild(sw);
    }
  }

  function renderStateList() {
    stateList.innerHTML = "";
    if (!meta) return;
    const q = stateSearch.value.trim().toLowerCase();
    dimBadge.textContent = fmt("sheetDims", { w: meta.width, h: meta.height, sw: meta.sheet_width, sh: meta.sheet_height });
    stateCountBadge.textContent = fmt("stateCount", { count: meta.states.length });

    meta.states.forEach((st, idx) => {
      if (q && !st.name.toLowerCase().includes(q)) return;
      const row = document.createElement("div");
      row.className = "state-item" + (idx === selState ? " selected" : "");
      const thumb = document.createElement("canvas");
      thumb.className = "state-thumb";
      thumb.width = meta.width;
      thumb.height = meta.height;
      const tctx = thumb.getContext("2d");
      tctx.putImageData(readCell(st.first_slot), 0, 0);

      const info = document.createElement("div");
      info.className = "state-info";
      const nm = document.createElement("div");
      nm.className = "state-name";
      nm.textContent = st.name || fmt("defaultEmptyState");
      const sub = document.createElement("div");
      sub.className = "state-sub";
      const flags = [];
      flags.push(st.dirs + "D");
      flags.push(st.frames + "F");
      if (st.rewind) flags.push("rewind");
      if (st.movement) flags.push("move");
      sub.textContent = flags.join(" · ");
      info.appendChild(nm);
      info.appendChild(sub);

      row.appendChild(thumb);
      row.appendChild(info);
      row.onclick = () => {
        selState = idx;
        selDir = 0;
        selFrame = 0;
        renderAll();
      };
      stateList.appendChild(row);
    });
  }

  function renderCanvas() {
    const st = activeState();
    if (!st) return;
    selDir = Math.max(0, Math.min(selDir, st.dirs - 1));
    selFrame = Math.max(0, Math.min(selFrame, st.frames - 1));

    const w = meta.width, h = meta.height;
    mainCanvas.width = w; mainCanvas.height = h;
    onionCanvas.width = w; onionCanvas.height = h;
    overlayCanvas.width = w; overlayCanvas.height = h;

    const cssW = w * zoom, cssH = h * zoom;
    for (const c of [mainCanvas, onionCanvas, overlayCanvas]) {
      c.style.width = cssW + "px";
      c.style.height = cssH + "px";
    }
    gridOverlay.style.display = (showGrid && zoom >= 4) ? "block" : "none";
    gridOverlay.style.backgroundSize = zoom + "px " + zoom + "px";

    const slot = slotIndex(st, selDir, selFrame);
    mainCtx.putImageData(readCell(slot), 0, 0);
    onionCtx.clearRect(0, 0, w, h);
    if (onionSkin && selFrame > 0) {
      onionCtx.putImageData(readCell(slotIndex(st, selDir, selFrame - 1)), 0, 0);
    }
    overlayCtx.clearRect(0, 0, w, h);
    slotReadout.textContent = "slot:" + slot + " (state:" + (st.name || '""') + " d:" + selDir + " f:" + (selFrame + 1) + "/" + st.frames + ")";
  }

  function renderFilmstrip() {
    filmstrip.innerHTML = "";
    const st = activeState();
    if (!st) return;
    for (let f = 0; f < st.frames; f++) {
      const card = document.createElement("div");
      card.className = "frame-card" + (f === selFrame ? " selected" : "");
      const c = document.createElement("canvas");
      c.width = meta.width; c.height = meta.height;
      c.getContext("2d").putImageData(readCell(slotIndex(st, selDir, f)), 0, 0);
      const delayIn = document.createElement("input");
      delayIn.type = "number";
      delayIn.step = "0.5";
      delayIn.min = "0.1";
      delayIn.className = "frame-delay";
      delayIn.title = fmt("delayTip");
      delayIn.value = String((st.delays && st.delays[f] > 0) ? st.delays[f] : 1);
      delayIn.onclick = (e) => e.stopPropagation();
      delayIn.onchange = () => {
        const before = cloneSnapshot();
        const v = Math.max(0.1, Number(delayIn.value) || 1);
        while (st.delays.length < st.frames) st.delays.push(1);
        st.delays[f] = v;
        commitEdit("Change frame delay", before);
        restartAnim();
      };
      card.appendChild(c);
      card.appendChild(delayIn);
      card.onclick = () => {
        selFrame = f;
        renderCanvas();
        renderFilmstrip();
      };
      filmstrip.appendChild(card);
    }
  }

  function renderCompassAndProps() {
    const st = activeState();
    if (!st) return;
    dirsSelect.value = String(st.dirs);
    propName.value = st.name;
    propLoop.value = String(st.loop_count || 0);
    propRewind.checked = Boolean(st.rewind);
    propMovement.checked = Boolean(st.movement);
    propHotX.value = st.hotspot ? String(st.hotspot[0]) : "";
    propHotY.value = st.hotspot ? String(st.hotspot[1]) : "";

    compass.innerHTML = "";
    const list = st.dirs === 8 ? DIR_META_8 : st.dirs === 4 ? DIR_META_4 : DIR_META_1;
    const byCell = new Map(list.map(d => [d.cell, d]));
    for (let cell = 0; cell < 9; cell++) {
      const info = byCell.get(cell);
      if (!info) {
        const empty = document.createElement("div");
        compass.appendChild(empty);
        continue;
      }
      const b = document.createElement("button");
      b.textContent = info.label;
      if (info.idx === selDir) b.className = "active";
      b.onclick = () => {
        selDir = info.idx;
        renderCanvas();
        renderFilmstrip();
        renderCompassAndProps();
        restartAnim();
      };
      compass.appendChild(b);
    }
    const curDirInfo = list.find(d => d.idx === selDir) || list[0];
    dirInfo.textContent = fmt("dirLabel", { label: curDirInfo.label, byond: curDirInfo.byond });
  }

  function restartAnim() {
    if (animTimer) { clearTimeout(animTimer); animTimer = null; }
    const st = activeState();
    if (!st) return;
    previewCanvas.width = meta.width;
    previewCanvas.height = meta.height;
    const pScale = Math.max(1, Math.min(4, Math.floor(72 / Math.max(meta.width, meta.height))));
    previewCanvas.style.width = (meta.width * pScale) + "px";
    previewCanvas.style.height = (meta.height * pScale) + "px";

    const order = Array.from({ length: st.frames }, (_, i) => i);
    if (st.rewind && st.frames > 2) {
      for (let i = st.frames - 2; i >= 1; i--) order.push(i);
    }
    animStep = 0;

    const tick = () => {
      const curSt = activeState();
      if (!curSt) return;
      const frame = order[animStep % order.length];
      previewCtx.putImageData(readCell(slotIndex(curSt, selDir, frame)), 0, 0);
      animInfo.textContent = fmt("frameLabel", { cur: frame + 1, total: curSt.frames });
      if (playing && order.length > 1) {
        const delayDs = (curSt.delays && curSt.delays[frame] > 0) ? curSt.delays[frame] : 1;
        animStep = (animStep + 1) % order.length;
        animTimer = setTimeout(tick, Math.max(30, delayDs * 100));
      }
    };
    tick();
  }

  function renderAll() {
    renderStateList();
    renderCanvas();
    renderFilmstrip();
    renderCompassAndProps();
    renderPalette();
    restartAnim();
    updateUndoButtons();
  }

  // ---- Pixel Painting Helpers ----
  function bresenham(x0, y0, x1, y1) {
    const pts = [];
    let dx = Math.abs(x1 - x0), dy = -Math.abs(y1 - y0);
    let sx = Math.sign(x1 - x0), sy = Math.sign(y1 - y0);
    let err = dx + dy;
    for (;;) {
      pts.push([x0, y0]);
      if (x0 === x1 && y0 === y1) return pts;
      const e2 = err * 2;
      if (e2 >= dy) { err += dy; x0 += sx; }
      if (e2 <= dx) { err += dx; y0 += sy; }
    }
  }

  function setPixel(cell, x, y, rgba) {
    if (x < 0 || y < 0 || x >= cell.width || y >= cell.height) return;
    const i = (y * cell.width + x) * 4;
    cell.data[i] = rgba[0];
    cell.data[i + 1] = rgba[1];
    cell.data[i + 2] = rgba[2];
    cell.data[i + 3] = rgba[3];
  }

  function plotMirrored(cell, x, y, rgba) {
    setPixel(cell, x, y, rgba);
    if (mirrorX) setPixel(cell, cell.width - 1 - x, y, rgba);
    if (mirrorY) setPixel(cell, x, cell.height - 1 - y, rgba);
    if (mirrorX && mirrorY) setPixel(cell, cell.width - 1 - x, cell.height - 1 - y, rgba);
  }

  function floodFill(cell, sx, sy, rgba) {
    const w = cell.width, h = cell.height, d = cell.data;
    if (sx < 0 || sy < 0 || sx >= w || sy >= h) return false;
    const si = (sy * w + sx) * 4;
    const target = [d[si], d[si + 1], d[si + 2], d[si + 3]];
    if (target[0] === rgba[0] && target[1] === rgba[1] && target[2] === rgba[2] && target[3] === rgba[3]) return false;
    const stack = [sy * w + sx];
    d[si] = rgba[0]; d[si + 1] = rgba[1]; d[si + 2] = rgba[2]; d[si + 3] = rgba[3];
    const visit = (idx) => {
      const p = idx * 4;
      if (d[p] === target[0] && d[p + 1] === target[1] && d[p + 2] === target[2] && d[p + 3] === target[3]) {
        d[p] = rgba[0]; d[p + 1] = rgba[1]; d[p + 2] = rgba[2]; d[p + 3] = rgba[3];
        stack.push(idx);
      }
    };
    while (stack.length) {
      const idx = stack.pop();
      const x = idx % w, y = Math.floor(idx / w);
      if (x > 0) visit(idx - 1);
      if (x < w - 1) visit(idx + 1);
      if (y > 0) visit(idx - w);
      if (y < h - 1) visit(idx + w);
    }
    return true;
  }

  function eventToPixel(e) {
    const rect = mainCanvas.getBoundingClientRect();
    const x = Math.floor(((e.clientX - rect.left) / rect.width) * meta.width);
    const y = Math.floor(((e.clientY - rect.top) / rect.height) * meta.height);
    return {
      x: Math.max(0, Math.min(meta.width - 1, x)),
      y: Math.max(0, Math.min(meta.height - 1, y))
    };
  }

  let drawing = null; // { before, startX, startY, lastX, lastY, cell }

  mainCanvas.addEventListener("contextmenu", (e) => e.preventDefault());

  mainCanvas.addEventListener("pointerdown", (e) => {
    const st = activeState();
    if (!st) return;
    const { x, y } = eventToPixel(e);
    const slot = slotIndex(st, selDir, selFrame);
    const cell = readCell(slot);

    // Right click or dropper picks color
    if (e.button === 2 || tool === "dropper") {
      const i = (y * cell.width + x) * 4;
      setColor(cell.data[i], cell.data[i + 1], cell.data[i + 2], cell.data[i + 3]);
      return;
    }

    const before = cloneSnapshot();
    if (tool === "fill") {
      if (floodFill(cell, x, y, colorRgba)) {
        writeCell(slot, cell);
        commitEdit("Flood fill", before);
        renderAll();
      }
      return;
    }

    mainCanvas.setPointerCapture(e.pointerId);
    drawing = { before, startX: x, startY: y, lastX: x, lastY: y, cell, slot };
    if (tool === "pencil" || tool === "eraser") {
      const rgba = tool === "eraser" ? [0, 0, 0, 0] : colorRgba;
      plotMirrored(cell, x, y, rgba);
      mainCtx.putImageData(cell, 0, 0);
    }
  });

  mainCanvas.addEventListener("pointermove", (e) => {
    const st = activeState();
    if (!st) return;
    const { x, y } = eventToPixel(e);
    const curCell = drawing ? drawing.cell : readCell(slotIndex(st, selDir, selFrame));
    const idx = (y * curCell.width + x) * 4;
    cursorReadout.textContent = "x:" + x + " y:" + y;
    colorReadout.textContent = "rgba(" + curCell.data[idx] + "," + curCell.data[idx + 1] + "," + curCell.data[idx + 2] + "," + curCell.data[idx + 3] + ")";

    if (!drawing) {
      overlayCtx.clearRect(0, 0, meta.width, meta.height);
      overlayCtx.fillStyle = "rgba(255,255,255,0.28)";
      overlayCtx.fillRect(x, y, 1, 1);
      return;
    }

    if (tool === "pencil" || tool === "eraser") {
      const rgba = tool === "eraser" ? [0, 0, 0, 0] : colorRgba;
      for (const [px, py] of bresenham(drawing.lastX, drawing.lastY, x, y)) {
        plotMirrored(drawing.cell, px, py, rgba);
      }
      drawing.lastX = x;
      drawing.lastY = y;
      mainCtx.putImageData(drawing.cell, 0, 0);
    } else if (tool === "line" || tool === "rect") {
      overlayCtx.clearRect(0, 0, meta.width, meta.height);
      const preview = new ImageData(new Uint8ClampedArray(meta.width * meta.height * 4), meta.width, meta.height);
      if (tool === "line") {
        for (const [px, py] of bresenham(drawing.startX, drawing.startY, x, y)) {
          plotMirrored(preview, px, py, colorRgba);
        }
      } else {
        const minX = Math.min(drawing.startX, x), maxX = Math.max(drawing.startX, x);
        const minY = Math.min(drawing.startY, y), maxY = Math.max(drawing.startY, y);
        for (let px = minX; px <= maxX; px++) {
          plotMirrored(preview, px, minY, colorRgba);
          plotMirrored(preview, px, maxY, colorRgba);
        }
        for (let py = minY; py <= maxY; py++) {
          plotMirrored(preview, minX, py, colorRgba);
          plotMirrored(preview, maxX, py, colorRgba);
        }
      }
      overlayCtx.putImageData(preview, 0, 0);
    }
  });

  mainCanvas.addEventListener("pointerup", (e) => {
    if (!drawing) return;
    const { x, y } = eventToPixel(e);
    if (tool === "line") {
      for (const [px, py] of bresenham(drawing.startX, drawing.startY, x, y)) {
        plotMirrored(drawing.cell, px, py, colorRgba);
      }
    } else if (tool === "rect") {
      const minX = Math.min(drawing.startX, x), maxX = Math.max(drawing.startX, x);
      const minY = Math.min(drawing.startY, y), maxY = Math.max(drawing.startY, y);
      for (let px = minX; px <= maxX; px++) {
        plotMirrored(drawing.cell, px, minY, colorRgba);
        plotMirrored(drawing.cell, px, maxY, colorRgba);
      }
      for (let py = minY; py <= maxY; py++) {
        plotMirrored(drawing.cell, minX, py, colorRgba);
        plotMirrored(drawing.cell, maxX, py, colorRgba);
      }
    }
    writeCell(drawing.slot, drawing.cell);
    commitEdit("Draw " + tool, drawing.before);
    drawing = null;
    overlayCtx.clearRect(0, 0, meta.width, meta.height);
    renderStateList();
    renderCanvas();
    renderFilmstrip();
    renderPalette();
    restartAnim();
  });

  // Wheel zoom on canvas stage
  document.getElementById("canvasStage").addEventListener("wheel", (e) => {
    if (e.ctrlKey || Math.abs(e.deltaY) > 0) {
      e.preventDefault();
      zoom = Math.max(1, Math.min(28, zoom + (e.deltaY < 0 ? 1 : -1)));
      zoomRange.value = String(zoom);
      zoomLabel.textContent = zoom + "×";
      renderCanvas();
    }
  }, { passive: false });

  // Toolbar bindings
  function selectTool(t) {
    tool = t;
    document.querySelectorAll("[data-tool]").forEach((btn) => {
      btn.classList.toggle("active", btn.getAttribute("data-tool") === t);
    });
  }
  document.querySelectorAll("[data-tool]").forEach((btn) => {
    btn.addEventListener("click", () => selectTool(btn.getAttribute("data-tool")));
  });

  document.getElementById("btnUndo").onclick = performUndo;
  document.getElementById("btnRedo").onclick = performRedo;
  document.getElementById("btnMirrorX").onclick = (e) => {
    mirrorX = !mirrorX; e.currentTarget.classList.toggle("active", mirrorX);
  };
  document.getElementById("btnMirrorY").onclick = (e) => {
    mirrorY = !mirrorY; e.currentTarget.classList.toggle("active", mirrorY);
  };
  document.getElementById("btnGrid").onclick = (e) => {
    showGrid = !showGrid; e.currentTarget.classList.toggle("active", showGrid); renderCanvas();
  };
  document.getElementById("btnOnion").onclick = (e) => {
    onionSkin = !onionSkin; e.currentTarget.classList.toggle("active", onionSkin); renderCanvas();
  };

  function transformCurrentCell(label, fn) {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    const slot = slotIndex(st, selDir, selFrame);
    const cell = readCell(slot);
    const out = fn(cell);
    writeCell(slot, out);
    commitEdit(label, before);
    renderAll();
  }

  document.getElementById("btnFlipH").onclick = () => transformCurrentCell("Flip H", (c) => {
    const out = new ImageData(c.width, c.height);
    for (let y = 0; y < c.height; y++)
      for (let x = 0; x < c.width; x++) {
        const s = (y * c.width + (c.width - 1 - x)) * 4, d = (y * c.width + x) * 4;
        out.data.set(c.data.subarray(s, s + 4), d);
      }
    return out;
  });
  document.getElementById("btnFlipV").onclick = () => transformCurrentCell("Flip V", (c) => {
    const out = new ImageData(c.width, c.height);
    for (let y = 0; y < c.height; y++)
      for (let x = 0; x < c.width; x++) {
        const s = ((c.height - 1 - y) * c.width + x) * 4, d = (y * c.width + x) * 4;
        out.data.set(c.data.subarray(s, s + 4), d);
      }
    return out;
  });
  document.getElementById("btnRotCW").onclick = () => transformCurrentCell("Rotate 90° CW", (c) => {
    const out = new ImageData(c.width, c.height);
    for (let y = 0; y < c.height; y++)
      for (let x = 0; x < c.width; x++) {
        const nx = c.height - 1 - y, ny = x;
        if (nx >= 0 && nx < c.width && ny >= 0 && ny < c.height) {
          const s = (y * c.width + x) * 4, d = (ny * c.width + nx) * 4;
          out.data.set(c.data.subarray(s, s + 4), d);
        }
      }
    return out;
  });
  document.getElementById("btnClear").onclick = () => transformCurrentCell("Clear frame", (c) => new ImageData(c.width, c.height));

  zoomRange.oninput = () => {
    zoom = Number(zoomRange.value);
    zoomLabel.textContent = zoom + "×";
    renderCanvas();
  };

  colorPicker.oninput = () => {
    const h = colorPicker.value;
    setColor(parseInt(h.slice(1,3),16), parseInt(h.slice(3,5),16), parseInt(h.slice(5,7),16), Number(alphaRange.value));
  };
  colorHex.onchange = () => {
    const m = /^#?([0-9a-fA-F]{6})$/.exec(colorHex.value.trim());
    if (m) {
      const h = "#" + m[1].toLowerCase();
      setColor(parseInt(h.slice(1,3),16), parseInt(h.slice(3,5),16), parseInt(h.slice(5,7),16), Number(alphaRange.value));
    }
  };
  alphaRange.oninput = () => {
    colorRgba[3] = Number(alphaRange.value);
    alphaVal.textContent = alphaRange.value;
  };

  btnPlayPause.onclick = () => {
    playing = !playing;
    btnPlayPause.textContent = playing ? fmt("pause") : fmt("play");
    restartAnim();
  };

  stateSearch.oninput = renderStateList;

  // State CRUD
  document.getElementById("btnAddState").onclick = () => {
    if (!meta) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    const baseName = "state_" + (newStates.length + 1);
    newStates.push({
      name: baseName, dirs: 1, frames: 1, delays: [1],
      rewind: false, loop_count: 0, movement: false, hotspot: null, first_slot: 0
    });
    applyRepackFromStateCells(newStates, cellsMap);
    selState = newStates.length - 1; selDir = 0; selFrame = 0;
    commitEdit("Add icon state", before);
    renderAll();
  };

  document.getElementById("btnDupState").onclick = () => {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    const dup = JSON.parse(JSON.stringify(st));
    dup.name = (st.name || "state") + "_copy";
    const insertIdx = selState + 1;
    newStates.splice(insertIdx, 0, dup);
    const shifted = new Map();
    for (let i = 0; i < newStates.length; i++) {
      if (i < insertIdx) shifted.set(i, cellsMap.get(i));
      else if (i === insertIdx) shifted.set(i, cellsMap.get(selState));
      else shifted.set(i, cellsMap.get(i - 1));
    }
    applyRepackFromStateCells(newStates, shifted);
    selState = insertIdx;
    commitEdit("Duplicate icon state", before);
    renderAll();
  };

  document.getElementById("btnDelState").onclick = () => {
    if (!meta || meta.states.length <= 1) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    newStates.splice(selState, 1);
    const shifted = new Map();
    for (let i = 0; i < newStates.length; i++) {
      shifted.set(i, cellsMap.get(i < selState ? i : i + 1));
    }
    applyRepackFromStateCells(newStates, shifted);
    selState = Math.min(selState, newStates.length - 1);
    selDir = 0; selFrame = 0;
    commitEdit("Delete icon state", before);
    renderAll();
  };

  function moveState(delta) {
    if (!meta) return;
    const target = selState + delta;
    if (target < 0 || target >= meta.states.length) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    const tmp = newStates[selState]; newStates[selState] = newStates[target]; newStates[target] = tmp;
    const swapped = new Map(cellsMap);
    swapped.set(selState, cellsMap.get(target));
    swapped.set(target, cellsMap.get(selState));
    applyRepackFromStateCells(newStates, swapped);
    selState = target;
    commitEdit("Reorder icon state", before);
    renderAll();
  }
  document.getElementById("btnMoveUp").onclick = () => moveState(-1);
  document.getElementById("btnMoveDown").onclick = () => moveState(1);

  dirsSelect.onchange = () => {
    const st = activeState();
    if (!st) return;
    const newDirs = Number(dirsSelect.value);
    if (newDirs === st.dirs) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    newStates[selState].dirs = newDirs;
    applyRepackFromStateCells(newStates, cellsMap);
    selDir = Math.min(selDir, newDirs - 1);
    commitEdit("Change dirs to " + newDirs, before);
    renderAll();
  };

  propName.onchange = () => {
    const st = activeState();
    if (!st || st.name === propName.value) return;
    const before = cloneSnapshot();
    st.name = propName.value;
    commitEdit("Rename state", before);
    renderStateList();
  };
  propLoop.onchange = () => {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    st.loop_count = Math.max(0, Number(propLoop.value) || 0);
    commitEdit("Change loop", before);
  };
  propRewind.onchange = () => {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    st.rewind = propRewind.checked;
    commitEdit("Toggle rewind", before);
    renderStateList();
    restartAnim();
  };
  propMovement.onchange = () => {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    st.movement = propMovement.checked;
    commitEdit("Toggle movement", before);
    renderStateList();
  };
  function updateHotspot() {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    const hx = propHotX.value.trim(), hy = propHotY.value.trim();
    st.hotspot = (hx !== "" && hy !== "") ? [Math.max(1, Number(hx) || 1), Math.max(1, Number(hy) || 1)] : null;
    commitEdit("Update hotspot", before);
  }
  propHotX.onchange = updateHotspot;
  propHotY.onchange = updateHotspot;

  // Frame CRUD
  document.getElementById("btnAddFrame").onclick = () => {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    const targetSt = newStates[selState];
    targetSt.frames += 1;
    while (targetSt.delays.length < targetSt.frames) targetSt.delays.push(1);
    applyRepackFromStateCells(newStates, cellsMap);
    selFrame = targetSt.frames - 1;
    commitEdit("Add frame", before);
    renderAll();
  };

  document.getElementById("btnDupFrame").onclick = () => {
    const st = activeState();
    if (!st) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    const targetSt = newStates[selState];
    const newFrameIdx = targetSt.frames;
    targetSt.frames += 1;
    targetSt.delays.push((targetSt.delays[selFrame] > 0) ? targetSt.delays[selFrame] : 1);
    const entries = (cellsMap.get(selState) || []).slice();
    for (let d = 0; d < targetSt.dirs; d++) {
      const src = readCell(slotIndex(st, d, selFrame));
      entries.push({ f: newFrameIdx, d, cell: new ImageData(new Uint8ClampedArray(src.data), src.width, src.height) });
    }
    cellsMap.set(selState, entries);
    applyRepackFromStateCells(newStates, cellsMap);
    selFrame = newFrameIdx;
    commitEdit("Duplicate frame", before);
    renderAll();
  };

  document.getElementById("btnDelFrame").onclick = () => {
    const st = activeState();
    if (!st || st.frames <= 1) return;
    const before = cloneSnapshot();
    const cellsMap = captureAllStateCells();
    const newStates = JSON.parse(JSON.stringify(meta.states));
    const targetSt = newStates[selState];
    targetSt.frames -= 1;
    targetSt.delays.splice(selFrame, 1);
    const filtered = (cellsMap.get(selState) || [])
      .filter(e => e.f !== selFrame)
      .map(e => ({ f: e.f > selFrame ? e.f - 1 : e.f, d: e.d, cell: e.cell }));
    cellsMap.set(selState, filtered);
    applyRepackFromStateCells(newStates, cellsMap);
    selFrame = Math.min(selFrame, targetSt.frames - 1);
    commitEdit("Delete frame", before);
    renderAll();
  };

  // Topbar actions
  document.getElementById("btnCopySnippet").onclick = () => {
    const st = activeState();
    vscode.postMessage({ type: "copySnippet", stateName: st ? st.name : "" });
  };
  document.getElementById("btnImportPng").onclick = () => {
    vscode.postMessage({ type: "importPngRequest" });
  };
  document.getElementById("btnExportPng").onclick = () => {
    const st = activeState();
    if (!st) return;
    const c = document.createElement("canvas");
    c.width = meta.width; c.height = meta.height;
    c.getContext("2d").putImageData(readCell(slotIndex(st, selDir, selFrame)), 0, 0);
    vscode.postMessage({
      type: "exportPngRequest",
      pngBase64: c.toDataURL("image/png"),
      suggestedName: (st.name || "sprite").replace(/[^A-Za-z0-9_-]/g, "_") + ".png"
    });
  };
  document.getElementById("btnSaveReload").onclick = () => {
    if (!meta) return;
    saveStatus.textContent = fmt("savingReload");
    vscode.postMessage({ type: "saveAndHotReload", payload: exportPayload() });
  };

  // Keyboard shortcuts
  window.addEventListener("keydown", (e) => {
    const tag = (e.target && e.target.tagName) || "";
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "z") {
      e.preventDefault();
      if (e.shiftKey) performRedo(); else performUndo();
      return;
    }
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "y") {
      e.preventDefault();
      performRedo();
      return;
    }
    switch (e.key.toLowerCase()) {
      case "b": selectTool("pencil"); break;
      case "e": selectTool("eraser"); break;
      case "g": selectTool("fill"); break;
      case "i": selectTool("dropper"); break;
      case "l": selectTool("line"); break;
      case "r": selectTool("rect"); break;
      case " ":
        e.preventDefault();
        playing = !playing;
        btnPlayPause.textContent = playing ? fmt("pause") : fmt("play");
        restartAnim();
        break;
    }
  });

  // Messages from extension host
  window.addEventListener("message", async (event) => {
    const msg = event.data;
    if (!msg) return;
    switch (msg.type) {
      case "init": {
        meta = msg.meta;
        relPath = msg.relPath || msg.filePath || "";
        fileTitle.textContent = relPath;
        const img = new Image();
        img.src = "data:image/png;base64," + msg.pngBase64;
        await img.decode();
        sheetCanvas.width = img.naturalWidth;
        sheetCanvas.height = img.naturalHeight;
        sheetCtx.clearRect(0, 0, sheetCanvas.width, sheetCanvas.height);
        sheetCtx.drawImage(img, 0, 0);
        sheetImage = sheetCtx.getImageData(0, 0, sheetCanvas.width, sheetCanvas.height);
        selState = Math.min(selState, Math.max(0, meta.states.length - 1));
        selDir = 0; selFrame = 0;
        zoom = meta.width <= 32 ? 10 : meta.width <= 64 ? 6 : 4;
        zoomRange.value = String(zoom);
        zoomLabel.textContent = zoom + "×";
        undoStack.length = 0;
        redoStack.length = 0;
        saveStatus.textContent = fmt("loaded", { bytes: msg.sizeBytes || 0 });
        renderAll();
        break;
      }
      case "undo":
        performUndo();
        break;
      case "redo":
        performRedo();
        break;
      case "requestExport": {
        try {
          vscode.postMessage({
            type: "exportState",
            requestId: msg.requestId,
            payload: exportPayload()
          });
        } catch (err) {
          vscode.postMessage({
            type: "exportState",
            requestId: msg.requestId,
            error: String(err)
          });
        }
        break;
      }
      case "saved": {
        saveStatus.textContent = fmt("saved", { bytes: msg.bytesWritten, count: msg.stateCount });
        break;
      }
      case "importPngData": {
        const st = activeState();
        if (!st) break;
        const img = new Image();
        img.src = msg.dataUrl;
        await img.decode();
        const before = cloneSnapshot();
        const tmp = document.createElement("canvas");
        tmp.width = meta.width; tmp.height = meta.height;
        const tctx = tmp.getContext("2d");
        tctx.imageSmoothingEnabled = false;
        tctx.drawImage(img, 0, 0, meta.width, meta.height);
        const imported = tctx.getImageData(0, 0, meta.width, meta.height);
        writeCell(slotIndex(st, selDir, selFrame), imported);
        commitEdit("Import PNG", before);
        renderAll();
        break;
      }
    }
  });

  vscode.postMessage({ type: "ready" });
})();
</script>
</body>
</html>`;
}
