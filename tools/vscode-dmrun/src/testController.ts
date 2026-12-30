import * as vscode from "vscode";
import { spawn } from "child_process";
import * as path from "path";

export interface DmUnitTestInfo {
  id: string;
  name: string;
  type_path: string;
  file: string;
  abs_path: string;
  line: number;
  run_line?: number;
  group?: string;
}

export interface DmUnitTestsResponse {
  dme_path: string;
  requires_unit_tests_define: boolean;
  total: number;
  tests: DmUnitTestInfo[];
}

export interface DmTestControllerDeps {
  discoverUnitTests: () => Promise<DmUnitTestsResponse | null>;
  resolveRunConfig: () => Promise<{
    dmrunBin: string;
    dmePath: string;
    defines: string[];
    cwd: string;
  } | null>;
  startDebugTest?: (test: DmUnitTestInfo) => Promise<void>;
  log: (msg: string) => void;
}

export interface ParsedTestLocation {
  file: string;
  line: number;
}

export interface ParsedDmTestOutcome {
  name: string;
  status: "passed" | "failed" | "skipped" | "unknown";
  durationMs?: number;
  messages: string[];
  location?: ParsedTestLocation;
}

export interface ParsedDmTestOutput {
  results: Record<string, ParsedDmTestOutcome>;
  globalErrors: string[];
  passedCount: number;
  failedCount: number;
  skippedCount: number;
}

const FILE_LINE_COLON_RE = /([A-Za-z0-9_./\\-]+\.dm(?:e)?):(\d+)/;
const FILE_LINE_COMMA_RE = /([A-Za-z0-9_./\\-]+\.dm(?:e)?),\s*(?:line\s+)?(\d+)/i;
const DURATION_RE = /(?:\(|\[|\bin\s+)(\d+(?:\.\d+)?)\s*(ms|s)\b/i;
const UNIT_TEST_PATH_RE = /(\/datum\/unit_test\/[A-Za-z0-9_/]+)/;
const PASS_LINE_RE = /^\s*(?:\[\s*PASS(?:ED)?\s*\]|PASS(?:ED)?\b|✓|✔|SUCCEEDED\b)[:\-\s]*(.*)$/i;
const FAIL_LINE_RE = /^\s*(?:\[\s*FAIL(?:ED|URE)?\s*\]|FAIL(?:ED|URE)?\b|✗|✘)[:\-\s]*(.*)$/i;
const SKIP_LINE_RE = /^\s*(?:\[\s*SKIP(?:PED)?\s*\]|SKIP(?:PED)?\b)[:\-\s]*(.*)$/i;
const INLINE_PASS_RE = /\bPASS(?:ED)?\s*:\s*(\/datum\/unit_test\/[\w/]+|[\w.-]+)/i;
const INLINE_FAIL_RE = /\bFAIL(?:ED|URE)?\s*:\s*(\/datum\/unit_test\/[\w/]+|[\w.-]+)/i;
const INLINE_SKIP_RE = /\bSKIP(?:PED)?\s*:\s*(\/datum\/unit_test\/[\w/]+|[\w.-]+)/i;
const START_TEST_RE =
  /(?:Running|Starting|Executing)\s+(?:unit\s+test\s+)?(\/datum\/unit_test\/[\w/]+|[\w.-]+)/i;
const ASSERT_RE = /\b(TEST_ASSERT\w*|TEST_FAIL|FAIL_TEST|Assertion failed)\b/i;
const RUNTIME_RE = /\b(runtime error|Runtime in\b|RUNTIME:)/i;

function extractLocation(line: string): ParsedTestLocation | undefined {
  const colonMatch = FILE_LINE_COLON_RE.exec(line);
  if (colonMatch) {
    const ln = Number.parseInt(colonMatch[2], 10);
    if (Number.isFinite(ln) && ln > 0) {
      return { file: colonMatch[1], line: ln };
    }
  }
  const commaMatch = FILE_LINE_COMMA_RE.exec(line);
  if (commaMatch) {
    const ln = Number.parseInt(commaMatch[2], 10);
    if (Number.isFinite(ln) && ln > 0) {
      return { file: commaMatch[1], line: ln };
    }
  }
  return undefined;
}

function extractDurationMs(line: string): number | undefined {
  const m = DURATION_RE.exec(line);
  if (!m) {
    return undefined;
  }
  const value = Number.parseFloat(m[1]);
  if (!Number.isFinite(value) || value < 0) {
    return undefined;
  }
  return m[2].toLowerCase() === "s" ? Math.round(value * 1000) : Math.round(value);
}

function shortTestName(raw: string): string {
  const trimmed = raw.trim().replace(/\/(?:Run|Destroy|New)$/i, "");
  const parts = trimmed.split("/").filter(Boolean);
  return parts.length > 0 ? parts[parts.length - 1] : trimmed;
}

/**
 * Pure parser for DM / SS13 / DMRun headless unit test output.
 * Extracts per-test pass/fail/skip status, durations, assertion/runtime messages,
 * and `file:line` failure locations.
 */
export function parseDmTestOutput(output: string, testNames: string[]): ParsedDmTestOutput {
  const results: Record<string, ParsedDmTestOutcome> = {};
  const aliasToCanonical = new Map<string, string>();
  const lowerAliasToCanonical = new Map<string, string>();

  const registerTest = (canonical: string) => {
    if (!results[canonical]) {
      results[canonical] = {
        name: canonical,
        status: "unknown",
        messages: []
      };
    }
    const short = shortTestName(canonical);
    const fullPath = canonical.startsWith("/") ? canonical : `/datum/unit_test/${short}`;
    for (const alias of [canonical, short, fullPath]) {
      if (!alias) {
        continue;
      }
      if (!aliasToCanonical.has(alias)) {
        aliasToCanonical.set(alias, canonical);
      }
      const lower = alias.toLowerCase();
      if (!lowerAliasToCanonical.has(lower)) {
        lowerAliasToCanonical.set(lower, canonical);
      }
    }
  };

  for (const name of testNames) {
    registerTest(name);
  }

  const resolveMentionedTest = (text: string): string | null => {
    // 1. Explicit /datum/unit_test/<name> match first.
    const pathMatch = UNIT_TEST_PATH_RE.exec(text);
    if (pathMatch) {
      const cleaned = pathMatch[1].replace(/\/(?:Run|Destroy|New)$/i, "");
      const direct =
        aliasToCanonical.get(cleaned) ??
        aliasToCanonical.get(shortTestName(cleaned)) ??
        lowerAliasToCanonical.get(cleaned.toLowerCase()) ??
        lowerAliasToCanonical.get(shortTestName(cleaned).toLowerCase());
      if (direct) {
        return direct;
      }
      if (testNames.length === 0) {
        const dynamicKey = shortTestName(cleaned);
        registerTest(dynamicKey);
        return dynamicKey;
      }
    }

    // 2. Token match against known test names.
    const tokens = text.split(/[\s:,()[\]{}'"]+/).filter(Boolean);
    for (const tok of tokens) {
      const hit = aliasToCanonical.get(tok) ?? lowerAliasToCanonical.get(tok.toLowerCase());
      if (hit) {
        return hit;
      }
    }
    return null;
  };

  const singleFallback = testNames.length === 1 ? testNames[0] : null;
  const globalErrors: string[] = [];
  let activeTest: string | null = singleFallback;
  let lastFailedTest: string | null = null;
  let pendingFailures: Array<{ line: string; location?: ParsedTestLocation }> = [];

  const ensureOutcome = (canonical: string): ParsedDmTestOutcome => {
    if (!results[canonical]) {
      registerTest(canonical);
    }
    return results[canonical];
  };

  const flushPendingInto = (outcome: ParsedDmTestOutcome) => {
    for (const pending of pendingFailures) {
      if (pending.location && !outcome.location) {
        outcome.location = pending.location;
      }
      outcome.messages.push(pending.line);
    }
    pendingFailures = [];
  };

  const lines = output.split(/\r?\n/);
  for (const rawLine of lines) {
    const line = rawLine.trim();
    if (!line) {
      continue;
    }

    const loc = extractLocation(line);
    const dur = extractDurationMs(line);

    // Track test start banners.
    const startMatch = START_TEST_RE.exec(line);
    if (startMatch) {
      const target = resolveMentionedTest(startMatch[1]);
      if (target) {
        activeTest = target;
        lastFailedTest = null;
      }
    }

    // 1. PASS lines
    const passMatch = PASS_LINE_RE.exec(line) ?? INLINE_PASS_RE.exec(line);
    if (passMatch) {
      const target = resolveMentionedTest(passMatch[1] ?? line) ?? activeTest;
      if (target) {
        const outcome = ensureOutcome(target);
        // Never overwrite an explicit failure with a pass.
        if (outcome.status !== "failed") {
          outcome.status = "passed";
        }
        if (dur !== undefined) {
          outcome.durationMs = dur;
        }
        activeTest = singleFallback;
        lastFailedTest = null;
        pendingFailures = [];
        continue;
      }
    }

    // 2. FAIL lines
    const failMatch = FAIL_LINE_RE.exec(line) ?? INLINE_FAIL_RE.exec(line);
    if (failMatch) {
      const target = resolveMentionedTest(failMatch[1] ?? line) ?? activeTest ?? singleFallback;
      if (target) {
        const outcome = ensureOutcome(target);
        outcome.status = "failed";
        if (dur !== undefined) {
          outcome.durationMs = dur;
        }
        flushPendingInto(outcome);
        if (loc && !outcome.location) {
          outcome.location = loc;
        }
        outcome.messages.push(line);
        activeTest = singleFallback;
        lastFailedTest = target;
      } else {
        globalErrors.push(line);
      }
      continue;
    }

    // 3. SKIP lines
    const skipMatch = SKIP_LINE_RE.exec(line) ?? INLINE_SKIP_RE.exec(line);
    if (skipMatch) {
      const target = resolveMentionedTest(skipMatch[1] ?? line) ?? activeTest;
      if (target) {
        const outcome = ensureOutcome(target);
        if (outcome.status === "unknown") {
          outcome.status = "skipped";
        }
        if (dur !== undefined) {
          outcome.durationMs = dur;
        }
        activeTest = singleFallback;
        lastFailedTest = null;
        pendingFailures = [];
        continue;
      }
    }

    // 4. TEST_ASSERT / assertion failures
    if (ASSERT_RE.test(line)) {
      const target = resolveMentionedTest(line) ?? activeTest;
      if (target) {
        const outcome = ensureOutcome(target);
        outcome.status = "failed";
        if (loc && !outcome.location) {
          outcome.location = loc;
        }
        outcome.messages.push(line);
        lastFailedTest = target;
      } else {
        pendingFailures.push({ line, location: loc });
      }
      continue;
    }

    // 5. Runtime errors
    if (RUNTIME_RE.test(line)) {
      const target = resolveMentionedTest(line) ?? activeTest;
      if (target) {
        const outcome = ensureOutcome(target);
        outcome.status = "failed";
        if (loc && !outcome.location) {
          outcome.location = loc;
        }
        outcome.messages.push(line);
        lastFailedTest = target;
      } else {
        pendingFailures.push({ line, location: loc });
      }
      globalErrors.push(line);
      continue;
    }

    // 6. Follow-up stack/location lines for an active or just-failed test
    const mentioned = resolveMentionedTest(line);
    if (mentioned) {
      activeTest = mentioned;
    }
    const detailTarget =
      (activeTest && results[activeTest]?.status === "failed" ? activeTest : null) ?? lastFailedTest;
    if (detailTarget && results[detailTarget]?.status === "failed") {
      const outcome = results[detailTarget];
      if (loc && !outcome.location) {
        outcome.location = loc;
      }
      if (
        loc ||
        /^\s*(?:at\b|source file:|proc name:|Expected\b|Actual\b|Got\b)/i.test(line)
      ) {
        outcome.messages.push(line);
      }
    }
  }

  for (const leftover of pendingFailures) {
    if (!globalErrors.includes(leftover.line)) {
      globalErrors.push(leftover.line);
    }
  }

  let passedCount = 0;
  let failedCount = 0;
  let skippedCount = 0;
  for (const outcome of Object.values(results)) {
    if (outcome.status === "passed") passedCount += 1;
    else if (outcome.status === "failed") failedCount += 1;
    else if (outcome.status === "skipped") skippedCount += 1;
  }

  return { results, globalErrors, passedCount, failedCount, skippedCount };
}

function deriveGroupName(test: DmUnitTestInfo): string {
  if (test.group && test.group.trim()) {
    return test.group.trim();
  }
  const normalized = (test.file || test.abs_path || "").replace(/\\/g, "/");
  const marker = "/unit_tests/";
  const idx = normalized.toLowerCase().indexOf(marker);
  if (idx >= 0) {
    const rest = normalized.slice(idx + marker.length);
    const slashIdx = rest.lastIndexOf("/");
    if (slashIdx > 0) {
      return rest.slice(0, slashIdx);
    }
    return rest || "unit_tests";
  }
  const base = path.basename(normalized);
  return base || "unit_tests";
}

function dedupeDefinesWithUnitTests(defines: readonly string[]): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  const add = (spec: string) => {
    const trimmed = spec.trim();
    if (!trimmed) {
      return;
    }
    const key = trimmed.split("=")[0].trim();
    if (!key || seen.has(key)) {
      return;
    }
    seen.add(key);
    out.push(trimmed);
  };

  add("UNIT_TESTS");
  for (const d of defines) {
    add(d);
  }
  return out;
}

function toTerminalOutput(text: string): string {
  return text.replace(/\r?\n/g, "\r\n");
}

/**
 * Native VS Code Test Explorer controller for DM / SS13 `/datum/unit_test` suites.
 */
export class DmUnitTestController implements vscode.Disposable {
  private readonly deps: DmTestControllerDeps;
  private readonly controller: vscode.TestController | null = null;
  private readonly profiles: vscode.TestRunProfile[] = [];
  private readonly testInfoById = new Map<string, DmUnitTestInfo>();
  private readonly testItemById = new Map<string, vscode.TestItem>();

  constructor(deps: DmTestControllerDeps) {
    this.deps = deps;

    if (typeof vscode.tests?.createTestController !== "function") {
      this.deps.log("[tests] VS Code Testing API unavailable; DMRun Test Explorer disabled.");
      return;
    }

    const controller = vscode.tests.createTestController("dmrun.unitTests", "DMRun Unit Tests");
    this.controller = controller;

    controller.refreshHandler = async () => {
      await this.refresh();
    };
    controller.resolveHandler = async (item) => {
      if (!item) {
        await this.refresh();
      }
    };

    const runProfile = controller.createRunProfile(
      "Run DM Unit Tests",
      vscode.TestRunProfileKind.Run,
      async (request, token) => {
        await this.handleRun(request, token);
      },
      true
    );

    const debugProfile = controller.createRunProfile(
      "Debug DM Unit Test",
      vscode.TestRunProfileKind.Debug,
      async (request, token) => {
        await this.handleDebug(request, token);
      },
      false
    );

    this.profiles.push(runProfile, debugProfile);
  }

  async refresh(): Promise<void> {
    if (!this.controller) {
      return;
    }
    try {
      const response = await this.deps.discoverUnitTests();
      this.testInfoById.clear();
      this.testItemById.clear();

      if (!response || !Array.isArray(response.tests) || response.tests.length === 0) {
        this.controller.items.replace([]);
        if (response?.requires_unit_tests_define) {
          this.deps.log(
            "[tests] 0 unit tests indexed (project guards tests behind #ifdef UNIT_TESTS; add UNIT_TESTS to dmrun.defines to index all tests)."
          );
        }
        return;
      }

      const grouped = new Map<string, DmUnitTestInfo[]>();
      for (const t of response.tests) {
        const grp = deriveGroupName(t);
        let bucket = grouped.get(grp);
        if (!bucket) {
          bucket = [];
          grouped.set(grp, bucket);
        }
        bucket.push(t);
      }

      const rootItems: vscode.TestItem[] = [];
      const sortedGroups = Array.from(grouped.entries()).sort(([a], [b]) => a.localeCompare(b));

      for (const [groupName, tests] of sortedGroups) {
        const groupId = `group:${groupName}`;
        const groupItem = this.controller.createTestItem(groupId, groupName);
        groupItem.canResolveChildren = false;
        groupItem.description = `${tests.length}`;

        const sortedTests = [...tests].sort((a, b) => a.name.localeCompare(b.name));
        for (const info of sortedTests) {
          const itemId = info.id || info.type_path || `${groupName}:${info.name}`;
          const uri = info.abs_path ? vscode.Uri.file(info.abs_path) : undefined;
          const item = this.controller.createTestItem(itemId, info.name, uri);
          const line1 = info.line > 0 ? info.line : info.run_line ?? 1;
          const line0 = Math.max(0, line1 - 1);
          item.range = new vscode.Range(line0, 0, line0, 80);
          item.description = info.file
            ? `${path.basename(info.file)}:${line1}`
            : info.type_path;
          item.canResolveChildren = false;

          groupItem.children.add(item);
          this.testInfoById.set(itemId, info);
          this.testItemById.set(itemId, item);
        }

        rootItems.push(groupItem);
      }

      this.controller.items.replace(rootItems);
      this.deps.log(
        `[tests] discovered ${response.tests.length} DM unit test(s) across ${rootItems.length} group(s).`
      );
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      this.deps.log(`[tests] discovery failed: ${msg}`);
    }
  }

  dispose(): void {
    for (const profile of this.profiles) {
      profile.dispose();
    }
    this.profiles.length = 0;
    this.controller?.dispose();
    this.testInfoById.clear();
    this.testItemById.clear();
  }

  private collectTargetTests(
    request: vscode.TestRunRequest
  ): Array<{ item: vscode.TestItem; info: DmUnitTestInfo }> {
    if (!this.controller) {
      return [];
    }
    const excluded = new Set<string>((request.exclude ?? []).map((item) => item.id));
    const seen = new Set<string>();
    const targets: Array<{ item: vscode.TestItem; info: DmUnitTestInfo }> = [];

    const visit = (item: vscode.TestItem) => {
      if (excluded.has(item.id)) {
        return;
      }
      const info = this.testInfoById.get(item.id);
      if (info) {
        if (!seen.has(item.id)) {
          seen.add(item.id);
          targets.push({ item, info });
        }
        return;
      }
      item.children.forEach((child) => visit(child));
    };

    if (request.include && request.include.length > 0) {
      for (const item of request.include) {
        visit(item);
      }
    } else {
      this.controller.items.forEach((item) => visit(item));
    }

    return targets;
  }

  private async handleRun(
    request: vscode.TestRunRequest,
    token: vscode.CancellationToken
  ): Promise<void> {
    if (!this.controller) {
      return;
    }

    if (this.testInfoById.size === 0) {
      await this.refresh();
    }

    const targets = this.collectTargetTests(request);
    const run = this.controller.createTestRun(request, "DMRun Unit Tests");

    if (targets.length === 0) {
      run.appendOutput("DMRun: No unit tests selected or discovered.\r\n");
      run.end();
      return;
    }

    for (const { item } of targets) {
      run.enqueued(item);
    }

    const cfg = await this.deps.resolveRunConfig();
    if (!cfg) {
      const msg = new vscode.TestMessage(
        "DMRun: Could not resolve `dmrun` binary or active `.dme` project. Check `dmrun.binPath` and active `.dme`."
      );
      run.appendOutput(`${String(msg.message)}\r\n`);
      for (const { item } of targets) {
        run.errored(item, msg);
      }
      run.end();
      return;
    }

    const effectiveDefines = dedupeDefinesWithUnitTests(cfg.defines);
    const args: string[] = ["run", cfg.dmePath, "--headless", "--ticks", "40"];
    for (const def of effectiveDefines) {
      args.push("-D", def);
    }

    const childEnv: NodeJS.ProcessEnv = { ...process.env };
    const isSingleSubset = targets.length === 1;
    if (isSingleSubset) {
      childEnv.TEST_ONLY = targets[0].info.name;
    }

    const cmdLine = `${cfg.dmrunBin} ${args.join(" ")}`;
    this.deps.log(
      `[tests] running ${targets.length} test(s): ${cmdLine}${isSingleSubset ? ` (TEST_ONLY=${targets[0].info.name})` : ""}`
    );
    run.appendOutput(
      toTerminalOutput(
        `> ${cmdLine}${isSingleSubset ? ` [TEST_ONLY=${targets[0].info.name}]` : ""}\n`
      )
    );

    const startedAt = Date.now();
    for (const { item } of targets) {
      run.started(item);
    }

    const chunks: string[] = [];
    let cancelled = token.isCancellationRequested;

    const exitResult = await new Promise<{ code: number | null; error?: Error }>((resolve) => {
      if (cancelled) {
        resolve({ code: null });
        return;
      }

      const spawnOpts: {
        cwd?: string;
        stdio?: unknown;
        windowsHide?: boolean;
        env?: NodeJS.ProcessEnv;
      } = {
        cwd: cfg.cwd,
        stdio: ["pipe", "pipe", "pipe"],
        windowsHide: true,
        env: childEnv
      };

      const child = spawn(cfg.dmrunBin, args, spawnOpts);

      const cancelSub = token.onCancellationRequested(() => {
        cancelled = true;
        run.appendOutput("\r\n[DMRun] Test run cancelled by user.\r\n");
        try {
          child.kill("SIGTERM");
        } catch {
          // ignore
        }
      });

      const handleChunk = (buf: Buffer) => {
        const text = buf.toString("utf8");
        chunks.push(text);
        run.appendOutput(toTerminalOutput(text));
      };

      child.stdout.on("data", handleChunk);
      child.stderr.on("data", handleChunk);

      let settled = false;
      const finish = (res: { code: number | null; error?: Error }) => {
        if (settled) {
          return;
        }
        settled = true;
        cancelSub.dispose();
        resolve(res);
      };

      child.once("error", (err) => {
        run.appendOutput(toTerminalOutput(`\n[DMRun] Failed to spawn dmrun: ${err.message}\n`));
        finish({ code: null, error: err });
      });

      child.on("close", (code) => {
        finish({ code });
      });
    });

    const elapsedMs = Math.max(0, Date.now() - startedAt);

    if (cancelled) {
      for (const { item } of targets) {
        run.skipped(item);
      }
      run.end();
      return;
    }

    if (exitResult.error) {
      const errMsg = new vscode.TestMessage(
        `Failed to execute dmrun: ${exitResult.error.message}`
      );
      for (const { item } of targets) {
        run.errored(item, errMsg, elapsedMs);
      }
      run.end();
      return;
    }

    const fullOutput = chunks.join("");
    const testNames = targets.map((t) => t.info.name);
    const parsed = parseDmTestOutput(fullOutput, testNames);

    const buildLocation = (loc?: ParsedTestLocation): vscode.Location | undefined => {
      if (!loc) {
        return undefined;
      }
      const absFile = path.isAbsolute(loc.file) ? loc.file : path.resolve(cfg.cwd, loc.file);
      const ln0 = Math.max(0, loc.line - 1);
      return new vscode.Location(vscode.Uri.file(absFile), new vscode.Range(ln0, 0, ln0, 120));
    };

    const anyExplicitResult =
      parsed.passedCount > 0 || parsed.failedCount > 0 || parsed.skippedCount > 0;

    for (const { item, info } of targets) {
      const outcome = parsed.results[info.name];
      const dur = outcome?.durationMs ?? elapsedMs;

      if (outcome?.status === "passed") {
        run.passed(item, dur);
      } else if (outcome?.status === "failed") {
        const text =
          outcome.messages.length > 0
            ? outcome.messages.join("\n")
            : `Unit test ${info.type_path} failed (exit code ${exitResult.code ?? "unknown"}).`;
        const msg = new vscode.TestMessage(text);
        const loc = buildLocation(outcome.location);
        if (loc) {
          msg.location = loc;
        }
        run.failed(item, msg, dur);
      } else if (outcome?.status === "skipped") {
        run.skipped(item);
      } else if (exitResult.code !== 0 || parsed.globalErrors.length > 0) {
        const detail =
          parsed.globalErrors.length > 0
            ? parsed.globalErrors.slice(0, 8).join("\n")
            : `dmrun exited with code ${exitResult.code ?? "unknown"} without reporting a result for ${info.name}.`;
        const msg = new vscode.TestMessage(detail);
        const fallbackLoc =
          parsed.globalErrors.length > 0 ? extractLocation(parsed.globalErrors[0]) : undefined;
        const loc = buildLocation(fallbackLoc);
        if (loc) {
          msg.location = loc;
        }
        run.failed(item, msg, elapsedMs);
      } else if (!anyExplicitResult) {
        // Headless world exited 0 with zero runtime/assertion errors and no runner banner.
        run.passed(item, elapsedMs);
      } else {
        run.skipped(item);
      }
    }

    run.end();
  }

  private async handleDebug(
    request: vscode.TestRunRequest,
    token: vscode.CancellationToken
  ): Promise<void> {
    if (!this.controller) {
      return;
    }

    if (this.testInfoById.size === 0) {
      await this.refresh();
    }

    const targets = this.collectTargetTests(request);
    const run = this.controller.createTestRun(request, "Debug DM Unit Test");

    if (targets.length === 0) {
      run.appendOutput("DMRun: No unit test selected to debug.\r\n");
      run.end();
      return;
    }

    if (!this.deps.startDebugTest) {
      const msg = new vscode.TestMessage(
        "DMRun: Debugging unit tests is not configured in this host."
      );
      run.appendOutput(`${String(msg.message)}\r\n`);
      for (const { item } of targets) {
        run.errored(item, msg);
      }
      run.end();
      return;
    }

    for (const { item, info } of targets) {
      if (token.isCancellationRequested) {
        run.skipped(item);
        continue;
      }
      run.started(item);
      run.appendOutput(
        toTerminalOutput(`[DMRun] Launching DAP debugger for ${info.type_path} (${info.file}:${info.line})...\n`)
      );
      try {
        await this.deps.startDebugTest(info);
      } catch (err) {
        const errText = err instanceof Error ? err.message : String(err);
        run.errored(item, new vscode.TestMessage(`Failed to start debug session: ${errText}`));
      }
      // Launching multiple concurrent debug sessions at once is confusing; stop after first.
      break;
    }

    run.end();
  }
}
