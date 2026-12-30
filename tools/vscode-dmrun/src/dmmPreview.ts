import * as vscode from "vscode";
import * as crypto from "crypto";
import * as http from "http";
import * as https from "https";
import * as path from "path";
import type {
  AtelierBridge,
  DmmPrefabDto,
  DmmSceneResponse,
  DmmVarDto,
  SpriteResolveItemRequest
} from "./dmiBridge";
import { getWebviewMessages, t } from "./i18n";

export interface DmmFocusTarget {
  x: number;
  y: number;
  z?: number;
  label?: string;
}

export interface DmmRegionResponse {
  path: string;
  x: number;
  y: number;
  z: number;
  width: number;
  height: number;
  sha256: string;
  keys: Array<string | null>;
  dictionary: Record<string, DmmPrefabDto[]>;
}

export interface DmmTileStackEdit {
  x: number;
  y: number;
  z: number;
  stack: Array<{
    path: string;
    kind?: string;
    vars: DmmVarDto[];
  }>;
}

export interface DmmSaveTilesResponse {
  ok: boolean;
  path: string;
  sha256: string;
  bytes: number;
  edited_tiles: number;
  new_keys: number;
  pruned_keys: number;
}

export interface DmmCustomRpcClient {
  readonly isRunning?: boolean;
  customRequest?<T = unknown>(
    method: string,
    params?: unknown,
    token?: unknown,
    timeoutMs?: number
  ): Promise<T>;
  sendCustomRequest?<T = unknown>(method: string, params?: unknown): Promise<T>;
}

export interface DmmPreviewOptions {
  focusTarget?: DmmFocusTarget;
  readRegion?: (
    filePath: string,
    x: number,
    y: number,
    z: number,
    width?: number,
    height?: number
  ) => Promise<DmmRegionResponse>;
  saveTileEdits?: (
    filePath: string,
    sha256: string,
    edits: DmmTileStackEdit[],
    pruneUnusedKeys?: boolean
  ) => Promise<DmmSaveTilesResponse>;
  onHotReload?: () => Promise<void>;
  lspClient?: DmmCustomRpcClient | null;
}

export interface DmmPreviewHost {
  bridge: AtelierBridge;
  onGotoTypePath: (typePath: string) => Promise<void>;
  onOpenDmiFile?: (assetRoot: string, relIconPath: string) => Promise<void>;
  readRegion?: DmmPreviewOptions["readRegion"];
  saveTileEdits?: DmmPreviewOptions["saveTileEdits"];
  onHotReload?: DmmPreviewOptions["onHotReload"];
  getLspClient?: () => DmmCustomRpcClient | null;
}

interface BridgeWithEditMethods {
  dmmRegion?: (
    filePath: string,
    x: number,
    y: number,
    z: number,
    width?: number,
    height?: number
  ) => Promise<DmmRegionResponse>;
  dmmSave?: (
    filePath: string,
    sha256: string,
    edits: DmmTileStackEdit[],
    pruneUnusedKeys?: boolean
  ) => Promise<DmmSaveTilesResponse>;
}

interface OpenDmmPanelHandle {
  panel: vscode.WebviewPanel;
  focusOn: (target: DmmFocusTarget) => Promise<void>;
  updateOptions: (options?: DmmPreviewOptions) => void;
}

const openDmmPanels = new Map<string, OpenDmmPanelHandle>();
const DMI_BATCH_SIZE = 12;
const GAGS_BATCH_SIZE = 24;

export async function openDmmPreviewPanel(
  fileUriOrPath: vscode.Uri | string,
  host: DmmPreviewHost,
  options?: DmmPreviewOptions
): Promise<void> {
  const fileUri =
    typeof fileUriOrPath === "string" ? vscode.Uri.file(fileUriOrPath) : fileUriOrPath;
  const filePath = fileUri.fsPath;
  const existing = openDmmPanels.get(filePath);
  if (existing) {
    existing.updateOptions(options);
    existing.panel.reveal(vscode.ViewColumn.Beside);
    if (options?.focusTarget) {
      await existing.focusOn(options.focusTarget);
    }
    return;
  }

  const panel = vscode.window.createWebviewPanel(
    "dmrun.dmmPreview",
    t("dmm.panelTitle", { name: path.basename(filePath) }),
    vscode.ViewColumn.Beside,
    { enableScripts: true, retainContextWhenHidden: true }
  );

  const handle = attachDmmWebview(panel, fileUri, host, options, () => {
    openDmmPanels.delete(filePath);
  });
  openDmmPanels.set(filePath, handle);
}

/** Optional VS Code Custom Readonly Editor ("Reopen With -> DMRun DMM Map Viewer"). */
export class DmmReadonlyEditorProvider
  implements vscode.CustomReadonlyEditorProvider<vscode.CustomDocument>
{
  static readonly viewType = "dmrun.dmmViewer";
  private readonly host: DmmPreviewHost;

  constructor(host: DmmPreviewHost) {
    this.host = host;
  }

  async openCustomDocument(
    uri: vscode.Uri,
    _openContext: vscode.CustomDocumentOpenContext,
    _token: vscode.CancellationToken
  ): Promise<vscode.CustomDocument> {
    return {
      uri,
      dispose() {
        // read-only document
      }
    };
  }

  async resolveCustomEditor(
    document: vscode.CustomDocument,
    webviewPanel: vscode.WebviewPanel,
    _token: vscode.CancellationToken
  ): Promise<void> {
    webviewPanel.webview.options = { enableScripts: true };
    attachDmmWebview(webviewPanel, document.uri, this.host);
  }
}

async function callCustomRpc<T>(
  client: DmmCustomRpcClient,
  method: string,
  params: unknown,
  timeoutMs = 20_000
): Promise<T> {
  if (typeof client.customRequest === "function") {
    return client.customRequest<T>(method, params, undefined, timeoutMs);
  }
  if (typeof client.sendCustomRequest === "function") {
    return client.sendCustomRequest<T>(method, params);
  }
  throw new Error(`LSP client does not support custom request '${method}'`);
}

function toWorkspaceRelativePosix(filePath: string, assetRoot: string): string {
  const candidates: string[] = [];
  for (const folder of vscode.workspace?.workspaceFolders ?? []) {
    candidates.push(folder.uri.fsPath);
  }
  if (assetRoot) {
    candidates.push(assetRoot);
  }
  for (const root of candidates) {
    const rel = path.relative(root, filePath).split(path.sep).join("/");
    if (rel && !rel.startsWith("..") && !path.isAbsolute(rel)) {
      return rel;
    }
  }
  return path.basename(filePath);
}

function postStudioAtelierJson<T>(route: string, body: unknown): Promise<T> {
  const cfg = vscode.workspace?.getConfiguration?.("dmrun");
  const baseUrl = (cfg?.get<string>("studioUrl", "http://127.0.0.1:8400") || "http://127.0.0.1:8400").replace(
    /\/+$/,
    ""
  );
  const adminToken = (cfg?.get<string>("adminToken", "") || "").trim();
  const targetUrl = new URL(`${baseUrl}${route}`);
  const payload = JSON.stringify(body);
  const transport = targetUrl.protocol === "https:" ? https : http;

  const headers: Record<string, string | number> = {
    "Content-Type": "application/json",
    "Content-Length": Buffer.from(payload, "utf8").length
  };
  if (adminToken) {
    headers["Authorization"] = `Bearer ${adminToken}`;
  }

  return new Promise<T>((resolve, reject) => {
    const req = transport.request(
      {
        protocol: targetUrl.protocol,
        hostname: targetUrl.hostname,
        port: targetUrl.port || (targetUrl.protocol === "https:" ? 443 : 80),
        path: `${targetUrl.pathname}${targetUrl.search}`,
        method: "POST",
        headers,
        timeout: 15_000
      },
      (res) => {
        const chunks: Buffer[] = [];
        res.on("data", (c: Buffer) => chunks.push(c));
        res.on("end", () => {
          const text = Buffer.concat(chunks).toString("utf8");
          const status = res.statusCode ?? 0;
          if (status < 200 || status >= 300) {
            let errDetail = text.trim();
            try {
              const parsed = JSON.parse(text) as { error?: string; message?: string };
              errDetail = parsed.error || parsed.message || errDetail;
            } catch {
              // keep raw body
            }
            reject(new Error(errDetail || `Atelier HTTP ${status}`));
            return;
          }
          try {
            resolve(JSON.parse(text) as T);
          } catch (err) {
            reject(new Error(`Invalid JSON from Atelier: ${String(err)}`));
          }
        });
      }
    );
    req.on("timeout", () => req.destroy(new Error(`Timed out contacting ${targetUrl.href}`)));
    req.on("error", (err) => reject(err));
    req.write(payload);
    req.end();
  });
}

function attachDmmWebview(
  panel: vscode.WebviewPanel,
  fileUri: vscode.Uri,
  host: DmmPreviewHost,
  initialOptions?: DmmPreviewOptions,
  onDisposeExtra?: () => void
): OpenDmmPanelHandle {
  const filePath = fileUri.fsPath;
  panel.webview.html = buildDmmPreviewHtml(panel.webview, path.basename(filePath));

  let activeOptions: DmmPreviewOptions | undefined = initialOptions;
  let currentZ = initialOptions?.focusTarget?.z ?? 1;
  let currentAssetRoot = path.dirname(filePath);
  let loadGeneration = 0;
  let webviewReady = false;
  let pendingFocus: DmmFocusTarget | null = initialOptions?.focusTarget ?? null;
  let disposed = false;

  const resolveLspClient = (): DmmCustomRpcClient | null => {
    if (activeOptions?.lspClient) {
      return activeOptions.lspClient;
    }
    if (host.getLspClient) {
      return host.getLspClient();
    }
    return null;
  };

  const readRegion = async (
    x: number,
    y: number,
    z: number,
    width = 1,
    height = 1
  ): Promise<DmmRegionResponse> => {
    if (activeOptions?.readRegion) {
      return activeOptions.readRegion(filePath, x, y, z, width, height);
    }
    if (host.readRegion) {
      return host.readRegion(filePath, x, y, z, width, height);
    }
    const bridgeEdit = host.bridge as unknown as BridgeWithEditMethods;
    if (typeof bridgeEdit.dmmRegion === "function") {
      return bridgeEdit.dmmRegion(filePath, x, y, z, width, height);
    }
    const rpcClient = resolveLspClient();
    if (rpcClient && rpcClient.isRunning !== false) {
      try {
        return await callCustomRpc<DmmRegionResponse>(rpcClient, "dmrun/dmm/region", {
          path: filePath,
          x,
          y,
          z,
          width,
          height
        });
      } catch {
        // Fallback to Atelier Studio HTTP below
      }
    }
    const relPath = toWorkspaceRelativePosix(filePath, currentAssetRoot);
    return postStudioAtelierJson<DmmRegionResponse>("/api/v1/atelier/dmm/region", {
      path: relPath,
      x,
      y,
      z,
      width,
      height
    });
  };

  const saveTileEdits = async (
    sha256: string,
    edits: DmmTileStackEdit[],
    pruneUnusedKeys = false
  ): Promise<DmmSaveTilesResponse> => {
    if (activeOptions?.saveTileEdits) {
      return activeOptions.saveTileEdits(filePath, sha256, edits, pruneUnusedKeys);
    }
    if (host.saveTileEdits) {
      return host.saveTileEdits(filePath, sha256, edits, pruneUnusedKeys);
    }
    const bridgeEdit = host.bridge as unknown as BridgeWithEditMethods;
    if (typeof bridgeEdit.dmmSave === "function") {
      return bridgeEdit.dmmSave(filePath, sha256, edits, pruneUnusedKeys);
    }
    const rpcClient = resolveLspClient();
    if (rpcClient && rpcClient.isRunning !== false) {
      try {
        return await callCustomRpc<DmmSaveTilesResponse>(rpcClient, "dmrun/dmm/save", {
          path: filePath,
          sha256,
          edits,
          prune_unused_keys: pruneUnusedKeys
        });
      } catch {
        // Fallback to Atelier Studio HTTP below
      }
    }
    const relPath = toWorkspaceRelativePosix(filePath, currentAssetRoot);
    return postStudioAtelierJson<DmmSaveTilesResponse>("/api/v1/atelier/dmm/save", {
      path: relPath,
      sha256,
      edits,
      prune_unused_keys: pruneUnusedKeys
    });
  };

  const triggerHotReload = async (): Promise<void> => {
    if (activeOptions?.onHotReload) {
      await activeOptions.onHotReload();
      return;
    }
    if (host.onHotReload) {
      await host.onHotReload();
      return;
    }
    await vscode.commands.executeCommand("dmrun.hotReload");
  };

  const streamDmiAndGags = async (scene: DmmSceneResponse, gen: number) => {
    const assetRoot = scene.asset_root || path.dirname(filePath);
    const paths = scene.dmi_paths ?? [];
    let loadedCount = 0;

    // 1. Stream DMI sprite sheets progressively in frequency-sorted batches.
    for (let i = 0; i < paths.length; i += DMI_BATCH_SIZE) {
      if (disposed || gen !== loadGeneration) {
        return;
      }
      const batch = paths.slice(i, i + DMI_BATCH_SIZE);
      try {
        const res = await host.bridge.loadDmiBundles(assetRoot, batch);
        if (disposed || gen !== loadGeneration) {
          return;
        }
        loadedCount += batch.length;
        void panel.webview.postMessage({
          type: "dmiBatch",
          gen,
          bundles: res.bundles,
          loaded: loadedCount,
          total: paths.length
        });
      } catch {
        loadedCount += batch.length;
      }
    }

    // 2. Collect unique GAGS sprite combinations and resolve via dmrun-atelier.
    const gagsMap = new Map<string, SpriteResolveItemRequest>();
    for (const k of scene.keys ?? []) {
      for (const p of k.prefabs ?? []) {
        if (p.gags_config && p.gags_colors) {
          const gKey = `${p.gags_config}|${p.gags_colors}|${p.icon ?? ""}|${p.icon_state ?? ""}|${p.dir}`;
          if (!gagsMap.has(gKey)) {
            gagsMap.set(gKey, {
              icon: p.icon ?? undefined,
              state: p.icon_state ?? undefined,
              dir: p.dir || 2,
              frame: 0,
              gags_config: p.gags_config,
              gags_colors: p.gags_colors
            });
          }
        }
      }
    }

    const gagsEntries = Array.from(gagsMap.entries());
    for (let i = 0; i < gagsEntries.length; i += GAGS_BATCH_SIZE) {
      if (disposed || gen !== loadGeneration) {
        return;
      }
      const slice = gagsEntries.slice(i, i + GAGS_BATCH_SIZE);
      try {
        const res = await host.bridge.resolveSprites(
          assetRoot,
          slice.map(([, req]) => req)
        );
        if (disposed || gen !== loadGeneration) {
          return;
        }
        const resolved: Array<{ key: string; png_base64: string; width: number; height: number }> = [];
        res.items.forEach((item, idx) => {
          if (item.ok && item.png_base64) {
            resolved.push({
              key: slice[idx][0],
              png_base64: item.png_base64,
              width: item.width ?? 32,
              height: item.height ?? 32
            });
          }
        });
        if (resolved.length > 0) {
          void panel.webview.postMessage({ type: "gagsBatch", gen, items: resolved });
        }
      } catch {
        // Ignore GAGS fallback errors; base sprite still renders
      }
    }
  };

  const loadScene = async (
    z: number,
    opts?: { preserveCamera?: boolean; selectTile?: { x: number; y: number; z: number } }
  ) => {
    const gen = ++loadGeneration;
    const focusNow = pendingFocus && (pendingFocus.z ?? z) === z ? pendingFocus : null;
    if (focusNow) {
      pendingFocus = null;
    }

    try {
      const scene = await host.bridge.dmmScene(filePath, z);
      if (disposed || gen !== loadGeneration) {
        return;
      }
      currentZ = scene.z_level;
      currentAssetRoot = scene.asset_root || path.dirname(filePath);
      void panel.webview.postMessage({
        type: "scene",
        gen,
        scene,
        preserveCamera: opts?.preserveCamera === true,
        selectTile: opts?.selectTile ?? null,
        focusTarget: focusNow
      });
      void streamDmiAndGags(scene, gen);
    } catch (err) {
      // Fallback to basic minimap summary if scene resolution fails
      try {
        const summary = await host.bridge.dmmSummary(filePath, z);
        if (disposed || gen !== loadGeneration) {
          return;
        }
        currentZ = summary.z_level;
        void panel.webview.postMessage({
          type: "scene",
          gen,
          preserveCamera: opts?.preserveCamera === true,
          selectTile: opts?.selectTile ?? null,
          focusTarget: focusNow,
          scene: {
            ...summary,
            tile_size: 32,
            asset_root: path.dirname(filePath),
            resolved_types: 0,
            total_types: 0,
            keys: [],
            grid: [],
            dmi_paths: []
          }
        });
      } catch {
        void panel.webview.postMessage({
          type: "error",
          message: err instanceof Error ? err.message : String(err)
        });
      }
    }
  };

  const focusOn = async (target: DmmFocusTarget): Promise<void> => {
    const targetZ = target.z ?? currentZ ?? 1;
    pendingFocus = { ...target, z: targetZ };
    if (!webviewReady) {
      currentZ = targetZ;
      return;
    }
    if (targetZ !== currentZ) {
      await loadScene(targetZ);
    } else {
      pendingFocus = null;
      void panel.webview.postMessage({
        type: "focusTile",
        target: { ...target, z: targetZ }
      });
    }
  };

  const sub = panel.webview.onDidReceiveMessage(async (raw: unknown) => {
    if (!raw || typeof raw !== "object") {
      return;
    }
    const msg = raw as Record<string, unknown>;
    switch (msg.type) {
      case "ready":
        webviewReady = true;
        await loadScene(pendingFocus?.z ?? currentZ);
        break;
      case "selectZ":
        await loadScene(Number(msg.z) || 1);
        break;
      case "inspectTile": {
        const x = Number(msg.x) || 1;
        const y = Number(msg.y) || 1;
        const z = Number(msg.z) || currentZ;
        try {
          const tile = await host.bridge.dmmTile(filePath, x, y, z);
          void panel.webview.postMessage({ type: "tile", tile });
        } catch (err) {
          void panel.webview.postMessage({
            type: "error",
            message: err instanceof Error ? err.message : String(err)
          });
        }
        break;
      }
      case "saveTile": {
        const x = Math.round(Number(msg.x) || 0);
        const y = Math.round(Number(msg.y) || 0);
        const z = Math.round(Number(msg.z) || currentZ);
        const rawStack = Array.isArray(msg.stack) ? msg.stack : [];
        if (x < 1 || y < 1 || z < 1 || rawStack.length === 0) {
          void panel.webview.postMessage({
            type: "tileSaved",
            ok: false,
            error: "Invalid tile coordinates or empty prefab stack."
          });
          return;
        }
        const stack: Array<{ path: string; kind?: string; vars: DmmVarDto[] }> = [];
        for (const item of rawStack) {
          if (!item || typeof item !== "object") {
            continue;
          }
          const rec = item as Record<string, unknown>;
          const p = String(rec.path ?? "").trim();
          if (!p.startsWith("/")) {
            void panel.webview.postMessage({
              type: "tileSaved",
              ok: false,
              error: `Invalid DM prefab path '${p}' (must start with '/').`
            });
            return;
          }
          const rawVars = Array.isArray(rec.vars) ? rec.vars : [];
          const vars: DmmVarDto[] = [];
          for (const v of rawVars) {
            if (!v || typeof v !== "object") {
              continue;
            }
            const vr = v as Record<string, unknown>;
            const k = String(vr.key ?? "").trim();
            const val = String(vr.value ?? "").trim();
            if (k && val) {
              vars.push({ key: k, value: val });
            }
          }
          const entry: { path: string; kind?: string; vars: DmmVarDto[] } = {
            path: p,
            vars
          };
          if (typeof rec.kind === "string" && rec.kind.trim()) {
            entry.kind = rec.kind.trim();
          }
          stack.push(entry);
        }

        try {
          const region = await readRegion(x, y, z, 1, 1);
          const result = await saveTileEdits(region.sha256, [{ x, y, z, stack }], false);
          await loadScene(z, { preserveCamera: true, selectTile: { x, y, z } });
          void panel.webview.postMessage({
            type: "tileSaved",
            ok: true,
            x,
            y,
            z,
            result
          });
        } catch (err) {
          void panel.webview.postMessage({
            type: "tileSaved",
            ok: false,
            error: err instanceof Error ? err.message : String(err)
          });
        }
        break;
      }
      case "hotReload": {
        try {
          await triggerHotReload();
          void panel.webview.postMessage({
            type: "toast",
            level: "ok",
            text: "Triggered DMRun Hot Reload."
          });
        } catch (err) {
          void panel.webview.postMessage({
            type: "toast",
            level: "error",
            text: `Hot Reload failed: ${err instanceof Error ? err.message : String(err)}`
          });
        }
        break;
      }
      case "search": {
        const query = String(msg.query ?? "").trim();
        if (!query) {
          void panel.webview.postMessage({ type: "searchResult", result: null });
          return;
        }
        try {
          const result = await host.bridge.dmmSearch(filePath, query);
          void panel.webview.postMessage({ type: "searchResult", result });
        } catch (err) {
          void panel.webview.postMessage({
            type: "error",
            message: err instanceof Error ? err.message : String(err)
          });
        }
        break;
      }
      case "gotoType": {
        const tp = String(msg.path ?? "");
        if (tp) {
          await host.onGotoTypePath(tp);
        }
        break;
      }
      case "openDmi": {
        const rel = String(msg.icon ?? "");
        if (rel && host.onOpenDmiFile) {
          await host.onOpenDmiFile(currentAssetRoot, rel);
        }
        break;
      }
      case "openText": {
        await vscode.window.showTextDocument(fileUri, { preview: false });
        break;
      }
    }
  });

  panel.onDidDispose(() => {
    disposed = true;
    loadGeneration += 1;
    sub.dispose();
    onDisposeExtra?.();
  });

  return {
    panel,
    focusOn,
    updateOptions(nextOpts?: DmmPreviewOptions) {
      if (nextOpts) {
        activeOptions = { ...activeOptions, ...nextOpts };
      }
    }
  };
}

function buildDmmPreviewHtml(webview: vscode.Webview, title: string): string {
  const nonce = crypto.randomBytes(16).toString("hex");
  const i18n = getWebviewMessages("web.dmm.");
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
<title>DMRun World Map — ${escapeHtml(title)}</title>
<style>
  :root {
    --bg: var(--vscode-editor-background, #181a1f);
    --panel: var(--vscode-sideBar-background, #22252b);
    --border: var(--vscode-panel-border, #383c44);
    --fg: var(--vscode-editor-foreground, #dcdfe4);
    --muted: var(--vscode-descriptionForeground, #9aa0a6);
    --accent: var(--vscode-button-background, #2b67d5);
    --accent-fg: var(--vscode-button-foreground, #ffffff);
    --input-bg: var(--vscode-input-background, #2c313a);
    --input-fg: var(--vscode-input-foreground, #dcdfe4);
    --danger: #e06c75;
    --ok: #92c34a;
  }
  * { box-sizing: border-box; }
  html, body {
    margin: 0; padding: 0; width: 100%; height: 100%; overflow: hidden;
    background: var(--bg); color: var(--fg);
    font-family: var(--vscode-font-family, system-ui, sans-serif); font-size: 12px;
  }
  .layout {
    display: grid; grid-template-columns: 1fr 348px; grid-template-rows: auto auto 1fr;
    width: 100%; height: 100%;
  }
  .topbar {
    grid-column: 1 / 3; display: flex; flex-wrap: wrap; align-items: center; gap: 6px;
    padding: 6px 10px; background: var(--panel); border-bottom: 1px solid var(--border);
  }
  .layerbar {
    grid-column: 1 / 3; display: flex; flex-wrap: wrap; align-items: center; gap: 6px;
    padding: 4px 10px; background: var(--bg); border-bottom: 1px solid var(--border);
  }
  .badge {
    font-size: 11px; color: var(--muted); border: 1px solid var(--border);
    padding: 2px 6px; border-radius: 3px; white-space: nowrap;
  }
  .badge.ok { color: var(--ok); border-color: rgba(146,195,74,.45); }
  .badge.warn { color: #f0b24a; border-color: rgba(240,178,74,.45); }
  .spacer { flex: 1; }
  button, input, select {
    background: var(--input-bg); color: var(--input-fg); border: 1px solid var(--border);
    border-radius: 3px; padding: 3px 7px; font-size: 12px;
  }
  button { cursor: pointer; }
  button:hover { border-color: var(--accent); }
  button:disabled { opacity: 0.55; cursor: not-allowed; }
  button.primary { background: var(--accent); color: var(--accent-fg); border-color: transparent; }
  button.danger { color: var(--danger); border-color: rgba(224,108,117,.45); }
  button.danger:hover { border-color: var(--danger); }
  button.toggle.active { background: var(--accent); color: var(--accent-fg); border-color: transparent; }
  .layer-chip {
    display: inline-flex; align-items: center; gap: 4px; cursor: pointer; user-select: none;
    padding: 2px 7px; border-radius: 3px; border: 1px solid var(--border);
    background: var(--panel); font-size: 11px;
  }
  .layer-chip input { margin: 0; padding: 0; border: 0; }
  .map-stage {
    position: relative; overflow: hidden; background: #090d14;
    user-select: none; -webkit-user-select: none;
  }
  #mapCanvas {
    display: block; width: 100%; height: 100%; cursor: crosshair;
  }
  #mapCanvas.panning { cursor: grab; }
  #mapCanvas.dragging { cursor: grabbing; }
  .hud-bottom {
    position: absolute; right: 10px; bottom: 10px; pointer-events: none;
    display: flex; align-items: center; gap: 6px;
    background: rgba(16, 20, 28, 0.86); color: #e6edf3;
    border: 1px solid rgba(255,255,255,0.14); border-radius: 4px;
    padding: 4px 8px; font-size: 11px; font-family: var(--vscode-editor-font-family, monospace);
  }
  .hud-hint {
    position: absolute; left: 10px; top: 8px; pointer-events: none;
    background: rgba(16, 20, 28, 0.72); color: #b8c2d0;
    border: 1px solid rgba(255,255,255,0.10); border-radius: 4px;
    padding: 3px 7px; font-size: 11px;
  }
  .toast {
    position: absolute; right: 10px; top: 8px; z-index: 25;
    display: none; max-width: 340px;
    background: var(--panel); color: var(--fg);
    border: 1px solid var(--border); border-left: 3px solid var(--accent);
    border-radius: 3px; padding: 6px 10px; font-size: 11.5px; line-height: 1.35;
  }
  .toast.show { display: block; }
  .toast.ok { border-left-color: var(--ok); }
  .toast.error { border-left-color: var(--danger); color: var(--danger); }
  .minimap-dock {
    position: absolute; left: 10px; bottom: 10px;
    background: rgba(16, 20, 28, 0.90); border: 1px solid rgba(255,255,255,0.22);
    border-radius: 4px; padding: 4px; box-shadow: 0 4px 16px rgba(0,0,0,0.45);
  }
  .minimap-dock.hidden { display: none; }
  #minimapCanvas {
    display: block; image-rendering: pixelated; cursor: pointer;
    max-width: 196px; max-height: 196px;
  }
  .sidebar {
    background: var(--panel); border-left: 1px solid var(--border);
    display: flex; flex-direction: column; overflow: hidden;
  }
  .section { padding: 8px; border-bottom: 1px solid var(--border); }
  .section-title { font-weight: 600; font-size: 11px; text-transform: uppercase; color: var(--muted); margin-bottom: 6px; }
  .scroll { flex: 1; overflow-y: auto; padding: 8px; display: flex; flex-direction: column; gap: 6px; }
  .prefab {
    border: 1px solid var(--border); border-radius: 4px; padding: 6px; background: var(--bg);
    display: grid; grid-template-columns: 36px 1fr; gap: 8px; align-items: start;
  }
  .prefab-thumb {
    width: 36px; height: 36px; border: 1px solid var(--border); border-radius: 3px;
    background: repeating-conic-gradient(#262a33 0% 25%, #1d2028 0% 50%) 50% / 8px 8px;
    image-rendering: pixelated; display: block;
  }
  .prefab-body { min-width: 0; }
  .prefab-head { display: flex; align-items: center; justify-content: space-between; gap: 4px; }
  .prefab-path {
    font-family: var(--vscode-editor-font-family, monospace); font-weight: 600; font-size: 11.5px;
    color: var(--vscode-textLink-foreground, #8fb4ff); cursor: pointer; word-break: break-all;
  }
  .prefab-path:hover { text-decoration: underline; }
  .prefab-meta {
    display: flex; flex-wrap: wrap; align-items: center; gap: 4px; margin-top: 3px;
    font-size: 10.5px; color: var(--muted);
  }
  .kind-pill { font-size: 10px; padding: 1px 5px; border-radius: 3px; border: 1px solid var(--border); color: var(--muted); flex: none; }
  .mini-btn { font-size: 10px; padding: 1px 5px; border-radius: 3px; }
  .mini-btn.active { background: var(--accent); color: var(--accent-fg); border-color: transparent; }
  .vars {
    margin-top: 4px; font-family: var(--vscode-editor-font-family, monospace); font-size: 10.5px;
    color: var(--muted); word-break: break-word; line-height: 1.4;
  }
  .legend { display: flex; flex-wrap: wrap; gap: 5px; }
  .legend-item { display: inline-flex; align-items: center; gap: 4px; font-size: 10.5px; color: var(--muted); }
  .swatch { width: 9px; height: 9px; border-radius: 2px; display: inline-block; }
  .match-row {
    padding: 4px 6px; border: 1px solid var(--border); border-radius: 3px; cursor: pointer;
    font-family: var(--vscode-editor-font-family, monospace); font-size: 11px;
  }
  .match-row:hover { border-color: var(--accent); background: rgba(143,180,255,0.08); }

  /* Collapsible Lossless Tile Editor */
  .edit-drawer {
    border: 1px solid var(--border); border-radius: 4px; background: var(--bg);
    padding: 0; overflow: hidden;
  }
  .edit-drawer > summary {
    list-style: none; cursor: pointer; user-select: none;
    display: flex; align-items: center; justify-content: space-between; gap: 6px;
    padding: 6px 8px; font-size: 11px; font-weight: 600;
    background: var(--panel); color: var(--fg);
  }
  .edit-drawer > summary::-webkit-details-marker { display: none; }
  .edit-drawer > summary::before {
    content: "▸"; display: inline-block; margin-right: 4px; color: var(--muted);
  }
  .edit-drawer[open] > summary::before { content: "▾"; }
  .edit-drawer[open] > summary { border-bottom: 1px solid var(--border); }
  .edit-body {
    padding: 7px 8px; display: flex; flex-direction: column; gap: 6px;
  }
  .edit-row {
    display: flex; align-items: center; gap: 4px;
  }
  .edit-row input {
    flex: 1; min-width: 0; font-size: 11px; padding: 3px 6px;
    font-family: var(--vscode-editor-font-family, monospace);
  }
  .edit-actions {
    display: flex; flex-wrap: wrap; align-items: center; gap: 5px;
    padding-top: 2px;
  }
  .dirty-pill {
    font-size: 10px; padding: 1px 5px; border-radius: 3px;
    color: #f0b24a; border: 1px solid rgba(240,178,74,.5);
    background: rgba(240,178,74,.08);
  }
  .prefab-edit-bar {
    margin-top: 5px; padding-top: 5px; border-top: 1px dashed var(--border);
    display: flex; flex-direction: column; gap: 4px;
  }
  .dir-strip {
    display: flex; flex-wrap: wrap; align-items: center; gap: 3px;
  }
  .var-edit-row {
    display: flex; align-items: center; gap: 3px;
    font-family: var(--vscode-editor-font-family, monospace); font-size: 10.5px;
  }
  .var-key-tag {
    color: var(--muted); max-width: 92px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
  }
  .var-edit-row input {
    flex: 1; min-width: 0; font-size: 10.5px; padding: 1px 5px;
    font-family: var(--vscode-editor-font-family, monospace);
  }
  .var-add-row {
    display: flex; align-items: center; gap: 3px; margin-top: 2px;
  }
  .var-add-row input {
    font-size: 10.5px; padding: 2px 5px; min-width: 0;
    font-family: var(--vscode-editor-font-family, monospace);
  }
</style>
</head>
<body>
<div class="layout">
  <div class="topbar">
    <strong id="mapTitle">${escapeHtml(title)}</strong>
    <span class="badge" id="dimInfo">${escapeHtml(i18n.loading)}</span>
    <span class="badge" id="countInfo">—</span>
    <span class="badge" id="spriteInfo">—</span>
    <label>Z: <select id="zSelect"></select></label>
    <button id="btnZoomOut" title="-">−</button>
    <span class="badge" id="zoomLabel">100%</span>
    <button id="btnZoomIn" title="+">+</button>
    <button id="btnReset1x">${escapeHtml(i18n.reset1x)}</button>
    <button id="btnFit">${escapeHtml(i18n.fit)}</button>
    <button id="btnPan" class="toggle">${escapeHtml(i18n.panMode)}</button>
    <button id="btnMinimap" class="toggle active">${escapeHtml(i18n.minimap)}</button>
    <span class="spacer"></span>
    <button id="btnTopHotReload" title="Trigger DMRun Hot Reload">Hot Reload</button>
    <button id="btnOpenText">${escapeHtml(i18n.openRaw)}</button>
  </div>

  <div class="layerbar">
    <label class="layer-chip"><input type="checkbox" id="chkArea" />${escapeHtml(i18n.layerArea)}</label>
    <label class="layer-chip"><input type="checkbox" id="chkTurf" checked />${escapeHtml(i18n.layerTurf)}</label>
    <label class="layer-chip"><input type="checkbox" id="chkObj" checked />${escapeHtml(i18n.layerObj)}</label>
    <label class="layer-chip"><input type="checkbox" id="chkMob" checked />${escapeHtml(i18n.layerMob)}</label>
    <label class="layer-chip"><input type="checkbox" id="chkHelper" />${escapeHtml(i18n.layerHelper)}</label>
    <label class="layer-chip"><input type="checkbox" id="chkGrid" />${escapeHtml(i18n.layerGrid)}</label>
  </div>

  <div class="map-stage" id="mapStage">
    <canvas id="mapCanvas"></canvas>
    <div class="hud-hint">${escapeHtml(i18n.panHint)}</div>
    <div class="toast" id="statusToast"></div>
    <div class="minimap-dock" id="minimapDock">
      <canvas id="minimapCanvas"></canvas>
    </div>
    <div class="hud-bottom" id="coordHud">(—, —, 1)</div>
  </div>

  <div class="sidebar">
    <div class="section">
      <div class="section-title">${escapeHtml(i18n.searchTitle)}</div>
      <div style="display:flex;gap:4px">
        <input type="text" id="searchInput" placeholder="/obj/machinery/door..." style="flex:1;min-width:0" />
        <button id="btnSearch" class="primary">${escapeHtml(i18n.searchBtn)}</button>
        <button id="btnClearSearch" style="display:none">${escapeHtml(i18n.clearSearch)}</button>
      </div>
    </div>
    <div class="section">
      <div class="section-title">${escapeHtml(i18n.legend)}</div>
      <div class="legend" id="legendBox"></div>
    </div>
    <div class="scroll" id="inspectorBody">
      <div style="color:var(--muted)">${escapeHtml(i18n.clickHint)}</div>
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
  const stage = document.getElementById("mapStage");
  const canvas = document.getElementById("mapCanvas");
  const ctx = canvas.getContext("2d");
  const miniCanvas = document.getElementById("minimapCanvas");
  const miniCtx = miniCanvas.getContext("2d");
  const miniDock = document.getElementById("minimapDock");
  const coordHud = document.getElementById("coordHud");
  const dimInfo = document.getElementById("dimInfo");
  const countInfo = document.getElementById("countInfo");
  const spriteInfo = document.getElementById("spriteInfo");
  const zoomLabel = document.getElementById("zoomLabel");
  const zSelect = document.getElementById("zSelect");
  const legendBox = document.getElementById("legendBox");
  const inspectorBody = document.getElementById("inspectorBody");
  const searchInput = document.getElementById("searchInput");
  const btnClearSearch = document.getElementById("btnClearSearch");
  const statusToast = document.getElementById("statusToast");

  const chkArea = document.getElementById("chkArea");
  const chkTurf = document.getElementById("chkTurf");
  const chkObj = document.getElementById("chkObj");
  const chkMob = document.getElementById("chkMob");
  const chkHelper = document.getElementById("chkHelper");
  const chkGrid = document.getElementById("chkGrid");
  const btnPan = document.getElementById("btnPan");
  const btnMinimap = document.getElementById("btnMinimap");

  // BYOND dir order inside a DMI state (4-dir: S,N,E,W; 8-dir: S,N,E,W,SE,SW,NE,NW)
  const BYOND_DIRS_4 = [2, 1, 4, 8];
  const BYOND_DIRS_8 = [2, 1, 4, 8, 6, 10, 5, 9];
  const QUICK_DIRS = [
    { dir: 1, label: "N (1)" },
    { dir: 2, label: "S (2)" },
    { dir: 4, label: "E (4)" },
    { dir: 8, label: "W (8)" }
  ];
  const NAMED_COLORS = {
    black: [0,0,0], white: [255,255,255], red: [255,0,0], green: [0,128,0],
    blue: [0,0,255], cyan: [0,255,255], aqua: [0,255,255], yellow: [255,255,0],
    orange: [255,165,0], purple: [128,0,128], pink: [255,192,203],
    gray: [128,128,128], grey: [128,128,128], silver: [192,192,192],
    gold: [255,215,0], teal: [0,128,128], lime: [0,255,0], maroon: [128,0,0],
    navy: [0,0,128], olive: [128,128,0], magenta: [255,0,255], brown: [165,42,42]
  };

  let scene = null;
  let activeGen = 0;
  let minimapImg = null;
  const dmiSheets = new Map();       // relPath -> { img, meta, stateMap: Map<string, stateDto> }
  const gagsSprites = new Map();     // gagsKey -> ImageBitmap | HTMLImageElement
  const tintedCache = new Map();     // cacheKey -> HTMLCanvasElement
  const MAX_TINTED_CACHE = 4096;

  // Camera state: center tile (cx, cy) in 1-based BYOND coordinates, tilePx = pixels per tile
  let cam = { cx: 1, cy: 1, tilePx: 32 };
  let selectedTile = null;           // { x, y, z }
  let focusRing = null;              // { x, y, z, label?, startedAt }
  let pendingFocus = null;           // { x, y, z, label? } when waiting for Z-level load
  let hoveredTile = null;            // { x, y }
  let searchHits = [];               // [{ x, y, z, path }]
  let panTool = false;
  let spaceDown = false;
  let dragging = null;               // { startX, startY, origCx, origCy, moved }
  let miniDragging = false;
  let renderPending = false;
  let toastTimer = null;

  // Inline lossless tile editing state for selectedTile
  let editDrawerOpen = false;
  let draftTileKey = null;           // "x,y,z"
  let draftStack = null;             // Array<{ path, kind, vars: [{key, value}], _preview }>
  let draftDirty = false;
  let draftSaving = false;
  let lastTileDto = null;

  const layers = {
    area: false,
    turf: true,
    obj: true,
    mob: true,
    helper: false,
    grid: false
  };

  function showToast(text, level) {
    statusToast.textContent = text;
    statusToast.className = "toast show " + (level || "ok");
    if (toastTimer) clearTimeout(toastTimer);
    toastTimer = setTimeout(() => {
      statusToast.classList.remove("show");
    }, level === "error" ? 6500 : 3800);
  }

  function inferKindFromPath(p) {
    const s = String(p || "").trim();
    if (s === "/turf" || s.startsWith("/turf/")) return "turf";
    if (s === "/area" || s.startsWith("/area/")) return "area";
    if (s === "/obj" || s.startsWith("/obj/")) return "obj";
    if (s === "/mob" || s.startsWith("/mob/")) return "mob";
    return "other";
  }

  function isValidDmIdent(k) {
    return /^[A-Za-z_][A-Za-z0-9_]*$/.test(k);
  }

  function requestRender() {
    if (!renderPending) {
      renderPending = true;
      requestAnimationFrame(() => {
        renderPending = false;
        renderMain();
        renderMinimap();
        if (focusRing && performance.now() - focusRing.startedAt < 2600) {
          requestRender();
        }
      });
    }
  }

  function resizeCanvas() {
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const w = Math.max(1, stage.clientWidth);
    const h = Math.max(1, stage.clientHeight);
    canvas.width = Math.round(w * dpr);
    canvas.height = Math.round(h * dpr);
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    requestRender();
  }
  new ResizeObserver(resizeCanvas).observe(stage);

  function parseColorRgba(raw) {
    if (!raw) return null;
    const s = String(raw).trim().replace(/^["']|["']$/g, "").toLowerCase();
    if (!s || s === "null" || s === "none" || s === "#ffffff" || s === "#fff" || s === "white") {
      return null;
    }
    if (s.startsWith("#")) {
      const hex = s.slice(1);
      if (hex.length === 3 && /^[0-9a-f]{3}$/.test(hex)) {
        return [parseInt(hex[0],16)*17, parseInt(hex[1],16)*17, parseInt(hex[2],16)*17, 1];
      }
      if (hex.length === 6 && /^[0-9a-f]{6}$/.test(hex)) {
        return [parseInt(hex.slice(0,2),16), parseInt(hex.slice(2,4),16), parseInt(hex.slice(4,6),16), 1];
      }
      if (hex.length === 8 && /^[0-9a-f]{8}$/.test(hex)) {
        return [
          parseInt(hex.slice(0,2),16), parseInt(hex.slice(2,4),16),
          parseInt(hex.slice(4,6),16), parseInt(hex.slice(6,8),16) / 255
        ];
      }
    }
    if (NAMED_COLORS[s]) {
      const c = NAMED_COLORS[s];
      return [c[0], c[1], c[2], 1];
    }
    const m = /^rgba?\\(\\s*(\\d+)\\s*,\\s*(\\d+)\\s*,\\s*(\\d+)(?:\\s*,\\s*([\\d.]+))?\\s*\\)$/.exec(s);
    if (m) {
      const a = m[4] !== undefined ? (Number(m[4]) > 1 ? Number(m[4]) / 255 : Number(m[4])) : 1;
      return [Number(m[1]), Number(m[2]), Number(m[3]), Math.max(0, Math.min(1, a))];
    }
    return null;
  }

  function hashColor(str) {
    let h = 2166136261;
    for (let i = 0; i < str.length; i++) {
      h ^= str.charCodeAt(i);
      h = Math.imul(h, 16777619);
    }
    const hue = Math.abs(h) % 360;
    return "hsla(" + hue + ", 55%, 52%, 0.24)";
  }

  function dirOffset(dirs, dir) {
    if (dirs <= 1) return 0;
    if (dirs === 4) {
      const idx = BYOND_DIRS_4.indexOf(dir);
      if (idx >= 0) return idx;
      if (dir === 5 || dir === 9) return 1;
      if (dir === 6 || dir === 10) return 0;
      return 0;
    }
    if (dirs === 8) {
      const idx = BYOND_DIRS_8.indexOf(dir);
      return idx >= 0 ? idx : 0;
    }
    return 0;
  }

  function resolveSpriteDraw(prefab) {
    if (prefab.gags_config && prefab.gags_colors) {
      const gKey = prefab.gags_config + "|" + prefab.gags_colors + "|" + (prefab.icon || "") + "|" + (prefab.icon_state || "") + "|" + (prefab.dir || 2);
      const gImg = gagsSprites.get(gKey);
      if (gImg) {
        return { img: gImg, sx: 0, sy: 0, sw: gImg.width, sh: gImg.height, tint: null };
      }
    }
    if (!prefab.icon) return null;
    const sheet = dmiSheets.get(prefab.icon);
    if (!sheet || !sheet.img) return null;

    const meta = sheet.meta;
    const stName = prefab.icon_state != null ? prefab.icon_state : "";
    let state = sheet.stateMap.get(stName);
    if (!state && prefab.base_icon_state) {
      state = sheet.stateMap.get(prefab.base_icon_state);
    }
    if (!state && stName !== "") {
      state = sheet.stateMap.get("");
    }
    if (!state && meta.states && meta.states.length > 0) {
      state = meta.states[0];
    }
    if (!state) {
      return { img: sheet.img, sx: 0, sy: 0, sw: sheet.img.width, sh: sheet.img.height, tint: parseColorRgba(prefab.color) };
    }
    const slot = state.first_slot + dirOffset(state.dirs || 1, prefab.dir || 2);
    const cols = Math.max(1, meta.cols || 1);
    const sw = Math.max(1, meta.width || 32);
    const sh = Math.max(1, meta.height || 32);
    const sx = (slot % cols) * sw;
    const sy = Math.floor(slot / cols) * sh;
    return {
      img: sheet.img,
      sx, sy, sw, sh,
      tint: parseColorRgba(prefab.color),
      cacheKey: prefab.icon + "|" + slot + "|" + (prefab.color || "")
    };
  }

  function getTintedCanvas(draw) {
    if (!draw.tint) return null;
    const key = draw.cacheKey;
    const existing = tintedCache.get(key);
    if (existing) return existing;
    const c = document.createElement("canvas");
    c.width = draw.sw;
    c.height = draw.sh;
    const tctx = c.getContext("2d");
    tctx.imageSmoothingEnabled = false;
    tctx.drawImage(draw.img, draw.sx, draw.sy, draw.sw, draw.sh, 0, 0, draw.sw, draw.sh);
    const imgData = tctx.getImageData(0, 0, draw.sw, draw.sh);
    const d = imgData.data;
    const [tr, tg, tb, ta] = draw.tint;
    for (let i = 0; i < d.length; i += 4) {
      if (d[i + 3] === 0) continue;
      d[i] = (d[i] * tr) >> 8;
      d[i + 1] = (d[i + 1] * tg) >> 8;
      d[i + 2] = (d[i + 2] * tb) >> 8;
      if (ta < 1) d[i + 3] = Math.round(d[i + 3] * ta);
    }
    tctx.putImageData(imgData, 0, 0);
    if (tintedCache.size >= MAX_TINTED_CACHE) {
      tintedCache.clear();
    }
    tintedCache.set(key, c);
    return c;
  }

  function isHelperPrefab(p) {
    if ((p.invisibility || 0) >= 60) return true;
    const lp = (p.path || "").toLowerCase();
    return lp.includes("/effect/mapping_helpers") || lp.includes("/effect/spawner") ||
      lp.includes("/effect/abstract") || lp.includes("/effect/landmark");
  }

  function prefabVisible(p) {
    if (p.kind === "area") return layers.area;
    if (p.kind === "turf") return layers.turf;
    if (p.kind === "mob") return layers.mob;
    if (isHelperPrefab(p)) return layers.helper;
    return layers.obj;
  }

  function sortKeyPrefabs(prefabs) {
    return prefabs
      .map((p, idx) => ({ p, idx }))
      .sort((a, b) => {
        const pa = a.p.plane || 0, pb = b.p.plane || 0;
        if (pa !== pb) return pa - pb;
        const la = a.p.layer ?? 2, lb = b.p.layer ?? 2;
        if (la !== lb) return la - lb;
        return a.idx - b.idx;
      })
      .map((x) => x.p);
  }

  function fallbackColorForPrefab(p) {
    const lp = (p.path || "").toLowerCase();
    if (p.kind === "turf") {
      if (lp.includes("space") || lp.includes("openspace")) return "#0b111c";
      if (lp.includes("wall")) return "#5a667a";
      if (lp.includes("window") || lp.includes("grille")) return "#4fa3c7";
      if (lp.includes("water") || lp.includes("lava")) return "#2563eb";
      return "#333b48";
    }
    if (p.kind === "mob") return "#ef4444";
    if (lp.includes("door") || lp.includes("airlock")) return "#eab308";
    if (lp.includes("machinery") || lp.includes("computer")) return "#38bdf8";
    return "#94a3b8";
  }

  function tileToScreen(x, y) {
    const w = stage.clientWidth;
    const h = stage.clientHeight;
    const sx = w / 2 + (x - cam.cx - 0.5) * cam.tilePx;
    const sy = h / 2 + (cam.cy - y - 0.5) * cam.tilePx;
    return [sx, sy];
  }

  function screenToTile(clientX, clientY) {
    if (!scene) return null;
    const rect = canvas.getBoundingClientRect();
    const px = clientX - rect.left;
    const py = clientY - rect.top;
    const tx = Math.floor((px - rect.width / 2) / cam.tilePx + cam.cx + 0.5);
    const ty = Math.floor(cam.cy + 0.5 - (py - rect.height / 2) / cam.tilePx);
    if (tx < 1 || tx > scene.width || ty < 1 || ty > scene.height) return null;
    return { x: tx, y: ty };
  }

  function updateZoomLabel() {
    const base = scene?.tile_size || 32;
    zoomLabel.textContent = Math.round((cam.tilePx / base) * 100) + "%";
  }

  function fitMapToView() {
    if (!scene) return;
    const w = Math.max(64, stage.clientWidth - 28);
    const h = Math.max(64, stage.clientHeight - 28);
    const fitPx = Math.min(w / scene.width, h / scene.height);
    cam.tilePx = Math.max(3, Math.min(96, fitPx));
    cam.cx = (scene.width + 1) / 2;
    cam.cy = (scene.height + 1) / 2;
    updateZoomLabel();
    requestRender();
  }

  function centerAt1x() {
    if (!scene) return;
    const base = scene.tile_size || 32;
    cam.tilePx = base;
    if (scene.suggested_center && scene.suggested_center.length === 2) {
      cam.cx = scene.suggested_center[0];
      cam.cy = scene.suggested_center[1];
    } else {
      cam.cx = (scene.width + 1) / 2;
      cam.cy = (scene.height + 1) / 2;
    }
    updateZoomLabel();
    requestRender();
  }

  function applyFocusTarget(target) {
    if (!target || !scene) return;
    const tz = target.z || scene.z_level;
    if (tz !== scene.z_level) {
      pendingFocus = { x: target.x, y: target.y, z: tz, label: target.label };
      vscode.postMessage({ type: "selectZ", z: tz });
      return;
    }
    const tx = Math.max(1, Math.min(scene.width, Math.round(target.x)));
    const ty = Math.max(1, Math.min(scene.height, Math.round(target.y)));
    cam.cx = tx;
    cam.cy = ty;
    if (cam.tilePx < 32) {
      cam.tilePx = Math.max(36, scene.tile_size || 32);
      updateZoomLabel();
    }
    selectedTile = { x: tx, y: ty, z: scene.z_level };
    focusRing = { x: tx, y: ty, z: scene.z_level, label: target.label || "", startedAt: performance.now() };
    coordHud.textContent = "(" + tx + ", " + ty + ", " + scene.z_level + ")";
    resetDraftState();
    requestRender();
    if (scene.grid && scene.grid.length > 0) {
      showTileInspector(tx, ty, scene.z_level);
    } else {
      vscode.postMessage({ type: "inspectTile", x: tx, y: ty, z: scene.z_level });
    }
  }

  function renderMain() {
    const w = stage.clientWidth;
    const h = stage.clientHeight;
    ctx.clearRect(0, 0, w, h);
    ctx.fillStyle = "#090d14";
    ctx.fillRect(0, 0, w, h);
    if (!scene) return;

    ctx.imageSmoothingEnabled = false;
    const tilePx = cam.tilePx;
    const baseTile = scene.tile_size || 32;
    const pxScale = tilePx / baseTile;

    // Fallback: if scene has no grid (summary-only fallback), draw minimap image cleanly.
    if (!scene.grid || scene.grid.length === 0) {
      if (minimapImg) {
        const [x0, y0] = tileToScreen(1, scene.height);
        ctx.drawImage(minimapImg, Math.round(x0), Math.round(y0), Math.round(scene.width * tilePx), Math.round(scene.height * tilePx));
      }
      drawOverlays(tilePx);
      return;
    }

    // Compute visible tile bounds with padding for large sprites / pixel offsets.
    const halfCols = w / (2 * tilePx) + 2;
    const halfRows = h / (2 * tilePx) + 2;
    const minX = Math.max(1, Math.floor(cam.cx - halfCols));
    const maxX = Math.min(scene.width, Math.ceil(cam.cx + halfCols));
    const minY = Math.max(1, Math.floor(cam.cy - halfRows));
    const maxY = Math.min(scene.height, Math.ceil(cam.cy + halfRows));

    // When zoomed very far out (< 6px/tile), draw minimap backdrop first for crisp overview.
    if (tilePx < 6 && minimapImg) {
      const [bx, by] = tileToScreen(1, scene.height);
      ctx.drawImage(minimapImg, Math.round(bx), Math.round(by), Math.round(scene.width * tilePx), Math.round(scene.height * tilePx));
    }

    // Draw visible tiles top-to-bottom (north -> south) so taller sprites overlap naturally.
    const sortedKeys = scene._sortedKeys;
    const grid = scene.grid;
    const mapW = scene.width;

    if (tilePx >= 4) {
      for (let y = maxY; y >= minY; y--) {
        const rowOff = (y - 1) * mapW;
        const sy = Math.round(h / 2 + (cam.cy - y - 0.5) * tilePx);
        const nextSy = Math.round(h / 2 + (cam.cy - (y - 1) - 0.5) * tilePx);
        const cellH = Math.max(1, nextSy - sy);

        for (let x = minX; x <= maxX; x++) {
          const kidx = grid[rowOff + (x - 1)];
          if (kidx < 0) continue;
          const prefabs = sortedKeys[kidx];
          if (!prefabs || prefabs.length === 0) continue;

          const sx = Math.round(w / 2 + (x - cam.cx - 0.5) * tilePx);
          const nextSx = Math.round(w / 2 + (x + 1 - cam.cx - 0.5) * tilePx);
          const cellW = Math.max(1, nextSx - sx);

          let areaPrefab = null;
          for (let i = 0; i < prefabs.length; i++) {
            const p = prefabs[i];
            if (p.kind === "area") {
              areaPrefab = p;
              continue;
            }
            if (!prefabVisible(p)) continue;

            const draw = resolveSpriteDraw(p);
            const alpha = (p.alpha ?? 255) / 255;
            if (alpha <= 0) continue;

            if (draw) {
              const prevAlpha = ctx.globalAlpha;
              if (alpha < 1) ctx.globalAlpha = prevAlpha * alpha;
              const offX = ((p.pixel_x || 0) + (p.pixel_w || 0)) * pxScale;
              const offY = -((p.pixel_y || 0) + (p.pixel_z || 0)) * pxScale;
              const dw = draw.sw * pxScale;
              const dh = draw.sh * pxScale;
              // BYOND anchors sprites at the bottom-left of the tile!
              const dx = Math.round(sx + offX);
              const dy = Math.round(sy + cellH - dh + offY);
              const tinted = draw.tint ? getTintedCanvas(draw) : null;
              if (tinted) {
                ctx.drawImage(tinted, 0, 0, draw.sw, draw.sh, dx, dy, Math.max(1, Math.round(dw)), Math.max(1, Math.round(dh)));
              } else {
                ctx.drawImage(draw.img, draw.sx, draw.sy, draw.sw, draw.sh, dx, dy, Math.max(1, Math.round(dw)), Math.max(1, Math.round(dh)));
              }
              if (alpha < 1) ctx.globalAlpha = prevAlpha;
            } else if (p.kind === "turf" || tilePx >= 10) {
              // Graceful fallback tile/dot if icon not loaded or missing
              ctx.fillStyle = fallbackColorForPrefab(p);
              if (p.kind === "turf") {
                ctx.fillRect(sx, sy, cellW, cellH);
              } else {
                const pad = Math.max(1, Math.floor(cellW * 0.2));
                ctx.fillRect(sx + pad, sy + pad, Math.max(2, cellW - pad * 2), Math.max(2, cellH - pad * 2));
              }
            }
          }

          // Optional Area tint overlay
          if (layers.area && areaPrefab && areaPrefab.path !== "/area/space") {
            ctx.fillStyle = hashColor(areaPrefab.path);
            ctx.fillRect(sx, sy, cellW, cellH);
          }
        }
      }
    }

    // Tile grid overlay
    if (layers.grid && tilePx >= 10) {
      ctx.strokeStyle = "rgba(180, 215, 255, 0.16)";
      ctx.lineWidth = 1;
      ctx.beginPath();
      for (let x = minX; x <= maxX + 1; x++) {
        const lx = Math.round(w / 2 + (x - cam.cx - 0.5) * tilePx) + 0.5;
        ctx.moveTo(lx, Math.round(h / 2 + (cam.cy - maxY - 0.5) * tilePx));
        ctx.lineTo(lx, Math.round(h / 2 + (cam.cy - (minY - 1) - 0.5) * tilePx));
      }
      for (let y = minY - 1; y <= maxY; y++) {
        const ly = Math.round(h / 2 + (cam.cy - y - 0.5) * tilePx) + 0.5;
        ctx.moveTo(Math.round(w / 2 + (minX - cam.cx - 0.5) * tilePx), ly);
        ctx.lineTo(Math.round(w / 2 + (maxX + 1 - cam.cx - 0.5) * tilePx), ly);
      }
      ctx.stroke();
    }

    drawOverlays(tilePx, minX, maxX, minY, maxY);
  }

  function drawOverlays(tilePx, minX, maxX, minY, maxY) {
    if (!scene) return;
    // Map border
    const [bx0, by0] = tileToScreen(1, scene.height);
    ctx.strokeStyle = "rgba(143, 180, 255, 0.45)";
    ctx.lineWidth = 1;
    ctx.strokeRect(Math.round(bx0) + 0.5, Math.round(by0) + 0.5, Math.round(scene.width * tilePx), Math.round(scene.height * tilePx));

    // Search hit highlights
    if (searchHits.length > 0) {
      ctx.strokeStyle = "#38bdf8";
      ctx.fillStyle = "rgba(56, 189, 248, 0.25)";
      ctx.lineWidth = 2;
      for (const hit of searchHits) {
        if (hit.z !== scene.z_level) continue;
        if (minX !== undefined && (hit.x < minX || hit.x > maxX || hit.y < minY || hit.y > maxY)) continue;
        const [hx, hy] = tileToScreen(hit.x, hit.y);
        const s = Math.max(4, Math.round(tilePx));
        ctx.fillRect(Math.round(hx), Math.round(hy), s, s);
        ctx.strokeRect(Math.round(hx), Math.round(hy), s, s);
      }
    }

    // Hovered tile outline
    if (hoveredTile) {
      const [hx, hy] = tileToScreen(hoveredTile.x, hoveredTile.y);
      ctx.strokeStyle = "rgba(255, 255, 255, 0.55)";
      ctx.lineWidth = 1;
      ctx.strokeRect(Math.round(hx) + 0.5, Math.round(hy) + 0.5, Math.max(2, Math.round(tilePx) - 1), Math.max(2, Math.round(tilePx) - 1));
    }

    // Selected tile outline
    if (selectedTile && selectedTile.z === scene.z_level) {
      const [sx, sy] = tileToScreen(selectedTile.x, selectedTile.y);
      ctx.strokeStyle = "#f59e0b";
      ctx.lineWidth = 2;
      ctx.strokeRect(Math.round(sx) + 1, Math.round(sy) + 1, Math.max(4, Math.round(tilePx) - 2), Math.max(4, Math.round(tilePx) - 2));
    }

    // Crisp target ring for focusTarget navigation from DM code
    if (focusRing && focusRing.z === scene.z_level) {
      const [fx, fy] = tileToScreen(focusRing.x, focusRing.y);
      const cx = fx + tilePx / 2;
      const cy = fy + tilePx / 2;
      const baseR = Math.max(14, tilePx * 0.72);
      const age = performance.now() - focusRing.startedAt;

      ctx.save();
      // Pulsing outer wave for the first 2.6 seconds
      if (age < 2600) {
        const phase = (age % 900) / 900;
        const pulseR = baseR + phase * Math.max(18, tilePx * 0.85);
        ctx.strokeStyle = "rgba(56, 189, 248, " + (0.85 * (1 - phase)).toFixed(3) + ")";
        ctx.lineWidth = 2;
        ctx.beginPath();
        ctx.arc(cx, cy, pulseR, 0, Math.PI * 2);
        ctx.stroke();
      }

      // Crisp inner reticle ring + 4 cardinal ticks
      ctx.strokeStyle = "#38bdf8";
      ctx.lineWidth = 2;
      ctx.beginPath();
      ctx.arc(cx, cy, baseR, 0, Math.PI * 2);
      ctx.stroke();

      const tickIn = baseR - 4;
      const tickOut = baseR + 6;
      ctx.beginPath();
      ctx.moveTo(cx, cy - tickOut); ctx.lineTo(cx, cy - tickIn);
      ctx.moveTo(cx, cy + tickIn); ctx.lineTo(cx, cy + tickOut);
      ctx.moveTo(cx - tickOut, cy); ctx.lineTo(cx - tickIn, cy);
      ctx.moveTo(cx + tickIn, cy); ctx.lineTo(cx + tickOut, cy);
      ctx.stroke();
      ctx.restore();
    }
  }

  function renderMinimap() {
    if (!scene || !minimapImg || miniDock.classList.contains("hidden")) return;
    const maxDim = 188;
    const scale = Math.min(maxDim / scene.width, maxDim / scene.height, 4);
    const mw = Math.max(32, Math.round(scene.width * scale));
    const mh = Math.max(32, Math.round(scene.height * scale));
    if (miniCanvas.width !== mw || miniCanvas.height !== mh) {
      miniCanvas.width = mw;
      miniCanvas.height = mh;
    }
    miniCtx.imageSmoothingEnabled = false;
    miniCtx.drawImage(minimapImg, 0, 0, mw, mh);

    // Draw search pins on minimap
    if (searchHits.length > 0) {
      miniCtx.fillStyle = "#38bdf8";
      for (const hit of searchHits) {
        if (hit.z !== scene.z_level) continue;
        const mx = ((hit.x - 0.5) / scene.width) * mw;
        const my = ((scene.height - hit.y + 0.5) / scene.height) * mh;
        miniCtx.fillRect(Math.round(mx - 1.5), Math.round(my - 1.5), 3, 3);
      }
    }

    // Draw focus target ring on minimap
    if (focusRing && focusRing.z === scene.z_level) {
      const fx = ((focusRing.x - 0.5) / scene.width) * mw;
      const fy = ((scene.height - focusRing.y + 0.5) / scene.height) * mh;
      miniCtx.strokeStyle = "#38bdf8";
      miniCtx.lineWidth = 1.5;
      miniCtx.beginPath();
      miniCtx.arc(fx, fy, 4, 0, Math.PI * 2);
      miniCtx.stroke();
    }

    // Draw live camera viewport rectangle
    const visCols = stage.clientWidth / cam.tilePx;
    const visRows = stage.clientHeight / cam.tilePx;
    const rx = ((cam.cx - visCols / 2 - 0.5) / scene.width) * mw;
    const ry = ((scene.height - (cam.cy + visRows / 2) + 0.5) / scene.height) * mh;
    const rw = (visCols / scene.width) * mw;
    const rh = (visRows / scene.height) * mh;
    miniCtx.strokeStyle = "#f59e0b";
    miniCtx.lineWidth = 1.5;
    miniCtx.strokeRect(rx, ry, rw, rh);
  }

  function renderPrefabThumb(prefab) {
    const c = document.createElement("canvas");
    c.width = 32;
    c.height = 32;
    c.className = "prefab-thumb";
    const tctx = c.getContext("2d");
    tctx.imageSmoothingEnabled = false;
    const draw = resolveSpriteDraw(prefab);
    if (draw) {
      const tinted = draw.tint ? getTintedCanvas(draw) : null;
      const scale = Math.min(32 / draw.sw, 32 / draw.sh);
      const dw = Math.max(1, Math.round(draw.sw * scale));
      const dh = Math.max(1, Math.round(draw.sh * scale));
      const dx = Math.floor((32 - dw) / 2);
      const dy = Math.floor((32 - dh) / 2);
      if (tinted) {
        tctx.drawImage(tinted, 0, 0, draw.sw, draw.sh, dx, dy, dw, dh);
      } else {
        tctx.drawImage(draw.img, draw.sx, draw.sy, draw.sw, draw.sh, dx, dy, dw, dh);
      }
    } else {
      tctx.fillStyle = fallbackColorForPrefab(prefab);
      tctx.fillRect(6, 6, 20, 20);
    }
    return c;
  }

  function resetDraftState() {
    draftTileKey = null;
    draftStack = null;
    draftDirty = false;
    draftSaving = false;
  }

  function clonePrefabsToDraft(prefabs) {
    return (prefabs || []).map((p) => ({
      path: p.path,
      kind: p.kind || inferKindFromPath(p.path),
      vars: (p.vars || []).map((v) => ({ key: String(v.key), value: String(v.value) })),
      _preview: { ...p }
    }));
  }

  function getDirValue(entry) {
    const dirVar = (entry.vars || []).find((v) => v.key === "dir");
    if (dirVar) {
      const parsed = Number.parseInt(dirVar.value, 10);
      if (Number.isFinite(parsed)) return parsed;
    }
    return entry._preview?.dir || 2;
  }

  function setDirOnEntry(entry, newDir) {
    const existing = entry.vars.find((v) => v.key === "dir");
    if (existing) {
      existing.value = String(newDir);
    } else {
      entry.vars.push({ key: "dir", value: String(newDir) });
    }
    if (entry._preview) {
      entry._preview = { ...entry._preview, dir: newDir };
    }
    draftDirty = true;
  }

  function showTileInspector(x, y, z, fallbackTileDto) {
    if (fallbackTileDto) {
      lastTileDto = fallbackTileDto;
    }
    const tileKey = x + "," + y + "," + z;
    let keyStr = fallbackTileDto?.key || "";
    let sourcePrefabs = null;

    if (scene && scene.grid && scene.grid.length > 0 && z === scene.z_level) {
      const kidx = scene.grid[(y - 1) * scene.width + (x - 1)];
      if (kidx >= 0 && scene.keys[kidx]) {
        keyStr = scene.keys[kidx].key;
        sourcePrefabs = scene.keys[kidx].prefabs;
      }
    }
    if (!sourcePrefabs && fallbackTileDto?.prefabs) {
      sourcePrefabs = fallbackTileDto.prefabs;
    }

    if (draftTileKey !== tileKey || !draftStack) {
      draftTileKey = tileKey;
      draftStack = clonePrefabsToDraft(sourcePrefabs || []);
      draftDirty = false;
      draftSaving = false;
    }

    renderTileInspectorDom(x, y, z, keyStr, sourcePrefabs || []);
  }

  function renderTileInspectorDom(x, y, z, keyStr, originalPrefabs) {
    inspectorBody.innerHTML = "";

    const head = document.createElement("div");
    head.className = "section-title";
    head.textContent = fmt("tileHeader", { x, y, z, key: keyStr || "none" });
    inspectorBody.appendChild(head);

    if (!draftStack || draftStack.length === 0) {
      const empty = document.createElement("div");
      empty.style.color = "var(--muted)";
      empty.textContent = "—";
      inspectorBody.appendChild(empty);
      return;
    }

    // Collapsible "Edit Tile (Lossless)" control bar
    const drawer = document.createElement("details");
    drawer.className = "edit-drawer";
    drawer.open = editDrawerOpen;
    drawer.addEventListener("toggle", () => {
      if (editDrawerOpen !== drawer.open) {
        editDrawerOpen = drawer.open;
        renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
      }
    });

    const summary = document.createElement("summary");
    const sumLeft = document.createElement("span");
    sumLeft.textContent = "Edit Tile (Lossless)";
    summary.appendChild(sumLeft);
    if (draftDirty) {
      const dirtyPill = document.createElement("span");
      dirtyPill.className = "dirty-pill";
      dirtyPill.textContent = "Modified";
      summary.appendChild(dirtyPill);
    }
    drawer.appendChild(summary);

    const editBody = document.createElement("div");
    editBody.className = "edit-body";

    // Row 1: Add Obj Path
    const addObjRow = document.createElement("div");
    addObjRow.className = "edit-row";
    const addObjInput = document.createElement("input");
    addObjInput.type = "text";
    addObjInput.placeholder = "/obj/structure/table";
    const btnAddObj = document.createElement("button");
    btnAddObj.textContent = "+ Add Obj";
    btnAddObj.onclick = () => {
      const p = addObjInput.value.trim();
      if (!p.startsWith("/")) {
        showToast("Path must start with '/' (e.g. /obj/... or /mob/...)", "error");
        return;
      }
      const kind = inferKindFromPath(p);
      if (kind === "turf" || kind === "area") {
        showToast("Use Replace Turf for /turf paths (tile must have exactly 1 turf & 1 area).", "error");
        return;
      }
      const newEntry = {
        path: p,
        kind,
        vars: [],
        _preview: { path: p, kind, dir: 2, layer: 3, plane: 0, vars: [] }
      };
      // Insert right before turf (canonical DMM ordering: objs/mobs -> turf -> area)
      const turfIdx = draftStack.findIndex((it) => it.kind === "turf");
      if (turfIdx >= 0) {
        draftStack.splice(turfIdx, 0, newEntry);
      } else {
        draftStack.unshift(newEntry);
      }
      draftDirty = true;
      renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
    };
    addObjInput.addEventListener("keydown", (ev) => {
      if (ev.key === "Enter") btnAddObj.click();
    });
    addObjRow.appendChild(addObjInput);
    addObjRow.appendChild(btnAddObj);
    editBody.appendChild(addObjRow);

    // Row 2: Replace Turf
    const currentTurf = draftStack.find((it) => it.kind === "turf");
    const turfRow = document.createElement("div");
    turfRow.className = "edit-row";
    const turfInput = document.createElement("input");
    turfInput.type = "text";
    turfInput.value = currentTurf ? currentTurf.path : "/turf/open/floor/iron";
    turfInput.placeholder = "/turf/open/floor/...";
    const btnReplaceTurf = document.createElement("button");
    btnReplaceTurf.textContent = "Replace Turf";
    btnReplaceTurf.onclick = () => {
      const p = turfInput.value.trim();
      if (inferKindFromPath(p) !== "turf") {
        showToast("Turf path must start with '/turf'.", "error");
        return;
      }
      const idx = draftStack.findIndex((it) => it.kind === "turf");
      const replacement = {
        path: p,
        kind: "turf",
        vars: [],
        _preview: { path: p, kind: "turf", dir: 2, layer: 2, plane: 0, vars: [] }
      };
      if (idx >= 0) {
        draftStack[idx] = replacement;
      } else {
        const areaIdx = draftStack.findIndex((it) => it.kind === "area");
        if (areaIdx >= 0) draftStack.splice(areaIdx, 0, replacement);
        else draftStack.push(replacement);
      }
      draftDirty = true;
      renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
    };
    turfInput.addEventListener("keydown", (ev) => {
      if (ev.key === "Enter") btnReplaceTurf.click();
    });
    turfRow.appendChild(turfInput);
    turfRow.appendChild(btnReplaceTurf);
    editBody.appendChild(turfRow);

    // Row 3: Save Tile to .dmm + Reset + Hot Reload
    const actionsRow = document.createElement("div");
    actionsRow.className = "edit-actions";

    const btnSaveTile = document.createElement("button");
    btnSaveTile.className = "primary";
    btnSaveTile.textContent = draftSaving ? "Saving..." : "Save Tile to .dmm";
    btnSaveTile.disabled = draftSaving;
    btnSaveTile.onclick = () => {
      const turfs = draftStack.filter((it) => inferKindFromPath(it.path) === "turf").length;
      const areas = draftStack.filter((it) => inferKindFromPath(it.path) === "area").length;
      if (turfs !== 1 || areas !== 1) {
        showToast("Tile stack must contain exactly one /turf and one /area.", "error");
        return;
      }
      for (const entry of draftStack) {
        if (!entry.path || !entry.path.trim().startsWith("/")) {
          showToast("Invalid prefab path: " + entry.path, "error");
          return;
        }
        for (const v of entry.vars || []) {
          if (!isValidDmIdent(v.key.trim())) {
            showToast("Invalid DM variable name: '" + v.key + "'", "error");
            return;
          }
          if (!String(v.value ?? "").trim()) {
            showToast("Empty value for variable '" + v.key + "'", "error");
            return;
          }
        }
      }
      draftSaving = true;
      btnSaveTile.disabled = true;
      btnSaveTile.textContent = "Saving...";
      const payloadStack = draftStack.map((entry) => ({
        path: entry.path.trim(),
        kind: inferKindFromPath(entry.path.trim()),
        vars: (entry.vars || []).map((v) => ({
          key: v.key.trim(),
          value: String(v.value).trim()
        }))
      }));
      vscode.postMessage({ type: "saveTile", x, y, z, stack: payloadStack });
    };

    const btnResetTile = document.createElement("button");
    btnResetTile.textContent = "Reset";
    btnResetTile.disabled = !draftDirty || draftSaving;
    btnResetTile.onclick = () => {
      draftStack = clonePrefabsToDraft(originalPrefabs);
      draftDirty = false;
      renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
    };

    const btnHotReload = document.createElement("button");
    btnHotReload.textContent = "Hot Reload";
    btnHotReload.title = "Invoke DMRun Hot Reload on running server";
    btnHotReload.onclick = () => {
      vscode.postMessage({ type: "hotReload" });
    };

    actionsRow.appendChild(btnSaveTile);
    actionsRow.appendChild(btnResetTile);
    actionsRow.appendChild(btnHotReload);
    editBody.appendChild(actionsRow);

    drawer.appendChild(editBody);
    inspectorBody.appendChild(drawer);

    // Render prefab stack cards
    draftStack.forEach((entry, idx) => {
      const p = entry._preview || entry;
      const card = document.createElement("div");
      card.className = "prefab";
      card.appendChild(renderPrefabThumb(p));

      const body = document.createElement("div");
      body.className = "prefab-body";

      const ph = document.createElement("div");
      ph.className = "prefab-head";
      const a = document.createElement("span");
      a.className = "prefab-path";
      a.textContent = entry.path;
      a.title = fmt("gotoTip");
      a.onclick = () => vscode.postMessage({ type: "gotoType", path: entry.path });
      const kp = document.createElement("span");
      kp.className = "kind-pill";
      kp.textContent = entry.kind;
      ph.appendChild(a);
      ph.appendChild(kp);
      body.appendChild(ph);

      const meta = document.createElement("div");
      meta.className = "prefab-meta";
      if (p.icon) {
        const iconLabel = document.createElement("span");
        iconLabel.textContent = p.icon + (p.icon_state ? " [" + p.icon_state + "]" : "");
        meta.appendChild(iconLabel);
        const editBtn = document.createElement("button");
        editBtn.className = "mini-btn";
        editBtn.textContent = fmt("openDmi");
        editBtn.onclick = () => vscode.postMessage({ type: "openDmi", icon: p.icon });
        meta.appendChild(editBtn);
      }
      if (typeof p.layer === "number") {
        const lp = document.createElement("span");
        lp.textContent = "L=" + p.layer + " P=" + (p.plane || 0) + " D=" + getDirValue(entry);
        meta.appendChild(lp);
      }
      if (meta.childNodes.length > 0) {
        body.appendChild(meta);
      }

      if (!editDrawerOpen) {
        if (entry.vars && entry.vars.length) {
          const vs = document.createElement("div");
          vs.className = "vars";
          vs.textContent = entry.vars.map((v) => v.key + " = " + v.value).join("; ");
          body.appendChild(vs);
        }
      } else {
        // Inline quick-edit bar for this prefab
        const editBar = document.createElement("div");
        editBar.className = "prefab-edit-bar";

        // Dir (1/2/4/8) + Remove Object
        const dirStrip = document.createElement("div");
        dirStrip.className = "dir-strip";
        const curDir = getDirValue(entry);
        if (entry.kind !== "area") {
          for (const dOpt of QUICK_DIRS) {
            const db = document.createElement("button");
            db.className = "mini-btn" + (curDir === dOpt.dir ? " active" : "");
            db.textContent = dOpt.label;
            db.title = "Set dir = " + dOpt.dir;
            db.onclick = () => {
              setDirOnEntry(entry, dOpt.dir);
              renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
            };
            dirStrip.appendChild(db);
          }
        }
        if (entry.kind !== "turf" && entry.kind !== "area") {
          const spacer = document.createElement("span");
          spacer.style.flex = "1";
          dirStrip.appendChild(spacer);
          const rmBtn = document.createElement("button");
          rmBtn.className = "mini-btn danger";
          rmBtn.textContent = "Remove";
          rmBtn.title = "Remove this prefab from tile";
          rmBtn.onclick = () => {
            draftStack.splice(idx, 1);
            draftDirty = true;
            renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
          };
          dirStrip.appendChild(rmBtn);
        }
        if (dirStrip.childNodes.length > 0) {
          editBar.appendChild(dirStrip);
        }

        // Editable var rows
        (entry.vars || []).forEach((v, vIdx) => {
          const vr = document.createElement("div");
          vr.className = "var-edit-row";
          const kSpan = document.createElement("span");
          kSpan.className = "var-key-tag";
          kSpan.textContent = v.key;
          kSpan.title = v.key;
          const eqSpan = document.createElement("span");
          eqSpan.textContent = "=";
          const valInput = document.createElement("input");
          valInput.type = "text";
          valInput.value = v.value;
          valInput.onchange = () => {
            v.value = valInput.value.trim();
            if (v.key === "dir") {
              const parsed = Number.parseInt(v.value, 10);
              if (Number.isFinite(parsed) && entry._preview) {
                entry._preview = { ...entry._preview, dir: parsed };
              }
            } else if (v.key === "icon_state" && entry._preview) {
              entry._preview = { ...entry._preview, icon_state: v.value.replace(/^["']|["']$/g, "") };
            }
            draftDirty = true;
            renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
          };
          const delVarBtn = document.createElement("button");
          delVarBtn.className = "mini-btn danger";
          delVarBtn.textContent = "×";
          delVarBtn.title = "Delete var '" + v.key + "'";
          delVarBtn.onclick = () => {
            entry.vars.splice(vIdx, 1);
            draftDirty = true;
            renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
          };
          vr.appendChild(kSpan);
          vr.appendChild(eqSpan);
          vr.appendChild(valInput);
          vr.appendChild(delVarBtn);
          editBar.appendChild(vr);
        });

        // Add / Set var row
        const addVarRow = document.createElement("div");
        addVarRow.className = "var-add-row";
        const newKey = document.createElement("input");
        newKey.type = "text";
        newKey.placeholder = "var key";
        newKey.style.width = "76px";
        const newVal = document.createElement("input");
        newVal.type = "text";
        newVal.placeholder = 'value (e.g. "Door" or 4)';
        newVal.style.flex = "1";
        const btnAddVar = document.createElement("button");
        btnAddVar.className = "mini-btn";
        btnAddVar.textContent = "+ Var";
        btnAddVar.onclick = () => {
          const k = newKey.value.trim();
          const val = newVal.value.trim();
          if (!isValidDmIdent(k)) {
            showToast("Invalid DM var name: '" + k + "'", "error");
            return;
          }
          if (!val) {
            showToast("Enter a DM literal value for '" + k + "'.", "error");
            return;
          }
          const existing = entry.vars.find((item) => item.key === k);
          if (existing) {
            existing.value = val;
          } else {
            entry.vars.push({ key: k, value: val });
          }
          if (k === "dir") {
            const parsed = Number.parseInt(val, 10);
            if (Number.isFinite(parsed) && entry._preview) {
              entry._preview = { ...entry._preview, dir: parsed };
            }
          }
          draftDirty = true;
          renderTileInspectorDom(x, y, z, keyStr, originalPrefabs);
        };
        newVal.addEventListener("keydown", (ev) => {
          if (ev.key === "Enter") btnAddVar.click();
        });
        addVarRow.appendChild(newKey);
        addVarRow.appendChild(newVal);
        addVarRow.appendChild(btnAddVar);
        editBar.appendChild(addVarRow);

        body.appendChild(editBar);
      }

      card.appendChild(body);
      inspectorBody.appendChild(card);
    });
  }

  function refreshSelectedInspector() {
    if (selectedTile && scene && selectedTile.z === scene.z_level && scene.grid && scene.grid.length > 0 && !draftDirty) {
      resetDraftState();
      showTileInspector(selectedTile.x, selectedTile.y, selectedTile.z);
    }
  }

  function zoomAt(factor, clientX, clientY) {
    if (!scene) return;
    const rect = canvas.getBoundingClientRect();
    const px = clientX !== undefined ? clientX - rect.left : rect.width / 2;
    const py = clientY !== undefined ? clientY - rect.top : rect.height / 2;
    const worldX = (px - rect.width / 2) / cam.tilePx + cam.cx;
    const worldY = cam.cy - (py - rect.height / 2) / cam.tilePx;
    const nextPx = Math.max(3, Math.min(128, cam.tilePx * factor));
    cam.tilePx = nextPx;
    cam.cx = worldX - (px - rect.width / 2) / cam.tilePx;
    cam.cy = worldY + (py - rect.height / 2) / cam.tilePx;
    updateZoomLabel();
    requestRender();
  }

  canvas.addEventListener("wheel", (e) => {
    e.preventDefault();
    const factor = e.deltaY < 0 ? 1.22 : 1 / 1.22;
    zoomAt(factor, e.clientX, e.clientY);
  }, { passive: false });

  canvas.addEventListener("contextmenu", (e) => e.preventDefault());

  canvas.addEventListener("mousedown", (e) => {
    if (!scene) return;
    const isPanGesture = e.button === 1 || e.button === 2 || panTool || spaceDown || e.shiftKey;
    if (isPanGesture) {
      dragging = { startX: e.clientX, startY: e.clientY, origCx: cam.cx, origCy: cam.cy, moved: false };
      canvas.classList.add("dragging");
      return;
    }
    if (e.button === 0) {
      dragging = { startX: e.clientX, startY: e.clientY, origCx: cam.cx, origCy: cam.cy, moved: false, clickInspect: true };
    }
  });

  window.addEventListener("mousemove", (e) => {
    if (dragging) {
      const dx = e.clientX - dragging.startX;
      const dy = e.clientY - dragging.startY;
      if (Math.abs(dx) > 4 || Math.abs(dy) > 4) {
        dragging.moved = true;
        canvas.classList.add("dragging");
      }
      if (dragging.moved) {
        cam.cx = dragging.origCx - dx / cam.tilePx;
        cam.cy = dragging.origCy + dy / cam.tilePx;
        requestRender();
      }
      return;
    }
    if (miniDragging) {
      jumpFromMinimap(e);
      return;
    }
    const tile = screenToTile(e.clientX, e.clientY);
    if (tile?.x !== hoveredTile?.x || tile?.y !== hoveredTile?.y) {
      hoveredTile = tile;
      if (tile && scene) {
        coordHud.textContent = "(" + tile.x + ", " + tile.y + ", " + scene.z_level + ")";
      }
      requestRender();
    }
  });

  window.addEventListener("mouseup", (e) => {
    if (miniDragging) {
      miniDragging = false;
    }
    if (!dragging) return;
    const wasClick = dragging.clickInspect && !dragging.moved;
    dragging = null;
    canvas.classList.remove("dragging");
    if (wasClick) {
      const tile = screenToTile(e.clientX, e.clientY);
      if (tile && scene) {
        selectedTile = { x: tile.x, y: tile.y, z: scene.z_level };
        focusRing = null;
        resetDraftState();
        requestRender();
        if (scene.grid && scene.grid.length > 0) {
          showTileInspector(tile.x, tile.y, scene.z_level);
        } else {
          vscode.postMessage({ type: "inspectTile", x: tile.x, y: tile.y, z: scene.z_level });
        }
      }
    }
  });

  window.addEventListener("keydown", (e) => {
    const tag = document.activeElement?.tagName;
    if (e.code === "Space" && tag !== "INPUT" && tag !== "TEXTAREA") {
      spaceDown = true;
      canvas.classList.add("panning");
    }
  });
  window.addEventListener("keyup", (e) => {
    if (e.code === "Space") {
      spaceDown = false;
      if (!panTool) canvas.classList.remove("panning");
    }
  });

  function jumpFromMinimap(e) {
    if (!scene) return;
    const rect = miniCanvas.getBoundingClientRect();
    const u = Math.max(0, Math.min(1, (e.clientX - rect.left) / rect.width));
    const v = Math.max(0, Math.min(1, (e.clientY - rect.top) / rect.height));
    cam.cx = 1 + u * (scene.width - 1);
    cam.cy = scene.height - v * (scene.height - 1);
    requestRender();
  }
  miniCanvas.addEventListener("mousedown", (e) => {
    miniDragging = true;
    jumpFromMinimap(e);
  });

  // Toolbar controls
  document.getElementById("btnZoomIn").onclick = () => zoomAt(1.35);
  document.getElementById("btnZoomOut").onclick = () => zoomAt(1 / 1.35);
  document.getElementById("btnReset1x").onclick = () => centerAt1x();
  document.getElementById("btnFit").onclick = () => fitMapToView();
  btnPan.onclick = () => {
    panTool = !panTool;
    btnPan.classList.toggle("active", panTool);
    canvas.classList.toggle("panning", panTool);
  };
  btnMinimap.onclick = () => {
    const shown = miniDock.classList.toggle("hidden");
    btnMinimap.classList.toggle("active", !shown);
    requestRender();
  };
  zSelect.onchange = () => {
    vscode.postMessage({ type: "selectZ", z: Number(zSelect.value) });
  };
  document.getElementById("btnTopHotReload").onclick = () => {
    vscode.postMessage({ type: "hotReload" });
  };
  document.getElementById("btnOpenText").onclick = () => {
    vscode.postMessage({ type: "openText" });
  };

  // Layer toggles
  const bindLayer = (el, key) => {
    el.onchange = () => {
      layers[key] = el.checked;
      requestRender();
    };
  };
  bindLayer(chkArea, "area");
  bindLayer(chkTurf, "turf");
  bindLayer(chkObj, "obj");
  bindLayer(chkMob, "mob");
  bindLayer(chkHelper, "helper");
  bindLayer(chkGrid, "grid");

  // Search
  const runSearch = () => {
    const q = searchInput.value.trim();
    btnClearSearch.style.display = q ? "" : "none";
    if (!q) {
      searchHits = [];
      requestRender();
      return;
    }
    vscode.postMessage({ type: "search", query: q });
  };
  document.getElementById("btnSearch").onclick = runSearch;
  btnClearSearch.onclick = () => {
    searchInput.value = "";
    btnClearSearch.style.display = "none";
    searchHits = [];
    requestRender();
    inspectorBody.innerHTML = '<div style="color:var(--muted)">' + fmt("clickHint") + '</div>';
  };
  searchInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") runSearch();
  });

  function decodeBase64Image(b64) {
    return new Promise((resolve) => {
      const img = new Image();
      img.onload = () => resolve(img);
      img.onerror = () => resolve(null);
      img.src = "data:image/png;base64," + b64;
    });
  }

  window.addEventListener("message", async (event) => {
    const msg = event.data;
    if (!msg) return;

    if (msg.type === "scene") {
      activeGen = msg.gen || 0;
      scene = msg.scene;
      scene._sortedKeys = (scene.keys || []).map((k) => sortKeyPrefabs(k.prefabs || []));
      if (!msg.preserveCamera) {
        selectedTile = null;
        resetDraftState();
      }

      dimInfo.textContent = scene.width + "×" + scene.height + " (" + scene.z_levels.length + " z)";
      countInfo.textContent = fmt("counts", { turfs: scene.turfs, objs: scene.objs, mobs: scene.mobs });
      if (scene.dmi_paths && scene.dmi_paths.length > 0) {
        spriteInfo.className = "badge";
        spriteInfo.textContent = fmt("spritesProgress", { loaded: 0, total: scene.dmi_paths.length });
      } else if (!scene.dme_path) {
        spriteInfo.className = "badge warn";
        spriteInfo.textContent = fmt("noDme");
      } else {
        spriteInfo.className = "badge ok";
        spriteInfo.textContent = fmt("spritesReady", { total: 0 });
      }

      zSelect.innerHTML = "";
      for (const z of scene.z_levels || [1]) {
        const opt = document.createElement("option");
        opt.value = String(z);
        opt.textContent = "z=" + z;
        if (z === scene.z_level) opt.selected = true;
        zSelect.appendChild(opt);
      }

      legendBox.innerHTML = "";
      for (const item of scene.legend || []) {
        const el = document.createElement("span");
        el.className = "legend-item";
        el.innerHTML = '<span class="swatch" style="background:' + item.color + '"></span>' + item.label + ' (' + item.count + ')';
        legendBox.appendChild(el);
      }

      if (scene.minimap_png_base64) {
        minimapImg = await decodeBase64Image(scene.minimap_png_base64);
      }

      const targetToFocus = msg.focusTarget || (pendingFocus && (pendingFocus.z || scene.z_level) === scene.z_level ? pendingFocus : null);
      if (targetToFocus) {
        pendingFocus = null;
        applyFocusTarget(targetToFocus);
      } else if (msg.preserveCamera) {
        if (msg.selectTile) {
          selectedTile = { x: msg.selectTile.x, y: msg.selectTile.y, z: scene.z_level };
          resetDraftState();
          showTileInspector(selectedTile.x, selectedTile.y, scene.z_level);
        }
        requestRender();
      } else {
        // Small maps fit nicely on screen; huge maps open centered at 1x on suggested_center!
        if (scene.width <= 48 && scene.height <= 48) {
          fitMapToView();
        } else {
          centerAt1x();
        }
        requestRender();
      }
    } else if (msg.type === "focusTile") {
      if (msg.target) {
        applyFocusTarget(msg.target);
      }
    } else if (msg.type === "dmiBatch") {
      if (msg.gen !== activeGen) return;
      const bundles = msg.bundles || [];
      await Promise.all(bundles.map(async (b) => {
        if (!b.ok || !b.png_base64 || !b.meta) return;
        const img = await decodeBase64Image(b.png_base64);
        if (!img) return;
        const stateMap = new Map();
        for (const st of b.meta.states || []) {
          if (!stateMap.has(st.name)) {
            stateMap.set(st.name, st);
          }
        }
        dmiSheets.set(b.path, { img, meta: b.meta, stateMap });
      }));
      if (msg.loaded >= msg.total) {
        spriteInfo.className = "badge ok";
        spriteInfo.textContent = fmt("spritesReady", { total: dmiSheets.size });
      } else {
        spriteInfo.className = "badge";
        spriteInfo.textContent = fmt("spritesProgress", { loaded: msg.loaded, total: msg.total });
      }
      requestRender();
      refreshSelectedInspector();
    } else if (msg.type === "gagsBatch") {
      if (msg.gen !== activeGen) return;
      await Promise.all((msg.items || []).map(async (it) => {
        const img = await decodeBase64Image(it.png_base64);
        if (img) gagsSprites.set(it.key, img);
      }));
      requestRender();
      refreshSelectedInspector();
    } else if (msg.type === "tile") {
      const t = msg.tile;
      resetDraftState();
      showTileInspector(t.x, t.y, t.z, t);
    } else if (msg.type === "tileSaved") {
      draftSaving = false;
      if (msg.ok) {
        draftDirty = false;
        const r = msg.result || {};
        const kb = typeof r.bytes === "number" ? " (" + (r.bytes / 1024).toFixed(1) + " KiB)" : "";
        showToast("Saved tile (" + msg.x + ", " + msg.y + ", " + msg.z + ")" + kb, "ok");
      } else {
        showToast("Save failed: " + (msg.error || "Unknown error"), "error");
        if (selectedTile) {
          renderTileInspectorDom(
            selectedTile.x,
            selectedTile.y,
            selectedTile.z,
            lastTileDto?.key || "",
            lastTileDto?.prefabs || []
          );
        }
      }
    } else if (msg.type === "toast") {
      showToast(String(msg.text || ""), msg.level === "error" ? "error" : "ok");
    } else if (msg.type === "searchResult") {
      const r = msg.result;
      inspectorBody.innerHTML = "";
      searchHits = r?.matches || [];
      requestRender();
      if (!r) return;
      const head = document.createElement("div");
      head.className = "section-title";
      head.textContent = fmt("searchHeader", { query: r.query, count: r.total_matches });
      inspectorBody.appendChild(head);
      for (const m of r.matches || []) {
        const row = document.createElement("div");
        row.className = "match-row";
        row.textContent = "(" + m.x + "," + m.y + "," + m.z + ") " + m.path;
        row.onclick = () => {
          applyFocusTarget({ x: m.x, y: m.y, z: m.z, label: m.path });
        };
        inspectorBody.appendChild(row);
      }
    } else if (msg.type === "error") {
      inspectorBody.innerHTML = '<div style="color:#f48771">' + fmt("errorPrefix") + msg.message + '</div>';
    }
  });

  resizeCanvas();
  vscode.postMessage({ type: "ready" });
})();
</script>
</body>
</html>`;
}

function escapeHtml(s: string): string {
  return s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
}
