use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Deserialize, Serialize)]
struct Credential {
    username: String,
    password: String,
}

pub(super) fn checkout(
    target: &str,
    repo: Option<&str>,
    home: &Path,
) -> super::Result<(String, PathBuf)> {
    if Path::new(target).exists() {
        let root = local_workspace(Path::new(target))?;
        return Ok((
            repo_id(repo, root.file_name().and_then(|name| name.to_str()))?,
            root,
        ));
    }
    let (authority, name) = match target.split_once("://") {
        Some((scheme @ ("https" | "http" | "ssh" | "git" | "file"), rest)) => {
            let (authority, name) = rest
                .rsplit_once('/')
                .ok_or("Git URL must include the repository path")?;
            if matches!(scheme, "https" | "http")
                && authority
                    .split('/')
                    .next()
                    .is_some_and(|host| host.contains('@'))
            {
                return Err(
                    "use --token-env or Git credential helpers for HTTP credentials".into(),
                );
            }
            (authority, name)
        }
        _ if !target.contains("::") => target
            .split_once(':')
            .map(|(host, path)| (host, path.rsplit('/').next().unwrap_or(path)))
            .ok_or("the Git checkout does not exist and the target is not a Git URL")?,
        _ => return Err("unsupported Git URL protocol".into()),
    };
    if (authority.is_empty() && !target.starts_with("file://"))
        || target.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("invalid Git URL".into());
    }
    let repo = repo_id(repo, Some(name.strip_suffix(".git").unwrap_or(name)))?;
    let clones = home.join("repos");
    fs::create_dir_all(&clones)?;
    let root = clones.join(&repo);
    if root.exists() {
        let origin = origin_url(&root, "origin")?;
        if origin != target {
            return Err("another clone already uses this repo id. Choose --repo <id>".into());
        }
    } else {
        let mut command = sace_host::command("git");
        command
            .args([
                "-c",
                "protocol.ext.allow=never",
                "clone",
                "--quiet",
                "--",
                target,
            ])
            .arg(&root);
        configure_auth(home, target, &mut command)?;
        if !command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success()
        {
            return Err("Git clone failed. Check Git access and the remote URL".into());
        }
    }
    Ok((repo, sace_host::canonical_plain(&root)?))
}

/// Use a checkout's Git root, or the selected directory for a plain workspace.
fn local_workspace(target: &Path) -> super::Result<PathBuf> {
    if !target.is_dir() {
        return Err("the selected workspace path must be a directory".into());
    }
    let local = sace_host::canonical_plain(target)?;
    let no_git_metadata = || {
        local.ancestors().all(|directory| {
            directory
                .join(".git")
                .symlink_metadata()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        })
    };
    let result = sace_host::command("git")
        .current_dir(&local)
        .env("LC_ALL", "C")
        .args(["rev-parse", "--show-toplevel"])
        .output();
    match result {
        Ok(output) if output.status.success() => {
            let root = String::from_utf8(output.stdout)?;
            Ok(sace_host::canonical_plain(Path::new(
                root.trim_end_matches(['\r', '\n']),
            ))?)
        }
        Ok(output)
            if output.stderr.starts_with(b"fatal: not a git repository") && no_git_metadata() =>
        {
            Ok(local)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && no_git_metadata() => {
            Ok(local)
        }
        Ok(_) => Err(format!(
            "Git could not resolve the workspace root at {}",
            local.display()
        )
        .into()),
        Err(error) => Err(error.into()),
    }
}

fn repo_id(explicit: Option<&str>, fallback: Option<&str>) -> super::Result<String> {
    let id = explicit
        .or(fallback)
        .ok_or("choose a repository id with --repo <id>")?;
    crate::registry::validate_repo_id(id)?;
    Ok(id.into())
}

pub(crate) fn origin_url(root: &Path, remote: &str) -> super::Result<String> {
    let output = sace_host::command("git")
        .current_dir(root)
        .args(["config", "--get", &format!("remote.{remote}.url")])
        .output()?;
    if !output.status.success() {
        return Err(format!("the checkout has no Git remote named `{remote}`").into());
    }
    Ok(String::from_utf8(output.stdout)?.trim_end().into())
}

/// `[bridges.git] remote` for a checkout `sace up` serves (#219): the checkout's `sace.toml`
/// overlaid by the repo's `local.toml` in `data_dir`, as the daemon's automatic sync reads them.
/// An invalid `sace.toml` is ignored (the daemon then serves the repo with auto-detection); an
/// unreadable or invalid `local.toml` is an error, as it fails automatic sync.
pub(super) fn configured_remote(
    root: &Path,
    data_dir: &Path,
    repo: &str,
) -> super::Result<Option<String>> {
    let committed = match fs::read_to_string(root.join(sace_sgp::repo_config::CONFIG_PATH)) {
        Ok(text) => sace_sgp::repo_config::RepoConfig::parse(&text)
            .map(|config| config.git)
            .unwrap_or_default(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            sace_sgp::repo_config::GitBridge::default()
        }
        Err(error) => return Err(error.into()),
    };
    let local = crate::repo_layout::read_local_text(data_dir, repo)?
        .map(|text| sace_sgp::repo_config::LocalConfig::parse(&text))
        .transpose()
        .map_err(|_| "the repo's local.toml is invalid: fix it before `sace up`")?;
    Ok(match local {
        Some(local) => committed.overlaid(&local.git).remote,
        None => committed.remote,
    })
}

/// The remote an unset `[bridges.git] remote` stands for (#219), and the one `sace up` saves
/// credentials for: `configured` when set (it must already be a remote of the checkout, never a
/// URL or path), else `origin`, else the checkout's only remote.
pub(crate) fn upstream_remote(root: &Path, configured: Option<&str>) -> super::Result<String> {
    if let Some(name) = configured {
        if origin_url(root, name).is_err() {
            return Err(format!(
                "`[bridges.git] remote` names `{name}`, which this checkout does not configure \
                 (see `git remote -v`)"
            )
            .into());
        }
        return Ok(name.into());
    }
    if origin_url(root, "origin").is_ok() {
        return Ok("origin".into());
    }
    let output = sace_host::command("git")
        .current_dir(root)
        .arg("remote")
        .output()?;
    if !output.status.success() {
        return Err("cannot list the checkout's Git remotes".into());
    }
    let names = String::from_utf8(output.stdout)?;
    let mut names = names.lines().filter(|name| !name.is_empty());
    match (names.next(), names.next()) {
        (Some(only), None) => Ok(only.into()),
        (None, _) => Err("the checkout has no configured Git remote".into()),
        (Some(_), Some(_)) => Err(
            "the checkout has several Git remotes and none is `origin`: name one with \
             `[bridges.git] remote` in sace.toml or local.toml"
                .into(),
        ),
    }
}

fn credentials(home: &Path) -> super::Result<BTreeMap<String, Credential>> {
    match fs::read(home.join("credentials.json")) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|_| "invalid SACE Git credential store".into())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn save_credential(
    home: &Path,
    url: &str,
    token: Option<String>,
    prompt: bool,
    username: Option<&str>,
) -> super::Result<()> {
    if token.is_none() && !prompt {
        return Ok(());
    }
    let authority = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .filter(|host| !host.is_empty() && !host.contains('@'));
    if authority.is_none() || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(
            "explicit Git credentials require an HTTPS URL without embedded credentials".into(),
        );
    }
    let credential = if let Some(password) = token {
        Credential {
            username: username.unwrap_or("oauth2").into(),
            password,
        }
    } else {
        prompt_credential(url, username)?
    };
    if [&credential.username, &credential.password]
        .into_iter()
        .any(|value| value.is_empty() || value.chars().any(char::is_control))
    {
        return Err("Git credentials must be nonempty and contain no control characters".into());
    }
    let mut saved = credentials(home)?;
    saved.insert(url.into(), credential);
    super::write_private(&home.join("credentials.json"), &serde_json::to_vec(&saved)?)
}

fn prompt_credential(url: &str, username: Option<&str>) -> super::Result<Credential> {
    if username.is_some_and(|name| name.chars().any(char::is_control)) {
        return Err("Git username contains a control character".into());
    }
    let mut child = sace_host::command("git")
        .args(["credential", "fill"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child
        .stdin
        .take()
        .ok_or("cannot send URL to git credential fill")?;
    writeln!(input, "url={url}")?;
    if let Some(username) = username {
        writeln!(input, "username={username}")?;
    }
    writeln!(input)?;
    drop(input);
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err("Git credential prompt failed".into());
    }
    let result = String::from_utf8(output.stdout).map_err(|_| "invalid Git credential response")?;
    let mut lines = result.lines();
    let username = lines
        .find_map(|line| line.strip_prefix("username="))
        .ok_or("Git did not return a username")?;
    let password = result
        .lines()
        .find_map(|line| line.strip_prefix("password="))
        .ok_or("Git did not return a password")?;
    Ok(Credential {
        username: username.into(),
        password: password.into(),
    })
}

pub(crate) fn configure_auth(home: &Path, url: &str, command: &mut Command) -> super::Result<()> {
    // Git executes this helper under its own shell on every platform. Values
    // go through the child's environment, separate from the command and config.
    const HELPER: &str = "!f() { if test \"$1\" = get; then printf '%s\\n' \"username=$SACE_GIT_USERNAME\" \"password=$SACE_GIT_PASSWORD\"; fi; }; f";

    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_CURL_VERBOSE");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_TRACE") {
            command.env_remove(name);
        }
    }
    if let Some(credential) = credentials(home)?.get(url) {
        if command.get_program() == "gh" {
            let github = url
                .strip_prefix("https://")
                .and_then(|url| url.split(['/', ':']).next())
                .is_some_and(|host| host.eq_ignore_ascii_case("github.com"));
            if github
                && std::env::var_os("GH_TOKEN").is_none()
                && std::env::var_os("GITHUB_TOKEN").is_none()
            {
                command.env("GH_TOKEN", &credential.password);
            }
            return Ok(());
        }
        let slot = std::env::var("GIT_CONFIG_COUNT")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(0);
        let count = slot.checked_add(3).ok_or("too many Git config entries")?;
        let helper_key = format!("credential.{url}.helper");
        command
            .env("GIT_CONFIG_COUNT", count.to_string())
            .env(format!("GIT_CONFIG_KEY_{slot}"), &helper_key)
            .env(format!("GIT_CONFIG_VALUE_{slot}"), "")
            .env(format!("GIT_CONFIG_KEY_{}", slot + 1), &helper_key)
            .env(format!("GIT_CONFIG_VALUE_{}", slot + 1), HELPER)
            .env(
                format!("GIT_CONFIG_KEY_{}", slot + 2),
                format!("http.{url}.followRedirects"),
            )
            .env(format!("GIT_CONFIG_VALUE_{}", slot + 2), "false")
            .env("SACE_GIT_USERNAME", &credential.username)
            .env("SACE_GIT_PASSWORD", &credential.password);
    }
    Ok(())
}

/// Apply credentials saved by the managed daemon's CLI to one network command.
pub(crate) fn configure_daemon_git(
    url: &str,
    command: &mut Command,
) -> Result<(), sace_git::GitBridgeError> {
    let stop = std::env::var_os("SACE_MANAGED_STOP").map(PathBuf::from);
    if let Some(home) = stop.as_deref().and_then(Path::parent) {
        configure_auth(home, url, command).map_err(|error| {
            sace_git::GitBridgeError::Git(format!("configure saved Git credentials: {error}"))
        })?;
    }
    Ok(())
}

pub(crate) struct RepoGitHost<'a>(pub &'a crate::registry::RepoHandle);

impl sace_git::pr::PrExportHost for RepoGitHost<'_> {
    fn with_store<R>(
        &mut self,
        operation: impl FnOnce(&mut dyn sace_engine::ObjectStore) -> R,
    ) -> R {
        self.0.sgp().with_writer_store(|store| operation(store))
    }

    fn configure_git(
        &self,
        url: &str,
        command: &mut Command,
    ) -> Result<(), sace_git::GitBridgeError> {
        configure_daemon_git(url, command)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        configure_auth, configured_remote, local_workspace, origin_url, save_credential,
        upstream_remote,
    };
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::Stdio;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> super::super::Result<()> {
        let status = sace_host::command("git")
            .current_dir(dir)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("git {args:?} failed").into())
        }
    }

    #[test]
    fn local_workspace_supports_non_git_but_retains_git_errors() -> super::super::Result<()> {
        let workspace = sace_host::ScratchDir::new("cli-local-workspace")?;
        let nested = workspace.path().join("sub");
        fs::create_dir_all(&nested)?;
        assert_eq!(
            local_workspace(&nested)?,
            sace_host::canonical_plain(&nested)?
        );

        fs::write(workspace.path().join(".git"), "gitdir: missing-metadata\n")?;
        assert!(local_workspace(&nested).is_err());
        fs::remove_file(workspace.path().join(".git"))?;

        git(workspace.path(), &["init", "--quiet"])?;
        assert_eq!(
            local_workspace(&nested)?,
            sace_host::canonical_plain(workspace.path())?
        );
        Ok(())
    }

    #[test]
    fn an_upstream_only_checkout_uses_its_configured_bridge_remote() -> super::super::Result<()> {
        let dir = Scratch(
            std::env::temp_dir().join(format!("sace-bridge-remote-test-{}", std::process::id())),
        );
        let root = dir.0.join("work");
        let data = dir.0.join("data");
        fs::create_dir_all(&root)?;
        fs::create_dir_all(&data)?;
        git(&root, &["init", "--quiet"])?;
        let url = "https://sace.example.invalid/team/upstream.git";
        git(&root, &["remote", "add", "upstream", url])?;
        fs::write(
            root.join("sace.toml"),
            "[bridges.git]\nremote = \"upstream\"\n",
        )?;
        // #219: there is no `origin`; `[bridges.git] remote` names the checkout's only remote.
        assert!(origin_url(&root, "origin").is_err());
        let configured = configured_remote(&root, &data, "work")?;
        assert_eq!(configured.as_deref(), Some("upstream"));
        // Automatic sync and saved credentials both use the configured remote.
        let remote = upstream_remote(&root, configured.as_deref())?;
        assert_eq!(remote, "upstream");
        let credential_url = origin_url(&root, &remote)?;
        assert_eq!(credential_url, url);
        save_credential(
            &dir.0,
            &credential_url,
            Some("fixture-token".into()),
            false,
            None,
        )?;
        let mut fetch = sace_host::command("git");
        configure_auth(&dir.0, &credential_url, &mut fetch)?;
        assert!(
            fetch
                .get_envs()
                .any(|(key, value)| key == "SACE_GIT_PASSWORD"
                    && value == Some(std::ffi::OsStr::new("fixture-token")))
        );
        // The repo's `local.toml` overrides the committed remote.
        git(
            &root,
            &[
                "remote",
                "add",
                "mirror",
                "https://sace.example.invalid/team/mirror.git",
            ],
        )?;
        fs::write(
            data.join("work.local.toml"),
            "[bridges.git]\nremote = \"mirror\"\n",
        )?;
        assert_eq!(
            configured_remote(&root, &data, "work")?.as_deref(),
            Some("mirror")
        );
        // A configured name the checkout does not have is refused, never fetched.
        assert!(upstream_remote(&root, Some("missing")).is_err());
        Ok(())
    }

    #[test]
    fn without_bridge_config_origin_else_the_only_remote_is_used() -> super::super::Result<()> {
        let dir = Scratch(
            std::env::temp_dir().join(format!("sace-only-remote-test-{}", std::process::id())),
        );
        let root = dir.0.join("work");
        fs::create_dir_all(&root)?;
        git(&root, &["init", "--quiet"])?;
        git(
            &root,
            &[
                "remote",
                "add",
                "upstream",
                "https://sace.example.invalid/a.git",
            ],
        )?;
        assert_eq!(configured_remote(&root, &dir.0, "work")?, None);
        assert_eq!(upstream_remote(&root, None)?, "upstream");
        git(
            &root,
            &[
                "remote",
                "add",
                "fork",
                "https://sace.example.invalid/b.git",
            ],
        )?;
        assert!(upstream_remote(&root, None).is_err());
        git(
            &root,
            &[
                "remote",
                "add",
                "origin",
                "https://sace.example.invalid/c.git",
            ],
        )?;
        assert_eq!(upstream_remote(&root, None)?, "origin");
        Ok(())
    }

    #[test]
    fn a_saved_token_overrides_git_helpers_for_its_url() -> super::super::Result<()> {
        let dir = Scratch(
            std::env::temp_dir().join(format!("sace-credential-test-{}", std::process::id())),
        );
        fs::create_dir_all(&dir.0)?;
        let config = dir.0.join("gitconfig");
        fs::write(
            &config,
            "[credential]\nhelper = \"!printf 'username=old\\\\npassword=old\\\\n'\"\n",
        )?;
        let url = "https://sace.example.invalid/team/project.git";
        save_credential(
            &dir.0,
            url,
            Some("fixture-token".into()),
            false,
            Some("fixture-user"),
        )?;
        let mut git = sace_host::command("git");
        git.args(["credential", "fill"])
            .current_dir(&dir.0)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        configure_auth(&dir.0, url, &mut git)?;
        assert!(git.get_args().all(|arg| arg != "fixture-token"));
        let mut child = git.spawn()?;
        let mut input = child
            .stdin
            .take()
            .ok_or("missing credential helper input")?;
        writeln!(input, "url={url}\n")?;
        drop(input);
        let output = child.wait_with_output()?;
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout)?;
        assert!(text.lines().any(|line| line == "username=fixture-user"));
        assert!(text.lines().any(|line| line == "password=fixture-token"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let permissions = fs::metadata(dir.0.join("credentials.json"))?.permissions();
            assert_eq!(permissions.mode() & 0o777, 0o600);
        }
        Ok(())
    }
}
