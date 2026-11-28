// Settings (design/index.html #s-settings)
import { useCallback, useEffect, useState } from "react";
import { Check, ShieldCheck } from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { api } from "../api/client";
import { fmtBytes, fmtMB } from "../lib/format";
import { releaseNotesFor } from "../lib/releaseNotes";
import { useReload } from "../lib/reload";
import { applyTheme, THEME_SYSTEM } from "../lib/theme";
import { onUpdateAvailable } from "../lib/updateEvents";
import { startUpdateInstall, useUpdateInstall } from "../lib/updateInstall";
import {
  LANGUAGE_PREFS,
  languageLabel,
  resolveLocale,
  setLocale,
  useLocale,
  useT,
  type LanguagePref,
  type Translate,
} from "../i18n";
import type { AppSettings, UpdateInfo } from "../api/types";

function Row({ label, note, children }: { label: React.ReactNode; note?: string; children: React.ReactNode }) {
  return (
    <div className="flex items-center justify-between">
      <span>
        {label}
        {note && <span className="text-[10.5px] text-mut"> {note}</span>}
      </span>
      {children}
    </div>
  );
}

/** The waits a stream can die in: off, or a handful of sensible spans. A select
    rather than a number field because the useful values are few and the unit
    matters more than the precision. */
const TIMEOUT_CHOICES = [0, 30, 60, 120, 300];

/** The theme choices, in the order the select lists them: the two fixed ones,
    then "follow the OS" — the option most people want and the one whose label
    only makes sense after the other two are known. */
const THEME_PREFS = ["dark", "light", THEME_SYSTEM] as const;

/** The label for the theme select. `system` needs the current language; the
    other two are their own names. */
function themeLabel(t: Translate, pref: string): string {
  if (pref === THEME_SYSTEM) return t("settings.themeSystem");
  return pref === "light" ? t("settings.themeLight") : t("settings.themeDark");
}

/// Retention choices, in days. 0 keeps every row, spelled the way the stream
/// timeouts below spell "off", and it is what an install gets by default: a
/// log someone asked to keep is not one to trim on their behalf.
const RETENTION_CHOICES = [0, 7, 30, 90];

/// Body-cap choices, in bytes. 0 stores every byte, and the sizes are round
/// megabytes because that is the unit the choice is made in — the setting is
/// bytes because that is the unit the cap is applied in.
const BODY_CAP_CHOICES = [0, 1, 4, 16, 64].map((mb) => mb * 1024 * 1024);

/// Admission choices, in bytes. 0 keeps the built-in 32 MiB. The list starts
/// at the gateway's floor (1 MiB) because a smaller cap is refused upward, and
/// stops at its ceiling, which is also the bound the meter scans at: a body the
/// gateway accepts must be one it can price. The default is deliberately in the
/// list so an install that changes nothing can see what it has.
const ADMISSION_CHOICES = [0, 32, 64, 128, 256].map((mb) => mb * 1024 * 1024);

/** The credential detector's answers, exactly as `DlpMode` spells them on the
    Rust side — the string travels through `update_settings` into the blob the
    gateway reads, so the two spellings are one contract. A segmented control
    rather than a switch because the answer is a mode: the third one ("block")
    is the obvious next, and it takes a seat here rather than replacing this. */
const DLP_MODES = [
  { id: "off", labelKey: "settings.off" },
  { id: "alert", labelKey: "settings.dlpAlert" },
] as const;

/** The same select again, over a body size. Its own control rather than a
    second copy of [`AdmissionSelect`]: the two differ in what "0" means. Here
    it is "no capture limit"; at admission it is "the built-in default", because
    admission always has a limit — the question is only how high. */
function BodyCapSelect({
  label,
  bytes,
  onChange,
}: {
  label: string;
  bytes: number;
  onChange: (v: number) => void;
}) {
  const t = useT();
  const choices = BODY_CAP_CHOICES.includes(bytes)
    ? BODY_CAP_CHOICES
    : [...BODY_CAP_CHOICES, bytes].sort((a, b) => a - b);
  const name = (b: number) =>
    b === 0 ? t("settings.noLimit") : t("settings.mb", { count: Math.round(b / (1024 * 1024)) });
  return (
    <Select value={String(bytes)} onValueChange={(v) => onChange(Number(v))}>
      <SelectTrigger
        size="sm"
        aria-label={label}
        className="h-7 w-[130px] bg-surface2 text-[11.5px] dark:bg-surface2"
      >
        <SelectValue>{(v) => name(Number(v ?? bytes))}</SelectValue>
      </SelectTrigger>
      <SelectContent>
        {choices.map((c) => (
          <SelectItem key={c} value={String(c)}>
            {name(c)}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  );
}

/** The admission cap: how large a request body the gateway will read at all.
    Distinct from [`BodyCapSelect`] — that one truncates what the log *keeps*,
    this one refuses the request (413) before it is forwarded — and the wording
    says so, because the two numbers sit beside each other and a reader would
    otherwise assume the smaller one governs. */
function AdmissionSelect({
  label,
  bytes,
  onChange,
}: {
  label: string;
  bytes: number;
  onChange: (v: number) => void;
}) {
  const t = useT();
  const choices = ADMISSION_CHOICES.includes(bytes)
    ? ADMISSION_CHOICES
    : [...ADMISSION_CHOICES, bytes].sort((a, b) => a - b);
  const name = (b: number) =>
    b === 0
      ? t("settings.admissionDefault", { count: 32 })
      : t("settings.mb", { count: Math.round(b / (1024 * 1024)) });
  return (
    <Select value={String(bytes)} onValueChange={(v) => onChange(Number(v))}>
      <SelectTrigger
        size="sm"
        aria-label={label}
        className="h-7 w-[130px] bg-surface2 text-[11.5px] dark:bg-surface2"
      >
        <SelectValue>{(v) => name(Number(v ?? bytes))}</SelectValue>
      </SelectTrigger>
      <SelectContent>
        {choices.map((c) => (
          <SelectItem key={c} value={String(c)}>
            {name(c)}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  );
}

/** The same select as [`TimeoutSelect`], over days rather than seconds — and
    the same guard for a stored value the list does not carry, which must show
    as itself rather than silently reading as "keep all". */
function RetentionSelect({
  label,
  days,
  onChange,
}: {
  label: string;
  days: number;
  onChange: (v: number) => void;
}) {
  const t = useT();
  const choices = RETENTION_CHOICES.includes(days)
    ? RETENTION_CHOICES
    : [...RETENTION_CHOICES, days].sort((a, b) => a - b);
  const name = (d: number) =>
    d === 0 ? t("settings.keepAll") : t("settings.days", { count: d });
  return (
    <Select value={String(days)} onValueChange={(v) => onChange(Number(v))}>
      <SelectTrigger
        size="sm"
        aria-label={label}
        className="h-7 w-[130px] bg-surface2 text-[11.5px] dark:bg-surface2"
      >
        <SelectValue>{(v) => name(Number(v ?? days))}</SelectValue>
      </SelectTrigger>
      <SelectContent>
        {choices.map((c) => (
          <SelectItem key={c} value={String(c)}>
            {name(c)}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  );
}

function TimeoutSelect({
  label,
  seconds,
  onChange,
}: {
  /** The row's own name. The label text sits beside the control rather than
      inside it, so without this the control announces "120s" and nothing else. */
  label: string;
  seconds: number;
  onChange: (v: number) => void;
}) {
  const t = useT();
  // A stored value the list does not carry (an older install, or one set from
  // the CLI) still has to show as itself rather than silently reading as "off".
  const choices = TIMEOUT_CHOICES.includes(seconds)
    ? TIMEOUT_CHOICES
    : [...TIMEOUT_CHOICES, seconds].sort((a, b) => a - b);
  return (
    <Select value={String(seconds)} onValueChange={(v) => onChange(Number(v))}>
      <SelectTrigger
        size="sm"
        aria-label={label}
        className="h-7 w-[130px] bg-surface2 text-[11.5px] dark:bg-surface2"
      >
        <SelectValue>
          {(v) => (v === "0" ? t("settings.off") : t("settings.seconds", { count: v ?? "" }))}
        </SelectValue>
      </SelectTrigger>
      <SelectContent>
        {choices.map((c) => (
          <SelectItem key={c} value={String(c)}>
            {c === 0 ? t("settings.off") : t("settings.seconds", { count: c })}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  );
}

export default function Settings() {
  const t = useT();
  // For the release notes' language split: the notes arrive as one string.
  const locale = useLocale();
  const [s, setS] = useState<AppSettings | null>(null);
  const [currencies, setCurrencies] = useState<string[]>([]);
  const [version, setVersion] = useState("");
  /** The store's footprint on disk, or null until it has been read. */
  const [dbBytes, setDbBytes] = useState<number | null>(null);
  const [update, setUpdate] = useState<UpdateInfo | null>(null);
  const [checking, setChecking] = useState(false);
  // Both the download state and its error belong to lib/updateInstall: the
  // banner can start the transfer before this screen mounts, and this screen
  // unmounts mid-download. `checkErr` stays local — it is the version check's,
  // a different failure the user retries with a different button.
  const install = useUpdateInstall();
  const [checkErr, setCheckErr] = useState<string | null>(null);
  const [upToDate, setUpToDate] = useState(false);
  const [syncing, setSyncing] = useState(false);
  const [syncNote, setSyncNote] = useState<string | null>(null);
  const [syncErr, setSyncErr] = useState<string | null>(null);

  // One handle for everything this page reads, so the app's own reload can await
  // it (lib/reload.ts) instead of remounting the page and losing which section
  // the reader had opened.
  const reload = useCallback(() => {
    const settings = api.getSettings().then(setS);
    const currencies = api
      .getCurrencyMeta()
      .then((m) => setCurrencies(m.currencies))
      .catch(() => {});
    const stats = api
      .getFooterStats()
      .then((f) => setVersion(f.version))
      .catch(() => {});
    // A store that cannot be measured (no file yet, an unreadable path) leaves
    // the row reading "none" rather than failing the whole screen.
    const db = api
      .getDbUsage()
      .then((u) => setDbBytes(u.file_bytes))
      .catch(() => {});
    return Promise.all([settings, currencies, stats, db]);
  }, []);
  useReload(reload);

  useEffect(() => {
    void reload();

    // About is the one place that answers "is there an update?", so it reads
    // what the silent startup check found — and re-reads when the check finds
    // one while this page is already open.
    const pullPendingUpdate = () => {
      api
        .getPendingUpdate()
        .then((u) => {
          if (u) setUpdate(u);
        })
        .catch(() => {});
    };
    pullPendingUpdate();
    const offUpdate = onUpdateAvailable(pullPendingUpdate);

    // No progress subscription here: lib/updateInstall owns the one long-lived
    // listener, so a download started from the banner is already being tracked
    // by the time this screen mounts.
    return () => offUpdate();
  }, []);

  // "Up to date" is a confirmation, not a mode: it clears itself.
  useEffect(() => {
    if (!upToDate) return;
    const timer = setTimeout(() => setUpToDate(false), 5000);
    return () => clearTimeout(timer);
  }, [upToDate]);

  if (!s) return <div className="p-8 text-center text-[12px] text-mut">{t("common.loading")}</div>;

  const patch = (p: Partial<AppSettings>) => {
    api.updateSettings(p).then(setS);
  };

  const checkUpdate = () => {
    setChecking(true);
    setCheckErr(null);
    setUpdate(null);
    setUpToDate(false);
    api
      .checkAppUpdate()
      .then((u) => {
        setUpdate(u);
        // Silence used to be the answer to "no update"; say so instead.
        if (!u) setUpToDate(true);
      })
      .catch((e) => setCheckErr(String(e)))
      .finally(() => setChecking(false));
  };

  // Conditional sync: the backend compares the Hub manifest's sha256 with the
  // cached artifacts and skips the download of whichever is unchanged.
  const syncNow = () => {
    setSyncing(true);
    setSyncErr(null);
    setSyncNote(null);
    api
      .syncHub()
      .then((r) => {
        const bits = [
          r.unchanged
            ? t("settings.syncUnchanged", { count: r.fetched })
            : t("settings.syncSynced", { count: r.fetched }),
        ];
        if (r.pricing_version != null && !r.pricing_unchanged) {
          bits.push(t("settings.syncPricing", { version: r.pricing_version }));
        }
        setSyncNote(bits.join(" · "));
      })
      .catch((e) => setSyncErr(String(e)))
      .finally(() => setSyncing(false));
  };

  return (
    <section className="space-y-3 p-4">
      {/* General */}
      <div className="rounded-lg border border-line bg-surface p-4">
        <h3 className="mb-3 text-[12.5px] font-semibold">{t("settings.general")}</h3>
        <div className="space-y-2.5 text-[12.5px]">
          <Row label={t("common.language")}>
            <Select
              value={s.language || "system"}
              onValueChange={(v) => {
                if (!v) return;
                // Apply now, persist after — the same order the theme switch
                // below uses, so the screen does not wait on a round trip to
                // change its own language.
                setLocale(resolveLocale(v));
                patch({ language: v });
              }}
            >
              <SelectTrigger size="sm" className="h-7 w-[130px] bg-surface2 text-[11.5px] dark:bg-surface2">
                {/* A bare <SelectValue /> renders the raw value ("system"), not
                    the item's label. */}
                <SelectValue>
                  {(v) => languageLabel(t, (v as LanguagePref) ?? "system")}
                </SelectValue>
              </SelectTrigger>
              <SelectContent>
                {LANGUAGE_PREFS.map((pref) => (
                  <SelectItem key={pref} value={pref}>
                    {languageLabel(t, pref)}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </Row>
          {/* Costs are printed in this currency across the app, so it reads as
              a display preference — it sits with language, not with the
              usage-threshold settings it used to live among. */}
          <Row label={t("settings.displayCurrency")} note={t("settings.displayCurrencyNote")}>
            <Select
              value={s.preferred_currency}
              onValueChange={(v) => patch({ preferred_currency: v ?? "CNY" })}
            >
              <SelectTrigger size="sm" className="h-7 w-[130px] bg-surface2 text-[11.5px] dark:bg-surface2">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {(currencies.length ? currencies : [s.preferred_currency]).map((c) => (
                  <SelectItem key={c} value={c}>
                    {c}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </Row>
          <Row label={t("settings.theme")}>
            <Select
              value={s.theme}
              onValueChange={(v) => {
                if (!v) return;
                // Apply now, persist after: the switch should feel immediate.
                applyTheme(v);
                patch({ theme: v });
              }}
            >
              <SelectTrigger
                size="sm"
                aria-label={t("settings.theme")}
                className="h-7 w-[130px] bg-surface2 text-[11.5px] dark:bg-surface2"
              >
                {/* Same reason as Language: the value is lowercase ("dark"). */}
                <SelectValue>
                  {(v) => themeLabel(t, (v as string) ?? "dark")}
                </SelectValue>
              </SelectTrigger>
              <SelectContent>
                {THEME_PREFS.map((pref) => (
                  <SelectItem key={pref} value={pref}>
                    {themeLabel(t, pref)}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </Row>
          <Row label={t("settings.launchAtLogin")}>
            <Switch checked={s.autostart} onCheckedChange={(v) => patch({ autostart: v })} />
          </Row>
          <Row label={t("settings.minimizeToTray")}>
            <Switch checked={s.close_to_tray} onCheckedChange={(v) => patch({ close_to_tray: v })} />
          </Row>
          {/* The app's own trail — sidecar starts, sync failures, panics — which
              a packaged app has nowhere to print. */}
          <Row label={t("settings.logs")} note={t("settings.logsNote")}>
            <Button
              variant="outline"
              size="sm"
              className="h-7 px-2.5 text-[11px]"
              onClick={() => api.openLogFolder().catch(() => {})}
            >
              {t("settings.openFolder")}
            </Button>
          </Row>
        </div>
      </div>

      {/* Local gateway */}
      <div className="rounded-lg border border-line bg-surface p-4">
        <h3 className="mb-3 text-[12.5px] font-semibold">{t("settings.localGateway")}</h3>
        <div className="space-y-2.5 text-[12.5px]">
          {/* Takeover is state, not a setting: which agents point at the gateway
              is a property of those agents, and so is the switch that ends one.
              Both live on the Apps page beside the agents themselves, which is
              also the only place a takeover can be turned *on* (enable → route →
              rewrite). A row per agent here made this section grow with the
              built-in registry, so what is left is the one fact the section is
              about, and the way over. */}
          <Row
            label={t("settings.agentTakeover")}
            note={t("settings.agentTakeoverSummary", {
              routed: s.takeovers.filter((tk) => tk.enabled).length,
              total: s.takeovers.length,
            })}
          >
            <Button
              variant="outline"
              size="sm"
              className="h-7 px-2.5 text-[11px]"
              onClick={() => {
                window.location.hash = "providers";
              }}
            >
              {t("settings.manageInApps")}
            </Button>
          </Row>
          <Row label={t("settings.autoFailover")} note={t("settings.autoFailoverNote")}>
            <Switch checked={s.auto_failover} onCheckedChange={(v) => patch({ auto_failover: v })} />
          </Row>
          <Row label={t("settings.requestLogs")} note={t("settings.requestLogsNote")}>
            <Switch checked={s.request_logs} onCheckedChange={(v) => patch({ request_logs: v })} />
          </Row>
          {/* The shim edits a request the client would not have changed — the
              switch is how the user takes that job back, 400s and all. */}
          <Row label={t("settings.compatShim")} note={t("settings.compatShimNote")}>
            <Switch checked={s.compat_shim} onCheckedChange={(v) => patch({ compat_shim: v })} />
          </Row>
          <Row label={t("settings.logRetention")} note={t("settings.logRetentionNote")}>
            <RetentionSelect
              label={t("settings.logRetention")}
              days={s.log_retention_days ?? 0}
              onChange={(v) => patch({ log_retention_days: v })}
            />
          </Row>
          <Row label={t("settings.logBodyCap")} note={t("settings.logBodyCapNote")}>
            <BodyCapSelect
              label={t("settings.logBodyCap")}
              bytes={s.log_max_body_bytes ?? 0}
              onChange={(v) => patch({ log_max_body_bytes: v })}
            />
          </Row>
          {/* The wall in front of the log cap: a body over this is refused
              with 413 and never recorded beyond its headers. Beside the
              capture cap because they are the same question asked twice — what
              reaches the gateway, and what of it is kept. */}
          <Row label={t("settings.bodyAdmission")} note={t("settings.bodyAdmissionNote")}>
            <AdmissionSelect
              label={t("settings.bodyAdmission")}
              bytes={s.max_body_bytes ?? 0}
              onChange={(v) => patch({ max_body_bytes: v })}
            />
          </Row>
          {/* What the two knobs above cost. Read when the page loads rather
              than polled: the file changes by bytes per request, and a number
              that ticks under a reader is noise, not feedback. */}
          <Row label={t("settings.database")} note={t("settings.databaseNote")}>
            <span className="font-mono text-mut">
              {dbBytes === null ? t("common.none") : fmtBytes(dbBytes)}
            </span>
          </Row>
          {/* A finding is written into the request log, which is why the note
              says so: with logging off there is nowhere for one to go, and the
              control would look broken rather than merely quiet. */}
          <Row label={t("settings.dlpScan")} note={t("settings.dlpScanNote")}>
            <div className="flex overflow-hidden rounded-lg border border-line text-[12px]">
              {DLP_MODES.map((m, i) => (
                <button
                  key={m.id}
                  className={`seg h-7 border-line px-3 text-mut${i > 0 ? " border-l" : ""}${s.dlp_mode === m.id ? " active" : ""}`}
                  onClick={() => patch({ dlp_mode: m.id })}
                >
                  {t(m.labelKey)}
                </button>
              ))}
            </div>
          </Row>
          {/* The two waits a stream can die in. `provider.timeout_secs` bounds
              only the wait for headers, so without these an upstream that
              answers 200 and then goes quiet holds the socket open until the
              client's own read timeout. */}
          <Row label={t("settings.streamFirstByte")} note={t("settings.streamFirstByteNote")}>
            <TimeoutSelect
              label={t("settings.streamFirstByte")}
              seconds={s.stream_first_byte_secs}
              onChange={(v) => patch({ stream_first_byte_secs: v })}
            />
          </Row>
          <Row label={t("settings.streamIdle")} note={t("settings.streamIdleNote")}>
            <TimeoutSelect
              label={t("settings.streamIdle")}
              seconds={s.stream_idle_secs}
              onChange={(v) => patch({ stream_idle_secs: v })}
            />
          </Row>
          <Row label={t("settings.costAlert")} note={t("settings.costAlertNote")}>
            <Switch checked={s.cost_alert} onCheckedChange={(v) => patch({ cost_alert: v })} />
          </Row>
        </div>
      </div>

      {/* Features — the request-logs applications (docs/request-logs-applications.md),
          each an opt-in. Nothing here reaches the gateway's forward path. */}
      <div className="rounded-lg border border-line bg-surface p-4">
        <h3 className="mb-1 text-[12.5px] font-semibold">{t("settings.features")}</h3>
        <p className="mb-3 text-[10.5px] text-mut">{t("settings.featuresNote")}</p>
        <div className="space-y-2.5 text-[12.5px]">
          <div className="text-[10px] font-medium uppercase tracking-wide text-mut">
            {t("settings.featGroupAlerts")}
          </div>
          <Row label={t("settings.featCostForecast")} note={t("settings.featCostForecastNote")}>
            <Switch checked={s.feat_cost_forecast} onCheckedChange={(v) => patch({ feat_cost_forecast: v })} />
          </Row>
          <Row label={t("settings.featAnomalyAlerts")} note={t("settings.featAnomalyAlertsNote")}>
            <Switch checked={s.feat_anomaly_alerts} onCheckedChange={(v) => patch({ feat_anomaly_alerts: v })} />
          </Row>
          <Row label={t("settings.featAgentLimitAlerts")} note={t("settings.featAgentLimitAlertsNote")}>
            <Switch checked={s.feat_agent_limit_alerts} onCheckedChange={(v) => patch({ feat_agent_limit_alerts: v })} />
          </Row>
          <div className="pt-1 text-[10px] font-medium uppercase tracking-wide text-mut">
            {t("settings.featGroupAgent")}
          </div>
          <Row label={t("settings.featMcpSelfQuery")} note={t("settings.featMcpSelfQueryNote")}>
            <Switch checked={s.feat_mcp_self_query} onCheckedChange={(v) => patch({ feat_mcp_self_query: v })} />
          </Row>
          <Row label={t("settings.featRuleInjection")} note={t("settings.featRuleInjectionNote")}>
            <Switch checked={s.feat_rule_injection} onCheckedChange={(v) => patch({ feat_rule_injection: v })} />
          </Row>
          <div className="pt-1 text-[10px] font-medium uppercase tracking-wide text-mut">
            {t("settings.featGroupExperiments")}
          </div>
          <Row label={t("settings.featTuningAdvice")} note={t("settings.featTuningAdviceNote")}>
            <Switch checked={s.feat_tuning_advice} onCheckedChange={(v) => patch({ feat_tuning_advice: v })} />
          </Row>
          <Row label={t("settings.featCacheExperiment")} note={t("settings.featCacheExperimentNote")}>
            <Switch checked={s.feat_cache_experiment} onCheckedChange={(v) => patch({ feat_cache_experiment: v })} />
          </Row>
        </div>
      </div>

      {/* Privacy pledge */}
      <div className="rounded-lg border p-4" style={{ background: "var(--kiwi-soft)", borderColor: "var(--kiwi-dim)" }}>
        <h3 className="mb-3 flex items-center gap-1.5 text-[12.5px] font-semibold" style={{ color: "var(--kiwi)" }}>
          <ShieldCheck className="h-3.5 w-3.5" />
          {t("settings.privacyTitle")}
        </h3>
        <div className="space-y-2 text-[12.5px]">
          {/* No switch here. A toggle implies a pipeline behind it, and there
              is none: nothing is collected, so "off by default" was promising
              a choice that did not exist. */}
          <div className="text-mut">{t("settings.privacyUsage")}</div>
          <div className="space-y-1 text-[10.5px]" style={{ color: "var(--mut)" }}>
            <div className="flex items-center gap-1.5">
              <Check className="h-3 w-3" style={{ color: "var(--kiwi)" }} />
              {t("settings.privacyNoKeys")}
            </div>
            <div className="flex items-center gap-1.5">
              <Check className="h-3 w-3" style={{ color: "var(--kiwi)" }} />
              {t("settings.privacyKeysLocal")}
            </div>
          </div>
        </div>
      </div>
      {/* Hub catalog — model/provider list source */}
      <div className="rounded-lg border border-line bg-surface p-4">
        <h3 className="mb-3 text-[12.5px] font-semibold">{t("settings.hub")}</h3>
        <div className="space-y-2.5 text-[12.5px]">
          <Row label={t("settings.catalog")} note={t("settings.catalogNote")}>
            <span className="flex items-center gap-2">
              {syncNote && <span className="text-[11px] text-mut">{syncNote}</span>}
              <Button
                size="sm"
                variant="outline"
                className="h-7 px-2.5 text-[11px]"
                onClick={syncNow}
                disabled={syncing}
              >
                {syncing ? t("settings.syncing") : t("settings.syncNow")}
              </Button>
            </span>
          </Row>
          {syncErr ? <div className="text-[11px] text-red-400">{syncErr}</div> : null}
        </div>
      </div>
      {/* About / update */}
      <div className="rounded-lg border border-line bg-surface p-4">
        <h3 className="mb-3 text-[12.5px] font-semibold">{t("settings.about")}</h3>
        <div className="space-y-2.5 text-[12.5px]">
          <Row label={t("settings.version")}>
            <span className="text-mut">{version || t("common.none")}</span>
          </Row>
          <Row label={t("settings.autoCheckUpdates")} note={t("settings.autoCheckUpdatesNote")}>
            <Switch checked={s.auto_check_update} onCheckedChange={(v) => patch({ auto_check_update: v })} />
          </Row>
          <Row label={t("settings.updates")}>
            <span className="flex items-center gap-2">
              {/* Progress first, ahead of the version check: the banner can
                  start a download before this screen has read the pending
                  update back, and the in-flight transfer is the more specific
                  answer either way. */}
              {install.installing ? (
                <>
                  {/* The bar is drawn only while the download has a length to
                      draw it against. `progress: null` means the server sent no
                      Content-Length, and a bar pinned at 0% is what a stalled
                      transfer looks like — the bytes beside it are the honest
                      indicator then. The later phases have no length at all. */}
                  {install.phase === "downloading" && install.total !== null && (
                    <span
                      role="progressbar"
                      aria-valuemin={0}
                      aria-valuemax={100}
                      aria-valuenow={install.progress ?? undefined}
                      className="h-1 w-24 overflow-hidden rounded-full"
                      style={{ background: "var(--surface2)" }}
                    >
                      <span
                        className="block h-full rounded-full transition-[width] duration-200"
                        style={{ width: `${install.progress ?? 0}%`, background: "var(--kiwi)" }}
                      />
                    </span>
                  )}
                  <span className="text-[11px] text-mut">
                    {install.phase === "downloading"
                      ? [
                          install.total !== null
                            ? `${fmtMB(install.downloaded)} / ${fmtMB(install.total)}`
                            : fmtMB(install.downloaded),
                          install.rate !== null ? `${fmtMB(install.rate)}/s` : null,
                        ]
                          .filter(Boolean)
                          .join(" · ")
                      : install.phase === "installing"
                        ? t("settings.installing")
                        : t("settings.restarting")}
                  </span>
                </>
              ) : update ? (
                <>
                  <span className="text-[11px]">
                    {t("settings.versionAvailable", { version: update.version })}
                  </span>
                  <Button
                    size="sm"
                    variant="outline"
                    className="h-7 px-2.5 text-[11px]"
                    onClick={startUpdateInstall}
                  >
                    {/* Same button, honest label: a failure lands back here. */}
                    {install.err ? t("settings.retryDownload") : t("settings.downloadInstall")}
                  </Button>
                </>
              ) : (
                <>
                  {upToDate ? <span className="text-[11px] text-mut">{t("settings.upToDate")}</span> : null}
                  <Button
                    size="sm"
                    variant="outline"
                    className="h-7 px-2.5 text-[11px]"
                    onClick={checkUpdate}
                    disabled={checking}
                  >
                    {checking ? t("settings.checking") : t("settings.checkForUpdates")}
                  </Button>
                </>
              )}
            </span>
          </Row>
          {update?.notes ? (
            <div className="whitespace-pre-wrap text-[11px] text-mut">
              {releaseNotesFor(update.notes, locale)}
            </div>
          ) : null}
          {install.err ?? checkErr ? (
            <div className="text-[11px] text-red-400">{install.err ?? checkErr}</div>
          ) : null}
        </div>
      </div>
    </section>
  );
}
