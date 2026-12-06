import type {
  CommitEntry, DashboardHooks, LiveCommitEvent, RepoStatus, StatusPayload, TabName, TelemetryWindow, Tone,
} from "./types.js";

type StorageName = "localStorage" | "sessionStorage";

interface ActivityStream {
  repoId: string;
  cursor: string;
  controller: AbortController | null;
}

interface MetricHistory {
  cpu: number[];
  ram: number[];
  tx: number[];
  velocity: number[];
  latency: number[];
  tokens: number[];
}

export function byId<T extends HTMLElement = HTMLElement>(id: string): T | null {
  return document.getElementById(id) as T | null;
}

const sessionKey = "sace.status.bearer";

const themeKey = "sace.status.theme";

const repoKey = "sace.status.repo";

const tabKey = "sace.status.tab";

const windowKey = "sace.status.window";

const TELEMETRY_WINDOWS: readonly TelemetryWindow[] = ["15m", "1h", "24h", "7d", "all"];

const numFmt = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });

export const intFmt = new Intl.NumberFormat(undefined, { maximumFractionDigits: 0 });

const formatted = (v: number | null | undefined): string => v == null ? "—" : numFmt.format(v);

const shortId = (v: string | null | undefined): string => v ? v.slice(0, 7) : "—";

const AGENT_COLORS: Readonly<Record<string, string>> = {
  antigravity: "var(--lane-0)",
  claude: "var(--lane-2)",
  codex: "var(--lane-3)",
  "local-sgp": "var(--sace-fg-secondary)"
};

const FALLBACK_COLORS = [
  "var(--lane-0)",
  "var(--lane-2)",
  "var(--lane-3)",
  "var(--lane-1)",
  "var(--lane-4)"
] as const;

function el(tag: string, text: string | null, className: string): HTMLElement {
  const node = document.createElement(tag);
  if (text != null && text !== "") node.textContent = text;
  if (className) node.className = className;
  return node;
}

function bytes(v: number | null | undefined): string {
  if (v == null) return "—";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let i = 0;
  let scaled = v;
  while (scaled >= 1024 && i < units.length - 1) { scaled /= 1024; i++; }
  return formatted(scaled) + " " + units[i];
}

function compact(v: number | null | undefined): string {
  if (v == null) return "—";
  if (v >= 1_000_000) return formatted(v / 1_000_000) + "M";
  if (v >= 1_000) return formatted(v / 1_000) + "k";
  return intFmt.format(v);
}

function fmtMs(v: number | null | undefined): string {
  if (v == null) return "—";
  return v < 1000 ? intFmt.format(v) + " ms" : formatted(v / 1000) + " s";
}

function plural(n: number, word: string): string { return intFmt.format(n) + " " + word + (n === 1 ? "" : "s"); }

function isSyncAgent(agent: string | null | undefined): boolean { return /sync/i.test(agent || ""); }

export function agentColor(agent: string | null | undefined): string {
  const key = (agent || "").toLowerCase();
  if (isSyncAgent(key)) return "var(--lane-1)";
  for (const [prefix, color] of Object.entries(AGENT_COLORS)) {
    if (key.includes(prefix)) return color;
  }
  let h = 0;
  for (let i = 0; i < key.length; i++) h = ((h << 5) - h + key.charCodeAt(i)) | 0;
  return FALLBACK_COLORS[Math.abs(h) % FALLBACK_COLORS.length] ?? FALLBACK_COLORS[0];
}

export function serverNow(): number { return lastSample.ms + (performance.now() - lastSample.perf); }

export function relTime(tsMs: number | null | undefined): string {
  if (!tsMs) return "—";
  const diff = Math.max(0, Math.floor((serverNow() - tsMs) / 1000));
  if (diff < 60) return diff + "s ago";
  if (diff < 3600) return Math.floor(diff / 60) + "m ago";
  if (diff < 86400) return Math.floor(diff / 3600) + "h ago";
  return Math.floor(diff / 86400) + "d ago";
}

function preference(storage: StorageName, key: string): string | null {
  try { return window[storage].getItem(key); } catch { return null; }
}

function save(storage: StorageName, key: string, value: string | null | undefined): void {
  try {
    if (value) window[storage].setItem(key, value);
    else window[storage].removeItem(key);
  } catch {}
}

function replaceUrl(url: URL): void {
  try { window.history.replaceState(window.history.state, "", url.href); } catch {}
}

let token = preference("sessionStorage", sessionKey) || "";

// A `token` URL fragment (from `sace ui`) seeds the session token once and is then scrubbed from the URL.
function adoptFragmentToken(): void {
  const fragmentToken = new URLSearchParams(window.location.hash.slice(1)).get("token");
  if (fragmentToken === null) return;
  const url = new URL(window.location.href);
  url.hash = "";
  replaceUrl(url);
  if (fragmentToken.trim()) {
    token = fragmentToken.trim();
    save("sessionStorage", sessionKey, token);
  }
}

function normalizeTab(tab: string | null | undefined): TabName | null {
  if (tab === "graph" || tab === "merge") return tab;
  if (tab === "server" || tab === "infra") return "server";
  if (tab === "policy" || tab === "auth") return "policy";
  if (tab === "activity" || tab === "observatory") return "activity";
  return null;
}

function normalizeWindow(value: string | null | undefined): TelemetryWindow | null {
  return TELEMETRY_WINDOWS.find(option => option === value) ?? null;
}

const params = new URLSearchParams(window.location.search);

const savedRepo = preference("localStorage", repoKey);

let selectedRepo = params.get("repo") || savedRepo || "";

let activeTab: TabName = normalizeTab(params.get("tab"))
  || normalizeTab(preference("localStorage", tabKey)) || "graph";

let telemetryWindow: TelemetryWindow = normalizeWindow(params.get("window"))
  || normalizeWindow(preference("localStorage", windowKey)) || "all";

let restoreRepo = true;

let latestStatus: StatusPayload | undefined;

let previousStatus: StatusPayload | undefined;

let lastSample = { ms: Date.now(), perf: performance.now() };

let cpu: number | null = null;

let velocity: number | null = null;

let pollTimer: ReturnType<typeof setTimeout> | undefined;

let pollController: AbortController | undefined;

let activity: ActivityStream | undefined;

export const liveEventsByRepo = new Map<string, CommitEntry[]>();

export const metricHistory: MetricHistory = { cpu: [], ram: [], tx: [], velocity: [], latency: [], tokens: [] };

export function branchColor(name: string | null | undefined, idx?: number): string {
  if (name === "main") return "var(--lane-0)";
  if (idx !== undefined && Number.isInteger(idx)) return "var(--lane-" + ((idx % 5 + 5) % 5) + ")";
  let hash = 0;
  for (const character of name || "") hash = (Math.imul(hash, 31) + (character.codePointAt(0) ?? 0)) | 0;
  return "var(--lane-" + (Math.abs(hash) % 5) + ")";
}

export function authHeaders(): Record<string, string> {
  return token ? { Authorization: "Bearer " + token } : {};
}

export function setText(id: string, value: string): void {
  const node = byId(id);
  if (node) node.textContent = value;
}

function show(id: string, visible: boolean): void {
  const node = byId(id);
  if (node) node.hidden = !visible;
}

function listen<K extends keyof HTMLElementEventMap>(
  id: string, type: K, handler: (event: HTMLElementEventMap[K]) => void,
): void {
  byId(id)?.addEventListener(type, handler);
}

export function currentRepo(): RepoStatus | undefined {
  return latestStatus?.repos.find(repo => repo.repo_id === selectedRepo);
}

function persistSelection(): void {
  const url = new URL(window.location.href);
  url.searchParams.set("tab", activeTab);
  if (selectedRepo) url.searchParams.set("repo", selectedRepo);
  else url.searchParams.delete("repo");
  if (url.href !== window.location.href) replaceUrl(url);
  save("localStorage", tabKey, activeTab);
  if (selectedRepo) save("localStorage", repoKey, selectedRepo);
}

function updateTabs(): void {
  setText("topbar-view-title", TAB_TITLES[activeTab]);
  show("hdr-split-merge-btn", activeTab === "graph");
  show("hdr-expand-graph-btn", activeTab === "merge");
  show("hdr-sync-git-btn", activeTab === "activity" || activeTab === "graph");
  for (const tab of Object.keys(TAB_TITLES) as TabName[]) {
    const button = byId("tab-" + tab);
    if (button) {
      button.setAttribute("aria-selected", String(tab === activeTab));
      button.tabIndex = tab === activeTab ? 0 : -1;
    }
    show("panel-" + tab, tab === activeTab);
  }
}

function updateWindowButtons(): void {
  for (const option of TELEMETRY_WINDOWS) {
    byId("tools-window-" + option)?.setAttribute("aria-pressed", String(option === telemetryWindow));
  }
}

function setTelemetryWindow(value: string): void {
  const normalized = normalizeWindow(value);
  if (!normalized || normalized === telemetryWindow) return;
  telemetryWindow = normalized;
  save("localStorage", windowKey, telemetryWindow);
  metricHistory.latency.length = 0;
  metricHistory.tokens.length = 0;
  updateWindowButtons();
  render();
  void poll();
}

export function setTab(tab: string): void {
  const normalized = normalizeTab(tab);
  if (!normalized) return;
  activeTab = normalized;
  persistSelection();
  updateTabs();
  render();
}

export function setRepo(repoId: string | null | undefined): void {
  if (!repoId || repoId === selectedRepo) return;
  hooks.closeInspector?.();
  selectedRepo = repoId;
  restoreRepo = false;
  show("hdr-sync-status", false);
  setText("hdr-sync-status", "");
  persistSelection();
  updatePicker();
  connectActivity();
  render();
}

function updatePicker(): void {
  const picker = byId<HTMLSelectElement>("repo-select");
  if (!picker || !latestStatus) return;
  const ids = latestStatus.repos.map(repo => repo.repo_id);
  const options = Array.from(picker.options, option => option.value);
  if (JSON.stringify(options) !== JSON.stringify(ids)) {
    picker.replaceChildren(...ids.map(id => new Option(id, id)));
  }
  picker.disabled = ids.length === 0;
  picker.value = selectedRepo;
}

function selectAvailableRepo(status: StatusPayload): void {
  const repos = status.repos;
  const first = repos[0];
  if (!first) return;
  const exists = (id: string | null): id is string => repos.some(repo => repo.repo_id === id);
  if (!exists(selectedRepo)) {
    selectedRepo = restoreRepo && exists(savedRepo) ? savedRepo : first.repo_id;
  }
  restoreRepo = false;
  persistSelection();
}

function applyTheme(theme: "dark" | "light"): void {
  document.documentElement.dataset.theme = theme;
  for (const id of ["theme-button", "gate-theme-btn"]) {
    const button = byId(id);
    if (!button) continue;
    const dark = theme === "dark";
    button.textContent = dark ? "☀" : "☾";
    button.setAttribute("aria-label", dark ? "Switch to light theme" : "Switch to dark theme");
  }
}

function toggleTheme(): void {
  const theme = document.documentElement.dataset.theme === "dark" ? "light" : "dark";
  save("localStorage", themeKey, theme);
  applyTheme(theme);
}

function setAuthLocked(locked: boolean): void {
  document.body.classList.toggle("auth-locked", locked);
  show("auth-gate", locked);
  show("details", !locked && !!latestStatus);
  setText("token-button", token && !locked && latestStatus ? "Sign out" : "Login");
}

function setToken(value: string): void {
  token = value.trim();
  signedOut = !token;
  save("sessionStorage", sessionKey, token);
  stopActivity();
  latestStatus = undefined;
  previousStatus = undefined;
  liveEventsByRepo.clear();
  for (const series of Object.values(metricHistory)) series.length = 0;
  hooks.closeInspector?.();
  show("clear-token", !!token);
  show("auth", false);
  setText("gate-message", signedOut ? "Signed out." : "");
  setText("auth-message", "");
  setAuthLocked(signedOut);
  render();
  void poll();
}

function submitToken(event: SubmitEvent, inputId: string): void {
  event.preventDefault();
  const form = event.currentTarget instanceof HTMLFormElement ? event.currentTarget : null;
  const input = byId<HTMLInputElement>(inputId) || form?.querySelector<HTMLInputElement>("input[name=token]");
  const value = input?.value.trim();
  if (!input || !value) return;
  input.value = "";
  setToken(value);
}

function renderContext(repo: RepoStatus | undefined): void {
  const branches = repo?.branches || [];
  const head = branches.find(branch => branch.is_default) || branches.find(branch => branch.name === "main") || branches[0];
  const headLabel = head ? head.name + " @ " + shortId(head.commit_id || head.sha || head.oid || head.target) : "—";
  setText("ctx-repo", repo?.repo_id || "No repository");
  setText("ctx-head", headLabel);
  const exportBtn = byId<HTMLButtonElement>("hdr-export-pr-btn");
  if (exportBtn) exportBtn.disabled = !repo;
  const facts: string[] = [];
  if (repo?.symbol_count != null) facts.push(compact(repo.symbol_count) + " symbols");
  if (repo?.container_count != null) facts.push(compact(repo.container_count) + " files");
  if (repo) {
    facts.push(plural(branches.length, "branch").replace("branchs", "branches"));
    facts.push(plural(repo.merges_count || 0, "merge"));
  }
  setText("ctx-facts", facts.join(" · "));
}

function updateSyncChip(): void {
  const chip = byId("sync-chip");
  if (!chip) return;
  const gs = currentRepo()?.git_sync;
  const tracked = !!gs && (!!gs.last_synced_at_ms || !!gs.last_synced_git_sha
    || !!gs.auto_sync_interval_seconds || gs.ahead != null || gs.behind != null
    || ["up_to_date", "ahead", "behind", "diverged", "conflict"].includes(gs.state ?? ""));
  chip.hidden = !tracked;
  if (!gs || !tracked) {
    delete chip.dataset.resolvable;
    chip.removeAttribute("role");
    chip.removeAttribute("tabindex");
    return;
  }
  const resolvable = gs.state === "conflict" || gs.state === "diverged";
  if (resolvable) {
    chip.dataset.resolvable = "true";
    chip.setAttribute("role", "button");
    chip.tabIndex = 0;
  } else {
    delete chip.dataset.resolvable;
    chip.removeAttribute("role");
    chip.removeAttribute("tabindex");
  }
  chip.dataset.state = gs.state === "conflict" || gs.auto_sync_outcome === "error"
    ? "bad" : resolvable || (gs.behind ?? 0) > 0 ? "warn" : "good";
  const last = gs.last_synced_at_ms || gs.auto_sync_last_attempt_ms;
  const parts: string[] = [];
  setText("sync-when", last ? "synced " + relTime(last) : "Awaiting sync");
  setText("sync-ref", gs.tracking_ref || "origin-main");
  const ring = byId("sync-ring-progress");
  if (ring) {
    const interval = gs.auto_sync_interval_seconds;
    const progress = interval && last
      ? Math.min(1, Math.max(0, (serverNow() - last) / (interval * 1000))) : 0;
    ring.style.strokeDashoffset = String(43.98 * (1 - progress));
  }
  if (gs.ahead != null) parts.push(intFmt.format(gs.ahead) + " ahead");
  if (gs.behind != null) parts.push(intFmt.format(gs.behind) + " behind");
  if ((gs.conflicts ?? 0) > 0) parts.push(plural(gs.conflicts ?? 0, "conflict"));
  else if (resolvable) parts.push(gs.state === "conflict" ? "Conflict" : "Diverged");
  if (gs.auto_sync_outcome === "error") parts.push("Last sync failed");
  setText("sync-state", parts.join(" · "));
  chip.title = [gs.tracking_ref, ...parts, byId("sync-when")?.textContent].filter(Boolean).join(" · ");
}

function sparkline(id: string, series: readonly number[]): void {
  const node = byId(id);
  if (!node) return;
  const scale = Math.max(1, ...series);
  node.replaceChildren(...series.map(value => {
    const bar = el("span", "", "kpi-bar");
    bar.style.setProperty("--bar-height", Math.max(8, Math.round(100 * value / scale)) + "%");
    return bar;
  }));
}

function renderKpis(status: StatusPayload, repo: RepoStatus | undefined): void {
  const telemetry = status.telemetry || {};
  const agents = repo?.active_agents || [];
  const leases = repo?.active_leases || 0;
  const calls = telemetry.calls ?? 0;
  const latency = calls > 0 ? telemetry.p50_ms : null;
  const rss = status.server?.total_rss_bytes ?? status.process?.rss_bytes;
  setText("kpi-agents-num", intFmt.format(agents.length));
  setText("kpi-agents-sub", plural(leases, "open transaction"));
  sparkline("kpi-agents-bars", metricHistory.tx);
  setText("kpi-velocity-num", formatted(velocity));
  setText("kpi-velocity-sub", "Commits per minute");
  sparkline("kpi-velocity-bars", metricHistory.velocity);
  setText("kpi-latency-num", fmtMs(latency));
  setText("kpi-latency-sub", calls > 0 ? "p95 " + fmtMs(telemetry.p95_ms) : "No tool calls yet");
  sparkline("kpi-latency-bars", metricHistory.latency);
  setText("kpi-compute-num", compact(telemetry.estimated_tokens ?? 0));
  setText("kpi-compute-sub", plural(calls, "tool call") + " · " + bytes(rss) + " total");
  sparkline("kpi-compute-bars", metricHistory.tokens);
}

function pushSeries(series: number[], value: number | null | undefined): void {
  if (typeof value !== "number" || !Number.isFinite(value)) return;
  series.push(value);
  if (series.length > 12) series.shift();
}

function rate(
  value: number | null | undefined, before: number | null | undefined, elapsed: number, multiplier: number,
): number | null {
  return elapsed > 0 && value != null && before != null && value >= before
    ? (value - before) * multiplier / elapsed : null;
}

function sample(status: StatusPayload): void {
  const elapsed = previousStatus ? status.sampled_at_ms - previousStatus.sampled_at_ms : Number.NaN;
  cpu = rate(status.process?.cpu_micros_total, previousStatus?.process?.cpu_micros_total, elapsed, 0.1);
  velocity = rate(status.commits?.total, previousStatus?.commits?.total, elapsed, 60000);
  previousStatus = status;
  lastSample = { ms: status.sampled_at_ms || Date.now(), perf: performance.now() };
  const rss = status.process?.rss_bytes;
  const calls = status.telemetry?.calls ?? 0;
  pushSeries(metricHistory.cpu, cpu);
  pushSeries(metricHistory.ram, rss == null ? null : rss / 1048576);
  pushSeries(metricHistory.tx, status.transactions?.active);
  pushSeries(metricHistory.velocity, velocity);
  pushSeries(metricHistory.latency, calls > 0 ? status.telemetry?.p50_ms : null);
  pushSeries(metricHistory.tokens, status.telemetry?.estimated_tokens);
}

function render(): void {
  const repo = currentRepo();
  hooks.renderWorkbench?.(latestStatus, repo, activeTab);
  if (!latestStatus) return;
  renderContext(repo);
  updateSyncChip();
  renderKpis(latestStatus, repo);
  hooks.renderGraph?.(repo);
  hooks.renderFeed?.(repo);
  hooks.renderServer?.(latestStatus, cpu);
}

function onLiveEvent(repoId: string, type: string, event: LiveCommitEvent): void {
  if (type !== "commit" || !event.commit_id) return;
  const commits = liveEventsByRepo.get(repoId) || [];
  const repo = currentRepo();
  const previousCommit = commits[0];
  const statusHead = repo?.last_commit;
  const parent = previousCommit && (previousCommit.timestamp_ms ?? 0) > (statusHead?.timestamp_ms ?? 0)
    ? previousCommit : statusHead;
  if (commits.some(commit => commit.commit_id === event.commit_id)
      || repo?.recent_commits?.some(commit => commit.commit_id === event.commit_id)) return;
  const count = (event.changed_symbols || []).length;
  const commit: CommitEntry = {
    ...event,
    commit_id: event.commit_id,
    kind: "commit",
    parents: parent ? [parent.commit_id] : [],
    timestamp_ms: serverNow(),
    changed_symbols: count,
    message: "Live commit · " + plural(count, "symbol")
  };
  liveEventsByRepo.set(repoId, [commit, ...commits].slice(0, 24));
  hooks.onLiveCommit?.(commit, repo);
  render();
}

async function readEvents(body: NonNullable<Response["body"]>, stream: ActivityStream): Promise<void> {
  let buffer = "";
  let type = "";
  let id = "";
  let data: string[] = [];
  const reader = body.pipeThrough(new TextDecoderStream()).getReader();
  const aborted = (): boolean => stream.controller?.signal.aborted ?? true;
  try {
    while (!aborted()) {
      const { done, value } = await reader.read();
      if (done || aborted()) return;
      buffer += value;
      const lines = buffer.split(/\r?\n/);
      buffer = lines.pop() ?? "";
      for (const line of lines) {
        if (line === "") {
          if (type === "overflow") {
            stream.cursor = "";
            liveEventsByRepo.delete(stream.repoId);
          } else if (data.length) {
            if (id) stream.cursor = id;
            onLiveEvent(stream.repoId, type, JSON.parse(data.join("\n")) as LiveCommitEvent);
          }
          type = "";
          id = "";
          data = [];
        } else if (line.startsWith("event:")) type = line.slice(6).trimStart();
        else if (line.startsWith("id:")) id = line.slice(3).trimStart();
        else if (line.startsWith("data:")) data.push(line.slice(5).replace(/^ /, ""));
      }
    }
  } finally {
    await reader.cancel().catch(() => {});
  }
}

function streamLabel(label: string, tone: Tone): void {
  setText("activity-label", label);
  const dot = byId("activity-dot");
  if (dot) dot.dataset.tone = tone;
}

async function streamActivity(stream: ActivityStream): Promise<void> {
  stream.controller = new AbortController();
  const { signal } = stream.controller;
  const headers: Record<string, string> = { ...authHeaders(), Accept: "text/event-stream" };
  if (stream.cursor) headers["Last-Event-ID"] = stream.cursor;
  try {
    const response = await fetch("/v1/repos/" + encodeURIComponent(stream.repoId) + "/events", {
      headers, signal, cache: "no-store", redirect: "error"
    });
    if (signal.aborted) return;
    if (!response.ok || !response.body) return;
    streamLabel("Live", "good");
    await readEvents(response.body, stream);
  } catch {
    // The next status poll reconnects the stream.
  } finally {
    if (activity === stream) {
      stream.controller = null;
      streamLabel("Reconnecting", "warn");
    }
  }
}

function stopActivity(): void {
  activity?.controller?.abort();
  activity = undefined;
}

function connectActivity(): void {
  const repoId = currentRepo()?.repo_id;
  if (activity?.repoId !== repoId) stopActivity();
  if (!token || !repoId) {
    streamLabel(repoId ? "Stream paused" : "No repos", "");
    show("activity-auth-btn", !!repoId && !token);
    return;
  }
  show("activity-auth-btn", false);
  activity ||= { repoId, cursor: "", controller: null };
  if (activity.controller) return;
  streamLabel("Connecting", "");
  void streamActivity(activity);
}

export async function poll(): Promise<void> {
  clearTimeout(pollTimer);
  pollController?.abort();
  if (signedOut) {
    pollController = undefined;
    return;
  }
  const controller = new AbortController();
  pollController = controller;
  const timeout = setTimeout(() => controller.abort(), 10000);
  try {
    const response = await fetch("/v1/status?window=" + encodeURIComponent(telemetryWindow), {
      headers: authHeaders(), signal: controller.signal, cache: "no-store", redirect: "error"
    });
    if (pollController !== controller || controller.signal.aborted) return;
    if (response.status === 401) {
      stopActivity();
      latestStatus = undefined;
      hooks.closeInspector?.();
      if (token) {
        setText("gate-message", "Access key rejected. Check your token and try again.");
        setText("auth-message", "Access key rejected.");
      } else {
        setText("gate-message", "Enter an access key to continue.");
      }
      setAuthLocked(true);
      render();
      return;
    }
    if (!response.ok) return;
    const status = await response.json() as StatusPayload;
    if (pollController !== controller || controller.signal.aborted) return;
    latestStatus = status;
    sample(status);
    selectAvailableRepo(status);
    updatePicker();
    setText("gate-message", "");
    setText("auth-message", "");
    setAuthLocked(false);
    const healthy = status.health === "healthy";
    setText("heartbeat", healthy ? "Server healthy" : "Server degraded");
    const dot = byId("heartbeat-dot");
    if (dot) dot.dataset.tone = healthy ? "good" : "warn";
    connectActivity();
    render();
  } catch {
    // Keep the last successful sample during transient failures.
  } finally {
    clearTimeout(timeout);
    if (pollController === controller) {
      pollController = undefined;
      pollTimer = setTimeout(poll, 2000);
    }
  }
}

/** Late-bound renderers owned by modules that load after core (wired by main). */
export const hooks: DashboardHooks = {};

export function getTelemetryWindow(): TelemetryWindow {
  return telemetryWindow;
}

export function getLatestStatus(): StatusPayload | undefined {
  return latestStatus;
}

function closeTopDialog(event: KeyboardEvent): void {
  if (event.key !== "Escape" || event.defaultPrevented) return;
  const dialog = [...document.querySelectorAll<HTMLDialogElement>("dialog[open]")].at(-1);
  if (dialog) {
    event.preventDefault();
    if (typeof dialog.requestClose === "function") dialog.requestClose();
    else dialog.close();
  } else {
    const close = byId("drawer-close");
    if (close && byId("inspector-drawer")?.hidden === false) close.click();
  }
}

/** Wires the shell chrome (theme, auth, tabs, telemetry window) and starts polling. */
export function startCore(): void {
  adoptFragmentToken();
  const savedTheme = preference("localStorage", themeKey);
  const systemTheme = window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
  applyTheme(savedTheme === "dark" || savedTheme === "light" ? savedTheme : systemTheme);
  for (const id of ["theme-button", "gate-theme-btn"]) listen(id, "click", toggleTheme);
  listen("auth-gate-form", "submit", event => submitToken(event, "gate-token"));
  listen("auth", "submit", event => submitToken(event, "token"));
  listen("clear-token", "click", () => setToken(""));
  listen("token-button", "click", () => {
    if (token && latestStatus) {
      setToken("");
      byId("gate-token")?.focus();
      return;
    }
    const auth = byId("auth");
    if (!auth) {
      setAuthLocked(true);
      byId("gate-token")?.focus();
      return;
    }
    auth.hidden = !auth.hidden;
    if (!auth.hidden) byId("token")?.focus();
  });
  listen("activity-auth-btn", "click", () => {
    show("auth", true);
    byId("token")?.focus();
  });
  const tabs = Object.keys(TAB_TITLES) as TabName[];
  tabs.forEach((tab, index) => {
    listen("tab-" + tab, "click", () => setTab(tab));
    listen("tab-" + tab, "keydown", event => {
      const offset = { ArrowLeft: -1, ArrowUp: -1, ArrowRight: 1, ArrowDown: 1 }[event.key];
      const next = event.key === "Home" ? tabs.at(0) : event.key === "End" ? tabs.at(-1)
        : offset === undefined ? undefined : tabs[(index + offset + tabs.length) % tabs.length];
      if (!next) return;
      event.preventDefault();
      setTab(next);
      byId("tab-" + next)?.focus();
    });
  });
  listen("sync-chip", "keydown", event => {
    const chip = event.currentTarget instanceof HTMLElement ? event.currentTarget : null;
    if (chip?.dataset.resolvable !== "true") return;
    if (event.key !== "Enter" && event.key !== " ") return;
    event.preventDefault();
    chip.click();
  });
  listen("repo-select", "change", event => {
    if (event.currentTarget instanceof HTMLSelectElement) setRepo(event.currentTarget.value);
  });
  for (const option of TELEMETRY_WINDOWS) {
    listen("tools-window-" + option, "click", () => setTelemetryWindow(option));
  }
  window.addEventListener("sace:refresh", () => void poll());
  document.addEventListener("keydown", closeTopDialog);
  show("clear-token", !!token);
  setText("token-button", "Login");
  updateTabs();
  updateWindowButtons();
  setInterval(updateSyncChip, 1000);
  void poll();
}

const TAB_TITLES: Readonly<Record<TabName, string>> = {
  graph: "Graph", merge: "Merge & Diff", activity: "Activity", policy: "Policy & Auth", server: "Server"
};

let signedOut = false;

export function apiFetch(path: string, signal?: AbortSignal): Promise<Response> {
  return fetch(path, { headers: authHeaders(), signal, cache: "no-store", redirect: "error" });
}
