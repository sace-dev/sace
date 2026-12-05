use super::*;
use std::path::{Path as FsPath, PathBuf};

fn dc(id: &str, parents: &[&str], seq: u64, message: &str) -> DagCommit {
    DagCommit {
        commit_id: id.to_owned(),
        parents: parents.iter().map(|p| (*p).to_owned()).collect(),
        seq,
        agent_id: "ubuntu-swarm".to_owned(),
        timestamp_ms: Some(1_796_182_000_000 + seq),
        message: (!message.is_empty()).then(|| message.to_owned()),
        written_symbols: 3,
    }
}

fn view(
    commits: Vec<DagCommit>,
    refs: &[(&str, &str)],
    branch: Option<&str>,
) -> Result<DagView, RestError> {
    let known: BTreeMap<String, DagCommit> = commits
        .into_iter()
        .map(|c| (c.commit_id.clone(), c))
        .collect();
    let refs = refs
        .iter()
        .map(|(name, tip)| ((*name).to_owned(), (*tip).to_owned()))
        .collect();
    build_view(refs, branch, |id| known.get(id).cloned())
}

fn page(view: &DagView, cursor: Option<&str>, limit: usize) -> Value {
    let start = page_start(cursor, &view.commits).unwrap();
    history_page("sace", view, start, limit, true)
}

fn ids(page: &Value) -> Vec<String> {
    page["commits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["commit_id"].as_str().unwrap().to_owned())
        .collect()
}

fn row<'a>(page: &'a Value, id: &str) -> &'a Value {
    page["commits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["commit_id"] == json!(id))
        .unwrap_or_else(|| panic!("commit {id} missing from {page}"))
}

fn merged<'a>(page: &'a Value, name: &str) -> Vec<&'a Value> {
    page["merged_branches"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["name"] == json!(name))
        .collect()
}

/// 60 commits on `main` plus a 10-commit `feat/x` forked at `m30`.
fn long_history() -> DagView {
    let mut commits = Vec::new();
    for i in 0..60u64 {
        let parent = format!("m{:02}", i.saturating_sub(1));
        let parents: Vec<&str> = if i == 0 {
            Vec::new()
        } else {
            vec![parent.as_str()]
        };
        commits.push(dc(&format!("m{i:02}"), &parents, i, ""));
    }
    for j in 0..10u64 {
        let parent = if j == 0 {
            "m30".to_owned()
        } else {
            format!("f{}", j - 1)
        };
        commits.push(dc(&format!("f{j}"), &[parent.as_str()], 100 + j, ""));
    }
    view(commits, &[("main", "m59"), ("feat/x", "f9")], None).unwrap()
}

#[test]
fn dag_pagination_walks_every_ref_far_beyond_25_commits() {
    let history = long_history();
    let first = page(&history, None, 25);
    assert_eq!(first["total_commits"], json!(70));
    assert_eq!(first["has_more"], json!(true));
    assert_eq!(first["next_cursor"], json!("25"));
    let first_ids = ids(&first);
    assert_eq!(first_ids.len(), 25);
    // Newest first by seq: the feature branch (seq 100+) precedes main.
    assert_eq!(first_ids[0], "f9");
    assert_eq!(first_ids[10], "m59");

    let second = page(&history, Some("25"), 25);
    let by_commit = page(&history, first_ids.last().map(String::as_str), 25);
    assert_eq!(ids(&second), ids(&by_commit), "commit_id cursor == offset");
    assert_eq!(ids(&second)[0], "m44");

    let last = page(&history, Some("50"), 25);
    assert_eq!(ids(&last).len(), 20);
    assert_eq!(last["has_more"], json!(false));
    assert_eq!(last["next_cursor"], Value::Null);
    assert_eq!(ids(&last).last().map(String::as_str), Some("m00"));

    // Every commit exactly once across the pages.
    let mut all: Vec<String> = Vec::new();
    for cursor in ["0", "25", "50"] {
        all.extend(ids(&page(&history, Some(cursor), 25)));
    }
    let unique: BTreeSet<&String> = all.iter().collect();
    assert_eq!((all.len(), unique.len()), (70, 70));

    assert_eq!(row(&first, "f0")["branch_hint"], json!("feat/x"));
    assert_eq!(row(&second, "m30")["branch_hint"], json!("main"));
    assert_eq!(row(&first, "m59")["refs"], json!(["main"]));
    assert_eq!(first["refs"][0]["name"], json!("main"));
    assert_eq!(first["merged_branches"], json!([]));

    let err = page_start(Some("not-a-commit"), &history.commits).unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert_eq!(page(&history, Some("9999"), 25)["commits"], json!([]));
}

#[test]
fn limits_are_defaulted_and_clamped() {
    assert_eq!(clamp_limit(None), 100);
    assert_eq!(clamp_limit(Some(0)), 1);
    assert_eq!(clamp_limit(Some(250)), 250);
    assert_eq!(clamp_limit(Some(10_000)), 500);
    assert_eq!(parse_offset(None).unwrap(), 0);
    assert_eq!(parse_offset(Some("40")).unwrap(), 40);
    assert!(parse_offset(Some("-1")).is_err());
}

#[test]
fn dag_view_is_selected_only_by_v4_keys() {
    assert!(!wants_dag_view(None));
    assert!(!wants_dag_view(Some("limit=5")));
    assert!(!wants_dag_view(Some("limit=5&ref=dev")));
    assert!(wants_dag_view(Some("limit=100&include_merged=true")));
    assert!(wants_dag_view(Some("cursor=0")));
    assert!(wants_dag_view(Some("branch=main&limit=10")));
}

#[test]
fn two_parent_merge_is_detected_with_its_source_branch() {
    let commits = vec![
        dc("m0", &[], 1, "init"),
        dc("f0", &["m0"], 2, "deps: add"),
        dc("m1", &["m0"], 3, "main work"),
        dc("f1", &["f0"], 4, "deps: more"),
        dc("M", &["m1", "f1"], 5, "merge feat/deps into main"),
    ];
    // The feature ref is gone: only the merge commit remembers it.
    let history = view(commits, &[("main", "M")], None).unwrap();
    let body = page(&history, None, 100);
    let merge = row(&body, "M");
    assert_eq!(merge["is_merge"], json!(true));
    assert_eq!(merge["parents"], json!(["m1", "f1"]));
    assert_eq!(merge["merge_source_hint"], json!("feat/deps"));
    assert_eq!(merge["branch_hint"], json!("main"));
    assert_eq!(merge["refs"], json!(["main"]));
    assert_eq!(row(&body, "f1")["branch_hint"], json!("feat/deps"));
    assert_eq!(row(&body, "f0")["branch_hint"], json!("feat/deps"));
    assert_eq!(row(&body, "m1")["is_merge"], json!(false));
    assert_eq!(row(&body, "m1")["merge_source_hint"], Value::Null);

    let deps = merged(&body, "feat/deps");
    assert_eq!(deps.len(), 1, "{body}");
    assert_eq!(deps[0]["merge_commit_id"], json!("M"));
    assert_eq!(deps[0]["target_branch"], json!("main"));
    assert_eq!(deps[0]["source_tip"], json!("f1"));
    assert_eq!(body["merged_branches"].as_array().unwrap().len(), 1);

    let without = history_page("sace", &history, 0, 100, false);
    assert_eq!(without["merged_branches"], json!([]));
}

#[test]
fn cross_branch_merges_and_ref_ancestry_are_reported_once() {
    let commits = || {
        vec![
            dc("m0", &[], 1, "init"),
            dc("b1", &["m0"], 2, "b work"),
            dc("a1", &["m0"], 3, "a work"),
            dc("A2", &["a1", "b1"], 4, "merge feat/b into feat/a"),
            dc("m1", &["m0"], 5, "main work"),
            dc("M", &["m1", "A2"], 6, "sync from swarm"),
        ]
    };
    let refs = [
        ("main", "M"),
        ("feat/a", "A2"),
        ("feat/b", "b1"),
        ("feat/fresh", "m1"),
    ];
    let history = view(commits(), &refs, None).unwrap();
    let body = page(&history, None, 100);
    assert_eq!(body["total_commits"], json!(6));
    // No message hint on M: the live ref on its second parent names the source.
    assert_eq!(row(&body, "M")["merge_source_hint"], json!("feat/a"));
    assert_eq!(row(&body, "A2")["merge_source_hint"], json!("feat/b"));
    assert_eq!(row(&body, "a1")["branch_hint"], json!("feat/a"));
    assert_eq!(row(&body, "b1")["branch_hint"], json!("feat/b"));

    let into_main = merged(&body, "feat/a");
    assert_eq!(into_main.len(), 1, "{body}");
    assert_eq!(into_main[0]["merge_commit_id"], json!("M"));
    assert_eq!(into_main[0]["target_branch"], json!("main"));
    assert_eq!(into_main[0]["source_tip"], json!("A2"));

    let cross = merged(&body, "feat/b");
    assert_eq!(cross.len(), 1, "deduplicated: {body}");
    assert_eq!(cross[0]["merge_commit_id"], json!("A2"));
    assert_eq!(cross[0]["target_branch"], json!("feat/a"));
    assert_eq!(cross[0]["source_tip"], json!("b1"));

    let fast_forward = merged(&body, "feat/fresh");
    assert_eq!(fast_forward.len(), 1, "{body}");
    assert_eq!(fast_forward[0]["merge_commit_id"], Value::Null);
    assert_eq!(fast_forward[0]["target_branch"], json!("main"));
    assert_eq!(fast_forward[0]["via"], json!("fast_forward"));
    assert_eq!(body["merged_branches"].as_array().unwrap().len(), 3);
    // Newest first.
    assert_eq!(body["merged_branches"][0]["name"], json!("feat/a"));

    let only_a = view(commits(), &refs, Some("feat/a")).unwrap();
    let body = page(&only_a, None, 100);
    assert_eq!(ids(&body), ["A2", "a1", "b1", "m0"]);
    assert_eq!(body["merged_branches"].as_array().unwrap().len(), 1);
    assert_eq!(merged(&body, "feat/b")[0]["target_branch"], json!("feat/a"));

    let err = view(commits(), &refs, Some("nope")).unwrap_err();
    assert_eq!(err.status, StatusCode::NOT_FOUND);
}

#[test]
fn walk_is_capped_and_skips_missing_parents() {
    let commits = vec![dc("c2", &["c1"], 2, ""), dc("c1", &["gone"], 1, "")];
    let known: BTreeMap<String, DagCommit> = commits
        .into_iter()
        .map(|c| (c.commit_id.clone(), c))
        .collect();
    let (all, truncated) = walk_dag(&["c2".to_owned()], 10, |id| known.get(id).cloned());
    assert_eq!((all.len(), truncated), (2, false));
    let (capped, truncated) = walk_dag(&["c2".to_owned()], 1, |id| known.get(id).cloned());
    assert_eq!((capped.len(), truncated), (1, true));
}

#[test]
fn merge_messages_name_source_and_target() {
    let parse = parse_merge_message;
    let pair = |s: &str, t: Option<&str>| Some((s.to_owned(), t.map(str::to_owned)));
    assert_eq!(
        parse("merge feat/deps into feat/new-project"),
        pair("feat/deps", Some("feat/new-project"))
    );
    assert_eq!(
        parse("Merge branch 'feat/x' into main"),
        pair("feat/x", Some("main"))
    );
    assert_eq!(parse("Merge branch 'feat/x'"), pair("feat/x", None));
    assert_eq!(
        parse("Merge remote-tracking branch 'origin/main' into feat/y"),
        pair("origin/main", Some("feat/y"))
    );
    assert_eq!(
        parse("Merge pull request #12 from octo/feature-z"),
        pair("octo/feature-z", None)
    );
    assert_eq!(
        parse("MERGE feat/a INTO main\n\nbody text"),
        pair("feat/a", Some("main"))
    );
    assert_eq!(parse("merge conflicts resolved"), None);
    assert_eq!(parse("fix: things"), None);
    assert_eq!(parse("merge"), None);
}

#[test]
fn git_refs_reject_flag_injection_and_ranges() {
    for ok in [
        "HEAD",
        "main",
        "origin/main",
        "HEAD~3",
        "HEAD^2",
        "v1.2.3",
        "feat/x-y_z",
        "a1b2c3d",
        "main@{1}",
    ] {
        assert!(validate_git_ref(ok).is_ok(), "{ok}");
    }
    let long = "a".repeat(MAX_GIT_REF_LEN + 1);
    for bad in [
        "",
        "-n1",
        "--output=/tmp/x",
        "--upload-pack=evil",
        "main..evil",
        "main...evil",
        "a\0b",
        "a\nb",
        "a\tb",
        "a b",
        "$(rm -rf /)",
        "x;y",
        "a|b",
        "HEAD:path",
        long.as_str(),
    ] {
        let err = validate_git_ref(bad).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST, "{bad:?}");
    }
}

#[test]
fn shas_must_be_7_to_40_hex() {
    for ok in ["abcdef1", "ABCDEF0123", "f".repeat(40).as_str()] {
        assert!(validate_sha(ok).is_ok(), "{ok}");
    }
    for bad in [
        "abc",
        "abcdef",
        "f".repeat(41).as_str(),
        "ghijklm",
        "-abcdef1",
        "abcdef1 ",
        "HEAD",
        "abcdef1..",
        "abc\0def1",
    ] {
        let err = validate_sha(bad).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST, "{bad:?}");
    }
}

#[test]
fn unified_patch_parses_hunks_renames_and_tricky_lines() {
    let patch = "\
diff --git a/src/q.sql b/src/q.sql
index 111..222 100644
--- a/src/q.sql
+++ b/src/q.sql
@@ -1,3 +1,3 @@ fn main
 select 1;
--- old comment
+-- new comment
 \\ not a marker
\\ No newline at end of file
diff --git a/old name.txt b/new name.txt
similarity index 90%
rename from old name.txt
rename to new name.txt
diff --git a/img.png b/img.png
new file mode 100644
Binary files /dev/null and b/img.png differ
";
    let files = parse_patch(patch);
    assert_eq!(files.len(), 3);
    let sql = files[0].to_json();
    assert_eq!(sql["path"], json!("src/q.sql"));
    assert_eq!(sql["status"], json!("modified"));
    assert_eq!(sql["old_path"], Value::Null);
    assert_eq!(
        (sql["additions"].clone(), sql["deletions"].clone()),
        (json!(1), json!(1))
    );
    let kinds: Vec<&str> = sql["diff_lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["gap", "ctx", "del", "add", "ctx"]);
    assert_eq!(sql["diff_lines"][2]["text"], json!("-- old comment"));
    assert_eq!(sql["diff_lines"][3]["highlights"], json!([]));

    let renamed = files[1].to_json();
    assert_eq!(renamed["status"], json!("renamed"));
    assert_eq!(renamed["path"], json!("new name.txt"));
    assert_eq!(renamed["old_path"], json!("old name.txt"));

    let binary = files[2].to_json();
    assert_eq!(binary["status"], json!("added"));
    assert_eq!(binary["binary"], json!(true));
    assert_eq!(unquote("\"a/sp\\\"ace\\tx\""), "a/sp\"ace\tx");
}

/// Fresh scratch dir (pid + name; no clock reads).
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join("sace-history-api-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &FsPath, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Ada Lovelace",
            "-c",
            "user.email=ada@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn git_history_and_commit_diff_from_a_real_repository() {
    let dir = scratch("git-log-diff");
    git(&dir, &["init", "-q", "-b", "main"]);
    let lines: String = (0..12)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    std::fs::write(dir.join("b.txt"), &lines).unwrap();
    std::fs::write(dir.join("old.txt"), "bye\nnow\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "feat: first"]);
    let first = git(&dir, &["rev-parse", "HEAD"]);

    std::fs::write(dir.join("a.txt"), "one\nTWO\nthree\n").unwrap();
    git(&dir, &["mv", "b.txt", "c.txt"]);
    git(&dir, &["rm", "-q", "old.txt"]);
    std::fs::write(dir.join("new.txt"), "hello\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(
        &dir,
        &["commit", "-q", "-m", "feat: second\n\nLonger body line."],
    );
    let second = git(&dir, &["rev-parse", "HEAD"]);
    git(&dir, &["branch", "feat/side", &first]);

    // Page 1 of 2, then the initial commit.
    let head = git_log_page(&dir, "sace", "HEAD", 0, 1).unwrap();
    assert_eq!(head["has_git"], json!(true));
    assert_eq!(head["total_commits"], json!(2));
    assert_eq!(head["has_more"], json!(true));
    assert_eq!(head["next_cursor"], json!("1"));
    let tip = &head["commits"][0];
    assert_eq!(tip["sha"], json!(second));
    assert_eq!(tip["short_sha"], json!(&second[..7]));
    assert_eq!(tip["parents"], json!([first]));
    assert_eq!(tip["is_merge"], json!(false));
    assert_eq!(tip["author"], json!("Ada Lovelace"));
    assert_eq!(tip["timestamp_ms"], json!(1_700_000_000_000_u64));
    assert_eq!(tip["subject"], json!("feat: second"));
    assert!(
        tip["refs"]
            .as_array()
            .unwrap()
            .contains(&json!("HEAD -> main")),
        "{tip}"
    );
    let names: Vec<&str> = head["branches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"main") && names.contains(&"feat/side"),
        "{names:?}"
    );

    let rest = git_log_page(&dir, "sace", "HEAD", 1, 100).unwrap();
    assert_eq!(rest["has_more"], json!(false));
    assert_eq!(rest["next_cursor"], Value::Null);
    assert_eq!(rest["commits"][0]["sha"], json!(first));
    assert_eq!(rest["commits"][0]["parents"], json!([]));
    let side = git_log_page(&dir, "sace", "feat/side", 0, 10).unwrap();
    assert_eq!(side["total_commits"], json!(1));

    let missing = git_log_page(&dir, "sace", "nope", 0, 10).unwrap_err();
    assert_eq!(missing.status, StatusCode::NOT_FOUND);

    // Structured diff of the second commit (short SHA accepted).
    let diff = git_commit_diff(&dir, &second[..7]).unwrap();
    assert_eq!(diff["source"], json!("git"));
    assert_eq!(diff["sha"], json!(second));
    assert_eq!(diff["subject"], json!("feat: second"));
    assert_eq!(diff["body"], json!("Longer body line."));
    assert_eq!(diff["truncated"], json!(false));
    let files = diff["files"].as_array().unwrap();
    let file = |path: &str| {
        files
            .iter()
            .find(|f| f["path"] == json!(path))
            .unwrap_or_else(|| panic!("{path} missing from {diff}"))
    };
    let modified = file("a.txt");
    assert_eq!(modified["status"], json!("modified"));
    assert_eq!(modified["additions"], json!(1));
    assert_eq!(modified["deletions"], json!(1));
    let rows: Vec<(&str, &str)> = modified["diff_lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| (l["kind"].as_str().unwrap(), l["text"].as_str().unwrap()))
        .collect();
    assert_eq!(rows[0].0, "gap");
    assert_eq!(
        &rows[1..],
        [
            ("ctx", "one"),
            ("del", "two"),
            ("add", "TWO"),
            ("ctx", "three")
        ]
    );
    assert_eq!(file("c.txt")["status"], json!("renamed"));
    assert_eq!(file("c.txt")["old_path"], json!("b.txt"));
    assert_eq!(file("old.txt")["status"], json!("deleted"));
    assert_eq!(file("old.txt")["deletions"], json!(2));
    assert_eq!(file("new.txt")["status"], json!("added"));
    assert_eq!(file("new.txt")["additions"], json!(1));

    let unknown = git_commit_diff(&dir, "0123456789abcdef0123456789abcdef01234567").unwrap_err();
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);

    // The byte cap cuts Git off without hanging.
    let capped = run_git(&dir, &["show", "--no-color", &second], 10).unwrap();
    assert_eq!((capped.stdout.len(), capped.truncated), (10, true));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn empty_repository_and_missing_checkout_are_not_errors() {
    let dir = scratch("git-empty");
    git(&dir, &["init", "-q", "-b", "main"]);
    let empty = git_log_page(&dir, "sace", "HEAD", 0, 100).unwrap();
    assert_eq!(empty["total_commits"], json!(0));
    assert_eq!(empty["commits"], json!([]));
    assert_eq!(empty["has_more"], json!(false));

    let none = no_git_body("sace", "HEAD");
    assert_eq!(none["has_git"], json!(false));
    assert_eq!(none["total_commits"], json!(0));
    assert_eq!(none["commits"], json!([]));
    let _ = std::fs::remove_dir_all(&dir);
}
