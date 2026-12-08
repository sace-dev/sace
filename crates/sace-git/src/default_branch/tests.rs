use super::{
    detect_default_branch, detect_default_remote, detect_pr_base_branch,
    detect_remote_default_branch, detect_remote_head_symref, is_missing_remote_ref_error,
    parse_ls_remote_symref_head,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "sace-git-default-branch-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let output = sace_host::command("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=SACE Test",
            "-c",
            "user.email=sace@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

fn init_bare_with_branch(
    scratch: &Path,
    branch: &str,
) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    let bare = scratch.join("remote.git");
    fs::create_dir_all(&bare)?;
    git(&bare, &["init", "--bare", "-b", branch])?;
    let seed = scratch.join("seed");
    fs::create_dir_all(&seed)?;
    git(&seed, &["init", "-b", branch])?;
    fs::write(seed.join("README.md"), "# Seed\n")?;
    git(&seed, &["add", "--all"])?;
    git(&seed, &["commit", "-m", "initial"])?;
    let bare_str = bare.to_str().ok_or("non-utf8 bare path")?;
    git(&seed, &["remote", "add", "origin", bare_str])?;
    git(&seed, &["push", "-u", "origin", branch])?;
    Ok((bare, seed))
}

#[test]
fn detects_master_and_custom_default_branches_from_cloned_bare_remotes()
-> Result<(), Box<dyn std::error::Error>> {
    for branch in ["master", "develop"] {
        let scratch = Scratch::new(branch)?;
        let (bare, _seed) = init_bare_with_branch(&scratch.0, branch)?;
        let bare_str = bare.to_str().ok_or("non-utf8 bare path")?;
        git(&scratch.0, &["clone", bare_str, "local"])?;
        let local = scratch.0.join("local");
        assert_eq!(
            detect_remote_head_symref(&local, "origin").as_deref(),
            Some(branch)
        );
        assert_eq!(
            detect_default_branch(&local, "origin").as_deref(),
            Some(branch)
        );

        // Even when checked out on a feature branch or detached HEAD, remote HEAD wins.
        git(&local, &["checkout", "-b", "feat/work"])?;
        assert_eq!(
            detect_default_branch(&local, "origin").as_deref(),
            Some(branch)
        );
        git(&local, &["checkout", "--detach", "HEAD"])?;
        assert_eq!(
            detect_default_branch(&local, "origin").as_deref(),
            Some(branch)
        );
    }
    Ok(())
}

#[test]
fn falls_back_to_remote_tracking_refs_then_local_head_then_local_branches()
-> Result<(), Box<dyn std::error::Error>> {
    let scratch = Scratch::new("fallbacks")?;
    let (bare, _seed) = init_bare_with_branch(&scratch.0, "master")?;
    let bare_str = bare.to_str().ok_or("non-utf8 bare path")?;
    git(&scratch.0, &["clone", bare_str, "local"])?;
    let local = scratch.0.join("local");

    // Delete `refs/remotes/origin/HEAD` and switch to a feature branch: `refs/remotes/origin/master` wins.
    git(&local, &["symbolic-ref", "-d", "refs/remotes/origin/HEAD"])?;
    git(&local, &["checkout", "-b", "feat/other"])?;
    assert_eq!(detect_remote_head_symref(&local, "origin"), None);
    assert_eq!(
        detect_default_branch(&local, "origin").as_deref(),
        Some("master")
    );

    // Unfetched local repo initialized with `master` (no remote refs at all): local HEAD wins.
    let unfetched = scratch.0.join("unfetched");
    fs::create_dir_all(&unfetched)?;
    git(&unfetched, &["init", "-b", "master"])?;
    fs::write(unfetched.join("a.txt"), "hello\n")?;
    git(&unfetched, &["add", "--all"])?;
    git(&unfetched, &["commit", "-m", "init"])?;
    assert_eq!(
        detect_default_branch(&unfetched, "origin").as_deref(),
        Some("master")
    );

    // Detached HEAD with only local `master`: falls back to local `refs/heads/master`.
    git(&unfetched, &["checkout", "--detach", "HEAD"])?;
    assert_eq!(
        detect_default_branch(&unfetched, "origin").as_deref(),
        Some("master")
    );
    Ok(())
}

#[test]
fn dangling_remote_head_blocks_automatic_pr_target_but_keeps_the_pull_hint()
-> Result<(), Box<dyn std::error::Error>> {
    let scratch = Scratch::new("dangling-head")?;
    let (bare, _) = init_bare_with_branch(&scratch.0, "main")?;
    let bare = bare.to_str().ok_or("non-utf8 bare path")?;
    git(&scratch.0, &["clone", bare, "local"])?;
    let local = scratch.0.join("local");
    git(
        &local,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/feature/deleted",
        ],
    )?;

    assert_eq!(
        detect_default_branch(&local, "origin").as_deref(),
        Some("feature/deleted")
    );
    let error = detect_pr_base_branch(&local, "origin")
        .unwrap_err()
        .to_string();
    assert!(error.contains("cached `origin/HEAD`"));
    assert!(error.contains("missing local ref `origin/feature/deleted`"));
    assert!(error.contains("git remote set-head origin -a"));
    assert!(error.contains("[bridges.git]"));
    Ok(())
}

#[test]
fn a_narrow_fetch_can_leave_a_valid_default_branch_untracked()
-> Result<(), Box<dyn std::error::Error>> {
    let scratch = Scratch::new("single-branch")?;
    let (bare, seed) = init_bare_with_branch(&scratch.0, "main")?;
    git(&seed, &["push", "origin", "HEAD:refs/heads/release/1"])?;
    let bare = bare.to_str().ok_or("non-utf8 bare path")?;
    git(
        &scratch.0,
        &["clone", "--single-branch", "-b", "release/1", bare, "local"],
    )?;
    let local = scratch.0.join("local");
    git(
        &local,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    )?;
    assert_eq!(
        detect_remote_head_symref(&local, "origin").as_deref(),
        Some("main")
    );
    assert_eq!(
        detect_pr_base_branch(&local, "origin")?.as_deref(),
        Some("main")
    );
    Ok(())
}

#[test]
fn detect_remote_default_branch_queries_ls_remote_symref() -> Result<(), Box<dyn std::error::Error>>
{
    let scratch = Scratch::new("ls-remote")?;
    let (bare, _seed) = init_bare_with_branch(&scratch.0, "master")?;
    let bare_str = bare.to_str().ok_or("non-utf8 bare path")?;

    // Local checkout initialized on `main` pointing at a `master`-only bare remote, never fetched.
    let local = scratch.0.join("local");
    fs::create_dir_all(&local)?;
    git(&local, &["init", "-b", "main"])?;
    git(&local, &["remote", "add", "origin", bare_str])?;

    let detected = detect_remote_default_branch(&local, "origin", |_, _| Ok(()))?;
    assert_eq!(detected.as_deref(), Some("master"));
    Ok(())
}

#[test]
fn detect_default_remote_prefers_origin_else_the_only_remote()
-> Result<(), Box<dyn std::error::Error>> {
    let scratch = Scratch::new("remote")?;
    let repo = scratch.0.join("repo");
    fs::create_dir_all(&repo)?;
    git(&repo, &["init", "-b", "master"])?;
    assert_eq!(detect_default_remote(&repo), None);

    git(
        &repo,
        &["remote", "add", "upstream", "https://example.invalid/a.git"],
    )?;
    assert_eq!(detect_default_remote(&repo).as_deref(), Some("upstream"));

    git(
        &repo,
        &["remote", "add", "fork", "https://example.invalid/b.git"],
    )?;
    assert_eq!(detect_default_remote(&repo), None);

    git(
        &repo,
        &["remote", "add", "origin", "https://example.invalid/c.git"],
    )?;
    assert_eq!(detect_default_remote(&repo).as_deref(), Some("origin"));
    Ok(())
}

#[test]
fn parse_ls_remote_symref_head_validates_and_rejects_hostile_names() {
    assert_eq!(
        parse_ls_remote_symref_head("ref: refs/heads/master\tHEAD\nabcdef\tHEAD\n").as_deref(),
        Some("master")
    );
    assert_eq!(
        parse_ls_remote_symref_head("ref: refs/heads/release/2026\tHEAD\n").as_deref(),
        Some("release/2026")
    );
    assert_eq!(
        parse_ls_remote_symref_head("ref: refs/heads/--upload-pack=evil\tHEAD\n"),
        None
    );
    assert_eq!(
        parse_ls_remote_symref_head("ref: refs/heads/a..b\tHEAD\n"),
        None
    );
    assert_eq!(
        parse_ls_remote_symref_head("ref: refs/heads/main:refs/heads/x\tHEAD\n"),
        None
    );
    assert_eq!(
        parse_ls_remote_symref_head("ref: refs/heads/master\trefs/heads/other\n"),
        None
    );
    assert!(is_missing_remote_ref_error(
        "git fetch failed (exit status: 128): fatal: couldn't find remote ref refs/heads/main"
    ));
    assert!(!is_missing_remote_ref_error(
        "git fetch failed: Authentication failed"
    ));
}
