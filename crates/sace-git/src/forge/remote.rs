//! Remote URL parsing, forge detection, compare URLs, and manual PR instructions.

use super::{ForgeKind, ForgeRepo};

const BITBUCKET_CLOUD: &str = "bitbucket.org";
const AZURE_DEVOPS: &str = "dev.azure.com";

/// Parses a Git remote (`https://`, `http://`, `ssh://` or SCP-style `[user@]host:path`) into
/// its forge repository. Embedded credentials are dropped and never echoed in errors.
/// `explicit_kind` (`[bridges.git] forge`) overrides host-based detection, which only knows
/// `github.*`, `gitlab.*`, `bitbucket.*`, `dev.azure.com` and `*.visualstudio.com` and falls back
/// to [`ForgeKind::None`]. `explicit_host` (`[bridges.git] forge_host`, `host[:port]`) replaces
/// the web host, for example when the SSH host differs from the web UI host.
pub fn parse_forge_remote(
    remote_url: &str,
    explicit_kind: Option<ForgeKind>,
    explicit_host: Option<&str>,
) -> Result<ForgeRepo, String> {
    let remote = split_remote(remote_url.trim())?;
    let (host, web_root) = if let Some(value) = explicit_host {
        let (host, port) = parse_forge_host(value)?;
        let root = web_root("https", &host, port.as_deref());
        (host, root)
    } else {
        let host = web_host(&remote.host);
        let root = web_root(remote.web_scheme, &host, remote.web_port.as_deref());
        (host, root)
    };
    let kind = explicit_kind.unwrap_or_else(|| detect_kind(&host));
    let (owner_path, repo, base_url) = match kind {
        ForgeKind::Github => match remote.segments.as_slice() {
            [owner, repo] => (
                owner.clone(),
                repo.clone(),
                format!("{web_root}/{owner}/{repo}"),
            ),
            _ => return Err("a GitHub remote path must be `owner/repo`".into()),
        },
        ForgeKind::Gitlab | ForgeKind::None => {
            let Some((repo, owners)) = remote.segments.split_last() else {
                return Err("remote path is empty".into());
            };
            if kind == ForgeKind::Gitlab && owners.is_empty() {
                return Err("a GitLab remote path must be `group[/subgroup...]/repo`".into());
            }
            let base_url = format!("{web_root}/{}", remote.segments.join("/"));
            (owners.join("/"), repo.clone(), base_url)
        }
        ForgeKind::Bitbucket => bitbucket_parts(&host, &web_root, &remote.segments)?,
        ForgeKind::AzureDevops => azure_parts(&web_root, &remote.segments)?,
    };
    Ok(ForgeRepo {
        kind,
        host,
        owner_path,
        repo,
        base_url,
    })
}

/// Validates `[bridges.git] forge_host`: a plain host name with an optional `:port`, so no
/// scheme, credentials, path, option or whitespace reaches a URL or `--repo` argument.
pub fn parse_forge_host(value: &str) -> Result<(String, Option<String>), String> {
    let (host, port) = value
        .rsplit_once(':')
        .map_or((value, None), |(host, port)| (host, Some(port)));
    let host = host.to_ascii_lowercase();
    if !is_plain_host(&host) || port.is_some_and(|port| !is_port(port)) {
        return Err(format!(
            "forge host `{value}` must be a plain host name with an optional `:port` (no \
             scheme, credentials, path or whitespace)"
        ));
    }
    Ok((host, port.map(str::to_owned)))
}

/// A remote split into host, web scheme / port and plain path segments.
struct ParsedRemote {
    host: String,
    web_scheme: &'static str,
    web_port: Option<String>,
    segments: Vec<String>,
}

fn split_remote(url: &str) -> Result<ParsedRemote, String> {
    if url.is_empty() || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("remote URL must be non-empty with no whitespace or control characters".into());
    }
    let (scheme, authority, path) = if let Some((scheme, rest)) = url.split_once("://") {
        let (authority, path) = rest
            .split_once('/')
            .ok_or("remote URL has no repository path")?;
        (scheme.to_ascii_lowercase(), authority, path)
    } else {
        let (authority, path) = url
            .split_once(':')
            .filter(|(authority, _)| !authority.contains('/'))
            .ok_or("remote is neither a URL nor SCP-style `host:path`")?;
        ("scp".to_owned(), authority, path)
    };
    // Credentials (`user:token@`) are dropped here and never echoed.
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port)) if scheme != "scp" => (host, Some(port)),
        _ => (host_port, None),
    };
    let host = host.to_ascii_lowercase();
    if !is_plain_host(&host) {
        return Err(format!("remote host `{host}` is not a plain host name"));
    }
    if port.is_some_and(|port| !is_port(port)) {
        return Err("remote port is not a number from 1 to 65535".into());
    }
    let (web_scheme, web_port) = match scheme.as_str() {
        "https" => ("https", port),
        "http" => ("http", port),
        "ssh" | "git+ssh" | "ssh+git" | "scp" => ("https", None),
        other => {
            return Err(format!(
                "unsupported remote scheme `{other}` (use https, http, ssh or `host:path`)"
            ));
        }
    };
    Ok(ParsedRemote {
        host,
        web_scheme,
        web_port: web_port.map(str::to_owned),
        segments: path_segments(path)?,
    })
}

fn path_segments(path: &str) -> Result<Vec<String>, String> {
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let segments: Vec<String> = path.split('/').map(str::to_owned).collect();
    if path.is_empty() || !segments.iter().all(|segment| is_plain_segment(segment)) {
        return Err(
            "remote path must be `/`-separated plain names (letters, digits, `.`, `_`, `-`, \
             `~`, `%`) with no empty, `.` or `..` segment and none starting with `-`"
                .into(),
        );
    }
    Ok(segments)
}

fn is_plain_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment.starts_with('-')
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-~%".contains(&b))
}

fn is_plain_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with(['-', '.'])
        && !host.ends_with(['-', '.'])
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

fn is_port(port: &str) -> bool {
    port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|n| n > 0)
}

/// The web host for an SSH-only host name.
fn web_host(host: &str) -> String {
    match host {
        "ssh.github.com" => "github.com",
        "ssh.dev.azure.com" | "vs-ssh.visualstudio.com" => AZURE_DEVOPS,
        other => other,
    }
    .to_owned()
}

fn web_root(scheme: &str, host: &str, port: Option<&str>) -> String {
    port.map_or_else(
        || format!("{scheme}://{host}"),
        |port| format!("{scheme}://{host}:{port}"),
    )
}

fn detect_kind(host: &str) -> ForgeKind {
    if host.starts_with("github.") {
        ForgeKind::Github
    } else if host.starts_with("gitlab.") {
        ForgeKind::Gitlab
    } else if host.starts_with("bitbucket.") {
        ForgeKind::Bitbucket
    } else if host == AZURE_DEVOPS || host.ends_with(".visualstudio.com") {
        ForgeKind::AzureDevops
    } else {
        ForgeKind::None
    }
}

/// Bitbucket Cloud is `workspace/repo`; Bitbucket Server / Data Center clones from
/// `[context/]scm/KEY/repo` (HTTP) or `KEY/repo` (SSH) and browses `projects/KEY/repos/repo`
/// (`users/name/repos/repo` for a `~name` personal project).
fn bitbucket_parts(
    host: &str,
    web_root: &str,
    segments: &[String],
) -> Result<(String, String, String), String> {
    if host == BITBUCKET_CLOUD {
        return match segments {
            [workspace, repo] => Ok((
                workspace.clone(),
                repo.clone(),
                format!("{web_root}/{workspace}/{repo}"),
            )),
            _ => Err("a Bitbucket Cloud remote path must be `workspace/repo`".into()),
        };
    }
    let (context, rest) = match segments.iter().position(|segment| segment == "scm") {
        Some(index) => (&segments[..index], &segments[index + 1..]),
        None => (&segments[..0], segments),
    };
    let [key, repo] = rest else {
        return Err("a Bitbucket Server remote path must be `[scm/]PROJECT/repo`".into());
    };
    let mut root = web_root.to_owned();
    for part in context {
        root.push('/');
        root.push_str(part);
    }
    let owner = key
        .strip_prefix('~')
        .map_or_else(|| format!("projects/{key}"), |user| format!("users/{user}"));
    Ok((
        key.clone(),
        repo.clone(),
        format!("{root}/{owner}/repos/{repo}"),
    ))
}

/// `Azure DevOps` clones from `org/project/_git/repo` (HTTPS; on-premises collections add
/// segments before `_git`) or `v3/org/project/repo` (SSH).
fn azure_parts(web_root: &str, segments: &[String]) -> Result<(String, String, String), String> {
    if let [v3, org, project, repo] = segments
        && v3 == "v3"
    {
        return Ok((
            format!("{org}/{project}"),
            repo.clone(),
            format!("{web_root}/{org}/{project}/_git/{repo}"),
        ));
    }
    match segments.iter().position(|segment| segment == "_git") {
        Some(index) if index > 0 && index + 2 == segments.len() => {
            let owner = segments[..index].join("/");
            let repo = segments[index + 1].clone();
            let base_url = format!("{web_root}/{owner}/_git/{repo}");
            Ok((owner, repo, base_url))
        }
        _ => Err(
            "an Azure DevOps remote path must be `org/project/_git/repo` (HTTPS) or \
             `v3/org/project/repo` (SSH)"
                .into(),
        ),
    }
}

pub(super) fn compare_url_for(
    repo: &ForgeRepo,
    base_branch: &str,
    head_branch: &str,
) -> Option<String> {
    let url = &repo.base_url;
    let base = percent_encode(base_branch, false);
    let head = percent_encode(head_branch, false);
    match repo.kind {
        ForgeKind::Github => Some(format!(
            "{url}/compare/{}...{}?expand=1",
            percent_encode(base_branch, true),
            percent_encode(head_branch, true)
        )),
        ForgeKind::Gitlab => Some(format!(
            "{url}/-/merge_requests/new?merge_request%5Bsource_branch%5D={head}\
             &merge_request%5Btarget_branch%5D={base}"
        )),
        ForgeKind::Bitbucket if repo.host == BITBUCKET_CLOUD => {
            Some(format!("{url}/pull-requests/new?source={head}&dest={base}"))
        }
        ForgeKind::Bitbucket => Some(format!(
            "{url}/pull-requests?create&sourceBranch=refs%2Fheads%2F{head}\
             &targetBranch=refs%2Fheads%2F{base}"
        )),
        ForgeKind::AzureDevops => Some(format!(
            "{url}/pullrequestcreate?sourceRef={head}&targetRef={base}"
        )),
        ForgeKind::None => None,
    }
}

pub(super) fn manual_instructions_for(
    repo: &ForgeRepo,
    base_branch: &str,
    head_branch: &str,
) -> String {
    if let Some(url) = compare_url_for(repo, base_branch, head_branch) {
        format!(
            "Push `{head_branch}` to the remote, then open a pull request from `{head_branch}` \
             into `{base_branch}`: {url}"
        )
    } else {
        format!(
            "No forge is configured for {}: push `{head_branch}` and open a pull request (or \
             send the patch) from `{head_branch}` into `{base_branch}` by hand. Set \
             `[bridges.git] forge` in sace.toml for compare links and pull request automation.",
            repo.base_url
        )
    }
}

/// Percent-encodes everything but RFC 3986 unreserved bytes (and `/` when `keep_slash`).
fn percent_encode(text: &str, keep_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) || (keep_slash && byte == b'/') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0F)]));
        }
    }
    out
}
