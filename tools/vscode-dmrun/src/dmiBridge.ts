import { execFile, spawn } from "child_process";
import * as path from "path";
import type { DmrunLspClient } from "./lspClient";

export interface DmiStateDto {
  name: string;
  dirs: number;
  frames: number;
  delays: number[];
  rewind: boolean;
  loop_count: number;
  movement: boolean;
  hotspot?: [number, number] | null;
  first_slot: number;
}

export interface DmiMetaResponse {
  path: string;
  width: number;
  height: number;
  sheet_width: number;
  sheet_height: number;
  cols: number;
  rows: number;
  states: DmiStateDto[];
}

export interface DmiInspectFullResponse {
  meta: DmiMetaResponse;
  png_base64: string;
  size_bytes: number;
}

export interface DmiSaveResult {
  path: string;
  bytes_written: number;
  width: number;
  height: number;
  sheet_width: number;
  sheet_height: number;
  state_count: number;
}

export interface DmmVarDto {
  key: string;
  value: string;
}

export interface DmmPrefabDto {
  path: string;
  kind: string;
  vars: DmmVarDto[];
}

export interface MinimapLegendItem {
  id: string;
  label: string;
  color: string;
  count: number;
}

export interface DmmSummaryResponse {
  path: string;
  z_level: number;
  width: number;
  height: number;
  z_levels: number[];
  total_keys: number;
  areas: number;
  unique_areas: number;
  turfs: number;
  objs: number;
  mobs: number;
  minimap_width: number;
  minimap_height: number;
  scale: number;
  minimap_png_base64: string;
  suggested_center?: [number, number];
  legend: MinimapLegendItem[];
}

export interface DmmTileResponse {
  path: string;
  x: number;
  y: number;
  z: number;
  key?: string | null;
  prefabs: DmmPrefabDto[];
}

export interface DmmSearchMatch {
  x: number;
  y: number;
  z: number;
  path: string;
  kind: string;
  key: string;
}

export interface DmmSearchResponse {
  path: string;
  query: string;
  total_matches: number;
  truncated: boolean;
  matches: DmmSearchMatch[];
}

export interface DmmScenePrefab {
  path: string;
  kind: string;
  name?: string | null;
  icon?: string | null;
  icon_state?: string | null;
  base_icon_state?: string | null;
  dir: number;
  color?: string | null;
  alpha: number;
  layer: number;
  plane: number;
  pixel_x?: number;
  pixel_y?: number;
  pixel_w?: number;
  pixel_z?: number;
  invisibility?: number;
  gags_config?: string | null;
  gags_colors?: string | null;
  vars?: DmmVarDto[];
}

export interface DmmSceneKey {
  key: string;
  prefabs: DmmScenePrefab[];
}

export interface DmmSceneResponse extends DmmSummaryResponse {
  tile_size: number;
  dme_path?: string | null;
  asset_root: string;
  resolved_types: number;
  total_types: number;
  keys: DmmSceneKey[];
  grid: number[];
  dmi_paths: string[];
}

export interface DmiBundleBatchItem {
  path: string;
  ok: boolean;
  meta?: DmiMetaResponse | null;
  png_base64?: string | null;
  error?: string | null;
}

export interface DmiBundleBatchResponse {
  bundles: DmiBundleBatchItem[];
}

export interface SpriteResolveItemRequest {
  icon?: string | null;
  state?: string | null;
  dir?: number;
  frame?: number;
  gags_config?: string | null;
  gags_colors?: string | null;
}

export interface SpriteResolveItemResult {
  ok: boolean;
  width?: number | null;
  height?: number | null;
  png_base64?: string | null;
  error?: string | null;
}

export interface SpriteResolveResponse {
  items: SpriteResolveItemResult[];
}

export interface FileEntry {
  path: string;
  name: string;
  size: number;
}

export interface BridgeDeps {
  getClient: () => DmrunLspClient | null;
  resolveLspBin: () => string | null;
}

function runCliJson<T>(
  bin: string,
  args: string[],
  stdinJson?: unknown,
  timeoutMs = 30_000
): Promise<T> {
  if (stdinJson === undefined) {
    return new Promise<T>((resolve, reject) => {
      execFile(
        bin,
        args,
        { maxBuffer: 64 * 1024 * 1024, timeout: timeoutMs },
        (err, stdout, stderr) => {
          if (err) {
            reject(new Error(stderr?.trim() || err.message));
            return;
          }
          try {
            resolve(JSON.parse(stdout) as T);
          } catch (parseErr) {
            reject(new Error(`Invalid JSON from dmrun-lsp: ${String(parseErr)}`));
          }
        }
      );
    });
  }

  return new Promise<T>((resolve, reject) => {
    const child = spawn(bin, args, { stdio: ["pipe", "pipe", "pipe"], windowsHide: true });
    const chunks: Buffer[] = [];
    const errChunks: Buffer[] = [];
    const timer = setTimeout(() => {
      try {
        child.kill("SIGKILL");
      } catch {
        // ignore
      }
      reject(new Error(`dmrun-lsp timed out after ${timeoutMs}ms`));
    }, timeoutMs);

    child.stdout.on("data", (d: Buffer) => chunks.push(d));
    child.stderr.on("data", (d: Buffer) => errChunks.push(d));
    child.on("error", (err) => {
      clearTimeout(timer);
      reject(err);
    });
    child.on("close", (code) => {
      clearTimeout(timer);
      const out = Buffer.concat(chunks).toString("utf8");
      const errOut = Buffer.concat(errChunks).toString("utf8");
      if (code !== 0) {
        reject(new Error(errOut.trim() || `dmrun-lsp exited with code ${code}`));
        return;
      }
      try {
        resolve(JSON.parse(out) as T);
      } catch (parseErr) {
        reject(new Error(`Invalid JSON from dmrun-lsp: ${String(parseErr)}`));
      }
    });
    child.stdin.write(JSON.stringify(stdinJson));
    child.stdin.end();
  });
}

export class AtelierBridge {
  private readonly deps: BridgeDeps;

  constructor(deps: BridgeDeps) {
    this.deps = deps;
  }

  private requireBin(): string {
    const bin = this.deps.resolveLspBin();
    if (!bin) {
      throw new Error(
        "Could not locate 'dmrun-lsp' binary. Build with `cargo build --release -p dmrun-lsp` or set `dmrun.lspPath`."
      );
    }
    return bin;
  }

  async inspectDmi(filePath: string): Promise<DmiInspectFullResponse> {
    const client = this.deps.getClient();
    if (client?.isRunning) {
      try {
        return await client.customRequest<DmiInspectFullResponse>(
          "dmrun/dmi/inspect",
          { path: filePath },
          undefined,
          20_000
        );
      } catch {
        // Fallback to CLI
      }
    }
    return runCliJson<DmiInspectFullResponse>(this.requireBin(), ["--dmi-inspect", filePath]);
  }

  async saveDmi(
    filePath: string,
    payload: { width: number; height: number; states: DmiStateDto[]; png_base64: string }
  ): Promise<DmiSaveResult> {
    const client = this.deps.getClient();
    if (client?.isRunning) {
      try {
        return await client.customRequest<DmiSaveResult>(
          "dmrun/dmi/save",
          { path: filePath, ...payload },
          undefined,
          30_000
        );
      } catch {
        // Fallback to CLI
      }
    }
    return runCliJson<DmiSaveResult>(this.requireBin(), ["--dmi-save", filePath], payload);
  }

  async createDmi(
    filePath: string,
    payload: { width: number; height: number; initial_state: string; dirs: number; frames: number }
  ): Promise<DmiSaveResult> {
    const client = this.deps.getClient();
    if (client?.isRunning) {
      try {
        return await client.customRequest<DmiSaveResult>(
          "dmrun/dmi/create",
          { path: filePath, ...payload },
          undefined,
          20_000
        );
      } catch {
        // Fallback to CLI
      }
    }
    return runCliJson<DmiSaveResult>(this.requireBin(), ["--dmi-create", filePath], payload);
  }

  async listDmiFiles(query?: string): Promise<FileEntry[]> {
    const client = this.deps.getClient();
    if (client?.isRunning) {
      try {
        const res = await client.customRequest<FileEntry[]>("dmrun/dmi/list", { query, limit: 5000 });
        if (Array.isArray(res)) {
          return res;
        }
      } catch {
        // ignore
      }
    }
    return [];
  }

  async listDmmFiles(query?: string): Promise<FileEntry[]> {
    const client = this.deps.getClient();
    if (client?.isRunning) {
      try {
        const res = await client.customRequest<FileEntry[]>("dmrun/dmm/list", { query, limit: 5000 });
        if (Array.isArray(res)) {
          return res;
        }
      } catch {
        // ignore
      }
    }
    return [];
  }

  async dmmSummary(filePath: string, z = 1): Promise<DmmSummaryResponse> {
    const client = this.deps.getClient();
    if (client?.isRunning) {
      try {
        return await client.customRequest<DmmSummaryResponse>(
          "dmrun/dmm/summary",
          { path: filePath, z },
          undefined,
          30_000
        );
      } catch {
        // Fallback to CLI
      }
    }
    return runCliJson<DmmSummaryResponse>(this.requireBin(), [
      "--dmm-summary",
      filePath,
      String(z)
    ]);
  }

  async dmmTile(filePath: string, x: number, y: number, z = 1): Promise<DmmTileResponse> {
    const client = this.deps.getClient();
    if (client?.isRunning) {
      try {
        return await client.customRequest<DmmTileResponse>(
          "dmrun/dmm/tile",
          { path: filePath, x, y, z },
          undefined,
          15_000
        );
      } catch {
        // Fallback to CLI
      }
    }
    return runCliJson<DmmTileResponse>(this.requireBin(), [
      "--dmm-tile",
      filePath,
      String(x),
      String(y),
      String(z)
    ]);
  }

  async dmmSearch(filePath: string, query: string): Promise<DmmSearchResponse> {
    const client = this.deps.getClient();
    if (client?.isRunning) {
      try {
        return await client.customRequest<DmmSearchResponse>(
          "dmrun/dmm/search",
          { path: filePath, query, limit: 300 },
          undefined,
          20_000
        );
      } catch {
        // Fallback to CLI
      }
    }
    return runCliJson<DmmSearchResponse>(this.requireBin(), ["--dmm-search", filePath, query]);
  }

  async dmmScene(filePath: string, z = 1): Promise<DmmSceneResponse> {
    const client = this.deps.getClient();
    if (client?.isRunning) {
      try {
        return await client.customRequest<DmmSceneResponse>(
          "dmrun/dmm/scene",
          { path: filePath, z },
          undefined,
          45_000
        );
      } catch {
        // Fallback to CLI
      }
    }
    return runCliJson<DmmSceneResponse>(
      this.requireBin(),
      ["--dmm-scene", filePath, String(z)],
      undefined,
      45_000
    );
  }

  async loadDmiBundles(assetRoot: string, paths: string[]): Promise<DmiBundleBatchResponse> {
    if (paths.length === 0) {
      return { bundles: [] };
    }
    const client = this.deps.getClient();
    if (client?.isRunning) {
      try {
        return await client.customRequest<DmiBundleBatchResponse>(
          "dmrun/dmi/bundles",
          { assetRoot, paths },
          undefined,
          30_000
        );
      } catch {
        // Fallback to CLI
      }
    }
    return runCliJson<DmiBundleBatchResponse>(
      this.requireBin(),
      ["--dmi-bundles", assetRoot],
      { paths },
      30_000
    );
  }

  async resolveSprites(
    assetRoot: string,
    items: SpriteResolveItemRequest[]
  ): Promise<SpriteResolveResponse> {
    if (items.length === 0) {
      return { items: [] };
    }
    const client = this.deps.getClient();
    if (client?.isRunning) {
      try {
        return await client.customRequest<SpriteResolveResponse>(
          "dmrun/sprite/resolve",
          { assetRoot, items },
          undefined,
          30_000
        );
      } catch {
        // Fallback to CLI
      }
    }
    return runCliJson<SpriteResolveResponse>(
      this.requireBin(),
      ["--sprite-resolve", assetRoot],
      { items },
      30_000
    );
  }
}

export function workspaceRelativeOrBase(filePath: string, roots: string[]): string {
  for (const root of roots) {
    const rel = path.relative(root, filePath).split(path.sep).join("/");
    if (rel && !rel.startsWith("..") && !path.isAbsolute(rel)) {
      return rel;
    }
  }
  return path.basename(filePath);
}
