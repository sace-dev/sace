(() => {
"use strict";
// ---- types.ts
// Shared payload and UI types for the embedded SACE status dashboard.
// Field names mirror the JSON served by `/v1/status`, `/v1/repos/{repo}/...` and the SSE event stream.

// ---- core.ts
function byId(id) {
    return document.getElementById(id);
}
const sessionKey = "sace.status.bearer";
const themeKey = "sace.status.theme";
const repoKey = "sace.status.repo";
const tabKey = "sace.status.tab";
const windowKey = "sace.status.window";
const TELEMETRY_WINDOWS = ["15m", "1h", "24h", "7d", "all"];
const numFmt = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });
const intFmt = new Intl.NumberFormat(undefined, { maximumFractionDigits: 0 });
const formatted = (v) => v == null ? "—" : numFmt.format(v);
const shortId = (v) => v ? v.slice(0, 7) : "—";
const AGENT_COLORS = {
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
];
function el(tag, text, className) {
    const node = document.createElement(tag);
    if (text != null && text !== "")
        node.textContent = text;
    if (className)
        node.className = className;
    return node;
}
function bytes(v) {
    if (v == null)
        return "—";
    const units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let i = 0;
    let scaled = v;
    while (scaled >= 1024 && i < units.length - 1) {
        scaled /= 1024;
        i++;
    }
    return formatted(scaled) + " " + units[i];
}
function compact(v) {
    if (v == null)
        return "—";
    if (v >= 1_000_000)
        return formatted(v / 1_000_000) + "M";
    if (v >= 1_000)
        return formatted(v / 1_000) + "k";
    return intFmt.format(v);
}
function fmtMs(v) {
    if (v == null)
        return "—";
    return v < 1000 ? intFmt.format(v) + " ms" : formatted(v / 1000) + " s";
}
function plural(n, word) { return intFmt.format(n) + " " + word + (n === 1 ? "" : "s"); }
function isSyncAgent(agent) { return /sync/i.test(agent || ""); }
function agentColor(agent) {
    const key = (agent || "").toLowerCase();
    if (isSyncAgent(key))
        return "var(--lane-1)";
    for (const [prefix, color] of Object.entries(AGENT_COLORS)) {
        if (key.includes(prefix))
            return color;
    }
    let h = 0;
    for (let i = 0; i < key.length; i++)
        h = ((h << 5) - h + key.charCodeAt(i)) | 0;
    return FALLBACK_COLORS[Math.abs(h) % FALLBACK_COLORS.length] ?? FALLBACK_COLORS[0];
}
function serverNow() { return lastSample.ms + (performance.now() - lastSample.perf); }
function relTime(tsMs) {
    if (!tsMs)
        return "—";
    const diff = Math.max(0, Math.floor((serverNow() - tsMs) / 1000));
    if (diff < 60)
        return diff + "s ago";
    if (diff < 3600)
        return Math.floor(diff / 60) + "m ago";
    if (diff < 86400)
        return Math.floor(diff / 3600) + "h ago";
    return Math.floor(diff / 86400) + "d ago";
}
function preference(storage, key) {
    try {
        return window[storage].getItem(key);
    }
    catch {
        return null;
    }
}
function save(storage, key, value) {
    try {
        if (value)
            window[storage].setItem(key, value);
        else
            window[storage].removeItem(key);
    }
    catch { }
}
function replaceUrl(url) {
    try {
        window.history.replaceState(window.history.state, "", url.href);
    }
    catch { }
}
let token = preference("sessionStorage", sessionKey) || "";
// A `token` URL fragment (from `sace ui`) seeds the session token once and is then scrubbed from the URL.
function adoptFragmentToken() {
    const fragmentToken = new URLSearchParams(window.location.hash.slice(1)).get("token");
    if (fragmentToken === null)
        return;
    const url = new URL(window.location.href);
    url.hash = "";
    replaceUrl(url);
    if (fragmentToken.trim()) {
        token = fragmentToken.trim();
        save("sessionStorage", sessionKey, token);
    }
}
function normalizeTab(tab) {
    if (tab === "graph" || tab === "merge")
        return tab;
    if (tab === "server" || tab === "infra")
        return "server";
    if (tab === "policy" || tab === "auth")
        return "policy";
    if (tab === "activity" || tab === "observatory")
        return "activity";
    return null;
}
function normalizeWindow(value) {
    return TELEMETRY_WINDOWS.find(option => option === value) ?? null;
}
const params = new URLSearchParams(window.location.search);
const savedRepo = preference("localStorage", repoKey);
let selectedRepo = params.get("repo") || savedRepo || "";
let activeTab = normalizeTab(params.get("tab"))
    || normalizeTab(preference("localStorage", tabKey)) || "graph";
let telemetryWindow = normalizeWindow(params.get("window"))
    || normalizeWindow(preference("localStorage", windowKey)) || "all";
let restoreRepo = true;
let latestStatus;
let previousStatus;
let lastSample = { ms: Date.now(), perf: performance.now() };
let cpu = null;
let velocity = null;
let pollTimer;
let pollController;
let activity;
const liveEventsByRepo = new Map();
const metricHistory = { cpu: [], ram: [], tx: [], velocity: [], latency: [], tokens: [] };
function branchColor(name, idx) {
    if (name === "main")
        return "var(--lane-0)";
    if (idx !== undefined && Number.isInteger(idx))
        return "var(--lane-" + ((idx % 5 + 5) % 5) + ")";
    let hash = 0;
    for (const character of name || "")
        hash = (Math.imul(hash, 31) + (character.codePointAt(0) ?? 0)) | 0;
    return "var(--lane-" + (Math.abs(hash) % 5) + ")";
}
function authHeaders() {
    return token ? { Authorization: "Bearer " + token } : {};
}
function setText(id, value) {
    const node = byId(id);
    if (node)
        node.textContent = value;
}
function show(id, visible) {
    const node = byId(id);
    if (node)
        node.hidden = !visible;
}
function listen(id, type, handler) {
    byId(id)?.addEventListener(type, handler);
}
function currentRepo() {
    return latestStatus?.repos.find(repo => repo.repo_id === selectedRepo);
}
function persistSelection() {
    const url = new URL(window.location.href);
    url.searchParams.set("tab", activeTab);
    if (selectedRepo)
        url.searchParams.set("repo", selectedRepo);
    else
        url.searchParams.delete("repo");
    if (url.href !== window.location.href)
        replaceUrl(url);
    save("localStorage", tabKey, activeTab);
    if (selectedRepo)
        save("localStorage", repoKey, selectedRepo);
}
function updateTabs() {
    setText("topbar-view-title", TAB_TITLES[activeTab]);
    show("hdr-split-merge-btn", activeTab === "graph");
    show("hdr-expand-graph-btn", activeTab === "merge");
    show("hdr-sync-git-btn", activeTab === "activity" || activeTab === "graph");
    for (const tab of Object.keys(TAB_TITLES)) {
        const button = byId("tab-" + tab);
        if (button) {
            button.setAttribute("aria-selected", String(tab === activeTab));
            button.tabIndex = tab === activeTab ? 0 : -1;
        }
        show("panel-" + tab, tab === activeTab);
    }
}
function updateWindowButtons() {
    for (const option of TELEMETRY_WINDOWS) {
        byId("tools-window-" + option)?.setAttribute("aria-pressed", String(option === telemetryWindow));
    }
}
function setTelemetryWindow(value) {
    const normalized = normalizeWindow(value);
    if (!normalized || normalized === telemetryWindow)
        return;
    telemetryWindow = normalized;
    save("localStorage", windowKey, telemetryWindow);
    metricHistory.latency.length = 0;
    metricHistory.tokens.length = 0;
    updateWindowButtons();
    render();
    void poll();
}
function setTab(tab) {
    const normalized = normalizeTab(tab);
    if (!normalized)
        return;
    activeTab = normalized;
    persistSelection();
    updateTabs();
    render();
}
function setRepo(repoId) {
    if (!repoId || repoId === selectedRepo)
        return;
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
function updatePicker() {
    const picker = byId("repo-select");
    if (!picker || !latestStatus)
        return;
    const ids = latestStatus.repos.map(repo => repo.repo_id);
    const options = Array.from(picker.options, option => option.value);
    if (JSON.stringify(options) !== JSON.stringify(ids)) {
        picker.replaceChildren(...ids.map(id => new Option(id, id)));
    }
    picker.disabled = ids.length === 0;
    picker.value = selectedRepo;
}
function selectAvailableRepo(status) {
    const repos = status.repos;
    const first = repos[0];
    if (!first)
        return;
    const exists = (id) => repos.some(repo => repo.repo_id === id);
    if (!exists(selectedRepo)) {
        selectedRepo = restoreRepo && exists(savedRepo) ? savedRepo : first.repo_id;
    }
    restoreRepo = false;
    persistSelection();
}
function applyTheme(theme) {
    document.documentElement.dataset.theme = theme;
    for (const id of ["theme-button", "gate-theme-btn"]) {
        const button = byId(id);
        if (!button)
            continue;
        const dark = theme === "dark";
        button.textContent = dark ? "☀" : "☾";
        button.setAttribute("aria-label", dark ? "Switch to light theme" : "Switch to dark theme");
    }
}
function toggleTheme() {
    const theme = document.documentElement.dataset.theme === "dark" ? "light" : "dark";
    save("localStorage", themeKey, theme);
    applyTheme(theme);
}
function setAuthLocked(locked) {
    document.body.classList.toggle("auth-locked", locked);
    show("auth-gate", locked);
    show("details", !locked && !!latestStatus);
    setText("token-button", token && !locked && latestStatus ? "Sign out" : "Login");
}
function setToken(value) {
    token = value.trim();
    signedOut = !token;
    save("sessionStorage", sessionKey, token);
    stopActivity();
    latestStatus = undefined;
    previousStatus = undefined;
    liveEventsByRepo.clear();
    for (const series of Object.values(metricHistory))
        series.length = 0;
    hooks.closeInspector?.();
    show("clear-token", !!token);
    show("auth", false);
    setText("gate-message", signedOut ? "Signed out." : "");
    setText("auth-message", "");
    setAuthLocked(signedOut);
    render();
    void poll();
}
function submitToken(event, inputId) {
    event.preventDefault();
    const form = event.currentTarget instanceof HTMLFormElement ? event.currentTarget : null;
    const input = byId(inputId) || form?.querySelector("input[name=token]");
    const value = input?.value.trim();
    if (!input || !value)
        return;
    input.value = "";
    setToken(value);
}
function renderContext(repo) {
    const branches = repo?.branches || [];
    const head = branches.find(branch => branch.is_default) || branches.find(branch => branch.name === "main") || branches[0];
    const headLabel = head ? head.name + " @ " + shortId(head.commit_id || head.sha || head.oid || head.target) : "—";
    setText("ctx-repo", repo?.repo_id || "No repository");
    setText("ctx-head", headLabel);
    const exportBtn = byId("hdr-export-pr-btn");
    if (exportBtn)
        exportBtn.disabled = !repo;
    const facts = [];
    if (repo?.symbol_count != null)
        facts.push(compact(repo.symbol_count) + " symbols");
    if (repo?.container_count != null)
        facts.push(compact(repo.container_count) + " files");
    if (repo) {
        facts.push(plural(branches.length, "branch").replace("branchs", "branches"));
        facts.push(plural(repo.merges_count || 0, "merge"));
    }
    setText("ctx-facts", facts.join(" · "));
}
function updateSyncChip() {
    const chip = byId("sync-chip");
    if (!chip)
        return;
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
    }
    else {
        delete chip.dataset.resolvable;
        chip.removeAttribute("role");
        chip.removeAttribute("tabindex");
    }
    chip.dataset.state = gs.state === "conflict" || gs.auto_sync_outcome === "error"
        ? "bad" : resolvable || (gs.behind ?? 0) > 0 ? "warn" : "good";
    const last = gs.last_synced_at_ms || gs.auto_sync_last_attempt_ms;
    const parts = [];
    setText("sync-when", last ? "synced " + relTime(last) : "Awaiting sync");
    setText("sync-ref", gs.tracking_ref || "origin-main");
    const ring = byId("sync-ring-progress");
    if (ring) {
        const interval = gs.auto_sync_interval_seconds;
        const progress = interval && last
            ? Math.min(1, Math.max(0, (serverNow() - last) / (interval * 1000))) : 0;
        ring.style.strokeDashoffset = String(43.98 * (1 - progress));
    }
    if (gs.ahead != null)
        parts.push(intFmt.format(gs.ahead) + " ahead");
    if (gs.behind != null)
        parts.push(intFmt.format(gs.behind) + " behind");
    if ((gs.conflicts ?? 0) > 0)
        parts.push(plural(gs.conflicts ?? 0, "conflict"));
    else if (resolvable)
        parts.push(gs.state === "conflict" ? "Conflict" : "Diverged");
    if (gs.auto_sync_outcome === "error")
        parts.push("Last sync failed");
    setText("sync-state", parts.join(" · "));
    chip.title = [gs.tracking_ref, ...parts, byId("sync-when")?.textContent].filter(Boolean).join(" · ");
}
function sparkline(id, series) {
    const node = byId(id);
    if (!node)
        return;
    const scale = Math.max(1, ...series);
    node.replaceChildren(...series.map(value => {
        const bar = el("span", "", "kpi-bar");
        bar.style.setProperty("--bar-height", Math.max(8, Math.round(100 * value / scale)) + "%");
        return bar;
    }));
}
function renderKpis(status, repo) {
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
function pushSeries(series, value) {
    if (typeof value !== "number" || !Number.isFinite(value))
        return;
    series.push(value);
    if (series.length > 12)
        series.shift();
}
function rate(value, before, elapsed, multiplier) {
    return elapsed > 0 && value != null && before != null && value >= before
        ? (value - before) * multiplier / elapsed : null;
}
function sample(status) {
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
function render() {
    const repo = currentRepo();
    hooks.renderWorkbench?.(latestStatus, repo, activeTab);
    if (!latestStatus)
        return;
    renderContext(repo);
    updateSyncChip();
    renderKpis(latestStatus, repo);
    hooks.renderGraph?.(repo);
    hooks.renderFeed?.(repo);
    hooks.renderServer?.(latestStatus, cpu);
}
function onLiveEvent(repoId, type, event) {
    if (type !== "commit" || !event.commit_id)
        return;
    const commits = liveEventsByRepo.get(repoId) || [];
    const repo = currentRepo();
    const previousCommit = commits[0];
    const statusHead = repo?.last_commit;
    const parent = previousCommit && (previousCommit.timestamp_ms ?? 0) > (statusHead?.timestamp_ms ?? 0)
        ? previousCommit : statusHead;
    if (commits.some(commit => commit.commit_id === event.commit_id)
        || repo?.recent_commits?.some(commit => commit.commit_id === event.commit_id))
        return;
    const count = (event.changed_symbols || []).length;
    const commit = {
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
async function readEvents(body, stream) {
    let buffer = "";
    let type = "";
    let id = "";
    let data = [];
    const reader = body.pipeThrough(new TextDecoderStream()).getReader();
    const aborted = () => stream.controller?.signal.aborted ?? true;
    try {
        while (!aborted()) {
            const { done, value } = await reader.read();
            if (done || aborted())
                return;
            buffer += value;
            const lines = buffer.split(/\r?\n/);
            buffer = lines.pop() ?? "";
            for (const line of lines) {
                if (line === "") {
                    if (type === "overflow") {
                        stream.cursor = "";
                        liveEventsByRepo.delete(stream.repoId);
                    }
                    else if (data.length) {
                        if (id)
                            stream.cursor = id;
                        onLiveEvent(stream.repoId, type, JSON.parse(data.join("\n")));
                    }
                    type = "";
                    id = "";
                    data = [];
                }
                else if (line.startsWith("event:"))
                    type = line.slice(6).trimStart();
                else if (line.startsWith("id:"))
                    id = line.slice(3).trimStart();
                else if (line.startsWith("data:"))
                    data.push(line.slice(5).replace(/^ /, ""));
            }
        }
    }
    finally {
        await reader.cancel().catch(() => { });
    }
}
function streamLabel(label, tone) {
    setText("activity-label", label);
    const dot = byId("activity-dot");
    if (dot)
        dot.dataset.tone = tone;
}
async function streamActivity(stream) {
    stream.controller = new AbortController();
    const { signal } = stream.controller;
    const headers = { ...authHeaders(), Accept: "text/event-stream" };
    if (stream.cursor)
        headers["Last-Event-ID"] = stream.cursor;
    try {
        const response = await fetch("/v1/repos/" + encodeURIComponent(stream.repoId) + "/events", {
            headers, signal, cache: "no-store", redirect: "error"
        });
        if (signal.aborted)
            return;
        if (!response.ok || !response.body)
            return;
        streamLabel("Live", "good");
        await readEvents(response.body, stream);
    }
    catch {
        // The next status poll reconnects the stream.
    }
    finally {
        if (activity === stream) {
            stream.controller = null;
            streamLabel("Reconnecting", "warn");
        }
    }
}
function stopActivity() {
    activity?.controller?.abort();
    activity = undefined;
}
function connectActivity() {
    const repoId = currentRepo()?.repo_id;
    if (activity?.repoId !== repoId)
        stopActivity();
    if (!token || !repoId) {
        streamLabel(repoId ? "Stream paused" : "No repos", "");
        show("activity-auth-btn", !!repoId && !token);
        return;
    }
    show("activity-auth-btn", false);
    activity ||= { repoId, cursor: "", controller: null };
    if (activity.controller)
        return;
    streamLabel("Connecting", "");
    void streamActivity(activity);
}
async function poll() {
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
        if (pollController !== controller || controller.signal.aborted)
            return;
        if (response.status === 401) {
            stopActivity();
            latestStatus = undefined;
            hooks.closeInspector?.();
            if (token) {
                setText("gate-message", "Access key rejected. Check your token and try again.");
                setText("auth-message", "Access key rejected.");
            }
            else {
                setText("gate-message", "Enter an access key to continue.");
            }
            setAuthLocked(true);
            render();
            return;
        }
        if (!response.ok)
            return;
        const status = await response.json();
        if (pollController !== controller || controller.signal.aborted)
            return;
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
        if (dot)
            dot.dataset.tone = healthy ? "good" : "warn";
        connectActivity();
        render();
    }
    catch {
        // Keep the last successful sample during transient failures.
    }
    finally {
        clearTimeout(timeout);
        if (pollController === controller) {
            pollController = undefined;
            pollTimer = setTimeout(poll, 2000);
        }
    }
}
/** Late-bound renderers owned by modules that load after core (wired by main). */
const hooks = {};
function getTelemetryWindow() {
    return telemetryWindow;
}
function getLatestStatus() {
    return latestStatus;
}
function closeTopDialog(event) {
    if (event.key !== "Escape" || event.defaultPrevented)
        return;
    const dialog = [...document.querySelectorAll("dialog[open]")].at(-1);
    if (dialog) {
        event.preventDefault();
        if (typeof dialog.requestClose === "function")
            dialog.requestClose();
        else
            dialog.close();
    }
    else {
        const close = byId("drawer-close");
        if (close && byId("inspector-drawer")?.hidden === false)
            close.click();
    }
}
/** Wires the shell chrome (theme, auth, tabs, telemetry window) and starts polling. */
function startCore() {
    adoptFragmentToken();
    const savedTheme = preference("localStorage", themeKey);
    const systemTheme = window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
    applyTheme(savedTheme === "dark" || savedTheme === "light" ? savedTheme : systemTheme);
    for (const id of ["theme-button", "gate-theme-btn"])
        listen(id, "click", toggleTheme);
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
        if (!auth.hidden)
            byId("token")?.focus();
    });
    listen("activity-auth-btn", "click", () => {
        show("auth", true);
        byId("token")?.focus();
    });
    const tabs = Object.keys(TAB_TITLES);
    tabs.forEach((tab, index) => {
        listen("tab-" + tab, "click", () => setTab(tab));
        listen("tab-" + tab, "keydown", event => {
            const offset = { ArrowLeft: -1, ArrowUp: -1, ArrowRight: 1, ArrowDown: 1 }[event.key];
            const next = event.key === "Home" ? tabs.at(0) : event.key === "End" ? tabs.at(-1)
                : offset === undefined ? undefined : tabs[(index + offset + tabs.length) % tabs.length];
            if (!next)
                return;
            event.preventDefault();
            setTab(next);
            byId("tab-" + next)?.focus();
        });
    });
    listen("sync-chip", "keydown", event => {
        const chip = event.currentTarget instanceof HTMLElement ? event.currentTarget : null;
        if (chip?.dataset.resolvable !== "true")
            return;
        if (event.key !== "Enter" && event.key !== " ")
            return;
        event.preventDefault();
        chip.click();
    });
    listen("repo-select", "change", event => {
        if (event.currentTarget instanceof HTMLSelectElement)
            setRepo(event.currentTarget.value);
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
const TAB_TITLES = {
    graph: "Graph", merge: "Merge & Diff", activity: "Activity", policy: "Policy & Auth", server: "Server"
};
let signedOut = false;
function apiFetch(path, signal) {
    return fetch(path, { headers: authHeaders(), signal, cache: "no-store", redirect: "error" });
}

// ---- inspector.ts
const TAXONOMY = [
    ["api", "PUBLIC API (EXTERNAL)", "Public API", "API"],
    ["contract", "INTERNAL CONTRACTS", "Internal Contract", "Contract"],
    ["moves", "MOVES & REFACTORS", "Moved", "Move"],
    ["adapted", "ADAPTED CALLERS", "Adapted caller", "Adapted"],
    ["logic", "LOGIC", "Logic", "Logic"],
    ["ui", "UI", "UI", "UI"],
    ["tests", "TESTS", "Test", "Test"],
    ["chores", "CHORES", "Chore", "import"],
];
const CAT_LABEL = new Map(TAXONOMY.map(([key, , label]) => [key, label]));
const CAT_SHORT = new Map(TAXONOMY.map(([key, , , short]) => [key, short]));
const FILTERS = [
    ["all", "All"], ["api", "API"], ["contract", "Contract"], ["moves", "Moves"],
    ["logic", "Logic"], ["ui", "UI"], ["tests", "Tests"], ["chores", "Chores"],
];
const MOVE_LABEL = {
    file_relocated: "relocated", symbol_renamed: "renamed", extracted_helper: "extracted",
    inlined_helper: "inlined", scope_moved: "scope", pure_move: "moved", reordered: "reordered",
    moved_edited: "moved+edited",
};
let repo;
let commits = [];
let selected = "";
let entries = [];
let refactors = {};
let rowCache = new Map();
let activeCard = null;
let filter = "all";
let diffMode = "unified";
let grouping = "file";
let truncated = false;
let gitCommit = null;
let inflight;
let returnFocus = null;
let loading = false;
// Fold bodies that `reveal` can open when the outline jumps to a card inside them.
const foldOpeners = new WeakMap();
function elem(tag, className, text) {
    const node = document.createElement(tag);
    node.className = className;
    if (text != null)
        node.textContent = String(text);
    return node;
}
function bind(id, handler) {
    const control = byId(id);
    if (control)
        control.onclick = handler;
}
function list(value) {
    return Array.isArray(value) ? value : [];
}
function pluralize(count, word) {
    return count + " " + word + (count === 1 ? "" : "s");
}
function messageParts(message, fallback = "No commit message") {
    const lines = (message || "").trim().split(/\r?\n/)
        .filter(line => !/^\s*co-authored-by:/i.test(line));
    const headline = lines.shift()?.trim() || fallback;
    return [headline, lines.join("\n").trim()];
}
function age(timestamp) {
    return relTime(timestamp);
}
function branchFor(commit) {
    const branches = repo?.branches || [];
    return commit.branch || commit.branch_name
        || branches.find(branch => branch.commit_id === commit.commit_id)?.name;
}
function pill(text, kind) {
    return elem("span", "pill " + kind, text);
}
function agentPill(commit) {
    const agent = commit.agent_id || commit.agent || "Unknown agent";
    const host = commit.host || commit.machine || commit.hostname;
    const badge = pill(host ? agent + " · " + host : agent, "pill-agent feed-agent");
    const swatch = elem("span", "agent-swatch");
    swatch.style.backgroundColor = agentColor(agent) || "var(--sace-accent-secondary)";
    Object.assign(swatch.style, { display: "inline-block", width: "0.55em", height: "0.55em",
        borderRadius: "50%", marginInlineEnd: "0.45em" });
    badge.prepend(swatch);
    return badge;
}
function feedRows() {
    return Array.from(byId("feed")?.querySelectorAll(".feed-row") ?? []);
}
function focusFeedRow(commitId) {
    feedRows().find(row => row.dataset.commitId === commitId)?.querySelector("button")
        ?.focus({ preventScroll: true });
}
function markFeed() {
    for (const row of feedRows()) {
        const active = row.dataset.commitId === selected;
        row.classList.toggle("selected", active);
        if (active)
            row.dataset.selected = "true";
        else
            delete row.dataset.selected;
    }
}
function isGitEntry(commit) {
    return commit.git === true || commit.kind === "git";
}
function feedBadges(commit) {
    const badges = [];
    if (isGitEntry(commit))
        badges.push(elem("span", "feed-badge feed-badge-git", "Git"));
    const parents = (commit.parents || []).length;
    if (parents > 1 || commit.is_merge) {
        badges.push(elem("span", "feed-badge feed-badge-merge", "Merge · " + Math.max(2, parents) + "p"));
    }
    return badges;
}
function feedMeta(commit) {
    if (isGitEntry(commit)) {
        return [commit.files_changed != null ? commit.files_changed + " files" : "Git", age(commit.timestamp_ms)]
            .join(" · ");
    }
    const changed = commit.changed_symbols ?? commit.symbol_count ?? 0;
    return changed + (changed === 1 ? " symbol · " : " symbols · ") + age(commit.timestamp_ms);
}
function feedRow(commit) {
    const row = elem("li", "feed-row");
    row.dataset.commitId = commit.commit_id;
    if (isGitEntry(commit))
        row.dataset.git = "true";
    const button = elem("button", "feed-open");
    button.type = "button";
    Object.assign(button.style, { display: "block", width: "100%", border: "0", padding: "0",
        background: "transparent", color: "inherit", font: "inherit", textAlign: "start", cursor: "pointer" });
    const top = elem("span", "feed-top");
    top.append(agentPill(commit), elem("span", "feed-sha mono", commit.commit_id.slice(0, 8)), ...feedBadges(commit), elem("span", "feed-meta", feedMeta(commit)));
    const message = elem("span", "feed-bottom");
    const branch = branchFor(commit);
    if (branch)
        message.append(pill(branch, "pill-branch feed-branch"));
    const [headline] = messageParts(commit.message);
    const title = elem("span", "feed-msg", headline);
    title.title = headline;
    message.append(title);
    button.append(top, message);
    button.onclick = () => openEntry(commit);
    row.append(button);
    return row;
}
/**
 * Renders the sidebar commit feed. `history` is the paged SACE + Git history for `target`; live SSE
 * commits are merged on top. `footer` (the "load older" control) is kept as the last list item.
 */
function renderFeed(target, history, footer) {
    const feed = byId("feed");
    if (!feed)
        return;
    if (selected && repo?.repo_id !== target?.repo_id)
        closeInspector();
    repo = target;
    const live = (repo && liveEventsByRepo.get(repo.repo_id)) || [];
    const merged = new Map();
    for (const commit of [...live, ...(history || repo?.recent_commits || repo?.commits || [])]) {
        merged.set(commit.commit_id, { ...merged.get(commit.commit_id), ...commit });
    }
    commits = Array.from(merged.values()).sort((a, b) => (b.timestamp_ms || 0) - (a.timestamp_ms || 0));
    const empty = byId("feed-empty");
    if (empty)
        empty.hidden = commits.length > 0;
    const count = byId("feed-count");
    if (count)
        count.textContent = String(commits.length);
    const fragment = document.createDocumentFragment();
    for (const commit of commits)
        fragment.append(feedRow(commit));
    if (footer)
        fragment.append(footer);
    const active = document.activeElement;
    const focusId = active && feed.contains(active)
        ? active.closest(".feed-row")?.dataset.commitId : undefined;
    feed.replaceChildren(fragment);
    if (focusId)
        focusFeedRow(focusId);
    markFeed();
    updateStepper();
}
/* ---------- Change taxonomy ---------- */
function idOf(item) {
    if (typeof item === "string")
        return item;
    return item?.symbol_id || item?.id || item?.name || "";
}
function nameOf(item, fallback = "Imports") {
    if (typeof item === "string")
        return item;
    if (!item)
        return fallback;
    if ("display_name" in item || "symbol_id" in item || "id" in item) {
        return item.name || item.display_name || item.symbol_id || item.id || fallback;
    }
    return item.name || fallback;
}
function moveInfo(entry) {
    return entry?.move_info || entry?.move || {};
}
function moveKindOf(entry) {
    return String(moveInfo(entry).kind || entry?.move_kind || entry?.refactor_kind || "");
}
function fromPath(entry) {
    const info = moveInfo(entry);
    return info.from_path || info.old_path || info.from_container || info.from || entry.old_path || "";
}
function toPath(entry) {
    const info = moveInfo(entry);
    return info.to_path || info.new_path || info.to_container || info.to || entry.path || "";
}
function isPublic(entry) {
    const visibility = String(entry.visibility || entry.new_visibility || "").toLowerCase();
    const signature = String(entry.new_signature || entry.old_signature || "");
    return entry.public_api === true || entry.is_public === true || /^(pub|public|export)$/.test(visibility)
        || /^\s*(export\s|pub\s|public\s)/.test(signature);
}
function classify(entry, adapted) {
    const value = String(entry.category || entry.change_category || "").toLowerCase();
    const path = entry.path || "";
    if (/public|external/.test(value))
        return "api";
    if (/internal/.test(value))
        return "contract";
    if (/contract|api/.test(value))
        return isPublic(entry) ? "api" : "contract";
    if (/test|verif|spec/.test(value))
        return "tests";
    if (/chore|import|boilerplate|config|deps|format/.test(value)
        || ["imports", "import", "use"].includes(entry.kind ?? "") || (!entry.kind && !entry.name))
        return "chores";
    if (/^ui$|view|style|component|markup|css|html/.test(value))
        return "ui";
    if (/move|refactor|rename/.test(value) || moveKindOf(entry))
        return "moves";
    if (adapted.has(entry.symbol_id ?? "") || adapted.has(entry.name ?? "") || /adapt|caller/.test(value))
        return "adapted";
    if (!value && entry.contract_changed)
        return isPublic(entry) ? "api" : "contract";
    if (value === "logic")
        return "logic";
    if (!value && (/(^|[/_.-])(tests?|spec|benches|verification)([/_.-]|$)/i.test(path)
        || /^test_/.test(entry.name || "")))
        return "tests";
    if (/\.(css|scss|html|tsx|jsx|vue|svelte)$|(^|\/)(ui|ui_v3|components|views|styles)\/|_(css|html|js)\.rs$/i
        .test(path))
        return "ui";
    return "logic";
}
function category(entry) {
    return entry.ui_cat || "logic";
}
function filterKey(cat) {
    return cat === "adapted" ? "contract" : cat;
}
function statusFor(entry) {
    if (entry.status === "created" || entry.status === "added")
        return "added";
    if (entry.status === "deleted" || entry.status === "removed")
        return "deleted";
    return "modified";
}
function fileEntries(files) {
    return list(files).flatMap((file) => {
        const path = file.path || file.new_path || file.old_path || "";
        const symbols = list(file.symbols);
        if (symbols.length)
            return symbols.map(symbol => ({ path, ...symbol }));
        const oldPath = file.old_path || file.previous_path;
        const relocated = oldPath && oldPath !== path;
        const entry = {
            kind: "file", name: path.split("/").pop() || path, path,
        };
        if (file.status !== undefined)
            entry.status = file.status;
        if (file.category !== undefined)
            entry.category = file.category;
        const lines = file.diff_lines || file.lines;
        if (lines)
            entry.diff_lines = lines;
        const diff = file.patch || file.diff;
        if (diff !== undefined)
            entry.diff = diff;
        if (file.old_source !== undefined)
            entry.old_source = file.old_source;
        if (file.new_source !== undefined)
            entry.new_source = file.new_source;
        if (oldPath)
            entry.old_path = oldPath;
        const move = file.move_info || (relocated ? { kind: "file_relocated", from_path: oldPath, to_path: path } : undefined);
        if (move)
            entry.move_info = move;
        return [entry];
    });
}
// A paired cross-file move is a removed row plus an added row whose `move_info` point at each
// other: keep the target-side row (it renders `from_path → to_path`), hide the tombstone.
function collapseMovePairs(all) {
    const bySymbol = new Map(all.filter(entry => entry.symbol_id).map(entry => [entry.symbol_id, entry]));
    return all.filter(entry => {
        const partnerId = moveInfo(entry).related_symbol_id;
        if (!partnerId || statusFor(entry) !== "deleted")
            return true;
        const partner = bySymbol.get(partnerId);
        if (!partner || partner === entry || statusFor(partner) === "deleted")
            return true;
        if (moveInfo(partner).related_symbol_id !== entry.symbol_id)
            return true;
        partner.paired_symbol_id ||= entry.symbol_id;
        return false;
    });
}
function prepare(data) {
    let symbols = data.changes || data.symbols;
    if (!list(symbols).length && list(data.files).length)
        symbols = fileEntries(data.files);
    const imports = list(data.imports).map((item) => ({ kind: "imports", category: "chore", ...item }));
    const all = [...list(symbols), ...imports];
    const adapted = new Set();
    for (const entry of all) {
        for (const caller of list(entry.adapted_callers)) {
            const keys = typeof caller === "string" ? [caller] : [caller?.symbol_id, caller?.id, caller?.name];
            for (const key of keys) {
                if (key)
                    adapted.add(key);
            }
        }
    }
    const shown = collapseMovePairs(all);
    for (const entry of shown)
        entry.ui_cat = classify(entry, adapted);
    return shown;
}
/* ---------- Diff lines ---------- */
function lineKind(value) {
    const kind = String(value || "").toLowerCase();
    if (/^(add|insert|plus|new|\+)/.test(kind))
        return "add";
    if (/^(del|remove|minus|old|-)/.test(kind))
        return "del";
    if (/^(gap|skip|fold|hunk|sep)/.test(kind))
        return "gap";
    return "ctx";
}
function ranges(value) {
    return list(value).map((range) => Array.isArray(range) ? [range[0], range[1]] : [range?.start, range?.end])
        .filter((pair) => {
        const [start, end] = pair;
        return Number.isFinite(start) && Number.isFinite(end) && (end ?? 0) > (start ?? 0);
    });
}
function normLine(line) {
    if (typeof line === "string") {
        const sign = line[0];
        const type = sign === "+" ? "add" : sign === "-" ? "del" : "ctx";
        return { type, text: type === "ctx" && sign !== " " ? line : line.slice(1), highlights: [] };
    }
    return {
        type: lineKind(line?.type || line?.kind || line?.op || line?.tag),
        text: String(line?.text ?? line?.content ?? line?.line ?? ""),
        old: line?.old ?? line?.old_line ?? line?.old_no ?? line?.old_lineno,
        new: line?.new ?? line?.new_line ?? line?.new_no ?? line?.new_lineno,
        count: line?.count ?? line?.skipped ?? line?.lines,
        highlights: ranges(line?.highlights || line?.hl),
    };
}
function parseDiff(diff) {
    const rows = [];
    let oldLine = 0;
    let newLine = 0;
    let inHunk = false;
    for (const line of diff.replace(/\r?\n$/, "").split(/\r?\n/)) {
        const hunk = /^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/.exec(line);
        if (hunk) {
            const nextOld = Number(hunk[1]);
            const nextNew = Number(hunk[2]);
            if (inHunk || nextOld > 1 || nextNew > 1)
                rows.push({ type: "gap", text: "", highlights: [] });
            oldLine = nextOld;
            newLine = nextNew;
            inHunk = true;
        }
        else if (inHunk) {
            switch (line[0]) {
                case " ":
                    rows.push({ type: "ctx", old: oldLine++, new: newLine++, text: line.slice(1), highlights: [] });
                    break;
                case "-":
                    rows.push({ type: "del", old: oldLine++, text: line.slice(1), highlights: [] });
                    break;
                case "+":
                    rows.push({ type: "add", new: newLine++, text: line.slice(1), highlights: [] });
                    break;
                default: break;
            }
        }
    }
    return rows;
}
function splitLines(source) {
    return typeof source === "string" && source ? source.replace(/\r?\n$/, "").split(/\r?\n/) : [];
}
function trimContext(rows, keep) {
    const changed = rows.map(row => row.type === "add" || row.type === "del");
    if (!changed.includes(true))
        return rows;
    const visible = rows.map((row, index) => row.type !== "ctx"
        || changed.slice(Math.max(0, index - keep), index + keep + 1).includes(true));
    const out = [];
    let skipped = 0;
    rows.forEach((row, index) => {
        if (visible[index]) {
            if (skipped)
                out.push({ type: "gap", count: skipped, text: "", highlights: [] });
            skipped = 0;
            out.push(row);
        }
        else
            skipped++;
    });
    if (skipped)
        out.push({ type: "gap", count: skipped, text: "", highlights: [] });
    return out;
}
function lcsRows(before, after) {
    const a = splitLines(before);
    const b = splitLines(after);
    if (!a.length && !b.length)
        return [];
    const ops = [];
    let start = 0;
    while (start < a.length && start < b.length && a[start] === b[start])
        start++;
    let endA = a.length;
    let endB = b.length;
    while (endA > start && endB > start && a[endA - 1] === b[endB - 1]) {
        endA--;
        endB--;
    }
    for (let index = 0; index < start; index++)
        ops.push(["ctx", index, index]);
    const midA = a.slice(start, endA);
    const midB = b.slice(start, endB);
    const n = midA.length;
    const m = midB.length;
    if (n && m && n * m <= 250000) {
        const dp = Array.from({ length: n + 1 }, () => new Uint32Array(m + 1));
        const at = (i, j) => dp[i]?.[j] ?? 0;
        for (let i = n - 1; i >= 0; i--) {
            const rowI = dp[i];
            if (!rowI)
                continue;
            for (let j = m - 1; j >= 0; j--) {
                rowI[j] = midA[i] === midB[j] ? at(i + 1, j + 1) + 1 : Math.max(at(i + 1, j), at(i, j + 1));
            }
        }
        let i = 0;
        let j = 0;
        while (i < n && j < m) {
            if (midA[i] === midB[j])
                ops.push(["ctx", start + i++, start + j++]);
            else if (at(i + 1, j) >= at(i, j + 1))
                ops.push(["del", start + i++, null]);
            else
                ops.push(["add", null, start + j++]);
        }
        while (i < n)
            ops.push(["del", start + i++, null]);
        while (j < m)
            ops.push(["add", null, start + j++]);
    }
    else {
        for (let i = 0; i < n; i++)
            ops.push(["del", start + i, null]);
        for (let j = 0; j < m; j++)
            ops.push(["add", null, start + j]);
    }
    for (let k = 0; endA + k < a.length; k++)
        ops.push(["ctx", endA + k, endB + k]);
    const rows = ops.map(([type, i, j]) => ({
        type, old: i == null ? undefined : i + 1, new: j == null ? undefined : j + 1,
        text: (i == null ? b[j ?? -1] : a[i]) ?? "", highlights: [],
    }));
    return trimContext(rows, 3);
}
function tokenRanges(before, after) {
    const ta = before.match(/\w+|\s+|[^\w\s]/g) || [];
    const tb = after.match(/\w+|\s+|[^\w\s]/g) || [];
    let prefix = 0;
    while (prefix < ta.length && prefix < tb.length && ta[prefix] === tb[prefix])
        prefix++;
    let suffix = 0;
    while (suffix < ta.length - prefix && suffix < tb.length - prefix
        && ta[ta.length - 1 - suffix] === tb[tb.length - 1 - suffix])
        suffix++;
    const shared = ta.slice(0, prefix).join("") + ta.slice(ta.length - suffix).join("");
    if (!shared.trim())
        return [[], []];
    const span = (text, tokens) => {
        const head = tokens.slice(0, prefix).join("").length;
        const tail = text.length - tokens.slice(tokens.length - suffix).join("").length;
        return tail > head ? [[head, tail]] : [];
    };
    return [span(before, ta), span(after, tb)];
}
function withHighlights(rows) {
    for (let index = 0; index < rows.length;) {
        if (rows[index]?.type !== "del") {
            index++;
            continue;
        }
        const removed = [];
        const added = [];
        for (let row = rows[index]; row?.type === "del"; row = rows[++index])
            removed.push(row);
        for (let row = rows[index]; row?.type === "add"; row = rows[++index])
            added.push(row);
        for (let pair = 0; pair < Math.min(removed.length, added.length); pair++) {
            const left = removed[pair];
            const right = added[pair];
            if (!left || !right || left.highlights.length || right.highlights.length)
                continue;
            [left.highlights, right.highlights] = tokenRanges(left.text, right.text);
        }
    }
    return rows;
}
function rowsFor(item) {
    if (!item || typeof item !== "object")
        return [];
    const cached = rowCache.get(item);
    if (cached)
        return cached;
    let rows;
    const raw = item.diff_lines || item.lines;
    if (raw && raw.length)
        rows = raw.map(normLine);
    else if (typeof item.diff === "string" && item.diff)
        rows = parseDiff(item.diff);
    else
        rows = lcsRows(item.old_source ?? item.before, item.new_source ?? item.after);
    rows = withHighlights(rows);
    rowCache.set(item, rows);
    return rows;
}
function stats(rows) {
    let add = 0;
    let del = 0;
    for (const row of rows) {
        if (row.type === "add")
            add++;
        if (row.type === "del")
            del++;
    }
    return { add, del };
}
function gutter(number, side) {
    const cell = elem("td", "diff-ln-" + side, number);
    cell.setAttribute("aria-hidden", "true");
    return cell;
}
function marked(text, marks, kind) {
    const code = elem("code", "");
    let cursor = 0;
    for (const [start, end] of [...marks].sort((x, y) => x[0] - y[0])) {
        const from = Math.max(cursor, Math.min(start, text.length));
        const to = Math.min(end, text.length);
        if (to <= from)
            continue;
        if (from > cursor)
            code.append(text.slice(cursor, from));
        code.append(elem("mark", "tok tok-" + kind, text.slice(from, to)));
        cursor = to;
    }
    if (cursor < text.length)
        code.append(text.slice(cursor));
    return code;
}
function lineCode(row) {
    if (!row)
        return elem("td", "diff-line-code dl-empty");
    const cell = elem("td", "diff-line-code dl-" + row.type);
    const sign = row.type === "add" ? "+" : row.type === "del" ? "−" : " ";
    const code = marked(row.text, row.highlights || [], row.type);
    code.prepend(elem("span", "dl-sign", sign));
    cell.append(code);
    return cell;
}
function gapText(row) {
    return row.text || (row.count ? "⋯ " + pluralize(row.count, "unchanged line") + " ⋯" : "⋯");
}
function renderLines(rows) {
    if (!rows.length)
        return elem("p", "diff-note", "No line changes.");
    const table = elem("table", "diff-table diff-" + diffMode);
    table.setAttribute("aria-label", diffMode === "split" ? "Split code diff" : "Unified code diff");
    const body = elem("tbody", "");
    table.append(body);
    for (let index = 0; index < rows.length;) {
        const row = rows[index++];
        if (!row)
            break;
        if (row.type === "gap") {
            const line = elem("tr", "dl-gap-row");
            const cell = elem("td", "diff-line-code dl-gap", gapText(row));
            cell.colSpan = diffMode === "split" ? 4 : 3;
            line.append(cell);
            body.append(line);
        }
        else if (diffMode === "unified") {
            const line = elem("tr", "dl-row-" + row.type);
            line.append(gutter(row.old, "old"), gutter(row.new, "new"), lineCode(row));
            body.append(line);
        }
        else if (row.type === "ctx") {
            const line = elem("tr", "dl-row-ctx");
            line.append(gutter(row.old, "old"), lineCode(row), gutter(row.new, "new"), lineCode(row));
            body.append(line);
        }
        else {
            const removed = [];
            const added = [];
            let change = row;
            while (change?.type === "del" || change?.type === "add") {
                (change.type === "del" ? removed : added).push(change);
                change = rows[index++];
            }
            if (change)
                index--;
            for (let pair = 0; pair < Math.max(removed.length, added.length); pair++) {
                const left = removed[pair];
                const right = added[pair];
                const line = elem("tr", "dl-row-change");
                line.append(gutter(left?.old, "old"), lineCode(left), gutter(right?.new, "new"), lineCode(right));
                body.append(line);
            }
        }
    }
    return table;
}
/* ---------- Building blocks ---------- */
function catPill(text, cat, className = "") {
    const badge = elem("span", "cat-pill " + className, text);
    badge.dataset.cat = cat;
    return badge;
}
function fold(className, label, hints = ["Expand", "Collapse"], open = false) {
    const node = elem("div", "fold " + className);
    const toggle = elem("button", "fold-toggle");
    toggle.type = "button";
    const caret = elem("span", "fold-caret");
    const text = elem("span", "fold-label");
    const hint = elem("span", "fold-hint");
    toggle.append(caret, text, hint);
    const body = elem("div", "fold-body");
    const set = (value) => {
        body.hidden = !value;
        caret.textContent = value ? "▾" : "▸";
        hint.textContent = value ? hints[1] : hints[0];
        toggle.setAttribute("aria-expanded", String(value));
    };
    const setLabel = (value) => {
        if (typeof value === "string")
            text.textContent = value;
        else
            text.replaceChildren(value);
    };
    toggle.onclick = () => set(Boolean(body.hidden));
    foldOpeners.set(body, () => set(true));
    setLabel(label);
    set(open);
    node.append(toggle, body);
    return { node, body, set, setLabel };
}
const CONFIG_KINDS = new Set(["key", "section", "table"]);
const KIND_NAMES = new Map([
    ["fn", "function"], ["function", "function"], ["method", "method"], ["struct", "struct"],
    ["enum", "enum"], ["trait", "trait"], ["impl", "impl"], ["const", "const"], ["class", "class"],
    ["interface", "interface"], ["type", "type"], ["mod", "module"], ["module", "module"],
    ["file", "file"], ["document", "document"],
]);
// Human-friendly kind badge: config keys read as the thing they are (a CI job, a TOML table,
// a YAML/JSON section) instead of the adapter's generic `key`.
function humanKindLabel(kind, path) {
    const value = String(kind || "").toLowerCase();
    const file = String(path || "");
    if (CONFIG_KINDS.has(value)) {
        if (/(^|\/)\.github\/workflows\//.test(file))
            return "job";
        if (/\.toml$/i.test(file))
            return "table";
        return "section";
    }
    return KIND_NAMES.get(value) || value.replace(/_/g, " ");
}
function kindLabel(entry) {
    if (!entry.kind)
        return "imports";
    return humanKindLabel(entry.kind, entry.path) || "imports";
}
// Config, data and prose files are made of sections, not code.
function isSectionFile(entry) {
    const kind = String(entry?.kind || "").toLowerCase();
    return CONFIG_KINDS.has(kind) || kind === "document"
        || /\.(ya?ml|toml|json5?|jsonc|ini|cfg|conf|md|mdx|markdown|rst|adoc|txt)$/i.test(String(entry?.path || ""));
}
function pathFlow(from, to, className = "path-move") {
    const flow = elem("span", className);
    flow.append(elem("code", "", from || "—"), elem("span", "flow-arrow", "→"), elem("code", "", to || "—"));
    return flow;
}
function signatureBox(entry) {
    const before = String(entry.old_signature);
    const after = String(entry.new_signature);
    const [left, right] = tokenRanges(before, after);
    const box = elem("div", "sig-diff");
    box.dataset.cat = category(entry) === "api" ? "api" : "contract";
    box.append(elem("div", "sym-impact-label", "CONTRACT SIGNATURE DIFF"));
    const sides = [["−", before, left, "del"], ["+", after, right, "add"]];
    for (const [sign, text, marks, kind] of sides) {
        const line = elem("div", "sig-line");
        line.dataset.kind = kind;
        line.append(elem("span", "dl-sign", sign), marked(text, marks, kind));
        box.append(line);
    }
    return box;
}
function callerRows(caller) {
    const source = typeof caller === "object" && caller ? caller : { name: caller };
    let rows = rowsFor(source);
    if (!rows.length) {
        const key = idOf(source);
        const match = entries.find(entry => entry.symbol_id === key || entry.name === key);
        rows = match ? rowsFor(match) : [];
    }
    return rows.length ? trimContext(rows, 1) : rows;
}
function callerPath(caller) {
    return typeof caller === "object" && caller ? caller.path : undefined;
}
function callerList(callers, container) {
    callers.forEach((caller, index) => {
        const item = elem("div", "caller-item");
        const name = nameOf(caller, "caller");
        const label = elem("span", "caller-name");
        label.append(elem("code", "", name));
        const path = callerPath(caller);
        if (path)
            label.append(elem("span", "caller-path", path));
        const section = fold("caller-fold", label, ["", ""], index === 0);
        const rows = callerRows(caller);
        section.body.append(rows.length ? renderLines(rows) : elem("p", "diff-note", "Call site updated in this commit."));
        item.append(section.node);
        container.append(item);
    });
}
function callerImpact(entry) {
    const adapted = list(entry.adapted_callers);
    const untouched = list(entry.unchanged_callers || entry.untouched_callers);
    const legacy = adapted.length || untouched.length ? [] : list(entry.callers);
    if (!adapted.length && !untouched.length && !legacy.length)
        return null;
    const box = elem("div", "caller-impact");
    box.append(elem("div", "sym-impact-label", "CALLER IMPACT"));
    if (adapted.length) {
        const column = elem("div", "caller-col caller-adapted");
        column.dataset.cat = "adapted";
        column.append(elem("div", "caller-col-head", "✓ " + adapted.length + " Adapted in commit"));
        callerList(adapted, column);
        box.append(column);
    }
    if (untouched.length || legacy.length) {
        const column = elem("div", "caller-col caller-untouched sym-callers");
        column.dataset.cat = "untouched";
        const total = legacy.length ? entry.caller_count ?? legacy.length : untouched.length;
        column.append(elem("div", "caller-col-head", legacy.length ? "CALLERS (" + total + ")" : total + " Untouched"));
        const chips = elem("div", "caller-chips");
        for (const caller of untouched.length ? untouched : legacy) {
            const chip = pill(nameOf(caller, "caller"), "caller-chip");
            const path = callerPath(caller);
            if (path)
                chip.title = path;
            chips.append(chip);
        }
        column.append(chips);
        box.append(column);
    }
    return box;
}
function moveDetails(entry) {
    const kind = moveKindOf(entry);
    const info = moveInfo(entry);
    const box = elem("div", "move-detail");
    box.dataset.cat = kind === "moved_edited" ? "contract" : "moves";
    if (kind === "moved_edited" || kind === "file_relocated") {
        box.append(pathFlow(fromPath(entry), toPath(entry)));
    }
    else if (kind === "symbol_renamed") {
        const badge = elem("span", "rename-badge");
        badge.append(elem("code", "", info.old_name || info.from_name || info.from || "?"), elem("span", "flow-arrow", "→"), elem("code", "", info.new_name || info.to_name || nameOf(entry)));
        box.append(badge);
        const callers = list(entry.adapted_callers);
        if (callers.length) {
            const section = fold("rename-callers", "✓ " + pluralize(callers.length, "caller") + " updated", ["Show", "Hide"]);
            callerList(callers, section.body);
            box.append(section.node);
        }
    }
    else if (kind === "extracted_helper" || kind === "inlined_helper") {
        const rows = stats(rowsFor(entry));
        const removed = info.lines_removed ?? info.removed ?? info.caller_delta ?? rows.del;
        const added = info.lines_added ?? info.added ?? info.helper_delta ?? rows.add;
        const caller = info.caller || info.source_symbol || info.from_symbol || "caller";
        const helper = info.helper || info.target_symbol || info.to_symbol || nameOf(entry);
        const extract = kind === "extracted_helper";
        const flow = elem("span", "extract-flow");
        flow.append(elem("code", "", "fn " + (extract ? caller : helper)), elem("span", "delta-del", "(−" + Math.abs(removed) + ")"), elem("span", "flow-arrow", extract ? "──extract──▶" : "──inline──▶"), elem("code", "", "fn " + (extract ? helper : caller)), elem("span", "delta-add", "(+" + Math.abs(added) + ")"));
        const net = Math.abs(added) - Math.abs(removed);
        box.append(flow, elem("span", "net-delta", "net " + (net > 0 ? "+" : net < 0 ? "−" : "±") + Math.abs(net)));
    }
    else if (kind === "scope_moved") {
        const scope = elem("span", "scope-pill");
        scope.append(elem("span", "", (info.from_scope || info.old_scope || "free fn") + " → "
            + (info.to_scope || info.new_scope || "?")));
        const fromVis = info.from_visibility || info.old_visibility;
        const toVis = info.to_visibility || info.new_visibility;
        if (fromVis || toVis)
            scope.append(elem("span", "", " · " + (fromVis || "private") + " → " + (toVis || "private")));
        box.append(scope);
    }
    else
        return null;
    return box;
}
function symbolBlock(entry, showPath) {
    const cat = category(entry);
    const kind = moveKindOf(entry);
    const card = elem("article", "sym-card sym-block");
    card.dataset.cat = cat;
    const head = elem("header", "sym-head");
    head.append(pill(kindLabel(entry), "sym-kind"), elem("strong", "sym-name mono", nameOf(entry)));
    if (showPath)
        head.append(elem("span", "sym-path", entry.path || "—"));
    head.append(elem("span", "sym-head-spacer"));
    const addBadge = (label, status, tone) => {
        const badge = elem("span", "sym-badge", label);
        badge.dataset.status = status;
        badge.dataset.cat = tone;
        head.append(badge);
    };
    if (kind === "moved_edited")
        addBadge("MOVED + EDITED", "moved-edited", "contract");
    else if (kind)
        addBadge(MOVE_LABEL[kind] || kind.replace(/_/g, " "), "move", "moves");
    addBadge(CAT_LABEL.get(cat) || cat, cat, cat);
    const status = statusFor(entry);
    addBadge(status === "added" ? "Added" : status === "deleted" ? "Deleted" : "Modified", status, status);
    card.append(head);
    const move = moveDetails(entry);
    if (move)
        card.append(move);
    const impact = elem("div", "sym-impact");
    if (entry.old_signature && entry.new_signature && entry.old_signature !== entry.new_signature) {
        impact.append(signatureBox(entry));
    }
    if ((cat === "api" || cat === "contract") && kind !== "symbol_renamed") {
        const callers = callerImpact(entry);
        if (callers)
            impact.append(callers);
    }
    if (impact.childElementCount)
        card.append(impact);
    let rows = rowsFor(entry);
    const changed = rows.some(row => row.type === "add" || row.type === "del");
    if (kind === "moved_edited")
        rows = trimContext(rows, 2);
    if (kind === "scope_moved")
        rows = changed ? trimContext(rows, 1) : [];
    if (rows.length) {
        const body = elem("div", "sym-body");
        body.append(renderLines(rows));
        card.append(body);
    }
    return card;
}
function moveRow(entry) {
    const row = elem("div", "move-row");
    row.dataset.cat = category(entry);
    row.append(pill(kindLabel(entry), "sym-kind"), elem("strong", "sym-name mono", nameOf(entry)));
    const info = moveInfo(entry);
    const kind = moveKindOf(entry);
    if (kind === "pure_move")
        row.append(pathFlow(fromPath(entry), toPath(entry)));
    if (kind === "reordered") {
        const before = info.old_rank ?? info.from_rank;
        const after = info.new_rank ?? info.to_rank;
        row.append(elem("span", "move-meta", before != null && after != null
            ? "rank " + before + " → " + after : "order_rank changed"));
    }
    if (kind === "file_relocated")
        row.append(elem("span", "move-meta", "✓ identical body"));
    return row;
}
function bodyEdits(entry) {
    const edits = moveInfo(entry).body_edits;
    if (typeof edits === "number" && Number.isFinite(edits))
        return edits;
    const counts = stats(rowsFor(entry));
    return counts.add + counts.del;
}
function relocateCard(from, to) {
    const section = fold("move-fold relocate-card", "", ["Symbols", "Hide"]);
    let symbols = 0;
    let edits = 0;
    const relabel = () => {
        const label = elem("span", "relocate-label");
        label.append(pathFlow(from, to), elem("span", "move-meta", " · " + (edits ? "~" + edits + " body edits"
            : "✓ 0 body edits") + " · " + pluralize(symbols, "symbol")));
        section.setLabel(label);
    };
    relabel();
    return {
        node: section.node,
        add(entry, group) {
            symbols++;
            const changes = bodyEdits(entry);
            edits += changes;
            const target = changes ? symbolBlock(entry, false) : moveRow(entry);
            section.body.append(target);
            addOutline(group, entry, target);
            relabel();
        },
    };
}
/* ---------- Outline ---------- */
function setActive(item, card) {
    if (activeCard) {
        activeCard.item.classList.remove("active");
        activeCard.item.removeAttribute("aria-current");
        activeCard.card.classList.remove("active");
    }
    item.classList.add("active");
    item.setAttribute("aria-current", "true");
    card.classList.add("active");
    activeCard = { item, card };
}
function reveal(target, stage) {
    for (let node = target; node && node !== stage; node = node.parentElement) {
        if (node.classList.contains("fold-body") && node.hidden)
            foldOpeners.get(node)?.();
    }
}
function focusTarget(item, target) {
    const stage = byId("diff-stage");
    if (!stage)
        return;
    reveal(target, stage);
    setActive(item, target);
    const top = target.getBoundingClientRect().top - stage.getBoundingClientRect().top;
    const reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    stage.scrollTo({ top: stage.scrollTop + top - 8, behavior: reduced ? "auto" : "smooth" });
}
function addOutline(group, entry, target, label) {
    const item = elem("button", "outline-item");
    item.type = "button";
    item.dataset.cat = category(entry);
    item.title = entry.path || "";
    item.append(elem("span", "outline-dot"), elem("span", "outline-name", label || nameOf(entry)));
    const kind = moveKindOf(entry);
    if (kind)
        item.append(elem("span", "outline-tag", MOVE_LABEL[kind] || kind));
    item.onclick = () => focusTarget(item, target);
    group.append(item);
    return item;
}
/* ---------- Stage rendering ---------- */
function renderMembers(members, container, group, inFile) {
    const relocations = new Map();
    let reorder = null;
    let reordered = 0;
    let lastBlock = false;
    const gapLabel = members.some(isSectionFile)
        ? "⋯ unchanged sections in file ⋯" : "⋯ unchanged code in file ⋯";
    const place = (node) => {
        const block = node.classList.contains("sym-card");
        if (inFile && block && lastBlock)
            container.append(elem("div", "unchanged-divider", gapLabel));
        container.append(node);
        lastBlock = block;
    };
    for (let index = 0; index < members.length; index++) {
        const entry = members[index];
        if (!entry)
            continue;
        const kind = moveKindOf(entry);
        if (kind === "pure_move") {
            const run = [entry];
            for (let next = members[index + 1]; next && moveKindOf(next) === "pure_move"; next = members[++index + 1]) {
                run.push(next);
            }
            const section = fold("move-fold pure-fold", "", ["Expand", "Collapse"]);
            section.setLabel(pluralize(run.length, "pure move") + " collapsed · ✓ 100% identical AST bodies");
            for (const item of run) {
                const row = moveRow(item);
                section.body.append(row);
                addOutline(group, item, row);
            }
            place(section.node);
        }
        else if (kind === "reordered") {
            if (!reorder) {
                reorder = fold("move-fold reorder-fold", "", ["Noise hidden", "Hide"]);
                place(reorder.node);
            }
            reordered++;
            const row = moveRow(entry);
            reorder.body.append(row);
            addOutline(group, entry, row);
        }
        else if (kind === "file_relocated") {
            const key = fromPath(entry) + "\n" + toPath(entry);
            let card = relocations.get(key);
            if (!card) {
                card = relocateCard(fromPath(entry), toPath(entry));
                relocations.set(key, card);
                place(card.node);
            }
            card.add(entry, group);
        }
        else {
            const block = symbolBlock(entry, !inFile);
            place(block);
            addOutline(group, entry, block);
        }
    }
    if (reorder) {
        reorder.setLabel(pluralize(reordered, "symbol") + " reordered · order_rank changed · 0 logic edits");
    }
}
function countsText(symbols, chores) {
    const parts = [pluralize(symbols.length, "change")];
    const counts = new Map();
    for (const entry of symbols)
        counts.set(category(entry), (counts.get(category(entry)) || 0) + 1);
    for (const [key] of TAXONOMY) {
        const count = counts.get(key);
        if (key !== "chores" && count)
            parts.push(count + " " + CAT_SHORT.get(key));
    }
    if (chores.length)
        parts.push(pluralize(chores.length, "import"));
    return parts.join(" · ");
}
function splitPath(path) {
    const cut = path.lastIndexOf("/");
    return cut < 0 ? ["", path] : [path.slice(0, cut + 1), path.slice(cut + 1)];
}
// Parent directory for the outline rail: no trailing slash, middle-elided only when very long.
function dirLabel(dir) {
    const clean = dir.replace(/\/$/, "");
    if (!clean)
        return "repo root";
    return clean.length > 40 ? clean.slice(0, 14) + "…" + clean.slice(-25) : clean;
}
function fileHeading(base, dir) {
    const text = elem("span", "outline-file-text");
    text.append(elem("strong", "outline-file-name", base), elem("span", "outline-file-dir", dirLabel(dir)));
    return text;
}
function renderByFile(visible, outline, stage) {
    const files = new Map();
    for (const entry of visible) {
        const path = entry.path || "(unknown file)";
        const members = files.get(path);
        if (members)
            members.push(entry);
        else
            files.set(path, [entry]);
    }
    for (const path of [...files.keys()].sort()) {
        const members = files.get(path) ?? [];
        const chores = members.filter(entry => category(entry) === "chores");
        const symbols = members.filter(entry => category(entry) !== "chores");
        const [dir, base] = splitPath(path);
        const card = elem("section", "file-card");
        const head = elem("header", "file-card-head");
        const title = elem("span", "file-title mono");
        title.title = path;
        title.append(elem("span", "file-dir", dir), elem("strong", "file-name", base));
        head.append(title, elem("span", "file-counts", countsText(symbols, chores)));
        card.append(head);
        const group = elem("div", "outline-group");
        group.dataset.path = path;
        const label = elem("div", "outline-section-label outline-file-label");
        label.title = path;
        label.append(fileHeading(base, dir));
        group.append(label);
        if (chores.length) {
            const total = chores.reduce((sum, entry) => {
                const counts = stats(rowsFor(entry));
                return { add: sum.add + counts.add, del: sum.del + counts.del };
            }, { add: 0, del: 0 });
            const section = fold("chore-bar", "Imports & boilerplate collapsed (+" + total.add + " / -" + total.del
                + ") — never counted under Logic", ["Expand", "Collapse"]);
            for (const entry of chores)
                section.body.append(symbolBlock(entry, false));
            card.append(section.node);
            const marker = { ui_cat: "chores", path, name: "Imports & boilerplate (" + chores.length + ")" };
            addOutline(group, marker, section.node);
            section.node.dataset.cat = "chores";
        }
        const body = elem("div", "file-card-body");
        renderMembers(symbols, body, group, true);
        // Git file diffs carry one synthetic `file` row named after the file: fold the header into
        // that single row instead of showing the file twice.
        const only = members.length === 1 ? members[0] : undefined;
        const solo = !!only && String(only.kind || "").toLowerCase() === "file" && nameOf(only) === base;
        const soloItem = solo ? group.querySelector(".outline-item") : null;
        if (soloItem) {
            label.remove();
            soloItem.classList.add("outline-file-item");
            soloItem.title = path;
            soloItem.querySelector(".outline-name")?.replaceWith(fileHeading(base, dir));
        }
        if (body.childElementCount)
            card.append(body);
        stage.append(card);
        outline.append(group);
    }
}
function renderByImpact(visible, outline, stage) {
    for (const [key, title] of TAXONOMY) {
        const members = visible.filter(entry => category(entry) === key);
        if (!members.length)
            continue;
        const group = elem("div", "outline-group");
        const label = elem("div", "outline-section-label", title);
        label.dataset.section = key;
        label.dataset.cat = key;
        group.append(label);
        const section = elem("section", "impact-section");
        section.dataset.cat = key;
        const head = elem("header", "impact-section-head");
        head.append(elem("span", "", title), elem("span", "impact-section-count", String(members.length)));
        section.append(head);
        renderMembers(members, section, group, false);
        stage.append(section);
        outline.append(group);
    }
}
function pathName(item) {
    return typeof item === "string" ? item : item?.path || item?.file || item?.from || item?.to || "?";
}
function topoFile(item, side) {
    const box = elem("div", "topo-file topo-" + side);
    box.append(elem("code", "", pathName(item)));
    if (item && typeof item === "object") {
        const edited = item.edited ?? item.edits ?? item.edited_symbols ?? item.body_edits;
        const identical = item.identical === true || item.status === "identical" || edited === 0;
        if (identical)
            box.append(catPill("✓ identical", "ok"));
        else if (edited != null)
            box.append(catPill("~" + edited + " edited", "contract"));
        const symbols = item.symbols ?? item.symbol_count;
        if (symbols != null) {
            const total = Array.isArray(symbols) ? symbols.length : Number(symbols) || 0;
            box.append(elem("span", "move-meta", pluralize(total, "symbol")));
        }
    }
    return box;
}
function flowCard(kind, lefts, rights, title, note) {
    const card = elem("div", "topo-card");
    card.dataset.dir = kind;
    const head = elem("div", "topo-head");
    head.append(catPill(title, "moves"), elem("span", "move-meta", note));
    const flow = elem("div", "topo-flow");
    flow.dataset.dir = kind;
    const rows = Math.max(lefts.length, rights.length, 1);
    flow.style.gridTemplateRows = "repeat(" + rows + ", minmax(38px, auto))";
    const place = (node, row, column) => {
        node.style.gridRow = row;
        node.style.gridColumn = String(column);
        flow.append(node);
    };
    const many = kind === "split" ? rights : lefts;
    const single = kind === "split" ? lefts[0] : rights[0];
    many.forEach((item, index) => {
        const wire = elem("div", "topo-wire");
        if (index === 0)
            wire.classList.add("wire-first");
        if (index === many.length - 1)
            wire.classList.add("wire-last");
        place(wire, String(index + 1), 2);
        place(topoFile(item, kind === "split" ? "target" : "source"), String(index + 1), kind === "split" ? 3 : 1);
    });
    place(elem("div", "topo-stub"), "1 / span " + rows, 2);
    place(topoFile(single, kind === "split" ? "source" : "target"), "1 / span " + rows, kind === "split" ? 1 : 3);
    card.append(head, flow);
    return card;
}
function isPureSource(item) {
    return typeof item === "object" && (item.identical === true || (item.edited ?? item.edits) === 0);
}
function topologyStrip() {
    const splits = list(refactors.file_splits || refactors.splits);
    const merges = list(refactors.file_merges || refactors.merges);
    const covered = new Set(entries.filter(entry => moveKindOf(entry) === "file_relocated")
        .map(entry => fromPath(entry) + "\n" + toPath(entry)));
    const relocations = list(refactors.file_relocations || refactors.relocations || refactors.file_moves)
        .filter(item => !covered.has((item.from_path || item.from || item.old_path) + "\n"
        + (item.to_path || item.to || item.new_path)));
    if (!splits.length && !merges.length && !relocations.length)
        return null;
    const strip = elem("section", "topo-strip");
    strip.append(elem("div", "sym-impact-label", "REFACTOR TOPOLOGY"));
    for (const split of splits) {
        const targets = list(split.targets || split.to || split.into);
        strip.append(flowCard("split", [split.source || split.from || split.path], targets, "File Split (1 → " + targets.length + ")", "symbols redistributed · bodies preserved"));
    }
    for (const merge of merges) {
        const sources = list(merge.sources || merge.from);
        const pure = sources.every(isPureSource);
        strip.append(flowCard("merge", sources, [merge.target || merge.to || merge.into || merge.path], "File Merge (" + sources.length + " → 1)", pure ? "✓ 0 red/green noise on pure moves" : "sources unified"));
    }
    for (const item of relocations) {
        const row = elem("div", "topo-reloc");
        const edits = item.body_edits ?? item.edits ?? 0;
        const symbols = item.symbols ?? item.symbol_count;
        row.append(catPill("Relocated", "moves"), pathFlow(item.from_path || item.from || item.old_path, item.to_path || item.to || item.new_path), elem("span", "move-meta", (edits ? "~" + edits + " body edits"
            : "✓ 0 body edits") + (symbols != null ? " · " + pluralize(Number(symbols) || 0, "symbol") : "")));
        strip.append(row);
    }
    return strip;
}
function ensureFilters() {
    const container = byId("outline-filter-all")?.parentElement
        || document.querySelector(".outline-filters");
    if (!container || container.dataset.taxonomy === "v4")
        return;
    container.dataset.taxonomy = "v4";
    container.replaceChildren(...FILTERS.map(([key, label]) => {
        const button = elem("button", "filter-chip");
        button.id = "outline-filter-" + key;
        button.type = "button";
        button.dataset.cat = key;
        button.append(elem("span", "chip-label", label), elem("span", "chip-count", "0"));
        return button;
    }));
}
function renderFilters() {
    ensureFilters();
    for (const [key] of FILTERS) {
        const toggle = byId("outline-filter-" + key);
        if (!toggle)
            continue;
        const count = key === "all" ? entries.length
            : entries.filter(entry => filterKey(category(entry)) === key).length;
        const counter = toggle.querySelector(".chip-count");
        if (counter)
            counter.textContent = String(count);
        toggle.dataset.empty = String(count === 0);
        toggle.setAttribute("aria-pressed", String(filter === key));
        toggle.classList.toggle("active", filter === key);
        toggle.onclick = () => { filter = key; renderSymbols(); };
    }
}
function renderSymbols() {
    const outline = byId("outline-list");
    const stage = byId("diff-stage");
    if (!outline || !stage)
        return;
    outline.replaceChildren();
    stage.replaceChildren();
    stage.scrollTop = 0;
    stage.dataset.grouping = grouping;
    activeCard = null;
    renderFilters();
    const visible = entries.filter(entry => filter === "all" || filterKey(category(entry)) === filter);
    const topology = filter === "all" || filter === "moves" ? topologyStrip() : null;
    if (topology)
        stage.append(topology);
    if (grouping === "file")
        renderByFile(visible, outline, stage);
    else
        renderByImpact(visible, outline, stage);
    if (!visible.length)
        stage.append(elem("p", "diff-note", "No changes in this view."));
    if (truncated)
        stage.append(elem("p", "diff-note", "Diff truncated. Use sace diff for the full output."));
}
/* ---------- Header ---------- */
function impactPill(text, kind, impact) {
    const badge = pill(text, kind);
    badge.dataset.impact = impact;
    badge.dataset.cat = impact;
    return badge;
}
function uniqueCallers(key) {
    const seen = new Set();
    for (const entry of entries) {
        for (const caller of list(entry[key]))
            seen.add(idOf(caller));
    }
    seen.delete("");
    return seen.size;
}
function renderImpact(data, commit) {
    const strip = byId("drawer-impact-strip");
    if (!strip)
        return;
    strip.replaceChildren();
    if (gitCommit)
        strip.append(impactPill("Git commit", "pill-git", "git"));
    if (commit.agent_id || commit.agent || commit.host)
        strip.append(agentPill(commit));
    const branch = data.branch || branchFor(commit);
    if (branch)
        strip.append(pill(branch, "pill-branch"));
    const summary = data.impact_summary || data.impact || {};
    const counts = new Map();
    for (const entry of entries)
        counts.set(category(entry), (counts.get(category(entry)) || 0) + 1);
    const add = (count, label, impact) => {
        if ((count ?? 0) > 0)
            strip.append(impactPill(label, "impact-pill", impact));
    };
    add(counts.get("api"), (counts.get("api") || 0) + " Public API", "api");
    add(counts.get("contract"), (counts.get("contract") || 0) + " Internal Contract", "contract");
    const adapted = uniqueCallers("adapted_callers");
    const untouched = uniqueCallers("unchanged_callers") || uniqueCallers("untouched_callers");
    add(adapted, "✓ " + adapted + " Callers Adapted", "adapted");
    add(untouched, untouched + " Untouched Callers", "untouched");
    if (!adapted && !untouched) {
        const legacy = new Set(entries.flatMap(entry => list(entry.callers).map(idOf)));
        const impacted = summary.callers_impacted ?? legacy.size;
        add(impacted, impacted + " callers impacted", "callers");
    }
    const splits = list(refactors.file_splits || refactors.splits).length;
    const merges = list(refactors.file_merges || refactors.merges).length;
    const moves = entries.filter(entry => moveKindOf(entry)).length;
    const parts = [];
    if (splits)
        parts.push(pluralize(splits, "split"));
    if (merges)
        parts.push(pluralize(merges, "merge"));
    if (moves)
        parts.push(pluralize(moves, "move"));
    add(parts.length, parts.join(" · "), "moves");
    add(counts.get("ui"), (counts.get("ui") || 0) + " UI", "ui");
    add(counts.get("logic"), (counts.get("logic") || 0) + " Logic", "logic");
    add(counts.get("tests"), (counts.get("tests") || 0) + " Tests", "tests");
    add(counts.get("chores"), (counts.get("chores") || 0) + " Chores", "chores");
    const status = { added: 0, modified: 0, deleted: 0 };
    for (const entry of entries) {
        if (category(entry) !== "chores")
            status[statusFor(entry)]++;
    }
    const added = summary.symbols_added ?? status.added;
    const modified = summary.symbols_modified ?? status.modified;
    const deleted = summary.symbols_removed ?? status.deleted;
    strip.append(pill("+" + added + " added · ~" + modified + " mod · -" + deleted + " del", "pill-count mono"));
    if ((summary.mvcc_clean ?? data.mvcc_clean) === true)
        strip.append(impactPill("✓ MVCC clean", "pill-ok", "clean"));
    const downstream = byId("outline-downstream");
    if (!downstream)
        return;
    const verified = summary.callers_verified ?? data.callers_verified;
    const broken = summary.broken_refs ?? data.broken_refs;
    const labels = [];
    if (verified != null)
        labels.push(verified + " callers verified");
    if (broken != null)
        labels.push(broken + " broken refs");
    downstream.textContent = labels.join(" / ");
    downstream.hidden = labels.length === 0;
}
// The single entry point for opening a commit from the graph, the feed or the stepper. A Git-sourced
// entry (Git log) has no SACE commit, so it loads through the Git diff endpoint; the full commit
// metadata travels with the request so entries outside the feed keep their message and parents.
function openEntry(commit) {
    if (isGitEntry(commit)) {
        void openGitCommit((currentRepo() || repo)?.repo_id, commit.sha || commit.commit_id, commit);
        return;
    }
    void openSaceCommit(commit);
}
function updateStepper() {
    const index = commits.findIndex(commit => commit.commit_id === selected);
    for (const [id, offset] of [["drawer-prev", -1], ["drawer-next", 1]]) {
        const button = byId(id);
        if (!button)
            continue;
        const target = index < 0 ? undefined : commits[index + offset];
        button.disabled = !target;
        button.onclick = target ? () => openEntry(target) : null;
    }
}
function renderHeading(message, fallback) {
    const [headline, notes] = messageParts(message, fallback);
    const heading = byId("drawer-headline");
    if (heading) {
        heading.textContent = headline;
        heading.title = headline;
    }
    const toggle = byId("drawer-notes-toggle");
    const panel = byId("drawer-notes-body");
    if (!toggle)
        return;
    toggle.hidden = !notes || !panel;
    toggle.textContent = "Show notes ▾";
    toggle.setAttribute("aria-expanded", "false");
    if (!panel)
        return;
    panel.textContent = notes;
    panel.hidden = true;
    toggle.onclick = () => {
        panel.hidden = !panel.hidden;
        toggle.textContent = panel.hidden ? "Show notes ▾" : "Hide notes ▴";
        toggle.setAttribute("aria-expanded", String(!panel.hidden));
    };
}
function closeInspector() {
    const wrap = byId("inspector-drawer");
    if (!wrap || wrap.hidden)
        return;
    inflight?.abort();
    wrap.hidden = true;
    const previous = selected;
    selected = "";
    gitCommit = null;
    markFeed();
    updateStepper();
    if (returnFocus?.isConnected)
        returnFocus.focus({ preventScroll: true });
    else
        focusFeedRow(previous);
    returnFocus = null;
}
function ensureViewToggle() {
    if (byId("diff-group-file"))
        return;
    const toolbar = byId("diff-mode-unified")?.closest(".drawer-toolbar");
    if (!toolbar)
        return;
    const group = elem("div", "segmented view-toggle");
    group.setAttribute("role", "group");
    group.setAttribute("aria-label", "Group changes");
    for (const [value, label] of [["file", "By File"], ["impact", "By Impact"]]) {
        const button = elem("button", "", label);
        button.id = "diff-group-" + value;
        button.type = "button";
        group.append(button);
    }
    toolbar.prepend(group);
}
function setPressed(button, active) {
    button.setAttribute("aria-pressed", String(active));
    button.classList.toggle("active", active);
}
function bindControls() {
    for (const id of ["commit-backdrop", "drawer-back", "drawer-close"])
        bind(id, closeInspector);
    ensureViewToggle();
    const drawer = byId("commit-drawer");
    const wrapButton = byId("diff-wrap-btn");
    if (drawer && wrapButton) {
        wrapButton.onclick = () => {
            const wrap = drawer.dataset.wrap !== "true";
            drawer.dataset.wrap = String(wrap);
            wrapButton.setAttribute("aria-pressed", String(wrap));
        };
    }
    for (const value of ["unified", "split"]) {
        const button = byId("diff-mode-" + value);
        if (!button)
            continue;
        setPressed(button, diffMode === value);
        button.onclick = () => {
            diffMode = value;
            bindControls();
            if (!loading && entries.length)
                renderSymbols();
        };
    }
    for (const value of ["file", "impact"]) {
        const button = byId("diff-group-" + value);
        if (!button)
            continue;
        setPressed(button, grouping === value);
        button.onclick = () => {
            grouping = value;
            bindControls();
            if (!loading && entries.length)
                renderSymbols();
        };
    }
}
async function loadInspector(path, fallbackPath, commit, title, repoOverride) {
    const wrap = byId("inspector-drawer");
    const stage = byId("diff-stage");
    if (!wrap || !stage)
        return;
    if (wrap.hidden)
        returnFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    wrap.hidden = false;
    inflight?.abort();
    const controller = new AbortController();
    inflight = controller;
    entries = [];
    refactors = {};
    rowCache = new Map();
    truncated = false;
    filter = "all";
    renderSymbols();
    for (const [key] of FILTERS)
        bind("outline-filter-" + key, null);
    loading = true;
    renderHeading(commit.message, title);
    const sha = byId("drawer-sha");
    const parentAge = byId("drawer-parent-age");
    if (sha)
        sha.textContent = commit.commit_id?.slice(0, 8) || "";
    if (parentAge) {
        const parents = (commit.parents || []).map(parent => String(parent).slice(0, 8)).join(" + ");
        parentAge.textContent = [parents, commit.timestamp_ms && age(commit.timestamp_ms)]
            .filter(Boolean).join(" · ");
    }
    byId("drawer-impact-strip")?.replaceChildren();
    const downstream = byId("outline-downstream");
    if (downstream)
        downstream.hidden = true;
    stage.replaceChildren(elem("p", "diff-note", "Loading symbol diff…"));
    markFeed();
    updateStepper();
    bindControls();
    byId("drawer-close")?.focus({ preventScroll: true });
    try {
        const repoId = repoOverride || (currentRepo() || repo)?.repo_id;
        if (!repoId)
            throw new Error("No repository selected");
        const base = "/v1/repos/" + encodeURIComponent(repoId);
        const options = {
            headers: authHeaders(), signal: controller.signal, cache: "no-store", redirect: "error",
        };
        let response = await fetch(base + path, options);
        const mime = response.headers.get("content-type") || "";
        if (fallbackPath && (response.status === 404 || (response.ok && !mime.includes("json")))) {
            response = await fetch(base + fallbackPath, options);
        }
        if (!response.ok)
            throw new Error("Diff request failed");
        const payload = await response.json();
        if (controller.signal.aborted)
            return;
        const data = payload.result || payload;
        refactors = data.refactors || {};
        entries = prepare(data);
        truncated = !!data.truncated;
        renderHeading(data.message || data.summary || commit.message, title);
        renderImpact(data, { ...commit, ...data });
        renderSymbols();
    }
    catch {
        if (!controller.signal.aborted)
            stage.replaceChildren(elem("p", "diff-note", "Could not load this diff."));
    }
    finally {
        if (inflight === controller)
            loading = false;
    }
}
function openSaceCommit(entry) {
    const commitId = entry.commit_id;
    selected = commitId;
    gitCommit = null;
    const known = commits.find(item => item.commit_id === commitId);
    const commit = { ...known, ...entry };
    const id = encodeURIComponent(commitId);
    return loadInspector("/commits/" + id + "/diff", "/diff?commit=" + id, commit, "Commit " + commitId.slice(0, 8));
}
function openBranchDiff(branchName) {
    selected = "";
    gitCommit = null;
    const branch = repo?.branches?.find(item => item.name === branchName);
    const commit = { branch: branchName, agent_id: branch?.last_agent_id };
    return loadInspector("/branches/diff?branch=" + encodeURIComponent(branchName) + "&base=main", null, commit, branchName + " vs main");
}
function openGitCommit(repoId, sha, meta = {}) {
    const id = String(sha || "");
    if (!id)
        return Promise.resolve();
    // Keep the row selected so the stepper can walk on across SACE and Git history.
    selected = id;
    const targetRepo = repoId || (currentRepo() || repo)?.repo_id;
    gitCommit = { repoId: targetRepo, sha: id };
    const stamp = meta.timestamp_ms ?? (Number(meta.timestamp) < 1e12 ? Number(meta.timestamp) * 1000 : meta.timestamp);
    const commit = {
        commit_id: id, message: meta.message || meta.subject || meta.summary || "", parents: meta.parents ?? [],
        timestamp_ms: typeof stamp === "number" && Number.isFinite(stamp) ? stamp : undefined,
        agent: meta.author || meta.author_name || meta.agent_id,
    };
    return loadInspector("/git/commits/" + encodeURIComponent(id) + "/diff", null, commit, "Git commit " + id.slice(0, 8), targetRepo);
}
function initInspector() {
    document.addEventListener("keydown", event => {
        const wrap = byId("inspector-drawer");
        if (event.key === "Escape" && wrap && !wrap.hidden) {
            event.preventDefault();
            closeInspector();
        }
    });
}

// ---- graph.ts
const svgNS = "http://www.w3.org/2000/svg";
const LANE_H = 78;
const PINNED_H = 64;
const STEP_X = 64;
const GIT_STEP_X = 30;
const START_X = 30;
const END_PAD = 96;
const BRIDGE_GAP = 36;
const PAGE_SIZE = 100;
const WIDEN_MAX = 500;
const MAX_SIDE_LANES = 6;
const PILL_H = 14;
const RECENT_MS = 24 * 60 * 60 * 1000;
const FOLLOW_SLACK_PX = 24;
const SOURCES = [["combined", "Combined"], ["sace", "SACE only"], ["git", "Git log"]];
const TIME_MS_KEYS = ["timestamp_ms", "committed_at_ms", "author_time_ms", "time_ms"];
const TIME_KEYS = ["timestamp", "time", "committed_at", "author_time", "date"];
const motion = window.matchMedia("(prefers-reduced-motion: reduce)");
const pending = new Map();
const histories = new Map();
let graphMode = "active";
let source = "combined";
let showMerged = true;
let historyVersion = 0;
let anchorRight = false;
// followLatest keeps the viewport pinned to the newest (rightmost) commits until the user scrolls away.
let followLatest = true;
// Scroll events before this timestamp come from our own scrolls and must not pause following.
let programmaticScrollUntil = 0;
let pinFrame = 0;
let graphRepo;
let currentLayout;
let currentSignature;
let wired = false;
let feedMore;
function html(tag, className, label) {
    const node = document.createElement(tag);
    node.className = className;
    node.textContent = label ?? "";
    return node;
}
function svg(tag, attributes) {
    const node = document.createElementNS(svgNS, tag);
    for (const [key, value] of Object.entries(attributes))
        node.setAttribute(key, String(value));
    return node;
}
function svgById(id) {
    const node = document.getElementById(id);
    return node instanceof SVGSVGElement ? node : null;
}
function shortSha(id) {
    return String(id || "").slice(0, 8);
}
function fmtCount(value) {
    return intFmt.format(value);
}
function ageLabel(timestamp, now = Date.now()) {
    if (!timestamp)
        return "";
    const minutes = Math.floor(Math.max(0, now - timestamp) / 60000);
    if (minutes < 1)
        return "Now";
    if (minutes < 60)
        return minutes + "m ago";
    const hours = Math.floor(minutes / 60);
    return hours < 24 ? hours + "h ago" : Math.floor(hours / 24) + "d ago";
}
function isRecord(value) {
    return typeof value === "object" && value !== null && !Array.isArray(value);
}
// ---- Full-history pagination (SACE log + Git log) -------------------------------------
function emptyPage() {
    return { commits: new Map(), cursor: null, done: false, loading: false,
        unavailable: false, failed: false, total: null, widen: false, requested: false };
}
function historyFor(repoId) {
    let history = histories.get(repoId);
    if (!history) {
        history = { sace: { ...emptyPage(), merged: new Map() }, git: { ...emptyPage(), branches: new Map(), defaultBranch: null } };
        histories.set(repoId, history);
    }
    return history;
}
function payloadOf(body) {
    if (Array.isArray(body))
        return { commits: body };
    if (!isRecord(body))
        return {};
    const page = body;
    const result = page.result;
    if (Array.isArray(result))
        return { ...page, commits: result };
    return isRecord(result) ? { ...page, ...result } : page;
}
function normalizeSace(value) {
    const raw = isRecord(value) ? value : null;
    const id = raw?.commit_id || raw?.id;
    if (!raw || !id)
        return null;
    const parents = Array.isArray(raw.parents) ? raw.parents.filter(Boolean) : [];
    const written = typeof raw.written_symbols === "number" ? raw.written_symbols
        : Array.isArray(raw.written_symbols) ? raw.written_symbols.length : 0;
    const commit = { ...raw, commit_id: id, parents, changed_symbols: raw.changed_symbols ?? written,
        is_merge: raw.is_merge ?? parents.length > 1 };
    if (raw.timestamp_ms == null)
        delete commit.timestamp_ms;
    return commit;
}
function gitTime(raw) {
    for (const key of TIME_MS_KEYS) {
        const value = raw[key];
        if (typeof value === "number" && Number.isFinite(value))
            return value;
    }
    for (const key of TIME_KEYS) {
        const value = raw[key];
        if (typeof value === "number" && Number.isFinite(value))
            return value < 1e12 ? value * 1000 : value;
        if (typeof value === "string") {
            const parsed = Date.parse(value);
            if (Number.isFinite(parsed))
                return parsed;
        }
    }
    return undefined;
}
function refName(ref) {
    return String(typeof ref === "string" ? ref : ref?.name || "")
        .replace(/^HEAD -> /, "").replace(/^refs\/(heads|remotes)\//, "").trim();
}
function refNames(raw) {
    return [...(raw.refs || []), ...(raw.branches || []), ...(raw.ref ? [raw.ref] : [])]
        .map(refName).filter(name => name && name !== "HEAD" && !name.startsWith("tag:"));
}
function normalizeGit(value) {
    const raw = isRecord(value) ? value : null;
    const sha = raw?.sha || raw?.oid || raw?.commit_id || raw?.id || raw?.hash;
    if (!raw || !sha)
        return null;
    const parents = (raw.parents || raw.parent_shas || raw.parent_ids || [])
        .map(parent => typeof parent === "string" ? parent : parent?.sha || parent?.id)
        .filter((parent) => !!parent);
    const author = raw.author_name || (typeof raw.author === "string" ? raw.author : raw.author?.name)
        || raw.committer_name || "git";
    const files = raw.files_changed ?? raw.changed_files;
    const commit = {
        commit_id: sha, sha, parents, git: true, kind: "git", agent_id: author, author,
        message: raw.message || raw.summary || raw.subject || "",
        changed_symbols: Number(files) || 0, refs: refNames(raw), is_merge: parents.length > 1
    };
    const timestamp = gitTime(raw);
    if (timestamp !== undefined)
        commit.timestamp_ms = timestamp;
    if (files !== undefined)
        commit.files_changed = files;
    return commit;
}
async function requestJson(url) {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), 15000);
    try {
        const response = await fetch(url, {
            headers: { ...authHeaders(), Accept: "application/json" },
            signal: controller.signal, cache: "no-store", redirect: "error"
        });
        let body = null;
        try {
            body = await response.json();
        }
        catch {
            body = null;
        }
        return { status: response.status, ok: response.ok, body };
    }
    finally {
        clearTimeout(timer);
    }
}
function pageUrl(repoId, kind, state) {
    const base = "/v1/repos/" + encodeURIComponent(repoId) + (kind === "git" ? "/git/commits" : "/commits");
    const params = new URLSearchParams();
    if (state.widen) {
        // Older servers reject `cursor`; re-read a longer window instead.
        params.set("limit", String(Math.min(WIDEN_MAX, state.commits.size + PAGE_SIZE)));
    }
    else {
        params.set("limit", String(PAGE_SIZE));
        // `include_merged` selects the full SACE DAG view (total_commits, next_cursor, has_more,
        // merged_branches); without it the server answers with the legacy `log_commits` reply.
        if (kind === "sace")
            params.set("include_merged", "true");
        if (state.cursor)
            params.set("cursor", state.cursor);
    }
    return base + "?" + params;
}
function absorbGitRefs(state, data, added) {
    const branches = data.branches;
    const entries = Array.isArray(branches)
        ? branches.map(branch => [refName(branch),
            typeof branch === "object" && branch ? branch.sha || branch.commit_id || branch.target || branch.oid : undefined])
        : branches && typeof branches === "object" ? Object.entries(branches) : [];
    for (const [name, sha] of entries) {
        if (name && sha && !state.branches.has(name))
            state.branches.set(name, String(sha));
    }
    for (const commit of added) {
        for (const name of commit.refs || [])
            if (!state.branches.has(name))
                state.branches.set(name, commit.commit_id);
    }
    const head = data.default_branch || data.head_branch || data.head;
    if (typeof head === "string" && head && !state.defaultBranch)
        state.defaultBranch = refName(head);
}
// `merged_branches` of the DAG view: branches merged into main whose ref is gone.
function absorbMerged(state, data) {
    for (const merged of Array.isArray(data.merged_branches) ? data.merged_branches : []) {
        const name = merged?.name || merged?.branch;
        if (name && state.merged && !state.merged.has(name))
            state.merged.set(name, merged);
    }
}
function absorb(state, kind, body) {
    const data = payloadOf(body);
    if (data.has_git === false) {
        state.unavailable = true;
        state.noGit = true;
        return;
    }
    const list = Array.isArray(data.commits) ? data.commits : Array.isArray(data.items) ? data.items : [];
    const before = state.commits.size;
    const added = [];
    for (const raw of list) {
        const commit = kind === "git" ? normalizeGit(raw) : normalizeSace(raw);
        if (!commit || state.commits.has(commit.commit_id))
            continue;
        state.commits.set(commit.commit_id, commit);
        added.push(commit);
    }
    if ("branches" in state)
        absorbGitRefs(state, data, added);
    else
        absorbMerged(state, data);
    const total = data.total ?? data.total_count ?? data.total_commits;
    if (typeof total === "number" && Number.isFinite(total))
        state.total = total;
    const next = data.next_cursor ?? data.cursor ?? null;
    const more = data.has_more ?? data.truncated ?? next != null;
    if (!more || !list.length || (!added.length && before > 0))
        state.done = true;
    else if (next != null)
        state.cursor = String(next);
    else if (kind === "git")
        state.cursor = list.length ? added.at(-1)?.commit_id ?? null : null;
    else
        state.widen = true;
    if (state.widen && state.commits.size >= WIDEN_MAX)
        state.done = true;
    if (state.total != null && state.commits.size >= state.total)
        state.done = true;
}
async function loadPage(repoId, kind) {
    if (!repoId)
        return;
    const state = historyFor(repoId)[kind];
    if (state.loading || state.done || state.unavailable)
        return;
    state.loading = true;
    state.failed = false;
    state.requested = true;
    refreshHistoryUi();
    try {
        let reply = await requestJson(pageUrl(repoId, kind, state));
        if (reply.status === 400 && !state.widen && kind === "sace") {
            state.widen = true;
            reply = await requestJson(pageUrl(repoId, kind, state));
        }
        if ([404, 405, 501].includes(reply.status))
            state.unavailable = true;
        else if (reply.ok)
            absorb(state, kind, reply.body);
        else if (reply.status === 400 && state.widen)
            state.done = true;
        else
            state.failed = true;
    }
    catch {
        state.failed = true;
    }
    finally {
        state.loading = false;
        historyVersion++;
        if (repoId === graphRepo?.repo_id) {
            anchorRight = true;
            rerender();
        }
    }
}
function kindsFor(repo) {
    const state = historyFor(repo.repo_id);
    if (source === "sace")
        return ["sace"];
    if (source === "git")
        return state.git.unavailable && !state.git.commits.size ? ["sace"] : ["git"];
    return ["sace", "git"];
}
function ensureHistory(repo) {
    const state = historyFor(repo.repo_id);
    for (const kind of kindsFor(repo)) {
        if (!state[kind].requested)
            void loadPage(repo.repo_id, kind);
    }
}
function loadOlder() {
    const repo = graphRepo;
    if (!repo)
        return;
    for (const kind of kindsFor(repo))
        void loadPage(repo.repo_id, kind);
}
function historyCommits(repo) {
    const state = historyFor(repo.repo_id);
    const gitReady = state.git.commits.size > 0;
    const gitMode = source === "git" && gitReady;
    const sace = new Map();
    if (!gitMode) {
        for (const commit of state.sace.commits.values())
            sace.set(commit.commit_id, commit);
        for (const commit of repo.recent_commits || []) {
            if (commit?.commit_id)
                sace.set(commit.commit_id, { ...sace.get(commit.commit_id), ...commit });
        }
    }
    const git = gitMode || (source === "combined" && gitReady) ? Array.from(state.git.commits.values()) : [];
    return { gitMode, sace: Array.from(sace.values()), git };
}
function historyStats(repo) {
    const state = historyFor(repo.repo_id);
    const { gitMode, sace, git } = historyCommits(repo);
    const kinds = gitMode ? ["git"] : source === "combined" ? ["sace", "git"] : ["sace"];
    const stats = { loaded: 0, total: 0, exact: true, more: false, loading: false, failed: false, gitMode };
    for (const kind of kinds) {
        const page = state[kind];
        const loaded = kind === "git" ? git.length : sace.length;
        stats.loading ||= page.loading;
        stats.failed ||= page.failed;
        if (kind === "git" && !loaded)
            continue;
        const canMore = !page.done && !page.unavailable;
        stats.loaded += loaded;
        stats.more ||= canMore;
        if (page.total != null)
            stats.total += Math.max(page.total, loaded);
        else {
            stats.total += loaded;
            if (canMore)
                stats.exact = false;
        }
    }
    return stats;
}
// ---- Layout -----------------------------------------------------------------------------
function ancestry(commits, start, firstParentOnly) {
    const seen = new Set();
    const queue = [start];
    while (queue.length) {
        const id = queue.pop();
        if (!id || seen.has(id))
            continue;
        seen.add(id);
        const parents = commits.get(id)?.parents || [];
        queue.push(...(firstParentOnly ? parents.slice(0, 1) : parents));
    }
    return seen;
}
function topoOrder(list) {
    const byCommit = new Map(list.map(commit => [commit.commit_id, commit]));
    const ordered = [];
    const visited = new Set();
    const oldestFirst = list.slice().sort((left, right) => (left.timestamp_ms || 0) - (right.timestamp_ms || 0));
    for (const start of oldestFirst) {
        if (visited.has(start.commit_id))
            continue;
        visited.add(start.commit_id);
        const stack = [{ commit: start, next: 0 }];
        for (let frame = stack.at(-1); frame; frame = stack.at(-1)) {
            const parents = frame.commit.parents || [];
            if (frame.next < parents.length) {
                const parentId = parents[frame.next++];
                const next = parentId === undefined ? undefined : byCommit.get(parentId);
                if (next && !visited.has(next.commit_id)) {
                    visited.add(next.commit_id);
                    stack.push({ commit: next, next: 0 });
                }
            }
            else {
                ordered.push(frame.commit);
                stack.pop();
            }
        }
    }
    return ordered;
}
function mergeSourceName(commit) {
    const message = String(commit.message || "");
    const match = /Merge (?:remote-tracking )?branch(?:es)? '([^']+)'/.exec(message)
        || /Merge pull request \S+ from (\S+)/.exec(message)
        || /^Merge (\S+) into /.exec(message);
    return match?.[1] ? match[1].replace(/^origin\//, "").replace(/['".,]+$/, "") : "";
}
function saceBranches(repo) {
    const branches = (repo.branches || []).slice();
    const names = new Set(branches.map(branch => branch.name));
    const pageMerged = historyFor(repo.repo_id).sace.merged?.values() || [];
    for (const merged of [...(repo.merged_branches || []), ...pageMerged]) {
        const name = merged?.name || merged?.branch;
        const commitId = merged?.commit_id || merged?.source_tip || merged?.tip || merged?.head_commit_id;
        if (!name || !commitId || names.has(name))
            continue;
        names.add(name);
        branches.push({ ...merged, name, commit_id: commitId, merged: true,
            merged_into: merged.merged_into || merged.target_branch || merged.into || "main" });
    }
    return branches;
}
/** The repo's resolved `[bridges.git]` target from `/v1/status` (issue 194); empty strings when the
 *  server reports none, so no remote or branch name is ever assumed. */
function gitTarget(repo) {
    const sync = repo?.git_sync;
    const remote = sync?.remote || "";
    const branch = sync?.branch || "";
    return { remote, branch, trackingRef: sync?.tracking_ref || "", remoteRef: remote && branch ? remote + "/" + branch : "" };
}
function gitBranches(repo, history) {
    const state = historyFor(repo.repo_id).git;
    const branches = Array.from(state.branches, ([name, commitId]) => ({ name, commit_id: commitId, git: true }));
    const names = new Set(branches.map(branch => branch.name));
    const target = gitTarget(repo);
    const mainName = [state.defaultBranch, target.branch, target.remoteRef, "main", "master"]
        .find((name) => !!name && names.has(name)) || state.defaultBranch || "main";
    if (!names.has(mainName)) {
        const head = { name: mainName, git: true };
        const commitId = history[0]?.commit_id;
        if (commitId)
            head.commit_id = commitId;
        branches.unshift(head);
    }
    return { branches, mainName };
}
function firstParent(commits, id) {
    return commits.get(id)?.parents?.[0];
}
function mainAheadOfGit(repo, commits, mainHead, trackingHead, mainAncestors) {
    const reported = repo.git_sync?.ahead;
    if (reported != null)
        return reported;
    if (!mainHead || !trackingHead)
        return null;
    if (mainHead === trackingHead)
        return 0;
    const trackingAncestors = ancestry(commits, trackingHead, false);
    let ahead = 0;
    for (const id of trackingAncestors)
        if (!commits.has(id))
            return null;
    for (const id of mainAncestors) {
        if (!commits.has(id))
            return null;
        if (!trackingAncestors.has(id))
            ahead++;
    }
    return ahead;
}
function buildLayout(repo, viewportWidth, query) {
    const matches = (branch) => !query || branch.name.toLowerCase().includes(query)
        || [branch.commit_id, branch.sha, branch.oid, branch.target].some(id => id?.toLowerCase().startsWith(query));
    const { gitMode, sace, git } = historyCommits(repo);
    const history = gitMode ? git : sace;
    const commits = new Map(history.map(commit => [commit.commit_id, commit]));
    const { branches, mainName } = gitMode ? gitBranches(repo, history) : { branches: saceBranches(repo), mainName: "main" };
    const fallbackHead = gitMode ? history[0]?.commit_id : repo.last_commit?.commit_id;
    const main = branches.find(branch => branch.name === mainName)
        || { name: mainName, ...(fallbackHead ? { commit_id: fallbackHead } : {}), git: gitMode };
    const pinGit = source === "combined";
    const target = gitTarget(repo);
    const tracking = (target.trackingRef ? branches.find(branch => branch.name === target.trackingRef) : undefined)
        || branches.find(branch => isGitTracking(branch, repo));
    const others = branches.filter(branch => branch.name !== main.name && !(pinGit && isGitTracking(branch, repo)));
    const gitRefs = historyFor(repo.repo_id).git.branches;
    const originSha = (target.remoteRef ? gitRefs.get(target.remoteRef) : undefined)
        || (target.trackingRef ? gitRefs.get(target.trackingRef) : undefined) || repo.git_sync?.last_synced_git_sha;
    const gitCommits = new Map(git.map(commit => [commit.commit_id, commit]));
    const originHistory = ancestry(gitCommits, originSha ?? undefined, false);
    const zoneCommits = pinGit ? git.filter(commit => originHistory.has(commit.commit_id) && !commits.has(commit.commit_id)) : [];
    const origin = { name: tracking?.name || target.trackingRef || target.remoteRef || "Git", git: true,
        ...(originSha || tracking?.commit_id ? { commit_id: originSha || tracking?.commit_id } : {}) };
    const gitLane = pinGit && matches(origin) ? {
        branch: origin,
        color: "var(--sace-accent-secondary)", merged: false, mergedInto: null, y: 0
    } : null;
    const now = serverNow();
    const mainAncestors = ancestry(commits, main.commit_id, false);
    const mainLine = ancestry(commits, main.commit_id, true);
    const isMerged = (branch) => Boolean(branch.merged || branch.merged_into)
        || (Boolean(branch.commit_id) && branch.commit_id !== main.commit_id
            && mainAncestors.has(branch.commit_id ?? "") && !mainLine.has(branch.commit_id ?? ""));
    const active = gitMode ? others.slice() : others.filter(branch => {
        const timestamp = branch.last_commit_ms ?? commits.get(branch.commit_id ?? "")?.timestamp_ms;
        return timestamp ? now - timestamp <= RECENT_MS : commits.has(branch.commit_id ?? "");
    });
    let visible = gitMode || graphMode === "all" ? others.slice() : others.filter(branch => active.includes(branch)
        || (showMerged && isMerged(branch)));
    if (!showMerged)
        visible = visible.filter(branch => !isMerged(branch));
    if (query)
        visible = others.filter(matches);
    const newestVisible = new Map();
    for (const branch of visible) {
        let id = branch.commit_id;
        const seen = new Set();
        for (let commit = id ? commits.get(id) : undefined; id && commit && !seen.has(id); commit = id ? commits.get(id) : undefined) {
            seen.add(id);
            const timestamp = Math.max(newestVisible.get(branch.name) ?? 0, commit.timestamp_ms ?? 0);
            newestVisible.set(branch.name, timestamp);
            id = commit.parents?.[0];
        }
    }
    visible.sort((left, right) => Number(isGitTracking(left, repo) && !gitMode) - Number(isGitTracking(right, repo) && !gitMode)
        || Number(newestVisible.has(right.name)) - Number(newestVisible.has(left.name))
        || (newestVisible.get(right.name) ?? 0) - (newestVisible.get(left.name) ?? 0)
        || (right.last_commit_ms ?? 0) - (left.last_commit_ms ?? 0)
        || left.name.localeCompare(right.name));
    const colors = new Map(others.map((branch, index) => [branch.name, (index % 4) + 1]));
    const laneFor = (branch) => ({
        branch,
        merged: branch !== main && isMerged(branch),
        mergedInto: branch.merged_into || (mainAncestors.has(branch.commit_id ?? "") ? main.name : null),
        color: "var(--lane-" + (colors.get(branch.name) ?? 0) + ")",
        y: 0
    });
    const named = [main, ...visible].map(laneFor);
    const mainLane = named[0] ?? laneFor(main);
    // Walk first parents from each ref, reserving main's ancestry and assigning shared commits once.
    const owners = new Map();
    const claim = (start, lane, stop) => {
        let id = start;
        while (id && commits.has(id) && !owners.has(id) && !stop.has(id)) {
            owners.set(id, lane);
            id = firstParent(commits, id);
        }
    };
    const none = new Set();
    for (const lane of named)
        claim(lane.branch.commit_id, lane, none);
    const hidden = new Set();
    const hideChain = (start) => {
        let id = start;
        while (id && commits.has(id) && !owners.has(id) && !hidden.has(id)) {
            hidden.add(id);
            id = firstParent(commits, id);
        }
    };
    for (const branch of branches) {
        if (branch.name === main.name || visible.includes(branch))
            continue;
        hideChain(branch.commit_id);
    }
    // Second-parent chains nobody owns are merged-away branches: give them their own lane.
    const side = [];
    const newestFirst = history.slice().sort((left, right) => (right.timestamp_ms || 0) - (left.timestamp_ms || 0));
    for (const commit of query ? [] : newestFirst) {
        const parents = commit.parents || [];
        if (parents.length < 2 || hidden.has(commit.commit_id))
            continue;
        for (const parentId of parents.slice(1)) {
            if (!commits.has(parentId) || owners.has(parentId) || hidden.has(parentId))
                continue;
            if (!showMerged) {
                hideChain(parentId);
                continue;
            }
            if (side.length >= MAX_SIDE_LANES)
                continue;
            const into = owners.get(commit.commit_id)?.branch.name || main.name;
            const lane = {
                branch: { name: mergeSourceName(commit) || "merged-" + shortSha(parentId), commit_id: parentId,
                    merged: true, synthetic: true, merged_into: into, git: gitMode },
                merged: true,
                mergedInto: into,
                color: "var(--lane-" + (((others.length + side.length) % 4) + 1) + ")",
                y: 0
            };
            side.push(lane);
            claim(parentId, lane, hidden);
        }
    }
    const trackingLanes = gitMode ? [] : named.slice(1).filter(lane => isGitTracking(lane.branch, repo));
    const pinned = [gitLane, matches(main) ? mainLane : null].filter((lane) => lane !== null);
    const pinnedHeight = pinned.length * PINNED_H;
    const lanes = [...pinned, ...named.slice(1).filter(lane => !trackingLanes.includes(lane)), ...side, ...trackingLanes];
    lanes.forEach((lane, index) => {
        lane.y = index < pinned.length
            ? PINNED_H * (index + 0.5)
            : pinnedHeight + LANE_H * (index - pinned.length + 0.5);
    });
    // Ensure parents appear to the left even if commit clocks disagree.
    const displayed = new Set(lanes);
    const shown = topoOrder(history).filter(commit => !hidden.has(commit.commit_id)
        && (!query || displayed.has(owners.get(commit.commit_id) || mainLane)));
    const zoneShown = gitLane ? topoOrder(zoneCommits) : [];
    const lastGitX = START_X + Math.max(0, zoneShown.length - 1) * GIT_STEP_X;
    const bridgeX = zoneShown.length ? lastGitX + BRIDGE_GAP : 0;
    const startX = zoneShown.length ? bridgeX + BRIDGE_GAP + 12 : START_X;
    const columns = Math.max(1, shown.length - 1);
    const step = Math.max(STEP_X, (viewportWidth - startX - END_PAD) / columns);
    const zoneNodes = gitLane ? zoneShown.map((commit, index) => ({
        commit, lane: gitLane, x: START_X + index * GIT_STEP_X, git: true
    })) : [];
    const saceNodes = shown.map((commit, index) => ({
        commit,
        lane: owners.get(commit.commit_id) || mainLane,
        x: startX + index * step,
        git: gitMode
    }));
    const nodes = [...zoneNodes, ...saceNodes];
    const points = new Map(nodes.map(node => [node.commit.commit_id, node]));
    let zone = null;
    if (gitLane && zoneNodes.length) {
        const syncSha = repo.git_sync?.last_synced_git_sha;
        const syncNode = syncSha ? zoneNodes.find(node => node.commit.commit_id === syncSha) : undefined;
        const mainNodes = saceNodes.filter(node => node.lane === mainLane);
        const saceNode = mainNodes.find(node => /sync/i.test(node.commit.agent_id || ""))
            || mainNodes[0] || saceNodes[0] || null;
        zone = { bridgeX, count: zoneNodes.length, lane: gitLane, syncNode, saceNode };
    }
    return {
        activeCount: active.length + 1,
        allCount: others.length + 1,
        gitMode,
        height: Math.max(1, lanes.length - pinned.length) * LANE_H,
        lanes,
        mainAncestors,
        mainLane,
        mainAhead: gitMode ? null : mainAheadOfGit(repo, commits, main.commit_id, tracking?.commit_id, mainAncestors),
        nodes,
        pinnedHeight,
        now,
        points,
        stubX: zone ? bridgeX : 0,
        zone,
        width: Math.ceil(Math.max(viewportWidth, startX + Math.max(0, shown.length - 1) * step + END_PAD))
    };
}
function isGitTracking(branch, repo) {
    if (!branch)
        return false;
    const tracking = gitTarget(repo).trackingRef;
    return Boolean(branch.is_tracking || (tracking && branch.name === tracking));
}
function renderRails(layout) {
    const pinnedCount = layout.pinnedHeight / PINNED_H;
    byId("graph-viewport")?.style.setProperty("--graph-pinned-height", layout.pinnedHeight + "px");
    const rows = layout.lanes.map(({ branch, color, merged, mergedInto }, index) => {
        const pinned = index < pinnedCount;
        const interactive = !pinned && !branch.synthetic && !layout.gitMode;
        const gitLane = Boolean(branch.git);
        const isGit = gitLane || isGitTracking(branch, graphRepo);
        const row = html(interactive ? "button" : "div", gitLane ? "rail-lane rail-lane-git" : "rail-lane");
        row.style.height = (pinned ? PINNED_H : LANE_H) + "px";
        row.style.setProperty("--lane-color", color);
        const nameWrap = html("span", "rail-name");
        nameWrap.append(html("span", "rail-name-text", branch.name));
        if (isGit)
            nameWrap.append(html("span", "rail-git-badge", "Git"));
        if (merged)
            nameWrap.append(html("span", "rail-merged-badge", "Merged"));
        row.append(nameWrap);
        let subtitle;
        if (pinned && gitLane) {
            subtitle = layout.gitMode ? "Git default branch" : "Remote history";
        }
        else if (pinned) {
            const { mainAhead } = layout;
            const target = gitTarget(graphRepo);
            subtitle = "tracks " + (target.remoteRef || target.trackingRef || "Git");
            if (mainAhead != null) {
                const badge = mainAhead > 0 ? "+" + fmtCount(mainAhead) + " ahead of Git" : "in sync with Git";
                row.append(html("span", "rail-stat rail-sync-badge", badge));
            }
        }
        else {
            if (row instanceof HTMLButtonElement) {
                row.type = "button";
                row.addEventListener("click", () => void openBranchDiff(branch.name));
            }
            const ahead = branch.commits_ahead || 0;
            const added = branch.symbols_added || 0;
            const modified = branch.symbols_modified || 0;
            if (merged) {
                subtitle = "merged → " + (mergedInto || layout.mainLane.branch.name);
                row.append(html("span", "rail-stat", "merged"));
            }
            else if (layout.gitMode) {
                subtitle = "Git branch";
                row.append(html("span", "rail-stat", "branch"));
            }
            else if (isGit) {
                subtitle = "Git remote mirror";
                row.append(html("span", "rail-stat", ahead > 0 ? ahead + " ahead" : "mirror"));
            }
            else {
                subtitle = ahead > 0 ? ahead + " ahead"
                    : layout.mainAncestors.has(branch.commit_id ?? "") ? "up to date" : "active";
                row.append(html("span", "rail-stat", (added || modified) ? "+" + added + " ~" + modified : "—"));
            }
        }
        row.append(html("span", "rail-subtitle", subtitle));
        return row;
    });
    byId("graph-rail-main")?.replaceChildren(...rows.slice(0, pinnedCount));
    byId("graph-rail-lanes")?.replaceChildren(...rows.slice(pinnedCount));
}
function renderAxis(layout) {
    const axis = byId("graph-time-axis");
    const track = html("div", "graph-time-track");
    Object.assign(track.style, { position: "relative", width: layout.width + "px", height: "100%" });
    const ticks = [];
    let previousX = -Infinity;
    let previousLabel = "";
    const nowX = layout.width - 38;
    for (const node of layout.nodes) {
        const label = ageLabel(node.commit.timestamp_ms, layout.now);
        if (!label || label === "Now" || label === previousLabel
            || node.x - previousX < 108 || nowX - node.x < 108)
            continue;
        ticks.push({ x: node.x, label });
        previousX = node.x;
        previousLabel = label;
    }
    ticks.push({ x: nowX, label: "Now" });
    for (const tick of ticks) {
        const label = html("span", "graph-time-label mono", tick.label);
        Object.assign(label.style, { position: "absolute", left: tick.x + "px", top: "50%",
            transform: "translate(-50%, -50%)", whiteSpace: "nowrap" });
        track.append(label);
    }
    axis?.replaceChildren(track);
    return ticks;
}
function inspect(commit) {
    openEntry(commit);
}
function showTooltip(event, node) {
    const tooltip = byId("dag-tooltip");
    const anchor = event.currentTarget;
    if (!tooltip || !(anchor instanceof Element))
        return;
    const commit = node.commit;
    const target = anchor.getBoundingClientRect();
    const hosts = graphRepo?.agent_hosts || {};
    const agent = commit.agent_id ?? "";
    const host = !commit.git && Object.hasOwn(hosts, agent) ? hosts[agent] : null;
    const summary = [commit.git ? "Git" : null, shortSha(commit.commit_id), commit.agent_id, host,
        ageLabel(commit.timestamp_ms)].filter(Boolean).join(" · ");
    const parents = (commit.parents || []).length;
    const detail = commit.git
        ? (commit.files_changed != null ? commit.files_changed + " files changed" : "Git commit")
        : (commit.changed_symbols || 0) + " changed";
    tooltip.replaceChildren(html("div", "tip-head mono", summary), html("div", "tip-msg", commit.message || "No commit message"), html("div", "tip-sub", parents > 1 ? detail + " · merge of " + parents + " parents" : detail));
    tooltip.hidden = false;
    tooltip.style.left = Math.max(8, Math.min(target.left, window.innerWidth - tooltip.offsetWidth - 8)) + "px";
    const below = target.bottom + 8;
    tooltip.style.top = (below + tooltip.offsetHeight > window.innerHeight
        ? Math.max(8, target.top - tooltip.offsetHeight - 8) : below) + "px";
}
function hideTooltip() {
    const tooltip = byId("dag-tooltip");
    if (tooltip)
        tooltip.hidden = true;
}
function mergeInfo(node, layout) {
    const parents = node.commit.parents || [];
    if (parents.length < 2 && !node.commit.is_merge)
        return null;
    const total = Math.max(2, parents.length);
    if (node.git && !layout.gitMode)
        return { kind: "plain", total };
    const { mainLane } = layout;
    if (node.lane === mainLane) {
        return { kind: "main", total, label: "Merged → " + mainLane.branch.name };
    }
    const other = parents[1] === undefined ? undefined : layout.points.get(parents[1]);
    if (other && other.lane !== node.lane)
        return { kind: "cross", total, label: "Cross-merge · " + total + "p" };
    return { kind: "plain", total };
}
function commitMarker(node, y, tips, merge) {
    const { commit, lane, x } = node;
    const marker = svg("g", {
        class: "dag-node" + (node.git ? " dag-node-git" : ""), role: "button", tabindex: "0",
        "aria-label": "Inspect " + (node.git ? "Git" : "SACE") + " commit " + shortSha(commit.commit_id),
        transform: "translate(" + x + " " + y + ")", color: lane.color
    });
    marker.append(svg("circle", { r: 16, fill: "transparent" }));
    if (tips.length) {
        marker.append(svg("circle", { r: 14, class: "dag-tip-halo", fill: "currentColor", opacity: 0.15 }), svg("circle", { r: 10, class: "dag-tip-ring", fill: "none", stroke: "currentColor" }));
    }
    if (node.git) {
        const style = { class: "dag-commit dag-commit-git", stroke: "currentColor" };
        marker.append(merge ? svg("polygon", { ...style, points: "0,-8 8,0 0,8 -8,0" })
            : svg("rect", { ...style, x: -5, y: -5, width: 10, height: 10 }));
    }
    else if (merge) {
        marker.append(svg("circle", { r: 8.5, class: "dag-merge dag-merge-outer", stroke: "currentColor" }), svg("circle", { r: 4, class: "dag-merge-inner", stroke: "currentColor" }));
    }
    else {
        marker.append(svg("circle", { r: 5.5, class: "dag-commit", fill: "currentColor" }));
    }
    if (tips.length) {
        const label = svg("text", { x: 0, y: 26, "text-anchor": "middle", class: "dag-sha", fill: "currentColor" });
        label.textContent = shortSha(commit.commit_id);
        marker.append(label);
    }
    marker.addEventListener("pointerenter", event => showTooltip(event, node));
    marker.addEventListener("pointerleave", hideTooltip);
    marker.addEventListener("focus", event => showTooltip(event, node));
    marker.addEventListener("blur", hideTooltip);
    marker.addEventListener("click", () => inspect(commit));
    marker.addEventListener("keydown", event => {
        if (event.key === "Escape")
            hideTooltip();
        if (event.key !== "Enter" && event.key !== " ")
            return;
        event.preventDefault();
        inspect(commit);
    });
    return marker;
}
function overlaps(box, placed) {
    return placed.some(other => box.x1 < other.x2 + 4 && other.x1 < box.x2 + 4
        && box.y1 < other.y2 + 2 && other.y1 < box.y2 + 2);
}
function mergePill(merge, x, y, isTip, height, placed, color) {
    if (!merge?.label)
        return null;
    const width = Math.round(merge.label.length * 5.8 + 14);
    const candidates = [y - 24, isTip ? y + 42 : y + 24];
    for (const centerY of candidates) {
        const box = { x1: x - width / 2, x2: x + width / 2, y1: centerY - PILL_H / 2, y2: centerY + PILL_H / 2 };
        if (box.y1 < 1 || box.y2 > height - 1 || overlaps(box, placed))
            continue;
        placed.push(box);
        const pill = svg("g", { class: "dag-pill dag-pill-" + merge.kind, "pointer-events": "none",
            transform: "translate(" + x + " " + centerY + ")", color });
        pill.append(svg("rect", { x: -width / 2, y: -PILL_H / 2, width, height: PILL_H, rx: PILL_H / 2, class: "dag-pill-bg" }));
        const text = svg("text", { x: 0, y: 3.4, "text-anchor": "middle", class: "dag-pill-text" });
        text.textContent = merge.label;
        pill.append(text);
        return pill;
    }
    return null;
}
function edgePath(fromX, fromY, x, y, sameLaneMerge) {
    if (sameLaneMerge) {
        const dip = 22;
        return "M " + fromX + " " + fromY + " C " + fromX + " " + (fromY + dip)
            + " " + x + " " + (y + dip) + " " + x + " " + y;
    }
    const midX = (fromX + x) / 2;
    return "M " + fromX + " " + fromY + " C " + midX + " " + fromY
        + " " + midX + " " + y + " " + x + " " + y;
}
function renderGitZone(layout, offset, height, pinned, grid, edges) {
    const zone = layout.zone;
    if (!zone)
        return;
    grid.append(svg("rect", { x: 0, y: 0, width: zone.bridgeX, height, class: "dag-git-zone" }));
    if (pinned) {
        const label = svg("text", { x: 10, y: 13, class: "dag-git-zone-label" });
        label.textContent = "GIT HISTORY (" + fmtCount(zone.count) + " commits · ← older)";
        grid.append(label);
    }
    const from = zone.syncNode;
    const to = zone.saceNode;
    if (!from)
        return;
    const bx = zone.bridgeX;
    const gy = from.lane.y - offset;
    const my = (to?.lane || layout.mainLane).y - offset;
    const tx = to ? to.x : bx + BRIDGE_GAP;
    let d;
    if (Math.abs(gy - my) < 1) {
        d = "M " + from.x + " " + gy + " L " + tx + " " + my;
    }
    else {
        const s = my < gy ? -1 : 1;
        const r = Math.min(14, Math.abs(gy - my) / 2);
        d = "M " + from.x + " " + gy + " L " + (bx - r) + " " + gy + " Q " + bx + " " + gy + " " + bx + " " + (gy + s * r)
            + " L " + bx + " " + (my - s * r) + " Q " + bx + " " + my + " " + (bx + r) + " " + my
            + " L " + tx + " " + my;
    }
    edges.append(svg("path", { d, class: "dag-git-bridge" }));
    const midY = Math.abs(gy - my) < 1 ? gy - 8 : (gy + my) / 2;
    if (midY > 8 && midY < height - 4) {
        const label = svg("text", { x: bx + 6, y: midY, class: "dag-git-bridge-label" });
        label.textContent = "git-sync";
        edges.append(label);
    }
}
function renderCanvas(canvas, layout, ticks, pinned, animations) {
    if (!canvas)
        return;
    const offset = pinned ? 0 : layout.pinnedHeight;
    const height = pinned ? layout.pinnedHeight : layout.height;
    canvas.setAttribute("width", String(layout.width));
    canvas.setAttribute("height", String(height));
    canvas.setAttribute("viewBox", "0 0 " + layout.width + " " + height);
    canvas.style.width = layout.width + "px";
    canvas.style.height = height + "px";
    canvas.style.overflow = "hidden";
    const grid = svg("g", { "aria-hidden": "true" });
    const edges = svg("g", { "aria-hidden": "true" });
    const markers = svg("g", {});
    const labels = svg("g", { "aria-hidden": "true" });
    const effects = svg("g", { "pointer-events": "none", "aria-hidden": "true" });
    const { mainLane } = layout;
    renderGitZone(layout, offset, height, pinned, grid, edges);
    for (const lane of layout.lanes) {
        const y = lane.y - offset;
        if (y < 0 || y > height)
            continue;
        const railClass = lane.branch.git ? "dag-rail dag-rail-git" : "dag-rail";
        grid.append(svg("line", { x1: 0, x2: layout.width, y1: y, y2: y, class: railClass }));
    }
    for (const { x } of ticks) {
        grid.append(svg("line", { x1: x, x2: x, y1: 0, y2: height, class: "dag-rail dag-gridline" }));
    }
    const laneTips = new Map(layout.lanes.map(lane => [lane, lane.branch.commit_id ? layout.points.get(lane.branch.commit_id) : undefined]));
    const placed = [];
    for (const [lane, tip] of laneTips) {
        const y = lane.y - offset;
        if (!tip || tip.lane !== lane || y < 0 || y > height)
            continue;
        placed.push({ x1: tip.x - 28, x2: tip.x + 28, y1: y + 17, y2: y + 30 });
    }
    for (const node of layout.nodes) {
        const { commit, lane, x } = node;
        const y = lane.y - offset;
        for (const [index, parentId] of (commit.parents || []).entries()) {
            const parent = layout.points.get(parentId);
            if (!parent && index > 0)
                continue;
            const fromLane = parent?.lane || (node.git ? lane : mainLane);
            const fromY = fromLane.y - offset;
            if ((Math.max(y, fromY) < 0) || (Math.min(y, fromY) > height))
                continue;
            const fromX = parent?.x ?? (node.git && !layout.gitMode ? 0 : layout.stubX);
            const d = edgePath(fromX, fromY, x, y, index > 0 && fromLane === lane);
            const color = index > 0 ? fromLane.color : lane.color;
            const kind = index > 0 ? (lane === mainLane ? " dag-edge-merge dag-edge-merge-main" : " dag-edge-merge")
                : fromLane !== lane ? " dag-edge-branch" : "";
            const extra = (node.git ? " dag-edge-git" : "") + kind;
            const dash = parent ? {} : { "stroke-dasharray": "6 7" };
            const glow = svg("path", { d, class: "dag-edge-glow" + extra, stroke: color, ...dash });
            const path = svg("path", { d, class: (parent ? "dag-edge" : "dag-edge dag-edge-stub") + extra, stroke: color, ...dash });
            edges.append(glow, path);
            if (animations.has(commit.commit_id) && path instanceof SVGPathElement)
                animateTraveler(path, effects, color);
        }
        if (y < 0 || y > height)
            continue;
        const isTip = laneTips.get(lane) === node;
        const merge = mergeInfo(node, layout);
        markers.append(commitMarker(node, y, isTip ? [lane] : [], merge));
        const secondParent = commit.parents?.[1];
        const pill = mergePill(merge, x, y, isTip, height, placed, merge?.kind === "main" ? lane.color
            : (secondParent === undefined ? undefined : layout.points.get(secondParent))?.lane.color || lane.color);
        if (pill)
            labels.append(pill);
        if (animations.has(commit.commit_id))
            animateRipple(effects, x, y, lane.color);
    }
    // Keep shared and out-of-window tips visible in their own rows.
    for (const [lane, tip] of laneTips) {
        const tipId = lane.branch.commit_id;
        if (!tipId || tip?.lane === lane)
            continue;
        const y = lane.y - offset;
        if (y < 0 || y > height)
            continue;
        const git = Boolean(lane.branch.git);
        const commit = tip?.git === git ? tip.commit
            : { commit_id: tipId, ...(git ? { git: true, sha: tipId } : {}) };
        if (!tip && lane.branch.last_commit_ms !== undefined)
            commit.timestamp_ms = lane.branch.last_commit_ms;
        const x = tip?.x ?? (git && !layout.gitMode ? layout.zone?.bridgeX ?? START_X : layout.width - END_PAD / 2);
        if (tip) {
            const fromY = tip.lane.y - offset;
            const d = "M " + x + " " + fromY + " C " + (x - 20) + " " + fromY
                + " " + (x - 20) + " " + y + " " + x + " " + y;
            edges.append(svg("path", { d, class: "dag-edge dag-edge-stub", fill: "none",
                stroke: lane.color, "stroke-dasharray": "5 6", "stroke-width": 2 }));
        }
        else if (!git || layout.gitMode) {
            edges.append(svg("line", { x1: layout.stubX, x2: layout.width, y1: y, y2: y,
                class: "dag-edge dag-edge-stub", stroke: lane.color, "stroke-dasharray": "5 6" }));
        }
        markers.append(commitMarker({ commit, lane, x, git }, y, [lane], null));
    }
    canvas.replaceChildren(grid, edges, markers, labels, effects);
}
function animateTraveler(path, effects, color) {
    if (motion.matches)
        return;
    const dot = svg("circle", { r: 7.5, class: "dag-traveler", fill: color });
    dot.style.filter = "drop-shadow(0 0 7px " + color + ")";
    const started = performance.now();
    let length;
    function frame(now) {
        if (!path.isConnected)
            return;
        length ??= path.getTotalLength();
        const progress = Math.min(1, (now - started) / 650);
        const point = path.getPointAtLength(length * (1 - (1 - progress) ** 3));
        dot.setAttribute("cx", String(point.x));
        dot.setAttribute("cy", String(point.y));
        if (!dot.isConnected)
            effects.append(dot);
        if (progress < 1)
            requestAnimationFrame(frame);
        else
            dot.remove();
    }
    requestAnimationFrame(frame);
}
function animateRipple(effects, x, y, color) {
    if (motion.matches)
        return;
    const ring = svg("circle", { cx: x, cy: y, r: 8, fill: "none", stroke: color, "stroke-width": 2 });
    const started = performance.now() + 650;
    function frame(now) {
        if (!effects.isConnected)
            return;
        const progress = Math.max(0, Math.min(1, (now - started) / 360));
        if (now >= started) {
            ring.setAttribute("r", String(8 + 18 * progress));
            ring.setAttribute("opacity", String(1 - progress));
            if (!ring.isConnected)
                effects.append(ring);
        }
        if (progress < 1)
            requestAnimationFrame(frame);
        else
            ring.remove();
    }
    requestAnimationFrame(frame);
}
function renderMinimap(layout) {
    const ticks = byId("minimap-ticks");
    if (!ticks)
        return;
    ticks.replaceChildren(...layout.nodes.map(node => {
        const tick = html("span", "minimap-tick");
        Object.assign(tick.style, {
            position: "absolute", left: 100 * node.x / layout.width + "%",
            top: "20%", height: "60%", width: "2px", background: node.lane.color
        });
        return tick;
    }));
}
function maxScrollLeft(body) {
    return Math.max(0, body.scrollWidth - body.clientWidth);
}
function distanceFromRight(body) {
    return Math.max(0, maxScrollLeft(body) - body.scrollLeft);
}
function guardProgrammaticScroll(durationMs) {
    programmaticScrollUntil = Math.max(programmaticScrollUntil, performance.now() + durationMs);
}
function pinToLatest(smooth = false) {
    const body = byId("graph-scroll-body");
    if (!body)
        return;
    followLatest = true;
    const target = maxScrollLeft(body);
    if (smooth && !motion.matches && Math.abs(target - body.scrollLeft) > 1) {
        guardProgrammaticScroll(1000);
        body.scrollTo({ left: target, behavior: "smooth" });
    }
    else {
        guardProgrammaticScroll(150);
        body.scrollLeft = target;
    }
    syncScroll();
}
// Re-pin after the browser finishes layout so the first paint lands on the newest commits.
function schedulePinToLatest() {
    if (pinFrame)
        return;
    pinFrame = requestAnimationFrame(() => {
        pinFrame = 0;
        if (followLatest)
            pinToLatest();
    });
}
function onBodyScroll() {
    const body = byId("graph-scroll-body");
    if (!body)
        return;
    if (distanceFromRight(body) <= FOLLOW_SLACK_PX)
        followLatest = true;
    else if (performance.now() >= programmaticScrollUntil)
        followLatest = false;
    syncScroll();
}
function onBodyScrollEnd() {
    programmaticScrollUntil = 0;
    onBodyScroll();
}
// Direct user input (wheel, drag, keys, minimap) always wins over a programmatic scroll in flight.
function noteUserScrollIntent() {
    programmaticScrollUntil = 0;
}
function applyUserScroll() {
    const body = byId("graph-scroll-body");
    if (!body)
        return;
    noteUserScrollIntent();
    followLatest = distanceFromRight(body) <= FOLLOW_SLACK_PX;
    syncScroll();
}
function syncScroll() {
    const body = byId("graph-scroll-body");
    if (!body)
        return;
    const rail = byId("graph-rail-lanes");
    if (rail) {
        rail.style.paddingBottom = Math.max(0, body.offsetHeight - body.clientHeight) + "px";
        rail.scrollTop = body.scrollTop;
    }
    for (const id of ["graph-time-axis", "graph-main-sticky"]) {
        const strip = byId(id);
        if (!strip)
            continue;
        strip.style.width = body.clientWidth + "px";
        strip.scrollLeft = body.scrollLeft;
    }
    const viewport = byId("graph-viewport");
    if (viewport) {
        viewport.dataset.scrolledX = String(body.scrollLeft > 8);
        viewport.dataset.atLatest = String(followLatest);
    }
    const atLatest = followLatest || distanceFromRight(body) <= FOLLOW_SLACK_PX;
    const jump = byId("graph-jump-latest");
    if (jump)
        jump.hidden = atLatest;
    const left = body.scrollWidth ? Math.round(100 * body.scrollLeft / body.scrollWidth) : 0;
    const right = body.scrollWidth ? Math.min(100, Math.round(100 * (body.scrollLeft + body.clientWidth) / body.scrollWidth)) : 100;
    const badge = byId("graph-scroll-badge");
    const windowLabel = left + "–" + right + "% of history";
    if (badge) {
        badge.hidden = atLatest;
        badge.textContent = windowLabel;
    }
    const label = byId("minimap-label");
    if (label)
        label.textContent = windowLabel;
    const indicator = byId("minimap-window");
    if (indicator) {
        const width = body.scrollWidth || body.clientWidth || 1;
        indicator.style.left = 100 * body.scrollLeft / width + "%";
        indicator.style.width = 100 * Math.min(1, body.clientWidth / width) + "%";
    }
    hideTooltip();
}
// ---- History toolbar, pager and Recent commits integration --------------------------------
function setSource(name) {
    if (source === name || !SOURCES.some(([key]) => key === name))
        return;
    source = name;
    followLatest = true;
    if (graphRepo)
        ensureHistory(graphRepo);
    rerender();
}
function buildHistoryBar() {
    const head = byId("graph-title")?.closest(".card-head");
    if (!head || byId("graph-history-bar"))
        return;
    const bar = html("div", "graph-history-bar");
    bar.id = "graph-history-bar";
    bar.setAttribute("role", "toolbar");
    bar.setAttribute("aria-label", "Commit history");
    const toggle = html("div", "seg-toggle history-source-toggle");
    toggle.setAttribute("role", "group");
    toggle.setAttribute("aria-label", "History source");
    for (const [name, label] of SOURCES) {
        const button = html("button", "history-source-btn", label);
        button.id = "graph-source-" + name;
        button.type = "button";
        button.addEventListener("click", () => setSource(name));
        toggle.append(button);
    }
    const merged = html("button", "history-merged-toggle");
    merged.id = "graph-show-merged";
    merged.type = "button";
    merged.setAttribute("role", "switch");
    const knob = html("span", "history-switch");
    knob.setAttribute("aria-hidden", "true");
    merged.append(knob, html("span", "history-switch-label", "Show merged"));
    merged.addEventListener("click", () => {
        showMerged = !showMerged;
        rerender();
    });
    const total = html("span", "history-count-pill");
    total.id = "graph-history-count";
    const note = html("span", "history-note");
    note.id = "graph-history-note";
    note.setAttribute("role", "status");
    note.hidden = true;
    bar.append(toggle, merged, total, note);
    head.after(bar);
}
function buildFooterPager() {
    const footer = byId("minimap-track")?.closest(".graph-footer");
    if (!footer || byId("graph-history-range"))
        return;
    const pager = html("span", "graph-history-pager");
    const range = html("span", "graph-range history-range");
    range.id = "graph-history-range";
    const more = html("button", "history-load-older", "Load older ▾");
    more.id = "graph-load-older";
    more.type = "button";
    more.addEventListener("click", loadOlder);
    pager.append(range, more);
    footer.append(pager);
}
function loadLabel(stats) {
    if (stats.loading)
        return "Loading…";
    return stats.failed ? "Retry older ▾" : "Load older ▾";
}
function refreshHistoryUi() {
    if (!graphRepo)
        return;
    const stats = historyStats(graphRepo);
    const state = historyFor(graphRepo.repo_id);
    for (const [name] of SOURCES) {
        const button = byId("graph-source-" + name);
        if (!button)
            continue;
        button.setAttribute("aria-pressed", String(source === name));
        button.classList.toggle("active", source === name);
    }
    const merged = byId("graph-show-merged");
    if (merged) {
        merged.setAttribute("aria-checked", String(showMerged));
        merged.classList.toggle("on", showMerged);
    }
    const totalLabel = fmtCount(stats.total) + (stats.exact ? "" : "+");
    const total = byId("graph-history-count");
    if (total)
        total.textContent = "Full History (" + totalLabel + " commits)";
    const note = byId("graph-history-note");
    if (note) {
        let text = "";
        if (source !== "sace" && state.git.loading && !state.git.commits.size)
            text = "Loading Git history…";
        else if (source !== "sace" && state.git.unavailable && !state.git.commits.size) {
            text = state.git.noGit ? "No Git history" : "Git log unavailable";
            if (source === "git")
                text += " · showing SACE";
        }
        note.textContent = text;
        note.hidden = !text;
    }
    const canLoad = stats.more || stats.failed;
    const range = byId("graph-history-range");
    if (range) {
        range.textContent = stats.loaded
            ? "Showing 1–" + fmtCount(stats.loaded) + " of " + totalLabel + (canLoad ? " ·" : " · start of history")
            : "No history yet";
    }
    for (const button of [byId("graph-load-older"), feedMore]) {
        if (!button)
            continue;
        button.hidden = !canLoad;
        button.disabled = stats.loading;
        button.textContent = button === feedMore
            ? (stats.loading ? "Loading older commits…" : "Load older commits") : loadLabel(stats);
    }
}
function feedHistory(repo) {
    if (!repo?.repo_id)
        return undefined;
    const { gitMode, sace, git } = historyCommits(repo);
    const list = gitMode ? git : sace.concat(git);
    return list.length ? list : undefined;
}
function feedFooter() {
    if (!feedMore) {
        feedMore = html("button", "btn feed-load-older-btn", "Load older commits");
        feedMore.id = "feed-load-older-btn";
        feedMore.type = "button";
        feedMore.addEventListener("click", loadOlder);
    }
    let item = feedMore.parentElement;
    if (!item) {
        item = html("li", "feed-load-older");
        item.append(feedMore);
    }
    return item;
}
// The sidebar feed shows the same paged SACE + Git history as the graph, with a "load older" footer.
function renderHistoryFeed(repo) {
    const target = repo ?? graphRepo;
    renderFeed(target, target ? feedHistory(target) : undefined, feedFooter());
    refreshHistoryUi();
}
function rerender() {
    refreshHistoryUi();
    if (!graphRepo)
        return;
    currentSignature = undefined;
    renderGraph(graphRepo);
    renderHistoryFeed(graphRepo);
}
function minimapKeyOffset(key, body) {
    switch (key) {
        case "Home": return 0;
        case "End": return body.scrollWidth - body.clientWidth;
        case "ArrowLeft": return body.scrollLeft - STEP_X;
        case "ArrowRight": return body.scrollLeft + STEP_X;
        default: return undefined;
    }
}
function wireControls(body) {
    if (wired)
        return;
    wired = true;
    const tooltip = byId("dag-tooltip");
    if (tooltip) {
        Object.assign(tooltip.style, {
            position: "fixed", zIndex: "10", pointerEvents: "none", maxWidth: "min(280px, calc(100vw - 16px))",
            padding: "8px 10px", border: "1px solid var(--sace-border-strong)",
            borderRadius: "var(--sace-radius-sm)", background: "var(--sace-bg-elevated)",
            color: "var(--sace-fg-primary)", font: "var(--sace-text-xs)/1.5 var(--sace-font-sans)",
            overflowWrap: "anywhere"
        });
    }
    buildHistoryBar();
    buildFooterPager();
    body.addEventListener("scroll", onBodyScroll, { passive: true });
    body.addEventListener("scrollend", onBodyScrollEnd, { passive: true });
    for (const type of ["wheel", "pointerdown", "touchstart", "keydown"]) {
        body.addEventListener(type, noteUserScrollIntent, { passive: true });
    }
    byId("graph-jump-latest")?.addEventListener("click", () => pinToLatest(true));
    byId("graph-branch-filter")?.addEventListener("input", () => renderGraph(graphRepo));
    for (const name of ["active", "all"]) {
        byId("graph-mode-" + name)?.addEventListener("click", () => {
            if (graphMode === name)
                return;
            graphMode = name;
            renderGraph(graphRepo);
        });
    }
    const track = byId("minimap-track");
    if (track) {
        track.style.touchAction = "none";
        const scrub = (event) => {
            const bounds = track.getBoundingClientRect();
            if (!bounds.width)
                return;
            const fraction = (event.clientX - bounds.left) / bounds.width;
            body.scrollLeft = fraction * body.scrollWidth - body.clientWidth / 2;
            applyUserScroll();
        };
        track.addEventListener("pointerdown", event => {
            if (event.button !== 0)
                return;
            track.setPointerCapture(event.pointerId);
            scrub(event);
        });
        track.addEventListener("pointermove", event => {
            if (track.hasPointerCapture(event.pointerId))
                scrub(event);
        });
        track.addEventListener("keydown", event => {
            const offset = minimapKeyOffset(event.key, body);
            if (offset === undefined)
                return;
            event.preventDefault();
            body.scrollLeft = offset;
            applyUserScroll();
        });
        track.tabIndex = 0;
        track.setAttribute("aria-label", "Scrub commit history");
    }
    new ResizeObserver(() => renderGraph(graphRepo)).observe(body);
}
function renderGraph(repo) {
    const body = byId("graph-scroll-body");
    if (!repo || !body)
        return;
    wireControls(body);
    const sameRepo = graphRepo && graphRepo.repo_id === repo.repo_id;
    if (!sameRepo)
        followLatest = true;
    const rightGap = body.scrollWidth - body.scrollLeft;
    const keepRight = anchorRight && sameRepo && !followLatest;
    anchorRight = false;
    graphRepo = repo;
    ensureHistory(repo);
    refreshHistoryUi();
    const query = byId("graph-branch-filter")?.value.trim().toLowerCase() ?? "";
    const signature = JSON.stringify([query, repo.repo_id, repo.branches, repo.recent_commits, repo.merged_branches,
        repo.git_sync?.tracking_ref, repo.git_sync?.ahead, repo.git_sync?.last_synced_git_sha,
        repo.last_commit?.commit_id, body.clientWidth, graphMode, source,
        showMerged, historyVersion, Math.floor(Date.now() / 60000)]);
    if (signature === currentSignature) {
        playVisibleEvents();
        return;
    }
    currentSignature = signature;
    const layout = buildLayout(repo, body.clientWidth, query);
    currentLayout = layout;
    const modes = [["active", "Active", layout.activeCount], ["all", "All", layout.allCount]];
    for (const [name, label, total] of modes) {
        const button = byId("graph-mode-" + name);
        if (!button)
            continue;
        button.textContent = label + " " + total;
        button.setAttribute("aria-pressed", String(graphMode === name));
        button.classList.toggle("active", graphMode === name);
    }
    const branchButton = byId("branches-open-btn");
    if (branchButton && !layout.gitMode)
        branchButton.textContent = "Branches (" + layout.allCount + ")";
    renderRails(layout);
    renderMinimap(layout);
    const empty = byId("dag-empty");
    if (empty)
        empty.hidden = Boolean(layout.nodes.length);
    drawGraph(layout);
    if (!sameRepo)
        body.scrollTop = 0;
    if (followLatest) {
        pinToLatest();
        schedulePinToLatest();
        return;
    }
    if (keepRight) {
        guardProgrammaticScroll(150);
        body.scrollLeft = body.scrollWidth - rightGap;
    }
    syncScroll();
}
function drawGraph(layout, animations = takeVisibleEvents(layout)) {
    const ticks = renderAxis(layout);
    renderCanvas(svgById("graph-main-svg"), layout, ticks, true, animations);
    renderCanvas(svgById("graph-svg"), layout, ticks, false, animations);
}
function takeVisibleEvents(layout) {
    const visible = new Set();
    const repoId = graphRepo?.repo_id;
    const events = repoId === undefined ? undefined : pending.get(repoId);
    if (!repoId || !events)
        return visible;
    for (const id of events) {
        if (!layout.points.has(id))
            continue;
        visible.add(id);
        events.delete(id);
    }
    if (!events.size)
        pending.delete(repoId);
    return visible;
}
function playVisibleEvents() {
    if (!currentLayout)
        return;
    const visible = takeVisibleEvents(currentLayout);
    if (visible.size)
        drawGraph(currentLayout, visible);
}
function onLiveCommit(event, repo) {
    if (!event?.commit_id)
        return;
    const repoId = event.repo_id ?? repo?.repo_id ?? graphRepo?.repo_id;
    if (!repoId)
        return;
    let events = pending.get(repoId);
    if (!events) {
        events = new Set();
        pending.set(repoId, events);
    }
    events.add(event.commit_id);
    const oldest = events.values().next().value;
    if (events.size > 128 && oldest !== undefined)
        events.delete(oldest);
    // The poll provides the authoritative parent list, including every parent of a merge.
    if (currentLayout && repoId === graphRepo?.repo_id) {
        playVisibleEvents();
        if (followLatest)
            schedulePinToLatest();
    }
}

// ---- server.ts
const number = new Intl.NumberFormat();
const decimal = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });
const colors = ["--sace-stripe1", "--sace-stripe3", "--sace-status-success"];
const laneInfo = [
    ["fast_ast", "Fast AST parsing", "budget-seg-fast"],
    ["compile", "Compile & check", "budget-seg-compile"],
    ["test", "Isolated test runs", "budget-seg-test"]
];
const expandedRepos = new Set();
const WINDOW_LABELS = {
    "15m": "Last 15 minutes",
    "1h": "Last 1 hour",
    "24h": "Last 24 hours",
    "7d": "Last 7 days"
};
const WINDOW_MS = { "15m": 900000, "1h": 3600000, "24h": 86400000, "7d": 604800000 };
const DAY_MS = 86400000;
const dateTime = new Intl.DateTimeFormat(undefined, {
    month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hourCycle: "h23"
});
const clock = new Intl.DateTimeFormat(undefined, { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
let toolsView = "tool";
function finite(value) {
    return typeof value === "number" && Number.isFinite(value);
}
function colorAt(index) {
    return colors[index % colors.length] ?? colors[0];
}
function element(tag, className, text) {
    const node = document.createElement(tag);
    if (className)
        node.className = className;
    if (text != null)
        node.textContent = text;
    return node;
}
function setRows(id, rows, emptyMessage) {
    const node = byId(id);
    if (!node)
        return;
    node.replaceChildren(...(rows.length ? rows : [element("p", "muted", emptyMessage)]));
}
function count(value, singular, plural = singular + "s") {
    return value == null ? "— " + plural
        : number.format(value) + " " + (value === 1 ? singular : plural);
}
function mibValue(value) {
    return value == null ? "—" : decimal.format(value) + " MiB";
}
function humanBytes(value) {
    if (!finite(value))
        return "—";
    const mebibytes = value / 1048576;
    return mebibytes >= 1024 ? (mebibytes / 1024).toFixed(2) + " GiB"
        : number.format(Math.round(mebibytes)) + " MiB";
}
function compactNumber(value) {
    if (!finite(value))
        return "—";
    if (value >= 1e6)
        return decimal.format(value / 1e6) + "M";
    if (value >= 1e5)
        return number.format(Math.round(value / 1e3)) + "k";
    if (value >= 1e3)
        return decimal.format(value / 1e3) + "k";
    return number.format(Math.round(value));
}
function relativeTime(now, timestamp, recent = "just now") {
    if (timestamp == null)
        return "—";
    const seconds = Math.max(0, Math.floor((now - timestamp) / 1000));
    if (seconds < 5)
        return recent;
    if (seconds < 60)
        return seconds + "s ago";
    if (seconds < 3600)
        return Math.floor(seconds / 60) + "m ago";
    if (seconds < 86400)
        return Math.floor(seconds / 3600) + "h ago";
    return Math.floor(seconds / 86400) + "d ago";
}
function statusColor(tone) {
    return { good: "--sace-status-success", warn: "--sace-status-warning", bad: "--sace-status-danger" }[tone];
}
function dot(tone, color) {
    const node = element("span", "dot");
    node.setAttribute("aria-hidden", "true");
    node.dataset.tone = tone;
    if (color)
        node.style.backgroundColor = "var(" + color + ")";
    return node;
}
function svgPath(attributes) {
    const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
    for (const [name, value] of Object.entries(attributes))
        path.setAttribute(name, String(value));
    return path;
}
function drawSparkline(id, history, color) {
    const svg = document.getElementById(id);
    if (!svg)
        return;
    const values = (history ?? []).filter(value => Number.isFinite(value));
    svg.replaceChildren();
    const firstValue = values[0];
    if (firstValue === undefined)
        return;
    if (values.length === 1)
        values.push(firstValue);
    const width = 140;
    const height = 30;
    const min = Math.min(...values);
    const range = Math.max(...values) - min || 1;
    const points = values.map((value, index) => [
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
    svg.append(svgPath({ d: line + " V" + height + " H0 Z", fill: paint, "fill-opacity": 0.18 }), svgPath({ d: line, fill: "none", stroke: paint, "stroke-width": 1.6,
        "stroke-linecap": "round", "vector-effect": "non-scaling-stroke" }));
}
function renderRuntime(status, history, cpu) {
    const { active_workers: active = 0, worker_capacity: capacity = 0, queue_depth: queued = 0 } = status.compiler ?? {};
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
function groupBytes(group) {
    if (finite(group.rss_bytes))
        return group.rss_bytes;
    if (finite(group.rss_mib))
        return group.rss_mib * 1048576;
    return 0;
}
function groupProcs(group) {
    const procs = group.count ?? group.procs ?? group.process_count;
    return finite(procs) ? procs : null;
}
function groupLabel(group) {
    return group.name ?? group.label ?? group.command ?? "adapter";
}
function renderRamSplit(server, total) {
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
            if (finite(warm))
                text += " (" + count(warm, "warm adapter") + ")";
        }
        setText("rt-ram-sub", text);
    }
    else {
        setText("rt-ram-sub", "Resident memory");
    }
    const sorted = [...groups].sort((left, right) => groupBytes(right) - groupBytes(left));
    const describe = (group) => {
        const procCount = groupProcs(group);
        return groupLabel(group) + " · " + (procCount == null ? "" : count(procCount, "proc") + " · ")
            + humanBytes(groupBytes(group));
    };
    if (sub) {
        sub.title = ["Total resident " + humanBytes(total), ...sorted.map(describe)].join("\n");
    }
    const details = byId("ram-breakdown");
    if (details)
        details.hidden = !groups.length;
    setText("ram-breakdown-total", groups.length && finite(adapters) ? humanBytes(adapters) : "");
    const list = byId("ram-groups");
    if (!list)
        return;
    const largest = Math.max(1, ...sorted.map(groupBytes));
    list.replaceChildren(...sorted.map((group, index) => {
        const row = element("li", "ram-group-row");
        row.title = describe(group);
        const label = element("span", "ram-group-label mono", groupLabel(group));
        const groupCount = groupProcs(group);
        const meta = element("span", "ram-group-meta mono", (groupCount == null ? "" : count(groupCount, "proc") + " · ") + humanBytes(groupBytes(group)));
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
function renderBudget(memory) {
    const levels = {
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
        if ((lane?.rejected ?? 0) > 0)
            rejected.style.color = "var(--sace-status-danger)";
        row.append(indicator, element("span", "lane-name", label), admitted, rejected);
        return row;
    }));
}
function renderMachines(clients, connected, now) {
    const machines = new Map();
    if (Array.isArray(connected) && connected.length) {
        for (const entry of connected) {
            const name = entry.host || entry.ips?.[0] || "localhost";
            const agents = new Set(entry.agents ?? []);
            const ips = new Set(entry.ips ?? []);
            machines.set(name, {
                name,
                ips,
                agents,
                calls: entry.calls ?? 0,
                seen: entry.last_seen_ms ?? null,
            });
        }
    }
    else {
        for (const client of clients) {
            const name = client.host || client.ip || "localhost";
            let machine = machines.get(name);
            if (!machine) {
                machine = { name, ips: new Set(), agents: new Set(), calls: 0, seen: null };
                machines.set(name, machine);
            }
            if (client.ip)
                machine.ips.add(client.ip);
            const agentLabel = client.label || client.agent_id;
            if (agentLabel)
                machine.agents.add(agentLabel);
            machine.calls += client.calls ?? 0;
            if (client.last_seen_ms != null)
                machine.seen = Math.max(machine.seen ?? 0, client.last_seen_ms);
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
function syncLabel(sync, now) {
    if (!sync)
        return "Local only";
    if (sync.state === "conflict")
        return count(sync.conflicts, "conflict");
    if (sync.auto_sync_outcome === "error")
        return "Last sync failed";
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
function adapterPanel(repo, index, now) {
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
    if (!adapters.length)
        panel.append(element("span", "muted", "No language adapters loaded."));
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
function renderRepos(repos, now) {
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
        function setExpanded(expanded) {
            row.setAttribute("aria-expanded", String(expanded));
            row.dataset.expanded = String(expanded);
            panel.hidden = !expanded;
        }
        row.setAttribute("aria-controls", panel.id);
        setExpanded(expandedRepos.has(id));
        row.addEventListener("click", () => {
            if (expandedRepos.has(id))
                expandedRepos.delete(id);
            else
                expandedRepos.add(id);
            setExpanded(expandedRepos.has(id));
        });
        row.append(title, element("span", "repo-counts muted", summary), element("span", "repo-storage mono", storage), sync, pill);
        card.append(row, panel);
        return { card, row };
    });
    const currentIds = new Set(repos.map(repo => repo.repo_id));
    for (const id of expandedRepos) {
        if (!currentIds.has(id))
            expandedRepos.delete(id);
    }
    setRows("repos-list", rows.map(entry => entry.card), "No hosted repositories.");
    if (restoreFocus != null) {
        rows.find(entry => entry.row.dataset.serverRepo === restoreFocus)?.row.focus({ preventScroll: true });
    }
}
function isTelemetryWindow(value) {
    return value === "15m" || value === "1h" || value === "24h" || value === "7d" || value === "all";
}
function activeWindow(telemetry) {
    if (isTelemetryWindow(telemetry.window))
        return telemetry.window;
    const selected = getTelemetryWindow();
    return isTelemetryWindow(selected) ? selected : "all";
}
function trackingSpan(telemetry, selected, now) {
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
function stat(label, value, hint) {
    const node = element("div", "tools-stat");
    if (hint)
        node.title = hint;
    node.append(element("span", "tools-stat-label", label), element("strong", "tools-stat-value mono", value));
    return node;
}
function renderSummary(telemetry) {
    const calls = telemetry.calls ?? 0;
    const tokens = telemetry.estimated_tokens ?? 0;
    const sessions = telemetry.session_count;
    const avgCalls = finite(telemetry.avg_calls_per_session) ? telemetry.avg_calls_per_session
        : sessions != null && sessions > 0 ? calls / sessions : null;
    const avgTokens = finite(telemetry.avg_tokens_per_session) ? telemetry.avg_tokens_per_session
        : sessions != null && sessions > 0 ? tokens / sessions : null;
    const whole = (value) => finite(value) ? number.format(value) : "—";
    const identities = telemetry.identity_count;
    const agentHint = finite(identities)
        ? "Unique SGP agent sessions seen in this window across " + count(identities, "token identity", "token identities")
        : "Unique SGP agent sessions seen in this window";
    byId("tools-summary")?.replaceChildren(stat("Sessions", whole(sessions), "Distinct agent runs (segmented by 15m idle gaps)"), stat("Unique agents", whole(telemetry.agent_count), agentHint), stat("Avg calls / session", finite(avgCalls) ? avgCalls.toFixed(1) : "—"), stat("Avg tokens / session", compactNumber(avgTokens)));
    const ratio = byId("tools-ratio");
    if (ratio) {
        const perCommit = telemetry.calls_per_commit;
        ratio.hidden = !finite(perCommit);
        ratio.textContent = finite(perCommit) ? decimal.format(perCommit) + " calls / commit" : "";
    }
}
function renderActivity(buckets) {
    const node = byId("tools-activity");
    if (!node)
        return;
    const list = Array.isArray(buckets) ? buckets : [];
    const start = (bucket) => bucket?.ts_ms ?? bucket?.start_ms ?? bucket?.bucket_ms;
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
function renderAgents(agents, now) {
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
        if (paint)
            indicator.style.backgroundColor = paint;
        const label = element("span", "agent-label mono", agent.agent ?? "unknown");
        label.title = agent.agent ?? "";
        name.append(indicator, label);
        const sessions = agent.sessions ?? 0;
        const average = finite(agent.avg_calls_per_session) ? agent.avg_calls_per_session
            : sessions > 0 ? (agent.calls ?? 0) / sessions : null;
        row.append(name, element("span", "mono", number.format(agent.calls ?? 0)), element("span", "mono", number.format(sessions)), element("span", "mono", finite(average) ? average.toFixed(1) : "—"), element("span", "mono", compactNumber(agent.estimated_tokens ?? 0)), element("span", "mono", agent.p50_ms == null ? "—" : decimal.format(agent.p50_ms) + " ms"), element("span", "agent-seen", relativeTime(now, agent.last_seen_ms, "live now")));
        return row;
    });
    setRows("agents-list", rows.length ? [head, ...rows] : [], "No identity activity in this window.");
}
function applyToolsView() {
    for (const [view, listId] of [["tool", "tools-list"], ["agent", "agents-list"]]) {
        const button = byId("tools-view-" + view);
        if (button) {
            button.setAttribute("aria-selected", String(view === toolsView));
            button.tabIndex = view === toolsView ? 0 : -1;
        }
        const list = byId(listId);
        if (list)
            list.hidden = view !== toolsView;
    }
}
function setToolsView(view) {
    toolsView = view === "agent" ? "agent" : "tool";
    applyToolsView();
}
function renderTools(telemetry, now) {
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
        row.append(element("span", "tool-name mono", tool.tool), track, element("span", "tool-calls mono", count(tool.calls, "call")), element("span", "tool-latency mono", tool.p50_ms == null ? "—" : decimal.format(tool.p50_ms) + " ms"), element("span", "tool-tokens mono", number.format(tool.estimated_tokens ?? 0) + " tokens"));
        return row;
    }), "No SGP tool calls in this window.");
}
function renderServer(status, cpu) {
    const history = metricHistory;
    const snapshot = status ?? getLatestStatus();
    if (!snapshot)
        return;
    const now = snapshot.sampled_at_ms ?? Date.now();
    renderRuntime(snapshot, history, cpu ?? history.cpu.at(-1));
    renderBudget(snapshot.memory_budget ?? {});
    renderMachines(snapshot.recent_clients ?? [], snapshot.connected_machines, now);
    renderRepos(snapshot.repos ?? [], now);
    renderTools(snapshot.telemetry ?? {}, now);
    renderServerAdapters(currentRepo());
    renderCoordination(snapshot);
}
function initServer() {
    // Telemetry groups by token identity, not by individual agent run.
    setText("tools-view-agent", "By identity");
    byId("tools-view-agent")?.setAttribute("title", "Calls grouped by token identity / machine");
    byId("repo-add")?.addEventListener("click", () => hooks.openAddDialog?.());
    for (const view of ["tool", "agent"]) {
        const button = byId("tools-view-" + view);
        button?.addEventListener("click", () => setToolsView(view));
        button?.addEventListener("keydown", event => {
            if (event.key !== "ArrowLeft" && event.key !== "ArrowRight")
                return;
            event.preventDefault();
            const next = view === "tool" ? "agent" : "tool";
            setToolsView(next);
            byId("tools-view-" + next)?.focus();
        });
    }
    applyToolsView();
}
function renderServerAdapters(repo) {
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
function renderCoordination(snapshot) {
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
    ];
    for (const [id, value, format, unit] of metrics) {
        setText("coordination-" + id, hasSessions && finite(value) ? format.format(value) + (unit ?? "") : "—");
    }
}

// ---- workbench.ts
const workbenchSignatures = new WeakMap();
const workbenchCompact = new Intl.NumberFormat(undefined, { notation: "compact", maximumFractionDigits: 1 });
function workbenchElement(tag, className, label = "") {
    const node = document.createElement(tag);
    node.className = className;
    node.textContent = label;
    return node;
}
function workbenchUpdate(id, data, draw) {
    const node = byId(id);
    if (!node)
        return;
    const signature = JSON.stringify(data);
    if (signature === workbenchSignatures.get(node))
        return;
    draw(node);
    workbenchSignatures.set(node, signature);
}
function workbenchRow(list, className) {
    return workbenchElement(list.matches("ol, ul") ? "li" : "div", className);
}
function workbenchButton(label, className, action) {
    const button = workbenchElement("button", className, label);
    button.type = "button";
    button.addEventListener("click", action);
    return button;
}
function renderWorkbenchRepos(repositories, selected) {
    workbenchUpdate("sidebar-repos", [selected, repositories.map(repo => [repo.repo_id, repo.symbol_count])], list => {
        list.replaceChildren(...repositories.map(repo => {
            const active = repo.repo_id === selected;
            const button = workbenchButton("", "sidebar-repo-row", () => setRepo(repo.repo_id));
            button.append(workbenchElement("span", "sidebar-repo-name", repo.repo_id));
            button.classList.toggle("active", active);
            button.setAttribute("aria-current", active ? "true" : "false");
            const symbols = repo.symbol_count;
            if (symbols != null) {
                const count = workbenchElement("span", "sidebar-repo-count", workbenchCompact.format(symbols));
                count.title = intFmt.format(symbols) + " symbols";
                button.append(count);
            }
            if (!list.matches("ol, ul"))
                return button;
            const row = workbenchRow(list, "sidebar-repo-item");
            row.append(button);
            return row;
        }));
    });
}
function workbenchRecentCommits(repo) {
    if (!repo)
        return [];
    const recent = [...(liveEventsByRepo.get(repo.repo_id) ?? []), ...(repo.recent_commits ?? repo.commits ?? [])];
    if (repo.last_commit)
        recent.push(repo.last_commit);
    return [...new Map(recent.map(commit => [commit.commit_id, commit])).values()]
        .sort((left, right) => (right.timestamp_ms ?? 0) - (left.timestamp_ms ?? 0));
}
function renderWorkbenchCommits(commits) {
    workbenchUpdate("commits-slideover-list", commits, list => {
        const rows = commits.map(commit => {
            const sha = (commit.sha || commit.commit_id).slice(0, 8);
            const row = workbenchRow(list, "commits-slideover-row");
            const button = workbenchButton("", "commits-slideover-entry", () => {
                toggleWorkbenchCommits(false);
                openEntry(commit);
            });
            button.append(workbenchElement("code", "mono", sha), workbenchElement("span", "commit-message", commit.message || commit.subject || commit.summary || "Commit"));
            row.append(button);
            return row;
        });
        if (!rows.length) {
            const empty = workbenchRow(list, "muted");
            empty.textContent = "No recent commits.";
            rows.push(empty);
        }
        list.replaceChildren(...rows);
    });
}
function toggleWorkbenchCommits(open) {
    const drawer = byId("commits-slideover");
    if (!drawer)
        return;
    const visible = open ?? !drawer.open;
    if (visible && !drawer.open)
        drawer.showModal();
    if (!visible && drawer.open)
        drawer.close();
    byId("commits-drawer-btn")?.setAttribute("aria-expanded", String(visible));
    if (visible)
        byId("commits-slideover-close")?.focus();
}
function renderWorkbenchActivity(status, repo) {
    const recent = status.recent_clients ?? [];
    const agents = repo?.active_agents ?? [];
    const transactions = status.transactions;
    const leases = repo?.active_leases ?? transactions?.leases;
    workbenchUpdate("activity-tx-list", [transactions, leases, agents, repo?.agent_hosts, recent], list => {
        list.replaceChildren();
        const append = (label, detail) => {
            const row = workbenchRow(list, "activity-tx-row");
            row.append(workbenchElement("strong", "", label), workbenchElement("span", "muted", detail));
            list.append(row);
        };
        const active = transactions?.active;
        append("Active transactions", active == null ? "Unavailable" :
            intFmt.format(active) + (transactions?.complete === false ? " reported" : ""));
        append("Active leases", leases == null ? "Unavailable" : intFmt.format(leases));
        for (const agent of new Set(agents))
            append(agent, repo?.agent_hosts?.[agent] || "Active agent");
        for (const client of recent) {
            const label = client.label || client.agent_id || "Client";
            const detail = [client.host, client.calls == null ? "" : intFmt.format(client.calls) + " calls",
                client.last_seen_ms ? relTime(client.last_seen_ms) : ""].filter(Boolean).join(" · ");
            append(label, detail || "Recent client");
        }
    });
}
function workbenchPolicyRules(policy) {
    if (!policy)
        return [];
    const rows = [];
    for (const path of policy.protected_paths ?? [])
        rows.push(["Protected path", path]);
    for (const kind of policy.deny_delete_symbol_kinds ?? [])
        rows.push(["Protected symbol kind", kind]);
    if (policy.deny_test_weakening)
        rows.push(["Test weakening", "Rejects weakening existing tests"]);
    for (const rule of policy.rules) {
        if (rule.kind === "forbid_import") {
            rows.push([rule.id, [rule.from.join(", "), rule.to.join(", ")].join(" → ")]);
        }
        else {
            const parts = [rule.paths.join(", "), rule.patterns.join(", "),
                rule.exclude.length ? "Except " + rule.exclude.join(", ") : ""];
            rows.push([rule.id, parts.filter(Boolean).join(" · ")]);
        }
    }
    return rows;
}
function renderWorkbenchPolicy(rules, hasPolicy, auth) {
    setText("policy-status-pill", hasPolicy ? "Enforced in DB" : "Default commit gates");
    workbenchUpdate("policy-rules-list", [rules, hasPolicy], list => {
        const rows = rules.map(([label, detail]) => {
            const row = workbenchRow(list, "policy-rule-row");
            row.append(workbenchElement("strong", "", label));
            if (detail)
                row.append(workbenchElement("code", "mono", detail));
            return row;
        });
        if (!rows.length) {
            const empty = workbenchRow(list, "muted");
            empty.textContent = hasPolicy ? "Rule details are unavailable." : "No repository policy rules configured.";
            rows.push(empty);
        }
        list.replaceChildren(...rows);
    });
    const tokens = auth?.tokens ?? [];
    setText("policy-tokens-count", auth ? intFmt.format(auth.active_tokens_count) : "—");
    setText("policy-caller", auth ? auth.caller_agent_id + " · " + auth.caller_role : "");
    workbenchUpdate("policy-tokens-list", tokens, list => {
        const rows = tokens.map(token => {
            const row = workbenchRow(list, "policy-token-card");
            row.append(workbenchElement("strong", "", token.agent_id), workbenchElement("span", "count-pill", token.role));
            if (token.repos.length)
                row.append(workbenchElement("p", "", "Repositories · " + token.repos.join(", ")));
            if (token.allowed_paths.length)
                row.append(workbenchElement("p", "", "Allowed paths · " + token.allowed_paths.join(", ")));
            if (token.denied_paths.length)
                row.append(workbenchElement("p", "", "Denied paths · " + token.denied_paths.join(", ")));
            return row;
        });
        if (!rows.length) {
            const empty = workbenchRow(list, "muted");
            empty.textContent = "No scoped token details reported.";
            rows.push(empty);
        }
        list.replaceChildren(...rows);
    });
    setText("policy-audit-box", "SACE checks repository policy and token path scopes on staged writes and again at commit. "
        + "Deny rules take precedence over allow rules, and a denied commit keeps the transaction open for correction.");
}
function renderWorkbench(status, repo, tab) {
    const commits = workbenchRecentCommits(repo);
    const policy = repo?.policy;
    const rules = workbenchPolicyRules(policy);
    const conflicts = repo?.git_sync?.conflicts ?? 0;
    renderWorkbenchRepos(status?.repos ?? [], repo?.repo_id);
    setText("nav-graph-count", intFmt.format(repo?.branches?.length ?? 0));
    setText("nav-activity-count", intFmt.format(repo?.commit_count ?? commits.length));
    setText("nav-policy-count", intFmt.format(rules.length));
    const badge = byId("nav-merge-badge");
    if (badge) {
        badge.hidden = conflicts <= 0;
        badge.textContent = intFmt.format(conflicts);
    }
    renderWorkbenchCommits(commits);
    if (tab !== "graph")
        toggleWorkbenchCommits(false);
    if (status && tab === "activity")
        renderWorkbenchActivity(status, repo);
    if (tab === "policy" || !status)
        renderWorkbenchPolicy(rules, policy?.has_policy ?? false, status?.auth_summary);
    if (!status) {
        workbenchDiffCache.clear();
        byId("merge-symbol-inspector")?.close();
        toggleWorkbenchCommits(false);
        renderWorkbenchMerge(undefined, []);
    }
    else if (tab === "merge")
        renderWorkbenchMerge(repo, commits);
    else {
        workbenchMerge?.controller?.abort();
        workbenchMerge = undefined;
    }
}
function initWorkbench() {
    initWorkbenchMerge();
    byId("hdr-split-merge-btn")?.addEventListener("click", () => setTab("merge"));
    byId("hdr-expand-graph-btn")?.addEventListener("click", () => setTab("graph"));
    byId("commits-drawer-btn")?.addEventListener("click", () => toggleWorkbenchCommits());
    byId("commits-slideover-close")?.addEventListener("click", () => {
        toggleWorkbenchCommits(false);
        byId("commits-drawer-btn")?.focus();
    });
    byId("commits-slideover")?.addEventListener("close", () => {
        byId("commits-drawer-btn")?.setAttribute("aria-expanded", "false");
    });
}
let workbenchMerge;
let workbenchMergeRepo;
let workbenchConflictFilter = false;
const workbenchDiffCache = new Map();
function workbenchBranchHead(branch) {
    return branch?.commit_id || branch?.sha || branch?.oid || branch?.target || "";
}
function updateWorkbenchMergeSelect(select, branches, fallback, preserve) {
    const previous = select.value;
    if (JSON.stringify(Array.from(select.options, option => option.value)) !== JSON.stringify(branches)) {
        select.replaceChildren(...branches.map(name => new Option(name, name)));
    }
    select.value = preserve && branches.includes(previous) ? previous : fallback;
    select.disabled = !branches.length;
}
function renderWorkbenchMetro(commits, targetName, sourceName, targetHead, sourceHead) {
    workbenchUpdate("merge-metro-list", [commits, targetName, sourceName, targetHead, sourceHead], list => {
        const byCommit = new Map(commits.map(commit => [commit.commit_id, commit]));
        const owners = new Map();
        for (const [name, head] of [[targetName, targetHead], [sourceName, sourceHead]]) {
            let id = head;
            while (id && !owners.has(id)) {
                owners.set(id, name);
                id = byCommit.get(id)?.parents?.[0] ?? "";
            }
        }
        const rows = [];
        for (const commit of commits) {
            const named = [commit.branch, commit.branch_name, ...(commit.refs ?? [])]
                .find(name => name && (name === targetName || name === sourceName));
            const branch = named || owners.get(commit.commit_id);
            if (!branch)
                continue;
            const row = workbenchRow(list, "merge-metro-row");
            const color = branchColor(branch);
            row.style.setProperty("--lane-color", color);
            const badge = workbenchElement("span", "count-pill branch-pill", branch);
            const sha = workbenchElement("code", "mono", (commit.sha || commit.commit_id).slice(0, 8));
            const message = workbenchElement("span", "merge-metro-message", commit.message || commit.subject || commit.summary || "Commit");
            const inspect = workbenchButton("As-Of", "btn btn-quiet", () => openEntry(commit));
            inspect.setAttribute("aria-label", "Inspect commit " + sha.textContent);
            row.append(sha, message, badge, inspect);
            rows.push(row);
        }
        if (!rows.length) {
            const empty = workbenchRow(list, "muted");
            empty.textContent = "No recent commits for these branches.";
            rows.push(empty);
        }
        list.replaceChildren(...rows);
    });
}
function workbenchDiffStatus(entry) {
    switch (entry.status?.toLowerCase()) {
        case "added":
        case "created": return "added";
        case "deleted":
        case "removed": return "removed";
        case "conflict":
        case "conflicted": return "conflict";
        default: return "modified";
    }
}
function openWorkbenchSymbol(entry, path, name) {
    const open = byId("merge-symbol-inspector");
    if (open?.open)
        open.close();
    const dialog = workbenchElement("dialog", "merge-symbol-inspector");
    dialog.id = "merge-symbol-inspector";
    dialog.setAttribute("aria-label", "Symbol diff for " + name);
    const notes = workbenchElement("p", "mono muted", path);
    const lines = (entry.diff_lines ?? entry.lines ?? []).map(line => typeof line === "string" ? line : line.text ?? line.content ?? line.line ?? "");
    const original = entry.old_source ?? entry.before;
    const revised = entry.new_source ?? entry.after;
    if (!lines.length && (original !== undefined || revised !== undefined)) {
        if (original !== undefined)
            lines.push("Before", original);
        if (revised !== undefined)
            lines.push("After", revised);
    }
    const diff = workbenchElement("pre", "diff-code", entry.diff || lines.join("\n") || "No line diff reported.");
    const close = workbenchButton("Close", "btn", () => dialog.close());
    dialog.append(workbenchElement("h2", "", name), notes, diff, close);
    dialog.addEventListener("close", () => dialog.remove(), { once: true });
    document.body.append(dialog);
    dialog.showModal();
}
function renderWorkbenchDiff(view) {
    const list = byId("merge-diff-cards");
    if (!list)
        return;
    const query = byId("merge-search-input")?.value.trim().toLowerCase() ?? "";
    const data = view?.payload;
    const empty = byId("merge-diff-empty");
    if (empty)
        empty.hidden = Boolean(view);
    if (!view || !data) {
        const summary = view?.error || (view ? "Loading symbol diff…" : "Select two branches to compare.");
        setText("merge-summary-text", summary);
        workbenchUpdate("merge-diff-cards", [summary, view?.key], target => {
            target.replaceChildren();
            if (view?.error)
                target.append(workbenchButton("Retry", "btn", () => {
                    const repo = currentRepo();
                    if (repo?.repo_id !== view.repoId)
                        return;
                    workbenchMerge = undefined;
                    renderWorkbenchMerge(repo, workbenchRecentCommits(repo));
                }));
        });
        return;
    }
    const changes = data.changes ?? data.symbols ?? data.files?.flatMap(file => (file.symbols ?? [])
        .map(symbol => ({ ...symbol, path: symbol.path || file.path || file.new_path || file.old_path }))) ?? [];
    const conflicts = Array.isArray(data.conflicts) ? data.conflicts : [];
    const keyFor = (entry) => entry.symbol_id || entry.id
        || JSON.stringify([entry.path || entry.container_path || entry.old_path, entry.name || entry.display_name]);
    const rows = new Map(changes.map(entry => [keyFor(entry), entry]));
    const conflictKeys = new Set(conflicts.map(keyFor));
    for (const entry of conflicts) {
        if (!rows.has(keyFor(entry)))
            rows.set(keyFor(entry), { ...entry, status: entry.status || "conflict" });
    }
    const grouped = new Map();
    let added = 0;
    let modified = 0;
    let removed = 0;
    let conflicted = 0;
    for (const [key, entry] of rows) {
        const change = workbenchDiffStatus(entry);
        const conflict = Boolean(entry.conflict || entry.conflicted || change === "conflict" || conflictKeys.has(key));
        if (change === "added")
            added++;
        else if (change === "modified")
            modified++;
        else if (change === "removed")
            removed++;
        if (conflict)
            conflicted++;
        const path = entry.path || entry.container_path || entry.old_path || "Other symbols";
        const name = entry.display_name || entry.name || entry.symbol_id || "Symbol";
        if (workbenchConflictFilter && !conflict)
            continue;
        if (query && ![path, name, entry.kind ?? "", entry.symbol_id ?? ""].some(value => value.toLowerCase().includes(query)))
            continue;
        const group = grouped.get(path) ?? [];
        group.push({ entry, conflict, name });
        grouped.set(path, group);
    }
    const impact = data.impact_summary ?? data.impact ?? data;
    const conflictCount = data.conflict_count ?? (typeof data.conflicts === "number" ? data.conflicts : conflicted);
    const reportsConflicts = data.conflict_count != null || data.conflicts != null || conflicted > 0;
    const exactKinds = !data.truncated || [impact.symbols_added, impact.symbols_modified, impact.symbols_removed]
        .every(count => count != null);
    const counts = [
        intFmt.format(impact.symbols_added ?? added) + " added",
        intFmt.format(impact.symbols_modified ?? modified) + " modified",
        intFmt.format(impact.symbols_removed ?? removed) + " removed",
    ];
    if (reportsConflicts) {
        counts.push(intFmt.format(conflictCount) + (conflictCount === 1 ? " conflict" : " conflicts"));
    }
    const showing = data.truncated ? intFmt.format(changes.length) + " of "
        + (data.total_changes == null ? "more" : intFmt.format(data.total_changes)) + " changes loaded" : "";
    setText("merge-summary-text", [exactKinds ? counts.join(" · ") : "Loaded changes · " + counts.join(" · "), showing]
        .filter(Boolean).join(" · "));
    workbenchUpdate("merge-diff-cards", [view.key, data, query, workbenchConflictFilter], target => {
        const groups = [...grouped.entries()].sort(([left], [right]) => left.localeCompare(right)).map(([path, entries]) => {
            const section = workbenchElement("section", "merge-diff-group");
            section.append(workbenchElement("h3", "mono", path));
            for (const { entry, conflict, name } of entries) {
                const change = workbenchDiffStatus(entry);
                const sign = { added: "+", modified: "~", removed: "-", conflict: "!" }[change];
                const tone = { added: "stat-add", modified: "stat-mod", removed: "stat-del", conflict: "stat-del" }[change];
                const card = workbenchButton("", "merge-diff-card", () => openWorkbenchSymbol(entry, path, name));
                card.dataset.change = change;
                card.append(workbenchElement("span", tone, sign), workbenchElement("strong", "mono", name), workbenchElement("span", "muted", entry.kind || "symbol"));
                if (conflict)
                    card.append(workbenchElement("span", "count-pill stat-del", "Conflict"));
                section.append(card);
            }
            return section;
        });
        if (groups.length) {
            target.replaceChildren(...groups);
            return;
        }
        const conflictMessage = reportsConflicts
            ? (conflictCount > 0 ? "No matching conflict details." : "No conflicts reported for this comparison.")
            : "Conflict details are unavailable for this comparison.";
        target.replaceChildren(workbenchElement("p", "muted", workbenchConflictFilter ? conflictMessage : "No matching symbol changes."));
    });
}
async function fetchWorkbenchDiff(view, target, source, signal) {
    const base = "/v1/repos/" + encodeURIComponent(view.repoId);
    try {
        const params = new URLSearchParams({ from: target, to: source, max_bytes: "1048576" });
        let response = await apiFetch(base + "/diff?" + params, signal);
        if ([404, 405, 501].includes(response.status)
            || (response.ok && !response.headers.get("content-type")?.includes("json"))) {
            const legacy = new URLSearchParams({ base: target, branch: source, max_symbols: "200" });
            response = await apiFetch(base + "/branches/diff?" + legacy, signal);
        }
        if (!response.ok)
            throw new Error("Could not load the symbol diff (HTTP " + response.status + ").");
        const payload = await response.json();
        if (signal.aborted || workbenchMerge !== view)
            return;
        view.payload = payload.result ?? payload;
        workbenchDiffCache.set(view.key, view.payload);
        if (workbenchDiffCache.size > 16) {
            const oldest = workbenchDiffCache.keys().next().value;
            if (oldest !== undefined)
                workbenchDiffCache.delete(oldest);
        }
    }
    catch (error) {
        if (signal.aborted || workbenchMerge !== view)
            return;
        view.error = error instanceof Error ? error.message : "Could not load the symbol diff.";
    }
    if (!signal.aborted && workbenchMerge === view)
        renderWorkbenchDiff(view);
}
function renderWorkbenchMerge(repo, commits) {
    const target = byId("merge-target-select");
    const source = byId("merge-source-select");
    if (!target || !source)
        return;
    if (!repo) {
        for (const select of [target, source])
            updateWorkbenchMergeSelect(select, [], "", false);
        workbenchMerge?.controller?.abort();
        workbenchMerge = undefined;
        workbenchMergeRepo = undefined;
        renderWorkbenchMetro([], "", "", "", "");
        renderWorkbenchDiff(undefined);
        return;
    }
    const branches = repo.branches ?? [];
    const targetDefault = branches.find(branch => branch.name === "main")?.name
        || branches.find(branch => branch.is_default)?.name || "main";
    const sourceDefault = branches.find(branch => branch.name !== targetDefault && !branch.is_default && !branch.merged
        && !branch.merged_into && !branch.is_backup && !branch.is_tracking && branch.name !== "origin-main")?.name
        || "origin-main";
    const names = [...new Set([...branches.map(branch => branch.name), targetDefault, sourceDefault])];
    const preserve = workbenchMergeRepo === repo.repo_id;
    updateWorkbenchMergeSelect(target, names, targetDefault, preserve);
    updateWorkbenchMergeSelect(source, names, sourceDefault, preserve);
    workbenchMergeRepo = repo.repo_id;
    const head = (name) => workbenchBranchHead(branches.find(branch => branch.name === name));
    const targetHead = head(target.value);
    const sourceHead = head(source.value);
    renderWorkbenchMetro(commits, target.value, source.value, targetHead, sourceHead);
    const key = JSON.stringify([repo.repo_id, target.value, source.value, targetHead, sourceHead]);
    if (workbenchMerge?.key === key)
        return;
    workbenchMerge?.controller?.abort();
    byId("merge-symbol-inspector")?.close();
    const view = { repoId: repo.repo_id, key, payload: workbenchDiffCache.get(key) };
    workbenchMerge = view;
    if (target.value === source.value)
        view.payload = { changes: [], conflict_count: 0 };
    renderWorkbenchDiff(view);
    if (view.payload)
        return;
    const controller = new AbortController();
    view.controller = controller;
    void fetchWorkbenchDiff(view, target.value, source.value, controller.signal);
}
function initWorkbenchMerge() {
    const target = byId("merge-target-select");
    const source = byId("merge-source-select");
    const compare = () => {
        const repo = currentRepo();
        renderWorkbenchMerge(repo, workbenchRecentCommits(repo));
    };
    target?.addEventListener("change", compare);
    source?.addEventListener("change", compare);
    byId("merge-swap-btn")?.addEventListener("click", () => {
        if (!target || !source || target.disabled || source.disabled)
            return;
        [target.value, source.value] = [source.value, target.value];
        compare();
    });
    for (const [id, conflictsOnly] of [["merge-filter-all", false], ["merge-filter-conflicts", true]]) {
        byId(id)?.addEventListener("click", () => {
            workbenchConflictFilter = conflictsOnly;
            byId("merge-filter-all")?.setAttribute("aria-pressed", String(!conflictsOnly));
            byId("merge-filter-conflicts")?.setAttribute("aria-pressed", String(conflictsOnly));
            renderWorkbenchDiff(workbenchMerge);
        });
    }
    byId("merge-search-input")?.addEventListener("input", () => renderWorkbenchDiff(workbenchMerge));
}

// ---- modals.ts
class HttpError extends Error {
    status;
    constructor(message, status) {
        super(message);
        this.status = status;
    }
}
function on(id, event, listener) {
    byId(id)?.addEventListener(event, listener);
}
const repoPath = (id) => "/v1/repos/" + encodeURIComponent(id);
function errorMessage(error) {
    return error instanceof Error ? error.message : String(error);
}
function textElement(tag, value, className) {
    const node = document.createElement(tag);
    node.textContent = value;
    if (className)
        node.className = className;
    return node;
}
function setMessage(node, message, tone) {
    node.textContent = message;
    node.hidden = !message;
    if (tone)
        node.dataset.tone = tone;
}
function httpError(response, data) {
    const fallback = response.status === 429
        ? "Too many requests. Try again later."
        : "Server returned HTTP " + response.status + ".";
    return new HttpError(data?.error?.message || fallback, response.status);
}
async function readJson(response) {
    return await response.json().catch(() => null);
}
function modalRetryDelay(header, retries) {
    const value = header?.trim() ?? "";
    if (/^\d+$/.test(value))
        return Number(value) * 1000;
    if (/^[A-Za-z]{3}/.test(value)) {
        const retryAt = Date.parse(value);
        if (Number.isFinite(retryAt))
            return Math.max(0, retryAt - Date.now());
    }
    return 1000 * 2 ** retries;
}
function waitForModalRetry(delayMs, signal) {
    return new Promise((resolve, reject) => {
        signal?.throwIfAborted();
        const timer = setTimeout(() => {
            signal?.removeEventListener("abort", abort);
            resolve();
        }, delayMs);
        function abort() {
            clearTimeout(timer);
            reject(signal?.reason);
        }
        signal?.addEventListener("abort", abort, { once: true });
    });
}
function modalRetryMessage(delayMs) {
    const seconds = Math.ceil(delayMs / 1000);
    return seconds > 0
        ? "Server is busy. Retrying in " + seconds + "s…"
        : "Server is busy. Retrying…";
}
async function fetchModal(path, init, onRetry) {
    const maxRetries = 3;
    const maxWaitMs = 15_000;
    for (let retries = 0;; retries += 1) {
        const response = await fetch(path, init);
        if (response.status !== 429 || retries === maxRetries)
            return response;
        const delayMs = modalRetryDelay(response.headers.get("Retry-After"), retries);
        // Leave longer server-directed waits to the user instead of retrying before the deadline.
        if (delayMs > maxWaitMs)
            return response;
        void response.body?.cancel().catch(() => { });
        onRetry?.(delayMs);
        try {
            await waitForModalRetry(delayMs, init.signal);
        }
        finally {
            onRetry?.(null);
        }
    }
}
async function request(path, method = "GET", payload, signal, onRetry) {
    const headers = { ...authHeaders() };
    if (payload)
        headers["Content-Type"] = "application/json";
    const response = await fetchModal(path, {
        method, headers, body: payload && JSON.stringify(payload), cache: "no-store", redirect: "error", signal: signal ?? null
    }, onRetry);
    const data = await readJson(response);
    if (!response.ok)
        throw httpError(response, data);
    return data ?? {};
}
// Sends one raw binary slice: no base64, no JSON wrapper, only the bytes of this chunk in memory.
async function putChunk(path, body, signal, onRetry) {
    const response = await fetchModal(path, {
        method: "PUT",
        headers: { ...authHeaders(), "Content-Type": "application/octet-stream" },
        body, cache: "no-store", redirect: "error", signal
    }, onRetry);
    if (!response.ok)
        throw httpError(response, await readJson(response));
}
// Pre-flight filter: only regenerable, VCS and dependency folders are skipped, decided from
// path metadata before any file bytes are read. Every real repository file is uploaded.
const skippedParts = new Set([
    ".git", "node_modules", "target", "dist", "build", "out", ".next", ".nuxt", ".turbo", ".venv",
    "venv", "env", "__pycache__", ".pytest_cache", ".mypy_cache", ".cache", "vendor", "Pods",
    "DerivedData", ".gradle", ".terraform", ".cargo", ".idea", ".vscode", "coverage", ".sace",
    ".DS_Store"
]);
// A folder containing any of these gets "Sync dependencies after import" checked.
const manifestNames = new Set([
    "package.json", "package-lock.json", "pnpm-lock.yaml", "yarn.lock", "bun.lockb", "Cargo.toml",
    "Cargo.lock", "pyproject.toml", "poetry.lock", "uv.lock", "requirements.txt", "composer.json",
    "composer.lock", "go.mod", "Gemfile"
]);
const mib = 1024 * 1024;
const gib = 1024 * mib;
// Safety guard matching the server streaming limit; beyond it use the Git URL tab or the CLI.
const maxUploadBytes = 10 * gib;
const maxUploadFiles = 200000;
// Used when the server does not announce its chunk size.
const defaultChunkBytes = 5 * mib;
// Files streamed in parallel; each file sends its chunks sequentially.
const fileConcurrency = 4;
function formatCount(count) {
    return count.toLocaleString("en-US");
}
function formatBytes(bytes) {
    const units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let value = bytes;
    let unit = 0;
    while (value >= 1024 && unit < units.length - 1) {
        value /= 1024;
        unit += 1;
    }
    return (unit ? value.toFixed(1) : String(value)) + " " + units[unit];
}
function countNoun(count, noun) {
    return formatCount(count) + " " + noun + (count === 1 ? "" : "s");
}
function formatChunk(bytes) {
    return Number.isInteger(bytes / mib) ? bytes / mib + " MiB" : formatBytes(bytes);
}
function isSkippedPath(path) {
    return path.split("/").some(part => skippedParts.has(part));
}
function addFile(folder, file, path) {
    if (!path || isSkippedPath(path)) {
        folder.skipped += 1;
        folder.skippedBytes += file.size;
        return;
    }
    folder.files.push({ file, path });
    folder.bytes += file.size;
    if (manifestNames.has(path.slice(path.lastIndexOf("/") + 1)))
        folder.manifests += 1;
}
// Walks a File System Access directory handle, pruning skipped folders before descending,
// so a multi-gigabyte node_modules or target folder is never enumerated.
async function readHandle(folder, handle, prefix, isCurrent) {
    for await (const child of handle.values()) {
        if (!isCurrent())
            return;
        if (skippedParts.has(child.name)) {
            if (child.kind === "directory")
                folder.skippedDirs += 1;
            else
                folder.skipped += 1;
            continue;
        }
        const path = prefix + child.name;
        if (child.kind === "file")
            addFile(folder, await child.getFile(), path);
        else if (child.kind === "directory")
            await readHandle(folder, child, path + "/", isCurrent);
    }
}
function readEntries(reader) {
    return new Promise((resolve, reject) => reader.readEntries(resolve, reject));
}
function isFileEntry(entry) {
    return entry.isFile;
}
function isDirectoryEntry(entry) {
    return entry.isDirectory;
}
async function readEntry(folder, entry, prefix = "") {
    if (skippedParts.has(entry.name)) {
        if (entry.isDirectory)
            folder.skippedDirs += 1;
        else
            folder.skipped += 1;
        return;
    }
    const path = prefix + entry.name;
    if (isFileEntry(entry)) {
        const file = await new Promise((resolve, reject) => entry.file(resolve, reject));
        addFile(folder, file, path);
    }
    else if (isDirectoryEntry(entry)) {
        const reader = entry.createReader();
        for (;;) {
            const batch = await readEntries(reader);
            if (!batch.length)
                break;
            for (const child of batch)
                await readEntry(folder, child, path + "/");
        }
    }
}
function slug(raw) {
    return (raw || "").toLowerCase().replace(/\.git$/, "").replace(/[^a-z0-9._-]+/g, "-")
        .replace(/^[.-]+|-+$/g, "").slice(0, 64);
}
// Best-effort description of where uploaded bytes land; empty when the endpoint is unavailable.
async function blobStatusText() {
    try {
        const data = await request("/v1/blobs/status");
        const status = data.blobs || data.blob_store || data.store || data;
        const chunk = Number(status.chunk_size_bytes || data.chunk_size_bytes) || defaultChunkBytes;
        const backend = String(status.backend || status.kind || status.type || "").toLowerCase();
        const bucket = status.bucket || status.s3_bucket;
        const size = " in " + formatChunk(chunk) + " chunks";
        if (bucket)
            return "Streaming to S3 bucket \"" + bucket + "\"" + size;
        if (backend === "s3")
            return "Streaming to S3" + size;
        return "Streaming to local blob store" + size;
    }
    catch {
        return "";
    }
}
async function copyText(text, host) {
    try {
        await navigator.clipboard.writeText(text);
        return true;
    }
    catch {
        const area = document.createElement("textarea");
        area.value = text;
        area.setAttribute("readonly", "");
        Object.assign(area.style, { position: "fixed", opacity: "0", pointerEvents: "none" });
        host.append(area);
        area.select();
        let copied = false;
        try {
            copied = document.execCommand("copy");
        }
        catch {
            copied = false;
        }
        area.remove();
        return copied;
    }
}
async function importFinished(repoId, progress) {
    const deadline = Date.now() + 30 * 60 * 1000;
    while (Date.now() < deadline) {
        try {
            const data = await request(repoPath(repoId) + "/import-status", "GET", undefined, undefined, delayMs => progress(delayMs === null ? "Checking import status…" : modalRetryMessage(delayMs)));
            const status = data.import;
            if (status?.state === "succeeded")
                return;
            if (status?.state === "failed")
                throw new Error(status.error || "The import failed.");
            if (status?.phase === "importing")
                progress("Importing into SACE symbol graph…");
        }
        catch (error) {
            if (!(error instanceof HttpError && error.status === 404))
                throw error;
        }
        await new Promise(resolve => setTimeout(resolve, 1200));
    }
    throw new Error("The import is still running. Check the repository list shortly.");
}
function inputValue(id) {
    return byId(id)?.value.trim() ?? "";
}
function initAdd() {
    const dialog = byId("add-dialog");
    const summary = byId("folder-summary");
    const submit = byId("add-submit");
    if (!dialog || !summary || !submit)
        return;
    const form = byId("add-form") ?? dialog.querySelector("form");
    const input = byId("folder-input");
    const banner = byId("add-status");
    const syncDeps = byId("folder-sync-deps");
    const syncDepsRow = syncDeps?.closest("label");
    if (syncDeps && syncDepsRow) {
        Object.assign(syncDepsRow.style, {
            display: "flex", gap: "8px", alignItems: "flex-start", marginTop: "10px", fontSize: "13px",
            cursor: "pointer"
        });
        syncDeps.style.marginTop = "2px";
    }
    summary.classList.add("folder-summary", "count-pill");
    summary.style.backgroundColor = "var(--sace-status-success-surface)";
    summary.style.color = "var(--sace-status-success)";
    const gitTab = byId("add-tab-git");
    if (gitTab)
        gitTab.textContent = "From Git / GitHub";
    const folderTab = byId("add-tab-folder");
    if (folderTab)
        folderTab.textContent = "Upload Local Folder";
    const tabs = ["git", "folder"];
    let mode = "git";
    let folder;
    let customName = false;
    let busy = false;
    let scanning = false;
    let selection = 0;
    let activeUpload;
    let blobStatusLoaded = false;
    const storeLine = textElement("p", "", "blob-store-status muted");
    storeLine.hidden = true;
    Object.assign(storeLine.style, { margin: "6px 0 0", fontSize: "12px" });
    const limits = byId("folder-limits");
    if (limits)
        limits.after(storeLine);
    else
        summary.before(storeLine);
    const preflight = textElement("div", "", "preflight-card");
    preflight.setAttribute("role", "status");
    Object.assign(preflight.style, {
        display: "none", gap: "6px", marginTop: "10px", padding: "10px 12px", borderRadius: "8px",
        border: "1px solid var(--sace-border-subtle)", fontSize: "13px"
    });
    summary.after(preflight);
    const progressBox = textElement("div", "", "upload-progress");
    progressBox.setAttribute("role", "status");
    progressBox.setAttribute("aria-live", "polite");
    Object.assign(progressBox.style, { display: "none", gap: "6px", marginTop: "10px" });
    const progressBar = document.createElement("progress");
    progressBar.max = 1;
    progressBar.value = 0;
    Object.assign(progressBar.style, { width: "100%", accentColor: "var(--sace-accent-primary)" });
    const progressText = textElement("p", "", "upload-progress-text mono");
    progressText.style.margin = "0";
    const cancelUpload = textElement("button", "Cancel upload", "btn btn-quiet");
    cancelUpload.type = "button";
    cancelUpload.style.justifySelf = "start";
    progressBox.append(progressBar, progressText, cancelUpload);
    if (banner)
        banner.before(progressBox);
    else
        preflight.after(progressBox);
    function suggestName() {
        if (customName)
            return;
        const raw = mode === "git"
            ? inputValue("add-url").split(/[?\x23]/, 1)[0]?.replace(/\/+$/, "").split(/[/:]/).pop()
            : folder?.name || inputValue("add-root").replace(/[\\/]+$/, "").split(/[\\/]/).pop();
        const id = byId("add-id");
        if (id)
            id.value = slug(raw);
    }
    function setMode(next) {
        mode = next;
        for (const tab of tabs) {
            const button = byId("add-tab-" + tab);
            if (!button)
                continue;
            const active = mode === tab;
            button.setAttribute("aria-selected", String(active));
            button.tabIndex = active ? 0 : -1;
            const panel = byId(button.getAttribute("aria-controls") ?? "");
            if (panel) {
                panel.hidden = !active;
                for (const field of panel.querySelectorAll("input, select, textarea"))
                    field.disabled = !active;
            }
        }
        if (banner)
            setMessage(banner, "");
        if (mode === "folder")
            refreshBlobStatus();
        suggestName();
    }
    function refreshBlobStatus() {
        if (blobStatusLoaded)
            return;
        blobStatusLoaded = true;
        void blobStatusText().then(text => setMessage(storeLine, text, "info"));
    }
    function updateSubmit() {
        if (submit)
            submit.disabled = busy || (mode === "folder" && (scanning || !!folder?.blocked));
    }
    function setProgress(message) {
        if (banner)
            setMessage(banner, message, "info");
    }
    function showError(message) {
        if (banner)
            setMessage(banner, message, "bad");
    }
    function line(text, className) {
        const node = textElement("p", text, className);
        node.style.margin = "0";
        return node;
    }
    function ceilingPanel(next) {
        const panel = textElement("div", "", "preflight-warning");
        panel.setAttribute("role", "alert");
        Object.assign(panel.style, {
            display: "grid", gap: "8px", marginTop: "4px", padding: "10px 12px", borderRadius: "8px",
            background: "var(--sace-status-warning-surface)", color: "var(--sace-status-warning)",
            borderInlineStart: "3px solid var(--sace-status-warning)"
        });
        const reason = line("Even after auto-skipping, this folder still has " + countNoun(next.files.length, "source file")
            + " (" + formatBytes(next.bytes) + "). Browser uploads are capped at " + formatCount(maxUploadFiles)
            + " files / " + formatBytes(maxUploadBytes) + " per upload. Use one of these instead:");
        const gitButton = textElement("button", "Clone from Git URL", "btn btn-primary");
        gitButton.type = "button";
        gitButton.style.justifySelf = "start";
        gitButton.addEventListener("click", () => {
            if (busy)
                return;
            setMode("git");
            updateSubmit();
            byId("add-url")?.focus();
        });
        const command = "sace up /path/to/" + (next.name || "repo");
        const code = textElement("code", command, "mono");
        Object.assign(code.style, {
            padding: "4px 8px", borderRadius: "6px", border: "1px solid var(--sace-border-subtle)",
            userSelect: "all", overflowWrap: "anywhere"
        });
        const copy = textElement("button", "Copy command", "btn btn-quiet");
        copy.type = "button";
        copy.addEventListener("click", async () => {
            const copied = await copyText(command, dialog ?? document.body);
            copy.textContent = copied ? "Copied!" : "Copy failed — select the command";
            setTimeout(() => { copy.textContent = "Copy command"; }, 2000);
        });
        const cli = textElement("div", "", "preflight-cli");
        Object.assign(cli.style, { display: "flex", flexWrap: "wrap", gap: "8px", alignItems: "center" });
        cli.append(code, copy);
        panel.append(textElement("strong", "Too large for a browser upload"), reason, gitButton, cli);
        return panel;
    }
    function renderPreflight(next) {
        preflight.replaceChildren();
        if (!next) {
            preflight.style.display = "none";
            return;
        }
        next.blocked = next.files.length > maxUploadFiles || next.bytes > maxUploadBytes;
        const ready = line("Ready to upload: " + countNoun(next.files.length, "file")
            + " (" + formatBytes(next.bytes) + ")", "preflight-ready");
        ready.style.fontWeight = "600";
        let skippedText = "Auto-skipped (regenerable/deps/git): " + countNoun(next.skipped, "file")
            + " (" + formatBytes(next.skippedBytes) + ")";
        if (next.skippedDirs)
            skippedText += " + " + countNoun(next.skippedDirs, "folder");
        preflight.append(ready, line(skippedText, "preflight-skipped muted"));
        if (next.manifests) {
            preflight.append(line("Found " + countNoun(next.manifests, "dependency manifest")
                + " or lockfile.", "muted"));
        }
        if (next.blocked)
            preflight.append(ceilingPanel(next));
        preflight.style.display = "grid";
    }
    function chooseFolder(next) {
        folder = next;
        summary?.classList.add("tone-good");
        if (summary)
            setMessage(summary, next.name, "good");
        renderPreflight(next);
        if (syncDeps)
            syncDeps.checked = next.manifests > 0;
        if (banner)
            setMessage(banner, "");
        suggestName();
        updateSubmit();
    }
    function emptyFolder(name) {
        return {
            name, files: [], bytes: 0, skipped: 0, skippedBytes: 0, skippedDirs: 0, manifests: 0, blocked: false
        };
    }
    // Shared by the directory picker and drag-and-drop: walks one folder, ignoring stale scans.
    async function scanFolder(name, walk) {
        const currentSelection = ++selection;
        const isCurrent = () => selection === currentSelection;
        const next = emptyFolder(name);
        scanning = true;
        updateSubmit();
        if (summary)
            setMessage(summary, "Scanning " + name + "…");
        try {
            await walk(next, isCurrent);
            if (isCurrent())
                chooseFolder(next);
        }
        catch {
            if (isCurrent()) {
                // Never leave the previous folder selected under a failed scan.
                folder = undefined;
                renderPreflight(undefined);
                if (summary)
                    setMessage(summary, "");
                showError("The browser could not read the selected folder.");
            }
        }
        finally {
            if (isCurrent()) {
                scanning = false;
                updateSubmit();
            }
        }
    }
    async function pickDirectory() {
        let handle;
        try {
            handle = await window.showDirectoryPicker({ mode: "read" });
        }
        catch (error) {
            const name = error instanceof Error ? error.name : "";
            if (name === "AbortError")
                return;
            if (name === "SecurityError" || name === "TypeError") {
                input?.click();
                return;
            }
            showError("The browser could not open the folder picker.");
            return;
        }
        if (busy)
            return;
        await scanFolder(handle.name, (next, isCurrent) => readHandle(next, handle, "", isCurrent));
    }
    function showProgress(visible) {
        progressBox.style.display = visible ? "grid" : "none";
        cancelUpload.disabled = false;
    }
    function renderProgress(stats) {
        const seconds = Math.max((performance.now() - stats.started) / 1000, 0.001);
        progressBar.max = Math.max(stats.totalBytes, 1);
        progressBar.value = stats.bytes;
        progressText.textContent = formatCount(stats.files) + " / " + formatCount(stats.totalFiles) + " files · "
            + (stats.bytes / mib).toFixed(1) + " / " + (stats.totalBytes / mib).toFixed(1) + " MiB · "
            + (stats.bytes / mib / seconds).toFixed(1) + " MiB/s";
    }
    // Streams every file as raw binary slices: a session is opened, up to `fileConcurrency` files
    // stream at once (chunks of one file go in order), then the server assembles and imports.
    async function uploadFolder(upload, repoId, interval, syncDepsOn) {
        const controller = new AbortController();
        const signal = controller.signal;
        let cancelled = false;
        activeUpload = () => {
            cancelled = true;
            controller.abort();
        };
        let uploadId;
        let completing = false;
        let waitingRequests = 0;
        const reportUploadRetry = delayMs => {
            waitingRequests += delayMs === null ? -1 : 1;
            setProgress(waitingRequests > 0 ? "Server is busy. Waiting to retry upload requests…" : "");
        };
        const stats = {
            files: 0, totalFiles: upload.files.length, bytes: 0, totalBytes: upload.bytes, started: performance.now()
        };
        let lastRender = 0;
        const progress = (force) => {
            const now = performance.now();
            if (!force && now - lastRender < 100)
                return;
            lastRender = now;
            renderProgress(stats);
        };
        showProgress(true);
        progress(true);
        try {
            const session = await request("/v1/repos/uploads", "POST", {
                repo_id: repoId,
                auto_sync_interval_seconds: interval > 0 ? interval : null,
                init_git: true,
                sync_deps: syncDepsOn
            }, signal, reportUploadRetry);
            uploadId = session.upload_id || session.id;
            if (!uploadId)
                throw new Error("The server did not open an upload session.");
            const chunkSize = Math.max(1, Number(session.chunk_size_bytes) || defaultChunkBytes);
            const base = "/v1/repos/uploads/" + encodeURIComponent(uploadId);
            async function streamFile(entry) {
                const { file, path } = entry;
                const total = file.size;
                let offset = 0;
                // do/while so a 0-byte file still sends one empty final chunk.
                do {
                    if (signal.aborted)
                        throw new Error("Upload cancelled.");
                    const end = Math.min(offset + chunkSize, total);
                    const isFinal = end >= total;
                    await putChunk(base + "/files?path=" + encodeURIComponent(path) + "&offset=" + offset
                        + "&total=" + total + "&final=" + isFinal, file.slice(offset, end), signal, reportUploadRetry);
                    stats.bytes += end - offset;
                    offset = end;
                    progress(false);
                } while (offset < total);
                stats.files += 1;
                progress(false);
            }
            let nextIndex = 0;
            async function worker() {
                try {
                    while (nextIndex < upload.files.length) {
                        const entry = upload.files[nextIndex];
                        nextIndex += 1;
                        if (entry)
                            await streamFile(entry);
                    }
                }
                catch (error) {
                    // Stop sibling streams; the first failure is what Promise.all reports.
                    controller.abort();
                    throw error;
                }
            }
            const workers = Math.min(fileConcurrency, upload.files.length);
            await Promise.all(Array.from({ length: workers }, () => worker()));
            progress(true);
            completing = true;
            cancelUpload.disabled = true;
            progressText.textContent = "Finalizing upload…";
            await request(base + "/complete", "POST", {}, undefined, reportUploadRetry);
        }
        catch (error) {
            if (uploadId && !completing) {
                void request("/v1/repos/uploads/" + encodeURIComponent(uploadId), "DELETE").catch(() => { });
            }
            if (cancelled)
                throw new Error("Upload cancelled. Partial files were discarded on the server.");
            throw error;
        }
        finally {
            activeUpload = undefined;
            showProgress(false);
        }
    }
    function openAddDialog() {
        if (!dialog || dialog.open)
            return;
        if (!busy) {
            selection += 1;
            form?.reset();
            folder = undefined;
            scanning = false;
            customName = false;
            if (summary)
                setMessage(summary, "");
            renderPreflight(undefined);
            showProgress(false);
            setProgress("");
            blobStatusLoaded = false;
            setMode("git");
            refreshBlobStatus();
            updateSubmit();
        }
        dialog.showModal();
        if (!busy)
            byId("add-url")?.focus();
    }
    async function submitAdd(event) {
        event.preventDefault();
        if (busy || (mode === "folder" && scanning))
            return;
        const repoId = inputValue("add-id");
        if (!/^[A-Za-z0-9_-][A-Za-z0-9._-]*$/.test(repoId)) {
            showError("Enter a repository name using letters, numbers, dots, dashes or underscores.");
            return;
        }
        const fromGit = mode === "git";
        const gitUrl = inputValue("add-url");
        const tokenInput = byId("add-git-token");
        const gitToken = tokenInput?.value.trim();
        const root = inputValue("add-root");
        const sync = byId("add-interval")?.value ?? "";
        const interval = Number(sync);
        const upload = fromGit ? undefined : folder;
        if (fromGit && (!gitUrl || /\s/.test(gitUrl)))
            return showError("Enter a Git clone URL.");
        if (!fromGit && !upload && !root)
            return showError("Choose a folder or enter a server path.");
        if (upload && !upload.files.length)
            return showError("The selected folder has no eligible files.");
        if (upload?.blocked) {
            return showError("This folder is too large for a browser upload. Clone it from a Git URL or use the sace CLI.");
        }
        if (sync && (!Number.isInteger(interval) || interval < 0 || interval > 86400)) {
            return showError("Enter a sync interval from 1 to 86400 seconds, or choose manual sync.");
        }
        busy = true;
        updateSubmit();
        if (banner)
            setMessage(banner, "");
        try {
            if (upload) {
                await uploadFolder(upload, repoId, interval, !!syncDeps?.checked);
                setProgress("Importing into SACE symbol graph…");
            }
            else {
                const payload = { repo_id: repoId, import: true, async_import: true };
                if (interval > 0)
                    payload.auto_sync_secs = interval;
                if (fromGit) {
                    payload.git_url = gitUrl;
                    if (gitToken)
                        payload.git_token = gitToken;
                }
                else {
                    payload.repo_root = root;
                }
                const progressMessage = fromGit ? "Cloning from Git…" : "Importing into SACE symbol graph…";
                setProgress(progressMessage);
                await request("/v1/repos", "POST", payload, undefined, delayMs => {
                    setProgress(delayMs === null ? progressMessage : modalRetryMessage(delayMs));
                });
                if (tokenInput)
                    tokenInput.value = "";
            }
            await importFinished(repoId, setProgress);
            await poll();
            setRepo(repoId);
            setTab("graph");
            if (dialog?.open)
                dialog.close();
        }
        catch (error) {
            setProgress("");
            showError(errorMessage(error));
        }
        finally {
            busy = false;
            updateSubmit();
        }
    }
    async function dropFolder(event) {
        event.preventDefault();
        if (zone)
            delete zone.dataset.drag;
        if (busy)
            return;
        const entries = Array.from(event.dataTransfer?.items ?? [], item => item.webkitGetAsEntry?.())
            .filter((entry) => !!entry);
        const root = entries[0];
        if (entries.length !== 1 || !root || !isDirectoryEntry(root))
            return showError("Drop one folder to upload.");
        await scanFolder(root.name, async (next, isCurrent) => {
            const reader = root.createReader();
            for (;;) {
                const batch = await readEntries(reader);
                if (!batch.length || !isCurrent())
                    break;
                for (const entry of batch)
                    await readEntry(next, entry);
            }
        });
    }
    dialogs.openAdd = openAddDialog;
    cancelUpload.addEventListener("click", () => {
        if (!activeUpload)
            return;
        activeUpload();
        cancelUpload.disabled = true;
        progressText.textContent = "Cancelling upload…";
    });
    for (const tab of tabs) {
        on("add-tab-" + tab, "click", event => {
            event.preventDefault();
            if (!busy) {
                setMode(tab);
                updateSubmit();
            }
        });
        on("add-tab-" + tab, "keydown", event => {
            if (busy || !["ArrowLeft", "ArrowRight"].includes(event.key))
                return;
            event.preventDefault();
            const next = tab === "git" ? "folder" : "git";
            setMode(next);
            updateSubmit();
            byId("add-tab-" + next)?.focus();
        });
    }
    on("add-close", "click", event => {
        event.preventDefault();
        dialog.close();
    });
    on("add-id", "input", () => { customName = !!inputValue("add-id"); });
    on("add-url", "input", suggestName);
    on("add-root", "input", suggestName);
    if (form)
        form.addEventListener("submit", submitAdd);
    if (!form || submit.type !== "submit" || submit.form !== form)
        on("add-submit", "click", submitAdd);
    on("folder-pick-btn", "click", event => {
        event.preventDefault();
        if (busy)
            return;
        // Feature-detect synchronously so non-Chromium browsers open the input within the click.
        if (typeof window.showDirectoryPicker === "function")
            void pickDirectory();
        else
            input?.click();
    });
    on("folder-input", "change", () => {
        const files = input?.files;
        const first = files?.[0];
        if (busy || !files || !first)
            return;
        selection += 1;
        scanning = false;
        const next = emptyFolder(first.webkitRelativePath.split("/")[0] || "folder");
        // Metadata only (path + size): no file bytes are read until the user submits.
        for (const file of files) {
            addFile(next, file, file.webkitRelativePath.split("/").slice(1).join("/") || file.name);
        }
        chooseFolder(next);
    });
    const zone = byId("folder-dropzone");
    zone?.addEventListener("dragover", event => {
        event.preventDefault();
        zone.dataset.drag = String(!busy);
        if (event.dataTransfer)
            event.dataTransfer.dropEffect = busy ? "none" : "copy";
    });
    zone?.addEventListener("dragleave", event => {
        if (!(event.relatedTarget instanceof Node && zone.contains(event.relatedTarget)))
            delete zone.dataset.drag;
    });
    zone?.addEventListener("drop", event => void dropFolder(event));
}
function initResolve() {
    const dialog = byId("resolve-dialog");
    const summary = byId("resolve-summary");
    const submit = byId("resolve-submit");
    const message = byId("resolve-status");
    const gitOption = byId("resolve-opt-git");
    const saceOption = byId("resolve-opt-sace");
    if (!dialog || !summary || !submit || !message || !gitOption || !saceOption)
        return;
    message.setAttribute("role", "status");
    const recommended = gitOption instanceof HTMLInputElement ? gitOption.labels?.[0] : undefined;
    recommended?.append(" (Recommended)");
    let repoId;
    let strategy = "use_git";
    let busy = false;
    function select(next) {
        strategy = next;
        for (const [node, selected] of [[gitOption, next === "use_git"], [saceOption, next === "keep_sace"]]) {
            if (!node)
                continue;
            const radio = node instanceof HTMLInputElement ? node : node.querySelector("input");
            if (radio)
                radio.checked = selected;
            else
                node.setAttribute("aria-pressed", String(selected));
            const option = node.closest(".resolve-option");
            if (option)
                option.dataset.selected = String(selected);
        }
    }
    dialogs.openResolve = function openResolveDialog() {
        if (!dialog || !summary || !submit || !message || dialog.open || busy)
            return;
        const repo = currentRepo();
        const sync = repo?.git_sync;
        if (!repo || !sync || !["conflict", "diverged"].includes(sync.state ?? ""))
            return;
        repoId = repo.repo_id;
        summary.textContent = (sync.ahead ?? 0) + " ahead · " + (sync.behind ?? 0)
            + " behind origin-main · " + (sync.conflicts ?? 0) + " symbol conflicts";
        select("use_git");
        submit.disabled = false;
        setMessage(message, "");
        dialog.showModal();
    };
    gitOption.addEventListener("click", () => { if (!busy)
        select("use_git"); });
    saceOption.addEventListener("click", () => { if (!busy)
        select("keep_sace"); });
    on("resolve-close", "click", event => {
        event.preventDefault();
        dialog.close();
    });
    async function resolveSync(event) {
        event.preventDefault();
        if (!submit || !message || submit.disabled || !repoId)
            return;
        busy = true;
        submit.disabled = true;
        setMessage(message, "Resolving Git sync…", "info");
        try {
            const result = await request(repoPath(repoId) + "/git/resolve", "POST", { strategy }, undefined, delayMs => setMessage(message, delayMs === null ? "Resolving Git sync…" : modalRetryMessage(delayMs), "info"));
            setMessage(message, "Resolved! Saved backup as " + result.backup_ref, "good");
        }
        catch (error) {
            setMessage(message, errorMessage(error), "bad");
            submit.disabled = false;
            return;
        }
        finally {
            busy = false;
        }
        await poll();
    }
    if (submit.type === "submit" && submit.form)
        submit.form.addEventListener("submit", resolveSync);
    else
        submit.addEventListener("click", resolveSync);
}
function protection(branch) {
    if (branch.is_default || branch.name === "main")
        return "default";
    if (branch.is_tracking || branch.name === "origin-main")
        return "Git remote";
    if (branch.is_protected || branch.is_backup || branch.name.startsWith("backup/"))
        return "backup";
    return "";
}
function initBranches() {
    const drawer = byId("branches-drawer");
    const list = byId("branches-list");
    const search = byId("branches-search");
    const bulk = byId("branches-bulk-delete");
    const notice = byId("branches-status");
    if (!drawer || !list || !search || !bulk || !notice)
        return;
    notice.setAttribute("role", "status");
    const checked = new Set();
    let repoId;
    let branches = [];
    let deleting = false;
    function updateBulk() {
        if (bulk)
            bulk.disabled = deleting || !checked.size;
    }
    async function deleteBranches(names) {
        if (deleting || !repoId || !notice)
            return;
        const allowed = new Set(branches.filter(branch => !protection(branch)).map(branch => branch.name));
        const targets = names.filter(name => allowed.has(name));
        if (!targets.length)
            return;
        deleting = true;
        let deleted = 0;
        const failures = [];
        setMessage(notice, "Deleting branches…", "info");
        renderBranches();
        for (const name of targets) {
            const encoded = name.split("/").map(encodeURIComponent).join("/");
            try {
                await request(repoPath(repoId) + "/branches/" + encoded, "DELETE", undefined, undefined, delayMs => setMessage(notice, delayMs === null ? "Deleting branches…" : modalRetryMessage(delayMs), "info"));
                branches = branches.filter(branch => branch.name !== name);
                checked.delete(name);
                deleted += 1;
            }
            catch (error) {
                failures.push(name + " (" + errorMessage(error) + ")");
            }
        }
        deleting = false;
        renderBranches();
        const count = "Deleted " + deleted + (deleted === 1 ? " branch." : " branches.");
        setMessage(notice, failures.length ? count + " Could not delete " + failures.join(", ") + "." : count, failures.length ? "bad" : "good");
        await poll();
    }
    function rowButton(label, action) {
        const button = textElement("button", label, "btn btn-quiet");
        button.type = "button";
        button.addEventListener("click", action);
        return button;
    }
    function rowTag() {
        return list?.matches("ul, ol") ? "li" : "div";
    }
    function branchRow(branch) {
        const badge = protection(branch);
        const row = textElement(rowTag(), "", "branch-row");
        const dot = textElement("span", "", "dot branch-dot");
        dot.style.backgroundColor = branchColor(branch.name);
        dot.setAttribute("aria-hidden", "true");
        const name = textElement("code", branch.name, "mono branch-name");
        const sha = textElement("code", branch.commit_id?.slice(0, 7) || "—", "mono branch-sha");
        const pill = textElement("span", badge || (branch.commits_ahead ?? 0) + " ahead", "count-pill branch-pill stat-ahead");
        const stats = textElement("span", "", "branch-stats");
        stats.append(textElement("span", "+" + (branch.symbols_added ?? 0), "stat-add"), " ", textElement("span", "~" + (branch.symbols_modified ?? 0), "stat-mod"), " ", textElement("span", "-" + (branch.symbols_removed ?? 0), "stat-del"));
        const activity = textElement("span", (branch.last_agent_id || "Unknown agent")
            + " · " + relTime(branch.last_commit_ms), "branch-meta");
        const actions = textElement("span", "", "branch-actions");
        const diff = rowButton("Diff", () => {
            closeDrawer();
            void openBranchDiff(branch.name);
        });
        diff.setAttribute("aria-label", "Diff " + branch.name);
        actions.append(diff);
        if (badge !== "Git remote" && badge !== "backup") {
            const exportPr = rowButton("Export PR", () => {
                closeDrawer();
                dialogs.openExportPr?.(branch.name);
            });
            exportPr.setAttribute("aria-label", "Export PR for " + branch.name);
            actions.append(exportPr);
        }
        row.append(dot, name, sha, pill, stats, activity, actions);
        if (!badge) {
            const checkbox = document.createElement("input");
            checkbox.type = "checkbox";
            checkbox.checked = checked.has(branch.name);
            checkbox.disabled = deleting;
            checkbox.setAttribute("aria-label", "Select " + branch.name);
            checkbox.addEventListener("change", () => {
                if (checkbox.checked)
                    checked.add(branch.name);
                else
                    checked.delete(branch.name);
                updateBulk();
            });
            const remove = rowButton("✕", () => { void deleteBranches([branch.name]); });
            remove.disabled = deleting;
            remove.setAttribute("aria-label", "Delete " + branch.name);
            row.prepend(checkbox);
            remove.classList.add("branch-delete");
            actions.append(remove);
        }
        return row;
    }
    function renderBranches() {
        if (!list || !search)
            return;
        const title = byId("branches-count-title");
        if (title)
            title.textContent = "Branches (" + branches.length + ")";
        const filter = search.value.trim().toLowerCase();
        const visible = branches.filter(branch => branch.name.toLowerCase().includes(filter));
        if (visible.length)
            list.replaceChildren(...visible.map(branchRow));
        else
            list.replaceChildren(textElement(list.matches("ul, ol") ? "li" : "p", filter ? "No matching branches." : "No branches.", "muted"));
        updateBulk();
    }
    function closeDrawer() {
        if (!drawer)
            return;
        if (typeof drawer.close === "function")
            drawer.close();
        else
            drawer.hidden = true;
    }
    dialogs.openBranches = function openBranchesDrawer() {
        const repo = currentRepo();
        if (!repo || !drawer || !search || !notice)
            return;
        if (!deleting) {
            if (drawer.open || (typeof drawer.showModal !== "function" && !drawer.hidden && repoId === repo.repo_id))
                return;
            repoId = repo.repo_id;
            branches = repo.branches ?? [];
            search.value = "";
            checked.clear();
            setMessage(notice, "");
            renderBranches();
        }
        if (typeof drawer.showModal === "function") {
            if (!drawer.open)
                drawer.showModal();
        }
        else {
            drawer.hidden = false;
        }
        search.focus();
    };
    search.addEventListener("input", renderBranches);
    bulk.addEventListener("click", event => {
        event.preventDefault();
        void deleteBranches(Array.from(checked));
    });
    on("branches-close", "click", closeDrawer);
}
function safeHttpUrl(raw) {
    if (!raw)
        return null;
    try {
        const parsed = new URL(raw);
        return parsed.protocol === "https:" || parsed.protocol === "http:" ? parsed.href : null;
    }
    catch {
        return null;
    }
}
function exportableBranches(branches, requested) {
    const names = [];
    const seen = new Set();
    const add = (name) => {
        if (!name || seen.has(name))
            return;
        seen.add(name);
        names.push(name);
    };
    if (requested)
        add(requested);
    const defaultBranch = branches.find(branch => branch.is_default || branch.name === "main");
    if (defaultBranch)
        add(defaultBranch.name);
    for (const branch of branches) {
        const kind = protection(branch);
        if (kind === "Git remote" || kind === "backup")
            continue;
        add(branch.name);
    }
    if (!names.length)
        add("main");
    return names;
}
function renderExportSlice(slice) {
    const card = textElement("article", "", "export-pr-slice");
    const head = textElement("div", "", "export-pr-slice-head");
    head.append(textElement("code", slice.branch, "mono"), textElement("span", "→", "muted"), textElement("code", slice.base_branch, "mono"), textElement("code", slice.git_sha.slice(0, 8), "export-pr-slice-meta"));
    const counts = [
        countNoun(slice.symbols.length, "symbol"),
        countNoun(slice.files_written.length, "file written"),
    ];
    if (slice.files_deleted.length)
        counts.push(countNoun(slice.files_deleted.length, "file deleted"));
    card.append(head, textElement("span", counts.join(" · "), "export-pr-slice-meta"));
    const prHref = safeHttpUrl(slice.pr_url);
    if (prHref) {
        const link = textElement("a", "Open PR: " + prHref, "export-pr-link");
        link.href = prHref;
        link.target = "_blank";
        link.rel = "noopener noreferrer";
        card.append(link);
    }
    const compareHref = safeHttpUrl(slice.compare_url);
    if (compareHref && compareHref !== prHref) {
        const link = textElement("a", "Compare branch: " + compareHref, "export-pr-link");
        link.href = compareHref;
        link.target = "_blank";
        link.rel = "noopener noreferrer";
        card.append(link);
    }
    if (slice.instructions) {
        card.append(textElement("p", slice.instructions, "export-pr-instructions"));
    }
    return card;
}
function initExportPr() {
    const dialog = byId("export-pr-dialog");
    const form = byId("export-pr-form");
    const refSelect = byId("export-pr-ref");
    const baseHint = byId("export-pr-base-hint");
    const roleNote = byId("export-pr-role-note");
    const titleInput = byId("export-pr-title-input");
    const prefixInput = byId("export-pr-branch-prefix");
    const draftCheck = byId("export-pr-draft");
    const stackCheck = byId("export-pr-stack");
    const pushCheck = byId("export-pr-push");
    const openPrCheck = byId("export-pr-open-pr");
    const dryRunCheck = byId("export-pr-dry-run");
    const status = byId("export-pr-status");
    const resultBox = byId("export-pr-result");
    const submit = byId("export-pr-submit");
    if (!dialog || !form || !refSelect || !draftCheck || !stackCheck || !pushCheck || !openPrCheck || !dryRunCheck
        || !status || !resultBox || !submit)
        return;
    const modal = dialog;
    const exportForm = form;
    const refEl = refSelect;
    const draftEl = draftCheck;
    const stackEl = stackCheck;
    const pushEl = pushCheck;
    const openPrEl = openPrCheck;
    const dryRunEl = dryRunCheck;
    const statusEl = status;
    const resultEl = resultBox;
    const submitEl = submit;
    let repoId;
    let busy = false;
    function syncOptions() {
        const dry = dryRunEl.checked;
        pushEl.disabled = busy || dry;
        if (dry) {
            openPrEl.disabled = true;
        }
        else {
            if (!pushEl.checked)
                openPrEl.checked = false;
            openPrEl.disabled = busy || !pushEl.checked;
        }
        draftEl.disabled = busy;
        stackEl.disabled = busy;
        dryRunEl.disabled = busy;
        refEl.disabled = busy || !refEl.options.length;
        if (titleInput)
            titleInput.disabled = busy;
        if (prefixInput)
            prefixInput.disabled = busy;
        submitEl.disabled = busy || !repoId;
        submitEl.textContent = busy
            ? (dry ? "Running dry run…" : "Exporting PR…")
            : (dry ? "Preview export" : "Export PR");
    }
    function renderReport(report) {
        resultEl.replaceChildren();
        if (!report.slices.length) {
            resultEl.hidden = true;
            setMessage(statusEl, "No changes ahead of base to export.", "info");
            return;
        }
        const summary = report.dry_run
            ? "Dry run prepared " + countNoun(report.slices.length, "PR slice") + "."
            : report.pushed
                ? "Exported and pushed " + countNoun(report.slices.length, "PR slice") + "."
                : "Prepared " + countNoun(report.slices.length, "local PR branch") + ".";
        setMessage(statusEl, summary, "good");
        resultEl.replaceChildren(...report.slices.map(renderExportSlice));
        resultEl.hidden = false;
    }
    function closeExportDialog() {
        if (modal.open)
            modal.close();
    }
    dialogs.openExportPr = function openExportPrDialog(branchName) {
        const repo = currentRepo();
        if (!repo)
            return;
        if (!busy) {
            repoId = repo.repo_id;
            exportForm.reset();
            pushEl.checked = true;
            openPrEl.checked = true;
            const choices = exportableBranches(repo.branches ?? [], branchName);
            refEl.replaceChildren(...choices.map(name => new Option(name, name)));
            refEl.value = branchName && choices.includes(branchName) ? branchName : (choices[0] ?? "main");
            if (baseHint) {
                const tracking = repo.git_sync?.tracking_ref || "origin-main";
                baseHint.textContent = "Repository: " + repo.repo_id + " · Base tracking ref: " + tracking;
            }
            if (roleNote) {
                const readOnly = getLatestStatus()?.auth_summary?.caller_role === "read";
                roleNote.textContent = readOnly
                    ? "Read-only session: exporting a PR requires a commit or admin access key. Sign out and log in with a commit/admin token, or run sace pr in your terminal."
                    : "";
                roleNote.hidden = !readOnly;
            }
            setMessage(statusEl, "");
            resultEl.replaceChildren();
            resultEl.hidden = true;
            syncOptions();
        }
        if (!modal.open)
            modal.showModal();
        refEl.focus();
    };
    async function submitExportPr(event) {
        event.preventDefault();
        if (busy || !repoId)
            return;
        const selectedRef = refEl.value.trim();
        const title = titleInput?.value.trim() ?? "";
        const prefix = prefixInput?.value.trim() ?? "";
        const dryRun = dryRunEl.checked;
        const push = !dryRun && pushEl.checked;
        const openPr = push && openPrEl.checked;
        const payload = {
            draft: draftEl.checked,
            stack: stackEl.checked,
            dry_run: dryRun,
            push,
            open_pr: openPr,
        };
        if (selectedRef)
            payload.ref = selectedRef;
        if (title)
            payload.title = title;
        if (prefix)
            payload.branch_prefix = prefix;
        busy = true;
        resultEl.replaceChildren();
        resultEl.hidden = true;
        const progressText = dryRun ? "Running PR export dry run…" : "Exporting PR…";
        setMessage(statusEl, progressText, "info");
        syncOptions();
        try {
            const reply = await request(repoPath(repoId) + "/git/pr", "POST", payload, undefined, delayMs => setMessage(statusEl, delayMs === null ? progressText : modalRetryMessage(delayMs), "info"));
            if (reply.report) {
                renderReport(reply.report);
                if (!reply.report.dry_run)
                    await poll();
            }
            else {
                setMessage(statusEl, "Export completed.", "good");
            }
        }
        catch (error) {
            if (error instanceof HttpError && error.status === 403) {
                setMessage(statusEl, "Permission denied (read-only access key). Exporting a PR requires a commit or admin token — sign out and log in with a commit/admin key, or run sace pr in your terminal.", "bad");
            }
            else if (error instanceof HttpError && error.status === 401) {
                setMessage(statusEl, "Authentication required. Sign in with a commit or admin access key to export a PR.", "bad");
            }
            else {
                setMessage(statusEl, errorMessage(error), "bad");
            }
        }
        finally {
            busy = false;
            syncOptions();
        }
    }
    pushEl.addEventListener("change", syncOptions);
    dryRunEl.addEventListener("change", syncOptions);
    on("export-pr-close", "click", event => {
        event.preventDefault();
        closeExportDialog();
    });
    on("export-pr-cancel", "click", event => {
        event.preventDefault();
        closeExportDialog();
    });
    exportForm.addEventListener("submit", submitExportPr);
}
/** Openers registered by each dialog's init; they close over that dialog's DOM state. */
const dialogs = {};
function openAddDialog() {
    dialogs.openAdd?.();
}
function initModals() {
    initAdd();
    initResolve();
    initBranches();
    initExportPr();
    initHeaderSync();
    on("hdr-export-pr-btn", "click", () => dialogs.openExportPr?.());
    on("repo-add-quick", "click", openAddDialog);
    on("sync-chip", "click", () => dialogs.openResolve?.());
    on("branches-open-btn", "click", () => dialogs.openBranches?.());
}
function initHeaderSync() {
    const button = byId("hdr-sync-git-btn");
    const status = byId("hdr-sync-status");
    if (!button)
        return;
    const label = button.textContent;
    let clearTimer;
    const setSyncNotice = (message, tone, autoHideMs) => {
        clearTimeout(clearTimer);
        if (status) {
            setMessage(status, message, tone);
            status.title = message;
            if (autoHideMs && message) {
                clearTimer = setTimeout(() => setMessage(status, ""), autoHideMs);
            }
        }
    };
    button.addEventListener("click", async () => {
        const repository = currentRepo();
        if (!repository || button.disabled)
            return;
        if (["conflict", "diverged"].includes(repository.git_sync?.state ?? "")) {
            dialogs.openResolve?.();
            return;
        }
        button.disabled = true;
        button.setAttribute("aria-busy", "true");
        button.textContent = "Syncing…";
        setSyncNotice("", "info");
        try {
            await request(repoPath(repository.repo_id) + "/git/pull", "POST", {});
            button.title = "Git sync complete";
            setSyncNotice("Synced", "good", 4000);
        }
        catch (error) {
            const detail = error instanceof HttpError && error.status === 403
                ? "Sync requires a commit/admin key"
                : errorMessage(error);
            button.title = detail;
            setSyncNotice(detail, "bad");
        }
        finally {
            await poll();
            button.textContent = label;
            button.disabled = false;
            button.removeAttribute("aria-busy");
        }
        if (currentRepo()?.repo_id === repository.repo_id)
            dialogs.openResolve?.();
    });
}

// ---- main.ts
/** Dashboard entry point: wires the late-bound hooks between modules and boots each page section. */
function main() {
    hooks.renderGraph = renderGraph;
    hooks.renderFeed = renderHistoryFeed;
    hooks.renderServer = renderServer;
    hooks.closeInspector = closeInspector;
    hooks.onLiveCommit = onLiveCommit;
    hooks.openAddDialog = openAddDialog;
    hooks.renderWorkbench = renderWorkbench;
    initInspector();
    initWorkbench();
    initServer();
    initModals();
    startCore();
}
// The inline script sits at the end of <body>, so the shell DOM is parsed; still wait for
// DOMContentLoaded so every element exists before the first listener is attached.
if (document.readyState === "loading")
    document.addEventListener("DOMContentLoaded", main, { once: true });
else
    main();
})();

