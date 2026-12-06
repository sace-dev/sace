import { agentColor, byId, currentRepo, getLatestStatus, getTelemetryWindow, hooks, metricHistory, setText } from "./core.js";
import type {
  AdapterGroup, AgentTelemetry, ConnectedMachine, GitSyncStatus, MemoryBudget, RecentClient, RepoStatus, ServerMemory, StatusPayload,
  TelemetryBucket, TelemetrySummary, TelemetryWindow, Tone,
} from "./types.js";

type ToolsView = "tool" | "agent";

type WindowedSpan = Exclude<TelemetryWindow, "all">;

interface Machine {
  name: string;
  ips: Set<string>;
  agents: Set<string>;
  calls: number;
  seen: number | null;
}

interface SeriesHistory {
  cpu: number[];
  ram: number[];
  tx: number[];
}

const number = new Intl.NumberFormat();

const decimal = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });

const colors = ["--sace-stripe1", "--sace-stripe3", "--sace-status-success"] as const;

const laneInfo = [
  ["fast_ast", "Fast AST parsing", "budget-seg-fast"],
  ["compile", "Compile & check", "budget-seg-compile"],
  ["test", "Isolated test runs", "budget-seg-test"]
] as const;

const expandedRepos = new Set<string>();

const WINDOW_LABELS: Readonly<Record<WindowedSpan, string>> = {
  "15m": "Last 15 minutes",
  "1h": "Last 1 hour",
  "24h": "Last 24 hours",
  "7d": "Last 7 days"
};

const WINDOW_MS: Readonly<Record<WindowedSpan, number>> = { "15m": 900000, "1h": 3600000, "24h": 86400000, "7d": 604800000 };

const DAY_MS = 86400000;

const dateTime = new Intl.DateTimeFormat(undefined, {
  month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hourCycle: "h23"
});

const clock = new Intl.DateTimeFormat(undefined, { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });

let toolsView: ToolsView = "tool";

function finite(value: number | null | undefined): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

function colorAt(index: number): string {
  return colors[index % colors.length] ?? colors[0];
}

function element(tag: string, className?: string, text?: string | null): HTMLElement {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text != null) node.textContent = text;
  return node;
}

function setRows(id: string, rows: readonly HTMLElement[], emptyMessage?: string): void {
  const node = byId(id);
  if (!node) return;
  node.replaceChildren(...(rows.length ? rows : [element("p", "muted", emptyMessage)]));
}

function count(value: number | null | undefined, singular: string, plural = singular + "s"): string {
  return value == null ? "— " + plural
    : number.format(value) + " " + (value === 1 ? singular : plural);
}

function mibValue(value: number | null | undefined): string {
  return value == null ? "—" : decimal.format(value) + " MiB";
}

function humanBytes(value: number | null | undefined): string {
  if (!finite(value)) return "—";
  const mebibytes = value / 1048576;
  return mebibytes >= 1024 ? (mebibytes / 1024).toFixed(2) + " GiB"
    : number.format(Math.round(mebibytes)) + " MiB";
}

function compactNumber(value: number | null | undefined): string {
  if (!finite(value)) return "—";
  if (value >= 1e6) return decimal.format(value / 1e6) + "M";
  if (value >= 1e5) return number.format(Math.round(value / 1e3)) + "k";
  if (value >= 1e3) return decimal.format(value / 1e3) + "k";
  return number.format(Math.round(value));
}

function relativeTime(now: number, timestamp: number | null | undefined, recent = "just now"): string {
  if (timestamp == null) return "—";
  const seconds = Math.max(0, Math.floor((now - timestamp) / 1000));
  if (seconds < 5) return recent;
  if (seconds < 60) return seconds + "s ago";
  if (seconds < 3600) return Math.floor(seconds / 60) + "m ago";
  if (seconds < 86400) return Math.floor(seconds / 3600) + "h ago";
  return Math.floor(seconds / 86400) + "d ago";
}

function statusColor(tone: Exclude<Tone, "">): string {
  return { good: "--sace-status-success", warn: "--sace-status-warning", bad: "--sace-status-danger" }[tone];
}

function dot(tone: Tone, color?: string): HTMLElement {
  const node = element("span", "dot");
  node.setAttribute("aria-hidden", "true");
  node.dataset.tone = tone;
  if (color) node.style.backgroundColor = "var(" + color + ")";
  return node;
}

function svgPath(attributes: Record<string, string | number>): SVGPathElement {
  const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
  for (const [name, value] of Object.entries(attributes)) path.setAttribute(name, String(value));
  return path;
}

function drawSparkline(id: string, history: readonly number[] | undefined, color: string): void {
  const svg = document.getElementById(id);
  if (!svg) return;
  const values = (history ?? []).filter(value => Number.isFinite(value));
  svg.replaceChildren();
  const firstValue = values[0];
  if (firstValue === undefined) return;
  if (values.length === 1) values.push(firstValue);
  const width = 140;
  const height = 30;
  const min = Math.min(...values);
  const range = Math.max(...values) - min || 1;
  const points = values.map((value, index): [number, number] => [
    index * width / (values.length - 1),
    27 - (value - min) * 24 / range
  ]);
  const [startX, startY] = points[0] ?? [0, 0];
  let line = "M" + startX + "," + startY;
  for (let index = 1; index < points.length; index++) {
    const [prevX, prevY] = points[index - 1] ?? [0, 0];
    const [x, y] = points[index] ?? [0, 0];
    const middle = (prevX + x) / 2;
    line += " C" + [middle, prevY, middle, y, x, y].join(",");
  }
  const paint = "var(" + color + ")";
  svg.classList.add("tile-spark");
  svg.setAttribute("viewBox", "0 0 " + width + " " + height);
  svg.setAttribute("preserveAspectRatio", "none");
  svg.append(
    svgPath({ d: line + " V" + height + " H0 Z", fill: paint, "fill-opacity": 0.18 }),
    svgPath({ d: line, fill: "none", stroke: paint, "stroke-width": 1.6,
      "stroke-linecap": "round", "vector-effect": "non-scaling-stroke" })
  );
}

function renderRuntime(status: StatusPayload, history: SeriesHistory, cpu: number | null | undefined): void {
  const { active_workers: active = 0, worker_capacity: capacity = 0, queue_depth: queued = 0 } =
    status.compiler ?? {};
  const tx = status.transactions ?? {};
  const minutes = Math.floor((status.uptime_seconds ?? 0) / 60);
  setText("rt-uptime", "up " + Math.floor(minutes / 60) + "h " + (minutes % 60) + "m");
  setText("rt-cpu", finite(cpu) ? decimal.format(cpu) + "%" : "—");
  setText("rt-cpu-sub", "Process tree CPU (100% = 1 core)");
  const server = status.server ?? {};
  const bytes = server.total_rss_bytes ?? status.process?.rss_bytes;
  setText("rt-ram", mibValue(bytes == null ? null : bytes / 1048576));
  renderRamSplit(server, bytes);
  setText("rt-workers", number.format(active) + " / " + number.format(capacity));
  setText("rt-workers-sub", number.format(queued) + " queued");
  setText("rt-tx", tx.active == null ? "—" : number.format(tx.active));
  setText("rt-tx-sub", tx.complete === false ? "Partial lease count" : count(tx.leases, "active lease"));

  [history.cpu, history.ram, history.tx].forEach((series, index) => {
    drawSparkline(["cpu-spark", "ram-spark", "tx-spark"][index] ?? "cpu-spark", series, colorAt(index));
  });

  const slots = byId("worker-slots");
  if (slots) {
    const filled = capacity > 0 && active > 0
      ? Math.min(12, Math.max(1, Math.round(active * 12 / capacity))) : 0;
    slots.classList.add("slot-bar");
    slots.setAttribute("aria-hidden", "true");
    slots.replaceChildren(...Array.from({ length: 12 }, (_, index) => {
      const pip = element("span", index < filled ? "slot-pip active" : "slot-pip");
      pip.dataset.active = String(index < filled);
      return pip;
    }));
  }
}

function groupBytes(group: AdapterGroup): number {
  if (finite(group.rss_bytes)) return group.rss_bytes;
  if (finite(group.rss_mib)) return group.rss_mib * 1048576;
  return 0;
}

function groupProcs(group: AdapterGroup): number | null {
  const procs = group.count ?? group.procs ?? group.process_count;
  return finite(procs) ? procs : null;
}

function groupLabel(group: AdapterGroup): string {
  return group.name ?? group.label ?? group.command ?? "adapter";
}

function renderRamSplit(server: ServerMemory, total: number | null | undefined): void {
  const groups = Array.isArray(server.adapter_groups) ? server.adapter_groups : [];
  const serverBytes = server.server_rss_bytes;
  const summed = groups.reduce((sum, group) => sum + groupBytes(group), 0);
  const procs = groups.reduce((sum, group) => sum + (groupProcs(group) ?? 0), 0);
  let adapters = server.adapters_rss_bytes ?? (groups.length ? summed : null);
  if (adapters == null && finite(serverBytes) && finite(total)) {
    adapters = Math.max(0, total - serverBytes);
  }
  const warm = server.adapter_process_count ?? server.warm_adapters ?? (groups.length ? procs : null);
  const sub = byId("rt-ram-sub");
  if (finite(serverBytes)) {
    let text = humanBytes(serverBytes) + " server";
    if (finite(adapters)) {
      text += " + " + humanBytes(adapters);
      if (finite(warm)) text += " (" + count(warm, "warm adapter") + ")";
    }
    setText("rt-ram-sub", text);
  } else {
    setText("rt-ram-sub", "Resident memory");
  }
  const sorted = [...groups].sort((left, right) => groupBytes(right) - groupBytes(left));
  const describe = (group: AdapterGroup): string => {
    const procCount = groupProcs(group);
    return groupLabel(group) + " · " + (procCount == null ? "" : count(procCount, "proc") + " · ")
      + humanBytes(groupBytes(group));
  };
  if (sub) {
    sub.title = ["Total resident " + humanBytes(total), ...sorted.map(describe)].join("\n");
  }
  const details = byId("ram-breakdown");
  if (details) details.hidden = !groups.length;
  setText("ram-breakdown-total", groups.length && finite(adapters) ? humanBytes(adapters) : "");
  const list = byId("ram-groups");
  if (!list) return;
  const largest = Math.max(1, ...sorted.map(groupBytes));
  list.replaceChildren(...sorted.map((group, index) => {
    const row = element("li", "ram-group-row");
    row.title = describe(group);
    const label = element("span", "ram-group-label mono", groupLabel(group));
    const groupCount = groupProcs(group);
    const meta = element("span", "ram-group-meta mono",
      (groupCount == null ? "" : count(groupCount, "proc") + " · ") + humanBytes(groupBytes(group)));
    const track = element("span", "ram-group-bar");
    track.setAttribute("aria-hidden", "true");
    const fill = element("span", "ram-group-fill");
    fill.style.width = groupBytes(group) * 100 / largest + "%";
    fill.style.backgroundColor = "var(" + colorAt(index) + ")";
    track.append(fill);
    row.append(label, meta, track);
    return row;
  }));
}

function renderBudget(memory: MemoryBudget): void {
  const levels: Record<string, readonly [string, Tone]> = {
    green: ["Pressure normal", "good"],
    yellow: ["Elevated", "warn"],
    red: ["High", "bad"]
  };
  const pressure = levels[memory.pressure ?? ""] ?? ["—", ""];
  const pill = byId("budget-pressure");
  if (pill) {
    pill.classList.add("pressure-pill");
    pill.textContent = pressure[0];
    pill.dataset.tone = pressure[1];
    const tone = pressure[1] === "warn" ? "warning" : pressure[1] === "bad" ? "danger" : "success";
    pill.style.color = "var(--sace-status-" + tone + ")";
    pill.style.backgroundColor = "var(--sace-status-" + tone + "-surface)";
  }
  const { used_mib: used, limit_mib: limit } = memory;
  const percentage = limit != null && limit > 0 ? Math.min(100, Math.max(0, (used ?? 0) * 100 / limit)) : 0;
  setText("budget-used", mibValue(used));
  setText("budget-of", "of " + mibValue(limit));
  const bar = byId("budget-bar");
  if (bar) {
    bar.classList.add("seg-meter-track");
    bar.removeAttribute("aria-hidden");
    bar.setAttribute("role", "meter");
    bar.setAttribute("aria-label", "Memory budget used");
    bar.setAttribute("aria-valuemin", "0");
    bar.setAttribute("aria-valuemax", "100");
    bar.setAttribute("aria-valuenow", String(Math.round(percentage)));
    bar.setAttribute("aria-valuetext", mibValue(used) + " used of " + mibValue(limit));
  }
  const lanes = new Map((memory.lanes ?? []).map(lane => [lane.name, lane]));
  const weights = laneInfo.map(([name]) => lanes.get(name)?.admitted ?? 0);
  const total = weights.reduce((sum, weight) => sum + weight, 0);
  byId("lanes-list")?.classList.add("lane-list");
  setRows("lanes-list", laneInfo.map(([name, label, segment], index) => {
    const lane = lanes.get(name);
    const laneClass = segment.replace("budget-", "");
    const fill = byId(segment);
    if (fill) {
      // The API exposes cumulative admissions, so they estimate the split of current usage.
      const share = total ? (weights[index] ?? 0) / total : 1 / laneInfo.length;
      fill.classList.add(laneClass);
      fill.style.width = percentage * share + "%";
    }
    const row = element("li", "lane-row");
    const indicator = dot("");
    indicator.classList.add("lane-dot", laneClass);
    const admitted = element("span", "lane-admitted mono", number.format(lane?.admitted ?? 0) + " admitted");
    admitted.style.color = "var(--sace-status-success)";
    const rejected = element("span", "lane-rejected mono", number.format(lane?.rejected ?? 0) + " rejected");
    if ((lane?.rejected ?? 0) > 0) rejected.style.color = "var(--sace-status-danger)";
    row.append(indicator, element("span", "lane-name", label), admitted, rejected);
    return row;
  }));
}

function renderMachines(
  clients: readonly RecentClient[],
  connected: readonly ConnectedMachine[] | undefined,
  now: number,
): void {
  const machines = new Map<string, Machine>();
  if (Array.isArray(connected) && connected.length) {
    for (const entry of connected) {
      const name = entry.host || entry.ips?.[0] || "localhost";
      const agents = new Set<string>(entry.agents ?? []);
      const ips = new Set<string>(entry.ips ?? []);
      machines.set(name, {
        name,
        ips,
        agents,
        calls: entry.calls ?? 0,
        seen: entry.last_seen_ms ?? null,
      });
    }
  } else {
    for (const client of clients) {
      const name = client.host || client.ip || "localhost";
      let machine = machines.get(name);
      if (!machine) {
        machine = { name, ips: new Set(), agents: new Set(), calls: 0, seen: null };
        machines.set(name, machine);
      }
      if (client.ip) machine.ips.add(client.ip);
      const agentLabel = client.label || client.agent_id;
      if (agentLabel) machine.agents.add(agentLabel);
      machine.calls += client.calls ?? 0;
      if (client.last_seen_ms != null) machine.seen = Math.max(machine.seen ?? 0, client.last_seen_ms);
    }
  }
  setText("machines-count", count(machines.size, "machine"));
  const ordered = Array.from(machines.values()).sort((left, right) => (right.seen ?? 0) - (left.seen ?? 0));
  setRows("machines-grid", ordered.map(machine => {
    const card = element("article", "machine-tile");
    const title = element("div", "machine-name");
    const seen = relativeTime(now, machine.seen, "live now");
    const live = seen === "live now";
    const indicator = dot(live ? "good" : "", live ? "--sace-status-success" : "--sace-stripe3");
    indicator.classList.add("machine-dot");
    title.append(element("strong", "machine-host mono", machine.name));
    const summary = [...machine.ips, count(machine.agents.size, "agent")].join(" · ");
    const agents = element("div", "machine-subtitle", summary);
    agents.title = [...machine.agents].join(", ");
    title.append(agents);
    const stats = element("div", "machine-stats mono", count(machine.calls, "call"));
    stats.append(element("div", "machine-recency", seen));
    card.append(indicator, title, stats);
    return card;
  }), "No recent clients.");
}

function syncLabel(sync: GitSyncStatus | null | undefined, now: number): string {
  if (!sync) return "Local only";
  if (sync.state === "conflict") return count(sync.conflicts, "conflict");
  if (sync.auto_sync_outcome === "error") return "Last sync failed";
  switch (sync.state) {
    case "up_to_date":
      return "In sync" + (sync.last_synced_at_ms == null ? ""
        : " · " + relativeTime(now, sync.last_synced_at_ms));
    case "ahead": return number.format(sync.ahead ?? 0) + " ahead of Git";
    case "behind": return number.format(sync.behind ?? 0) + " behind Git";
    case "diverged": return number.format(sync.ahead ?? 0) + " ahead · " + number.format(sync.behind ?? 0) + " behind";
    case "unavailable": return "Sync unavailable";
    default: return sync.auto_sync_interval_seconds == null ? "Local only" : "Awaiting first sync";
  }
}

function adapterPanel(repo: RepoStatus, index: number, now: number): HTMLElement {
  const adapters = repo.adapters ?? [];
  const panel = element("div", "adapter-panel");
  panel.id = "server-adapters-" + index;
  const sync = repo.git_sync;
  if (sync?.state === "conflict") {
    const detail = syncLabel(sync, now) + " on " + (sync.tracking_ref || "origin-main")
      + " · " + number.format(sync.ahead ?? 0) + " ahead · "
      + number.format(sync.behind ?? 0) + " behind";
    panel.append(element("p", "repo-conflict", detail));
  }
  if (!adapters.length) panel.append(element("span", "muted", "No language adapters loaded."));
  for (const adapter of adapters) {
    const chip = element("span", "adapter-chip");
    const tone = adapter.health === "healthy" ? "good" : adapter.health === "respawning" ? "warn" : "bad";
    chip.title = adapter.language + " · " + adapter.health;
    const label = adapter.health === "healthy" ? adapter.language ?? "" : adapter.language + " · " + adapter.health;
    const indicator = dot(tone, statusColor(tone));
    indicator.classList.add("adapter-dot");
    chip.append(indicator, document.createTextNode(label));
    panel.append(chip);
  }
  return panel;
}

function renderRepos(repos: readonly RepoStatus[], now: number): void {
  byId("repos-list")?.classList.add("repo-list");
  const focused = document.activeElement;
  const restoreFocus = focused instanceof HTMLElement ? focused.dataset.serverRepo : undefined;
  const rows = repos.map((repo, index) => {
    const id = repo.repo_id;
    const card = element("div", "repo-item");
    const row = document.createElement("button");
    row.className = "repo-row repo-trigger";
    Object.assign(row.style, { display: "flex", flexWrap: "wrap", alignItems: "center",
      gap: "0.5rem", width: "100%", border: "0", color: "inherit", textAlign: "start" });
    row.type = "button";
    row.dataset.serverRepo = id;
    const health = repo.db_health === "healthy" ? "good" : repo.db_health === "unavailable" ? "bad" : "warn";
    const title = element("span", "repo-name");
    const healthDot = dot(health, statusColor(health));
    healthDot.classList.add("machine-dot");
    healthDot.style.display = "inline-block";
    healthDot.style.marginInlineEnd = "0.4rem";
    healthDot.title = repo.db_health ?? "Unknown health";
    title.append(healthDot, element("strong", "mono", id));

    const summary = count(repo.symbol_count, "symbol") + " · " + count(repo.branches?.length, "branch", "branches");
    const wal = repo.wal_bytes ?? 0;
    const storage = mibValue(repo.db_bytes == null ? null : repo.db_bytes / 1048576)
      + (wal >= 1048576 ? " + " + mibValue(wal / 1048576) + " WAL" : "");
    const conflict = repo.git_sync?.state === "conflict";
    const sync = element("span", "repo-sync", syncLabel(repo.git_sync, now));
    if (conflict) {
      sync.style.color = "var(--sace-status-danger)";
      sync.title = "Show conflict details and language adapters";
    }

    const adapters = repo.adapters ?? [];
    const healthy = adapters.filter(adapter => adapter.health === "healthy").length;
    const pill = element("span", "pill adapter-health mono", healthy + "/" + adapters.length);
    pill.dataset.tone = healthy === adapters.length ? "good" : "warn";
    pill.setAttribute("aria-label", healthy + " of " + adapters.length + " adapters healthy");

    const panel = adapterPanel(repo, index, now);

    function setExpanded(expanded: boolean): void {
      row.setAttribute("aria-expanded", String(expanded));
      row.dataset.expanded = String(expanded);
      panel.hidden = !expanded;
    }

    row.setAttribute("aria-controls", panel.id);
    setExpanded(expandedRepos.has(id));
    row.addEventListener("click", () => {
      if (expandedRepos.has(id)) expandedRepos.delete(id);
      else expandedRepos.add(id);
      setExpanded(expandedRepos.has(id));
    });
    row.append(title, element("span", "repo-counts muted", summary), element("span", "repo-storage mono", storage), sync, pill);
    card.append(row, panel);
    return { card, row };
  });
  const currentIds = new Set(repos.map(repo => repo.repo_id));
  for (const id of expandedRepos) {
    if (!currentIds.has(id)) expandedRepos.delete(id);
  }
  setRows("repos-list", rows.map(entry => entry.card), "No hosted repositories.");
  if (restoreFocus != null) {
    rows.find(entry => entry.row.dataset.serverRepo === restoreFocus)?.row.focus({ preventScroll: true });
  }
}

function isTelemetryWindow(value: string | null | undefined): value is TelemetryWindow {
  return value === "15m" || value === "1h" || value === "24h" || value === "7d" || value === "all";
}

function activeWindow(telemetry: TelemetrySummary): TelemetryWindow {
  if (isTelemetryWindow(telemetry.window)) return telemetry.window;
  const selected = getTelemetryWindow();
  return isTelemetryWindow(selected) ? selected : "all";
}

function trackingSpan(telemetry: TelemetrySummary, selected: TelemetryWindow, now: number): string {
  if (selected === "all") {
    return finite(telemetry.since_ms)
      ? "Tracking since " + dateTime.format(telemetry.since_ms) + " (all-time across restarts)"
      : "Tracking all-time across restarts";
  }
  const until = finite(telemetry.until_ms) ? telemetry.until_ms : now;
  const since = finite(telemetry.since_ms) ? telemetry.since_ms : until - WINDOW_MS[selected];
  const format = until - since >= DAY_MS ? dateTime : clock;
  return WINDOW_LABELS[selected] + " · " + format.format(since) + "–" + format.format(until);
}

function stat(label: string, value: string, hint?: string): HTMLElement {
  const node = element("div", "tools-stat");
  if (hint) node.title = hint;
  node.append(element("span", "tools-stat-label", label), element("strong", "tools-stat-value mono", value));
  return node;
}

function renderSummary(telemetry: TelemetrySummary): void {
  const calls = telemetry.calls ?? 0;
  const tokens = telemetry.estimated_tokens ?? 0;
  const sessions = telemetry.session_count;
  const avgCalls = finite(telemetry.avg_calls_per_session) ? telemetry.avg_calls_per_session
    : sessions != null && sessions > 0 ? calls / sessions : null;
  const avgTokens = finite(telemetry.avg_tokens_per_session) ? telemetry.avg_tokens_per_session
    : sessions != null && sessions > 0 ? tokens / sessions : null;
  const whole = (value: number | null | undefined): string => finite(value) ? number.format(value) : "—";
  const identities = telemetry.identity_count;
  const agentHint = finite(identities)
    ? "Unique SGP agent sessions seen in this window across " + count(identities, "token identity", "token identities")
    : "Unique SGP agent sessions seen in this window";
  byId("tools-summary")?.replaceChildren(
    stat("Sessions", whole(sessions), "Distinct agent runs (segmented by 15m idle gaps)"),
    stat("Unique agents", whole(telemetry.agent_count), agentHint),
    stat("Avg calls / session", finite(avgCalls) ? avgCalls.toFixed(1) : "—"),
    stat("Avg tokens / session", compactNumber(avgTokens))
  );
  const ratio = byId("tools-ratio");
  if (ratio) {
    const perCommit = telemetry.calls_per_commit;
    ratio.hidden = !finite(perCommit);
    ratio.textContent = finite(perCommit) ? decimal.format(perCommit) + " calls / commit" : "";
  }
}

function renderActivity(buckets: TelemetryBucket[] | undefined): void {
  const node = byId("tools-activity");
  if (!node) return;
  const list = Array.isArray(buckets) ? buckets : [];
  const start = (bucket: TelemetryBucket | undefined): number | undefined =>
    bucket?.ts_ms ?? bucket?.start_ms ?? bucket?.bucket_ms;
  if (!list.length) {
    setText("tools-activity-peak", "");
    node.setAttribute("aria-label", "No tool calls in this window");
    node.replaceChildren(element("span", "muted", "No activity in this window."));
    return;
  }
  const peak = Math.max(1, ...list.map(bucket => bucket.calls ?? 0));
  const first = start(list[0]);
  const last = start(list.at(-1));
  const format = finite(first) && finite(last) && last - first >= DAY_MS ? dateTime : clock;
  setText("tools-activity-peak", "peak " + count(peak, "call"));
  node.setAttribute("aria-label", "Tool calls over time, " + list.length + " buckets, peak " + count(peak, "call"));
  node.replaceChildren(...list.map(bucket => {
    const calls = bucket.calls ?? 0;
    const bar = element("span", calls > 0 ? "activity-bar" : "activity-bar empty");
    bar.style.setProperty("--bar-height", Math.max(calls > 0 ? 8 : 3, Math.round(calls * 100 / peak)) + "%");
    const at = start(bucket);
    const tokens = bucket.estimated_tokens ?? bucket.tokens ?? 0;
    bar.title = (finite(at) ? format.format(at) + " · " : "")
      + count(calls, "call") + " · ~" + compactNumber(tokens) + " est. tokens";
    return bar;
  }));
}

function renderAgents(agents: AgentTelemetry[] | undefined, now: number): void {
  const sorted = [...(Array.isArray(agents) ? agents : [])]
    .sort((left, right) => (right.calls ?? 0) - (left.calls ?? 0));
  const head = element("div", "agent-row agent-head");
  for (const label of ["Identity", "Calls", "Sessions", "Avg / session", "Est. tokens", "p50", "Last seen"]) {
    head.append(element("span", "", label));
  }
  const rows = sorted.map(agent => {
    const row = element("div", "agent-row");
    const name = element("span", "agent-name");
    const indicator = dot("");
    indicator.classList.add("agent-dot");
    const paint = agentColor(agent.agent);
    if (paint) indicator.style.backgroundColor = paint;
    const label = element("span", "agent-label mono", agent.agent ?? "unknown");
    label.title = agent.agent ?? "";
    name.append(indicator, label);
    const sessions = agent.sessions ?? 0;
    const average = finite(agent.avg_calls_per_session) ? agent.avg_calls_per_session
      : sessions > 0 ? (agent.calls ?? 0) / sessions : null;
    row.append(
      name,
      element("span", "mono", number.format(agent.calls ?? 0)),
      element("span", "mono", number.format(sessions)),
      element("span", "mono", finite(average) ? average.toFixed(1) : "—"),
      element("span", "mono", compactNumber(agent.estimated_tokens ?? 0)),
      element("span", "mono", agent.p50_ms == null ? "—" : decimal.format(agent.p50_ms) + " ms"),
      element("span", "agent-seen", relativeTime(now, agent.last_seen_ms, "live now"))
    );
    return row;
  });
  setRows("agents-list", rows.length ? [head, ...rows] : [], "No identity activity in this window.");
}

function applyToolsView(): void {
  for (const [view, listId] of [["tool", "tools-list"], ["agent", "agents-list"]] as const) {
    const button = byId("tools-view-" + view);
    if (button) {
      button.setAttribute("aria-selected", String(view === toolsView));
      button.tabIndex = view === toolsView ? 0 : -1;
    }
    const list = byId(listId);
    if (list) list.hidden = view !== toolsView;
  }
}

function setToolsView(view: ToolsView): void {
  toolsView = view === "agent" ? "agent" : "tool";
  applyToolsView();
}

function renderTools(telemetry: TelemetrySummary, now: number): void {
  byId("tools-list")?.classList.add("tool-list");
  setText("tools-meta", count(telemetry.calls ?? 0, "call")
    + " · " + number.format(telemetry.estimated_tokens ?? 0) + " est. tokens");
  setText("tools-span", trackingSpan(telemetry, activeWindow(telemetry), now));
  renderSummary(telemetry);
  renderActivity(telemetry.buckets);
  renderAgents(telemetry.agents, now);
  applyToolsView();
  const tools = [...(telemetry.tools ?? [])].sort((left, right) => (right.calls ?? 0) - (left.calls ?? 0));
  const mostCalls = Math.max(1, ...tools.map(tool => tool.calls ?? 0));
  setRows("tools-list", tools.map((tool, index) => {
    const row = element("div", "tool-row");
    const track = element("span", "tool-bar");
    track.setAttribute("aria-hidden", "true");
    const fill = element("span", "tool-bar-fill");
    fill.style.width = (tool.calls ?? 0) * 100 / mostCalls + "%";
    fill.style.backgroundColor = "var(" + colorAt(index) + ")";
    track.append(fill);
    row.append(
      element("span", "tool-name mono", tool.tool),
      track,
      element("span", "tool-calls mono", count(tool.calls, "call")),
      element("span", "tool-latency mono", tool.p50_ms == null ? "—" : decimal.format(tool.p50_ms) + " ms"),
      element("span", "tool-tokens mono", number.format(tool.estimated_tokens ?? 0) + " tokens")
    );
    return row;
  }), "No SGP tool calls in this window.");
}

export function renderServer(status: StatusPayload | undefined, cpu: number | null): void {
  const history = metricHistory;
  const snapshot = status ?? getLatestStatus();
  if (!snapshot) return;
  const now = snapshot.sampled_at_ms ?? Date.now();
  renderRuntime(snapshot, history, cpu ?? history.cpu.at(-1));
  renderBudget(snapshot.memory_budget ?? {});
  renderMachines(snapshot.recent_clients ?? [], snapshot.connected_machines, now);
  renderRepos(snapshot.repos ?? [], now);
  renderTools(snapshot.telemetry ?? {}, now);
  renderServerAdapters(currentRepo());
  renderCoordination(snapshot);
}

export function initServer(): void {
  // Telemetry groups by token identity, not by individual agent run.
  setText("tools-view-agent", "By identity");
  byId("tools-view-agent")?.setAttribute("title", "Calls grouped by token identity / machine");
  byId("repo-add")?.addEventListener("click", () => hooks.openAddDialog?.());
  for (const view of ["tool", "agent"] as const) {
    const button = byId("tools-view-" + view);
    button?.addEventListener("click", () => setToolsView(view));
    button?.addEventListener("keydown", event => {
      if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
      event.preventDefault();
      const next = view === "tool" ? "agent" : "tool";
      setToolsView(next);
      byId("tools-view-" + next)?.focus();
    });
  }
  applyToolsView();
}

function renderServerAdapters(repo: RepoStatus | undefined): void {
  const rows = (repo?.adapters ?? []).map(adapter => {
    const health = adapter.health || "Unknown";
    const row = element("div", "server-adapter-row");
    const pill = element("span", "count-pill adapter-health", health);
    pill.dataset.tone = health === "healthy" ? "good" : health === "Unknown" ? "" : "warn";
    row.append(element("span", "mono", adapter.language || "Unknown adapter"), pill);
    return row;
  });
  setRows("server-adapters-list", rows, "No adapters reported.");
}

function renderCoordination(snapshot: StatusPayload): void {
  const window = activeWindow(snapshot.telemetry ?? {});
  setText("coordination-window", window === "all" ? "All time" : WINDOW_LABELS[window]);
  const score = snapshot.coordination;
  const hasSessions = (score?.unique_sessions ?? 0) > 0;
  const percent = new Intl.NumberFormat(undefined, { style: "percent", maximumFractionDigits: 1 });
  const metrics = [
    ["unique-sessions", score?.unique_sessions, number],
    ["ttfc-p50-ms", score?.ttfc_p50_ms, decimal, " ms"],
    ["clean-rebase-rate", score?.clean_rebase_rate, percent],
    ["sibling-reuse-rate", score?.sibling_reuse_rate, percent],
    ["written-symbols-p50", score?.written_symbols_p50, number],
    ["sgp-calls", score?.sgp_calls, number],
    ["sgp-first-try-valid-rate", score?.sgp_first_try_valid_rate, percent],
    ["auto-rebase-saves", score?.auto_rebase_saves, number],
    ["seam-smell-rate", score?.seam_smell_rate, percent],
    ["in-flight-overlap-warnings", score?.in_flight_overlap_warnings, number],
  ] as const;
  for (const [id, value, format, unit] of metrics) {
    setText("coordination-" + id, hasSessions && finite(value) ? format.format(value) + (unit ?? "") : "—");
  }
}
