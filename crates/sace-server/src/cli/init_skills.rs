//! Bundled onboarding skills installed in each connected repository.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::{Result, project, write_private};

const INIT: &str = r#"---
name: sace-init
description: "Configure a connected SACE repository through a short guided interview."
---

# Set up this repository with SACE

1. Run `sgp list` and `sgp audit-bloat` to map the repository and find large files and symbols.
   If `sgp audit-bloat` is unavailable, inspect large modules with `sgp read` and `sgp split`.
   Use `sgp read <path> --scope file` for existing `sace.toml`, build manifests such as
   `Cargo.toml`, `package.json`, `pyproject.toml`, and `go.mod`, and tracked CI workflows.
2. Ask these five questions together. Suggest defaults based on the repository and wait for answers.
   - Which Git remote and default branch should SACE export PRs to? How are PRs reviewed and merged?
   - Which repository paths should require protected-path access?
   - What warning and maximum line counts should apply to files and symbols?
   - Which suites should run for impacted changes and which should run in full? What does each test host need to override?
   - Should repo hooks guard reads and local Git workflow commands as well as mutations, or guard mutations only?
3. Stage the agreed shared settings with `sgp edit` or `sgp write-file sace.toml`.
   Use `[bridges.git]`, `[tests.<name>]` with `command`, `cwd`, and `match` as appropriate,
   and `[policy]` with `protected_paths`, `warn_container_lines`, `max_container_lines`,
   `warn_symbol_lines`, and `max_symbol_lines`. Use `enforcement = "error"` to block growth
   beyond the maximum. Add `[[policy.forbid_terms]]` or `[[cleanup]]` only if requested and
   supported by the installed version. Apply the agreed hook mode in the repository's SACE
   hook entries using supported `sgp hook-guard` options. If `sace.toml` needs administrator
   access, have the repository administrator apply the agreed settings in their SACE session.
4. If overrides are needed, draft a gitignored `local.toml` with only test-scoped settings and
   non-secret values. Keep it out of the repository graph. Have the SACE host operator apply it
   at `<data-dir>/<repo-id>.local.toml`, where suite runs read it.
5. Check the staged shared config with `sgp test -- sace-server repo config check sace.toml`.
   On the SACE host, validate any local draft with
   `sace-server repo config check <draft> --local --data-dir <dir> --id <repo>`.
   Resolve validation errors, then use `sgp commit` for the shared settings and run `sace doctor`.
   Report the selected hook mode, the checks that passed, and any remaining host setup.
"#;

const WORKFLOW: &str = r#"---
name: sace-workflow
description: "Read, edit, test, and deliver changes through the SACE symbol graph."
---

# Work in the SACE symbol graph

- Find a symbol with `sgp search <query>` or its text with `sgp grep <pattern>`.
  Run `sgp read <path::Symbol>` to load its body or `sgp read <path>` for a file outline.
- Stage changes with `sgp edit <target>`, `sgp rename <target> <name>`, or `sgp move <from> <to>`.
  Use `sgp split <path>` to plan a large module split and `sgp write-file <path>` to add files.
- Review the staged diff with `sgp diff`. Run `sgp test --suite <name> --impacted-only`
  for affected tests and omit `--impacted-only` to run the full suite.
- Run `sgp cleanup` to check configured cleanup work when the installed CLI supports it.
  Fix any findings that overlap your changes.
- Record a coherent, tested change with `sgp commit -m "<summary>"`. Inspect concurrent work with
  `sgp diff <start>..<end> --seam-signals`, then use `sgp pr` when the change is ready for a pull request.
"#;

const RED_TEAM: &str = r#"---
name: sace-red-team
description: "Run an opt-in 3-stage SACE Red-Team review (blind reviewer, SACE fixer, fresh Round 2 verifier)."
---

# SACE Red-Team Pipeline (Opt-In)

Run this 3-stage adversarial review before `sgp pr` / `slice_pr` (max 2 rounds). Every stage works
strictly through `sgp` — never read or edit tracked files on local disk or create Git worktrees.

1. **Stage 1 — Blind Read-Only Reviewer:** Render the Stage 1 prompt with
   `sace agent template reviewer --agent <rev-1-id> --task "<review target>" --scope "<paths>"`.
   Launch a fresh, read-only reviewer under a distinct `SACE_AGENT`/`SACE_SGP_SESSION`.
   Do **not** tell it that it may later become a fixer. Wait for `APPROVE` or `BLOCK` with concrete
   counterexamples and `file:line` references.
2. **Stage 2 — Hot-Context SACE Fixer (only on `BLOCK`):** Render the Stage 2 prompt with
   `sace agent template fixer --agent <rev-1-id> --task "<Round 1 blockers>" --scope "<paths>"`
   and send it back to that same Round 1 reviewer session. It fixes every blocker at its root
   exclusively through `sgp` (fanning out parallel SACE sub-sessions across modules when helpful),
   adds failing-before regression tests, runs affected `sgp test` checks, and lands slices via
   `sgp commit`.
3. **Stage 3 — Fresh Round 2 Verifier (only after Stage 2):** Render the Stage 3 prompt with
   `sace agent template verifier --agent <rev-2-id> --task "<Round 1 blockers>" --scope "<paths>"`.
   Launch a **new**, read-only verifier under a distinct `SACE_AGENT`/`SACE_SGP_SESSION`, strictly
   scope-locked to confirming every Round 1 blocker was fixed at root without regressions.
4. **Decision:** Export via `sgp pr` / `slice_pr` only when Stage 1 or Stage 3 returns `APPROVE`.
   To make this gate a standing rule in repository agent docs, run `sace connect --red-team`.
"#;

const SKILLS: [(&str, &str); 6] = [
    (".agents/skills/sace-init/SKILL.md", INIT),
    (".agents/skills/sace-workflow/SKILL.md", WORKFLOW),
    (".agents/skills/sace-red-team/SKILL.md", RED_TEAM),
    (".claude/skills/sace-init/SKILL.md", INIT),
    (".claude/skills/sace-workflow/SKILL.md", WORKFLOW),
    (".claude/skills/sace-red-team/SKILL.md", RED_TEAM),
];

/// Installs the compiled-in skills at their repo-scoped paths.
pub(super) fn install_repo_skills(repo_root: &Path) -> Result<Vec<PathBuf>> {
    let root = sace_host::canonical_plain(repo_root)?;
    let mut skills = Vec::with_capacity(SKILLS.len());
    for (relative, content) in SKILLS {
        let path = project::reject_managed_symlink(&root, Path::new(relative))?;
        // @sace-calls check_skill_location
        check_skill_location(&root, &path)?;
        skills.push((path, content));
    }

    for (path, content) in &skills {
        let unchanged = match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => {
                usize::try_from(meta.len()).ok() == Some(content.len())
                    && fs::read(path)? == content.as_bytes()
            }
            Ok(_) => {
                let error = format!("skill path is not a regular file: {}", path.display());
                return Err(error.into());
            }
            Err(err) if err.kind() == ErrorKind::NotFound => false,
            Err(err) => return Err(err.into()),
        };
        if !unchanged {
            write_private(path, content.as_bytes())?;
        }
    }
    Ok(skills.into_iter().map(|(path, _)| path).collect())
}

// An existing ancestor can be redirected by a junction even without a symlink file type.
fn check_skill_location(root: &Path, path: &Path) -> Result<()> {
    for ancestor in path.ancestors() {
        match sace_host::canonical_plain(ancestor) {
            Ok(resolved) if resolved.starts_with(root) => return Ok(()),
            Ok(_) => break,
            Err(err) if err.kind() == ErrorKind::NotFound => (),
            Err(err) => return Err(err.into()),
        }
    }
    Err(format!("skill path escapes the repository: {}", path.display()).into())
}

#[cfg(test)]
mod tests {
    use super::{Result, fs, install_repo_skills, project};
    use sace_host::ScratchDir;

    #[test]
    fn configure_installs_both_skills_for_both_agents() -> Result<()> {
        let scratch = ScratchDir::new("init-skills")?;
        let root = sace_host::canonical_plain(scratch.path())?;
        project::configure(&root, false)?;

        let mut expected_paths = Vec::new();
        for agent in [".agents", ".claude"] {
            for name in ["sace-init", "sace-workflow"] {
                let path = root.join(agent).join("skills").join(name).join("SKILL.md");
                assert!(sace_host::canonical_plain(&path)?.starts_with(&root));
                let original = fs::read_to_string(&path)?;
                let mut lines = original.lines();
                assert_eq!(lines.next(), Some("---"));
                assert_eq!(lines.next(), Some(format!("name: {name}").as_str()));
                let description = lines
                    .next()
                    .and_then(|line| line.strip_prefix("description: "))
                    .ok_or("missing description")?;
                // A JSON string is also a valid YAML double-quoted scalar.
                assert!(!serde_json::from_str::<String>(description)?.is_empty());
                assert_eq!(lines.next(), Some("---"));
                let lower = original.to_ascii_lowercase();
                assert!(original.contains("sgp read"));
                assert!(original.contains("sgp test"));
                assert!(original.contains("sgp commit"));
                assert!(!lower.contains("red-team"));
                assert!(!lower.contains("red team"));
                expected_paths.push((path, original));
            }
            let rt_path = root
                .join(agent)
                .join("skills")
                .join("sace-red-team")
                .join("SKILL.md");
            assert!(sace_host::canonical_plain(&rt_path)?.starts_with(&root));
            let rt_text = fs::read_to_string(&rt_path)?;
            let mut rt_lines = rt_text.lines();
            assert_eq!(rt_lines.next(), Some("---"));
            assert_eq!(rt_lines.next(), Some("name: sace-red-team"));
            let rt_desc = rt_lines
                .next()
                .and_then(|line| line.strip_prefix("description: "))
                .ok_or("missing sace-red-team description")?;
            assert!(!serde_json::from_str::<String>(rt_desc)?.is_empty());
            assert_eq!(rt_lines.next(), Some("---"));
            assert!(rt_text.contains("sace agent template reviewer"));
            assert!(rt_text.contains("sace agent template fixer"));
            assert!(rt_text.contains("sace agent template verifier"));
            assert!(rt_text.contains("sace connect --red-team"));
            expected_paths.push((rt_path, rt_text));
        }

        let installed = install_repo_skills(&root)?;
        assert_eq!(installed.len(), expected_paths.len());
        assert_eq!(installed.len(), 6);
        for (path, original) in expected_paths {
            assert!(installed.contains(&path));
            assert_eq!(fs::read_to_string(path)?, original);
        }
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn rejects_linked_skill_directory_before_installing() -> Result<()> {
        let root = ScratchDir::new("init-skills-link")?;
        let outside = ScratchDir::new("init-skills-outside")?;
        sace_host::link_any(outside.path(), &root.path().join(".claude"))?;
        assert!(install_repo_skills(root.path()).is_err());
        assert_eq!(fs::read_dir(outside.path())?.count(), 0);
        assert!(!root.path().join(".agents").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_linked_skill_file_without_overwriting_target() -> Result<()> {
        let root = ScratchDir::new("init-skills-file-link")?;
        let outside = ScratchDir::new("init-skills-file-outside")?;
        let target = outside.path().join("outside.md");
        fs::write(&target, "keep this")?;
        let directory = root.path().join(".claude/skills/sace-workflow");
        fs::create_dir_all(&directory)?;
        sace_host::link_any(&target, &directory.join("SKILL.md"))?;
        assert!(install_repo_skills(root.path()).is_err());
        assert_eq!(fs::read_to_string(target)?, "keep this");
        assert!(!root.path().join(".agents").exists());
        Ok(())
    }
}
