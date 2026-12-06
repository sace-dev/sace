use sha2::{Digest, Sha256};
use std::sync::OnceLock;

// The dashboard sources live in `crates/sace-server/ui/` as real CSS / HTML / TypeScript files.
// `ui/dist/app.js` is the checked-in output of `node crates/sace-server/ui/build.mjs`, so
// `cargo build` stays pure Rust; `cargo xtask check-ui` verifies the bundle is fresh.
const TOKENS_CSS: &str = include_str!("../../../../assets/design-tokens/tokens.css");

const BASE_CSS: &str = include_str!("../../ui/base.css");
const GRAPH_CSS: &str = include_str!("../../ui/graph.css");
const PAGES_CSS: &str = include_str!("../../ui/pages.css");
const OVERLAYS_CSS: &str = include_str!("../../ui/overlays.css");
const SHELL_HTML: &str = include_str!("../../ui/shell.html");
const APP_JS: &str = include_str!("../../ui/dist/app.js");

pub(crate) fn script_body() -> &'static str {
    APP_JS
}

pub(crate) fn rendered_html() -> &'static str {
    static HTML: OnceLock<String> = OnceLock::new();
    HTML.get_or_init(|| {
        [
            r#"<!doctype html>
<html lang="en" data-theme="dark">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>SACE — Apollo Workbench</title>
<link rel="icon" type="image/svg+xml" href="/favicon.svg">
<style>
"#,
            TOKENS_CSS,
            BASE_CSS,
            GRAPH_CSS,
            PAGES_CSS,
            OVERLAYS_CSS,
            "</style>\n</head>\n<body class=\"auth-locked\">",
            SHELL_HTML,
            "<script>",
            script_body(),
            "</script>\n</body>\n</html>\n",
        ]
        .concat()
    })
}

pub(crate) fn csp_header() -> &'static str {
    static CSP: OnceLock<String> = OnceLock::new();
    CSP.get_or_init(|| {
        let digest = crate::git_clone::base64_std(&Sha256::digest(script_body().as_bytes()));
        format!(
            "default-src 'none'; connect-src 'self'; img-src 'self'; style-src 'unsafe-inline'; \
             script-src 'sha256-{digest}'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::{
        APP_JS, BASE_CSS, GRAPH_CSS, OVERLAYS_CSS, PAGES_CSS, SHELL_HTML, TOKENS_CSS, csp_header,
        rendered_html, script_body,
    };
    use sha2::{Digest, Sha256};
    use std::collections::BTreeSet;

    fn assert_contains_all(haystack: &str, needles: &[&str], what: &str) {
        for needle in needles {
            assert!(haystack.contains(needle), "missing {what}: {needle}");
        }
    }

    fn assert_contains_none(haystack: &str, needles: &[&str], what: &str) {
        for needle in needles {
            assert!(!haystack.contains(needle), "stale {what}: {needle}");
        }
    }

    #[test]
    fn dashboard_assembles_styles_script_and_required_dom() {
        let html = rendered_html();
        assert_eq!(html.matches("<style>").count(), 1);
        assert_eq!(html.matches("<script>").count(), 1);
        let (_, style) = html.split_once("<style>\n").expect("inline style");
        let (style, _) = style.split_once("</style>").expect("style end");
        let mut remaining = style;
        for part in [TOKENS_CSS, BASE_CSS, GRAPH_CSS, PAGES_CSS, OVERLAYS_CSS] {
            assert!(!part.trim().is_empty());
            remaining = remaining.strip_prefix(part).expect("ordered style module");
        }
        assert!(remaining.is_empty());

        let (_, script) = html.split_once("<script>").expect("inline script");
        let (script, _) = script.split_once("</script>").expect("script end");
        assert_eq!(script, script_body());
        assert_eq!(script, APP_JS);
        let body = script
            .strip_prefix("(() => {\n\"use strict\";\n")
            .expect("bundle IIFE prefix");
        let body = body.strip_suffix("})();\n\n").expect("bundle IIFE suffix");
        let mut cursor = 0;
        for module in [
            "core",
            "inspector",
            "graph",
            "server",
            "workbench",
            "modals",
            "main",
        ] {
            let marker = format!("// ---- {module}.ts\n");
            let offset = body[cursor..]
                .find(&marker)
                .expect("bundle sections in topological module order");
            cursor += offset + marker.len();
        }

        for id in [
            "apollo-ribbon",
            "sidebar-repos",
            "commits-slideover",
            "tab-graph",
            "panel-graph",
            "tab-merge",
            "panel-merge",
            "tab-policy",
            "panel-policy",
            "tab-activity",
            "tab-server",
            "auth-gate",
            "graph-main-sticky",
            "inspector-drawer",
            "commit-drawer",
            "drawer-impact-strip",
            "outline-list",
            "add-dialog",
            "resolve-dialog",
            "branches-drawer",
            "export-pr-dialog",
            "export-pr-form",
            "export-pr-ref",
            "export-pr-submit",
            "export-pr-status",
            "export-pr-result",
            "hdr-sync-status",
        ] {
            assert_eq!(
                html.matches(&format!("id=\"{id}\"")).count(),
                1,
                "DOM ID {id}"
            );
        }
    }

    #[test]
    fn dashboard_renders_bracketed_apollo_wordmarks() {
        let html = rendered_html();
        for class in ["brand-wordmark", "auth-wordmark"] {
            let (_, svg) = html
                .split_once(&format!(r#"<svg class="{class}""#))
                .unwrap_or_else(|| panic!("missing {class} SVG"));
            let (svg, _) = svg.split_once("</svg>").expect("wordmark SVG end");
            let (attributes, paths) = svg.split_once('>').expect("wordmark SVG start");
            assert!(
                attributes.contains(r#"viewBox="2.05 0 1060 260""#),
                "wrong Apollo viewBox for {class}"
            );
            assert_contains_all(
                paths,
                &[
                    r#"transform="translate(16 5)" d="M124 10"#,
                    r#"transform="translate(-12 5)" d="M984 10"#,
                ],
                class,
            );
        }
    }

    #[test]
    fn csp_allows_only_the_exact_script_hash() {
        let digest = crate::git_clone::base64_std(&Sha256::digest(script_body().as_bytes()));
        let expected = format!("script-src 'sha256-{digest}'");
        let actual = csp_header()
            .split(';')
            .map(str::trim)
            .find(|directive| directive.starts_with("script-src "));
        assert_eq!(actual, Some(expected.as_str()));
    }

    #[test]
    fn dashboard_uses_canonical_tokens_for_hex_colors() {
        let (before, after) = rendered_html()
            .split_once(TOKENS_CSS)
            .expect("canonical tokens");
        for markup in [before, after] {
            for (offset, _) in markup.match_indices('#') {
                let suffix = &markup[offset + 1..];
                let digits = suffix.bytes().take_while(u8::is_ascii_hexdigit).count();
                let ends_token = suffix.as_bytes().get(digits).is_none_or(|next| {
                    !next.is_ascii_alphanumeric() && !matches!(next, b'-' | b'_')
                });
                assert!(
                    !matches!(digits, 3 | 4 | 6 | 8) || !ends_token,
                    "raw hex color outside canonical tokens: #{}",
                    &suffix[..digits]
                );
            }
        }
    }

    #[test]
    fn stylesheets_shell_and_bundle_contain_no_hash_characters() {
        for (name, source) in [
            ("base.css", BASE_CSS),
            ("graph.css", GRAPH_CSS),
            ("pages.css", PAGES_CSS),
            ("overlays.css", OVERLAYS_CSS),
            ("shell.html", SHELL_HTML),
            ("dist/app.js", APP_JS),
        ] {
            assert!(
                !source.contains('#'),
                "{name} must use Apollo tokens, not '#'"
            );
        }
    }

    #[test]
    fn base_styles_define_shared_dashboard_chrome() {
        assert_contains_all(
            BASE_CSS,
            &[
                ".topbar",
                ".topbar-inner",
                ".brand-wordmark",
                ".repo-picker",
                ".tab-nav",
                ".server-health-pill",
                ".btn",
                ".btn-icon",
                ".btn-primary",
                ".conn-pill",
                "body.auth-locked .topbar",
                "body.auth-locked .shell",
                "body.auth-locked .auth-bar",
                ".context-strip",
                ".sync-chip",
                ".sync-resolve",
                ".kpi-grid",
                ".kpi-card",
                ".kpi-bars",
                ".kpi-bar",
                ".pill-good",
                ".pill-warn",
                ".pill-bad",
                ".pill-info",
                ".pill-accent",
                ".pill-neutral",
                ".dot",
                ".field-input::placeholder",
                "max-width: 1360px",
                "max-width: 1080px",
                "max-width: 720px",
            ],
            "base CSS rule",
        );
    }

    #[test]
    fn graph_styles_include_workspace_chrome_and_motion_preferences() {
        assert_contains_all(
            GRAPH_CSS,
            &[
                ".activity-split",
                ".graph-card",
                ".card-head",
                ".scroll-badge",
                ".seg-toggle",
                ".graph-viewport",
                ".graph-rail-head",
                ".graph-time-axis",
                ".graph-rail-main",
                ".graph-main-sticky",
                ".graph-rail-lanes",
                ".rail-lane",
                "[data-scrolled-x=\"true\"] .graph-seam",
                ".graph-scroll-body",
                ".dag-edge-glow",
                ".dag-ripple",
                ".jump-latest-btn[hidden]",
                ".graph-footer",
                ".minimap-track",
                ".minimap-tick",
                ".minimap-window",
                ".graph-history-bar",
                ".history-merged-toggle[aria-checked=\"true\"]",
                ".history-count-pill",
                ".history-load-older",
                ".dag-git-zone",
                ".dag-git-bridge",
                ".dag-merge-outer",
                ".dag-pill-bg",
                ".rail-merged-badge",
                ".feed-badge-merge",
                ".feed-badge-git",
                ".feed-load-older",
                "(prefers-reduced-motion: reduce)",
            ],
            "graph style",
        );
    }

    #[test]
    fn page_styles_cover_both_pages() {
        assert!(
            PAGES_CSS.contains(
                ".tools-summary {\n  display: grid;\n  grid-template-columns: repeat(2, minmax(0, 1fr));"
            ),
            "SGP tool-call stats stay a 2x2 grid so labels never ellipsize"
        );
        let (_, label_rule) = PAGES_CSS
            .split_once(".tools-stat-label {")
            .unwrap_or_default();
        let (label_rule, _) = label_rule.split_once('}').unwrap_or_default();
        assert!(label_rule.contains("white-space: normal;"));
        assert!(!label_rule.contains("ellipsis"));
        assert_contains_all(
            PAGES_CSS,
            &[
                ".feed-card",
                ".feed-list",
                ".feed-row:hover",
                ".feed-row.selected",
                ".feed-msg",
                ".server-page",
                ".bento-top",
                ".metric-tile",
                ".tile-spark",
                ".slot-pip",
                ".seg-meter-track",
                ".lane-row",
                ".machines-grid",
                ".bento-bottom",
                ".repo-item",
                ".adapter-chip",
                ".tool-row",
                ".tool-bar",
                ".ram-breakdown",
                ".ram-group-fill",
                ".window-seg button[aria-pressed=\"true\"]",
                ".tools-span",
                ".tools-summary",
                ".tools-stat-label",
                ".tools-activity",
                ".activity-bar",
                ".tools-tab[aria-selected=\"true\"]",
                ".agent-row",
            ],
            "page selector",
        );
    }

    #[test]
    fn overlays_define_drawer_dialog_gate_and_diff_v4_surfaces() {
        assert_contains_all(
            OVERLAYS_CSS,
            &[
                ".commit-drawer-wrap",
                ".commit-backdrop",
                ".drawer-impact-strip",
                ".outline-rail",
                ".outline-item",
                ".downstream-card",
                ".diff-stage",
                ".sym-impact",
                ".diff-ln-old",
                ".diff-ln-new",
                r#".commit-drawer[data-wrap="true"] .diff-line-code"#,
                ".diff-split-grid",
                ".dialog::backdrop",
                ".add-dialog",
                r#".folder-dropzone[data-drag="true"]"#,
                ".folder-summary",
                ".server-path-details",
                ".resolve-banner",
                r#".resolve-option[data-selected="true"]"#,
                ".branches-drawer",
                ".branch-bulk-bar",
                ".auth-gate",
                ".gate-theme-btn",
                ".auth-card",
                ".outline-filters",
                ".outline-file-label",
                ".sym-block",
                ".sig-diff",
                ".caller-impact",
                ".caller-adapted",
                ".fold-toggle",
                ".pure-fold",
                ".reorder-fold",
                ".move-detail",
                ".extract-flow",
                ".scope-pill",
                ".topo-strip",
                ".topo-flow",
                ".topo-wire",
                r#".topo-flow[data-dir="merge"] .topo-wire"#,
                ".file-card-head",
                ".chore-bar",
                ".unchanged-divider",
                ".impact-section-head",
                ".tok-add",
                ".tok-del",
                ".dl-gap",
                r#".commit-drawer [data-cat="api"]"#,
                "--sace-brand-terracotta",
                "--sace-brand-ochre",
                "--sace-brand-teal",
                "--sace-sage-500",
            ],
            "overlay selector or Apollo token",
        );
    }

    #[test]
    fn shell_contains_required_hooks_once() {
        let mut seen = BTreeSet::new();
        for id in SHELL_HTML
            .split(" id=\"")
            .skip(1)
            .map(|tail| tail.split('"').next().expect("DOM ID"))
        {
            assert!(seen.insert(id), "duplicate DOM ID {id}");
        }
        for id in [
            "apollo-ribbon",
            "sidebar-repos",
            "commits-slideover",
            "tab-graph",
            "panel-graph",
            "tab-merge",
            "panel-merge",
            "tab-policy",
            "panel-policy",
            "tab-activity",
            "tab-server",
            "commit-drawer",
            "folder-dropzone",
            "folder-limits",
            "folder-input",
            "folder-pick-btn",
            "folder-summary",
            "folder-sync-deps",
            "add-dialog",
            "add-form",
            "add-submit",
            "add-status",
            "add-id",
            "resolve-dialog",
            "branches-drawer",
            "minimap-track",
            "graph-jump-latest",
            "kpi-compute-num",
            "ram-breakdown",
            "ram-groups",
            "tools-window-all",
            "tools-span",
            "tools-summary",
            "tools-activity",
            "tools-view-agent",
            "agents-list",
        ] {
            assert_eq!(
                SHELL_HTML.matches(&format!("id=\"{id}\"")).count(),
                1,
                "expected exactly one element with id {id}"
            );
        }
    }

    #[test]
    fn workbench_defaults_to_graph_and_has_explicit_login_controls() {
        assert_contains_all(
            SHELL_HTML,
            &[
                r#"id="tab-graph" class="tab-btn" role="tab" type="button" aria-selected="true" aria-controls="panel-graph""#,
                r#"<div id="panel-graph" role="tabpanel" aria-labelledby="tab-graph">"#,
                r#"role="tabpanel" aria-labelledby="tab-merge" hidden"#,
                r#"role="tabpanel" aria-labelledby="tab-policy" hidden"#,
                r#"class="auth-card-title">Login to SACE</h1>"#,
                r#"<label for="gate-token">Access key</label>"#,
                r#"aria-controls="auth">Login</button>"#,
            ],
            "workbench markup",
        );
        assert_contains_all(
            APP_JS,
            &[
                r#"|| "graph";"#,
                r#"? "Sign out" : "Login""#,
                "status?.auth_summary",
                "repo?.policy",
            ],
            "workbench behavior",
        );
    }

    #[test]
    fn token_kpi_card_has_single_metric_rhythm() {
        assert!(SHELL_HTML.contains("SGP TOKENS"));
        assert!(!SHELL_HTML.contains("TOKENS &amp; SERVER"));
        assert!(!SHELL_HTML.contains("kpi-compute-badge"));
        for window in ["15m", "1h", "24h", "7d", "all"] {
            assert!(SHELL_HTML.contains(&format!("id=\"tools-window-{window}\"")));
        }
    }

    #[test]
    fn folder_upload_help_matches_streaming_upload() {
        assert_contains_all(
            SHELL_HTML,
            &[
                "Skips only regenerable folders (.git, node_modules, target, .venv, dist, build).",
                "large lockfiles, and binary assets in raw 5 MiB chunks",
                "server blob store (local or S3)",
                r#"<input id="folder-sync-deps" type="checkbox" checked>"#,
                "Sync dependencies after import",
            ],
            "upload help",
        );
        assert_contains_none(
            SHELL_HTML,
            &["files over 2 MiB", "100 MiB / 10,000 files"],
            "upload limit",
        );
    }

    #[test]
    fn bundle_is_global_free_and_safe_to_embed() {
        assert_contains_none(
            APP_JS,
            &[
                "innerHTML",
                "MutationObserver",
                "decorateFeed",
                "wrapFeed",
                "saceOpenGitCommit",
                "__saceV3",
            ],
            "bundle pattern",
        );
        for line in APP_JS.lines().map(str::trim_start) {
            assert!(
                !line.starts_with("import ") && !line.starts_with("export "),
                "module syntax left in the bundle: {line}"
            );
        }
    }

    #[test]
    fn main_wires_modules_through_typed_hooks() {
        assert_contains_all(
            APP_JS,
            &[
                "hooks.renderGraph = renderGraph",
                "hooks.renderFeed = renderHistoryFeed",
                "hooks.renderServer = renderServer",
                "hooks.closeInspector = closeInspector",
                "hooks.onLiveCommit = onLiveCommit",
                "hooks.openAddDialog = openAddDialog",
                "hooks.renderWorkbench = renderWorkbench",
                "startCore()",
            ],
            "main wiring",
        );
    }

    #[test]
    fn core_polls_windowed_status_and_renders_token_kpi() {
        assert_contains_all(
            APP_JS,
            &[
                "/v1/status?window=",
                "telemetryWindow",
                "setTelemetryWindow",
                "\"tools-window-\"",
                "\"tool call\"",
            ],
            "core hook",
        );
        assert_contains_none(APP_JS, &["kpi-compute-badge", "% CPU"], "core KPI");
    }

    #[test]
    fn graph_and_feed_open_commits_through_one_entry_point() {
        // Graph markers and sidebar feed rows both call the canonical `openEntry(commit)`.
        assert_contains_all(
            APP_JS,
            &[
                "function openEntry(commit)",
                "function inspect(commit) {\n    openEntry(commit);\n}",
                "button.onclick = () => openEntry(commit);",
                "() => openEntry(target)",
                "renderFeed(target, target ? feedHistory(target) : undefined, feedFooter())",
                "feed-badge feed-badge-git",
                "Merge · ",
                "row.dataset.git = \"true\"",
            ],
            "commit entry point",
        );
    }

    #[test]
    fn graph_script_exposes_topology_and_scrolling_hooks() {
        assert_contains_all(
            APP_JS,
            &[
                "function buildLayout",
                "graph-rail-main",
                "graph-rail-lanes",
                "graph-main-svg",
                "graph-svg",
                "graph-scroll-body",
                "graph-time-axis",
                "graph-jump-latest",
                "graph-scroll-badge",
                "minimap-track",
                "minimap-ticks",
                "minimap-window",
                "minimap-label",
                "getPointAtLength",
                "prefers-reduced-motion",
            ],
            "graph hook",
        );
    }

    #[test]
    fn graph_script_renders_full_sace_and_git_history() {
        assert_contains_all(
            APP_JS,
            &[
                "graph-history-bar",
                "graph-source-",
                "\"Combined\"",
                "\"SACE only\"",
                "\"Git log\"",
                "graph-show-merged",
                "Show merged",
                "Full History (",
                "Showing 1–",
                "Load older ▾",
                "feed-load-older-btn",
                "/git/commits",
                "\"/commits\"",
                "cursor",
                "has_git === false",
                "params.set(\"include_merged\", \"true\")",
                "data.total_commits",
                "data.next_cursor",
                "data.has_more",
                "data.merged_branches",
                "merged?.source_tip",
                "merged.target_branch",
                "Cross-merge · ",
                "Merged → ",
                "dag-merge-outer",
                "dag-merge-inner",
                "GIT HISTORY (",
                "dag-git-bridge",
                "git-sync",
            ],
            "history marker",
        );
    }

    #[test]
    fn inspector_script_wires_dashboard_controls() {
        assert_contains_all(
            APP_JS,
            &[
                "renderFeed",
                "openSaceCommit",
                "openBranchDiff",
                "closeInspector",
                "inspector-drawer",
                "commit-backdrop",
                "drawer-back",
                "drawer-close",
                "drawer-headline",
                "drawer-notes-toggle",
                "drawer-impact-strip",
                "outline-list",
                "outline-filter-",
                "outline-downstream",
                "diff-stage",
                "diff-mode-",
                "diff-wrap-btn",
                "drawer-prev",
                "drawer-next",
                "drawer-notes-body",
                "commit-drawer",
            ],
            "inspector hook",
        );
    }

    #[test]
    fn inspector_script_renders_v4_diff_surfaces() {
        assert_contains_all(
            APP_JS,
            &[
                "openGitCommit",
                "function collapseMovePairs(all)",
                "related_symbol_id",
                "value === \"logic\"",
                "/git/commits/",
                "diff-group-",
                "By File",
                "By Impact",
                "PUBLIC API (EXTERNAL)",
                "INTERNAL CONTRACTS",
                "MOVES & REFACTORS",
                "ADAPTED CALLERS",
                "CONTRACT SIGNATURE DIFF",
                "CALLER IMPACT",
                "Adapted in commit",
                "adapted_callers",
                "unchanged_callers",
                "diff_lines",
                "highlights",
                "file_splits",
                "file_merges",
                "file_relocated",
                "symbol_renamed",
                "extracted_helper",
                "inlined_helper",
                "scope_moved",
                "pure_move",
                "reordered",
                "moved_edited",
                "MOVED + EDITED",
                "identical AST bodies",
                "never counted under Logic",
                "unchanged code in file",
                "unchanged sections in file",
                "function humanKindLabel(kind, path)",
                "outline-file-name",
                "outline-file-item",
            ],
            "inspector v4 surface",
        );
    }

    #[test]
    fn inspector_signature_box_requires_both_signatures() {
        assert!(APP_JS.contains("entry.old_signature && entry.new_signature"));
        assert!(!APP_JS.contains("\"SIGNATURE\""));
        assert!(!APP_JS.contains("@@ -0,0"));
    }

    #[test]
    fn server_script_uses_expected_hooks() {
        assert_contains_all(
            APP_JS,
            &[
                "rt-uptime",
                "cpu-spark",
                "ram-spark",
                "tx-spark",
                "worker-slots",
                "budget-pressure",
                "budget-bar",
                "budget-seg-fast",
                "budget-seg-compile",
                "budget-seg-test",
                "lanes-list",
                "machines-grid",
                "machines-count",
                "repos-list",
                "adapter-panel",
                "repo-add",
                "tools-list",
                "tools-meta",
                "function renderServer(status, cpu)",
                "Process tree CPU (100% = 1 core)",
                "server_rss_bytes",
                "adapters_rss_bytes",
                "adapter_process_count",
                "adapter_groups",
                "ram-breakdown",
                "ram-groups",
                "warm adapter",
                "Resident memory",
                "tools-span",
                "all-time across restarts",
                "since_ms",
                "until_ms",
                "session_count",
                "agent_count",
                "avg_calls_per_session",
                "avg_tokens_per_session",
                "calls_per_commit",
                "tools-summary",
                "tools-activity",
                "buckets",
                "agents-list",
                "tools-view-",
                "stat(\"Unique agents\"",
                "identity_count",
                "connected_machines",
                "Distinct agent runs (segmented by 15m idle gaps)",
                "By identity",
            ],
            "Server page hook",
        );
        assert!(
            !APP_JS.contains("stat(\"Agents\""),
            "distinct session agents use the explicit Unique agents label"
        );
    }

    #[test]
    fn modal_actions_use_repo_endpoints() {
        assert_contains_all(
            APP_JS,
            &[
                "\"/v1/repos/uploads\"",
                "\"/v1/repos/uploads/\" + encodeURIComponent(uploadId)",
                "\"/files?path=\" + encodeURIComponent(path)",
                "\"/complete\"",
                "\"/v1/blobs/status\"",
                "/import-status",
                "/git/resolve",
                "/git/pr",
                "/git/pull",
                "/branches/",
            ],
            "endpoint",
        );
    }

    #[test]
    fn export_pr_modal_is_wired_to_git_pr_endpoint_and_handles_read_only_sessions() {
        assert_contains_all(
            APP_JS,
            &[
                "initExportPr();",
                "on(\"hdr-export-pr-btn\", \"click\", () => dialogs.openExportPr?.());",
                "repoPath(repoId) + \"/git/pr\"",
                "function safeHttpUrl",
                "function exportableBranches",
                "caller_role === \"read\"",
                "error instanceof HttpError && error.status === 403",
                "Open PR: ",
                "Access key rejected. Check your token and try again.",
            ],
            "export PR modal wiring",
        );
        assert!(
            !APP_JS
                .contains("on(\"hdr-export-pr-btn\", \"click\", () => dialogs.openBranches?.());"),
            "Export PR button must open the Export PR modal, not the Branches drawer"
        );
    }

    #[test]
    fn preflight_filter_skips_only_regenerable_paths_before_reading_bytes() {
        assert_contains_all(
            APP_JS,
            &[
                "\"node_modules\"",
                "\"DerivedData\"",
                "\".terraform\"",
                "\".sace\"",
                "\".git\"",
                "\"target\"",
                "Ready to upload: ",
                "Auto-skipped (regenerable/deps/git): ",
            ],
            "pre-flight rule",
        );
        // Large lockfiles and binary assets are real repository files and must be uploaded.
        assert_contains_none(
            APP_JS,
            &[
                "skippedExtensions",
                "maxFileBytes",
                "\"parquet\"",
                "\"wasm\"",
                "over 2 MiB",
                "arrayBuffer",
            ],
            "skip rule",
        );
    }

    #[test]
    fn oversized_folders_fall_back_to_git_or_cli() {
        assert_contains_all(
            APP_JS,
            &[
                "const maxUploadBytes = 10 * gib;",
                "const maxUploadFiles = 200000;",
                "Clone from Git URL",
                "sace up /path/to/",
                "Copy command",
            ],
            "browser ceiling",
        );
        assert!(!APP_JS.contains("100 * mib"));
    }

    #[test]
    fn folder_upload_streams_raw_binary_chunks() {
        assert_contains_all(
            APP_JS,
            &[
                "const defaultChunkBytes = 5 * mib;",
                "const fileConcurrency = 4;",
                "session.chunk_size_bytes",
                "file.slice(offset, end)",
                "\"Content-Type\": \"application/octet-stream\"",
                "\"&offset=\" + offset",
                "\"&total=\" + total",
                "\"&final=\" + isFinal",
                "} while (offset < total);",
                "sync_deps: syncDepsOn",
                "init_git: true",
                "\"DELETE\"",
                "new AbortController()",
                "Cancel upload",
                " MiB/s",
            ],
            "streaming upload step",
        );
        assert_contains_none(
            APP_JS,
            &[
                "content_base64",
                "readAsDataURL",
                "FileReader",
                "chunk_index",
                "\"/v1/repos/upload\"",
            ],
            "legacy base64 upload",
        );
    }

    #[test]
    fn folder_picker_prefers_directory_handles_with_fallbacks() {
        assert_contains_all(
            APP_JS,
            &[
                "window.showDirectoryPicker({ mode: \"read\" })",
                "handle.values()",
                "\"AbortError\"",
                "\"SecurityError\"",
                "\"TypeError\"",
                "input?.click()",
                "webkitGetAsEntry",
                "folder-sync-deps",
                "\"package.json\"",
                "\"Cargo.toml\"",
                "\"pyproject.toml\"",
                "\"composer.json\"",
            ],
            "folder picker step",
        );
    }
    #[test]
    fn dashboard_bundle_includes_git_and_sace_pinned_rows() {
        assert_contains_all(
            APP_JS,
            &[
                "graph-rail-main",
                "graph-rail-lanes",
                "graph-main-svg",
                "origin-main",
                "rail-lane-git",
                "rail-sync-badge",
                "dag-rail-git",
                "dag-commit-git",
                "ahead of Git",
                "in sync with Git",
                "Retry-After",
            ],
            "pinned graph and 429 retry marker",
        );
        assert!(rendered_html().contains(GRAPH_CSS));
    }
}
