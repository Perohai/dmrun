import * as vscode from "vscode";
import * as fs from "fs";
import * as path from "path";
import type { DmrunLspClient, LspLocation, ObjectTreeNodeDto } from "./lspClient";
import type { AtelierBridge, FileEntry } from "./dmiBridge";
import { t } from "./i18n";

export interface ObjectTreeItemNode {
  dto: ObjectTreeNodeDto;
  parent?: ObjectTreeItemNode;
}

export class DmObjectTreeProvider implements vscode.TreeDataProvider<ObjectTreeItemNode> {
  private readonly _onDidChangeTreeData = new vscode.EventEmitter<
    ObjectTreeItemNode | undefined | null | void
  >();
  readonly onDidChangeTreeData = this._onDidChangeTreeData.event;

  private includeBuiltins = false;
  private includeInherited = false;
  private filterQuery = "";
  private readonly getClient: () => DmrunLspClient | null;

  constructor(getClient: () => DmrunLspClient | null) {
    this.getClient = getClient;
  }

  get builtinsShown(): boolean {
    return this.includeBuiltins;
  }

  get inheritedShown(): boolean {
    return this.includeInherited;
  }

  get currentFilter(): string {
    return this.filterQuery;
  }

  refresh(): void {
    this._onDidChangeTreeData.fire();
  }

  toggleBuiltins(): boolean {
    this.includeBuiltins = !this.includeBuiltins;
    this.refresh();
    return this.includeBuiltins;
  }

  toggleInherited(): boolean {
    this.includeInherited = !this.includeInherited;
    this.refresh();
    return this.includeInherited;
  }

  setFilter(query: string): void {
    this.filterQuery = query.trim();
    this.refresh();
  }

  getParent(element: ObjectTreeItemNode): ObjectTreeItemNode | undefined {
    return element.parent;
  }

  getTreeItem(element: ObjectTreeItemNode): vscode.TreeItem {
    const dto = element.dto;
    const collapsible = dto.hasChildren
      ? vscode.TreeItemCollapsibleState.Collapsed
      : vscode.TreeItemCollapsibleState.None;

    const label =
      dto.kind === "group" && dto.path === "__globals_procs__"
        ? t("tree.globalProcs")
        : dto.kind === "group" && dto.path === "__globals_vars__"
          ? t("tree.globalVars")
          : dto.kind === "group" && dto.path === "__macros__"
            ? t("tree.macros")
            : dto.kind === "type" && this.filterQuery && dto.path
              ? dto.path
              : dto.label;
    const item = new vscode.TreeItem(label, collapsible);
    item.id = dto.id;
    item.description = dto.detail ?? "";
    item.contextValue = dto.iconInfo ? `${dto.kind}:hasIcon` : dto.kind;

    switch (dto.kind) {
      case "group":
        item.iconPath = new vscode.ThemeIcon("folder-library");
        break;
      case "type":
        item.iconPath = new vscode.ThemeIcon(
          dto.isBuiltin ? "symbol-interface" : "symbol-class"
        );
        break;
      case "proc":
        item.iconPath = new vscode.ThemeIcon(
          dto.isOverride ? "symbol-method" : "symbol-function"
        );
        break;
      case "verb":
        item.iconPath = new vscode.ThemeIcon("symbol-event");
        break;
      case "var":
        item.iconPath = new vscode.ThemeIcon(
          dto.isInherited ? "symbol-property" : "symbol-field"
        );
        break;
      case "macro":
        item.iconPath = new vscode.ThemeIcon("symbol-constant");
        break;
    }

    const tooltipLines: string[] = [];
    if (dto.path) {
      tooltipLines.push(`\`${dto.path}\``);
    }
    if (dto.detail) {
      tooltipLines.push(dto.detail);
    }
    if (dto.iconInfo?.path) {
      tooltipLines.push(
        `Icon: \`${path.basename(dto.iconInfo.path)}\`${dto.iconInfo.state ? ` ("${dto.iconInfo.state}")` : ""}`
      );
    }
    if (tooltipLines.length > 0) {
      item.tooltip = new vscode.MarkdownString(tooltipLines.join("\n\n"));
    }

    if (dto.location) {
      item.command = {
        command: "dmrun.gotoLocation",
        title: t("tree.gotoDef"),
        arguments: [dto.location]
      };
    }

    return item;
  }

  async getChildren(element?: ObjectTreeItemNode): Promise<ObjectTreeItemNode[]> {
    const client = this.getClient();
    if (!client?.isRunning) {
      return [];
    }
    try {
      const parentPath = element?.dto.path ?? "";
      const nodes = await client.objectTree({
        path: parentPath,
        includeBuiltins: this.includeBuiltins,
        includeInherited: this.includeInherited,
        filter: element ? undefined : this.filterQuery || undefined
      });
      return nodes.map((dto) => ({ dto, parent: element }));
    } catch {
      return [];
    }
  }
}

export interface AssetTreeNode {
  kind: "group" | "folder" | "dmi" | "dmm";
  id?: string;
  label: string;
  assetKind?: "dmi" | "dmm";
  relPath?: string;
  fullPath?: string;
  size?: number;
  fileCount?: number;
  children?: AssetTreeNode[];
  autoExpand?: boolean;
}

interface FolderTrie {
  name: string;
  relPath: string;
  folders: Map<string, FolderTrie>;
  files: FileEntry[];
}

/**
 * Organize a flat list of workspace `.dmi` or `.dmm` entries into a collapsible,
 * compact-folder tree (merging single-child wrapper folders like `_maps/map_files`).
 */
export function buildAssetFolderTree(
  entries: readonly FileEntry[],
  rootDir: string,
  fileKind: "dmi" | "dmm",
  autoExpand = false
): AssetTreeNode[] {
  const rootTrie: FolderTrie = {
    name: "",
    relPath: "",
    folders: new Map(),
    files: []
  };

  for (const entry of entries) {
    const normalized = entry.path.replace(/\\/g, "/").replace(/^\/+/, "");
    const parts = normalized.split("/").filter(Boolean);
    if (parts.length === 0) {
      continue;
    }
    let cur = rootTrie;
    for (let i = 0; i < parts.length - 1; i++) {
      const seg = parts[i];
      let next = cur.folders.get(seg);
      if (!next) {
        next = {
          name: seg,
          relPath: cur.relPath ? `${cur.relPath}/${seg}` : seg,
          folders: new Map(),
          files: []
        };
        cur.folders.set(seg, next);
      }
      cur = next;
    }
    cur.files.push({
      path: normalized,
      name: entry.name || parts[parts.length - 1],
      size: entry.size
    });
  }

  const countFiles = (node: FolderTrie): number => {
    let total = node.files.length;
    for (const child of node.folders.values()) {
      total += countFiles(child);
    }
    return total;
  };

  const toNodes = (node: FolderTrie): AssetTreeNode[] => {
    const folderNodes: AssetTreeNode[] = [];
    const sortedFolders = [...node.folders.values()].sort((a, b) =>
      a.name.localeCompare(b.name)
    );
    for (let sub of sortedFolders) {
      // Compact single-child empty wrapper chains (`a` -> `b` becomes `a/b`)
      let label = sub.name;
      while (sub.files.length === 0 && sub.folders.size === 1) {
        const onlyChild = sub.folders.values().next().value as FolderTrie;
        label = `${label}/${onlyChild.name}`;
        sub = onlyChild;
      }
      folderNodes.push({
        kind: "folder",
        id: `${fileKind}:dir:${sub.relPath}`,
        label,
        assetKind: fileKind,
        relPath: sub.relPath,
        fullPath: path.join(rootDir, sub.relPath),
        fileCount: countFiles(sub),
        children: toNodes(sub),
        autoExpand
      });
    }

    const sortedFiles = [...node.files].sort((a, b) => a.name.localeCompare(b.name));
    const fileNodes: AssetTreeNode[] = sortedFiles.map((e) => ({
      kind: fileKind,
      id: `${fileKind}:file:${e.path}`,
      label: e.name,
      assetKind: fileKind,
      relPath: e.path,
      fullPath: path.isAbsolute(e.path) ? e.path : path.join(rootDir, e.path),
      size: e.size
    }));

    return [...folderNodes, ...fileNodes];
  };

  return toNodes(rootTrie);
}

export class DmAssetsTreeProvider implements vscode.TreeDataProvider<AssetTreeNode> {
  private readonly _onDidChangeTreeData = new vscode.EventEmitter<
    AssetTreeNode | undefined | null | void
  >();
  readonly onDidChangeTreeData = this._onDidChangeTreeData.event;

  private filterQuery = "";
  private readonly bridge: AtelierBridge;
  private readonly getWorkspaceRoots: () => string[];

  constructor(bridge: AtelierBridge, getWorkspaceRoots: () => string[]) {
    this.bridge = bridge;
    this.getWorkspaceRoots = getWorkspaceRoots;
  }

  refresh(): void {
    this._onDidChangeTreeData.fire();
  }

  setFilter(query: string): void {
    this.filterQuery = query.trim();
    this.refresh();
  }

  get currentFilter(): string {
    return this.filterQuery;
  }

  getTreeItem(element: AssetTreeNode): vscode.TreeItem {
    if (element.kind === "group") {
      const item = new vscode.TreeItem(
        element.label,
        this.filterQuery
          ? vscode.TreeItemCollapsibleState.Expanded
          : vscode.TreeItemCollapsibleState.Collapsed
      );
      item.id = element.id;
      item.iconPath = new vscode.ThemeIcon(
        element.assetKind === "dmi" ? "file-media" : "map"
      );
      return item;
    }

    if (element.kind === "folder") {
      const item = new vscode.TreeItem(
        element.label,
        element.autoExpand
          ? vscode.TreeItemCollapsibleState.Expanded
          : vscode.TreeItemCollapsibleState.Collapsed
      );
      item.id = element.id;
      item.description =
        typeof element.fileCount === "number" ? String(element.fileCount) : "";
      item.tooltip = element.relPath ?? element.label;
      item.iconPath = new vscode.ThemeIcon("folder");
      item.contextValue = "folder";
      return item;
    }

    const item = new vscode.TreeItem(
      element.label,
      vscode.TreeItemCollapsibleState.None
    );
    item.id = element.id;
    item.description =
      typeof element.size === "number" ? `${(element.size / 1024).toFixed(1)} KB` : "";
    item.tooltip = element.relPath ?? element.fullPath ?? element.label;
    item.contextValue = element.kind;

    if (element.kind === "dmi" && element.fullPath) {
      item.iconPath = new vscode.ThemeIcon("file-media");
      item.command = {
        command: "vscode.openWith",
        title: t("tree.openDmiEditor"),
        arguments: [vscode.Uri.file(element.fullPath), "dmrun.dmiEditor"]
      };
    } else if (element.kind === "dmm" && element.fullPath) {
      item.iconPath = new vscode.ThemeIcon("map");
      item.command = {
        command: "dmrun.previewDmm",
        title: t("tree.previewDmm"),
        arguments: [vscode.Uri.file(element.fullPath)]
      };
    }
    return item;
  }

  async getChildren(element?: AssetTreeNode): Promise<AssetTreeNode[]> {
    if (!element) {
      return [
        { kind: "group", id: "group:dmi", assetKind: "dmi", label: t("tree.dmiGroup") },
        { kind: "group", id: "group:dmm", assetKind: "dmm", label: t("tree.dmmGroup") }
      ];
    }

    if (element.kind === "folder") {
      return element.children ?? [];
    }

    const roots = this.getWorkspaceRoots();
    const root = roots[0];
    if (!root) {
      return [];
    }

    const isDmi = element.assetKind === "dmi" || element.label.includes("DMI");
    let entries: FileEntry[] = [];
    try {
      entries = isDmi
        ? await this.bridge.listDmiFiles(this.filterQuery || undefined)
        : await this.bridge.listDmmFiles(this.filterQuery || undefined);
    } catch {
      entries = [];
    }

    // Fallback: quick local filesystem walk if LSP isn't active yet.
    if (entries.length === 0) {
      entries = scanWorkspaceByExt(root, isDmi ? ".dmi" : ".dmm", this.filterQuery, 5000);
    }

    return buildAssetFolderTree(entries, root, isDmi ? "dmi" : "dmm", Boolean(this.filterQuery));
  }
}

function scanWorkspaceByExt(
  root: string,
  ext: string,
  query: string,
  limit: number
): FileEntry[] {
  const out: FileEntry[] = [];
  const q = query.trim().toLowerCase();
  const skip = new Set([".git", "node_modules", "target", ".dmrun-cache", "dist"]);

  const walk = (dir: string, depth: number) => {
    if (depth > 12 || out.length >= limit) {
      return;
    }
    let items: fs.Dirent[];
    try {
      items = fs.readdirSync(dir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of items) {
      if (out.length >= limit) {
        return;
      }
      if (entry.isDirectory()) {
        if (!skip.has(entry.name)) {
          walk(path.join(dir, entry.name), depth + 1);
        }
      } else if (entry.isFile() && entry.name.toLowerCase().endsWith(ext)) {
        const full = path.join(dir, entry.name);
        const rel = path.relative(root, full).split(path.sep).join("/");
        if (q && !rel.toLowerCase().includes(q)) {
          continue;
        }
        let size = 0;
        try {
          size = fs.statSync(full).size;
        } catch {
          // ignore
        }
        out.push({ path: rel, name: entry.name, size });
      }
    }
  };

  walk(root, 0);
  out.sort((a, b) => a.path.localeCompare(b.path));
  return out;
}

export async function openLspLocation(loc: LspLocation): Promise<void> {
  const uri = vscode.Uri.parse(loc.uri);
  const range = new vscode.Range(
    new vscode.Position(Math.max(0, loc.range.start.line), Math.max(0, loc.range.start.character)),
    new vscode.Position(Math.max(0, loc.range.end.line), Math.max(0, loc.range.end.character))
  );
  await vscode.window.showTextDocument(uri, { selection: range, preview: false });
}
