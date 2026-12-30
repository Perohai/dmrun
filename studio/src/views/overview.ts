import type { Context } from "../context";
import { presets } from "../context";
import { t } from "../i18n";
import {
  action,
  badge,
  btn,
  copy,
  disclosure,
  el,
  field,
  input,
  modal,
  mono,
  muted,
  numeric,
  poll,
  row,
  select,
  stack,
  toast,
  toggle,
} from "../ui";
import type { PlatformUpdateInfo } from "../types";
import { api } from "../api";

export function imports(ctx: Context) {
  return stack(
    ...Object.keys(presets).map((key, i) => {
      const b = action("", () => ctx.create(key), "template");
      b.append(
        el("span", "template-icon", ["⌘", "◇", "+"][i]),
        stack(
          el("strong", "", t(key)),
          mono(
            presets[key].repo.replace("https://github.com/", "").replace(".git", "") ||
              t("templateDesc"),
          ),
        ),
        el("span", "arrow", "↗"),
      );
      return b;
    }),
  );
}

function confirmAction(titleKey: string, text: string, onConfirm: () => Promise<void>) {
  const d = modal(
    titleKey,
    muted(text),
    el(
      "div",
      "actions",
      btn("cancel", () => d.close()),
      btn("confirm", async () => {
        await onConfirm();
        d.close();
      }, "primary"),
    ),
  );
}

function fmtShortVer(x?: { id?: string; commit?: string; version?: string } | null) {
  if (!x) return "—";
  const sha = x.commit ? x.commit.slice(0, 7) : "";
  return x.id ? (sha && !x.id.includes(sha) ? `${x.id} (${sha})` : x.id) : (x.version || sha || "—");
}

function fmtTs(ms?: number | null) {
  if (!ms) return "—";
  try {
    return new Date(ms).toLocaleTimeString();
  } catch {
    return "—";
  }
}

export function platformUpdatePanel(ctx: Context) {
  const section = el("section", "overview-panel stack");
  const isOwner = ctx.can("manage_access");
  let current: PlatformUpdateInfo | undefined = ctx.info.platform_update;
  let selfUpdate = ctx.info.self_update;
  let rememberedPoll = Math.max(30, current?.poll_interval_secs || 120);
  let secretVisible = false;
  const body = stack();
  section.append(body);

  async function refreshStatus() {
    const infoRes = await api.request<{ info?: { platform_update?: PlatformUpdateInfo; self_update?: Context["info"]["self_update"] } }>("studio/info", {
      signal: ctx.signal,
    });
    if (infoRes?.info) {
      if (infoRes.info.platform_update) {
        current = infoRes.info.platform_update;
        ctx.info.platform_update = current;
      }
      if (infoRes.info.self_update) {
        selfUpdate = infoRes.info.self_update;
        ctx.info.self_update = selfUpdate;
      }
      draw();
    }
  }

  async function triggerStudioRestart() {
    await api.request("studio/restart", { method: "POST", body: {} });
    toast(t("studioRestarting"), false);
    setTimeout(() => location.reload(), 2400);
  }

  async function savePolicy(patch: Record<string, unknown>) {
    const res = await api.request<{ platform_update?: PlatformUpdateInfo }>("studio/platform-update/config", {
      method: "PUT",
      body: patch,
    });
    if (res?.platform_update) {
      current = res.platform_update;
      ctx.info.platform_update = current;
      toast(t("saved"), false);
      draw();
    }
  }

  async function rotateWebhookSecret() {
    const res = await api.request<{ platform_update?: PlatformUpdateInfo }>(
      "studio/platform-update/rotate-webhook-secret",
      { method: "POST", body: {} },
    );
    if (res?.platform_update) {
      current = res.platform_update;
      ctx.info.platform_update = current;
      secretVisible = true;
      toast(t("saved"), false);
      draw();
    }
  }

  async function trigger(path: string, payload: Record<string, unknown>) {
    const res = await api.request<{ platform_update?: PlatformUpdateInfo; queued?: boolean }>(path, {
      method: "POST",
      body: payload,
    });
    if (res?.platform_update) {
      current = res.platform_update;
      ctx.info.platform_update = current;
    }
    toast(res?.queued ? t("platformUpdateQueued") : t("done"), false);
    draw();
  }

  function draw() {
    const pu = current;
    const su = selfUpdate;
    const web = pu?.targets.web_client;
    const eng = pu?.targets.engine;

    const statusBadge = pu?.busy
      ? badge(`${t("platformUpdating")} (${pu.phase})`, "amber")
      : pu?.last_error
      ? badge(t("error"), "bad")
      : pu?.update_available || su?.staged_binary_pending
      ? badge(t("platformHasUpdate"), "amber")
      : badge(t("platformUpToDate"), "ok");

    const head = row(
      el("h2", "", t("platformUpdateTitle")),
      statusBadge,
      pu ? muted(t("platformLastCheck", { time: fmtTs(pu.last_check_ms) })) : "",
    );

    const items = stack();

    if (su?.staged_binary_pending) {
      const busyReasons = su.busy_reasons ?? [];
      const liveWorldBlocking = busyReasons.some(
        (r) => r === "managed_players_online" || r === "managed_world_running",
      );
      const hotRestartReady = su.preserve_children_ready === true;
      const canRestartNow = isOwner && !su.restart_requested && busyReasons.length === 0;
      const suBadge = su.restart_requested
        ? badge(t("studioRestarting"), "amber")
        : liveWorldBlocking
        ? badge(t("studioWaitingRoundEnd"), "amber")
        : busyReasons.length > 0
        ? badge(t("studioWaitingIdle"), "amber")
        : badge(t(hotRestartReady ? "studioCanHotRestart" : "studioCanRestartSafe"), "ok");
      items.append(
        el(
          "div",
          "pu-item",
          row(
            el("strong", "", t("studioProcessTitle")),
            suBadge,
            busyReasons.length > 0 ? mono(busyReasons.join(", ")) : "",
          ),
          liveWorldBlocking
            ? muted(t("studioRestartBlockedLiveWorld"))
            : hotRestartReady && busyReasons.length === 0
            ? muted(t("studioHotRestartHint"))
            : "",
          row(
            canRestartNow && action(
              t("studioRestartNow"),
              () => confirmAction(
                "studioRestartNow",
                t(hotRestartReady ? "studioRestartConfirmHot" : "studioRestartConfirmSafe"),
                () => triggerStudioRestart(),
              ),
              "primary",
            ),
          ),
        ),
      );
    }

    if (pu && web && eng) {
      const webStatus = !web.configured
        ? badge(t("platformNotConfigured"), "")
        : web.update_available
        ? badge(t("platformHasUpdate"), "amber")
        : badge(t("platformUpToDate"), "ok");
      items.append(
        el(
          "div",
          "pu-item",
          row(
            el("strong", "", t("platformWebClient")),
            webStatus,
            mono(`${fmtShortVer(web.installed)} → ${fmtShortVer(web.available)}`),
          ),
          row(
            isOwner && web.configured && !pu.busy && action(
              t("platformApplyWeb"),
              () => trigger("studio/platform-update/apply", { target: "web_client", async: true }),
              web.update_available ? "primary" : "",
            ),
            isOwner && web.can_rollback && !pu.busy && action(
              t("platformRollback"),
              () => confirmAction(
                "platformRollback",
                t("platformRollbackWebConfirm"),
                () => trigger("studio/platform-update/rollback", { target: "web_client" }),
              ),
              "text-btn",
            ),
          ),
        ),
      );

      const engStatus = !eng.configured
        ? badge(t("platformNotConfigured"), "")
        : eng.update_available
        ? badge(t("platformHasUpdate"), "amber")
        : badge(t("platformUpToDate"), "ok");
      const activeBase = eng.game_active_target?.split(/[\\/]/).pop() ?? "";
      items.append(
        el(
          "div",
          "pu-item",
          row(
            el("strong", "", t("platformEngine")),
            engStatus,
            mono(
              `${fmtShortVer(eng.installed) !== "—" ? fmtShortVer(eng.installed) : (activeBase || "—")} → ${fmtShortVer(eng.available)}`,
            ),
          ),
          row(
            isOwner && eng.configured && !pu.busy && action(
              t("platformApplyEngine"),
              () => trigger("studio/platform-update/apply", { target: "engine", async: true }),
              eng.update_available ? "primary" : "",
            ),
            isOwner && eng.can_rollback && !pu.busy && action(
              t("platformRollback"),
              () => confirmAction(
                "platformRollback",
                t("platformRollbackEngineConfirm"),
                () => trigger("studio/platform-update/rollback", { target: "engine" }),
              ),
              "text-btn",
            ),
          ),
        ),
      );
      if (eng.configured) items.append(muted(t("platformEngineNote")));
    }

    const controls: (Node | string | false)[] = [];
    if (isOwner && pu && web && eng) {
      if (pu.poll_interval_secs >= 30) rememberedPoll = pu.poll_interval_secs;
      const hookOn = Boolean(pu.webhook_enabled);
      const pollOn = pu.poll_interval_secs > 0;
      const checkMode = hookOn && pollOn
        ? "webhook_poll"
        : hookOn
        ? "webhook"
        : pollOn
        ? "poll"
        : "manual";

      const chSel = select(
        [
          ["off", t("platformChannelOff")],
          ["main", t("platformChannelMain")],
          ["stable", t("platformChannelStable")],
        ],
        pu.channel,
      );
      chSel.onchange = () => void savePolicy({ channel: chSel.value });

      const modeSel = select(
        [
          ["webhook", t("platformCheckModeWebhook")],
          ["poll", t("platformCheckModePoll")],
          ["webhook_poll", t("platformCheckModeWebhookPoll")],
          ["manual", t("platformCheckModeManual")],
        ],
        checkMode,
      );
      modeSel.onchange = () => {
        const next = modeSel.value;
        if (next === "manual") {
          void savePolicy({ webhook_enabled: false, poll_interval_secs: 0 });
        } else if (next === "poll") {
          void savePolicy({ webhook_enabled: false, poll_interval_secs: rememberedPoll || 120 });
        } else if (next === "webhook") {
          void savePolicy({ webhook_enabled: true, poll_interval_secs: 0 });
        } else {
          void savePolicy({
            webhook_enabled: true,
            poll_interval_secs: pu.poll_interval_secs >= 30 ? pu.poll_interval_secs : 3600,
          });
        }
      };

      const pollIn = numeric(pu.poll_interval_secs || rememberedPoll, 30);
      pollIn.step = "1";
      pollIn.onchange = () => {
        const secs = Math.max(30, Math.round(Number(pollIn.value) || 120));
        pollIn.value = String(secs);
        rememberedPoll = secs;
        void savePolicy({ poll_interval_secs: secs });
      };

      let webhookBox: HTMLElement | false = false;
      if (hookOn) {
        const hookUrl = new URL(
          pu.webhook_path || "/api/v1/webhooks/platform-update",
          location.protocol === "file:" ? "http://127.0.0.1:8400" : location.origin,
        ).href;
        const urlIn = input(hookUrl, "text");
        urlIn.readOnly = true;
        urlIn.title = hookUrl;
        urlIn.setAttribute("aria-label", t("platformWebhookUrl"));

        const secretVal = pu.webhook_secret ?? "";
        const secIn = input(secretVal, secretVisible ? "text" : "password");
        secIn.readOnly = true;
        secIn.setAttribute("aria-label", t("platformWebhookSecret"));

        webhookBox = el(
          "div",
          "pu-webhook stack",
          field(
            "platformWebhookUrl",
            row(urlIn, action(t("copy"), () => void copy(hookUrl))),
          ),
          secretVal
            ? field(
              "platformWebhookSecret",
              row(
                secIn,
                action(t("reveal"), () => {
                  secretVisible = !secretVisible;
                  draw();
                }),
                action(t("copy"), () => void copy(secretVal)),
                !pu.webhook_secret_managed_by_env && action(
                  t("platformWebhookRotate"),
                  () => confirmAction(
                    "platformWebhookRotate",
                    t("platformWebhookRotateConfirm"),
                    () => rotateWebhookSecret(),
                  ),
                  "text-btn",
                ),
              ),
            )
            : false,
          pu.webhook_secret_managed_by_env ? muted(t("platformWebhookEnvManaged")) : false,
          muted(t("platformWebhookHint")),
        );
      }

      controls.push(
        el(
          "div",
          "stack pu-controls",
          row(
            field("platformUpdateChannel", chSel),
            field("platformCheckMode", modeSel),
            pollOn ? field("platformPollInterval", pollIn) : false,
            !pu.busy && action(
              t("platformUpdateCheck"),
              () => trigger("studio/platform-update/check", { apply: false, async: false }),
            ),
            !pu.busy && (web.update_available || eng.update_available) && action(
              t("platformUpdateApplyAll"),
              () => trigger("studio/platform-update/apply", { target: "all", async: true }),
              "primary",
            ),
          ),
          webhookBox,
          el(
            "div",
            "toggle-row",
            web.configured && toggle("platformAutoWeb", pu.auto_apply_web_client, (checked) =>
              void savePolicy({ auto_apply_web_client: checked }),
            ),
            eng.configured && toggle("platformAutoEngine", pu.auto_apply_engine, (checked) =>
              void savePolicy({ auto_apply_engine: checked }),
            ),
          ),
        ),
      );
    }

    const errLine = pu?.last_error ? badge(pu.last_error, "bad") : false;
    const detailLine = pu?.busy && pu.detail ? muted(pu.detail) : false;

    const historyBox = pu?.history?.length
      ? disclosure(
        `${t("platformHistory")} (${pu.history.length})`,
        false,
        ...pu.history.slice(0, 6).map((ev) =>
          row(
            badge(ev.ok ? "OK" : "ERR", ev.ok ? "ok" : "bad"),
            mono(fmtTs(ev.ts_ms)),
            mono(`${ev.kind}/${ev.target}`),
            muted(ev.message),
          )
        ),
      )
      : false;

    const nodes: (Node | string)[] = [head, items];
    for (const c of controls) if (c) nodes.push(c);
    if (detailLine) nodes.push(detailLine);
    if (errLine) nodes.push(errLine);
    if (historyBox) nodes.push(historyBox);
    body.replaceChildren(...nodes);
  }

  draw();
  poll(ctx.signal, 3000, async () => {
    if (!section.contains(document.activeElement) || current?.busy) {
      try {
        await refreshStatus();
      } catch {
        /* ignore transient poll error */
      }
    }
  });
  return section;
}
