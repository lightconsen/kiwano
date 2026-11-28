// Settings' one row about agent takeover.
//
// The per-agent controls used to live here as a list, one row per built-in
// agent, and the list grew with the registry. They are on the Apps page now,
// beside the config files they rewrite — which is also the only place a takeover
// can be turned on (enable → route → rewrite). What this page keeps is the count
// and the way over, so that is what this file asserts.
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

import { en } from "@/i18n/en";
import type { AppSettings } from "@/api/types";

import { startUpdateInstall } from "../lib/updateInstall";
import Settings from "./Settings";

const { apiMock } = vi.hoisted(() => ({
  apiMock: {
    getSettings: vi.fn(),
    getCurrencyMeta: vi.fn(),
    getFooterStats: vi.fn(),
    getDbUsage: vi.fn(),
    getPendingUpdate: vi.fn(),
    updateSettings: vi.fn(),
    openLogFolder: vi.fn(),
    checkAppUpdate: vi.fn(),
    downloadAndInstallAppUpdate: vi.fn(),
    onUpdateProgress: vi.fn(),
  },
}));

vi.mock("../api/client", () => ({ api: apiMock }));

/** The takeover row's summary line, filled the way the screen fills it. */
function takeoverSummary(routed: number, total: number) {
  return en.settings.agentTakeoverSummary
    .replace("{routed}", String(routed))
    .replace("{total}", String(total));
}

/** A whole settings blob, as the backend hands one over — the takeover list is
    what this screen counts, and the rest keeps the page whole. */
function settingsWith(codexTakenOver: boolean): AppSettings {
  return {
    language: "en",
    theme: "dark",
    autostart: true,
    close_to_tray: true,
    gateway_listen: "127.0.0.1:8317",
    takeovers: [
      {
        agent: "codex",
        label: "Codex",
        placeholder_key: codexTakenOver ? "kw-ag-codex-test" : null,
        enabled: codexTakenOver,
        additive: false,
        protocols: ["openai"],
        config_paths: ["~/.codex/config.toml", "~/.codex/auth.json"],
      },
    ],
    custom_agents: [],
    auto_failover: true,
    request_logs: true,
    compat_shim: true,
    dlp_mode: "alert",
    log_retention_days: 30,
    log_max_body_bytes: 0,
    stream_first_byte_secs: 120,
    stream_idle_secs: 120,
    max_body_bytes: 0,
    cost_alert: true,
    preferred_currency: "CNY",
    auto_check_update: true,
    dismissed_update: null,
    tz_offset_minutes: 480,
    hub_logged_in: false,
    hub_url: "https://hub.example",
    shelf_sort: null,
    shelf_view: null,
    feat_cost_forecast: false,
    feat_anomaly_alerts: false,
    feat_agent_limit_alerts: false,
    feat_mcp_self_query: false,
    feat_rule_injection: false,
    feat_tuning_advice: false,
    feat_cache_experiment: false,
  };
}

beforeEach(() => {
  vi.clearAllMocks();
  apiMock.getCurrencyMeta.mockResolvedValue({
    preferred: "CNY",
    currencies: ["CNY"],
    exchange_rates: {},
  });
  apiMock.getFooterStats.mockResolvedValue({
    version: "v0.1.9",
    today_requests: 0,
    today_tokens: 0,
    hub_synced: false,
  });
  apiMock.getDbUsage.mockResolvedValue({ file_bytes: 670_300_000 });
  apiMock.getPendingUpdate.mockResolvedValue(null);
});

describe("the agent takeover row", () => {
  // The hash is the app's router: a test that sets it leaves it set.
  beforeEach(() => {
    window.location.hash = "";
  });

  it("says how many agents the gateway is serving, and opens the Apps page", async () => {
    apiMock.getSettings.mockResolvedValue(settingsWith(true));
    const user = userEvent.setup();
    render(<Settings />);

    expect(await screen.findByText(takeoverSummary(1, 1))).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: en.settings.manageInApps }));

    // The Apps page, not the agent's own tab: which agent to act on is the
    // choice left to the reader, and the strip there is the list.
    expect(window.location.hash).toBe("#providers");
  });

  it("counts only the agents that are actually routed", async () => {
    apiMock.getSettings.mockResolvedValue(settingsWith(false));
    render(<Settings />);

    expect(await screen.findByText(takeoverSummary(0, 1))).toBeInTheDocument();
    // No switch here to turn one off: that control moved to the agent's settings
    // dialog, and a row per agent is what this page stopped carrying.
    expect(screen.queryByRole("switch", { name: "Codex" })).toBeNull();
  });
});

// What the log keeps. Both rows have a "no limit" state that is the default,
// and both have to render it as itself: a row reading "0 days" or "0 MB" while
// nothing is being pruned or truncated is a row that says the opposite of what
// the gateway is doing.
// What the store costs on disk. The number is read once per page load: it is a
// fact about the file, not a setting, and a row whose digits move under a reader
// would be reporting traffic rather than size.
describe("the database row", () => {
  it("reports the store's footprint in the unit it is worth reading in", async () => {
    apiMock.getSettings.mockResolvedValue(settingsWith(true));
    render(<Settings />);

    expect(await screen.findByText(en.settings.database)).toBeInTheDocument();
    expect(screen.getByText("670 MB")).toBeInTheDocument();
  });

  it("reads as none when the file cannot be measured", async () => {
    apiMock.getSettings.mockResolvedValue(settingsWith(true));
    apiMock.getDbUsage.mockRejectedValue(new Error("no such file"));
    render(<Settings />);

    // The rest of the page still renders: a footprint that cannot be read is
    // not a reason to lose the settings beside it.
    expect(await screen.findByText(en.settings.database)).toBeInTheDocument();
    expect(screen.getByText(en.common.none)).toBeInTheDocument();
  });
});

describe("the theme row", () => {
  it("offers System beside the two fixed colours, and stores the choice", async () => {
    apiMock.getSettings.mockResolvedValue(settingsWith(true));
    apiMock.updateSettings.mockResolvedValue({ ...settingsWith(true), theme: "system" });
    const user = userEvent.setup();
    render(<Settings />);

    await user.click(await screen.findByRole("combobox", { name: en.settings.theme }));
    // The third option, and the two that were already there.
    expect(await screen.findByRole("option", { name: en.settings.themeSystem })).toBeInTheDocument();
    expect(screen.getByRole("option", { name: en.settings.themeDark })).toBeInTheDocument();
    expect(screen.getByRole("option", { name: en.settings.themeLight })).toBeInTheDocument();

    await user.click(screen.getByRole("option", { name: en.settings.themeSystem }));
    // The *choice* travels and is cached, not the colour it resolved to — a
    // stored "dark" would pin a laptop that changed appearance overnight.
    await waitFor(() => expect(apiMock.updateSettings).toHaveBeenCalledWith({ theme: "system" }));
    expect(localStorage.getItem("kiwano.theme")).toBe("system");
  });
});

describe("the request-log limits", () => {
  it("says keep all rather than showing a zero-day retention", async () => {
    apiMock.getSettings.mockResolvedValue({ ...settingsWith(true), log_retention_days: 0 });
    render(<Settings />);

    expect(await screen.findByText(en.settings.logRetention)).toBeInTheDocument();
    expect(screen.getByText(en.settings.keepAll)).toBeInTheDocument();
    // …and the body cap beside it, which is unlimited for the same reason.
    expect(screen.getByText(en.settings.noLimit)).toBeInTheDocument();
  });

  it("shows a stored retention the list does not carry", async () => {
    // Set from the CLI, or by an older build: it must read as itself rather
    // than silently as the default.
    apiMock.getSettings.mockResolvedValue({ ...settingsWith(true), log_retention_days: 14 });
    render(<Settings />);

    expect(await screen.findByText(en.settings.days.replace("{count}", "14"))).toBeInTheDocument();
  });

  it("patches the body cap the row owns, in bytes", async () => {
    apiMock.getSettings.mockResolvedValue(settingsWith(true));
    apiMock.updateSettings.mockResolvedValue({ ...settingsWith(true), log_max_body_bytes: 4194304 });
    const user = userEvent.setup();
    render(<Settings />);

    await user.click(await screen.findByRole("combobox", { name: en.settings.logBodyCap }));
    await user.click(
      await screen.findByRole("option", { name: en.settings.mb.replace("{count}", "4") }),
    );

    // The label is megabytes and the setting is bytes: the conversion is this
    // control's job, and a row that sent "4" would cap every body at 4 bytes.
    await waitFor(() =>
      expect(apiMock.updateSettings).toHaveBeenCalledWith({ log_max_body_bytes: 4 * 1024 * 1024 }),
    );
  });

  it("patches the admission cap, and reads its zero as the default rather than as no limit", async () => {
    apiMock.getSettings.mockResolvedValue(settingsWith(true));
    apiMock.updateSettings.mockResolvedValue({ ...settingsWith(true), max_body_bytes: 64 * 1024 * 1024 });
    const user = userEvent.setup();
    render(<Settings />);

    // Zero is the built-in default here, not "unlimited": admission always has
    // a limit, so the stored zero must not read as the body cap's "No limit"
    // on the row above it.
    expect(await screen.findByRole("combobox", { name: en.settings.bodyAdmission })).toHaveTextContent(
      en.settings.admissionDefault.replace("{count}", "32"),
    );

    await user.click(screen.getByRole("combobox", { name: en.settings.bodyAdmission }));
    await user.click(
      await screen.findByRole("option", { name: en.settings.mb.replace("{count}", "64") }),
    );

    // Its own key: the two body rows share a control shape and differ only in
    // which field they carry.
    await waitFor(() =>
      expect(apiMock.updateSettings).toHaveBeenCalledWith({ max_body_bytes: 64 * 1024 * 1024 }),
    );
  });

  it("patches the credential detector's mode, spelled as the gateway reads it", async () => {
    apiMock.getSettings.mockResolvedValue(settingsWith(true));
    apiMock.updateSettings.mockResolvedValue({ ...settingsWith(true), dlp_mode: "off" });
    const user = userEvent.setup();
    render(<Settings />);

    // A segmented control rather than a switch, so both answers are on screen
    // at once and the click names the one being chosen.
    await user.click(await screen.findByRole("button", { name: en.settings.off }));

    // The string is the contract: it goes through `update_settings` into the
    // blob the gateway reads, where `DlpMode::parse_str` knows "off" and
    // "alert" and nothing else.
    await waitFor(() => expect(apiMock.updateSettings).toHaveBeenCalledWith({ dlp_mode: "off" }));
  });

  it("shows the mode that is stored, and sends the other one", async () => {
    apiMock.getSettings.mockResolvedValue({ ...settingsWith(true), dlp_mode: "off" });
    apiMock.updateSettings.mockResolvedValue({ ...settingsWith(true), dlp_mode: "alert" });
    const user = userEvent.setup();
    render(<Settings />);

    // The stored answer is the one marked, which is the whole reason the row is
    // a segmented control and not a switch with a position.
    expect(await screen.findByRole("button", { name: en.settings.off })).toHaveClass("active");

    await user.click(screen.getByRole("button", { name: en.settings.dlpAlert }));
    await waitFor(() =>
      expect(apiMock.updateSettings).toHaveBeenCalledWith({ dlp_mode: "alert" }),
    );
  });
});

// The two waits a stream can die in. The gateway enforces them; this screen is
// where they are set, so what has to hold here is that the stored value is what
// is on screen — a row that reads as "off" while the gateway is holding a
// two-minute limit is worse than no row at all.
describe("the streaming timeouts", () => {
  it("shows the stored waits", async () => {
    apiMock.getSettings.mockResolvedValue(settingsWith(true));
    render(<Settings />);

    expect(await screen.findByText(en.settings.streamFirstByte)).toBeInTheDocument();
    expect(screen.getByText(en.settings.streamIdle)).toBeInTheDocument();
    // Both fixtures carry 120s, one on each side of the stream.
    expect(
      screen.getAllByText(en.settings.seconds.replace("{count}", "120")),
    ).toHaveLength(2);
  });

  it("says off when a limit is off, rather than showing a zero-second wait", async () => {
    apiMock.getSettings.mockResolvedValue({ ...settingsWith(true), stream_idle_secs: 0 });
    render(<Settings />);

    expect(await screen.findByText(en.settings.streamIdle)).toBeInTheDocument();
    // Scoped to this row's control rather than searched for by text: "Off" is a
    // shared word, and any other control that offers an off answer puts a second
    // one on the screen.
    expect(await screen.findByRole("combobox", { name: en.settings.streamIdle })).toHaveTextContent(
      en.settings.off,
    );
  });

  it("patches the wait the row owns", async () => {
    apiMock.getSettings.mockResolvedValue(settingsWith(true));
    apiMock.updateSettings.mockResolvedValue({
      ...settingsWith(true),
      stream_idle_secs: 0,
    });
    const user = userEvent.setup();
    render(<Settings />);

    // Named, so the control is findable — by a reader and by this test.
    await user.click(await screen.findByRole("combobox", { name: en.settings.streamIdle }));
    await user.click(await screen.findByRole("option", { name: en.settings.off }));

    // Its own key, not the neighbouring row's: the two rows share a control type
    // and differ only in which field they carry.
    await waitFor(() =>
      expect(apiMock.updateSettings).toHaveBeenCalledWith({ stream_idle_secs: 0 }),
    );
  });
});

describe("the update row while a transfer runs", () => {
  // The install state is module-level and subscribes once for the app's
  // lifetime — that is the whole point of `lib/updateInstall` — so the emitter
  // is captured here rather than per test: a second `startUpdateInstall` is
  // ignored by design, and a test that waited for it would wait forever.
  let emit: ((p: unknown) => void) | null = null;
  beforeAll(async () => {
    apiMock.onUpdateProgress.mockImplementation(async (cb: (p: unknown) => void) => {
      emit = cb;
      return () => {};
    });
    // Never resolves: every test below is inside a transfer that is running.
    apiMock.downloadAndInstallAppUpdate.mockReturnValue(new Promise(() => {}));
    startUpdateInstall();
    await waitFor(() => expect(emit).not.toBeNull());
  });

  const fire = (events: Array<Record<string, unknown>>) => {
    for (const e of events) emit!(e);
  };

  it("says what the installer is doing, which the download phase cannot", async () => {
    apiMock.getSettings.mockResolvedValue(settingsWith(true));
    render(<Settings />);
    fire([{ phase: "installing", downloaded: 12_300_000, total: 12_300_000 }]);

    // The verify/unpack/replace step is the part that used to pass in silence —
    // no event, no label, nothing between the last chunk and the relaunch.
    expect(await screen.findByText(en.settings.installing)).toBeInTheDocument();
    // Nothing is downloading, so there is no length to draw a bar against.
    expect(screen.queryByRole("progressbar")).toBeNull();
  });

  it("shows bytes instead of a bar when the server sent no length", async () => {
    apiMock.getSettings.mockResolvedValue(settingsWith(true));
    render(<Settings />);
    fire([{ phase: "downloading", downloaded: 3_000_000, total: null }]);

    // A bar pinned at 0% is what a stalled transfer looks like: the row reports
    // the bytes it has instead, and draws no bar at all.
    expect(await screen.findByText(/3 MB/)).toBeInTheDocument();
    expect(screen.queryByRole("progressbar")).toBeNull();
  });

  it("shows bytes, percent and speed while the length is known", async () => {
    apiMock.getSettings.mockResolvedValue(settingsWith(true));
    render(<Settings />);
    fire([{ phase: "downloading", downloaded: 6_150_000, total: 12_300_000 }]);

    const bar = await screen.findByRole("progressbar");
    expect(bar.getAttribute("aria-valuenow")).toBe("50");
    expect(screen.getByText(/6.2 MB \/ 12.3 MB/)).toBeInTheDocument();
  });
});
