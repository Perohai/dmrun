import { ChildProcessWithoutNullStreams, spawn } from "child_process";
import { pathToFileURL } from "url";
import { encodeMessage, MessageReader } from "./rpc";

export type TraceLevel = "off" | "messages" | "verbose";
export type ClientState = "stopped" | "starting" | "running" | "error";

export interface LspPosition {
  line: number;
  character: number;
}

export interface LspRange {
  start: LspPosition;
  end: LspPosition;
}

export interface LspLocation {
  uri: string;
  range: LspRange;
}

export interface LspDiagnosticRelatedInformation {
  location: LspLocation;
  message: string;
}

export interface LspDiagnostic {
  range: LspRange;
  severity?: number;
  source?: string;
  code?: string | number;
  message: string;
  relatedInformation?: LspDiagnosticRelatedInformation[];
}

export interface PublishDiagnosticsParams {
  uri: string;
  diagnostics: LspDiagnostic[];
}

export interface LspHover {
  contents: { kind: string; value: string } | string;
  range?: LspRange;
}

export interface LspCompletionItem {
  label: string;
  kind?: number;
  detail?: string;
  documentation?: string | { kind: string; value: string };
  insertText?: string;
  sortText?: string;
  filterText?: string;
}

export interface LspDocumentSymbol {
  name: string;
  detail?: string;
  kind: number;
  range: LspRange;
  selectionRange: LspRange;
  children?: LspDocumentSymbol[];
}

export interface LspSymbolInformation {
  name: string;
  kind: number;
  containerName?: string;
  location: LspLocation;
}

export interface LspParameterInfo {
  label: string | [number, number];
  documentation?: string | { kind: string; value: string };
}

export interface LspSignatureInfo {
  label: string;
  documentation?: string | { kind: string; value: string };
  parameters?: LspParameterInfo[];
}

export interface LspSignatureHelp {
  signatures: LspSignatureInfo[];
  activeSignature?: number;
  activeParameter?: number;
}

export interface LspTextEdit {
  range: LspRange;
  newText: string;
}

export interface LspWorkspaceEdit {
  changes?: Record<string, LspTextEdit[]>;
}

export interface LspPrepareRename {
  range: LspRange;
  placeholder?: string;
}

export interface LspCodeLens {
  range: LspRange;
  command?: {
    title: string;
    command: string;
    arguments?: unknown[];
  };
}

export interface LspDocumentLink {
  range: LspRange;
  target?: string;
  tooltip?: string;
}

export interface LspFormattingOptions {
  tabSize: number;
  insertSpaces: boolean;
  trimTrailingWhitespace?: boolean;
  insertFinalNewline?: boolean;
}

export interface LspCodeAction {
  title: string;
  kind?: string;
  isPreferred?: boolean;
  diagnostics?: LspDiagnostic[];
  edit?: LspWorkspaceEdit;
  command?: {
    title: string;
    command: string;
    arguments?: unknown[];
  };
}

export interface LspCallHierarchyItem {
  name: string;
  kind: number;
  detail?: string;
  uri: string;
  range: LspRange;
  selectionRange: LspRange;
  data?: unknown;
}

export interface LspCallHierarchyIncomingCall {
  from: LspCallHierarchyItem;
  fromRanges: LspRange[];
}

export interface LspCallHierarchyOutgoingCall {
  to: LspCallHierarchyItem;
  fromRanges: LspRange[];
}

export interface DmmPlacementItem {
  map_path: string;
  abs_path: string;
  x: number;
  y: number;
  z: number;
  exact_path: string;
  count_in_map: number;
}

export interface DmmFindPlacementsResponse {
  type_path: string;
  total_maps_matched: number;
  total_placements: number;
  truncated: boolean;
  placements: DmmPlacementItem[];
}

export interface ObjectTreeNodeDto {
  kind: "group" | "type" | "var" | "proc" | "verb" | "macro";
  id: string;
  path?: string;
  label: string;
  detail?: string;
  isBuiltin?: boolean;
  isInherited?: boolean;
  isOverride?: boolean;
  hasChildren?: boolean;
  location?: LspLocation | null;
  iconInfo?: { path: string; state?: string | null } | null;
}

export interface DmrunLspClientOptions {
  command: string;
  args?: string[];
  cwd?: string;
  workspaceRoot?: string;
  workspaceFolders?: Array<{ uri: string; name: string }>;
  dmePath?: string;
  defines?: string[];
  reparseMode?: "onType" | "onSave";
  validateIconStates?: boolean;
  engineSourcePeek?: "hoverAndGoto" | "gotoOnly" | "off";
  engineSourcePath?: string;
  locale?: string;
  traceLevel?: TraceLevel;
  changeDebounceMs?: number;
  requestTimeoutMs?: number;
  onLog?: (line: string) => void;
  onDiagnostics?: (params: PublishDiagnosticsParams) => void;
  onStateChange?: (state: ClientState, detail?: string) => void;
}

interface PendingRequest {
  method: string;
  resolve: (value: unknown) => void;
  reject: (err: Error) => void;
  timer: NodeJS.Timeout;
}

interface PendingDocChange {
  uri: string;
  version: number;
  text: string;
  timer: NodeJS.Timeout;
}

export interface SimpleCancelToken {
  readonly isCancellationRequested: boolean;
  onCancellationRequested(listener: () => void): { dispose(): void };
}

/**
 * Lightweight native stdio JSON-RPC 2.0 LSP client tailored to `dmrun-lsp`.
 */
export class DmrunLspClient {
  private readonly opts: DmrunLspClientOptions;
  private proc: ChildProcessWithoutNullStreams | null = null;
  private nextId = 1;
  private readonly pending = new Map<number, PendingRequest>();
  private readonly pendingChanges = new Map<string, PendingDocChange>();
  private state: ClientState = "stopped";
  private serverInfo: { name?: string; version?: string } | null = null;
  private stopping = false;

  constructor(opts: DmrunLspClientOptions) {
    this.opts = opts;
  }

  get currentState(): ClientState {
    return this.state;
  }

  get info(): { name?: string; version?: string } | null {
    return this.serverInfo;
  }

  get isRunning(): boolean {
    return this.state === "running" && this.proc !== null && !this.proc.killed;
  }

  async start(): Promise<{ capabilities?: Record<string, unknown>; serverInfo?: { name?: string; version?: string } }> {
    if (this.proc) {
      await this.stop();
    }

    this.stopping = false;
    this.setState("starting");

    const cliArgs: string[] = [...(this.opts.args ?? [])];
    if (this.opts.dmePath) {
      cliArgs.push("--dme", this.opts.dmePath);
    }
    for (const def of this.opts.defines ?? []) {
      const trimmed = def.trim();
      if (trimmed) {
        cliArgs.push("-D", trimmed);
      }
    }

    this.log(`[lsp] spawning: ${this.opts.command} ${cliArgs.join(" ")}`.trim());

    const child = spawn(this.opts.command, cliArgs, {
      cwd: this.opts.cwd ?? this.opts.workspaceRoot,
      stdio: ["pipe", "pipe", "pipe"],
      windowsHide: true
    });
    this.proc = child;

    const reader = new MessageReader({
      onMessage: (msg) => this.handleIncoming(msg),
      onError: (err) => this.log(`[lsp] framing error: ${err.message}`)
    });

    child.stdout.on("data", (chunk: Buffer) => {
      reader.push(chunk);
    });

    child.stderr.on("data", (chunk: Buffer) => {
      const text = chunk.toString("utf8").trimEnd();
      if (text) {
        for (const line of text.split(/\r?\n/)) {
          this.log(`[dmrun-lsp stderr] ${line}`);
        }
      }
    });

    const spawnErrorPromise = new Promise<never>((_resolve, reject) => {
      child.once("error", (err) => {
        this.log(`[lsp] process error: ${err.message}`);
        this.setState("error", err.message);
        this.rejectAllPending(err);
        reject(err);
      });
    });

    child.once("exit", (code, signal) => {
      this.log(`[lsp] process exited (code=${code ?? "null"}, signal=${signal ?? "null"})`);
      this.clearAllDebouncedChanges();
      const err = new Error(
        `dmrun-lsp exited unexpectedly (code=${code ?? "null"}, signal=${signal ?? "null"})`
      );
      this.rejectAllPending(err);
      if (this.proc === child) {
        this.proc = null;
      }
      if (!this.stopping) {
        this.setState("error", `exited (${code ?? signal ?? "unknown"})`);
      } else {
        this.setState("stopped");
      }
    });

    const rootUri = this.opts.workspaceRoot ? pathToFileURL(this.opts.workspaceRoot).href : null;
    const initOptions: Record<string, unknown> = {};
    if (this.opts.dmePath) {
      initOptions.dmePath = this.opts.dmePath;
    }
    if (this.opts.defines && this.opts.defines.length > 0) {
      initOptions.defines = this.opts.defines;
    }
    if (this.opts.reparseMode) {
      initOptions.reparseMode = this.opts.reparseMode;
    }
    if (typeof this.opts.validateIconStates === "boolean") {
      initOptions.validateIconStates = this.opts.validateIconStates;
    }
    if (this.opts.engineSourcePeek) {
      initOptions.engineSourcePeek = this.opts.engineSourcePeek;
    }
    if (this.opts.engineSourcePath) {
      initOptions.engineSourcePath = this.opts.engineSourcePath;
    }
    if (this.opts.locale) {
      initOptions.locale = this.opts.locale;
    }

    const initParams: Record<string, unknown> = {
      processId: process.pid,
      clientInfo: {
        name: "vscode-dmrun",
        version: "0.2.4"
      },
      rootPath: this.opts.workspaceRoot ?? null,
      rootUri,
      workspaceFolders:
        this.opts.workspaceFolders ??
        (rootUri ? [{ uri: rootUri, name: "workspace" }] : null),
      capabilities: {
        textDocument: {
          synchronization: {
            dynamicRegistration: false,
            willSave: false,
            willSaveWaitUntil: false,
            didSave: true
          },
          publishDiagnostics: {
            relatedInformation: true
          },
          completion: {
            completionItem: {
              snippetSupport: false,
              documentationFormat: ["markdown", "plaintext"]
            }
          },
          hover: {
            contentFormat: ["markdown", "plaintext"]
          },
          definition: {},
          documentSymbol: {
            hierarchicalDocumentSymbolSupport: true
          }
        },
        workspace: {
          symbol: {}
        }
      }
    };

    if (Object.keys(initOptions).length > 0) {
      initParams.initializationOptions = initOptions;
    }

    const initResult = (await Promise.race([
      this.sendRequest("initialize", initParams, undefined, this.opts.requestTimeoutMs ?? 30_000),
      spawnErrorPromise
    ])) as { capabilities?: Record<string, unknown>; serverInfo?: { name?: string; version?: string } } | null;

    this.serverInfo = initResult?.serverInfo ?? null;
    this.sendNotification("initialized", {});
    this.setState("running", this.serverInfo?.version);
    this.log(
      `[lsp] ready: ${this.serverInfo?.name ?? "dmrun-lsp"} ${this.serverInfo?.version ?? ""}`.trim()
    );
    return initResult ?? {};
  }

  async stop(): Promise<void> {
    this.stopping = true;
    this.clearAllDebouncedChanges();
    const child = this.proc;
    if (!child) {
      this.setState("stopped");
      return;
    }

    try {
      await this.sendRequest("shutdown", null, undefined, 2_000);
      this.sendNotification("exit");
    } catch {
      // Ignore shutdown timeout or broken pipe; we force-terminate below.
    }

    await new Promise<void>((resolve) => {
      let settled = false;
      const done = () => {
        if (!settled) {
          settled = true;
          resolve();
        }
      };
      if (child.exitCode !== null || child.killed) {
        done();
        return;
      }
      const killTimer = setTimeout(() => {
        try {
          child.kill("SIGKILL");
        } catch {
          // ignore
        }
        done();
      }, 1_000);
      child.once("exit", () => {
        clearTimeout(killTimer);
        done();
      });
      try {
        child.stdin.end();
      } catch {
        // ignore
      }
    });

    if (this.proc === child) {
      this.proc = null;
    }
    this.rejectAllPending(new Error("LSP client stopped"));
    this.setState("stopped");
  }

  didOpen(uri: string, languageId: string, version: number, text: string): void {
    if (!this.isRunning) {
      return;
    }
    this.cancelPendingChange(uri);
    this.sendNotification("textDocument/didOpen", {
      textDocument: { uri, languageId, version, text }
    });
  }

  didChange(uri: string, version: number, fullText: string): void {
    if (!this.isRunning) {
      return;
    }
    const delay = this.opts.changeDebounceMs ?? 120;
    if (delay <= 0) {
      this.sendNotification("textDocument/didChange", {
        textDocument: { uri, version },
        contentChanges: [{ text: fullText }]
      });
      return;
    }
    this.cancelPendingChange(uri);
    const timer = setTimeout(() => {
      this.pendingChanges.delete(uri);
      if (this.isRunning) {
        this.sendNotification("textDocument/didChange", {
          textDocument: { uri, version },
          contentChanges: [{ text: fullText }]
        });
      }
    }, delay);
    this.pendingChanges.set(uri, { uri, version, text: fullText, timer });
  }

  didSave(uri: string, text?: string): void {
    if (!this.isRunning) {
      return;
    }
    this.cancelPendingChange(uri);
    const params: Record<string, unknown> = { textDocument: { uri } };
    if (typeof text === "string") {
      params.text = text;
    }
    this.sendNotification("textDocument/didSave", params);
  }

  didClose(uri: string): void {
    if (!this.isRunning) {
      return;
    }
    this.cancelPendingChange(uri);
    this.sendNotification("textDocument/didClose", {
      textDocument: { uri }
    });
  }

  /** Flush any debounced `didChange` immediately before interactive LSP requests. */
  flushPendingChanges(uri?: string): void {
    if (!this.isRunning) {
      this.clearAllDebouncedChanges();
      return;
    }
    if (uri) {
      const item = this.pendingChanges.get(uri);
      if (item) {
        clearTimeout(item.timer);
        this.pendingChanges.delete(uri);
        this.sendNotification("textDocument/didChange", {
          textDocument: { uri: item.uri, version: item.version },
          contentChanges: [{ text: item.text }]
        });
      }
      return;
    }
    for (const [key, item] of this.pendingChanges.entries()) {
      clearTimeout(item.timer);
      this.pendingChanges.delete(key);
      this.sendNotification("textDocument/didChange", {
        textDocument: { uri: item.uri, version: item.version },
        contentChanges: [{ text: item.text }]
      });
    }
  }

  async definition(
    uri: string,
    line: number,
    character: number,
    token?: SimpleCancelToken
  ): Promise<LspLocation | LspLocation[] | null> {
    if (!this.isRunning) {
      return null;
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "textDocument/definition",
      { textDocument: { uri }, position: { line, character } },
      token
    );
    return (res as LspLocation | LspLocation[] | null) ?? null;
  }

  async hover(
    uri: string,
    line: number,
    character: number,
    token?: SimpleCancelToken
  ): Promise<LspHover | null> {
    if (!this.isRunning) {
      return null;
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "textDocument/hover",
      { textDocument: { uri }, position: { line, character } },
      token
    );
    return (res as LspHover | null) ?? null;
  }

  async completionList(
    uri: string,
    line: number,
    character: number,
    triggerCharacter?: string,
    token?: SimpleCancelToken
  ): Promise<{ isIncomplete: boolean; items: LspCompletionItem[] }> {
    if (!this.isRunning) {
      return { isIncomplete: false, items: [] };
    }
    this.flushPendingChanges(uri);
    const params: Record<string, unknown> = {
      textDocument: { uri },
      position: { line, character }
    };
    if (triggerCharacter) {
      params.context = { triggerKind: 2, triggerCharacter };
    }
    const res = await this.sendRequest("textDocument/completion", params, token);
    if (Array.isArray(res)) {
      return { isIncomplete: false, items: res as LspCompletionItem[] };
    }
    if (res && typeof res === "object" && Array.isArray((res as { items?: unknown }).items)) {
      const obj = res as { isIncomplete?: unknown; items: LspCompletionItem[] };
      return { isIncomplete: obj.isIncomplete === true, items: obj.items };
    }
    return { isIncomplete: false, items: [] };
  }

  async completion(
    uri: string,
    line: number,
    character: number,
    triggerCharacter?: string,
    token?: SimpleCancelToken
  ): Promise<LspCompletionItem[]> {
    const list = await this.completionList(uri, line, character, triggerCharacter, token);
    return list.items;
  }

  async documentSymbol(
    uri: string,
    token?: SimpleCancelToken
  ): Promise<LspDocumentSymbol[]> {
    if (!this.isRunning) {
      return [];
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "textDocument/documentSymbol",
      { textDocument: { uri } },
      token
    );
    return Array.isArray(res) ? (res as LspDocumentSymbol[]) : [];
  }

  async workspaceSymbol(
    query: string,
    token?: SimpleCancelToken
  ): Promise<LspSymbolInformation[]> {
    if (!this.isRunning) {
      return [];
    }
    const res = await this.sendRequest("workspace/symbol", { query }, token);
    return Array.isArray(res) ? (res as LspSymbolInformation[]) : [];
  }

  async references(
    uri: string,
    line: number,
    character: number,
    includeDeclaration = true,
    token?: SimpleCancelToken
  ): Promise<LspLocation[]> {
    if (!this.isRunning) {
      return [];
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "textDocument/references",
      {
        textDocument: { uri },
        position: { line, character },
        context: { includeDeclaration }
      },
      token
    );
    return Array.isArray(res) ? (res as LspLocation[]) : [];
  }

  async implementation(
    uri: string,
    line: number,
    character: number,
    token?: SimpleCancelToken
  ): Promise<LspLocation[]> {
    if (!this.isRunning) {
      return [];
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "textDocument/implementation",
      { textDocument: { uri }, position: { line, character } },
      token
    );
    return Array.isArray(res) ? (res as LspLocation[]) : [];
  }

  async typeDefinition(
    uri: string,
    line: number,
    character: number,
    token?: SimpleCancelToken
  ): Promise<LspLocation | LspLocation[] | null> {
    if (!this.isRunning) {
      return null;
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "textDocument/typeDefinition",
      { textDocument: { uri }, position: { line, character } },
      token
    );
    return (res as LspLocation | LspLocation[] | null) ?? null;
  }

  async signatureHelp(
    uri: string,
    line: number,
    character: number,
    token?: SimpleCancelToken
  ): Promise<LspSignatureHelp | null> {
    if (!this.isRunning) {
      return null;
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "textDocument/signatureHelp",
      { textDocument: { uri }, position: { line, character } },
      token
    );
    return (res as LspSignatureHelp | null) ?? null;
  }

  async prepareRename(
    uri: string,
    line: number,
    character: number,
    token?: SimpleCancelToken
  ): Promise<LspPrepareRename | null> {
    if (!this.isRunning) {
      return null;
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "textDocument/prepareRename",
      { textDocument: { uri }, position: { line, character } },
      token
    );
    return (res as LspPrepareRename | null) ?? null;
  }

  async rename(
    uri: string,
    line: number,
    character: number,
    newName: string,
    token?: SimpleCancelToken
  ): Promise<LspWorkspaceEdit | null> {
    if (!this.isRunning) {
      return null;
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "textDocument/rename",
      { textDocument: { uri }, position: { line, character }, newName },
      token
    );
    return (res as LspWorkspaceEdit | null) ?? null;
  }

  async semanticTokensFull(
    uri: string,
    token?: SimpleCancelToken
  ): Promise<number[]> {
    if (!this.isRunning) {
      return [];
    }
    this.flushPendingChanges(uri);
    const res = (await this.sendRequest(
      "textDocument/semanticTokens/full",
      { textDocument: { uri } },
      token
    )) as { data?: number[] } | null;
    return Array.isArray(res?.data) ? res.data : [];
  }

  async codeLens(uri: string, token?: SimpleCancelToken): Promise<LspCodeLens[]> {
    if (!this.isRunning) {
      return [];
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "textDocument/codeLens",
      { textDocument: { uri } },
      token
    );
    return Array.isArray(res) ? (res as LspCodeLens[]) : [];
  }

  async documentLink(uri: string, token?: SimpleCancelToken): Promise<LspDocumentLink[]> {
    if (!this.isRunning) {
      return [];
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "textDocument/documentLink",
      { textDocument: { uri } },
      token
    );
    return Array.isArray(res) ? (res as LspDocumentLink[]) : [];
  }

  async objectTree(
    params: {
      path?: string;
      includeBuiltins?: boolean;
      includeInherited?: boolean;
      filter?: string;
    },
    token?: SimpleCancelToken
  ): Promise<ObjectTreeNodeDto[]> {
    if (!this.isRunning) {
      return [];
    }
    const res = await this.sendRequest("dmrun/objectTree", params, token);
    return Array.isArray(res) ? (res as ObjectTreeNodeDto[]) : [];
  }

  async typeAtPosition(
    uri: string,
    line: number,
    token?: SimpleCancelToken
  ): Promise<{ typePath: string; procName?: string | null; ancestors: string[] } | null> {
    if (!this.isRunning) {
      return null;
    }
    const res = await this.sendRequest("dmrun/typeAtPosition", { uri, line }, token);
    return (res as { typePath: string; procName?: string | null; ancestors: string[] } | null) ?? null;
  }

  async formatDocument(
    uri: string,
    options: LspFormattingOptions,
    token?: SimpleCancelToken
  ): Promise<LspTextEdit[]> {
    if (!this.isRunning) {
      return [];
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "textDocument/formatting",
      { textDocument: { uri }, options },
      token
    );
    return Array.isArray(res) ? (res as LspTextEdit[]) : [];
  }

  async formatRange(
    uri: string,
    range: LspRange,
    options: LspFormattingOptions,
    token?: SimpleCancelToken
  ): Promise<LspTextEdit[]> {
    if (!this.isRunning) {
      return [];
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "textDocument/rangeFormatting",
      { textDocument: { uri }, range, options },
      token
    );
    return Array.isArray(res) ? (res as LspTextEdit[]) : [];
  }

  async codeAction(
    uri: string,
    range: LspRange,
    diagnostics: LspDiagnostic[],
    token?: SimpleCancelToken
  ): Promise<LspCodeAction[]> {
    if (!this.isRunning) {
      return [];
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "textDocument/codeAction",
      { textDocument: { uri }, range, context: { diagnostics } },
      token
    );
    return Array.isArray(res) ? (res as LspCodeAction[]) : [];
  }

  async prepareCallHierarchy(
    uri: string,
    line: number,
    character: number,
    token?: SimpleCancelToken
  ): Promise<LspCallHierarchyItem[] | null> {
    if (!this.isRunning) {
      return null;
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "textDocument/prepareCallHierarchy",
      { textDocument: { uri }, position: { line, character } },
      token
    );
    return Array.isArray(res) ? (res as LspCallHierarchyItem[]) : null;
  }

  async incomingCalls(
    item: LspCallHierarchyItem,
    token?: SimpleCancelToken
  ): Promise<LspCallHierarchyIncomingCall[]> {
    if (!this.isRunning) {
      return [];
    }
    const res = await this.sendRequest("callHierarchy/incomingCalls", { item }, token);
    return Array.isArray(res) ? (res as LspCallHierarchyIncomingCall[]) : [];
  }

  async outgoingCalls(
    item: LspCallHierarchyItem,
    token?: SimpleCancelToken
  ): Promise<LspCallHierarchyOutgoingCall[]> {
    if (!this.isRunning) {
      return [];
    }
    const res = await this.sendRequest("callHierarchy/outgoingCalls", { item }, token);
    return Array.isArray(res) ? (res as LspCallHierarchyOutgoingCall[]) : [];
  }

  async callGraph<T = unknown>(
    uri: string,
    line: number,
    character: number,
    depth = 1,
    token?: SimpleCancelToken
  ): Promise<T | null> {
    if (!this.isRunning) {
      return null;
    }
    this.flushPendingChanges(uri);
    const res = await this.sendRequest(
      "dmrun/callGraph",
      { textDocument: { uri }, position: { line, character }, depth },
      token
    );
    return (res as T | null) ?? null;
  }

  async unitTests<T = unknown>(token?: SimpleCancelToken): Promise<T | null> {
    if (!this.isRunning) {
      return null;
    }
    const res = await this.sendRequest("dmrun/unitTests", {}, token);
    return (res as T | null) ?? null;
  }

  async findDmmPlacements(
    typePath: string,
    includeSubtypes = true,
    limit = 200,
    token?: SimpleCancelToken
  ): Promise<DmmFindPlacementsResponse | null> {
    if (!this.isRunning) {
      return null;
    }
    const res = await this.sendRequest(
      "dmrun/dmm/findPlacements",
      { typePath, includeSubtypes, limit },
      token
    );
    return (res as DmmFindPlacementsResponse | null) ?? null;
  }

  async dmmRegion<T = unknown>(
    filePath: string,
    x: number,
    y: number,
    z: number,
    width = 1,
    height = 1,
    token?: SimpleCancelToken
  ): Promise<T> {
    return await this.customRequest<T>(
      "dmrun/dmm/region",
      { path: filePath, x, y, z, width, height },
      token
    );
  }

  async dmmSave<T = unknown>(
    filePath: string,
    sha256: string,
    edits: unknown[],
    pruneUnusedKeys = true,
    token?: SimpleCancelToken
  ): Promise<T> {
    return await this.customRequest<T>(
      "dmrun/dmm/save",
      { path: filePath, sha256, edits, prune_unused_keys: pruneUnusedKeys },
      token
    );
  }

  async customRequest<T = unknown>(
    method: string,
    params?: unknown,
    token?: SimpleCancelToken,
    timeoutMs?: number
  ): Promise<T> {
    return (await this.sendRequest(method, params, token, timeoutMs)) as T;
  }

  sendRequest(
    method: string,
    params?: unknown,
    token?: SimpleCancelToken,
    timeoutMs?: number
  ): Promise<unknown> {
    if (!this.proc || this.proc.killed || !this.proc.stdin.writable) {
      return Promise.reject(new Error(`LSP server is not running (cannot send ${method})`));
    }
    if (token?.isCancellationRequested) {
      return Promise.resolve(null);
    }

    const id = this.nextId++;
    const payload: Record<string, unknown> = {
      jsonrpc: "2.0",
      id,
      method
    };
    if (params !== undefined) {
      payload.params = params;
    }

    return new Promise<unknown>((resolve, reject) => {
      const effectiveTimeout = timeoutMs ?? this.opts.requestTimeoutMs ?? 15_000;
      let cancelSub: { dispose(): void } | undefined;

      const cleanup = () => {
        cancelSub?.dispose();
      };

      const timer = setTimeout(() => {
        this.pending.delete(id);
        cleanup();
        reject(new Error(`LSP request '${method}' timed out after ${effectiveTimeout}ms`));
      }, effectiveTimeout);

      this.pending.set(id, {
        method,
        resolve: (value) => {
          clearTimeout(timer);
          cleanup();
          resolve(value);
        },
        reject: (err) => {
          clearTimeout(timer);
          cleanup();
          reject(err);
        },
        timer
      });

      if (token) {
        cancelSub = token.onCancellationRequested(() => {
          const entry = this.pending.get(id);
          if (entry) {
            this.pending.delete(id);
            clearTimeout(entry.timer);
            cleanup();
            this.sendNotification("$/cancelRequest", { id });
            resolve(null);
          }
        });
      }

      this.writeRaw(payload);
    });
  }

  sendNotification(method: string, params?: unknown): void {
    if (!this.proc || this.proc.killed || !this.proc.stdin.writable) {
      return;
    }
    const payload: Record<string, unknown> = {
      jsonrpc: "2.0",
      method
    };
    if (params !== undefined) {
      payload.params = params;
    }
    this.writeRaw(payload);
  }

  private writeRaw(payload: Record<string, unknown>): void {
    if (!this.proc || !this.proc.stdin.writable) {
      return;
    }
    const trace = this.opts.traceLevel ?? "off";
    if (trace === "messages") {
      const kind = payload.id !== undefined ? `req#${payload.id}` : "notif";
      this.log(`[lsp ->] ${kind} ${String(payload.method ?? "")}`);
    } else if (trace === "verbose") {
      this.log(`[lsp ->] ${JSON.stringify(payload)}`);
    }
    try {
      this.proc.stdin.write(encodeMessage(payload));
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      this.log(`[lsp] stdin write failed: ${msg}`);
    }
  }

  private handleIncoming(raw: unknown): void {
    if (!raw || typeof raw !== "object") {
      return;
    }
    const msg = raw as Record<string, unknown>;
    const trace = this.opts.traceLevel ?? "off";

    if (typeof msg.id === "number" && !("method" in msg)) {
      const pending = this.pending.get(msg.id);
      if (trace === "messages") {
        this.log(
          `[lsp <-] res#${msg.id} ${pending?.method ?? ""} ${msg.error ? "ERR" : "OK"}`.trim()
        );
      } else if (trace === "verbose") {
        this.log(`[lsp <-] ${JSON.stringify(msg)}`);
      }
      if (!pending) {
        return;
      }
      this.pending.delete(msg.id);
      if (msg.error && typeof msg.error === "object") {
        const errObj = msg.error as { code?: number; message?: string };
        pending.reject(
          new Error(`LSP error (${errObj.code ?? -32000}): ${errObj.message ?? "unknown error"}`)
        );
      } else {
        pending.resolve(msg.result);
      }
      return;
    }

    if (typeof msg.method === "string") {
      if (trace === "messages") {
        this.log(`[lsp <-] notif ${msg.method}`);
      } else if (trace === "verbose") {
        this.log(`[lsp <-] ${JSON.stringify(msg)}`);
      }
      if (msg.method === "textDocument/publishDiagnostics" && msg.params && typeof msg.params === "object") {
        const params = msg.params as PublishDiagnosticsParams;
        if (typeof params.uri === "string" && Array.isArray(params.diagnostics)) {
          this.opts.onDiagnostics?.(params);
        }
      }
    }
  }

  private cancelPendingChange(uri: string): void {
    const existing = this.pendingChanges.get(uri);
    if (existing) {
      clearTimeout(existing.timer);
      this.pendingChanges.delete(uri);
    }
  }

  private clearAllDebouncedChanges(): void {
    for (const item of this.pendingChanges.values()) {
      clearTimeout(item.timer);
    }
    this.pendingChanges.clear();
  }

  private rejectAllPending(err: Error): void {
    for (const [id, entry] of this.pending.entries()) {
      clearTimeout(entry.timer);
      this.pending.delete(id);
      entry.reject(err);
    }
  }

  private setState(state: ClientState, detail?: string): void {
    this.state = state;
    this.opts.onStateChange?.(state, detail);
  }

  private log(line: string): void {
    this.opts.onLog?.(line);
  }
}
