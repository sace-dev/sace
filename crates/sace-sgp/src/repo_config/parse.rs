//! Section parsing, validation, and guardrail helpers for `sace.toml` and `local.toml`.

use super::{
    AdapterSection, CodegenSpec, ConfigIssue, GitBridge, MAX_CONFIG_BYTES, NarrowTemplate,
    ParsedRepoConfig, RepoConfig, SAL_CHECKERS, TYPESCRIPT_CHECKERS, TestSuite, policy, value,
};
use sace_adapter_text::pattern::Pattern;
use std::collections::{BTreeMap, BTreeSet};
use value::Value;

pub(super) fn parse_root(text: &str) -> Result<BTreeMap<String, Value>, Vec<ConfigIssue>> {
    if text.len() > MAX_CONFIG_BYTES {
        return Err(vec![ConfigIssue::new(
            "",
            format!("file is larger than {MAX_CONFIG_BYTES} bytes"),
        )]);
    }
    let root = value::parse(text).map_err(|e| {
        vec![ConfigIssue::new(
            "",
            format!("line {}: {}", e.line, e.message),
        )]
    })?;
    if let Some(cleanup) = root.get("cleanup") {
        let removable = matches!(cleanup, Value::Array(gates) if !gates.is_empty()
        && sace_adapter_config::toml::partition(text).is_some_and(|parts| {
            parts.iter()
                .filter(|part| part.kind == "array_table" && part.path == "cleanup")
                .count()
                == gates.len()
        }));
        if !removable {
            return Err(vec![ConfigIssue::new(
                "cleanup",
                "declare each cleanup gate as a top-level [[cleanup]] table block so it can be retired or cancelled cleanly",
            )]);
        }
    }
    Ok(root)
}

/// Whether `path` is a file of `paths` or a directory holding one.
pub(super) fn path_exists(paths: &BTreeSet<String>, path: &str) -> bool {
    if paths.contains(path) {
        return true;
    }
    let dir = format!("{path}/");
    paths
        .range(dir.clone()..)
        .next()
        .is_some_and(|p| p.starts_with(&dir))
}

/// The keys of one table, consumed as they are read; whatever is left over is an unknown key.
pub(super) struct Fields {
    prefix: String,
    table: BTreeMap<String, Value>,
}

impl Fields {
    pub(super) fn new(prefix: String, table: BTreeMap<String, Value>) -> Self {
        Self { prefix, table }
    }

    fn key(&self, name: &str) -> String {
        if self.prefix.is_empty() {
            name.to_string()
        } else {
            format!("{}.{name}", self.prefix)
        }
    }

    pub(super) fn take(&mut self, name: &str) -> Option<Value> {
        self.table.remove(name)
    }

    pub(super) fn table(
        &mut self,
        name: &str,
        issues: &mut Vec<ConfigIssue>,
    ) -> Option<BTreeMap<String, Value>> {
        match self.take(name)? {
            Value::Table(t) => Some(t),
            other => {
                issues.push(ConfigIssue::new(
                    self.key(name),
                    format!("must be a table, not {}", other.kind()),
                ));
                None
            }
        }
    }

    fn string(&mut self, name: &str, issues: &mut Vec<ConfigIssue>) -> Option<String> {
        let key = self.key(name);
        match self.take(name)? {
            Value::String(s) => Some(s),
            other => {
                issues.push(ConfigIssue::new(
                    key,
                    format!("must be a string, not {}", other.kind()),
                ));
                None
            }
        }
    }

    pub(super) fn path(&mut self, name: &str, issues: &mut Vec<ConfigIssue>) -> Option<String> {
        let key = self.key(name);
        let raw = self.string(name, issues)?;
        match normalize_rel_path(&raw) {
            Ok(p) => Some(p),
            Err(e) => {
                issues.push(ConfigIssue::new(key, e));
                None
            }
        }
    }

    fn paths(&mut self, name: &str, issues: &mut Vec<ConfigIssue>) -> Vec<String> {
        let key = self.key(name);
        let Some(v) = self.take(name) else {
            return Vec::new();
        };
        strings(&key, v, issues)
            .into_iter()
            .enumerate()
            .filter_map(|(i, s)| match normalize_rel_path(&s) {
                Ok(p) => Some(p),
                Err(e) => {
                    issues.push(ConfigIssue::new(format!("{key}[{i}]"), e));
                    None
                }
            })
            .collect()
    }

    fn globs(&mut self, name: &str, issues: &mut Vec<ConfigIssue>) -> Vec<String> {
        let key = self.key(name);
        self.take(name)
            .map(|v| glob_list(&key, v, issues))
            .unwrap_or_default()
    }

    /// Report every key not consumed (`expected` lists the valid ones).
    pub(super) fn finish(self, expected: &[&str], issues: &mut Vec<ConfigIssue>) {
        for name in self.table.keys() {
            let key = if self.prefix.is_empty() {
                name.clone()
            } else {
                format!("{}.{name}", self.prefix)
            };
            issues.push(ConfigIssue::new(
                key,
                format!("unknown key (expected one of: {})", expected.join(", ")),
            ));
        }
    }
}

/// `adapters`: an array of tables (`[[adapters]]`, each naming its `lang`) or a table keyed by
/// language (`[adapters.typescript]`, where the key is the `lang`).
fn adapter_sections(list: Value, issues: &mut Vec<ConfigIssue>) -> Vec<AdapterSection> {
    let entries: Vec<(String, Option<String>, Value)> = match list {
        Value::Array(items) => items
            .into_iter()
            .enumerate()
            .map(|(i, item)| (format!("adapters[{i}]"), None, item))
            .collect(),
        Value::Table(languages) => languages
            .into_iter()
            .map(|(lang, item)| (format!("adapters.{lang}"), Some(lang), item))
            .collect(),
        _ => {
            issues.push(ConfigIssue::new(
                "adapters",
                "must be an array of tables (`[[adapters]]`) or a table per language \
                 (`[adapters.typescript]`)",
            ));
            return Vec::new();
        }
    };
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let mut out = Vec::new();
    for (key, implied, item) in entries {
        let Value::Table(table) = item else {
            issues.push(ConfigIssue::new(&key, "must be a table"));
            continue;
        };
        let mut f = Fields::new(key.clone(), table);
        let lang = match implied {
            Some(lang) => {
                if f.take("lang").is_some() {
                    issues.push(ConfigIssue::new(
                        format!("{key}.lang"),
                        "is the table name already; remove the key",
                    ));
                }
                lang
            }
            None => f.string("lang", issues).unwrap_or_default(),
        };
        let lang_key = if key.starts_with("adapters[") {
            format!("{key}.lang")
        } else {
            key.clone()
        };
        if lang.is_empty()
            || !lang
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            issues.push(ConfigIssue::new(
                lang_key,
                "must be a registered adapter's language name (e.g. `typescript`, `text`)",
            ));
        } else if let Some(first) = seen.insert(lang.clone(), key.clone()) {
            issues.push(ConfigIssue::new(
                lang_key,
                format!("`{lang}` is already configured by {first}"),
            ));
        }
        let checker = f.string("checker", issues);
        if let Some(checker) = &checker {
            let known: Option<(&str, &[&str])> = match lang.as_str() {
                "typescript" => Some(("TypeScript", &TYPESCRIPT_CHECKERS)),
                "sal" => Some(("SAL", &SAL_CHECKERS)),
                _ => None,
            };
            let issue = match known {
                None => Some("only the `typescript` and `sal` adapters take a checker".to_owned()),
                Some((name, values)) if !values.contains(&checker.as_str()) => Some(format!(
                    "unknown {name} checker `{checker}` (expected one of: {})",
                    values.join(", ")
                )),
                Some(_) => None,
            };
            if let Some(issue) = issue {
                issues.push(ConfigIssue::new(format!("{key}.checker"), issue));
            }
        }
        let section = AdapterSection {
            root: f.path("root", issues),
            project: f.path("project", issues),
            include: f.globs("include", issues),
            exclude: f.globs("exclude", issues),
            checker,
            lang,
        };
        f.finish(
            &["lang", "root", "project", "include", "exclude", "checker"],
            issues,
        );
        out.push(section);
    }
    out
}

fn test_suite(mut f: Fields, issues: &mut Vec<ConfigIssue>) -> TestSuite {
    let key = f.prefix.clone();
    let command = if let Some(v) = f.take("command") {
        command_list(&format!("{key}.command"), v, true, issues)
    } else {
        issues.push(ConfigIssue::new(
            format!("{key}.command"),
            "is required (an array: program, then arguments)",
        ));
        Vec::new()
    };
    let cwd = f.path("cwd", issues);
    let matches = f.globs("match", issues);
    let env = f
        .table("env", issues)
        .map(|t| string_map(&format!("{key}.env"), t, true, issues))
        .unwrap_or_default();
    let requires_local: Vec<String> = f
        .take("requires_local")
        .map(|v| strings(&format!("{key}.requires_local"), v, issues))
        .unwrap_or_default();
    for (i, var) in requires_local.iter().enumerate() {
        let k = format!("{key}.requires_local[{i}]");
        if !is_env_name(var) {
            issues.push(ConfigIssue::new(
                k,
                format!("`{var}` is not an environment variable name"),
            ));
        } else if env.contains_key(var) {
            issues.push(ConfigIssue::new(
                k,
                format!("`{var}` is also set in `env`; a local value must not be committed"),
            ));
        }
    }
    let runner = suite_runner(&mut f, issues);
    let narrow = narrow_template(&mut f, issues);
    // @sace-calls suite_timeout_secs
    let timeout_secs = suite_timeout_secs(&mut f, issues);
    let cacheable = match f.take("cacheable") {
        None => None,
        Some(Value::Bool(b)) => Some(b),
        Some(other) => {
            issues.push(ConfigIssue::new(
                format!("{key}.cacheable"),
                format!("must be a boolean, not {}", other.kind()),
            ));
            None
        }
    };
    f.finish(
        &[
            "command",
            "cwd",
            "match",
            "env",
            "requires_local",
            "runner",
            "narrow",
            "cacheable",
            "timeout_secs",
        ],
        issues,
    );
    TestSuite {
        command,
        cwd,
        matches,
        env,
        requires_local,
        runner,
        narrow,
        cacheable,
        timeout_secs,
    }
}

pub(super) fn suite_runner(f: &mut Fields, issues: &mut Vec<ConfigIssue>) -> Option<String> {
    let runner = f.string("runner", issues)?;
    if !crate::runner_port::known_runner(&runner) {
        issues.push(ConfigIssue::new(
            format!("{}.runner", f.prefix),
            format!("unknown test runner `{runner}`"),
        ));
    }
    Some(runner)
}

pub(super) fn narrow_template(
    f: &mut Fields,
    issues: &mut Vec<ConfigIssue>,
) -> Option<NarrowTemplate> {
    let mut fields = Fields::new(format!("{}.narrow", f.prefix), f.table("narrow", issues)?);
    let files = fields.string("files", issues).unwrap_or_default();
    if files != "{files}" {
        issues.push(ConfigIssue::new(
            format!("{}.files", fields.prefix),
            "must be `{files}`",
        ));
    }
    let key = format!("{}.names", fields.prefix);
    let names = fields
        .take("names")
        .map(|v| strings(&key, v, issues))
        .unwrap_or_default();
    if !names.is_empty()
        && names
            .iter()
            .filter(|s| s.as_str() == "{names_regex}")
            .count()
            != 1
    {
        issues.push(ConfigIssue::new(
            key,
            "must contain one `{names_regex}` argument",
        ));
    }
    fields.finish(&["files", "names"], issues);
    Some(NarrowTemplate { files, names })
}

pub(super) fn bridges_section(
    bridges: BTreeMap<String, Value>,
    issues: &mut Vec<ConfigIssue>,
) -> GitBridge {
    let mut top = Fields::new("bridges".into(), bridges);
    let mut git = GitBridge::default();
    if let Some(table) = top.table("git", issues) {
        let mut f = Fields::new("bridges.git".into(), table);
        git.remote = f.string("remote", issues);
        git.branch = f.string("branch", issues);
        git.tracking_ref = f.string("tracking_ref", issues);
        git.forge = f.string("forge", issues);
        git.forge_host = f.string("forge_host", issues);
        for (name, v) in [
            ("remote", &git.remote),
            ("branch", &git.branch),
            ("tracking_ref", &git.tracking_ref),
        ] {
            if let Some(v) = v
                && !(is_ref_name(v) && sace_git::pr::is_plain_git_name(v))
            {
                // #223: the same plain-name rule `pull_from_git` and `export_pr` enforce, so an
                // option, URL or revision expression is refused when `sace.toml` is committed.
                issues.push(ConfigIssue::new(
                    format!("bridges.git.{name}"),
                    "must be a plain Git name of at most 255 bytes (ASCII letters, digits, `.`, \
                     `_`, `/` and `-`) that does not start with `-`",
                ));
            }
        }
        if git.tracking_ref.as_deref() == Some("main") {
            issues.push(ConfigIssue::new(
                "bridges.git.tracking_ref",
                "must not be `main`: the tracking ref mirrors the remote and is never the active \
                 branch",
            ));
        }
        if git
            .forge
            .as_deref()
            .is_some_and(|forge| sace_git::forge::ForgeKind::parse(forge).is_none())
        {
            issues.push(ConfigIssue::new(
                "bridges.git.forge",
                "must be `github`, `gitlab`, `bitbucket`, `azure-devops` or `none`",
            ));
        }
        if git
            .forge_host
            .as_deref()
            .is_some_and(|host| sace_git::forge::parse_forge_host(host).is_err())
        {
            // The value is not echoed: a mistyped `user:token@host` must not leak its token.
            issues.push(ConfigIssue::new(
                "bridges.git.forge_host",
                "must be a plain host name with an optional `:port` (no scheme, credentials, \
                 path or whitespace)",
            ));
        }
        f.finish(
            &["remote", "branch", "tracking_ref", "forge", "forge_host"],
            issues,
        );
    }
    top.finish(&["git"], issues);
    git
}

pub(super) fn check_suite_name(key: &str, name: &str, issues: &mut Vec<ConfigIssue>) {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        issues.push(ConfigIssue::new(
            key,
            "suite names use letters, digits, `_` and `-` only",
        ));
    }
}

fn strings(key: &str, v: Value, issues: &mut Vec<ConfigIssue>) -> Vec<String> {
    let Value::Array(items) = v else {
        issues.push(ConfigIssue::new(
            key,
            format!("must be an array of strings, not {}", v.kind()),
        ));
        return Vec::new();
    };
    items
        .into_iter()
        .enumerate()
        .filter_map(|(i, item)| match item {
            Value::String(s) => Some(s),
            other => {
                issues.push(ConfigIssue::new(
                    format!("{key}[{i}]"),
                    format!("must be a string, not {}", other.kind()),
                ));
                None
            }
        })
        .collect()
}

pub(super) fn glob_list(key: &str, v: Value, issues: &mut Vec<ConfigIssue>) -> Vec<String> {
    strings(key, v, issues)
        .into_iter()
        .enumerate()
        .filter_map(|(i, g)| match Pattern::parse(&g) {
            Ok(_) => Some(g),
            Err(e) => {
                issues.push(ConfigIssue::new(format!("{key}[{i}]"), e));
                None
            }
        })
        .collect()
}

/// A command array; `committed` refuses machine-specific programs and secret-looking arguments.
pub(super) fn command_list(
    key: &str,
    v: Value,
    committed: bool,
    issues: &mut Vec<ConfigIssue>,
) -> Vec<String> {
    let command = strings(key, v, issues);
    if command.is_empty() || command.iter().any(String::is_empty) {
        issues.push(ConfigIssue::new(
            key,
            "must be a non-empty array of non-empty strings (program, then arguments)",
        ));
        return command;
    }
    if committed {
        if is_absolute_path(&command[0]) {
            issues.push(ConfigIssue::new(
                format!("{key}[0]"),
                "is an absolute path, which is machine-specific: name a program on PATH or a \
                 repo-relative path, and put machine paths in local.toml",
            ));
        }
        for (i, arg) in command.iter().enumerate() {
            if let Some(why) = secret_value(arg) {
                issues.push(ConfigIssue::new(
                    format!("{key}[{i}]"),
                    format!("{why}; secrets belong in local.toml, never in the repo"),
                ));
            }
        }
    }
    command
}

/// An `env` table; `committed` refuses secret, machine-specific and absolute-path values.
pub(super) fn string_map(
    key: &str,
    table: BTreeMap<String, Value>,
    committed: bool,
    issues: &mut Vec<ConfigIssue>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (name, v) in table {
        let k = format!("{key}.{name}");
        let Value::String(value) = v else {
            issues.push(ConfigIssue::new(
                k,
                format!("must be a string, not {}", v.kind()),
            ));
            continue;
        };
        if !is_env_name(&name) {
            issues.push(ConfigIssue::new(
                k,
                "is not an environment variable name ([A-Za-z_][A-Za-z0-9_]*)",
            ));
            continue;
        }
        if committed {
            if let Some(why) = secret_env_name(&name) {
                issues.push(ConfigIssue::new(
                    k,
                    format!(
                        "{why}: secrets never go in the repo; list `{name}` in `requires_local` \
                         and set it in local.toml"
                    ),
                ));
                continue;
            }
            if let Some(why) = machine_env_name(&name) {
                issues.push(ConfigIssue::new(
                    k,
                    format!(
                        "{why}: list `{name}` in `requires_local` and set it per machine in \
                         local.toml"
                    ),
                ));
                continue;
            }
            if is_absolute_path(&value) {
                issues.push(ConfigIssue::new(
                    k,
                    "is an absolute path, which is machine-specific: use a repo-relative path or \
                     set it in local.toml",
                ));
                continue;
            }
            if let Some(why) = secret_value(&value) {
                issues.push(ConfigIssue::new(
                    k,
                    format!("{why}; secrets belong in local.toml, never in the repo"),
                ));
                continue;
            }
        }
        out.insert(name, value);
    }
    out
}

/// `raw` as a normalised repo-relative path (`/`-separated, no leading `./`, no trailing `/`), or
/// why it is not one.
pub fn normalize_rel_path(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    let s = s.strip_prefix("./").unwrap_or(s);
    let s = s.trim_end_matches('/');
    if s.is_empty() || s == "." {
        return Err("must be a non-empty repo-relative path".into());
    }
    if s.contains(['\\', '\0']) {
        return Err(format!(
            "`{}` holds a backslash or NUL; use `/` separators",
            s.escape_default()
        ));
    }
    if is_absolute_path(s) {
        return Err(format!(
            "`{s}` is absolute; paths in sace.toml are relative to the repo root"
        ));
    }
    if s.split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(format!(
            "`{s}` must not contain empty, `.` or `..` segments"
        ));
    }
    Ok(s.to_string())
}

fn is_absolute_path(s: &str) -> bool {
    let b = s.as_bytes();
    s.starts_with('/')
        || s.starts_with('~')
        || s.starts_with("\\\\")
        || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
}

fn is_env_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_ref_name(s: &str) -> bool {
    !s.trim().is_empty()
        && s.len() <= 255
        && !s.starts_with('-')
        && !s.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// Why environment variable `name` looks like it holds a secret.
fn secret_env_name(name: &str) -> Option<&'static str> {
    let upper = name.to_ascii_uppercase();
    let segs: Vec<&str> = upper.split('_').filter(|s| !s.is_empty()).collect();
    let secret = segs.iter().any(|s| {
        matches!(
            *s,
            "TOKEN"
                | "TOKENS"
                | "SECRET"
                | "SECRETS"
                | "PASSWORD"
                | "PASSWD"
                | "CREDENTIAL"
                | "CREDENTIALS"
                | "APIKEY"
        )
    }) || upper == "SACE_SESSION_KEY"
        || segs.windows(2).any(|w| {
            w[1] == "KEY" && matches!(w[0], "API" | "PRIVATE" | "ACCESS" | "SECRET" | "SIGNING")
        });
    secret.then_some("the name looks like a secret")
}

/// Why environment variable `name` looks machine-specific (ports, worker / memory limits).
fn machine_env_name(name: &str) -> Option<&'static str> {
    let upper = name.to_ascii_uppercase();
    upper
        .split('_')
        .any(|s| {
            matches!(
                s,
                "PORT" | "WORKERS" | "JOBS" | "THREADS" | "MEMORY" | "RAM" | "CPUS"
            )
        })
        .then_some("a port, worker or memory setting is machine tuning, not a repo fact")
}

/// Why `value` looks like a credential (well-known token prefixes, private keys, URLs with a
/// password).
fn secret_value(value: &str) -> Option<&'static str> {
    const PREFIXES: [&str; 11] = [
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "sk-",
        "sk_live_",
        "AKIA",
    ];
    let v = value.trim();
    if v.contains("-----BEGIN") {
        return Some("the value looks like a private key");
    }
    if PREFIXES
        .iter()
        .any(|p| v.starts_with(p) && v.len() >= p.len() + 12)
    {
        return Some("the value looks like an access token");
    }
    if let Some((_, rest)) = v.split_once("://") {
        let authority = rest.split('/').next().unwrap_or(rest);
        if let Some((userinfo, _)) = authority.rsplit_once('@')
            && userinfo.contains(':')
        {
            return Some("the value is a URL with a password");
        }
    }
    None
}

fn codegen_spec(mut f: Fields, issues: &mut Vec<ConfigIssue>) -> CodegenSpec {
    let command = f.string("command", issues).unwrap_or_default();
    let program = command.strip_prefix("./").unwrap_or(&command);
    if program.trim().is_empty()
        || program.trim() != program
        || normalize_rel_path(program).is_err()
    {
        issues.push(ConfigIssue::new(
            f.key("command"),
            "must name a non-empty executable on PATH or a safe repo-relative path",
        ));
    }
    let args = f
        .take("args")
        .map_or_else(Vec::new, |v| strings(&f.key("args"), v, issues));
    for (i, arg) in args.iter().enumerate() {
        let problem = if arg.contains('\0') {
            Some("argument contains a NUL")
        } else {
            secret_value(arg)
        };
        if let Some(problem) = problem {
            issues.push(ConfigIssue::new(format!("{}[{i}]", f.key("args")), problem));
        }
    }
    let allowed_output_paths = f.globs("allowed_output_paths", issues);
    if allowed_output_paths.is_empty()
        || allowed_output_paths.iter().any(|glob| {
            let glob = glob.trim();
            let glob = glob.strip_prefix("./").unwrap_or(glob);
            normalize_rel_path(glob).is_err()
                || !glob.bytes().any(|b| !matches!(b, b'/' | b'*' | b'?'))
        })
    {
        issues.push(ConfigIssue::new(
            f.key("allowed_output_paths"),
            "must contain non-empty repo-relative patterns scoped to particular output paths",
        ));
    }
    let timeout_ms = f
        .string("timeout_ms", issues)
        .and_then(|millis| millis.parse::<u64>().ok())
        .map(|millis| millis.clamp(1_000, 300_000));
    f.finish(
        &["command", "args", "allowed_output_paths", "timeout_ms"],
        issues,
    );
    CodegenSpec {
        command,
        args,
        allowed_output_paths,
        timeout_ms,
    }
}

pub(super) fn parse_repo_config(
    root: BTreeMap<String, Value>,
    issues: &mut Vec<ConfigIssue>,
) -> ParsedRepoConfig {
    // @sace-calls parse_cleanups
    let mut config = RepoConfig::default();
    let mut generators = BTreeMap::new();
    let mut top = Fields::new(String::new(), root);
    if let Some(repo) = top.table("repo", issues) {
        let mut f = Fields::new("repo".into(), repo);
        if f.take("eol").is_some() {
            issues.push(ConfigIssue::new(
                "repo.eol",
                "a line-ending policy is not supported yet (tracked in #61); remove the key",
            ));
        }
        config.repo.exclude = f.globs("exclude", issues);
        f.finish(&["exclude"], issues);
    }
    if let Some(list) = top.take("adapters") {
        config.adapters = adapter_sections(list, issues);
    }
    if let Some(tests) = top.table("tests", issues) {
        for (name, suite) in tests {
            let key = format!("tests.{name}");
            check_suite_name(&key, &name, issues);
            let Value::Table(suite) = suite else {
                issues.push(ConfigIssue::new(&key, "must be a table"));
                continue;
            };
            config
                .tests
                .insert(name, test_suite(Fields::new(key, suite), issues));
        }
    }
    if let Some(codegen) = top.table("codegen", issues) {
        for (name, generator) in codegen {
            let key = format!("codegen.{name}");
            check_suite_name(&key, &name, issues);
            let Value::Table(generator) = generator else {
                issues.push(ConfigIssue::new(&key, "must be a table"));
                continue;
            };
            generators.insert(name, codegen_spec(Fields::new(key, generator), issues));
        }
    }
    if let Some(sandbox) = top.table("sandbox", issues) {
        let mut f = Fields::new("sandbox".into(), sandbox);
        config.sandbox.reuse = f.paths("reuse", issues);
        config.sandbox.isolate = f.paths("isolate", issues);
        f.finish(&["reuse", "isolate"], issues);
    }
    if let Some(bridges) = top.table("bridges", issues) {
        config.git = bridges_section(bridges, issues);
    }
    if let Some(value) = top.take("policy") {
        if matches!(&value, Value::Table(fields) if fields.contains_key("cleanups")) {
            issues.push(ConfigIssue::new(
                "policy.cleanups",
                "use top-level [[cleanup]]",
            ));
        }
        config.policy = policy::parser::parse_policy(value, issues);
    }
    if let Some(value) = top.take("cleanup") {
        config.policy.cleanups = policy::parse_cleanups(value, issues);
    }
    top.finish(
        &[
            "repo", "adapters", "tests", "codegen", "sandbox", "bridges", "policy", "cleanup",
        ],
        issues,
    );
    ParsedRepoConfig {
        repo: config,
        codegen: generators,
    }
}

fn recover_repo_table(text: &str) -> Option<&str> {
    let mut offset = 0;
    let mut repo_start = None;
    let mut repo_end = text.len();
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with('[') {
            // Stop at the next table-like line even if that header is itself malformed.
            if repo_start.is_some() && repo_end == text.len() {
                repo_end = offset;
            }
            if let Ok((statements, _)) = sace_adapter_config::toml::parse(line)
                && let [header] = statements.as_slice()
                && header.display == "[repo]"
            {
                // Duplicate candidates are ambiguous when the rest of the syntax is broken.
                if repo_start.is_some() {
                    return None;
                }
                repo_start = Some(offset);
            }
        }
        offset += line.len();
    }
    repo_start.map(|start| &text[start..repo_end])
}

/// Recover valid repo-wide excludes from an invalid `sace.toml`.
///
/// Other settings still require full config validation. When the document syntax is
/// broken, recovery is limited to a standalone `[repo]` table.
pub fn extract_repo_excludes_best_effort(toml_text: &str) -> Vec<String> {
    if toml_text.len() > MAX_CONFIG_BYTES {
        return Vec::new();
    }
    let root = parse_root(toml_text).or_else(|_| {
        let repo_text = match sace_adapter_config::toml::partition(toml_text) {
            Some(parts) => parts
                .iter()
                .filter(|part| {
                    (part.kind == "table" && part.path == "repo")
                        || (part.kind == "key"
                            && (part.path == "repo" || part.path.starts_with("repo.")))
                })
                .map(|part| &toml_text[part.start..part.end])
                .collect::<String>(),
            None => recover_repo_table(toml_text)
                .unwrap_or_default()
                .to_string(),
        };
        parse_root(&repo_text)
    });
    let Ok(mut root) = root else {
        return Vec::new();
    };
    let Some(Value::Table(mut repo)) = root.remove("repo") else {
        return Vec::new();
    };
    repo.remove("exclude").map_or_else(Vec::new, |value| {
        glob_list("repo.exclude", value, &mut Vec::new())
    })
}

/// Optional `[tests.<name>] timeout_secs`: a positive whole number of seconds this suite's
/// `run_tests` may run before it is killed (the value parser already refused non-integers with
/// their line); `0` is refused here.
pub(super) fn suite_timeout_secs(f: &mut Fields, issues: &mut Vec<ConfigIssue>) -> Option<u64> {
    match f.take("timeout_secs")? {
        Value::Integer(secs) if secs > 0 => Some(secs),
        other => {
            let found = match other {
                Value::Integer(n) => n.to_string(),
                other => other.kind().to_owned(),
            };
            issues.push(ConfigIssue::new(
                f.key("timeout_secs"),
                format!("must be a positive whole number of seconds, not {found}"),
            ));
            None
        }
    }
}
