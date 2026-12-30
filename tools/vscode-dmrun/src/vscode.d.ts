// Minimal ambient declarations for the VS Code Extension API used by vscode-dmrun.
// Keeps the extension completely zero-bloat with no runtime node_modules required.

declare module "vscode" {
  export interface Disposable {
    dispose(): void;
  }

  export interface CancellationToken {
    readonly isCancellationRequested: boolean;
    onCancellationRequested(listener: () => void): Disposable;
  }

  export class Uri {
    readonly scheme: string;
    readonly authority: string;
    readonly path: string;
    readonly query: string;
    readonly fragment: string;
    readonly fsPath: string;
    toString(skipEncoding?: boolean): string;
    static file(path: string): Uri;
    static parse(value: string, strict?: boolean): Uri;
  }

  export class Position {
    readonly line: number;
    readonly character: number;
    constructor(line: number, character: number);
  }

  export class Range {
    readonly start: Position;
    readonly end: Position;
    constructor(start: Position, end: Position);
    constructor(startLine: number, startCharacter: number, endLine: number, endCharacter: number);
  }

  export class Selection extends Range {
    readonly anchor: Position;
    readonly active: Position;
    readonly isEmpty: boolean;
  }

  export class Location {
    uri: Uri;
    range: Range;
    constructor(uri: Uri, rangeOrPosition: Range | Position);
  }

  export class MarkdownString {
    value: string;
    isTrusted?: boolean;
    supportHtml?: boolean;
    constructor(value?: string, supportThemeIcons?: boolean);
    appendCodeblock(value: string, language?: string): MarkdownString;
    appendMarkdown(value: string): MarkdownString;
  }

  export class Hover {
    contents: MarkdownString | MarkdownString[];
    range?: Range;
    constructor(contents: MarkdownString | MarkdownString[], range?: Range);
  }

  export enum CompletionItemKind {
    Text = 0,
    Method = 1,
    Function = 2,
    Constructor = 3,
    Field = 4,
    Variable = 5,
    Class = 6,
    Interface = 7,
    Module = 8,
    Property = 9,
    Unit = 10,
    Value = 11,
    Enum = 12,
    Keyword = 13,
    Snippet = 14,
    Color = 15,
    File = 16,
    Reference = 17,
    Folder = 18,
    EnumMember = 19,
    Constant = 20,
    Struct = 21,
    Event = 22,
    Operator = 23,
    TypeParameter = 24
  }

  export class CompletionItem {
    label: string;
    kind?: CompletionItemKind;
    detail?: string;
    documentation?: string | MarkdownString;
    sortText?: string;
    filterText?: string;
    insertText?: string;
    constructor(label: string, kind?: CompletionItemKind);
  }

  export class CompletionList {
    isIncomplete?: boolean;
    items: CompletionItem[];
    constructor(items?: CompletionItem[], isIncomplete?: boolean);
  }

  export interface CompletionContext {
    readonly triggerKind: number;
    readonly triggerCharacter?: string;
  }

  export enum SymbolKind {
    File = 0,
    Module = 1,
    Namespace = 2,
    Package = 3,
    Class = 4,
    Method = 5,
    Property = 6,
    Field = 7,
    Constructor = 8,
    Enum = 9,
    Interface = 10,
    Function = 11,
    Variable = 12,
    Constant = 13,
    String = 14,
    Number = 15,
    Boolean = 16,
    Array = 17,
    Object = 18,
    Key = 19,
    Null = 20,
    EnumMember = 21,
    Struct = 22,
    Event = 23,
    Operator = 24,
    TypeParameter = 25
  }

  export class DocumentSymbol {
    name: string;
    detail: string;
    kind: SymbolKind;
    range: Range;
    selectionRange: Range;
    children: DocumentSymbol[];
    constructor(
      name: string,
      detail: string,
      kind: SymbolKind,
      range: Range,
      selectionRange: Range
    );
  }

  export class SymbolInformation {
    name: string;
    containerName: string;
    kind: SymbolKind;
    location: Location;
    constructor(name: string, kind: SymbolKind, containerName: string, location: Location);
  }

  export enum DiagnosticSeverity {
    Error = 0,
    Warning = 1,
    Information = 2,
    Hint = 3
  }

  export class DiagnosticRelatedInformation {
    location: Location;
    message: string;
    constructor(location: Location, message: string);
  }

  export class Diagnostic {
    range: Range;
    message: string;
    severity: DiagnosticSeverity;
    source?: string;
    code?: string | number;
    relatedInformation?: DiagnosticRelatedInformation[];
    constructor(range: Range, message: string, severity?: DiagnosticSeverity);
  }

  export interface DiagnosticCollection extends Disposable {
    readonly name: string;
    set(uri: Uri, diagnostics: readonly Diagnostic[] | undefined): void;
    delete(uri: Uri): void;
    clear(): void;
  }

  export enum InlayHintKind {
    Type = 1,
    Parameter = 2
  }

  export class InlayHint {
    position: Position;
    label: string;
    kind?: InlayHintKind;
    tooltip?: string | MarkdownString;
    paddingLeft?: boolean;
    paddingRight?: boolean;
    constructor(position: Position, label: string, kind?: InlayHintKind);
  }

  export interface TextLine {
    readonly lineNumber: number;
    readonly text: string;
    readonly range: Range;
  }

  export interface TextDocument {
    readonly uri: Uri;
    readonly fileName: string;
    readonly languageId: string;
    readonly version: number;
    readonly isDirty: boolean;
    readonly lineCount: number;
    getText(range?: Range): string;
    lineAt(line: number): TextLine;
    save(): Thenable<boolean>;
  }

  export interface TextDocumentChangeEvent {
    readonly document: TextDocument;
    readonly contentChanges: readonly { text: string }[];
  }

  export interface TextEditor {
    readonly document: TextDocument;
    readonly selection: Selection;
  }

  export interface WorkspaceFolder {
    readonly uri: Uri;
    readonly name: string;
    readonly index: number;
  }

  export enum ConfigurationTarget {
    Global = 1,
    Workspace = 2,
    WorkspaceFolder = 3
  }

  export interface WorkspaceConfiguration {
    get<T>(section: string): T | undefined;
    get<T>(section: string, defaultValue: T): T;
    update?(
      section: string,
      value: unknown,
      configurationTarget?: ConfigurationTarget | boolean
    ): Thenable<void>;
  }

  export interface ConfigurationChangeEvent {
    affectsConfiguration(section: string): boolean;
  }

  export interface DocumentFilter {
    readonly language?: string;
    readonly scheme?: string;
    readonly pattern?: string;
  }

  export type DocumentSelector = DocumentFilter | readonly DocumentFilter[] | string;

  export interface OutputChannel extends Disposable {
    readonly name: string;
    append(value: string): void;
    appendLine(value: string): void;
    clear(): void;
    show(preserveFocus?: boolean): void;
  }

  export enum StatusBarAlignment {
    Left = 1,
    Right = 2
  }

  export interface StatusBarItem extends Disposable {
    alignment: StatusBarAlignment;
    priority?: number;
    text: string;
    tooltip?: string | MarkdownString;
    command?: string;
    show(): void;
    hide(): void;
  }

  export interface Terminal extends Disposable {
    readonly name: string;
    sendText(text: string, addNewLine?: boolean): void;
    show(preserveFocus?: boolean): void;
  }

  export interface TerminalOptions {
    name?: string;
    cwd?: string;
    env?: Record<string, string | null | undefined>;
  }

  export interface QuickPickItem {
    label: string;
    description?: string;
    detail?: string;
  }

  export interface QuickPickOptions {
    placeHolder?: string;
    title?: string;
  }

  export interface DebugConfiguration {
    type: string;
    name: string;
    request: string;
    [key: string]: unknown;
  }

  export interface DebugSession {
    readonly id: string;
    readonly type: string;
    readonly name: string;
    readonly workspaceFolder?: WorkspaceFolder;
    readonly configuration: DebugConfiguration;
  }

  export class DebugAdapterExecutable {
    readonly command: string;
    readonly args: string[];
    constructor(command: string, args?: string[]);
  }

  export interface DebugAdapterDescriptorFactory {
    createDebugAdapterDescriptor(
      session: DebugSession,
      executable: DebugAdapterExecutable | undefined
    ): DebugAdapterExecutable | undefined | Thenable<DebugAdapterExecutable | undefined>;
  }

  export interface DebugConfigurationProvider {
    provideDebugConfigurations?(
      folder: WorkspaceFolder | undefined,
      token?: CancellationToken
    ): DebugConfiguration[] | Thenable<DebugConfiguration[]>;
    resolveDebugConfiguration?(
      folder: WorkspaceFolder | undefined,
      debugConfiguration: DebugConfiguration,
      token?: CancellationToken
    ): DebugConfiguration | undefined | null | Thenable<DebugConfiguration | undefined | null>;
  }

  export interface Event<T> {
    (listener: (e: T) => unknown, thisArgs?: unknown, disposables?: Disposable[]): Disposable;
  }

  export class EventEmitter<T> implements Disposable {
    readonly event: Event<T>;
    fire(data: T): void;
    dispose(): void;
  }

  export class ThemeIcon {
    readonly id: string;
    constructor(id: string);
  }

  export interface Command {
    title: string;
    command: string;
    tooltip?: string;
    arguments?: unknown[];
  }

  export class CodeLens {
    range: Range;
    command?: Command;
    readonly isResolved: boolean;
    constructor(range: Range, command?: Command);
  }

  export class DocumentLink {
    range: Range;
    target?: Uri;
    tooltip?: string;
    constructor(range: Range, target?: Uri);
  }

  export class ParameterInformation {
    label: string | [number, number];
    documentation?: string | MarkdownString;
    constructor(label: string | [number, number], documentation?: string | MarkdownString);
  }

  export class SignatureInformation {
    label: string;
    documentation?: string | MarkdownString;
    parameters: ParameterInformation[];
    activeParameter?: number;
    constructor(label: string, documentation?: string | MarkdownString);
  }

  export class SignatureHelp {
    signatures: SignatureInformation[];
    activeSignature: number;
    activeParameter: number;
  }

  export class WorkspaceEdit {
    replace(uri: Uri, range: Range, newText: string): void;
    insert(uri: Uri, position: Position, newText: string): void;
    delete(uri: Uri, range: Range): void;
  }

  export class TextEdit {
    range: Range;
    newText: string;
    constructor(range: Range, newText: string);
    static replace(range: Range, newText: string): TextEdit;
    static insert(position: Position, newText: string): TextEdit;
    static delete(range: Range): TextEdit;
  }

  export interface FormattingOptions {
    tabSize: number;
    insertSpaces: boolean;
    [key: string]: boolean | number | string;
  }

  export interface DocumentFormattingEditProvider {
    provideDocumentFormattingEdits(
      document: TextDocument,
      options: FormattingOptions,
      token: CancellationToken
    ): Thenable<TextEdit[] | undefined> | TextEdit[] | undefined;
  }

  export interface DocumentRangeFormattingEditProvider {
    provideDocumentRangeFormattingEdits(
      document: TextDocument,
      range: Range,
      options: FormattingOptions,
      token: CancellationToken
    ): Thenable<TextEdit[] | undefined> | TextEdit[] | undefined;
  }

  export class CodeActionKind {
    static readonly Empty: CodeActionKind;
    static readonly QuickFix: CodeActionKind;
    static readonly Refactor: CodeActionKind;
    static readonly RefactorExtract: CodeActionKind;
    static readonly RefactorInline: CodeActionKind;
    static readonly RefactorRewrite: CodeActionKind;
    static readonly Source: CodeActionKind;
    static readonly SourceOrganizeImports: CodeActionKind;
    static readonly SourceFixAll: CodeActionKind;
    readonly value: string;
    constructor(value: string);
    append(parts: string): CodeActionKind;
    intersects(other: CodeActionKind): boolean;
    contains(other: CodeActionKind): boolean;
  }

  export class CodeAction {
    title: string;
    kind?: CodeActionKind;
    diagnostics?: Diagnostic[];
    isPreferred?: boolean;
    edit?: WorkspaceEdit;
    command?: Command;
    constructor(title: string, kind?: CodeActionKind);
  }

  export interface CodeActionContext {
    readonly diagnostics: readonly Diagnostic[];
    readonly only?: CodeActionKind;
    readonly triggerKind?: number;
  }

  export interface CodeActionProviderMetadata {
    readonly providedCodeActionKinds?: readonly CodeActionKind[];
  }

  export interface CodeActionProvider<T extends CodeAction = CodeAction> {
    provideCodeActions(
      document: TextDocument,
      range: Range | Selection,
      context: CodeActionContext,
      token: CancellationToken
    ): Thenable<(Command | T)[] | undefined> | (Command | T)[] | undefined;
    resolveCodeAction?(
      codeAction: T,
      token: CancellationToken
    ): Thenable<T | undefined> | T | undefined;
  }

  export class CallHierarchyItem {
    kind: SymbolKind;
    name: string;
    detail: string;
    uri: Uri;
    range: Range;
    selectionRange: Range;
    data?: unknown;
    constructor(
      kind: SymbolKind,
      name: string,
      detail: string,
      uri: Uri,
      range: Range,
      selectionRange: Range
    );
  }

  export class CallHierarchyIncomingCall {
    from: CallHierarchyItem;
    fromRanges: Range[];
    constructor(from: CallHierarchyItem, fromRanges: Range[]);
  }

  export class CallHierarchyOutgoingCall {
    to: CallHierarchyItem;
    fromRanges: Range[];
    constructor(to: CallHierarchyItem, fromRanges: Range[]);
  }

  export interface CallHierarchyProvider {
    prepareCallHierarchy(
      document: TextDocument,
      position: Position,
      token: CancellationToken
    ):
      | Thenable<CallHierarchyItem | CallHierarchyItem[] | undefined>
      | CallHierarchyItem
      | CallHierarchyItem[]
      | undefined;
    provideCallHierarchyIncomingCalls(
      item: CallHierarchyItem,
      token: CancellationToken
    ): Thenable<CallHierarchyIncomingCall[] | undefined> | CallHierarchyIncomingCall[] | undefined;
    provideCallHierarchyOutgoingCalls(
      item: CallHierarchyItem,
      token: CancellationToken
    ): Thenable<CallHierarchyOutgoingCall[] | undefined> | CallHierarchyOutgoingCall[] | undefined;
  }

  export enum TestRunProfileKind {
    Run = 1,
    Debug = 2,
    Coverage = 3
  }

  export class TestMessage {
    message: string | MarkdownString;
    expectedOutput?: string;
    actualOutput?: string;
    location?: Location;
    constructor(message: string | MarkdownString);
  }

  export interface TestItemCollection extends Iterable<[id: string, testItem: TestItem]> {
    readonly size: number;
    replace(items: readonly TestItem[]): void;
    forEach(
      callback: (item: TestItem, collection: TestItemCollection) => unknown,
      thisArg?: unknown
    ): void;
    add(item: TestItem): void;
    delete(itemId: string): void;
    get(itemId: string): TestItem | undefined;
  }

  export interface TestItem {
    readonly id: string;
    readonly uri?: Uri;
    readonly children: TestItemCollection;
    readonly parent?: TestItem;
    label: string;
    description?: string;
    sortText?: string;
    canResolveChildren: boolean;
    busy: boolean;
    error?: string | MarkdownString;
    range?: Range;
  }

  export class TestRunRequest {
    readonly include?: readonly TestItem[];
    readonly exclude?: readonly TestItem[];
    readonly profile?: TestRunProfile;
    constructor(
      include?: readonly TestItem[],
      exclude?: readonly TestItem[],
      profile?: TestRunProfile
    );
  }

  export interface TestRun {
    readonly name?: string;
    readonly token: CancellationToken;
    readonly isPersisted: boolean;
    enqueued(test: TestItem): void;
    started(test: TestItem): void;
    skipped(test: TestItem): void;
    failed(
      test: TestItem,
      message: TestMessage | readonly TestMessage[],
      duration?: number
    ): void;
    errored(
      test: TestItem,
      message: TestMessage | readonly TestMessage[],
      duration?: number
    ): void;
    passed(test: TestItem, duration?: number): void;
    appendOutput(output: string, location?: Location, test?: TestItem): void;
    end(): void;
  }

  export interface TestRunProfile extends Disposable {
    label: string;
    readonly kind: TestRunProfileKind;
    isDefault: boolean;
    runHandler: (request: TestRunRequest, token: CancellationToken) => Thenable<void> | void;
  }

  export interface TestController extends Disposable {
    readonly id: string;
    label: string;
    readonly items: TestItemCollection;
    refreshHandler?: (token: CancellationToken) => Thenable<void> | void;
    resolveHandler?: (item: TestItem | undefined) => Thenable<void> | void;
    createRunProfile(
      label: string,
      kind: TestRunProfileKind,
      runHandler: (request: TestRunRequest, token: CancellationToken) => Thenable<void> | void,
      isDefault?: boolean
    ): TestRunProfile;
    createTestRun(request: TestRunRequest, name?: string, persist?: boolean): TestRun;
    createTestItem(id: string, label: string, uri?: Uri): TestItem;
  }

  export class SemanticTokensLegend {
    readonly tokenTypes: string[];
    readonly tokenModifiers: string[];
    constructor(tokenTypes: string[], tokenModifiers?: string[]);
  }

  export class SemanticTokens {
    readonly resultId?: string;
    readonly data: Uint32Array;
    constructor(data: Uint32Array, resultId?: string);
  }

  export enum TreeItemCollapsibleState {
    None = 0,
    Collapsed = 1,
    Expanded = 2
  }

  export class TreeItem {
    id?: string;
    label?: string;
    description?: string | boolean;
    tooltip?: string | MarkdownString;
    collapsibleState?: TreeItemCollapsibleState;
    command?: Command;
    contextValue?: string;
    iconPath?: ThemeIcon | Uri | { light: Uri; dark: Uri };
    resourceUri?: Uri;
    constructor(label: string, collapsibleState?: TreeItemCollapsibleState);
  }

  export interface TreeDataProvider<T> {
    onDidChangeTreeData?: Event<T | undefined | null | void>;
    getTreeItem(element: T): TreeItem | Thenable<TreeItem>;
    getChildren(element?: T): T[] | Thenable<T[]>;
    getParent?(element: T): T | undefined | Thenable<T | undefined>;
  }

  export interface TreeView<T> extends Disposable {
    readonly selection: readonly T[];
    reveal(element: T, options?: { select?: boolean; focus?: boolean; expand?: boolean | number }): Thenable<void>;
    message?: string;
    description?: string;
  }

  export interface InputBoxOptions {
    title?: string;
    prompt?: string;
    placeHolder?: string;
    value?: string;
    validateInput?(value: string): string | undefined | null | Thenable<string | undefined | null>;
  }

  export interface WebviewOptions {
    enableScripts?: boolean;
    localResourceRoots?: readonly Uri[];
  }

  export interface Webview {
    options: WebviewOptions;
    html: string;
    readonly cspSource: string;
    postMessage(message: unknown): Thenable<boolean>;
    onDidReceiveMessage: Event<unknown>;
    asWebviewUri(localResource: Uri): Uri;
  }

  export enum ViewColumn {
    Active = -1,
    Beside = -2,
    One = 1,
    Two = 2,
    Three = 3
  }

  export interface WebviewPanel extends Disposable {
    readonly viewType: string;
    title: string;
    readonly webview: Webview;
    readonly visible: boolean;
    readonly active: boolean;
    reveal(viewColumn?: ViewColumn, preserveFocus?: boolean): void;
    onDidDispose: Event<void>;
  }

  export interface CustomDocument {
    readonly uri: Uri;
    dispose(): void;
  }

  export interface CustomDocumentOpenContext {
    readonly backupId?: string;
  }

  export interface CustomDocumentBackup {
    readonly id: string;
    delete(): void;
  }

  export interface CustomDocumentBackupContext {
    readonly destination: Uri;
  }

  export interface CustomDocumentEditEvent<T extends CustomDocument = CustomDocument> {
    readonly document: T;
    undo(): Thenable<void> | void;
    redo(): Thenable<void> | void;
    readonly label?: string;
  }

  export interface CustomReadonlyEditorProvider<T extends CustomDocument = CustomDocument> {
    openCustomDocument(
      uri: Uri,
      openContext: CustomDocumentOpenContext,
      token: CancellationToken
    ): Thenable<T> | T;
    resolveCustomEditor(
      document: T,
      webviewPanel: WebviewPanel,
      token: CancellationToken
    ): Thenable<void> | void;
  }

  export interface CustomEditorProvider<T extends CustomDocument = CustomDocument>
    extends CustomReadonlyEditorProvider<T> {
    readonly onDidChangeCustomDocument: Event<CustomDocumentEditEvent<T>>;
    saveCustomDocument(document: T, cancellation: CancellationToken): Thenable<void>;
    saveCustomDocumentAs(document: T, destination: Uri, cancellation: CancellationToken): Thenable<void>;
    revertCustomDocument(document: T, cancellation: CancellationToken): Thenable<void>;
    backupCustomDocument(
      document: T,
      context: CustomDocumentBackupContext,
      cancellation: CancellationToken
    ): Thenable<CustomDocumentBackup>;
  }

  export enum ProgressLocation {
    SourceControl = 1,
    Window = 10,
    Notification = 15
  }

  export interface ExtensionContext {
    readonly subscriptions: Disposable[];
    readonly extensionPath: string;
    readonly extensionUri?: Uri;
    readonly globalStorageUri?: Uri;
  }

  export namespace workspace {
    export const workspaceFolders: readonly WorkspaceFolder[] | undefined;
    export const textDocuments: readonly TextDocument[];
    export function getConfiguration(section?: string): WorkspaceConfiguration;
    export function applyEdit(edit: WorkspaceEdit): Thenable<boolean>;
    export function openTextDocument(uri: Uri): Thenable<TextDocument>;
    export function onDidOpenTextDocument(listener: (doc: TextDocument) => void): Disposable;
    export function onDidChangeTextDocument(
      listener: (event: TextDocumentChangeEvent) => void
    ): Disposable;
    export function onDidSaveTextDocument(listener: (doc: TextDocument) => void): Disposable;
    export function onDidCloseTextDocument(listener: (doc: TextDocument) => void): Disposable;
    export function onDidChangeConfiguration(
      listener: (event: ConfigurationChangeEvent) => void
    ): Disposable;
  }

  export namespace window {
    export const activeTextEditor: TextEditor | undefined;
    export const terminals: readonly Terminal[];
    export function createOutputChannel(name: string): OutputChannel;
    export function createStatusBarItem(
      alignment?: StatusBarAlignment,
      priority?: number
    ): StatusBarItem;
    export function createTerminal(options?: TerminalOptions): Terminal;
    export function createTreeView<T>(
      viewId: string,
      options: { treeDataProvider: TreeDataProvider<T>; showCollapseAll?: boolean }
    ): TreeView<T>;
    export function createWebviewPanel(
      viewType: string,
      title: string,
      showOptions: ViewColumn | { viewColumn: ViewColumn; preserveFocus?: boolean },
      options?: WebviewOptions & { retainContextWhenHidden?: boolean }
    ): WebviewPanel;
    export function registerCustomEditorProvider<T extends CustomDocument>(
      viewType: string,
      provider: CustomEditorProvider<T> | CustomReadonlyEditorProvider<T>,
      options?: { webviewOptions?: { retainContextWhenHidden?: boolean }; supportsMultipleEditorsPerDocument?: boolean }
    ): Disposable;
    export function withProgress<R>(
      options: { location: ProgressLocation; title?: string; cancellable?: boolean },
      task: (
        progress: { report(value: { message?: string; increment?: number }): void },
        token: CancellationToken
      ) => Thenable<R>
    ): Thenable<R>;
    export function showTextDocument(
      documentOrUri: TextDocument | Uri,
      options?: { selection?: Range; preview?: boolean; viewColumn?: ViewColumn }
    ): Thenable<TextEditor>;
    export function showInformationMessage<T extends string>(
      message: string,
      ...items: T[]
    ): Thenable<T | undefined>;
    export function showWarningMessage<T extends string>(
      message: string,
      ...items: T[]
    ): Thenable<T | undefined>;
    export function showErrorMessage<T extends string>(
      message: string,
      ...items: T[]
    ): Thenable<T | undefined>;
    export function showQuickPick<T extends QuickPickItem>(
      items: readonly T[],
      options?: QuickPickOptions
    ): Thenable<T | undefined>;
    export function showInputBox(options?: InputBoxOptions): Thenable<string | undefined>;
    export function showOpenDialog(options?: {
      canSelectMany?: boolean;
      filters?: Record<string, string[]>;
      openLabel?: string;
    }): Thenable<Uri[] | undefined>;
    export function showSaveDialog(options?: {
      defaultUri?: Uri;
      filters?: Record<string, string[]>;
      saveLabel?: string;
    }): Thenable<Uri | undefined>;
  }

  export namespace commands {
    export function registerCommand(
      command: string,
      callback: (...args: unknown[]) => unknown
    ): Disposable;
    export function executeCommand<T = unknown>(command: string, ...rest: unknown[]): Thenable<T>;
  }

  export namespace languages {
    export function createDiagnosticCollection(name?: string): DiagnosticCollection;
    export function registerCompletionItemProvider(
      selector: DocumentSelector,
      provider: {
        provideCompletionItems(
          document: TextDocument,
          position: Position,
          token: CancellationToken,
          context: CompletionContext
        ): Thenable<CompletionItem[] | CompletionList | undefined> | CompletionItem[] | undefined;
      },
      ...triggerCharacters: string[]
    ): Disposable;
    export function registerDefinitionProvider(
      selector: DocumentSelector,
      provider: {
        provideDefinition(
          document: TextDocument,
          position: Position,
          token: CancellationToken
        ): Thenable<Location | Location[] | undefined> | Location | Location[] | undefined;
      }
    ): Disposable;
    export function registerTypeDefinitionProvider(
      selector: DocumentSelector,
      provider: {
        provideTypeDefinition(
          document: TextDocument,
          position: Position,
          token: CancellationToken
        ): Thenable<Location | Location[] | undefined> | Location | Location[] | undefined;
      }
    ): Disposable;
    export function registerImplementationProvider(
      selector: DocumentSelector,
      provider: {
        provideImplementation(
          document: TextDocument,
          position: Position,
          token: CancellationToken
        ): Thenable<Location | Location[] | undefined> | Location | Location[] | undefined;
      }
    ): Disposable;
    export function registerReferenceProvider(
      selector: DocumentSelector,
      provider: {
        provideReferences(
          document: TextDocument,
          position: Position,
          context: { includeDeclaration: boolean },
          token: CancellationToken
        ): Thenable<Location[] | undefined> | Location[] | undefined;
      }
    ): Disposable;
    export function registerHoverProvider(
      selector: DocumentSelector,
      provider: {
        provideHover(
          document: TextDocument,
          position: Position,
          token: CancellationToken
        ): Thenable<Hover | undefined> | Hover | undefined;
      }
    ): Disposable;
    export function registerSignatureHelpProvider(
      selector: DocumentSelector,
      provider: {
        provideSignatureHelp(
          document: TextDocument,
          position: Position,
          token: CancellationToken
        ): Thenable<SignatureHelp | undefined> | SignatureHelp | undefined;
      },
      ...triggerCharacters: string[]
    ): Disposable;
    export function registerRenameProvider(
      selector: DocumentSelector,
      provider: {
        prepareRename?(
          document: TextDocument,
          position: Position,
          token: CancellationToken
        ): Thenable<Range | { range: Range; placeholder: string } | undefined> | undefined;
        provideRenameEdits(
          document: TextDocument,
          position: Position,
          newName: string,
          token: CancellationToken
        ): Thenable<WorkspaceEdit | undefined> | WorkspaceEdit | undefined;
      }
    ): Disposable;
    export function registerDocumentSemanticTokensProvider(
      selector: DocumentSelector,
      provider: {
        onDidChangeSemanticTokens?: Event<void>;
        provideDocumentSemanticTokens(
          document: TextDocument,
          token: CancellationToken
        ): Thenable<SemanticTokens | undefined> | SemanticTokens | undefined;
      },
      legend: SemanticTokensLegend
    ): Disposable;
    export function registerCodeLensProvider(
      selector: DocumentSelector,
      provider: {
        onDidChangeCodeLenses?: Event<void>;
        provideCodeLenses(
          document: TextDocument,
          token: CancellationToken
        ): Thenable<CodeLens[] | undefined> | CodeLens[] | undefined;
      }
    ): Disposable;
    export function registerDocumentLinkProvider(
      selector: DocumentSelector,
      provider: {
        provideDocumentLinks(
          document: TextDocument,
          token: CancellationToken
        ): Thenable<DocumentLink[] | undefined> | DocumentLink[] | undefined;
      }
    ): Disposable;
    export function registerDocumentSymbolProvider(
      selector: DocumentSelector,
      provider: {
        provideDocumentSymbols(
          document: TextDocument,
          token: CancellationToken
        ): Thenable<DocumentSymbol[] | undefined> | DocumentSymbol[] | undefined;
      }
    ): Disposable;
    export function registerWorkspaceSymbolProvider(provider: {
      provideWorkspaceSymbols(
        query: string,
        token: CancellationToken
      ): Thenable<SymbolInformation[] | undefined> | SymbolInformation[] | undefined;
    }): Disposable;
    export function registerInlayHintsProvider(
      selector: DocumentSelector,
      provider: {
        provideInlayHints(
          document: TextDocument,
          range: Range,
          token: CancellationToken
        ): Thenable<InlayHint[] | undefined> | InlayHint[] | undefined;
      }
    ): Disposable;
    export function registerDocumentFormattingEditProvider(
      selector: DocumentSelector,
      provider: DocumentFormattingEditProvider
    ): Disposable;
    export function registerDocumentRangeFormattingEditProvider(
      selector: DocumentSelector,
      provider: DocumentRangeFormattingEditProvider
    ): Disposable;
    export function registerCodeActionsProvider(
      selector: DocumentSelector,
      provider: CodeActionProvider,
      metadata?: CodeActionProviderMetadata
    ): Disposable;
    export function registerCallHierarchyProvider(
      selector: DocumentSelector,
      provider: CallHierarchyProvider
    ): Disposable;
  }

  export namespace tests {
    export function createTestController(id: string, label: string): TestController;
  }

  export namespace debug {
    export function registerDebugAdapterDescriptorFactory(
      debugType: string,
      factory: DebugAdapterDescriptorFactory
    ): Disposable;
    export function registerDebugConfigurationProvider(
      debugType: string,
      provider: DebugConfigurationProvider
    ): Disposable;
    export function startDebugging(
      folder: WorkspaceFolder | undefined,
      nameOrConfiguration: string | DebugConfiguration
    ): Thenable<boolean>;
  }

  export namespace env {
    export const language: string;
    export const shell: string | undefined;
    export function openExternal(target: Uri): Thenable<boolean>;
    export const clipboard: {
      writeText(value: string): Thenable<void>;
      readText(): Thenable<string>;
    };
  }
}
