import * as vscode from "vscode";
import * as fs from "fs";
import * as path from "path";
import type { ClientState } from "./lspClient";
import { t } from "./i18n";

export interface DetectedDefinesInfo {
  configured: string[];
  fromDmrunJson: string[];
  autoDetected: string[];
  effective: string[];
}

const KNOWN_CBT_DME_NAMES = new Set([
  "tgstation.dme",
  "novasector.dme",
  "monkestation.dme",
  "beestation.dme",
  "yogstation.dme",
  "fulpstation.dme",
  "skyrat.dme",
  "shiptest.dme",
  "tianguan13.dme",
  "tg13.dme"
]);

const CBT_GUARD_RE =
  /#\s*(?:if\s+!?defined\s*\(\s*CBT\s*\)|ifndef\s+CBT\b|ifdef\s+CBT\b)|-DCBT\b/;

function readHeadUtf8(filePath: string, maxBytes = 65_536): string {
  try {
    if (!fs.existsSync(filePath) || !fs.statSync(filePath).isFile()) {
      return "";
    }
    const buf = fs.readFileSync(filePath);
    return buf.subarray(0, Math.min(buf.length, maxBytes)).toString("utf8");
  } catch {
    return "";
  }
}

/**
 * Detect whether a `.dme` project is a TGStation / SS13-derived codebase that
 * expects `-D CBT` ("Compile By Tool") during compilation and LSP indexing.
 */
export function detectsSs13Cbt(dmePath: string | undefined): boolean {
  if (!dmePath) {
    return false;
  }
  const baseName = path.basename(dmePath).toLowerCase();
  if (KNOWN_CBT_DME_NAMES.has(baseName)) {
    return true;
  }
  const dmeDir = path.dirname(dmePath);
  const probes = [
    dmePath,
    path.join(dmeDir, "code", "_compile_options.dm"),
    path.join(dmeDir, "code", "__DEFINES", "_compile_options.dm"),
    path.join(dmeDir, "code", "__DEFINES", "compile_options.dm"),
    path.join(dmeDir, "tools", "build", "build.ts")
  ];
  for (const probe of probes) {
    const text = readHeadUtf8(probe);
    if (text && CBT_GUARD_RE.test(text)) {
      return true;
    }
  }
  return false;
}

/**
 * Read `"defines"` array from `dmrun.json` alongside the `.dme` if present.
 */
export function readDmrunJsonDefinesList(dmeDir: string): string[] {
  const cfgPath = path.join(dmeDir, "dmrun.json");
  try {
    if (!fs.existsSync(cfgPath)) {
      return [];
    }
    const parsed = JSON.parse(fs.readFileSync(cfgPath, "utf8")) as { defines?: unknown };
    if (!Array.isArray(parsed.defines)) {
      return [];
    }
    return parsed.defines
      .filter((item): item is string => typeof item === "string")
      .map((s) => s.trim())
      .filter(Boolean);
  } catch {
    return [];
  }
}

/**
 * Compute merged preprocessor defines for a DM project:
 * user `dmrun.defines` + `dmrun.json` + automatic SS13 `-D CBT` detection.
 */
export function resolveEffectiveDefines(
  dmePath: string | undefined,
  configuredDefines: readonly string[],
  autoDetectDefines = true
): DetectedDefinesInfo {
  const configured = configuredDefines.map((s) => s.trim()).filter(Boolean);
  const fromDmrunJson = dmePath ? readDmrunJsonDefinesList(path.dirname(dmePath)) : [];
  const seenKeys = new Set<string>();
  const effective: string[] = [];

  const pushUnique = (spec: string) => {
    const key = spec.split("=")[0].trim();
    if (!key || seenKeys.has(key)) {
      return;
    }
    seenKeys.add(key);
    effective.push(spec);
  };

  for (const d of configured) pushUnique(d);
  for (const d of fromDmrunJson) pushUnique(d);

  const autoDetected: string[] = [];
  if (autoDetectDefines && detectsSs13Cbt(dmePath) && !seenKeys.has("CBT")) {
    autoDetected.push("CBT");
    pushUnique("CBT");
  }

  return { configured, fromDmrunJson, autoDetected, effective };
}

export type WebClientTarget = "external" | "simpleBrowser" | "off";

export interface ControlCenterSnapshot {
  primaryDme?: string;
  allDmes: string[];
  defines: DetectedDefinesInfo;
  lspState: ClientState;
  lspDetail: string;
  lspFound: boolean;
  dmrunFound: boolean;
  studioUrl: string;
  serverAdminUrl: string;
  webClientTarget: WebClientTarget;
}

export interface ControlNode {
  kind: "section" | "status" | "action";
  id: string;
  label: string;
  description?: string;
  tooltip?: string;
  icon: string;
  command?: string;
  args?: unknown[];
  children?: ControlNode[];
}

function extractPortTag(rawUrl: string, fallback: string): string {
  try {
    const u = new URL(rawUrl);
    if (u.port) {
      return `:${u.port}`;
    }
    return u.protocol === "https:" ? ":443" : ":80";
  } catch {
    return fallback;
  }
}

export class DmControlCenterProvider implements vscode.TreeDataProvider<ControlNode> {
  private readonly _onDidChangeTreeData = new vscode.EventEmitter<
    ControlNode | undefined | null | void
  >();
  readonly onDidChangeTreeData = this._onDidChangeTreeData.event;

  private readonly getSnapshot: () => ControlCenterSnapshot;

  constructor(getSnapshot: () => ControlCenterSnapshot) {
    this.getSnapshot = getSnapshot;
  }

  refresh(): void {
    this._onDidChangeTreeData.fire();
  }

  getTreeItem(element: ControlNode): vscode.TreeItem {
    const collapsible =
      element.kind === "section"
        ? vscode.TreeItemCollapsibleState.Expanded
        : vscode.TreeItemCollapsibleState.None;
    const item = new vscode.TreeItem(element.label, collapsible);
    item.id = element.id;
    item.description = element.description ?? "";
    item.tooltip = element.tooltip ?? element.label;
    item.iconPath = new vscode.ThemeIcon(element.icon);
    item.contextValue = element.kind;
    if (element.command) {
      item.command = {
        command: element.command,
        title: element.label,
        arguments: element.args
      };
    }
    return item;
  }

  getChildren(element?: ControlNode): ControlNode[] {
    if (element) {
      return element.children ?? [];
    }

    const snap = this.getSnapshot();
    const dmeLabel = snap.primaryDme ? path.basename(snap.primaryDme) : t("panel.noDme");
    const defineDesc =
      snap.defines.effective.length > 0
        ? snap.defines.effective
            .map((d) => (snap.defines.autoDetected.includes(d) ? `${d} (${t("panel.autoTag")})` : d))
            .join(", ")
        : t("panel.none");
    const lspDesc =
      snap.lspState === "running"
        ? t("panel.lspRunning")
        : snap.lspState === "starting"
          ? t("panel.lspStarting")
          : snap.lspFound
            ? t("panel.lspStopped")
            : t("panel.lspMissing");
    const lspIcon =
      snap.lspState === "running"
        ? "pass-filled"
        : snap.lspState === "starting"
          ? "sync~spin"
          : "warning";

    const worldPort = extractPortTag(snap.serverAdminUrl, ":8380");
    const studioPort = extractPortTag(snap.studioUrl, ":8400");
    const browserTag =
      snap.webClientTarget === "simpleBrowser"
        ? t("panel.browserBuiltin")
        : t("panel.browserExternal");

    const actionsSection: ControlNode = {
      kind: "section",
      id: "sec:actions",
      label: t("panel.secActions"),
      icon: "rocket",
      children: [
        {
          kind: "action",
          id: "act:runWorld",
          label: t("panel.actRunWorld"),
          description: snap.primaryDme
            ? `${path.basename(snap.primaryDme)} · ${worldPort}`
            : worldPort,
          tooltip: `${t("panel.actRunWorldTip")}\n${snap.serverAdminUrl}`,
          icon: "play",
          command: "dmrun.runWorld"
        },
        {
          kind: "action",
          id: "act:openWebClient",
          label: t("panel.actOpenWebClient"),
          description: `${worldPort} · ${browserTag}`,
          tooltip: `${t("panel.actOpenWebClientTip")}\n${snap.serverAdminUrl}`,
          icon: "browser",
          command: "dmrun.openWebClient"
        },
        {
          kind: "action",
          id: "act:debugWorld",
          label: t("panel.actDebugWorld"),
          description: `F5 · ${worldPort}`,
          tooltip: `${t("panel.actDebugWorldTip")}\n${snap.serverAdminUrl}`,
          icon: "debug-alt",
          command: "dmrun.debugWorld"
        },
        {
          kind: "action",
          id: "act:hotReload",
          label: t("panel.actHotReload"),
          description: "Ctrl+Alt+R",
          tooltip: `${snap.serverAdminUrl}/admin/reload`,
          icon: "flame",
          command: "dmrun.hotReload"
        },
        {
          kind: "action",
          id: "act:openStudio",
          label: t("panel.actOpenStudio"),
          description: `Ctrl+Alt+S · ${studioPort}`,
          tooltip: snap.studioUrl,
          icon: "globe",
          command: "dmrun.openStudio"
        }
      ]
    };

    const envSection: ControlNode = {
      kind: "section",
      id: "sec:env",
      label: t("panel.secEnv"),
      icon: "tools",
      children: [
        {
          kind: "status",
          id: "env:dme",
          label: t("panel.envDme"),
          description: dmeLabel,
          tooltip: snap.primaryDme ?? t("panel.noDme"),
          icon: "file-code",
          command: "dmrun.selectDme"
        },
        {
          kind: "status",
          id: "env:defines",
          label: t("panel.envDefines"),
          description: defineDesc,
          tooltip: t("panel.envDefinesTip"),
          icon: "symbol-constant",
          command: "dmrun.openSettings"
        },
        {
          kind: "status",
          id: "env:worldPort",
          label: t("panel.envWorldPort"),
          description: worldPort,
          tooltip: `${snap.serverAdminUrl}\n${t("panel.envPortTip")}`,
          icon: "plug",
          command: "dmrun.setWorldPort"
        },
        {
          kind: "status",
          id: "env:studioPort",
          label: t("panel.envStudioPort"),
          description: studioPort,
          tooltip: `${snap.studioUrl}\n${t("panel.envPortTip")}`,
          icon: "plug",
          command: "dmrun.setStudioPort"
        },
        {
          kind: "status",
          id: "env:lsp",
          label: t("panel.envLsp"),
          description: snap.lspDetail ? `${lspDesc} (${snap.lspDetail})` : lspDesc,
          tooltip: snap.lspFound ? t("panel.envLspRestartTip") : t("panel.actSettings"),
          icon: lspIcon,
          command: snap.lspFound ? "dmrun.restartLsp" : "dmrun.openSettings"
        },
        {
          kind: "action",
          id: "act:restartLsp",
          label: t("panel.actRestartLsp"),
          icon: "refresh",
          command: "dmrun.restartLsp"
        },
        {
          kind: "action",
          id: "act:settings",
          label: t("panel.actSettings"),
          icon: "gear",
          command: "dmrun.openSettings"
        }
      ]
    };

    return [actionsSection, envSection];
  }
}
