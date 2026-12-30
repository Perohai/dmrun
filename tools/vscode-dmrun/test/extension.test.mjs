#!/usr/bin/env node
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import Module from "node:module";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const extDir = path.resolve(__dirname, "..");
const repoRoot = path.resolve(extDir, "..", "..");

let passed = 0;
let failed = 0;

async function test(name, fn) {
  try {
    await fn();
    passed += 1;
    console.log(`  PASS  ${name}`);
  } catch (err) {
    failed += 1;
    console.error(`  FAIL  ${name}`);
    console.error(`        ${err instanceof Error ? err.stack : String(err)}`);
  }
}

function findEsbuild() {
  const candidates = [
    path.join(repoRoot, "client", "node_modules", ".bin", "esbuild"),
    path.join(repoRoot, "client", "node_modules", ".bin", "esbuild.cmd"),
    "esbuild"
  ];
  for (const c of candidates) {
    if (c === "esbuild" || fs.existsSync(c)) {
      return c;
    }
  }
  throw new Error("esbuild not found");
}

function findLiveDmrunLsp() {
  const exe = process.platform === "win32" ? "dmrun-lsp.exe" : "dmrun-lsp";
  const candidates = [
    path.join(repoRoot, "target", "release", exe),
    path.join(repoRoot, "target", "fast-release", exe),
    path.join(repoRoot, "target", "dev-fast", exe),
    path.join(repoRoot, "target", "debug", exe),
    path.join(repoRoot, "tools", "dm-lsp", "target", "fast-release", exe),
    path.join(repoRoot, "tools", "dm-lsp", "target", "debug", exe)
  ];
  for (const c of candidates) {
    if (fs.existsSync(c)) {
      return c;
    }
  }
  return null;
}

console.log("Running vscode-dmrun automated test suite...\n");

// ---------------------------------------------------------------------------
// 1. Manifest, Language Configuration & TextMate Grammar
// ---------------------------------------------------------------------------

await test("package.json schema, contributions, settings, commands & DAP attributes", () => {
  const pkgPath = path.join(extDir, "package.json");
  const pkg = JSON.parse(fs.readFileSync(pkgPath, "utf8"));

  assert.equal(pkg.name, "vscode-dmrun");
  assert.equal(pkg.publisher, "DMRun");
  assert.equal(pkg.main, "./dist/extension.js");
  assert.ok(pkg.engines?.vscode, "engines.vscode must be set");

  // Language contribution
  const dmLang = pkg.contributes.languages.find((l) => l.id === "dm");
  assert.ok(dmLang, "must contribute 'dm' language");
  for (const ext of [".dm", ".dme", ".dmf", ".dms"]) {
    assert.ok(dmLang.extensions.includes(ext), `language 'dm' must include ${ext}`);
  }
  assert.ok(fs.existsSync(path.join(extDir, dmLang.configuration)));

  // Grammar contribution
  const dmGrammar = pkg.contributes.grammars.find((g) => g.language === "dm");
  assert.ok(dmGrammar, "must contribute 'dm' grammar");
  assert.equal(dmGrammar.scopeName, "source.dm");
  assert.ok(fs.existsSync(path.join(extDir, dmGrammar.path)));

  // Debugger contribution matching dmrun-dap
  const dbg = pkg.contributes.debuggers.find((d) => d.type === "dmrun");
  assert.ok(dbg, "must contribute 'dmrun' debugger");
  const launchProps = dbg.configurationAttributes.launch.properties;
  for (const prop of [
    "program",
    "dmrunBin",
    "defines",
    "lenient",
    "headless",
    "fast",
    "ticks",
    "httpPort",
    "stopOnEntry",
    "trace"
  ]) {
    assert.ok(prop in launchProps, `DAP launch schema must include '${prop}'`);
  }
  assert.ok(dbg.initialConfigurations.length >= 1);
  assert.ok(dbg.configurationSnippets.length >= 2);

  // Marketplace metadata & required files
  assert.equal(pkg.icon, "media/dmrun-icon.png");
  assert.ok(fs.existsSync(path.join(extDir, pkg.icon)), "PNG Marketplace icon must exist");
  assert.ok(pkg.repository?.url, "repository.url must be set for Marketplace");
  assert.ok(pkg.galleryBanner?.color, "galleryBanner must be set");
  assert.ok(fs.existsSync(path.join(extDir, ".vscodeignore")), ".vscodeignore must exist");
  assert.ok(fs.existsSync(path.join(extDir, "CHANGELOG.md")), "CHANGELOG.md must exist");
  assert.ok(fs.existsSync(path.join(extDir, "LICENSE")), "LICENSE must exist");

  // Custom Editors & Sidebar Views
  const dmiEditor = pkg.contributes.customEditors?.find((e) => e.viewType === "dmrun.dmiEditor");
  assert.ok(dmiEditor, "must contribute dmrun.dmiEditor custom editor");
  assert.ok(
    dmiEditor.selector.some((s) => s.filenamePattern === "*.dmi"),
    "dmrun.dmiEditor must match *.dmi"
  );
  const dmmViewer = pkg.contributes.customEditors?.find((e) => e.viewType === "dmrun.dmmViewer");
  assert.ok(dmmViewer, "must contribute dmrun.dmmViewer optional custom editor");
  assert.equal(dmmViewer.priority, "option");
  assert.ok(
    dmmViewer.selector.some((s) => s.filenamePattern === "*.dmm"),
    "dmrun.dmmViewer must match *.dmm"
  );
  assert.ok(
    pkg.contributes.viewsContainers?.activitybar?.some((v) => v.id === "dmrun"),
    "must contribute dmrun activitybar container"
  );
  assert.ok(
    pkg.contributes.views?.dmrun?.some((v) => v.id === "dmrun.controlCenter"),
    "must contribute dmrun.controlCenter view"
  );
  assert.ok(
    pkg.contributes.views?.dmrun?.some((v) => v.id === "dmrun.objectTree"),
    "must contribute dmrun.objectTree view"
  );
  assert.ok(
    pkg.contributes.views?.dmrun?.some((v) => v.id === "dmrun.assets"),
    "must contribute dmrun.assets view"
  );

  // Settings
  const props = pkg.contributes.configuration.properties;
  for (const setting of [
    "dmrun.language",
    "dmrun.lspPath",
    "dmrun.dapPath",
    "dmrun.binPath",
    "dmrun.autoDetectDefines",
    "dmrun.studioUrl",
    "dmrun.serverAdminUrl",
    "dmrun.webClientTarget",
    "dmrun.adminToken",
    "dmrun.reparseMode",
    "dmrun.validateIconStates",
    "dmrun.enableSemanticTokens",
    "dmrun.enableCodeLens",
    "dmrun.engineSourcePeek",
    "dmrun.engineSourcePath",
    "dmrun.toolchainRepo",
    "dmrun.enableInlayHints",
    "dmrun.trace.server"
  ]) {
    assert.ok(setting in props, `configuration must declare '${setting}'`);
  }
  assert.equal(props["dmrun.autoDetectDefines"].default, true);
  assert.equal(props["dmrun.studioUrl"].default, "http://127.0.0.1:8400");
  assert.equal(props["dmrun.serverAdminUrl"].default, "http://127.0.0.1:8380");

  // Commands, keybindings, menus cross-check
  const cmdIds = new Set(pkg.contributes.commands.map((c) => c.command));
  for (const expectedCmd of [
    "dmrun.openStudio",
    "dmrun.openWebClient",
    "dmrun.setWorldPort",
    "dmrun.setStudioPort",
    "dmrun.downloadRuntime",
    "dmrun.hotReload",
    "dmrun.runWorld",
    "dmrun.debugWorld",
    "dmrun.selectDme",
    "dmrun.openSettings",
    "dmrun.controlCenter.refresh",
    "dmrun.restartLsp",
    "dmrun.createDmi",
    "dmrun.previewDmm",
    "dmrun.showCallGraph",
    "dmrun.findDmmPlacements",
    "dmrun.unitTests.refresh",
    "dmrun.downloadToolchain"
  ]) {
    assert.ok(cmdIds.has(expectedCmd), `must declare command '${expectedCmd}'`);
  }
  assert.ok(!cmdIds.has("dmrun.diffSelectionVsByond"), "diffSelectionVsByond should be removed");
  for (const kb of pkg.contributes.keybindings) {
    assert.ok(cmdIds.has(kb.command), `keybinding references undeclared command '${kb.command}'`);
  }
  for (const menuEntries of Object.values(pkg.contributes.menus)) {
    for (const item of menuEntries) {
      assert.ok(cmdIds.has(item.command), `menu references undeclared command '${item.command}'`);
    }
  }

  // i18n manifest completeness across all 8 locales
  const nlsFiles = [
    "package.nls.json",
    "package.nls.zh-cn.json",
    "package.nls.zh-tw.json",
    "package.nls.ja.json",
    "package.nls.ko.json",
    "package.nls.ru.json",
    "package.nls.es.json",
    "package.nls.pt-br.json"
  ];
  const nlsTables = nlsFiles.map((f) => [f, JSON.parse(fs.readFileSync(path.join(extDir, f), "utf8"))]);
  const rawPkgText = fs.readFileSync(pkgPath, "utf8");
  const placeholderMatches = [...rawPkgText.matchAll(/%([A-Za-z0-9_.-]+)%/g)].map((m) => m[1]);
  assert.ok(placeholderMatches.length >= 20, "package.json should use %key% i18n placeholders");
  for (const [fileName, table] of nlsTables) {
    for (const key of placeholderMatches) {
      assert.ok(
        typeof table[key] === "string" && table[key].length > 0,
        `missing nls key '${key}' in ${fileName}`
      );
    }
  }
  assert.deepEqual(props["dmrun.language"].enum, [
    "auto",
    "en",
    "zh-cn",
    "zh-tw",
    "ja",
    "ko",
    "ru",
    "es",
    "pt-br"
  ]);
});

await test("language-configuration.json parses cleanly and regex rules compile", () => {
  const cfgPath = path.join(extDir, "language-configuration.json");
  const cfg = JSON.parse(fs.readFileSync(cfgPath, "utf8"));
  assert.equal(cfg.comments.lineComment, "//");
  assert.deepEqual(cfg.comments.blockComment, ["/*", "*/"]);
  new RegExp(cfg.wordPattern);
  new RegExp(cfg.folding.markers.start);
  new RegExp(cfg.folding.markers.end);
  new RegExp(cfg.indentationRules.increaseIndentPattern);
  new RegExp(cfg.indentationRules.decreaseIndentPattern);
});

await test("syntaxes/dm.tmLanguage.json compiles every regex and matches DM constructs", () => {
  const grammarPath = path.join(extDir, "syntaxes", "dm.tmLanguage.json");
  const grammar = JSON.parse(fs.readFileSync(grammarPath, "utf8"));
  assert.equal(grammar.scopeName, "source.dm");

  let regexCount = 0;
  function walk(node, loc) {
    if (!node || typeof node !== "object") {
      return;
    }
    if (Array.isArray(node)) {
      node.forEach((item, idx) => walk(item, `${loc}[${idx}]`));
      return;
    }
    for (const key of ["match", "begin", "end", "while"]) {
      if (typeof node[key] === "string") {
        regexCount += 1;
        try {
          new RegExp(node[key]);
        } catch (err) {
          throw new Error(`Invalid regex at ${loc}.${key}: ${node[key]} -> ${err.message}`);
        }
      }
    }
    for (const [k, v] of Object.entries(node)) {
      if (k !== "match" && k !== "begin" && k !== "end" && k !== "while") {
        walk(v, `${loc}.${k}`);
      }
    }
  }
  walk(grammar, "root");
  assert.ok(regexCount >= 20, `expected >= 20 grammar regexes, found ${regexCount}`);

  // Smoke-check key grammar rules against real DM syntax samples.
  const typePathRe = new RegExp(grammar.repository["type-paths"].patterns[0].match);
  assert.ok(typePathRe.test("/obj/machinery/door/airlock"));
  assert.ok(typePathRe.test("/datum/component/smoke"));

  const procDeclRe = new RegExp(
    grammar.repository["proc-and-verb-declarations"].patterns[0].begin
  );
  assert.ok(procDeclRe.test("/mob/living/proc/greet(name)"));
  assert.ok(procDeclRe.test("/mob/verb/say_hi()"));

  // Typed parameters, var/static/list/name, builtin list(), and ALL_CAPS macros.
  const typedParamRe = new RegExp(
    grammar.repository["proc-parameters"].patterns.find(
      (p) => p.name === "meta.parameter.typed.dm"
    ).match
  );
  assert.ok(typedParamRe.test("obj/structure/table_frame/frame_used"));
  assert.ok(typedParamRe.test("datum/source"));
  assert.ok(typedParamRe.test("atom/movable/AM"));

  const typedVarRe = new RegExp(
    grammar.repository["var-declarations"].patterns[0].match
  );
  const varMatch = "var/static/list/loc_connections".match(typedVarRe);
  assert.ok(varMatch, "var/static/list/loc_connections must match typed var decl");
  assert.equal(varMatch[1], "var");
  assert.equal(varMatch[2], "/static");
  assert.equal(varMatch[3], "/list");
  assert.equal(varMatch[5], "loc_connections");

  const builtinCallRe = new RegExp(
    grammar.repository["builtin-calls"].patterns[1].match
  );
  assert.ok(builtinCallRe.test("list("));
  assert.ok(!builtinCallRe.test("list/loc_connections"));

  const capsMacroRe = new RegExp(grammar.repository.macros.patterns[1].match);
  assert.ok(capsMacroRe.test("COMSIG_ATOM_ENTERED"));
  assert.ok(capsMacroRe.test("SIGNAL_HANDLER"));
  assert.ok(!capsMacroRe.test("AM"), "2-letter parameter names like AM must not be classified as ALL_CAPS macros");

  const macroRe = new RegExp(grammar.repository["string-macros"].patterns[0].match);
  assert.ok(macroRe.test("\\the "));
  assert.ok(macroRe.test("\\improper"));

  // Preprocessor diagnostic messages (#warn / #error) capture the whole message so
  // English words like `to`, `do`, `in` are never highlighted as DM control keywords.
  const ppDiag = grammar.repository.preprocessor.patterns.find(
    (p) => p.name === "meta.preprocessor.diagnostic.dm"
  );
  assert.ok(ppDiag, "grammar must isolate #warn/#error messages");
  assert.equal(ppDiag.contentName, "string.unquoted.preprocessor.message.dm");
  assert.ok(new RegExp(ppDiag.begin).test("\t#warn Remember to build TGUI in order."));
  assert.ok(new RegExp(ppDiag.begin).test("#error Do not build in Dream Maker."));
  assert.equal(new RegExp(ppDiag.end).test("plain message"), true);
  assert.equal(new RegExp(ppDiag.end).test("continued line \\"), false);

  const ppCondExpr = grammar.repository.preprocessor.patterns.find(
    (p) => p.name === "meta.preprocessor.conditional.expr.dm"
  );
  assert.ok(ppCondExpr, "grammar must isolate #if/#elif conditional expressions");
  assert.ok(
    ppCondExpr.patterns.some((p) => p.name === "keyword.operator.defined.dm"),
    "defined() inside #if/#elif must be highlighted as preprocessor operator"
  );
  assert.ok(!macroRe.test("\\thefoo"));

  const includeRule = grammar.repository.preprocessor.patterns.find(
    (p) => p.name === "meta.preprocessor.include.dm"
  );
  assert.ok(includeRule, "grammar must have meta.preprocessor.include.dm");
  assert.ok(new RegExp(includeRule.match).test('#include "code/world.dm"'));
});

// ---------------------------------------------------------------------------
// 2. Build Bundle & Test Extension Activation with Mocked `vscode`
// ---------------------------------------------------------------------------

await test("build.mjs produces compact dist/extension.js with zero runtime bloat", () => {
  execFileSync(process.execPath, [path.join(extDir, "build.mjs")], {
    cwd: extDir,
    stdio: "pipe"
  });
  const distFile = path.join(extDir, "dist", "extension.js");
  assert.ok(fs.existsSync(distFile), "dist/extension.js must exist after build");
  const stat = fs.statSync(distFile);
  assert.ok(stat.size > 1000 && stat.size < 512 * 1024, `unexpected bundle size: ${stat.size} bytes`);
});

await test("dist/extension.js activates cleanly, registers all providers/commands/DAP, and hot-reloads", async () => {
  // Start an ephemeral local mock DMRun admin HTTP server to test dmrun.hotReload end-to-end!
  let capturedAuth = null;
  let capturedPath = null;
  const server = http.createServer((req, res) => {
    capturedAuth = req.headers["authorization"] ?? null;
    capturedPath = req.url ?? null;
    const chunks = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", () => {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(
        JSON.stringify({
          ok: true,
          procs_reloaded: 3,
          assets_reloaded: 1,
          skin_reloaded: false,
          reload_ms: 4.2,
          recompiled_procs: ["/world/New", "/mob/proc/greet", "/mob/verb/ping"],
          warnings: [],
          needs_reboot: [],
          errors: []
        })
      );
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();

  const registeredCommands = new Map();
  const providers = [];
  const customEditors = [];
  const treeViews = [];
  const debugFactories = [];
  const debugConfigProviders = [];
  const infoMessages = [];
  const statusItems = [];

  const mockVscode = {
    EventEmitter: class EventEmitter {
      constructor() {
        this.event = () => ({ dispose() {} });
      }
      fire() {}
      dispose() {}
    },
    ThemeIcon: class ThemeIcon {
      constructor(id) {
        this.id = id;
      }
    },
    TreeItemCollapsibleState: { None: 0, Collapsed: 1, Expanded: 2 },
    TreeItem: class TreeItem {
      constructor(label, collapsibleState) {
        this.label = label;
        this.collapsibleState = collapsibleState;
      }
    },
    SemanticTokensLegend: class SemanticTokensLegend {
      constructor(tokenTypes, tokenModifiers) {
        this.tokenTypes = tokenTypes;
        this.tokenModifiers = tokenModifiers;
      }
    },
    SemanticTokens: class SemanticTokens {
      constructor(data) {
        this.data = data;
      }
    },
    SignatureHelp: class SignatureHelp {},
    SignatureInformation: class SignatureInformation {
      constructor(label, documentation) {
        this.label = label;
        this.documentation = documentation;
        this.parameters = [];
      }
    },
    ParameterInformation: class ParameterInformation {
      constructor(label, documentation) {
        this.label = label;
        this.documentation = documentation;
      }
    },
    WorkspaceEdit: class WorkspaceEdit {
      replace() {}
    },
    CodeLens: class CodeLens {
      constructor(range, command) {
        this.range = range;
        this.command = command;
      }
    },
    DocumentLink: class DocumentLink {
      constructor(range, target) {
        this.range = range;
        this.target = target;
      }
    },
    ViewColumn: { Active: -1, Beside: -2, One: 1 },
    Uri: {
      file: (p) => ({ scheme: "file", fsPath: p, toString: () => pathToFileURL(p).href }),
      parse: (s) => ({ scheme: s.split(":")[0], fsPath: s, toString: () => s })
    },
    Position: class Position {
      constructor(line, character) {
        this.line = line;
        this.character = character;
      }
    },
    Range: class Range {
      constructor(a, b, c, d) {
        this.start = typeof a === "number" ? { line: a, character: b } : a;
        this.end = typeof a === "number" ? { line: c, character: d } : b;
      }
    },
    Location: class Location {
      constructor(uri, range) {
        this.uri = uri;
        this.range = range;
      }
    },
    MarkdownString: class MarkdownString {
      constructor(value = "") {
        this.value = value;
      }
    },
    Hover: class Hover {
      constructor(contents, range) {
        this.contents = contents;
        this.range = range;
      }
    },
    CompletionItem: class CompletionItem {
      constructor(label, kind) {
        this.label = label;
        this.kind = kind;
      }
    },
    DocumentSymbol: class DocumentSymbol {
      constructor(name, detail, kind, range, selectionRange) {
        this.name = name;
        this.detail = detail;
        this.kind = kind;
        this.range = range;
        this.selectionRange = selectionRange;
        this.children = [];
      }
    },
    SymbolInformation: class SymbolInformation {
      constructor(name, kind, containerName, location) {
        this.name = name;
        this.kind = kind;
        this.containerName = containerName;
        this.location = location;
      }
    },
    DiagnosticSeverity: { Error: 0, Warning: 1, Information: 2, Hint: 3 },
    DiagnosticRelatedInformation: class DiagnosticRelatedInformation {
      constructor(location, message) {
        this.location = location;
        this.message = message;
      }
    },
    Diagnostic: class Diagnostic {
      constructor(range, message, severity) {
        this.range = range;
        this.message = message;
        this.severity = severity;
      }
    },
    InlayHintKind: { Type: 1, Parameter: 2 },
    InlayHint: class InlayHint {
      constructor(position, label, kind) {
        this.position = position;
        this.label = label;
        this.kind = kind;
      }
    },
    StatusBarAlignment: { Left: 1, Right: 2 },
    DebugAdapterExecutable: class DebugAdapterExecutable {
      constructor(command, args = []) {
        this.command = command;
        this.args = args;
      }
    },
    workspace: {
      workspaceFolders: [
        {
          uri: { fsPath: path.join(repoRoot, "examples", "hello"), toString: () => pathToFileURL(path.join(repoRoot, "examples", "hello")).href },
          name: "hello",
          index: 0
        }
      ],
      textDocuments: [],
      getConfiguration: () => ({
        get: (key, def) => {
          if (key === "lspPath") return "/nonexistent/dmrun-lsp-for-unit-test";
          if (key === "serverAdminUrl") return `http://127.0.0.1:${port}`;
          if (key === "adminToken") return "unit-test-secret";
          return def;
        }
      }),
      onDidOpenTextDocument: () => ({ dispose() {} }),
      onDidChangeTextDocument: () => ({ dispose() {} }),
      onDidSaveTextDocument: () => ({ dispose() {} }),
      onDidCloseTextDocument: () => ({ dispose() {} }),
      onDidChangeConfiguration: () => ({ dispose() {} })
    },
    window: {
      activeTextEditor: undefined,
      terminals: [],
      createOutputChannel: (name) => ({
        name,
        append() {},
        appendLine() {},
        clear() {},
        show() {},
        dispose() {}
      }),
      createStatusBarItem: (alignment, priority) => {
        const item = { alignment, priority, text: "", tooltip: "", command: "", show() {}, hide() {}, dispose() {} };
        statusItems.push(item);
        return item;
      },
      createTerminal: () => ({ sendText() {}, show() {}, dispose() {} }),
      createTreeView: (viewId, opts) => {
        treeViews.push({ viewId, opts });
        return { dispose() {} };
      },
      registerCustomEditorProvider: (viewType, provider) => {
        customEditors.push({ viewType, provider });
        return { dispose() {} };
      },
      showInformationMessage: async (msg) => {
        infoMessages.push(msg);
        return undefined;
      },
      showWarningMessage: async () => undefined,
      showErrorMessage: async () => undefined,
      showQuickPick: async () => undefined
    },
    commands: {
      registerCommand: (id, cb) => {
        registeredCommands.set(id, cb);
        return { dispose() {} };
      }
    },
    languages: {
      createDiagnosticCollection: (name) => ({
        name,
        set() {},
        delete() {},
        clear() {},
        dispose() {}
      }),
      registerCompletionItemProvider: (sel, p, ...chars) => {
        providers.push({ type: "completion", sel, chars });
        return { dispose() {} };
      },
      registerDefinitionProvider: (sel) => {
        providers.push({ type: "definition", sel });
        return { dispose() {} };
      },
      registerHoverProvider: (sel) => {
        providers.push({ type: "hover", sel });
        return { dispose() {} };
      },
      registerDocumentSymbolProvider: (sel) => {
        providers.push({ type: "documentSymbol", sel });
        return { dispose() {} };
      },
      registerWorkspaceSymbolProvider: () => {
        providers.push({ type: "workspaceSymbol" });
        return { dispose() {} };
      },
      registerInlayHintsProvider: (sel) => {
        providers.push({ type: "inlayHints", sel });
        return { dispose() {} };
      },
      registerReferenceProvider: (sel) => {
        providers.push({ type: "references", sel });
        return { dispose() {} };
      },
      registerImplementationProvider: (sel) => {
        providers.push({ type: "implementation", sel });
        return { dispose() {} };
      },
      registerTypeDefinitionProvider: (sel) => {
        providers.push({ type: "typeDefinition", sel });
        return { dispose() {} };
      },
      registerSignatureHelpProvider: (sel, p, ...chars) => {
        providers.push({ type: "signatureHelp", sel, chars });
        return { dispose() {} };
      },
      registerRenameProvider: (sel) => {
        providers.push({ type: "rename", sel });
        return { dispose() {} };
      },
      registerDocumentSemanticTokensProvider: (sel) => {
        providers.push({ type: "semanticTokens", sel });
        return { dispose() {} };
      },
      registerCodeLensProvider: (sel) => {
        providers.push({ type: "codeLens", sel });
        return { dispose() {} };
      },
      registerDocumentLinkProvider: (sel) => {
        providers.push({ type: "documentLink", sel });
        return { dispose() {} };
      }
    },
    debug: {
      registerDebugAdapterDescriptorFactory: (type, factory) => {
        debugFactories.push({ type, factory });
        return { dispose() {} };
      },
      registerDebugConfigurationProvider: (type, provider) => {
        debugConfigProviders.push({ type, provider });
        return { dispose() {} };
      }
    },
    env: {
      language: "en",
      openExternal: async () => true
    }
  };

  const origLoad = Module._load;
  Module._load = function (request, parent, isMain) {
    if (request === "vscode") {
      return mockVscode;
    }
    return origLoad.call(this, request, parent, isMain);
  };

  try {
    const req = Module.createRequire(import.meta.url);
    const extModule = req(path.join(extDir, "dist", "extension.js"));
    assert.equal(typeof extModule.activate, "function");
    assert.equal(typeof extModule.deactivate, "function");

    const ctx = { subscriptions: [], extensionPath: extDir };
    await extModule.activate(ctx);

    assert.ok(registeredCommands.size >= 19, `expected >= 19 commands, got ${registeredCommands.size}`);
    assert.equal(providers.length, 14, "should register 14 language providers");
    assert.equal(customEditors.length, 2, "should register dmrun.dmiEditor and dmrun.dmmViewer custom editors");
    assert.equal(customEditors[0].viewType, "dmrun.dmiEditor");
    assert.equal(customEditors[1].viewType, "dmrun.dmmViewer");
    assert.equal(treeViews.length, 3, "should register Control Center, Object Tree and Assets views");
    assert.equal(treeViews[0].viewId, "dmrun.controlCenter");
    assert.equal(treeViews[1].viewId, "dmrun.objectTree");
    assert.equal(treeViews[2].viewId, "dmrun.assets");
    assert.equal(debugFactories.length, 1);
    assert.equal(debugFactories[0].type, "dmrun");
    assert.equal(debugConfigProviders.length, 1);
    assert.equal(statusItems.length, 1);
    assert.ok(statusItems[0].text.includes("DMRun Studio"));
    assert.equal(statusItems[0].command, "dmrun.openStudio");

    // Trigger dmrun.hotReload against mock HTTP server (English).
    await registeredCommands.get("dmrun.hotReload")();
    assert.equal(capturedPath, "/admin/reload");
    assert.equal(capturedAuth, "Bearer unit-test-secret");
    assert.ok(
      infoMessages.some((m) => m.includes("3 proc") && m.includes("4.2 ms")),
      `expected reload summary notification, got: ${JSON.stringify(infoMessages)}`
    );

    // Switch locale across zh-cn, ru, ja, zh-tw and verify runtime i18n!
    mockVscode.env.language = "zh-cn";
    infoMessages.length = 0;
    await registeredCommands.get("dmrun.hotReload")();
    assert.ok(
      infoMessages.some((m) => m.includes("热重载完成") && m.includes("3 个 proc")),
      `expected zh-cn reload summary notification, got: ${JSON.stringify(infoMessages)}`
    );

    mockVscode.env.language = "ru";
    infoMessages.length = 0;
    await registeredCommands.get("dmrun.hotReload")();
    assert.ok(
      infoMessages.some((m) => m.includes("Горячая перезагрузка") && m.includes("proc: 3")),
      `expected ru reload summary notification, got: ${JSON.stringify(infoMessages)}`
    );

    mockVscode.env.language = "ja";
    infoMessages.length = 0;
    await registeredCommands.get("dmrun.hotReload")();
    assert.ok(
      infoMessages.some((m) => m.includes("ホットリロード完了") && m.includes("3 個の proc")),
      `expected ja reload summary notification, got: ${JSON.stringify(infoMessages)}`
    );

    mockVscode.env.language = "zh-tw";
    infoMessages.length = 0;
    await registeredCommands.get("dmrun.hotReload")();
    assert.ok(
      infoMessages.some((m) => m.includes("熱重載完成") && m.includes("3 個 proc")),
      `expected zh-tw reload summary notification, got: ${JSON.stringify(infoMessages)}`
    );

    await extModule.deactivate();
  } finally {
    Module._load = origLoad;
    server.close();
  }
});

// ---------------------------------------------------------------------------
// 3. Compile `src/rpc.ts` & `src/lspClient.ts` for Protocol Unit & Live Tests
// ---------------------------------------------------------------------------

const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "vscode-dmrun-test-"));
const esbuild = findEsbuild();
const rpcBundle = path.join(tmpDir, "rpc.cjs");
const lspBundle = path.join(tmpDir, "lspClient.cjs");

execFileSync(
  esbuild,
  [
    path.join(extDir, "src", "rpc.ts"),
    "--bundle",
    "--platform=node",
    "--format=cjs",
    `--outfile=${rpcBundle}`
  ],
  { stdio: "pipe" }
);
execFileSync(
  esbuild,
  [
    path.join(extDir, "src", "lspClient.ts"),
    "--bundle",
    "--platform=node",
    "--format=cjs",
    `--outfile=${lspBundle}`
  ],
  { stdio: "pipe" }
);

const req = Module.createRequire(import.meta.url);
const { encodeMessage, MessageReader } = req(rpcBundle);
const { DmrunLspClient } = req(lspBundle);

await test("JSON-RPC Content-Length framing round-trip with Chinese UTF-8 & 1-byte split chunks", () => {
  const m1 = {
    jsonrpc: "2.0",
    id: 1,
    method: "textDocument/hover",
    params: { note: "空间站控制台 🚀 /obj/machinery/空气锁" }
  };
  const m2 = {
    jsonrpc: "2.0",
    method: "textDocument/publishDiagnostics",
    params: { uri: "file:///tmp/测试.dm", diagnostics: [{ message: "未定义标识符：变量α" }] }
  };

  const b1 = encodeMessage(m1);
  const b2 = encodeMessage(m2);
  // Confirm Content-Length matches UTF-8 byte count (strictly larger than JS string length).
  const json1 = JSON.stringify(m1);
  const byteLen1 = Buffer.byteLength(json1, "utf8");
  assert.ok(byteLen1 > json1.length, "Chinese + emoji must have byteLength > string.length");
  assert.ok(b1.toString("ascii", 0, 40).startsWith(`Content-Length: ${byteLen1}\r\n\r\n`));

  const combined = Buffer.concat([b1, Buffer.from("\r\n"), b2]);

  // Feed 1 byte at a time to stress-test header/CRLF/multi-byte UTF-8 boundary splitting!
  const reader = new MessageReader();
  const decoded = [];
  for (let i = 0; i < combined.length; i++) {
    decoded.push(...reader.push(combined.subarray(i, i + 1)));
  }
  assert.equal(decoded.length, 2);
  assert.deepEqual(decoded[0], m1);
  assert.deepEqual(decoded[1], m2);
  assert.equal(reader.pendingBytes, 0);

  // Extra headers + case-insensitive Content-Length + LF-only separator.
  const body = Buffer.from(JSON.stringify({ ok: "中文" }), "utf8");
  const extraRaw = Buffer.concat([
    Buffer.from(
      `Content-Type: application/vscode-jsonrpc; charset=utf-8\ncontent-length: ${body.length}\n\n`,
      "ascii"
    ),
    body
  ]);
  const res = reader.push(extraRaw);
  assert.deepEqual(res, [{ ok: "中文" }]);

  // Oversized frame rejection.
  let gotError = null;
  const guarded = new MessageReader({
    maxMessageBytes: 16,
    onError: (err) => {
      gotError = err;
    }
  });
  guarded.push(Buffer.from("Content-Length: 9999\r\n\r\n", "ascii"));
  assert.ok(gotError && gotError.message.includes("exceeds maximum"));
});

await test("DmrunLspClient full stdio handshake against mock LSP server", async () => {
  const mockServerScript = path.join(tmpDir, "mock-lsp.cjs");
  fs.writeFileSync(
    mockServerScript,
    `
const { encodeMessage, MessageReader } = require(${JSON.stringify(rpcBundle)});
const reader = new MessageReader({
  onMessage(msg) {
    if (msg.method === "initialize") {
      process.stdout.write(encodeMessage({
        jsonrpc: "2.0",
        id: msg.id,
        result: {
          capabilities: { hoverProvider: true, completionProvider: { triggerCharacters: ["/", ".", ":"] } },
          serverInfo: { name: "mock-dmrun-lsp", version: "0.1.0-test" }
        }
      }));
    } else if (msg.method === "textDocument/didOpen") {
      process.stdout.write(encodeMessage({
        jsonrpc: "2.0",
        method: "textDocument/publishDiagnostics",
        params: {
          uri: msg.params.textDocument.uri,
          diagnostics: [{
            range: { start: { line: 0, character: 0 }, end: { line: 0, character: 4 } },
            severity: 2,
            source: "dmrun-lang",
            message: "测试诊断信息"
          }]
        }
      }));
    } else if (msg.method === "textDocument/hover") {
      process.stdout.write(encodeMessage({
        jsonrpc: "2.0",
        id: msg.id,
        result: { contents: { kind: "markdown", value: "\`\`\`dm\\n/world/New()\\n\`\`\`" } }
      }));
    } else if (msg.method === "textDocument/completion") {
      process.stdout.write(encodeMessage({
        jsonrpc: "2.0",
        id: msg.id,
        result: [{ label: "New", kind: 2, detail: "/world/New()" }]
      }));
    } else if (msg.method === "shutdown") {
      process.stdout.write(encodeMessage({ jsonrpc: "2.0", id: msg.id, result: null }));
    } else if (msg.method === "exit") {
      process.exit(0);
    }
  }
});
process.stdin.on("data", (chunk) => reader.push(chunk));
`
  );

  const receivedDiags = [];
  let diagResolve;
  const diagPromise = new Promise((r) => {
    diagResolve = r;
  });

  const client = new DmrunLspClient({
    command: process.execPath,
    args: [mockServerScript],
    workspaceRoot: tmpDir,
    changeDebounceMs: 0,
    onDiagnostics: (p) => {
      receivedDiags.push(p);
      diagResolve(p);
    }
  });

  const init = await client.start();
  assert.equal(init.serverInfo.name, "mock-dmrun-lsp");
  assert.equal(client.isRunning, true);

  const docUri = "file:///tmp/hello.dm";
  client.didOpen(docUri, "dm", 1, "/world/New()\n\tworld.log << \"hi\"\n");
  await diagPromise;
  assert.equal(receivedDiags.length, 1);
  assert.equal(receivedDiags[0].diagnostics[0].message, "测试诊断信息");

  const hover = await client.hover(docUri, 0, 2);
  assert.ok(hover.contents.value.includes("/world/New()"));

  const items = await client.completion(docUri, 0, 6, "/");
  assert.equal(items.length, 1);
  assert.equal(items[0].label, "New");

  await client.stop();
  assert.equal(client.isRunning, false);
});

await test("DmrunLspClient real live stdio handshake against compiled dmrun-lsp (examples/hello)", async () => {
  const lspBin = findLiveDmrunLsp();
  if (!lspBin) {
    console.log("        (skipped live binary check: no prebuilt dmrun-lsp binary found)");
    return;
  }

  const helloDir = path.join(repoRoot, "examples", "hello");
  const helloDme = path.join(helloDir, "hello.dme");
  const codeFiles = fs
    .readdirSync(path.join(helloDir, "code"))
    .filter((f) => f.endsWith(".dm"))
    .sort();
  assert.ok(codeFiles.length > 0, "examples/hello/code should have .dm files");
  const sampleDm = path.join(helloDir, "code", codeFiles[0]);
  const sampleUri = pathToFileURL(sampleDm).href;
  const sampleText = fs.readFileSync(sampleDm, "utf8");

  const client = new DmrunLspClient({
    command: lspBin,
    workspaceRoot: helloDir,
    dmePath: helloDme,
    changeDebounceMs: 0
  });

  const init = await client.start();
  assert.equal(init.serverInfo?.name, "dmrun-lsp");
  assert.equal(init.capabilities?.definitionProvider, true);
  assert.equal(init.capabilities?.hoverProvider, true);

  client.didOpen(sampleUri, "dm", 1, sampleText);
  const docSyms = await client.documentSymbol(sampleUri);
  assert.ok(Array.isArray(docSyms), "documentSymbol should return an array");

  const wsSyms = await client.workspaceSymbol("world");
  assert.ok(Array.isArray(wsSyms) && wsSyms.length > 0, "workspace/symbol('world') should return symbols");

  const completions = await client.completion(sampleUri, 0, 1, "/");
  assert.ok(Array.isArray(completions), "completion should return an array");

  // Full-icon DMM scene + DMI bundles round-trip against examples/hello/maps/hello.dmm
  const dmmPath = path.join(helloDir, "maps", "hello.dmm");
  const scene = await client.customRequest("dmrun/dmm/scene", { path: dmmPath, z: 1 });
  assert.ok(scene.width >= 1 && scene.height >= 1, "dmm/scene must return dimensions");
  assert.equal(scene.grid.length, scene.width * scene.height, "grid length must equal width*height");
  assert.ok(scene.dmi_paths.length > 0, "dmm/scene must resolve .dmi paths from hello.dme");
  const bundleRes = await client.customRequest("dmrun/dmi/bundles", {
    assetRoot: scene.asset_root,
    paths: scene.dmi_paths
  });
  assert.equal(bundleRes.bundles.length, scene.dmi_paths.length);
  assert.ok(
    bundleRes.bundles.every((b) => b.ok && typeof b.png_base64 === "string" && b.png_base64.length > 20),
    "every resolved DMI bundle must load cleanly"
  );

  await client.stop();
  assert.equal(client.currentState, "stopped");
});

await test("cross-platform platform.ts helpers (targets, binary resolution, quoting, checksums)", () => {
  const platBundle = path.join(tmpDir, "platform.cjs");
  execFileSync(
    esbuild,
    [
      path.join(extDir, "src", "platform.ts"),
      "--bundle",
      "--platform=node",
      "--format=cjs",
      `--outfile=${platBundle}`
    ],
    { stdio: "pipe" }
  );
  const plat = req(platBundle);

  assert.equal(plat.getVscodePlatformTarget("win32", "x64"), "win32-x64");
  assert.equal(plat.getVscodePlatformTarget("win32", "arm64"), "win32-arm64");
  assert.equal(plat.getVscodePlatformTarget("darwin", "arm64"), "darwin-arm64");
  assert.equal(plat.getVscodePlatformTarget("darwin", "x64"), "darwin-x64");
  assert.equal(plat.getVscodePlatformTarget("linux", "x64"), "linux-x64");
  assert.equal(plat.getVscodePlatformTarget("linux", "arm64"), "linux-arm64");
  assert.equal(plat.getVscodePlatformTarget("freebsd", "x64"), null);

  assert.equal(plat.executableName("dmrun-lsp", "win32"), "dmrun-lsp.exe");
  assert.equal(plat.executableName("dmrun-lsp", "linux"), "dmrun-lsp");

  // Shell quoting across Windows PowerShell, cmd.exe, and POSIX bash/zsh
  assert.equal(
    plat.formatTerminalCommand("C:\\Program Files\\DMRun\\dmrun.exe", ["run", "my world.dme"], "win32", "pwsh.exe"),
    '& "C:\\Program Files\\DMRun\\dmrun.exe" run "my world.dme"'
  );
  assert.equal(
    plat.formatTerminalCommand("C:\\Program Files\\DMRun\\dmrun.exe", ["run", "my world.dme"], "win32", "cmd.exe"),
    '"C:\\Program Files\\DMRun\\dmrun.exe" run "my world.dme"'
  );
  assert.equal(
    plat.formatTerminalCommand("/opt/dm run/dmrun", ["run", "a'b.dme"], "linux"),
    "'/opt/dm run/dmrun' run 'a'\\''b.dme'"
  );
  assert.equal(
    plat.formatTerminalCommandWithEnv(
      "/usr/bin/dmrun",
      ["run", "world.dme", "--hot-reload"],
      { DMRUN_JIT: "1", DMRUN_JIT_THRESHOLD: "32" },
      "linux"
    ),
    "DMRUN_JIT=1 DMRUN_JIT_THRESHOLD=32 /usr/bin/dmrun run world.dme --hot-reload"
  );
  assert.equal(
    plat.formatTerminalCommandWithEnv(
      "C:\\Program Files\\DMRun\\dmrun.exe",
      ["run", "world.dme"],
      { DMRUN_JIT: "0" },
      "win32",
      "pwsh.exe"
    ),
    "$env:DMRUN_JIT='0'; & \"C:\\Program Files\\DMRun\\dmrun.exe\" run world.dme"
  );

  // Bundled platform binary resolution priority (extensionPath/bin/<target> > extensionPath/bin > globalStorage/bin)
  const fakeExt = path.join(tmpDir, "fake-ext");
  const fakeStorage = path.join(tmpDir, "fake-storage");
  fs.mkdirSync(path.join(fakeExt, "bin", "linux-x64"), { recursive: true });
  fs.mkdirSync(path.join(fakeStorage, "bin"), { recursive: true });
  const bundledBin = path.join(fakeExt, "bin", "linux-x64", "dmrun-lsp");
  const storageBin = path.join(fakeStorage, "bin", "dmrun-lsp");
  fs.writeFileSync(bundledBin, "#!/bin/sh\n", { mode: 0o644 }); // non-exec initially -> auto chmod 0755!
  fs.writeFileSync(storageBin, "#!/bin/sh\n", { mode: 0o755 });

  const pickedBundled = plat.resolveBinaryCrossPlatform({
    configuredPath: "builtin",
    binName: "dmrun-lsp",
    workspaceRoots: [],
    extensionPath: fakeExt,
    globalStoragePath: fakeStorage,
    platform: "linux",
    arch: "x64",
    env: { PATH: "" }
  });
  assert.equal(pickedBundled, bundledBin);

  // Explicit custom path overrides builtin; nonexistent custom absolute path returns null
  const customBin = path.join(tmpDir, "custom-dmrun-lsp");
  fs.writeFileSync(customBin, "#!/bin/sh\n", { mode: 0o755 });
  assert.equal(
    plat.resolveBinaryCrossPlatform({
      configuredPath: customBin,
      binName: "dmrun-lsp",
      workspaceRoots: [],
      extensionPath: fakeExt,
      globalStoragePath: fakeStorage,
      platform: "linux",
      arch: "x64",
      env: { PATH: "" }
    }),
    customBin
  );
  assert.equal(
    plat.resolveBinaryCrossPlatform({
      configuredPath: path.join(tmpDir, "missing-custom-bin"),
      binName: "dmrun-lsp",
      workspaceRoots: [],
      extensionPath: fakeExt,
      globalStoragePath: fakeStorage,
      platform: "linux",
      arch: "x64",
      env: { PATH: "" }
    }),
    null
  );

  // Simulated Windows .exe discovery in globalStorage
  const winStorageExe = path.join(fakeStorage, "bin", "dmrun-lsp.exe");
  fs.writeFileSync(winStorageExe, "MZ");
  const pickedWin = plat.resolveBinaryCrossPlatform({
    configuredPath: "",
    binName: "dmrun-lsp",
    workspaceRoots: [],
    extensionPath: path.join(tmpDir, "empty-ext"),
    globalStoragePath: fakeStorage,
    platform: "win32",
    arch: "x64",
    env: { PATH: "" }
  });
  assert.equal(pickedWin, winStorageExe);

  // SHA256SUMS parsing
  const sha = "a".repeat(64);
  assert.equal(
    plat.parseChecksumForFile(`${sha}  dmrun-lsp-linux-x64.tar.gz\n`, "dmrun-lsp-linux-x64.tar.gz"),
    sha
  );
  assert.equal(
    plat.parseChecksumForFile(`${sha} *dist/dmrun-lsp-win32-x64.zip\n`, "dmrun-lsp-win32-x64.zip"),
    sha
  );

  // Port / URL customization parser
  assert.equal(
    plat.parsePortOrUrlInput("8888", "http://127.0.0.1:8380"),
    "http://127.0.0.1:8888"
  );
  assert.equal(
    plat.parsePortOrUrlInput("9000", "https://dev.local:8400"),
    "https://dev.local:9000"
  );
  assert.equal(
    plat.parsePortOrUrlInput("http://192.168.1.5:7777/", "http://127.0.0.1:8380"),
    "http://192.168.1.5:7777"
  );
  assert.equal(plat.parsePortOrUrlInput("0", "http://127.0.0.1:8380"), null);
  assert.equal(plat.parsePortOrUrlInput("70000", "http://127.0.0.1:8380"), null);
});

await test("runtime i18n completeness across all 8 locales (en, zh-cn, zh-tw, ja, ko, ru, es, pt-br)", () => {
  const i18nBundle = path.join(tmpDir, "i18n.cjs");
  execFileSync(
    esbuild,
    [
      path.join(extDir, "src", "i18n.ts"),
      "--bundle",
      "--platform=node",
      "--format=cjs",
      "--external:vscode",
      `--outfile=${i18nBundle}`
    ],
    { stdio: "pipe" }
  );

  const origLoad = Module._load;
  Module._load = function (request, parent, isMain) {
    if (request === "vscode") {
      return { env: { language: "en" }, workspace: { getConfiguration: () => ({ get: () => "auto" }) } };
    }
    return origLoad.call(this, request, parent, isMain);
  };
  try {
    const i18n = req(i18nBundle);
    assert.deepEqual(i18n.SUPPORTED_LOCALES, [
      "en",
      "zh-cn",
      "zh-tw",
      "ja",
      "ko",
      "ru",
      "es",
      "pt-br"
    ]);
    assert.equal(i18n.resolveLocale("auto", "zh-TW"), "zh-tw");
    assert.equal(i18n.resolveLocale("auto", "zh-HK"), "zh-tw");
    assert.equal(i18n.resolveLocale("auto", "zh-CN"), "zh-cn");
    assert.equal(i18n.resolveLocale("auto", "ja-JP"), "ja");
    assert.equal(i18n.resolveLocale("auto", "ko-KR"), "ko");
    assert.equal(i18n.resolveLocale("auto", "ru-RU"), "ru");
    assert.equal(i18n.resolveLocale("auto", "es-MX"), "es");
    assert.equal(i18n.resolveLocale("auto", "pt-BR"), "pt-br");
    assert.equal(i18n.resolveLocale("auto", "pt-PT"), "pt-br");
    assert.equal(i18n.resolveLocale("ru", "en-US"), "ru");
    assert.equal(i18n.resolveLocale("auto", "fr-FR"), "en");

    const enKeys = Object.keys(i18n.MESSAGES_EN);
    const placeholderSet = (str) =>
      [...str.matchAll(/\{([a-zA-Z0-9_]+)\}/g)].map((m) => m[1]).sort().join(",");

    for (const loc of i18n.SUPPORTED_LOCALES) {
      for (const key of enKeys) {
        const val = i18n.t(key, undefined, loc);
        assert.ok(typeof val === "string" && val.length > 0, `empty i18n value for ${loc}:${key}`);
        assert.equal(
          placeholderSet(val),
          placeholderSet(i18n.MESSAGES_EN[key]),
          `placeholder mismatch in ${loc}:${key} -> ${val}`
        );
      }
      const dmiMsgs = i18n.getWebviewMessages("web.dmi.", loc);
      const dmmMsgs = i18n.getWebviewMessages("web.dmm.", loc);
      assert.ok(Object.keys(dmiMsgs).length >= 40, `expected web.dmi messages for ${loc}`);
      assert.ok(Object.keys(dmmMsgs).length >= 20, `expected web.dmm messages for ${loc}`);
    }
  } finally {
    Module._load = origLoad;
  }
});

await test("controlCenter.ts auto-detects SS13 CBT defines and renders Control Center actions", () => {
  const ccBundle = path.join(tmpDir, "controlCenter.cjs");
  execFileSync(
    esbuild,
    [
      path.join(extDir, "src", "controlCenter.ts"),
      "--bundle",
      "--platform=node",
      "--format=cjs",
      "--external:vscode",
      `--outfile=${ccBundle}`
    ],
    { stdio: "pipe" }
  );

  const origLoad = Module._load;
  Module._load = function (request, parent, isMain) {
    if (request === "vscode") {
      return {
        env: { language: "en" },
        workspace: { getConfiguration: () => ({ get: () => "auto" }) },
        EventEmitter: class {
          event = () => ({ dispose() {} });
          fire() {}
        },
        ThemeIcon: class {
          constructor(id) {
            this.id = id;
          }
        },
        TreeItemCollapsibleState: { None: 0, Collapsed: 1, Expanded: 2 },
        TreeItem: class {
          constructor(label, collapsibleState) {
            this.label = label;
            this.collapsibleState = collapsibleState;
          }
        }
      };
    }
    return origLoad.call(this, request, parent, isMain);
  };

  try {
    const cc = req(ccBundle);

    // 1. Plain DM project (examples/hello) should NOT trigger CBT.
    const helloDme = path.join(repoRoot, "examples", "hello", "hello.dme");
    assert.equal(cc.detectsSs13Cbt(helloDme), false);
    assert.deepEqual(cc.resolveEffectiveDefines(helloDme, ["DEBUG"], true).effective, ["DEBUG"]);

    // 2. Named SS13 / TGStation .dme should auto-inject CBT.
    const ss13Dir = path.join(tmpDir, "fake-tg");
    fs.mkdirSync(path.join(ss13Dir, "code"), { recursive: true });
    const tgDme = path.join(ss13Dir, "tgstation.dme");
    fs.writeFileSync(tgDme, "#include \"code/_compile_options.dm\"\n");
    fs.writeFileSync(path.join(ss13Dir, "dmrun.json"), JSON.stringify({ defines: ["UNIT_TESTS"] }));
    assert.equal(cc.detectsSs13Cbt(tgDme), true);

    const eff = cc.resolveEffectiveDefines(tgDme, ["CUSTOM=1"], true);
    assert.deepEqual(eff.effective, ["CUSTOM=1", "UNIT_TESTS", "CBT"]);
    assert.deepEqual(eff.autoDetected, ["CBT"]);

    // 3. Respect explicit CBT (no duplicate) and autoDetectDefines=false.
    const noDup = cc.resolveEffectiveDefines(tgDme, ["CBT=2"], true);
    assert.deepEqual(noDup.effective, ["CBT=2", "UNIT_TESTS"]);
    assert.deepEqual(noDup.autoDetected, []);
    const disabled = cc.resolveEffectiveDefines(tgDme, [], false);
    assert.deepEqual(disabled.effective, ["UNIT_TESTS"]);

    // 4. Custom-named SS13 codebase with #ifndef CBT guard in code/_compile_options.dm
    const customDir = path.join(tmpDir, "custom-station");
    fs.mkdirSync(path.join(customDir, "code"), { recursive: true });
    const customDme = path.join(customDir, "my_station.dme");
    fs.writeFileSync(customDme, "// custom station\n");
    fs.writeFileSync(
      path.join(customDir, "code", "_compile_options.dm"),
      "#ifndef CBT\n#error Use tools/build to compile\n#endif\n"
    );
    assert.equal(cc.detectsSs13Cbt(customDme), true);

    // 5. DmControlCenterProvider sections & actions
    const provider = new cc.DmControlCenterProvider(() => ({
      primaryDme: tgDme,
      allDmes: [tgDme],
      defines: eff,
      lspState: "running",
      lspDetail: "0.1.0",
      lspFound: true,
      dmrunFound: true,
      studioUrl: "http://127.0.0.1:8400",
      serverAdminUrl: "http://127.0.0.1:8380",
      webClientTarget: "external"
    }));
    const sections = provider.getChildren();
    assert.equal(sections.length, 2);
    const actions = provider.getChildren(sections[0]);
    assert.ok(actions.some((a) => a.command === "dmrun.runWorld"));
    assert.ok(actions.some((a) => a.command === "dmrun.openWebClient"));
    assert.ok(actions.some((a) => a.command === "dmrun.debugWorld"));
    assert.ok(actions.some((a) => a.command === "dmrun.hotReload"));
    assert.ok(actions.some((a) => a.command === "dmrun.openStudio"));
    assert.ok(!actions.some((a) => a.command === "dmrun.previewDmm"), "Preview DMM should not clutter Quick Actions");
    assert.ok(!actions.some((a) => a.command === "dmrun.createDmi"), "Create DMI should not clutter Quick Actions");
    const envNodes = provider.getChildren(sections[1]);
    const definesNode = envNodes.find((n) => n.id === "env:defines");
    assert.ok(definesNode?.description?.includes("CBT (auto)"));
    assert.ok(envNodes.some((n) => n.id === "env:worldPort" && n.command === "dmrun.setWorldPort"));
    assert.ok(envNodes.some((n) => n.id === "env:studioPort" && n.command === "dmrun.setStudioPort"));
    assert.ok(!envNodes.some((n) => n.id === "env:runtime"), "Sidebar should not show runtime download status");
    assert.ok(!envNodes.some((n) => n.id === "act:downloadToolchain"), "Sidebar should not clutter with toolchain downloader");
    assert.ok(!envNodes.some((n) => n.id === "act:downloadRuntime"), "Sidebar should not clutter with runtime downloader");
  } finally {
    Module._load = origLoad;
  }
});

await test("objectTree.ts buildAssetFolderTree folds nested directories with compact chains and counts", () => {
  const otBundle = path.join(tmpDir, "objectTree.cjs");
  execFileSync(
    esbuild,
    [
      path.join(extDir, "src", "objectTree.ts"),
      "--bundle",
      "--platform=node",
      "--format=cjs",
      "--external:vscode",
      `--outfile=${otBundle}`
    ],
    { stdio: "pipe" }
  );

  const origLoad = Module._load;
  Module._load = function (request, parent, isMain) {
    if (request === "vscode") {
      return {
        env: { language: "en" },
        workspace: { getConfiguration: () => ({ get: () => "auto" }) },
        EventEmitter: class {
          event = () => ({ dispose() {} });
          fire() {}
        },
        ThemeIcon: class {
          constructor(id) {
            this.id = id;
          }
        },
        TreeItemCollapsibleState: { None: 0, Collapsed: 1, Expanded: 2 },
        TreeItem: class {
          constructor(label, collapsibleState) {
            this.label = label;
            this.collapsibleState = collapsibleState;
          }
        }
      };
    }
    return origLoad.call(this, request, parent, isMain);
  };

  try {
    const ot = req(otBundle);
    const tree = ot.buildAssetFolderTree(
      [
        { path: "root.dmi", name: "root.dmi", size: 1024 },
        { path: "icons/mob/clothing/hat.dmi", name: "hat.dmi", size: 2048 },
        { path: "icons/mob/clothing/suit.dmi", name: "suit.dmi", size: 3072 },
        { path: "icons/obj/door.dmi", name: "door.dmi", size: 4096 },
        { path: "_maps/map_files/box/box.dmm", name: "box.dmm", size: 5120 }
      ],
      "/repo",
      "dmi",
      false
    );

    // Folders come before root-level files.
    assert.equal(tree[0].kind, "folder");
    assert.equal(tree[0].label, "_maps/map_files/box"); // compact single-child folder chain!
    assert.equal(tree[0].fileCount, 1);
    assert.equal(tree[0].children.length, 1);
    assert.equal(tree[0].children[0].label, "box.dmm");

    assert.equal(tree[1].kind, "folder");
    assert.equal(tree[1].label, "icons");
    assert.equal(tree[1].fileCount, 3);
    assert.equal(tree[1].children[0].label, "mob/clothing"); // compact chain under icons
    assert.equal(tree[1].children[0].fileCount, 2);
    assert.equal(tree[1].children[1].label, "obj");
    assert.equal(tree[1].children[1].fileCount, 1);

    assert.equal(tree[2].kind, "dmi");
    assert.equal(tree[2].label, "root.dmi");
  } finally {
    Module._load = origLoad;
  }
});

await test("package-vsix.mjs produces valid universal and platform-specific .vsix archives", () => {
  const fakeBins = path.join(tmpDir, "fake-bins");
  fs.mkdirSync(fakeBins, { recursive: true });
  fs.writeFileSync(path.join(fakeBins, "dmrun-lsp"), "#!/bin/sh\necho ok\n");
  fs.writeFileSync(path.join(fakeBins, "dmrun-dap"), "#!/bin/sh\necho ok\n");
  fs.writeFileSync(path.join(fakeBins, "dmrun"), "#!/bin/sh\necho ok\n");
  fs.mkdirSync(path.join(fakeBins, "client"), { recursive: true });
  fs.writeFileSync(path.join(fakeBins, "client", "index.html"), "<!doctype html>");
  fs.writeFileSync(path.join(fakeBins, "dmrun-lsp.exe"), "MZ");
  fs.writeFileSync(path.join(fakeBins, "dmrun-dap.exe"), "MZ");
  fs.writeFileSync(path.join(fakeBins, "dmrun.exe"), "MZ");

  const linuxVsix = path.join(tmpDir, "test-linux-x64.vsix");
  const winVsix = path.join(tmpDir, "test-win32-x64.vsix");
  execFileSync(
    process.execPath,
    [path.join(extDir, "package-vsix.mjs"), "--no-build", "--target", "linux-x64", "--bin-dir", fakeBins, "--out", linuxVsix],
    { cwd: extDir, stdio: "pipe" }
  );
  execFileSync(
    process.execPath,
    [path.join(extDir, "package-vsix.mjs"), "--no-build", "--target", "win32-x64", "--bin-dir", fakeBins, "--out", winVsix],
    { cwd: extDir, stdio: "pipe" }
  );

  assert.ok(fs.existsSync(linuxVsix) && fs.statSync(linuxVsix).size > 20_000);
  assert.ok(fs.existsSync(winVsix) && fs.statSync(winVsix).size > 20_000);

  // Verify ZIP integrity, TargetPlatform XML attribute, bundled binaries, and Unix +x mode bits.
  const verifyScript = `
import sys, zipfile
for path, target, bin_entry, expect_exec in [
    (sys.argv[1], "linux-x64", "extension/bin/dmrun-lsp", True),
    (sys.argv[2], "win32-x64", "extension/bin/dmrun-lsp.exe", False),
]:
    with zipfile.ZipFile(path, "r") as zf:
        assert zf.testzip() is None, f"corrupt zip: {path}"
        names = set(zf.namelist())
        assert "[Content_Types].xml" in names
        assert "extension.vsixmanifest" in names
        assert "extension/package.json" in names
        for nls in [
            "package.nls.json",
            "package.nls.zh-cn.json",
            "package.nls.zh-tw.json",
            "package.nls.ja.json",
            "package.nls.ko.json",
            "package.nls.ru.json",
            "package.nls.es.json",
            "package.nls.pt-br.json",
        ]:
            assert f"extension/{nls}" in names, f"missing {nls} in {path}"
        assert "extension/dist/extension.js" in names
        assert "extension/media/dmrun-icon.png" in names
        assert "extension/LICENSE" in names
        assert "extension/CHANGELOG.md" in names
        assert bin_entry in names, f"missing {bin_entry} in {names}"
        assert "extension/bin/client/index.html" in names, "missing bundled client/index.html"
        dmrun_entry = "extension/bin/dmrun.exe" if target.startswith("win32") else "extension/bin/dmrun"
        assert dmrun_entry in names, f"missing {dmrun_entry} in {names}"
        manifest = zf.read("extension.vsixmanifest").decode("utf-8")
        assert f'TargetPlatform="{target}"' in manifest
        info = zf.getinfo(bin_entry)
        mode = (info.external_attr >> 16) & 0o777
        if expect_exec:
            assert (mode & 0o111) != 0, f"expected +x mode on {bin_entry}, got {oct(mode)}"
`;
  execFileSync("python3", ["-c", verifyScript, linuxVsix, winVsix], { stdio: "pipe" });
});

await test("parseDmTestOutput parses SS13 pass/fail/skip/file:line logs & live LSP v0.3 RPCs", async () => {
  // 1. Unit test output parser
  const tcBundle = path.join(tmpDir, "testController.cjs");
  execFileSync(
    findEsbuild(),
    [
      path.join(extDir, "src", "testController.ts"),
      "--bundle",
      "--platform=node",
      "--format=cjs",
      "--external:vscode",
      `--outfile=${tcBundle}`
    ],
    { cwd: extDir, stdio: "pipe" }
  );
  const origLoad = Module._load;
  Module._load = function (request, parent, isMain) {
    if (request === "vscode") {
      return {};
    }
    return origLoad.apply(this, arguments);
  };
  try {
    const req = Module.createRequire(import.meta.url);
    const { parseDmTestOutput } = req(tcBundle);
    const parsed = parseDmTestOutput(
      [
        "Running /datum/unit_test/apc_power",
        "[PASS] /datum/unit_test/apc_power (14 ms)",
        "Running /datum/unit_test/door_bolt",
        "TEST_ASSERT failed at code/modules/unit_tests/door_bolt.dm:42",
        "[FAIL] /datum/unit_test/door_bolt (33 ms)",
        "[SKIP] /datum/unit_test/slow_atmos"
      ].join("\n"),
      ["/datum/unit_test/apc_power", "/datum/unit_test/door_bolt", "/datum/unit_test/slow_atmos"]
    );
    assert.equal(parsed.passedCount, 1);
    assert.equal(parsed.failedCount, 1);
    assert.equal(parsed.skippedCount, 1);
    assert.equal(parsed.results["/datum/unit_test/apc_power"].status, "passed");
    assert.equal(parsed.results["/datum/unit_test/door_bolt"].status, "failed");
    assert.equal(parsed.results["/datum/unit_test/door_bolt"].location?.line, 42);
    assert.equal(parsed.results["/datum/unit_test/slow_atmos"].status, "skipped");
  } finally {
    Module._load = origLoad;
  }

  // 2. Live dmrun-lsp handshake verifying new v0.3 capabilities & RPCs
  const liveLsp = findLiveDmrunLsp();
  if (!liveLsp) {
    console.log("        (skipped live v0.3 LSP RPC check: compiled dmrun-lsp binary not present)");
    return;
  }
  const clientBundle = path.join(tmpDir, "lspClient_v03.cjs");
  execFileSync(
    findEsbuild(),
    [
      path.join(extDir, "src", "lspClient.ts"),
      "--bundle",
      "--platform=node",
      "--format=cjs",
      `--outfile=${clientBundle}`
    ],
    { cwd: extDir, stdio: "pipe" }
  );
  const req = Module.createRequire(import.meta.url);
  const { DmrunLspClient } = req(clientBundle);
  const helloDir = path.join(repoRoot, "examples", "hello");
  const helloDm = path.join(helloDir, "code", "world.dm");
  const helloUri = pathToFileURL(helloDm).href;
  const client = new DmrunLspClient({
    command: liveLsp,
    workspaceRoot: helloDir,
    dmePath: path.join(helloDir, "hello.dme")
  });
  try {
    const initRes = await client.start();
    assert.equal(initRes.capabilities?.documentFormattingProvider, true);
    assert.equal(initRes.capabilities?.documentRangeFormattingProvider, true);
    assert.equal(initRes.capabilities?.callHierarchyProvider, true);
    assert.ok(initRes.capabilities?.codeActionProvider);

    const text = fs.readFileSync(helloDm, "utf8");
    client.didOpen(helloUri, "dm", 1, text);
    const edits = await client.formatDocument(helloUri, { tabSize: 4, insertSpaces: false });
    assert.ok(Array.isArray(edits));
    const ut = await client.unitTests();
    assert.ok(ut && typeof ut.total === "number");
    const placements = await client.findDmmPlacements("/turf", true, 20);
    assert.ok(placements && placements.total_placements >= 1, "expected /turf placements in hello.dmm");
    const helloDmm = path.join(helloDir, "maps", "hello.dmm");
    const reg = await client.dmmRegion(helloDmm, 1, 1, 1, 1, 1);
    assert.ok(typeof reg.sha256 === "string" && reg.sha256.length >= 16);
  } finally {
    await client.stop();
  }
});

fs.rmSync(tmpDir, { recursive: true, force: true });

console.log(`\nSummary: ${passed} passed, ${failed} failed.`);
if (failed > 0) {
  process.exit(1);
}
