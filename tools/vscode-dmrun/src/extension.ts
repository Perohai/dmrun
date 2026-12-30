import * as vscode from "vscode";
import * as fs from "fs";
import * as http from "http";
import * as https from "https";
import * as os from "os";
import * as path from "path";
import {
  ClientState,
  DmmFindPlacementsResponse,
  DmrunLspClient,
  LspCallHierarchyItem,
  LspCodeAction,
  LspCompletionItem,
  LspDiagnostic,
  LspDocumentSymbol,
  LspLocation,
  LspRange,
  PublishDiagnosticsParams,
  TraceLevel
} from "./lspClient";
import { AtelierBridge } from "./dmiBridge";
import { DmiEditorProvider } from "./dmiEditor";
import {
  DmmPreviewHost,
  DmmRegionResponse,
  DmmSaveTilesResponse,
  DmmReadonlyEditorProvider,
  openDmmPreviewPanel
} from "./dmmPreview";
import { CallGraphResponse, openCallGraphPanel } from "./callGraphPanel";
import { DmUnitTestController, DmUnitTestsResponse } from "./testController";
import {
  DmAssetsTreeProvider,
  DmObjectTreeProvider,
  ObjectTreeItemNode,
  openLspLocation
} from "./objectTree";
import {
  DmControlCenterProvider,
  WebClientTarget,
  detectsSs13Cbt,
  resolveEffectiveDefines
} from "./controlCenter";
import { getActiveLocale, t } from "./i18n";
import {
  downloadRuntimeFromGithub,
  downloadToolchainFromGithub,
  expandUserPath,
  formatTerminalCommand,
  formatTerminalCommandWithEnv,
  getVscodePlatformTarget,
  parsePortOrUrlInput,
  resolveBinaryCrossPlatform
} from "./platform";

const DM_SELECTOR: vscode.DocumentFilter = { scheme: "file", language: "dm" };
const DM_EXTENSIONS = new Set([".dm", ".dme", ".dmf", ".dms"]);
const SEMANTIC_TOKEN_TYPES = [
  "type",
  "function",
  "method",
  "property",
  "variable",
  "parameter",
  "macro",
  "keyword"
];
const SEMANTIC_TOKEN_MODIFIERS = ["declaration", "readonly", "defaultLibrary", "static"];

interface HotReloadReport {
  ok?: boolean;
  error?: string;
  procs_reloaded?: number;
  assets_reloaded?: number;
  skin_reloaded?: boolean;
  i18n_reloaded?: boolean;
  reload_ms?: number;
  changed_files?: string[];
  recompiled_procs?: string[];
  warnings?: string[];
  needs_reboot?: string[];
  errors?: string[];
  diagnostics?: Array<{ file?: string; line?: number; column?: number; message?: string }>;
}

interface HttpResponse {
  statusCode: number;
  body: string;
}

let activeClient: DmrunLspClient | null = null;
let semanticTokensChangedEmitter: vscode.EventEmitter<void> | null = null;
let codeLensChangedEmitter: vscode.EventEmitter<void> | null = null;
let refreshDecorationsTimer: NodeJS.Timeout | null = null;

function scheduleEditorDecorationRefresh(delayMs = 80): void {
  if (refreshDecorationsTimer) {
    clearTimeout(refreshDecorationsTimer);
  }
  refreshDecorationsTimer = setTimeout(() => {
    refreshDecorationsTimer = null;
    semanticTokensChangedEmitter?.fire();
    codeLensChangedEmitter?.fire();
  }, delayMs);
}
let outputChannel: vscode.OutputChannel | null = null;
let diagnosticsCollection: vscode.DiagnosticCollection | null = null;
let statusBarItem: vscode.StatusBarItem | null = null;
let lastLspState: ClientState = "stopped";
let lastLspDetail = "";
let controlCenterProvider: DmControlCenterProvider | null = null;
let objectTreeProvider: DmObjectTreeProvider | null = null;
let assetsTreeProvider: DmAssetsTreeProvider | null = null;
let unitTestController: DmUnitTestController | null = null;
let atelierBridge: AtelierBridge | null = null;
let activeExtensionPath: string | undefined;
let activeGlobalStoragePath: string | undefined;
const callHierarchyWeakMap = new WeakMap<vscode.CallHierarchyItem, LspCallHierarchyItem>();
const callHierarchyByKey = new Map<string, LspCallHierarchyItem>();

function callHierarchyKey(uri: string, name: string, line: number, character: number): string {
  return `${uri}|${name}|${line}:${character}`;
}

function toVsCodeCallHierarchyItem(raw: LspCallHierarchyItem): vscode.CallHierarchyItem {
  const item = new vscode.CallHierarchyItem(
    toVsCodeSymbolKind(raw.kind),
    raw.name,
    raw.detail ?? "",
    vscode.Uri.parse(raw.uri),
    toVsCodeRange(raw.range),
    toVsCodeRange(raw.selectionRange)
  );
  item.data = raw.data;
  callHierarchyWeakMap.set(item, raw);
  if (callHierarchyByKey.size > 4000) {
    callHierarchyByKey.clear();
  }
  callHierarchyByKey.set(
    callHierarchyKey(
      raw.uri,
      raw.name,
      raw.selectionRange.start.line,
      raw.selectionRange.start.character
    ),
    raw
  );
  return item;
}

function toLspCallHierarchyItem(item: vscode.CallHierarchyItem): LspCallHierarchyItem {
  const exact = callHierarchyWeakMap.get(item);
  if (exact) {
    return exact;
  }
  const key = callHierarchyKey(
    item.uri.toString(),
    item.name,
    item.selectionRange.start.line,
    item.selectionRange.start.character
  );
  const cached = callHierarchyByKey.get(key);
  if (cached) {
    return cached;
  }
  return {
    name: item.name,
    kind: Number(item.kind) + 1,
    detail: item.detail,
    uri: item.uri.toString(),
    range: fromVsCodeRange(item.range),
    selectionRange: fromVsCodeRange(item.selectionRange),
    data: item.data
  };
}

function fromVsCodeRange(range: vscode.Range): LspRange {
  return {
    start: { line: range.start.line, character: range.start.character },
    end: { line: range.end.line, character: range.end.character }
  };
}

function fromVsCodeDiagnostic(d: vscode.Diagnostic): LspDiagnostic {
  const code =
    typeof d.code === "object" && d.code !== null && "value" in d.code
      ? (d.code as { value: string | number }).value
      : d.code;
  return {
    range: fromVsCodeRange(d.range),
    severity: typeof d.severity === "number" ? Number(d.severity) + 1 : 1,
    source: d.source,
    code,
    message: d.message
  };
}

function toVsCodeCodeAction(raw: LspCodeAction): vscode.CodeAction {
  let kind: vscode.CodeActionKind | undefined;
  if (raw.kind && typeof vscode.CodeActionKind === "function") {
    if (raw.kind === "quickfix" && vscode.CodeActionKind.QuickFix) {
      kind = vscode.CodeActionKind.QuickFix;
    } else if (raw.kind === "refactor.extract" && vscode.CodeActionKind.RefactorExtract) {
      kind = vscode.CodeActionKind.RefactorExtract;
    } else {
      kind = new vscode.CodeActionKind(raw.kind);
    }
  }
  const action = new vscode.CodeAction(raw.title, kind);
  if (raw.isPreferred) {
    action.isPreferred = true;
  }
  if (raw.edit?.changes) {
    const wsEdit = new vscode.WorkspaceEdit();
    for (const [uriStr, edits] of Object.entries(raw.edit.changes)) {
      const uri = vscode.Uri.parse(uriStr);
      for (const te of edits) {
        wsEdit.replace(uri, toVsCodeRange(te.range), te.newText);
      }
    }
    action.edit = wsEdit;
  }
  if (raw.command) {
    action.command = {
      title: raw.command.title,
      command: raw.command.command,
      arguments: raw.command.arguments
    };
  }
  if (Array.isArray(raw.diagnostics) && raw.diagnostics.length > 0) {
    action.diagnostics = raw.diagnostics.map(toVsCodeDiagnostic);
  }
  return action;
}

export async function activate(context: vscode.ExtensionContext): Promise<void> {
  activeExtensionPath = context.extensionPath;
  activeGlobalStoragePath = context.globalStorageUri?.fsPath;
  outputChannel = vscode.window.createOutputChannel("DMRun");
  diagnosticsCollection = vscode.languages.createDiagnosticCollection("dmrun");

  statusBarItem = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
  statusBarItem.command = "dmrun.openStudio";
  updateStatusBar("stopped");
  statusBarItem.show();

  context.subscriptions.push(outputChannel, diagnosticsCollection, statusBarItem);

  // Register Language Feature Providers backed by dmrun-lsp.
  context.subscriptions.push(
    vscode.languages.registerCompletionItemProvider(
      DM_SELECTOR,
      {
        async provideCompletionItems(document, position, token, contextArg) {
          if (!activeClient?.isRunning) {
            return undefined;
          }
          try {
            const list = await activeClient.completionList(
              document.uri.toString(),
              position.line,
              position.character,
              contextArg.triggerCharacter,
              token
            );
            const mapped = list.items.map(toVsCodeCompletionItem);
            return typeof vscode.CompletionList === "function"
              ? new vscode.CompletionList(mapped, list.isIncomplete)
              : mapped;
          } catch (err) {
            logError("completion", err);
            return undefined;
          }
        }
      },
      "/",
      ".",
      ":",
      '"',
      "'"
    ),

    vscode.languages.registerDefinitionProvider(DM_SELECTOR, {
      async provideDefinition(document, position, token) {
        if (!activeClient?.isRunning) {
          return undefined;
        }
        try {
          const res = await activeClient.definition(
            document.uri.toString(),
            position.line,
            position.character,
            token
          );
          if (!res) {
            return undefined;
          }
          return Array.isArray(res) ? res.map(toVsCodeLocation) : toVsCodeLocation(res);
        } catch (err) {
          logError("definition", err);
          return undefined;
        }
      }
    }),

    vscode.languages.registerHoverProvider(DM_SELECTOR, {
      async provideHover(document, position, token) {
        if (!activeClient?.isRunning) {
          return undefined;
        }
        try {
          const res = await activeClient.hover(
            document.uri.toString(),
            position.line,
            position.character,
            token
          );
          if (!res || !res.contents) {
            return undefined;
          }
          const markdownText =
            typeof res.contents === "string" ? res.contents : res.contents.value ?? "";
          if (!markdownText) {
            return undefined;
          }
          const md = new vscode.MarkdownString(markdownText);
          md.isTrusted = true;
          md.supportHtml = true;
          return new vscode.Hover(md, res.range ? toVsCodeRange(res.range) : undefined);
        } catch (err) {
          logError("hover", err);
          return undefined;
        }
      }
    }),

    vscode.languages.registerDocumentSymbolProvider(DM_SELECTOR, {
      async provideDocumentSymbols(document, token) {
        if (!activeClient?.isRunning) {
          return undefined;
        }
        try {
          const syms = await activeClient.documentSymbol(document.uri.toString(), token);
          return syms.map(toVsCodeDocumentSymbol);
        } catch (err) {
          logError("documentSymbol", err);
          return undefined;
        }
      }
    }),

    vscode.languages.registerWorkspaceSymbolProvider({
      async provideWorkspaceSymbols(query, token) {
        if (!activeClient?.isRunning) {
          return undefined;
        }
        try {
          const syms = await activeClient.workspaceSymbol(query, token);
          return syms.map(
            (s) =>
              new vscode.SymbolInformation(
                s.name,
                toVsCodeSymbolKind(s.kind),
                s.containerName ?? "",
                toVsCodeLocation(s.location)
              )
          );
        } catch (err) {
          logError("workspaceSymbol", err);
          return undefined;
        }
      }
    }),

    vscode.languages.registerInlayHintsProvider(DM_SELECTOR, {
      provideInlayHints(document, range) {
        const enabled = getConfig().get<boolean>("enableInlayHints", true);
        if (!enabled) {
          return [];
        }
        return computePreprocessorInlayHints(document, range);
      }
    })
  );

  // Extended LSP feature providers: References, Implementation, TypeDefinition, SignatureHelp, Rename, SemanticTokens, CodeLens, DocumentLink.
  if (typeof vscode.languages.registerReferenceProvider === "function") {
    context.subscriptions.push(
      vscode.languages.registerReferenceProvider(DM_SELECTOR, {
        async provideReferences(document, position, ctx, token) {
          if (!activeClient?.isRunning) {
            return undefined;
          }
          try {
            const locs = await activeClient.references(
              document.uri.toString(),
              position.line,
              position.character,
              ctx.includeDeclaration,
              token
            );
            return locs.map(toVsCodeLocation);
          } catch (err) {
            logError("references", err);
            return undefined;
          }
        }
      })
    );
  }

  if (typeof vscode.languages.registerImplementationProvider === "function") {
    context.subscriptions.push(
      vscode.languages.registerImplementationProvider(DM_SELECTOR, {
        async provideImplementation(document, position, token) {
          if (!activeClient?.isRunning) {
            return undefined;
          }
          try {
            const locs = await activeClient.implementation(
              document.uri.toString(),
              position.line,
              position.character,
              token
            );
            return locs.map(toVsCodeLocation);
          } catch (err) {
            logError("implementation", err);
            return undefined;
          }
        }
      })
    );
  }

  if (typeof vscode.languages.registerTypeDefinitionProvider === "function") {
    context.subscriptions.push(
      vscode.languages.registerTypeDefinitionProvider(DM_SELECTOR, {
        async provideTypeDefinition(document, position, token) {
          if (!activeClient?.isRunning) {
            return undefined;
          }
          try {
            const res = await activeClient.typeDefinition(
              document.uri.toString(),
              position.line,
              position.character,
              token
            );
            if (!res) {
              return undefined;
            }
            return Array.isArray(res) ? res.map(toVsCodeLocation) : toVsCodeLocation(res);
          } catch (err) {
            logError("typeDefinition", err);
            return undefined;
          }
        }
      })
    );
  }

  if (typeof vscode.languages.registerSignatureHelpProvider === "function") {
    context.subscriptions.push(
      vscode.languages.registerSignatureHelpProvider(
        DM_SELECTOR,
        {
          async provideSignatureHelp(document, position, token) {
            if (!activeClient?.isRunning) {
              return undefined;
            }
            try {
              const res = await activeClient.signatureHelp(
                document.uri.toString(),
                position.line,
                position.character,
                token
              );
              if (!res || !Array.isArray(res.signatures) || res.signatures.length === 0) {
                return undefined;
              }
              const help = new vscode.SignatureHelp();
              help.activeSignature = res.activeSignature ?? 0;
              help.activeParameter = res.activeParameter ?? 0;
              help.signatures = res.signatures.map((s) => {
                const doc =
                  typeof s.documentation === "string"
                    ? s.documentation
                    : s.documentation?.value
                      ? new vscode.MarkdownString(s.documentation.value)
                      : undefined;
                const info = new vscode.SignatureInformation(s.label, doc);
                info.parameters = (s.parameters ?? []).map(
                  (p) =>
                    new vscode.ParameterInformation(
                      p.label,
                      typeof p.documentation === "string" ? p.documentation : p.documentation?.value
                    )
                );
                return info;
              });
              return help;
            } catch (err) {
              logError("signatureHelp", err);
              return undefined;
            }
          }
        },
        "(",
        ","
      )
    );
  }

  if (typeof vscode.languages.registerRenameProvider === "function") {
    context.subscriptions.push(
      vscode.languages.registerRenameProvider(DM_SELECTOR, {
        async prepareRename(document, position, token) {
          if (!activeClient?.isRunning) {
            return undefined;
          }
          const res = await activeClient.prepareRename(
            document.uri.toString(),
            position.line,
            position.character,
            token
          );
          if (!res?.range) {
            return undefined;
          }
          return {
            range: toVsCodeRange(res.range),
            placeholder: res.placeholder ?? ""
          };
        },
        async provideRenameEdits(document, position, newName, token) {
          if (!activeClient?.isRunning) {
            return undefined;
          }
          try {
            const res = await activeClient.rename(
              document.uri.toString(),
              position.line,
              position.character,
              newName,
              token
            );
            if (!res?.changes) {
              return undefined;
            }
            const edit = new vscode.WorkspaceEdit();
            for (const [uriStr, edits] of Object.entries(res.changes)) {
              const uri = vscode.Uri.parse(uriStr);
              for (const te of edits) {
                edit.replace(uri, toVsCodeRange(te.range), te.newText);
              }
            }
            return edit;
          } catch (err) {
            logError("rename", err);
            return undefined;
          }
        }
      })
    );
  }

  if (typeof vscode.languages.registerDocumentSemanticTokensProvider === "function") {
    const legend = new vscode.SemanticTokensLegend(SEMANTIC_TOKEN_TYPES, SEMANTIC_TOKEN_MODIFIERS);
    semanticTokensChangedEmitter = new vscode.EventEmitter<void>();
    context.subscriptions.push(semanticTokensChangedEmitter);
    context.subscriptions.push(
      vscode.languages.registerDocumentSemanticTokensProvider(
        DM_SELECTOR,
        {
          onDidChangeSemanticTokens: semanticTokensChangedEmitter.event,
          async provideDocumentSemanticTokens(document, token) {
            if (!activeClient?.isRunning || !getConfig().get<boolean>("enableSemanticTokens", true)) {
              return undefined;
            }
            try {
              const data = await activeClient.semanticTokensFull(document.uri.toString(), token);
              if (data.length === 0) {
                return undefined;
              }
              return new vscode.SemanticTokens(new Uint32Array(data));
            } catch (err) {
              logError("semanticTokens", err);
              return undefined;
            }
          }
        },
        legend
      )
    );
  }

  if (typeof vscode.languages.registerCodeLensProvider === "function") {
    codeLensChangedEmitter = new vscode.EventEmitter<void>();
    context.subscriptions.push(codeLensChangedEmitter);
    context.subscriptions.push(
      vscode.languages.registerCodeLensProvider(DM_SELECTOR, {
        onDidChangeCodeLenses: codeLensChangedEmitter.event,
        async provideCodeLenses(document, token) {
          if (!activeClient?.isRunning || !getConfig().get<boolean>("enableCodeLens", true)) {
            return [];
          }
          try {
            const lenses = await activeClient.codeLens(document.uri.toString(), token);
            return lenses.map(
              (l) =>
                new vscode.CodeLens(
                  toVsCodeRange(l.range),
                  l.command
                    ? {
                        title: l.command.title,
                        command: l.command.command,
                        arguments: l.command.arguments
                      }
                    : undefined
                )
            );
          } catch (err) {
            logError("codeLens", err);
            return [];
          }
        }
      })
    );
  }

  if (typeof vscode.languages.registerDocumentLinkProvider === "function") {
    context.subscriptions.push(
      vscode.languages.registerDocumentLinkProvider(DM_SELECTOR, {
        async provideDocumentLinks(document, token) {
          if (!activeClient?.isRunning) {
            return [];
          }
          try {
            const links = await activeClient.documentLink(document.uri.toString(), token);
            return links.map((l) => {
              const dl = new vscode.DocumentLink(
                toVsCodeRange(l.range),
                l.target ? vscode.Uri.parse(l.target) : undefined
              );
              if (l.tooltip) {
                dl.tooltip = l.tooltip;
              }
              return dl;
            });
          } catch (err) {
            logError("documentLink", err);
            return [];
          }
        }
      })
    );
  }

  if (typeof vscode.languages.registerDocumentFormattingEditProvider === "function") {
    context.subscriptions.push(
      vscode.languages.registerDocumentFormattingEditProvider(DM_SELECTOR, {
        async provideDocumentFormattingEdits(document, options, token) {
          if (!activeClient?.isRunning) {
            return [];
          }
          try {
            const edits = await activeClient.formatDocument(
              document.uri.toString(),
              {
                tabSize: options.tabSize,
                insertSpaces: options.insertSpaces
              },
              token
            );
            return edits.map((te) => vscode.TextEdit.replace(toVsCodeRange(te.range), te.newText));
          } catch (err) {
            logError("formatting", err);
            return [];
          }
        }
      })
    );
  }

  if (typeof vscode.languages.registerDocumentRangeFormattingEditProvider === "function") {
    context.subscriptions.push(
      vscode.languages.registerDocumentRangeFormattingEditProvider(DM_SELECTOR, {
        async provideDocumentRangeFormattingEdits(document, range, options, token) {
          if (!activeClient?.isRunning) {
            return [];
          }
          try {
            const edits = await activeClient.formatRange(
              document.uri.toString(),
              fromVsCodeRange(range),
              {
                tabSize: options.tabSize,
                insertSpaces: options.insertSpaces
              },
              token
            );
            return edits.map((te) => vscode.TextEdit.replace(toVsCodeRange(te.range), te.newText));
          } catch (err) {
            logError("rangeFormatting", err);
            return [];
          }
        }
      })
    );
  }

  if (typeof vscode.languages.registerCodeActionsProvider === "function") {
    const providedKinds =
      typeof vscode.CodeActionKind === "function"
        ? [vscode.CodeActionKind.QuickFix, vscode.CodeActionKind.RefactorExtract].filter(Boolean)
        : undefined;
    context.subscriptions.push(
      vscode.languages.registerCodeActionsProvider(
        DM_SELECTOR,
        {
          async provideCodeActions(document, range, ctx, token) {
            if (!activeClient?.isRunning) {
              return [];
            }
            try {
              const lspDiags = (ctx.diagnostics ?? []).map(fromVsCodeDiagnostic);
              const actions = await activeClient.codeAction(
                document.uri.toString(),
                fromVsCodeRange(range),
                lspDiags,
                token
              );
              return actions.map(toVsCodeCodeAction);
            } catch (err) {
              logError("codeAction", err);
              return [];
            }
          }
        },
        providedKinds && providedKinds.length > 0 ? { providedCodeActionKinds: providedKinds } : undefined
      )
    );
  }

  if (typeof vscode.languages.registerCallHierarchyProvider === "function") {
    context.subscriptions.push(
      vscode.languages.registerCallHierarchyProvider(DM_SELECTOR, {
        async prepareCallHierarchy(document, position, token) {
          if (!activeClient?.isRunning) {
            return undefined;
          }
          try {
            const items = await activeClient.prepareCallHierarchy(
              document.uri.toString(),
              position.line,
              position.character,
              token
            );
            if (!items || items.length === 0) {
              return undefined;
            }
            return items.map(toVsCodeCallHierarchyItem);
          } catch (err) {
            logError("prepareCallHierarchy", err);
            return undefined;
          }
        },
        async provideCallHierarchyIncomingCalls(item, token) {
          if (!activeClient?.isRunning) {
            return [];
          }
          try {
            const calls = await activeClient.incomingCalls(toLspCallHierarchyItem(item), token);
            return calls.map(
              (c) =>
                new vscode.CallHierarchyIncomingCall(
                  toVsCodeCallHierarchyItem(c.from),
                  c.fromRanges.map(toVsCodeRange)
                )
            );
          } catch (err) {
            logError("incomingCalls", err);
            return [];
          }
        },
        async provideCallHierarchyOutgoingCalls(item, token) {
          if (!activeClient?.isRunning) {
            return [];
          }
          try {
            const calls = await activeClient.outgoingCalls(toLspCallHierarchyItem(item), token);
            return calls.map(
              (c) =>
                new vscode.CallHierarchyOutgoingCall(
                  toVsCodeCallHierarchyItem(c.to),
                  c.fromRanges.map(toVsCodeRange)
                )
            );
          } catch (err) {
            logError("outgoingCalls", err);
            return [];
          }
        }
      })
    );
  }

  // Native VS Code Unit Test Explorer Controller (`dmrun/unitTests`)
  unitTestController = new DmUnitTestController({
    discoverUnitTests: async () => {
      if (!activeClient?.isRunning) {
        return null;
      }
      return await activeClient.unitTests<DmUnitTestsResponse>();
    },
    resolveRunConfig: async () => {
      const roots = getWorkspaceRoots();
      const dmePath = resolvePrimaryDme(roots);
      if (!dmePath) {
        return null;
      }
      const dmrunBin = await ensureDmrunBinary();
      if (!dmrunBin) {
        return null;
      }
      const cfg = getConfig();
      const definesInfo = resolveEffectiveDefines(
        dmePath,
        cfg.get<string[]>("defines", []) ?? [],
        cfg.get<boolean>("autoDetectDefines", true)
      );
      return {
        dmrunBin,
        dmePath,
        defines: definesInfo.effective,
        cwd: path.dirname(dmePath)
      };
    },
    startDebugTest: async (testInfo) => {
      const roots = getWorkspaceRoots();
      const dmePath = resolvePrimaryDme(roots);
      if (!dmePath || typeof vscode.debug?.startDebugging !== "function") {
        return;
      }
      const cfg = getConfig();
      const definesInfo = resolveEffectiveDefines(
        dmePath,
        cfg.get<string[]>("defines", []) ?? [],
        cfg.get<boolean>("autoDetectDefines", true)
      );
      const defs = Array.from(new Set([...definesInfo.effective, "UNIT_TESTS"]));
      const folder = vscode.workspace.workspaceFolders?.[0];
      await vscode.debug.startDebugging(folder, {
        type: "dmrun",
        request: "launch",
        name: `DMRun Test: ${testInfo.name}`,
        program: dmePath,
        defines: defs,
        lenient: detectsSs13Cbt(dmePath),
        headless: true,
        fast: true,
        stopOnEntry: true,
        trace: [`${testInfo.type_path}/Run`]
      });
    },
    log: (msg) => log(msg)
  });
  context.subscriptions.push(unitTestController);

  // Atelier Bridge (DMI / DMM via live dmrun-lsp or standalone CLI fallback)
  atelierBridge = new AtelierBridge({
    getClient: () => activeClient,
    resolveLspBin: () => resolveBinary(getConfig().get<string>("lspPath", ""), "dmrun-lsp")
  });

  // Register Native DMI Custom Editor (`*.dmi`) & optional DMM Map Viewer (`*.dmm`)
  if (typeof vscode.window.registerCustomEditorProvider === "function") {
    const dmiProvider = new DmiEditorProvider({
      bridge: atelierBridge,
      getWorkspaceRoots,
      onHotReloadRequested: async (filePath) => {
        await handleHotReload(filePath);
      }
    });
    const dmmViewer = new DmmReadonlyEditorProvider(createDmmPreviewHost(atelierBridge));
    context.subscriptions.push(
      vscode.window.registerCustomEditorProvider(DmiEditorProvider.viewType, dmiProvider, {
        webviewOptions: { retainContextWhenHidden: true },
        supportsMultipleEditorsPerDocument: false
      }),
      vscode.window.registerCustomEditorProvider(DmmReadonlyEditorProvider.viewType, dmmViewer, {
        webviewOptions: { retainContextWhenHidden: true },
        supportsMultipleEditorsPerDocument: true
      })
    );
  }

  // Register DMRun Control Center, DM Object Tree & Workspace Assets sidebar views
  if (typeof vscode.window.createTreeView === "function") {
    controlCenterProvider = new DmControlCenterProvider(() => buildControlCenterSnapshot());
    objectTreeProvider = new DmObjectTreeProvider(() => activeClient);
    assetsTreeProvider = new DmAssetsTreeProvider(atelierBridge, getWorkspaceRoots);
    const controlView = vscode.window.createTreeView("dmrun.controlCenter", {
      treeDataProvider: controlCenterProvider,
      showCollapseAll: false
    });
    const objView = vscode.window.createTreeView("dmrun.objectTree", {
      treeDataProvider: objectTreeProvider,
      showCollapseAll: true
    });
    const assetsView = vscode.window.createTreeView("dmrun.assets", {
      treeDataProvider: assetsTreeProvider,
      showCollapseAll: true
    });
    context.subscriptions.push(controlView, objView, assetsView);
  }

  // Document synchronization hooks.
  context.subscriptions.push(
    vscode.workspace.onDidOpenTextDocument((doc) => {
      if (isDmDocument(doc)) {
        activeClient?.didOpen(doc.uri.toString(), doc.languageId, doc.version, doc.getText());
      }
    }),
    vscode.workspace.onDidChangeTextDocument((event) => {
      if (isDmDocument(event.document) && event.contentChanges.length > 0) {
        activeClient?.didChange(
          event.document.uri.toString(),
          event.document.version,
          event.document.getText()
        );
      }
    }),
    vscode.workspace.onDidSaveTextDocument((doc) => {
      if (isDmDocument(doc)) {
        activeClient?.didSave(doc.uri.toString(), doc.getText());
        objectTreeProvider?.refresh();
        void unitTestController?.refresh();
      }
    }),
    vscode.workspace.onDidCloseTextDocument((doc) => {
      if (isDmDocument(doc)) {
        activeClient?.didClose(doc.uri.toString());
      }
    }),
    vscode.workspace.onDidChangeConfiguration((event) => {
      if (
        event.affectsConfiguration("dmrun.lspPath") ||
        event.affectsConfiguration("dmrun.dmePath") ||
        event.affectsConfiguration("dmrun.defines") ||
        event.affectsConfiguration("dmrun.autoDetectDefines") ||
        event.affectsConfiguration("dmrun.reparseMode") ||
        event.affectsConfiguration("dmrun.validateIconStates") ||
        event.affectsConfiguration("dmrun.engineSourcePeek") ||
        event.affectsConfiguration("dmrun.engineSourcePath") ||
        event.affectsConfiguration("dmrun.trace.server")
      ) {
        controlCenterProvider?.refresh();
        void restartLanguageServer(false);
      } else if (
        event.affectsConfiguration("dmrun.studioUrl") ||
        event.affectsConfiguration("dmrun.serverAdminUrl") ||
        event.affectsConfiguration("dmrun.webClientTarget") ||
        event.affectsConfiguration("dmrun.binPath") ||
        event.affectsConfiguration("dmrun.language")
      ) {
        updateStatusBar(lastLspState, lastLspDetail);
        controlCenterProvider?.refresh();
        objectTreeProvider?.refresh();
        assetsTreeProvider?.refresh();
        if (event.affectsConfiguration("dmrun.language")) {
          void restartLanguageServer(false);
        }
      }
    })
  );

  // Register DAP Debug Adapter Descriptor Factory & Configuration Provider for dmrun-dap.
  context.subscriptions.push(
    vscode.debug.registerDebugAdapterDescriptorFactory("dmrun", {
      createDebugAdapterDescriptor(_session) {
        const dapPath = resolveBinary(getConfig().get<string>("dapPath", ""), "dmrun-dap");
        if (!dapPath) {
          void vscode.window.showErrorMessage(t("dap.notFound"));
          return undefined;
        }
        log(`[dap] launching adapter: ${dapPath}`);
        return new vscode.DebugAdapterExecutable(dapPath, []);
      }
    }),

    vscode.debug.registerDebugConfigurationProvider("dmrun", {
      provideDebugConfigurations(folder) {
        const roots = folder ? [folder.uri.fsPath] : getWorkspaceRoots();
        const dme = resolvePrimaryDme(roots);
        const autoDetect = getConfig().get<boolean>("autoDetectDefines", true);
        const definesInfo = resolveEffectiveDefines(
          dme,
          getConfig().get<string[]>("defines", []) ?? [],
          autoDetect
        );
        const isCbt = detectsSs13Cbt(dme);
        return [
          {
            type: "dmrun",
            request: "launch",
            name: "DMRun: Launch World",
            program: dme ?? "${workspaceFolder}/hello.dme",
            defines: definesInfo.effective,
            lenient: isCbt,
            headless: false,
            httpPort: 8380,
            stopOnEntry: false
          }
        ];
      },

      resolveDebugConfiguration(folder, config) {
        const roots = folder ? [folder.uri.fsPath] : getWorkspaceRoots();
        const autoDetect = getConfig().get<boolean>("autoDetectDefines", true);
        if (!config.type && !config.request && !config.name) {
          const primary = resolvePrimaryDme(roots);
          const definesInfo = resolveEffectiveDefines(
            primary,
            getConfig().get<string[]>("defines", []) ?? [],
            autoDetect
          );
          const isCbt = detectsSs13Cbt(primary);
          config.type = "dmrun";
          config.request = "launch";
          config.name = "DMRun: Launch World";
          config.program = primary ?? "${workspaceFolder}/hello.dme";
          config.defines = definesInfo.effective;
          config.lenient = isCbt;
          config.headless = false;
          config.httpPort = 8380;
        } else if (autoDetect && typeof config.program === "string") {
          const resolvedProg = expandPathVars(config.program, roots[0]);
          const existing = Array.isArray(config.defines)
            ? config.defines.filter((d): d is string => typeof d === "string")
            : [];
          const merged = resolveEffectiveDefines(resolvedProg, existing, true);
          config.defines = merged.effective;
          if (config.lenient === undefined && detectsSs13Cbt(resolvedProg)) {
            config.lenient = true;
          }
        }
        if (!config.dmrunBin) {
          const bin = resolveBinary(getConfig().get<string>("binPath", ""), "dmrun");
          if (bin) {
            config.dmrunBin = bin;
          }
        }
        const cfg = getConfig();
        if (config.jit === undefined) {
          const jitMode = cfg.get<string>("jit", "on");
          if (jitMode === "on") config.jit = true;
          else if (jitMode === "off") config.jit = false;
        }
        if (config.jitThreshold === undefined) {
          const thresh = cfg.get<number>("jitThreshold", 64);
          if (typeof thresh === "number" && Number.isInteger(thresh) && thresh >= 1 && thresh !== 64) {
            config.jitThreshold = thresh;
          }
        }
        const configuredExtraArgs = cfg.get<string[]>("extraRunArgs", []) ?? [];
        if (config.extraArgs === undefined && configuredExtraArgs.length > 0) {
          config.extraArgs = configuredExtraArgs;
        }
        const configuredRunEnv = collectRunEnv(cfg, false);
        if (Object.keys(configuredRunEnv).length > 0) {
          const existingEnv =
            config.env && typeof config.env === "object"
              ? (config.env as Record<string, string>)
              : {};
          config.env = { ...configuredRunEnv, ...existingEnv };
        }
        return config;
      }
    })
  );

  // Register Commands.
  context.subscriptions.push(
    vscode.commands.registerCommand("dmrun.openStudio", () => handleOpenStudio()),
    vscode.commands.registerCommand("dmrun.openWebClient", () => handleOpenWebClient()),
    vscode.commands.registerCommand("dmrun.setWorldPort", () =>
      handleSetPort("serverAdminUrl", "http://127.0.0.1:8380", t("port.worldTitle"))
    ),
    vscode.commands.registerCommand("dmrun.setStudioPort", () =>
      handleSetPort("studioUrl", "http://127.0.0.1:8400", t("port.studioTitle"))
    ),
    vscode.commands.registerCommand("dmrun.downloadRuntime", () => handleDownloadRuntime()),
    vscode.commands.registerCommand("dmrun.hotReload", () => handleHotReload()),
    vscode.commands.registerCommand("dmrun.runWorld", () => handleRunWorld()),
    vscode.commands.registerCommand("dmrun.debugWorld", () => handleDebugWorld()),
    vscode.commands.registerCommand("dmrun.selectDme", () => handleSelectDme()),
    vscode.commands.registerCommand("dmrun.openSettings", () =>
      vscode.commands.executeCommand("workbench.action.openSettings", "dmrun.")
    ),
    vscode.commands.registerCommand("dmrun.controlCenter.refresh", () => {
      controlCenterProvider?.refresh();
    }),
    vscode.commands.registerCommand("dmrun.restartLsp", () => restartLanguageServer(true)),
    vscode.commands.registerCommand("dmrun.gotoLocation", async (loc: unknown) => {
      if (loc && typeof loc === "object" && "uri" in loc && "range" in loc) {
        await openLspLocation(loc as LspLocation);
      }
    }),
    vscode.commands.registerCommand(
      "dmrun.peekImplementations",
      async (uriStr: unknown, line: unknown, col: unknown) => {
        if (!activeClient?.isRunning || typeof uriStr !== "string") {
          return;
        }
        const lineNum = Number(line) || 0;
        const colNum = Number(col) || 0;
        const locs = await activeClient.implementation(uriStr, lineNum, colNum);
        const vsLocs = locs.map(toVsCodeLocation);
        if (vsLocs.length === 1) {
          await vscode.window.showTextDocument(vsLocs[0].uri, {
            selection: vsLocs[0].range,
            preview: false
          });
        } else if (vsLocs.length > 1) {
          await vscode.commands.executeCommand(
            "editor.action.showReferences",
            vscode.Uri.parse(uriStr),
            new vscode.Position(lineNum, colNum),
            vsLocs
          );
        }
      }
    ),
    vscode.commands.registerCommand("dmrun.objectTree.refresh", () => {
      objectTreeProvider?.refresh();
    }),
    vscode.commands.registerCommand("dmrun.objectTree.toggleBuiltins", () => {
      if (!objectTreeProvider) return;
      const shown = objectTreeProvider.toggleBuiltins();
      void vscode.window.showInformationMessage(
        t("tree.builtinsMsg", { state: t(shown ? "tree.shown" : "tree.hidden") })
      );
    }),
    vscode.commands.registerCommand("dmrun.objectTree.toggleInherited", () => {
      if (!objectTreeProvider) return;
      const shown = objectTreeProvider.toggleInherited();
      void vscode.window.showInformationMessage(
        t("tree.inheritedMsg", { state: t(shown ? "tree.shown" : "tree.hidden") })
      );
    }),
    vscode.commands.registerCommand("dmrun.objectTree.filter", async () => {
      if (!objectTreeProvider) return;
      const val = await vscode.window.showInputBox({
        title: t("tree.filterTitle"),
        prompt: t("tree.filterPrompt"),
        value: objectTreeProvider.currentFilter
      });
      if (val !== undefined) {
        objectTreeProvider.setFilter(val);
      }
    }),
    vscode.commands.registerCommand("dmrun.objectTree.openIcon", async (node: unknown) => {
      const item = node as ObjectTreeItemNode | undefined;
      const iconPath = item?.dto?.iconInfo?.path;
      if (iconPath && fs.existsSync(iconPath)) {
        await vscode.commands.executeCommand(
          "vscode.openWith",
          vscode.Uri.file(iconPath),
          DmiEditorProvider.viewType
        );
      }
    }),
    vscode.commands.registerCommand("dmrun.objectTree.revealCurrent", async () => {
      const editor = vscode.window.activeTextEditor;
      if (!editor || !activeClient?.isRunning || !objectTreeProvider) {
        return;
      }
      const info = await activeClient.typeAtPosition(
        editor.document.uri.toString(),
        editor.selection.active.line
      );
      if (info?.typePath) {
        objectTreeProvider.setFilter(info.typePath);
      } else {
        void vscode.window.showInformationMessage(t("tree.notInType"));
      }
    }),
    vscode.commands.registerCommand("dmrun.assets.refresh", () => {
      assetsTreeProvider?.refresh();
    }),
    vscode.commands.registerCommand("dmrun.assets.filter", async () => {
      if (!assetsTreeProvider) return;
      const val = await vscode.window.showInputBox({
        title: t("tree.assetsFilterTitle"),
        prompt: t("tree.assetsFilterPrompt"),
        value: assetsTreeProvider.currentFilter
      });
      if (val !== undefined) {
        assetsTreeProvider.setFilter(val);
      }
    }),
    vscode.commands.registerCommand("dmrun.createDmi", (folderUri?: unknown) =>
      handleCreateDmi(folderUri)
    ),
    vscode.commands.registerCommand("dmrun.previewDmm", (uriArg?: unknown) =>
      handlePreviewDmm(uriArg)
    ),
    vscode.commands.registerCommand("dmrun.showCallGraph", () => handleShowCallGraph()),
    vscode.commands.registerCommand("dmrun.findDmmPlacements", (typePathArg?: unknown) =>
      handleFindDmmPlacements(typePathArg)
    ),
    vscode.commands.registerCommand("dmrun.unitTests.refresh", () => {
      void unitTestController?.refresh();
    }),
    vscode.commands.registerCommand("dmrun.downloadToolchain", () => handleDownloadToolchain())
  );

  // Start dmrun-lsp automatically on activation.
  await startLanguageServer(false);
}

export async function deactivate(): Promise<void> {
  if (activeClient) {
    const client = activeClient;
    activeClient = null;
    await client.stop();
  }
}

// ---------------------------------------------------------------------------
// Language Server Lifecycle
// ---------------------------------------------------------------------------

async function startLanguageServer(interactive: boolean): Promise<void> {
  const cfg = getConfig();
  const lspPath = resolveBinary(cfg.get<string>("lspPath", ""), "dmrun-lsp");
  if (!lspPath) {
    updateStatusBar("stopped", t("lsp.notFoundShort"));
    const msg = t("lsp.notFound");
    log(`[lsp] ${msg}`);
    if (interactive) {
      const downloadBtn = t("toolchain.downloadBtn");
      const locateBtn = t("toolchain.selectBtn");
      const pick = await vscode.window.showWarningMessage(msg, downloadBtn, locateBtn);
      if (pick === downloadBtn) {
        await handleDownloadToolchain();
      } else if (pick === locateBtn) {
        await handleLocateLspBinary();
      }
    }
    return;
  }

  const roots = getWorkspaceRoots();
  const primaryRoot = roots[0];
  const configuredDme = expandPathVars(cfg.get<string>("dmePath", ""), primaryRoot);
  const effectiveDme = configuredDme || resolvePrimaryDme(roots);
  const autoDetectDefines = cfg.get<boolean>("autoDetectDefines", true);
  const definesInfo = resolveEffectiveDefines(
    effectiveDme,
    cfg.get<string[]>("defines", []) ?? [],
    autoDetectDefines
  );
  const configuredDefines = definesInfo.effective;
  const reparseMode = cfg.get<"onType" | "onSave">("reparseMode", "onType") ?? "onType";
  const validateIconStates = cfg.get<boolean>("validateIconStates", true);
  const engineSourcePeek =
    cfg.get<"hoverAndGoto" | "gotoOnly" | "off">("engineSourcePeek", "hoverAndGoto") ??
    "hoverAndGoto";
  const engineSourcePath = expandPathVars(cfg.get<string>("engineSourcePath", ""), primaryRoot);
  const locale = getActiveLocale();
  const traceLevel = cfg.get<TraceLevel>("trace.server", "off") ?? "off";

  const workspaceFolders = (vscode.workspace.workspaceFolders ?? []).map((f) => ({
    uri: f.uri.toString(),
    name: f.name
  }));

  const client = new DmrunLspClient({
    command: lspPath,
    workspaceRoot: primaryRoot,
    workspaceFolders,
    dmePath: configuredDme || undefined,
    defines: configuredDefines,
    reparseMode,
    validateIconStates,
    engineSourcePeek,
    engineSourcePath: engineSourcePath || undefined,
    locale,
    traceLevel,
    onLog: (line) => log(line),
    onDiagnostics: (params) => {
      applyDiagnostics(params);
      scheduleEditorDecorationRefresh(120);
    },
    onStateChange: (state, detail) => {
      updateStatusBar(state, detail);
      controlCenterProvider?.refresh();
      if (state === "running") {
        objectTreeProvider?.refresh();
        assetsTreeProvider?.refresh();
        void unitTestController?.refresh();
        scheduleEditorDecorationRefresh(50);
      }
    }
  });

  activeClient = client;

  try {
    await client.start();
    // Sync any already-open DM documents right after initialize/initialized.
    for (const doc of vscode.workspace.textDocuments) {
      if (isDmDocument(doc)) {
        client.didOpen(doc.uri.toString(), doc.languageId, doc.version, doc.getText());
      }
    }
    scheduleEditorDecorationRefresh(50);
    if (interactive) {
      void vscode.window.showInformationMessage(
        t("lsp.started", {
          name: client.info?.name ?? "dmrun-lsp",
          version: client.info?.version ?? ""
        }).trim()
      );
    }
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    log(`[lsp] failed to start: ${msg}`);
    updateStatusBar("error", msg);
    if (interactive) {
      void vscode.window.showErrorMessage(t("lsp.startFailed", { error: msg }));
    }
  }
}

async function restartLanguageServer(interactive: boolean): Promise<void> {
  diagnosticsCollection?.clear();
  if (activeClient) {
    const prev = activeClient;
    activeClient = null;
    await prev.stop();
  }
  await startLanguageServer(interactive);
}

// ---------------------------------------------------------------------------
// Command Handlers
// ---------------------------------------------------------------------------

async function handleOpenStudio(): Promise<void> {
  const studioUrl = normalizeBaseUrl(getConfig().get<string>("studioUrl", "http://127.0.0.1:8400"));
  const reachable = await probeUrl(studioUrl, 1200);
  if (reachable) {
    await vscode.env.openExternal(vscode.Uri.parse(studioUrl));
    return;
  }

  const launchBtn = t("studio.launchBtn");
  const openAnywayBtn = t("studio.openAnywayBtn");
  const choice = await vscode.window.showInformationMessage(
    t("studio.notResponding", { url: studioUrl }),
    launchBtn,
    openAnywayBtn
  );

  if (choice === openAnywayBtn) {
    await vscode.env.openExternal(vscode.Uri.parse(studioUrl));
    return;
  }

  if (choice === launchBtn) {
    const dmrunBin = await ensureDmrunBinary();
    if (!dmrunBin) {
      return;
    }
    const parsed = safeParseUrl(studioUrl);
    const args = parsed?.port ? ["studio", "--http", parsed.port] : ["studio"];
    const bundledWeb = path.join(path.dirname(dmrunBin), "web");
    if (fs.existsSync(path.join(bundledWeb, "index.html"))) {
      args.push("--web", bundledWeb);
    }
    const term = getOrCreateTerminal("DMRun Studio", getWorkspaceRoots()[0]);
    term.show(false);
    term.sendText(formatTerminalCommand(dmrunBin, args, process.platform, vscode.env?.shell), true);
    void waitForServerAndOpenBrowser(studioUrl, "DMRun Studio", "external");
  }
}

async function handleHotReload(explicitFsPath?: string): Promise<void> {
  const cfg = getConfig();
  const baseUrl = normalizeBaseUrl(
    cfg.get<string>("serverAdminUrl", "http://127.0.0.1:8380")
  );
  const token = (cfg.get<string>("adminToken", "") ?? "").trim();
  const editor = vscode.window.activeTextEditor;

  let relTarget: string | null = null;
  if (explicitFsPath) {
    relTarget = computeGameRelativePath(explicitFsPath);
  } else if (editor && editor.document.uri.scheme === "file") {
    const fsPath = editor.document.fileName;
    if (editor.document.isDirty) {
      await editor.document.save();
    }
    relTarget = computeGameRelativePath(fsPath);
  }

  const headers: Record<string, string> = {};
  if (token) {
    headers["Authorization"] = `Bearer ${token}`;
  }

  const endpoint = `${baseUrl}/admin/reload`;
  log(`[hot-reload] POST ${endpoint}${relTarget ? ` (path=${relTarget})` : " (full scan)"}`);

  try {
    let resp = await httpRequest(
      "POST",
      endpoint,
      relTarget ? JSON.stringify({ paths: [relTarget] }) : undefined,
      headers,
      15_000
    );

    let report = tryParseJson<HotReloadReport>(resp.body);

    // If the active file path is outside the running server's game root (e.g. symlink sandbox),
    // retry cleanly with a full server scan.
    if (
      relTarget &&
      report &&
      Array.isArray(report.errors) &&
      report.errors.some(
        (e) =>
          e.includes("invalid game-relative path") || e.includes("untracked reload path")
      )
    ) {
      log("[hot-reload] targeted path not tracked by server; retrying with full scan");
      resp = await httpRequest("POST", endpoint, undefined, headers, 15_000);
      report = tryParseJson<HotReloadReport>(resp.body);
    }

    if (resp.statusCode === 403) {
      void vscode.window.showErrorMessage(t("reload.forbidden"));
      return;
    }

    if (resp.statusCode === 404) {
      void vscode.window.showWarningMessage(t("reload.unavailable"));
      return;
    }

    if (!report) {
      void vscode.window.showErrorMessage(
        t("reload.httpFailed", { status: resp.statusCode, body: resp.body.slice(0, 200) })
      );
      return;
    }

    const ms =
      typeof report.reload_ms === "number" ? `${report.reload_ms.toFixed(1)} ms` : "n/a";
    const procs = report.procs_reloaded ?? 0;
    const assets = report.assets_reloaded ?? 0;
    const errors = report.errors ?? [];
    const warnings = report.warnings ?? [];
    const needsReboot = report.needs_reboot ?? [];

    log(
      `[hot-reload] ok=${Boolean(report.ok)} procs=${procs} assets=${assets} latency=${ms}`
    );
    if (report.recompiled_procs?.length) {
      log(`[hot-reload] recompiled procs: ${report.recompiled_procs.join(", ")}`);
    }
    for (const w of warnings) {
      log(`[hot-reload warn] ${w}`);
    }
    for (const nr of needsReboot) {
      log(`[hot-reload reboot-needed] ${nr}`);
    }
    for (const e of errors) {
      log(`[hot-reload error] ${e}`);
    }

    if (report.ok === false || errors.length > 0) {
      outputChannel?.show(true);
      void vscode.window.showErrorMessage(
        t("reload.failed", { ms, error: errors[0] ?? report.error ?? "DMRun" })
      );
      return;
    }

    const parts = [t("reload.procs", { count: procs })];
    if (assets > 0) {
      parts.push(t("reload.assets", { count: assets }));
    }
    if (report.skin_reloaded) {
      parts.push(t("reload.skin"));
    }
    const suffix =
      needsReboot.length > 0 ? t("reload.rebootSuffix", { count: needsReboot.length }) : "";
    void vscode.window.showInformationMessage(
      t("reload.success", { summary: parts.join(", "), ms, suffix })
    );
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    log(`[hot-reload] request error: ${msg}`);
    void vscode.window.showErrorMessage(t("reload.unreachable", { endpoint, error: msg }));
  }
}

async function handleRunWorld(): Promise<void> {
  const targetDme = await pickTargetDme(t("run.pickDme"));
  if (!targetDme) {
    return;
  }

  const dmrunBin = await ensureDmrunBinary();
  if (!dmrunBin) {
    return;
  }

  const extraArgs: string[] = ["run", targetDme, "--lenient", "--hot-reload"];
  const cfg = getConfig();
  const definesInfo = resolveEffectiveDefines(
    targetDme,
    cfg.get<string[]>("defines", []) ?? [],
    cfg.get<boolean>("autoDetectDefines", true)
  );
  for (const def of definesInfo.effective) {
    extraArgs.push("-D", def);
  }

  const worldUrl = normalizeBaseUrl(cfg.get<string>("serverAdminUrl", "http://127.0.0.1:8380"));
  const adminUrl = safeParseUrl(worldUrl);
  if (adminUrl?.port) {
    extraArgs.push("--http", adminUrl.port);
  }
  const userExtraArgs = cfg.get<string[]>("extraRunArgs", []) ?? [];
  for (const arg of userExtraArgs) {
    if (typeof arg === "string" && arg.trim()) {
      extraArgs.push(arg);
    }
  }
  const runEnv = collectRunEnv(cfg, true);

  const term = getOrCreateTerminal("DMRun Server", path.dirname(targetDme));
  term.show(false);
  const cmdLine = formatTerminalCommandWithEnv(
    dmrunBin,
    extraArgs,
    runEnv,
    process.platform,
    vscode.env?.shell
  );
  term.sendText(cmdLine, true);

  const browserTarget = getWebClientTarget();
  if (browserTarget !== "off") {
    void waitForServerAndOpenBrowser(worldUrl, path.basename(targetDme), browserTarget);
  }
}

function getWebClientTarget(): WebClientTarget {
  const raw = getConfig().get<string>("webClientTarget", "external");
  if (raw === "simpleBrowser" || raw === "off" || raw === "external") {
    return raw;
  }
  return "external";
}

async function handleOpenWebClient(): Promise<void> {
  const worldUrl = normalizeBaseUrl(
    getConfig().get<string>("serverAdminUrl", "http://127.0.0.1:8380")
  );
  const target = getWebClientTarget() === "simpleBrowser" ? "simpleBrowser" : "external";
  const reachable = await probeUrl(worldUrl, 1000);
  if (reachable) {
    await openUrlInBrowser(worldUrl, target);
    return;
  }

  const launchBtn = t("webClient.launchBtn");
  const openAnywayBtn = t("webClient.openAnywayBtn");
  const choice = await vscode.window.showInformationMessage(
    t("webClient.notResponding", { url: worldUrl }),
    launchBtn,
    openAnywayBtn
  );
  if (choice === launchBtn) {
    await handleRunWorld();
  } else if (choice === openAnywayBtn) {
    await openUrlInBrowser(worldUrl, target);
  }
}

async function openUrlInBrowser(
  url: string,
  target: "external" | "simpleBrowser"
): Promise<void> {
  if (target === "simpleBrowser") {
    try {
      await vscode.commands.executeCommand("simpleBrowser.show", url);
      return;
    } catch {
      // fall back to external browser if simpleBrowser is unavailable
    }
  }
  await vscode.env.openExternal(vscode.Uri.parse(url));
}

async function waitForServerAndOpenBrowser(
  url: string,
  label: string,
  target: "external" | "simpleBrowser"
): Promise<void> {
  const poll = async (token?: { isCancellationRequested?: boolean }): Promise<boolean> => {
    const deadline = Date.now() + 90_000;
    while (Date.now() < deadline) {
      if (token?.isCancellationRequested) {
        return false;
      }
      if (await probeUrl(url, 800)) {
        return true;
      }
      await new Promise((resolve) => setTimeout(resolve, 500));
    }
    return false;
  };

  const ready =
    typeof vscode.window.withProgress === "function"
      ? await vscode.window.withProgress(
          {
            location: vscode.ProgressLocation?.Notification ?? 15,
            title: t("webClient.waiting", { label, url }),
            cancellable: true
          },
          (_progress, token) => poll(token)
        )
      : await poll();

  if (ready) {
    await openUrlInBrowser(url, target);
  }
}

async function handleSetPort(
  settingKey: "serverAdminUrl" | "studioUrl",
  defaultUrl: string,
  title: string
): Promise<void> {
  const cfg = getConfig();
  const currentUrl = normalizeBaseUrl(cfg.get<string>(settingKey, defaultUrl));
  const parsed = safeParseUrl(currentUrl);
  const initialValue = parsed?.port || currentUrl;

  const raw = await vscode.window.showInputBox({
    title,
    prompt: t("port.prompt", { current: currentUrl }),
    value: initialValue
  });
  if (raw === undefined) {
    return;
  }
  const nextUrl = parsePortOrUrlInput(raw, currentUrl);
  if (!nextUrl) {
    void vscode.window.showErrorMessage(t("port.invalid"));
    return;
  }
  if (typeof cfg.update === "function") {
    const hasWorkspace = (vscode.workspace.workspaceFolders?.length ?? 0) > 0;
    await cfg.update(
      settingKey,
      nextUrl,
      hasWorkspace
        ? (vscode.ConfigurationTarget?.Workspace ?? false)
        : (vscode.ConfigurationTarget?.Global ?? true)
    );
  }
  updateStatusBar(lastLspState, lastLspDetail);
  controlCenterProvider?.refresh();
  void vscode.window.showInformationMessage(t("port.updated", { url: nextUrl }));
}

async function ensureDmrunBinary(): Promise<string | null> {
  const existing = resolveBinary(getConfig().get<string>("binPath", ""), "dmrun");
  if (existing) {
    return existing;
  }
  const downloadBtn = t("runtime.downloadBtn");
  const locateBtn = t("toolchain.selectBtn");
  const pick = await vscode.window.showWarningMessage(t("bin.notFound"), downloadBtn, locateBtn);
  if (pick === downloadBtn) {
    return await handleDownloadRuntime();
  }
  if (pick === locateBtn) {
    return await handleLocateDmrunBinary();
  }
  return null;
}

async function handleDownloadRuntime(): Promise<string | null> {
  const target = getVscodePlatformTarget();
  if (!target) {
    void vscode.window.showWarningMessage(
      t("runtime.unsupported", { platform: `${process.platform}-${process.arch}` })
    );
    return null;
  }
  const storageDir =
    activeGlobalStoragePath ?? path.join(os.homedir(), ".dmrun", "vscode-toolchain");
  const repo = getConfig().get<string>("toolchainRepo", "sernseek/dmrun") || "sernseek/dmrun";

  const runDownload = async (report?: (msg: string) => void) =>
    downloadRuntimeFromGithub({
      storageDir,
      repo,
      onProgress: (m) => {
        log(`[runtime] ${m}`);
        report?.(m);
      }
    });

  try {
    const res =
      typeof vscode.window.withProgress === "function"
        ? await vscode.window.withProgress(
            {
              location: vscode.ProgressLocation?.Notification ?? 15,
              title: t("runtime.downloading", { platform: target }),
              cancellable: false
            },
            (progress) => runDownload((message) => progress.report({ message }))
          )
        : await runDownload();

    log(`[runtime] installed ${res.binPath} (${res.tag})`);
    controlCenterProvider?.refresh();
    void vscode.window.showInformationMessage(t("runtime.downloaded", { file: res.binPath }));
    return res.binPath;
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    log(`[runtime] download failed: ${msg}`);
    void vscode.window.showErrorMessage(t("runtime.downloadFailed", { error: msg }));
    return null;
  }
}

async function handleLocateDmrunBinary(): Promise<string | null> {
  const filters: Record<string, string[]> | undefined =
    process.platform === "win32" ? { Executable: ["exe"] } : undefined;
  const picked = await vscode.window.showOpenDialog({
    canSelectMany: false,
    filters,
    openLabel: "dmrun"
  });
  const selected = picked?.[0]?.fsPath;
  if (!selected) {
    return null;
  }
  const cfg = getConfig();
  if (typeof cfg.update === "function") {
    await cfg.update("binPath", selected, vscode.ConfigurationTarget?.Global ?? true);
  }
  controlCenterProvider?.refresh();
  return selected;
}

async function handleDebugWorld(): Promise<void> {
  const targetDme = await pickTargetDme(t("run.pickDme"));
  if (!targetDme) {
    return;
  }
  const cfg = getConfig();
  const definesInfo = resolveEffectiveDefines(
    targetDme,
    cfg.get<string[]>("defines", []) ?? [],
    cfg.get<boolean>("autoDetectDefines", true)
  );
  const folder = vscode.workspace.workspaceFolders?.[0];
  const adminUrl = safeParseUrl(cfg.get<string>("serverAdminUrl", "http://127.0.0.1:8380"));
  const httpPort = adminUrl?.port ? Number(adminUrl.port) || 8380 : 8380;

  if (typeof vscode.debug.startDebugging === "function") {
    await vscode.debug.startDebugging(folder, {
      type: "dmrun",
      request: "launch",
      name: `DMRun: Debug ${path.basename(targetDme)}`,
      program: targetDme,
      defines: definesInfo.effective,
      lenient: true,
      headless: false,
      httpPort,
      stopOnEntry: false
    });
  }
}

async function handleSelectDme(): Promise<void> {
  const roots = getWorkspaceRoots();
  const dmes = discoverWorkspaceDmes(roots);
  if (dmes.length === 0) {
    void vscode.window.showWarningMessage(t("run.noDme"));
    return;
  }
  const picked = await vscode.window.showQuickPick(
    dmes.map((p) => ({
      label: path.basename(p),
      description: path.dirname(p),
      detail: p
    })),
    { placeHolder: t("dme.selectPlaceholder") }
  );
  if (!picked?.detail) {
    return;
  }
  const cfg = getConfig();
  if (typeof cfg.update === "function") {
    const rel = roots[0] ? path.relative(roots[0], picked.detail) : picked.detail;
    const value =
      rel && !rel.startsWith("..") && !path.isAbsolute(rel)
        ? `\${workspaceFolder}/${rel.split(path.sep).join("/")}`
        : picked.detail;
    await cfg.update("dmePath", value, vscode.ConfigurationTarget?.Workspace ?? false);
  }
  controlCenterProvider?.refresh();
  await restartLanguageServer(true);
}

async function pickTargetDme(placeHolder: string): Promise<string | undefined> {
  const roots = getWorkspaceRoots();
  const configured = expandPathVars(getConfig().get<string>("dmePath", ""), roots[0]);
  if (configured && fs.existsSync(configured)) {
    return configured;
  }
  const dmes = discoverWorkspaceDmes(roots);
  if (dmes.length === 0) {
    void vscode.window.showWarningMessage(t("run.noDme"));
    return undefined;
  }
  if (dmes.length === 1) {
    return dmes[0];
  }
  const picked = await vscode.window.showQuickPick(
    dmes.map((p) => ({
      label: path.basename(p),
      description: path.dirname(p),
      detail: p
    })),
    { placeHolder }
  );
  return picked?.detail;
}

function resolvePrimaryDme(roots: string[]): string | undefined {
  const configured = expandPathVars(getConfig().get<string>("dmePath", ""), roots[0]);
  if (configured && fs.existsSync(configured)) {
    return configured;
  }
  return discoverWorkspaceDmes(roots)[0];
}

function buildControlCenterSnapshot() {
  const cfg = getConfig();
  const roots = getWorkspaceRoots();
  const allDmes = discoverWorkspaceDmes(roots);
  const primaryDme = resolvePrimaryDme(roots);
  const defines = resolveEffectiveDefines(
    primaryDme,
    cfg.get<string[]>("defines", []) ?? [],
    cfg.get<boolean>("autoDetectDefines", true)
  );
  const lspFound = Boolean(resolveBinary(cfg.get<string>("lspPath", ""), "dmrun-lsp"));
  const dmrunFound = Boolean(resolveBinary(cfg.get<string>("binPath", ""), "dmrun"));
  return {
    primaryDme,
    allDmes,
    defines,
    lspState: lastLspState,
    lspDetail: lastLspDetail,
    lspFound,
    dmrunFound,
    studioUrl: normalizeBaseUrl(cfg.get<string>("studioUrl", "http://127.0.0.1:8400")),
    serverAdminUrl: normalizeBaseUrl(cfg.get<string>("serverAdminUrl", "http://127.0.0.1:8380")),
    webClientTarget: getWebClientTarget()
  };
}

async function handleCreateDmi(folderUri?: unknown): Promise<void> {
  if (!atelierBridge) {
    return;
  }
  const roots = getWorkspaceRoots();
  let baseDir = roots[0] ?? os.homedir();
  if (folderUri && typeof folderUri === "object" && "fsPath" in folderUri) {
    const p = String((folderUri as { fsPath: string }).fsPath);
    if (fs.existsSync(p)) {
      baseDir = fs.statSync(p).isDirectory() ? p : path.dirname(p);
    }
  }

  const dest = await vscode.window.showSaveDialog({
    defaultUri: vscode.Uri.file(path.join(baseDir, "new_icon.dmi")),
    filters: { "BYOND DMI": ["dmi"] },
    saveLabel: t("dmi.createLabel")
  });
  if (!dest) {
    return;
  }

  const customLabel = t("dmi.dimCustomLabel");
  const dimPick = await vscode.window.showQuickPick(
    [
      { label: "32×32", description: t("dmi.dim32Desc") },
      { label: "64×64", description: t("dmi.dim64Desc") },
      { label: "16×16", description: t("dmi.dim16Desc") },
      { label: "48×48", description: t("dmi.dim48Desc") },
      { label: customLabel, description: t("dmi.dimCustomDesc") }
    ],
    { placeHolder: t("dmi.pickDims") }
  );
  if (!dimPick) {
    return;
  }

  let width = 32;
  let height = 32;
  if (dimPick.label === customLabel) {
    const raw = await vscode.window.showInputBox({
      title: t("dmi.dimCustomTitle"),
      prompt: t("dmi.dimCustomPrompt"),
      value: "32x32"
    });
    if (!raw) {
      return;
    }
    const m = /^(\d+)\s*[x×,]\s*(\d+)$/i.exec(raw.trim());
    if (!m) {
      void vscode.window.showErrorMessage(t("dmi.dimInvalid"));
      return;
    }
    width = Math.max(1, Math.min(512, Number(m[1])));
    height = Math.max(1, Math.min(512, Number(m[2])));
  } else {
    const [w, h] = dimPick.label.split("×").map(Number);
    width = w || 32;
    height = h || 32;
  }

  const initialState =
    (await vscode.window.showInputBox({
      title: t("dmi.stateTitle"),
      prompt: t("dmi.statePrompt"),
      value: "idle"
    })) ?? "idle";

  const dirsPick = await vscode.window.showQuickPick(
    [
      { label: "1", description: t("dmi.dir1Desc") },
      { label: "4", description: t("dmi.dir4Desc") },
      { label: "8", description: t("dmi.dir8Desc") }
    ],
    { placeHolder: t("dmi.pickDirs") }
  );
  const dirs = Number(dirsPick?.label ?? "1") || 1;

  try {
    await atelierBridge.createDmi(dest.fsPath, {
      width,
      height,
      initial_state: initialState,
      dirs,
      frames: 1
    });
    assetsTreeProvider?.refresh();
    await vscode.commands.executeCommand("vscode.openWith", dest, DmiEditorProvider.viewType);
  } catch (err) {
    void vscode.window.showErrorMessage(
      t("dmi.createFailed", { error: err instanceof Error ? err.message : String(err) })
    );
  }
}

function createDmmPreviewHost(bridge: AtelierBridge): DmmPreviewHost {
  return {
    bridge,
    getLspClient: () => activeClient,
    readRegion: async (filePath, x, y, z, width = 1, height = 1) => {
      if (!activeClient?.isRunning) {
        throw new Error("dmrun-lsp is not running");
      }
      return await activeClient.dmmRegion<DmmRegionResponse>(filePath, x, y, z, width, height);
    },
    saveTileEdits: async (filePath, sha256, edits, pruneUnusedKeys = true) => {
      if (!activeClient?.isRunning) {
        throw new Error("dmrun-lsp is not running");
      }
      return await activeClient.dmmSave<DmmSaveTilesResponse>(
        filePath,
        sha256,
        edits,
        pruneUnusedKeys
      );
    },
    onHotReload: async () => {
      await handleHotReload();
    },
    onGotoTypePath: async (typePath: string) => {
      if (!activeClient?.isRunning) {
        return;
      }
      const syms = await activeClient.workspaceSymbol(typePath);
      const exact = syms.find((s) => s.name === typePath) ?? syms[0];
      if (exact?.location) {
        await openLspLocation(exact.location);
      } else {
        void vscode.window.showInformationMessage(t("dmm.noDef", { path: typePath }));
      }
    },
    onOpenDmiFile: async (assetRoot: string, relIconPath: string) => {
      const fullPath = path.isAbsolute(relIconPath)
        ? relIconPath
        : path.join(assetRoot, relIconPath);
      if (fs.existsSync(fullPath)) {
        await vscode.commands.executeCommand(
          "vscode.openWith",
          vscode.Uri.file(fullPath),
          DmiEditorProvider.viewType
        );
      }
    }
  };
}

async function handleShowCallGraph(): Promise<void> {
  if (!activeClient?.isRunning) {
    void vscode.window.showWarningMessage(t("lsp.notFound"));
    return;
  }
  const editor = vscode.window.activeTextEditor;
  if (!editor || !isDmDocument(editor.document)) {
    void vscode.window.showInformationMessage(
      "DMRun: Open a .dm file and place the cursor on a proc to view its Call & Signal Graph."
    );
    return;
  }
  const uri = editor.document.uri.toString();
  const line = editor.selection.active.line;
  const character = editor.selection.active.character;
  const roots = getWorkspaceRoots();
  const primaryDme = resolvePrimaryDme(roots);
  const baseDir = primaryDme ? path.dirname(primaryDme) : roots[0] ?? path.dirname(editor.document.fileName);

  await openCallGraphPanel(
    async (depth) => {
      if (!activeClient?.isRunning) {
        return null;
      }
      const graph = await activeClient.callGraph<CallGraphResponse>(uri, line, character, depth);
      return graph && graph.nodes && graph.nodes.length > 0 ? graph : null;
    },
    async (file, line1, col1) => {
      const absPath = path.isAbsolute(file) ? file : path.join(baseDir, file);
      const targetUri = vscode.Uri.file(absPath);
      const ln0 = Math.max(0, (line1 || 1) - 1);
      const col0 = Math.max(0, (col1 || 1) - 1);
      const pos = new vscode.Position(ln0, col0);
      await vscode.window.showTextDocument(targetUri, {
        selection: new vscode.Range(pos, pos),
        preview: false
      });
    }
  );
}

async function handleFindDmmPlacements(typePathArg?: unknown): Promise<void> {
  if (!activeClient?.isRunning || !atelierBridge) {
    void vscode.window.showWarningMessage(t("lsp.notFound"));
    return;
  }

  let typePath = typeof typePathArg === "string" ? typePathArg.trim() : "";
  if (!typePath) {
    const editor = vscode.window.activeTextEditor;
    if (editor && isDmDocument(editor.document)) {
      const info = await activeClient.typeAtPosition(
        editor.document.uri.toString(),
        editor.selection.active.line
      );
      if (info?.typePath) {
        typePath = info.typePath;
      }
    }
  }
  if (!typePath) {
    const entered = await vscode.window.showInputBox({
      title: "Find in .dmm Maps",
      prompt: "Enter a DM atom type path (e.g. /obj/machinery/power/apc)",
      value: "/obj/"
    });
    if (!entered?.trim()) {
      return;
    }
    typePath = entered.trim();
  }

  const res: DmmFindPlacementsResponse | null =
    typeof vscode.window.withProgress === "function"
      ? await vscode.window.withProgress(
          {
            location: vscode.ProgressLocation?.Notification ?? 15,
            title: `Scanning .dmm maps for ${typePath}...`,
            cancellable: false
          },
          () => activeClient!.findDmmPlacements(typePath, true, 200)
        )
      : await activeClient.findDmmPlacements(typePath, true, 200);

  if (!res || res.placements.length === 0) {
    void vscode.window.showInformationMessage(
      `DMRun: No .dmm map placements found for ${typePath}.`
    );
    return;
  }

  let chosen = res.placements[0];
  if (res.placements.length > 1) {
    const picked = await vscode.window.showQuickPick(
      res.placements.map((p) => ({
        label: `$(map) ${p.map_path}`,
        description: `(${p.x}, ${p.y}, z=${p.z}) — ${p.count_in_map} in map`,
        detail: p.exact_path,
        placement: p
      })),
      {
        placeHolder: `${res.total_placements} placement(s) across ${res.total_maps_matched} map(s) for ${res.type_path}${res.truncated ? " (showing first 200)" : ""}`
      }
    );
    if (!picked) {
      return;
    }
    chosen = picked.placement;
  }

  await openDmmPreviewPanel(
    vscode.Uri.file(chosen.abs_path),
    createDmmPreviewHost(atelierBridge),
    {
      focusTarget: {
        x: chosen.x,
        y: chosen.y,
        z: chosen.z,
        label: chosen.exact_path
      }
    }
  );
}

async function handlePreviewDmm(uriArg?: unknown): Promise<void> {
  if (!atelierBridge) {
    return;
  }
  let targetUri: vscode.Uri | undefined;
  if (uriArg && typeof uriArg === "object" && "fsPath" in uriArg) {
    targetUri = uriArg as vscode.Uri;
  } else if (vscode.window.activeTextEditor?.document.fileName.toLowerCase().endsWith(".dmm")) {
    targetUri = vscode.window.activeTextEditor.document.uri;
  } else {
    const picked = await vscode.window.showOpenDialog({
      canSelectMany: false,
      filters: { "BYOND DMM": ["dmm"] },
      openLabel: t("dmm.openLabel")
    });
    targetUri = picked?.[0];
  }
  if (!targetUri) {
    return;
  }

  await openDmmPreviewPanel(targetUri, createDmmPreviewHost(atelierBridge));
}

async function handleDownloadToolchain(): Promise<void> {
  const target = getVscodePlatformTarget();
  if (!target) {
    void vscode.window.showWarningMessage(
      t("toolchain.unsupported", { platform: `${process.platform}-${process.arch}` })
    );
    return;
  }
  const storageDir =
    activeGlobalStoragePath ?? path.join(os.homedir(), ".dmrun", "vscode-toolchain");
  const repo = getConfig().get<string>("toolchainRepo", "sernseek/dmrun") || "sernseek/dmrun";

  const runDownload = async (report?: (msg: string) => void) =>
    downloadToolchainFromGithub({
      storageDir,
      repo,
      onProgress: (m) => {
        log(`[toolchain] ${m}`);
        report?.(m);
      }
    });

  try {
    const res =
      typeof vscode.window.withProgress === "function"
        ? await vscode.window.withProgress(
            {
              location: vscode.ProgressLocation?.Notification ?? 15,
              title: t("toolchain.downloading", { platform: target }),
              cancellable: false
            },
            (progress) => runDownload((message) => progress.report({ message }))
          )
        : await runDownload();

    log(`[toolchain] installed ${res.files.join(", ")} (${res.tag})`);
    void vscode.window.showInformationMessage(t("toolchain.downloaded", { dir: res.binDir }));
    await restartLanguageServer(true);
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    log(`[toolchain] download failed: ${msg}`);
    void vscode.window.showErrorMessage(t("toolchain.downloadFailed", { error: msg }));
  }
}

async function handleLocateLspBinary(): Promise<void> {
  const filters: Record<string, string[]> | undefined =
    process.platform === "win32" ? { Executable: ["exe"] } : undefined;
  const picked = await vscode.window.showOpenDialog({
    canSelectMany: false,
    filters,
    openLabel: "dmrun-lsp"
  });
  const selected = picked?.[0]?.fsPath;
  if (!selected) {
    return;
  }
  const cfg = getConfig();
  if (typeof cfg.update === "function") {
    await cfg.update("lspPath", selected, vscode.ConfigurationTarget?.Global ?? true);
  }
  await restartLanguageServer(true);
}

// ---------------------------------------------------------------------------
// LSP <-> VS Code Mapping Helpers
// ---------------------------------------------------------------------------

function applyDiagnostics(params: PublishDiagnosticsParams): void {
  if (!diagnosticsCollection) {
    return;
  }
  const uri = vscode.Uri.parse(params.uri);
  const converted = params.diagnostics.map(toVsCodeDiagnostic);
  diagnosticsCollection.set(uri, converted);
}

function toVsCodeRange(range: LspRange): vscode.Range {
  return new vscode.Range(
    new vscode.Position(Math.max(0, range.start.line), Math.max(0, range.start.character)),
    new vscode.Position(Math.max(0, range.end.line), Math.max(0, range.end.character))
  );
}

function toVsCodeLocation(loc: LspLocation): vscode.Location {
  return new vscode.Location(vscode.Uri.parse(loc.uri), toVsCodeRange(loc.range));
}

function toVsCodeDiagnostic(d: LspDiagnostic): vscode.Diagnostic {
  const severity =
    typeof d.severity === "number" && d.severity >= 1 && d.severity <= 4
      ? ((d.severity - 1) as vscode.DiagnosticSeverity)
      : vscode.DiagnosticSeverity.Error;
  const diag = new vscode.Diagnostic(toVsCodeRange(d.range), d.message, severity);
  diag.source = d.source ?? "dmrun-lang";
  if (d.code !== undefined) {
    diag.code = d.code;
  }
  if (Array.isArray(d.relatedInformation) && d.relatedInformation.length > 0) {
    diag.relatedInformation = d.relatedInformation.map(
      (ri) => new vscode.DiagnosticRelatedInformation(toVsCodeLocation(ri.location), ri.message)
    );
  }
  return diag;
}

function toVsCodeCompletionItem(item: LspCompletionItem): vscode.CompletionItem {
  const kind =
    typeof item.kind === "number" && item.kind >= 1
      ? ((item.kind - 1) as vscode.CompletionItemKind)
      : undefined;
  const ci = new vscode.CompletionItem(item.label, kind);
  if (item.detail) {
    ci.detail = item.detail;
  }
  if (item.documentation) {
    ci.documentation =
      typeof item.documentation === "string"
        ? item.documentation
        : new vscode.MarkdownString(item.documentation.value);
  }
  if (item.insertText) {
    ci.insertText = item.insertText;
  }
  if (item.sortText) {
    ci.sortText = item.sortText;
  }
  if (item.filterText) {
    ci.filterText = item.filterText;
  }
  return ci;
}

function toVsCodeSymbolKind(lspKind: number): vscode.SymbolKind {
  return (Math.max(0, lspKind - 1) as vscode.SymbolKind);
}

function toVsCodeDocumentSymbol(sym: LspDocumentSymbol): vscode.DocumentSymbol {
  const range = toVsCodeRange(sym.range);
  let selRange = toVsCodeRange(sym.selectionRange);
  // VS Code requires selectionRange to be strictly contained within range.
  if (
    selRange.start.line < range.start.line ||
    selRange.end.line > range.end.line ||
    (selRange.start.line === range.start.line && selRange.start.character < range.start.character) ||
    (selRange.end.line === range.end.line && selRange.end.character > range.end.character)
  ) {
    selRange = range;
  }
  const out = new vscode.DocumentSymbol(
    sym.name,
    sym.detail ?? "",
    toVsCodeSymbolKind(sym.kind),
    range,
    selRange
  );
  if (Array.isArray(sym.children) && sym.children.length > 0) {
    out.children = sym.children.map(toVsCodeDocumentSymbol);
  }
  return out;
}

function computePreprocessorInlayHints(
  document: vscode.TextDocument,
  range: vscode.Range
): vscode.InlayHint[] {
  const hints: vscode.InlayHint[] = [];
  const stack: string[] = [];
  const maxLine = Math.min(document.lineCount - 1, range.end.line);

  for (let lineNum = 0; lineNum <= maxLine; lineNum++) {
    const text = document.lineAt(lineNum).text;
    const trimmed = text.trim();
    const ifMatch = /^#\s*(ifdef|ifndef|if)\s+(.+)$/.exec(trimmed);
    if (ifMatch) {
      const directive = ifMatch[1];
      const cond = ifMatch[2].replace(/\/\/.*$/, "").trim();
      stack.push(directive === "ifndef" ? `!${cond}` : cond);
      continue;
    }
    if (/^#\s*endif\b/.test(trimmed)) {
      const cond = stack.pop();
      if (cond && lineNum >= range.start.line && !trimmed.includes("//")) {
        const hint = new vscode.InlayHint(
          new vscode.Position(lineNum, text.length),
          ` // ${cond}`,
          vscode.InlayHintKind.Type
        );
        hint.paddingLeft = true;
        hints.push(hint);
      }
    }
  }
  return hints;
}

// ---------------------------------------------------------------------------
// Workspace, Binary & Network Utilities
// ---------------------------------------------------------------------------

function getConfig(): vscode.WorkspaceConfiguration {
  return vscode.workspace.getConfiguration("dmrun");
}

function getWorkspaceRoots(): string[] {
  return (vscode.workspace.workspaceFolders ?? []).map((f) => f.uri.fsPath);
}

function isDmDocument(doc: vscode.TextDocument): boolean {
  if (doc.uri.scheme !== "file") {
    return false;
  }
  if (doc.languageId === "dm") {
    return true;
  }
  return DM_EXTENSIONS.has(path.extname(doc.fileName).toLowerCase());
}

function expandPathVars(raw: string, workspaceRoot?: string): string {
  return expandUserPath(raw, workspaceRoot);
}

export function resolveBinary(configuredPath: string, binName: string): string | null {
  return resolveBinaryCrossPlatform({
    configuredPath,
    binName,
    workspaceRoots: getWorkspaceRoots(),
    extensionPath: activeExtensionPath,
    globalStoragePath: activeGlobalStoragePath
  });
}

function discoverWorkspaceDmes(roots: string[]): string[] {
  const found: string[] = [];
  const seen = new Set<string>();

  const addIfDme = (dir: string) => {
    try {
      for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        if (entry.isFile() && entry.name.toLowerCase().endsWith(".dme")) {
          const full = path.join(dir, entry.name);
          if (!seen.has(full)) {
            seen.add(full);
            found.push(full);
          }
        }
      }
    } catch {
      // ignore unreadable directories
    }
  };

  for (const root of roots) {
    addIfDme(root);
    const helloDir = path.join(root, "examples", "hello");
    if (found.length === 0 && fs.existsSync(helloDir)) {
      addIfDme(helloDir);
    }
  }

  found.sort((a, b) => {
    const aTg = path.basename(a).toLowerCase() === "tgstation.dme" ? 0 : 1;
    const bTg = path.basename(b).toLowerCase() === "tgstation.dme" ? 0 : 1;
    return aTg - bTg || a.localeCompare(b);
  });

  return found;
}

function computeGameRelativePath(filePath: string): string | null {
  // Walk upwards up to 6 directories to find the nearest .dme game root.
  let dir = path.dirname(filePath);
  for (let depth = 0; depth < 6; depth++) {
    try {
      const entries = fs.readdirSync(dir);
      if (entries.some((name) => name.toLowerCase().endsWith(".dme"))) {
        const rel = path.relative(dir, filePath).split(path.sep).join("/");
        if (rel && !rel.startsWith("..")) {
          return rel;
        }
        break;
      }
    } catch {
      break;
    }
    const parent = path.dirname(dir);
    if (parent === dir) {
      break;
    }
    dir = parent;
  }

  // Fallback to workspace folder relative path.
  for (const root of getWorkspaceRoots()) {
    const rel = path.relative(root, filePath).split(path.sep).join("/");
    if (rel && !rel.startsWith("..") && !path.isAbsolute(rel)) {
      return rel;
    }
  }
  return null;
}

function updateStatusBar(state: ClientState, detail?: string): void {
  lastLspState = state;
  lastLspDetail = detail ?? "";
  if (!statusBarItem) {
    return;
  }
  const studioUrl = normalizeBaseUrl(getConfig().get<string>("studioUrl", "http://127.0.0.1:8400"));
  const adminUrl = normalizeBaseUrl(
    getConfig().get<string>("serverAdminUrl", "http://127.0.0.1:8380")
  );
  const icon =
    state === "running"
      ? "$(rocket)"
      : state === "starting"
        ? "$(sync~spin)"
        : state === "error"
          ? "$(warning)"
          : "$(rocket)";
  statusBarItem.text = `${icon} ${t("status.title")}`;
  const lspSummary = detail ? `${state} (${detail})` : state;
  statusBarItem.tooltip = t("status.tooltip", { studioUrl, lspSummary, adminUrl });
}

function collectRunEnv(
  cfg: vscode.WorkspaceConfiguration,
  includeJitDefaults: boolean
): Record<string, string> {
  const env: Record<string, string> = {};
  if (includeJitDefaults) {
    const jitMode = cfg.get<string>("jit", "on");
    if (jitMode === "on") {
      env.DMRUN_JIT = "1";
    } else if (jitMode === "off") {
      env.DMRUN_JIT = "0";
    }
    const jitThreshold = cfg.get<number>("jitThreshold", 64);
    if (
      typeof jitThreshold === "number" &&
      Number.isInteger(jitThreshold) &&
      jitThreshold >= 1 &&
      jitThreshold !== 64
    ) {
      env.DMRUN_JIT_THRESHOLD = String(jitThreshold);
    }
  }
  const rawEnv = cfg.get<Record<string, unknown>>("runEnv", {});
  if (rawEnv && typeof rawEnv === "object") {
    for (const [k, v] of Object.entries(rawEnv)) {
      if (typeof v === "string" || typeof v === "number" || typeof v === "boolean") {
        env[k] = String(v);
      }
    }
  }
  return env;
}

function getOrCreateTerminal(name: string, cwd?: string): vscode.Terminal {
  const existing = vscode.window.terminals.find((t) => t.name === name);
  if (existing) {
    return existing;
  }
  return vscode.window.createTerminal({ name, cwd });
}

function normalizeBaseUrl(url: string): string {
  return url.trim().replace(/\/+$/, "") || "http://127.0.0.1:8400";
}

function safeParseUrl(raw: string): URL | null {
  try {
    return new URL(raw);
  } catch {
    return null;
  }
}

function tryParseJson<T>(raw: string): T | null {
  try {
    return JSON.parse(raw) as T;
  } catch {
    return null;
  }
}

async function probeUrl(baseUrl: string, timeoutMs: number): Promise<boolean> {
  try {
    const res = await httpRequest("GET", `${baseUrl}/`, undefined, {}, timeoutMs);
    return res.statusCode > 0 && res.statusCode < 500;
  } catch {
    return false;
  }
}

function httpRequest(
  method: "GET" | "POST",
  rawUrl: string,
  body?: string,
  extraHeaders: Record<string, string> = {},
  timeoutMs = 10_000
): Promise<HttpResponse> {
  return new Promise<HttpResponse>((resolve, reject) => {
    const parsed = new URL(rawUrl);
    const transport = parsed.protocol === "https:" ? https : http;
    const headers: Record<string, string | number> = { ...extraHeaders };
    let bodyBuf: Buffer | undefined;
    if (body !== undefined) {
      bodyBuf = Buffer.from(body, "utf8");
      headers["Content-Type"] = "application/json; charset=utf-8";
      headers["Content-Length"] = bodyBuf.length;
    }

    const req = transport.request(
      {
        protocol: parsed.protocol,
        hostname: parsed.hostname,
        port: parsed.port || (parsed.protocol === "https:" ? 443 : 80),
        path: `${parsed.pathname}${parsed.search}`,
        method,
        headers,
        timeout: timeoutMs
      },
      (res) => {
        const chunks: Buffer[] = [];
        res.on("data", (chunk: Buffer) => chunks.push(chunk));
        res.on("end", () => {
          resolve({
            statusCode: res.statusCode ?? 0,
            body: Buffer.concat(chunks).toString("utf8")
          });
        });
      }
    );

    req.on("timeout", () => {
      req.destroy(new Error(`HTTP request timed out after ${timeoutMs}ms`));
    });
    req.on("error", reject);
    if (bodyBuf) {
      req.write(bodyBuf);
    }
    req.end();
  });
}

function log(message: string): void {
  outputChannel?.appendLine(message);
}

function logError(contextName: string, err: unknown): void {
  const msg = err instanceof Error ? err.message : String(err);
  log(`[lsp ${contextName} error] ${msg}`);
}
