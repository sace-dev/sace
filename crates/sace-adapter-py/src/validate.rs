use sace_adapter_config::ConfigAdapter;
use sace_adapter_config::toml::{Value as TomlValue, parse_table};
use sace_engine::LanguageAdapter;
use sace_engine::adapter::{VALIDATION_INPUT_KIND, matches_validation_auxiliary_file};
use sace_engine::overlay::{self, ContainerOverlay, OverlayContainer};
use sace_host::{
    ProjectBins, ScratchDir, canonical_plain, link_any, plain_path, resolve_program, spawn_bounded,
    timeout_from_env,
};
use sace_model::{Diagnostic, Snapshot, SymbolId, SymbolMapEntry};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::path::{Component, Path, PathBuf};
use std::process::ExitStatus;
use std::time::Duration;

pub(crate) const AUXILIARY_FILES: [&str; 5] = [
    "pyproject.toml",
    "ty.toml",
    "pyrightconfig.json",
    "mypy.ini",
    "setup.cfg",
];

const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Checker {
    Ty,
    Pyrefly,
    Pyright,
    Mypy,
}

impl Checker {
    fn flags(self) -> &'static [&'static str] {
        match self {
            Self::Ty => &[
                "check",
                "--output-format=concise",
                "--color=never",
                "--no-progress",
                "--exit-zero-on-warning",
            ],
            Self::Pyrefly => &[
                "check",
                "--output-format=json",
                "--preset=default",
                "--skip-interpreter-query",
            ],
            Self::Pyright => &["--outputjson"],
            Self::Mypy => &["--output=json", "--no-incremental"],
        }
    }

    fn parse(self, text: &str) -> Result<Vec<Finding>, String> {
        match self {
            Self::Ty => Ok(parse_ty(text)),
            Self::Pyrefly => parse_pyrefly(text),
            Self::Pyright => parse_pyright(text),
            Self::Mypy => parse_mypy(text),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Finding {
    path: String,
    line: u32,
    column: usize,
    utf16: bool,
    message: String,
}

#[derive(Default)]
struct FileProjection {
    source: String,
    map: Vec<SymbolMapEntry>,
    checked: Option<SymbolId>,
    roots: BTreeSet<SymbolId>,
}

/// A source that does not parse leaves the type check unrun.
fn unparsed(diagnostics: Vec<Diagnostic>) -> Vec<Diagnostic> {
    diagnostics
        .into_iter()
        .map(Diagnostic::incomplete)
        .collect()
}

pub(crate) fn validate_scoped(
    adapter: &impl LanguageAdapter,
    repo_root: Option<&Path>,
    snapshot: &Snapshot,
    to_check: &BTreeSet<SymbolId>,
) -> Result<(), Vec<Diagnostic>> {
    let auxiliary: Vec<String> = AUXILIARY_FILES.into_iter().map(str::to_owned).collect();
    let mut scoped: BTreeSet<&str> = BTreeSet::new();
    let mut checked_by_ctr: BTreeMap<&str, &str> = BTreeMap::new();
    let mut checked_config: Option<&str> = None;
    for id in to_check {
        let Some(sv) = snapshot.symbols.get(id).filter(|sv| sv.alive) else {
            continue;
        };
        if sv.language == adapter.language() {
            scoped.insert(sv.symbol_id.as_str());
            checked_by_ctr
                .entry(sv.container_id.as_str())
                .or_insert(sv.symbol_id.as_str());
        } else if snapshot
            .containers
            .get(&sv.container_id)
            .is_some_and(|c| matches_validation_auxiliary_file(&c.path_meta, &auxiliary))
        {
            checked_config.get_or_insert(sv.symbol_id.as_str());
        }
    }
    let Some(anchor) = scoped.first().copied().or(checked_config) else {
        return Ok(());
    };
    let check_all = checked_config.is_some();
    let on_error = |message| vec![Diagnostic::not_run(anchor.into(), 1, message, None)];
    let overlay = validation_containers(snapshot, adapter.language(), &auxiliary);
    let is_target =
        |entry: &OverlayContainer<'_>| check_all || checked_by_ctr.contains_key(entry.id.as_str());
    let mut files = BTreeMap::new();
    let mut diagnostics = Vec::new();
    for entry in overlay.sources.iter().filter(|entry| is_target(entry)) {
        let id = entry.id.as_str();
        let projected =
            project(adapter, snapshot, entry, checked_by_ctr.get(id).copied()).map_err(on_error)?;
        for (path, file) in projected {
            let parsed = ruff_python_parser::parse_unchecked(
                &file.source,
                ruff_python_parser::ParseOptions::from(ruff_python_parser::Mode::Module),
            );
            for error in parsed.errors() {
                let offset = usize::from(error.location.start());
                if let Some(diag) = file.syntax_error(offset, error.error.to_string(), &scoped) {
                    diagnostics.push(diag);
                } else if check_all
                    || file
                        .map_entry(offset)
                        .is_none_or(|entry| entry.symbol_id.is_none())
                {
                    let target = checked_by_ctr.get(id).copied().unwrap_or(anchor);
                    let line = lines_before(&file.source, offset);
                    diagnostics.push(diagnostic(
                        target,
                        1,
                        format!("{path}:{line}: {}", error.error),
                    ));
                }
            }
            files.insert(path, file);
        }
    }
    if !diagnostics.is_empty() {
        return Err(unparsed(diagnostics));
    }
    let root = repo_root
        .map(Path::to_path_buf)
        .or_else(|| {
            std::env::var_os("SACE_REPO_ROOT")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| std::env::current_dir().ok());
    let checks = checkers(root.as_deref().map(ProjectBins::only)).map_err(on_error)?;
    if checks.is_empty() {
        // Graceful syntax-only fallback when no external type checker is installed, unless the
        // operator opts into fail-closed checking via `SACE_PY_REQUIRE_CHECKER=1` (#222 M9).
        if std::env::var("SACE_PY_REQUIRE_CHECKER")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
        {
            return Err(on_error(
                "no Python type checker found (tried ty, pyrefly, pyright, mypy in .venv, \
                 node_modules/.bin, and PATH); install one or unset SACE_PY_REQUIRE_CHECKER"
                    .into(),
            ));
        }
        return Ok(());
    }

    let inputs = files.keys().cloned().collect::<Vec<_>>();
    if inputs.is_empty() {
        return Ok(());
    }
    for entry in overlay.sources.iter().filter(|entry| !is_target(entry)) {
        files.extend(project(adapter, snapshot, entry, None).map_err(on_error)?);
    }
    let scratch = ScratchDir::new("sace-py-check").map_err(|error| {
        on_error(format!(
            "could not create Python checker workspace: {error}"
        ))
    })?;
    for (path, file) in &files {
        write_input(&scratch, path, &file.source).map_err(on_error)?;
    }
    let configs = projected_configs(snapshot, &overlay.configs).map_err(on_error)?;
    for (path, contents) in &configs {
        write_input(&scratch, path, contents).map_err(on_error)?;
    }
    link_host_venv(root.as_deref(), &scratch, &files, &configs);
    let canonical_root = canonical_plain(scratch.path()).ok();
    let timeout = timeout_from_env("SACE_PY_EXTERNAL_TIMEOUT_MS", CHECK_TIMEOUT);
    let mut last_failure = None;
    for (checker, program) in checks {
        let result = check_config_safety(checker, &configs)
            .and_then(|()| check_project(&scratch, checker, &program, &inputs, timeout));
        match result {
            Ok((status, findings))
                if status.success() || (status.code() == Some(1) && !findings.is_empty()) =>
            {
                for finding in findings {
                    let path = Path::new(&finding.path);
                    let path = path
                        .strip_prefix(scratch.path())
                        .ok()
                        .or_else(|| {
                            canonical_root
                                .as_ref()
                                .and_then(|root| path.strip_prefix(root).ok())
                        })
                        .unwrap_or(path);
                    let path = path.strip_prefix(".").unwrap_or(path);
                    if path.is_absolute() {
                        continue;
                    }
                    let file = path.to_str().and_then(|path| files.get(path)).or_else(|| {
                        files
                            .iter()
                            .find_map(|(name, file)| (Path::new(name) == path).then_some(file))
                    });
                    if let Some(file) = file {
                        if let Some(diag) =
                            checker_error_with_fallback(file, finding, &scoped, check_all, anchor)
                        {
                            diagnostics.push(diag);
                        }
                    } else {
                        diagnostics.push(diagnostic(
                            anchor,
                            1,
                            format!("{}:{}: {}", finding.path, finding.line, finding.message),
                        ));
                    }
                }
                return if diagnostics.is_empty() {
                    Ok(())
                } else {
                    Err(diagnostics)
                };
            }
            Ok((status, _)) => {
                last_failure = Some(format!(
                    "Python checker {} exited with {status} without usable diagnostics",
                    Path::new(&program).display(),
                ));
            }
            Err(message) => last_failure = Some(message),
        }
    }
    Err(on_error(
        last_failure.unwrap_or_else(|| "no Python checker completed".into()),
    ))
}

fn project(
    adapter: &impl LanguageAdapter,
    snapshot: &Snapshot,
    entry: &OverlayContainer<'_>,
    checked: Option<&str>,
) -> Result<BTreeMap<String, FileProjection>, String> {
    let mut projection = adapter.project_container(snapshot, entry.id)?;
    let roots = entry.root_ids(|symbol| symbol.kind == "import");
    Ok(projection
        .files
        .into_iter()
        .map(|(path, source)| {
            let map = projection.maps.remove(&path).unwrap_or_default();
            (
                path,
                FileProjection {
                    source,
                    map,
                    checked: checked.map(str::to_owned),
                    roots: roots.clone(),
                },
            )
        })
        .collect())
}

impl FileProjection {
    fn map_entry(&self, offset: usize) -> Option<&SymbolMapEntry> {
        self.map.iter().rev().find(|entry| {
            entry.start_byte <= offset
                && (offset < entry.end_byte
                    || (offset == self.source.len() && offset == entry.end_byte))
        })
    }

    fn syntax_error(
        &self,
        offset: usize,
        message: String,
        scoped: &BTreeSet<&str>,
    ) -> Option<Diagnostic> {
        let entry = self.map_entry(offset)?;
        let id = entry.symbol_id.as_deref()?;
        if !scoped.contains(id) {
            return None;
        }
        let prefix = self
            .source
            .get(entry.start_byte..offset)
            .unwrap_or_default();
        Some(diagnostic(
            id,
            entry
                .line_offset
                .saturating_add(lines_before(prefix, prefix.len()) - 1),
            message,
        ))
    }

    #[cfg(test)]
    fn checker_error(&self, finding: Finding, scoped: &BTreeSet<&str>) -> Option<Diagnostic> {
        checker_error_with_fallback(self, finding, scoped, false, "")
    }
}

fn checker_error_with_fallback(
    file: &FileProjection,
    finding: Finding,
    scoped: &BTreeSet<&str>,
    check_all: bool,
    fallback: &str,
) -> Option<Diagnostic> {
    let line = usize::try_from(finding.line).ok()?.checked_sub(1)?;
    let offset = if line == 0 {
        0
    } else {
        file.source.match_indices('\n').nth(line - 1)?.0 + 1
    };
    let line_text = file.source[offset..].split('\n').next()?;
    let mut units = 0;
    let column = line_text
        .char_indices()
        .find_map(|(byte, ch)| {
            if units >= finding.column {
                return Some(byte);
            }
            units += if finding.utf16 { ch.len_utf16() } else { 1 };
            None
        })
        .unwrap_or(line_text.len());
    let byte = offset + column;
    if let Some(diag) = file.syntax_error(byte, finding.message.clone(), scoped) {
        return Some(diag);
    }
    let entry = file.map_entry(byte);
    let entry_symbol = entry.and_then(|e| e.symbol_id.as_deref());
    if check_all {
        let target = entry_symbol.or(file.checked.as_deref()).unwrap_or(fallback);
        return Some(diagnostic(target, finding.line.max(1), finding.message));
    }
    // Surface unchecked module-level import and header diagnostics on the file's checked
    // symbol (or fallback) rather than silently dropping root causes (#137).
    if let Some(sym) = entry_symbol {
        if file.roots.contains(sym) {
            let target = file.checked.as_deref().unwrap_or(fallback);
            if !target.is_empty() {
                return Some(diagnostic(
                    target,
                    1,
                    format!("module import: {}", finding.message),
                ));
            }
        }
        return None;
    }
    let target = file.checked.as_deref().unwrap_or(fallback);
    (!target.is_empty()).then(|| diagnostic(target, 1, finding.message))
}

fn diagnostic(id: &str, line: u32, message: String) -> Diagnostic {
    Diagnostic {
        symbol_id: id.into(),
        line,
        message,
        suggestion: None,
    }
}

fn lines_before(source: &str, offset: usize) -> u32 {
    let count = source
        .as_bytes()
        .iter()
        .take(offset)
        .filter(|&&byte| byte == b'\n')
        .count();
    u32::try_from(count).unwrap_or(u32::MAX).saturating_add(1)
}

fn validation_containers<'a>(
    snapshot: &'a Snapshot,
    language: &str,
    auxiliary: &[String],
) -> ContainerOverlay<'a> {
    overlay::collect(
        snapshot,
        |container| matches_validation_auxiliary_file(&container.path_meta, auxiliary),
        |container| container.language == language,
    )
}

fn projected_configs(
    snapshot: &Snapshot,
    configs: &[OverlayContainer<'_>],
) -> Result<BTreeMap<String, String>, String> {
    let config = ConfigAdapter;
    let mut files = BTreeMap::new();
    for entry in configs {
        let Some(first) = entry.symbols.first() else {
            continue;
        };
        let container = entry.container;
        if container.kind == VALIDATION_INPUT_KIND || container.language == "text" {
            files.insert(container.path_meta.clone(), first.body.clone());
        } else {
            let projection = config.project_container(snapshot, entry.id)?;
            files.extend(projection.files);
        }
    }
    Ok(files)
}

fn write_input(scratch: &ScratchDir, path: &str, source: &str) -> Result<(), String> {
    let relative = Path::new(path);
    if path.is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(format!("invalid Python checker input path {path:?}"));
    }
    let target = scratch.path().join(relative);
    let result = target
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::write(&target, source));
    result.map_err(|error| format!("could not materialize Python checker input {path:?}: {error}"))
}

/// Expose the checkout's read-only `.venv` (host-installed dependencies) inside the isolated
/// scratch workspace without copying any tracked source or config files from disk (#137).
fn link_host_venv(
    root: Option<&Path>,
    scratch: &ScratchDir,
    files: &BTreeMap<String, FileProjection>,
    configs: &BTreeMap<String, String>,
) {
    let Some(root) = root.filter(|dir| dir.is_dir()) else {
        return;
    };
    if files
        .keys()
        .chain(configs.keys())
        .any(|p| p == ".venv" || p.starts_with(".venv/"))
    {
        return;
    }
    let venv = root.join(".venv");
    if !venv.is_dir() {
        return;
    }
    if let Ok(canonical) = canonical_plain(&venv) {
        let _ = link_any(&canonical, &scratch.path().join(".venv"));
    }
}

fn checkers(project: Option<ProjectBins<'_>>) -> Result<Vec<(Checker, OsString)>, String> {
    let mut candidates = vec![
        (Checker::Ty, OsString::from("ty")),
        (Checker::Pyrefly, OsString::from("pyrefly")),
    ];
    if let Some(configured) = std::env::var_os("SACE_PY_CHECKER").filter(|value| !value.is_empty())
    {
        let basename = Path::new(&configured)
            .file_stem()
            .and_then(OsStr::to_str)
            .map(str::to_ascii_lowercase);
        let parser = match basename.as_deref() {
            Some("ty") => Checker::Ty,
            Some("pyrefly") => Checker::Pyrefly,
            Some("mypy") => Checker::Mypy,
            _ => Checker::Pyright,
        };
        if let Some(program) = find_executable(&configured, project) {
            candidates.retain(|(checker, _)| *checker != parser);
            candidates.push((parser, program.into_os_string()));
        } else if !candidates
            .iter()
            .any(|(_, name)| find_executable(name, project).is_some())
        {
            return Err(format!(
                "SACE_PY_CHECKER executable {} was not found",
                Path::new(&configured).display(),
            ));
        }
    } else {
        candidates.extend([
            (Checker::Pyright, OsString::from("pyright")),
            (Checker::Mypy, OsString::from("mypy")),
        ]);
    }
    Ok(candidates
        .into_iter()
        .filter_map(|(checker, name)| {
            find_executable(&name, project).map(|program| (checker, program.into_os_string()))
        })
        .collect())
}

fn find_executable(name: &OsStr, project: Option<ProjectBins<'_>>) -> Option<PathBuf> {
    let path = if let Some(name) = name.to_str() {
        resolve_program(name, project)
    } else {
        let path = Path::new(name);
        if path.components().count() > 1 || path.is_absolute() {
            path.is_file().then(|| path.to_path_buf())
        } else {
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|dir| dir.join(path))
                .find(|candidate| candidate.is_file())
        }
    }?;
    std::path::absolute(path).ok()
}

fn check_project(
    scratch: &ScratchDir,
    checker: Checker,
    program: &OsStr,
    targets: &[String],
    timeout: Duration,
) -> Result<(ExitStatus, Vec<Finding>), String> {
    let program_name = Path::new(program).display();
    let run = || -> io::Result<_> {
        let io_dir = ScratchDir::new("sace-py-io")?;
        let mut stdout = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(io_dir.path().join("stdout"))?;
        let mut stderr = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(io_dir.path().join("stderr"))?;
        let workdir = plain_path(scratch.path());
        let mut command = sace_host::command(program);
        command
            .current_dir(&workdir)
            .args(checker.flags())
            .args(targets.iter().map(|path| workdir.join(path)))
            .env("TY_UV", "off")
            .env("PYTHONSAFEPATH", "1")
            .env_remove("PYTHONPATH")
            .env_remove("PYTHONHOME")
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?);
        let exit = spawn_bounded(&mut command, timeout)?;
        if exit.timed_out {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "checker timed out"));
        }
        Ok((
            exit.status,
            read_output(&mut stdout)?,
            read_output(&mut stderr)?,
        ))
    };
    let (status, stdout, stderr) =
        run().map_err(|error| format!("Python checker {program_name}: {error}"))?;
    let findings = checker.parse(&stdout).map_err(|error| {
        format!(
            "Python checker {program_name} output: {error}; {}",
            stderr.lines().next().unwrap_or_default()
        )
    })?;
    if !status.success() && findings.is_empty() && !stderr.trim().is_empty() {
        return Err(format!(
            "Python checker {program_name} exited with {status}: {}",
            stderr.lines().next().unwrap_or_default()
        ));
    }
    Ok((status, findings))
}

fn read_output(file: &mut File) -> io::Result<String> {
    if file.metadata()?.len() > MAX_OUTPUT_BYTES {
        return Err(io::Error::other("checker output exceeds the size limit"));
    }
    file.rewind()?;
    let mut output = String::new();
    file.take(MAX_OUTPUT_BYTES).read_to_string(&mut output)?;
    Ok(output)
}

fn parse_ty(text: &str) -> Vec<Finding> {
    text.lines()
        .filter_map(|line| {
            let (location, details) = line.split_once(": error")?;
            let (path_line, column) = location.rsplit_once(':')?;
            let (path, line) = path_line.rsplit_once(':')?;
            Some(Finding {
                path: path.into(),
                line: line.parse().ok()?,
                column: column.parse::<usize>().ok()?.saturating_sub(1),
                utf16: false,
                message: format!("error{details}"),
            })
        })
        .collect()
}

fn parse_pyrefly(text: &str) -> Result<Vec<Finding>, String> {
    let root: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let errors = root
        .get("errors")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing Pyrefly errors array".to_owned())?;
    errors
        .iter()
        .filter(|item| {
            item.get("severity")
                .and_then(Value::as_str)
                .is_none_or(|value| value.eq_ignore_ascii_case("error"))
        })
        .map(|item| finding(item, "path", "description", 1))
        .collect()
}

fn parse_pyright(text: &str) -> Result<Vec<Finding>, String> {
    let root: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let errors = root
        .get("generalDiagnostics")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing Pyright generalDiagnostics array".to_owned())?;
    errors
        .iter()
        .filter(|item| item["severity"] == "error")
        .map(|item| {
            let path = json_string(item, "file")?;
            let message = json_string(item, "message")?;
            let start = &item["range"]["start"];
            let line = json_line(start)?.saturating_add(1);
            let column = json_column(start, "character");
            Ok(Finding {
                path,
                line,
                column,
                utf16: true,
                message,
            })
        })
        .collect()
}

fn parse_mypy(text: &str) -> Result<Vec<Finding>, String> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).map_err(|error| error.to_string()))
        .filter(|item| {
            item.as_ref()
                .map_or_else(|_| true, |item| item["severity"] == "error")
        })
        .map(|item| finding(&item?, "file", "message", 0))
        .collect()
}

fn finding(
    item: &Value,
    path: &str,
    message: &str,
    first_column: usize,
) -> Result<Finding, String> {
    Ok(Finding {
        path: json_string(item, path)?,
        line: json_line(item)?,
        column: json_column(item, "column").saturating_sub(first_column),
        utf16: false,
        message: json_string(item, message)?,
    })
}

fn json_string(item: &Value, key: &str) -> Result<String, String> {
    item[key]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("missing diagnostic {key}"))
}

fn json_line(item: &Value) -> Result<u32, String> {
    item["line"]
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| "missing or invalid diagnostic line".into())
}

fn json_column(item: &Value, key: &str) -> usize {
    item[key]
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or_default()
}

fn check_config_safety(checker: Checker, configs: &BTreeMap<String, String>) -> Result<(), String> {
    for (path, contents) in configs {
        let name = Path::new(path).file_name().and_then(OsStr::to_str);
        let has_execution_options = match (checker, name) {
            (Checker::Mypy, Some("mypy.ini" | "setup.cfg")) => contents.lines().any(|line| {
                line.trim_start()
                    .split([':', '='])
                    .next()
                    .is_some_and(|key| {
                        let key = key.trim().replace('-', "_");
                        key.eq_ignore_ascii_case("plugins")
                            || key.eq_ignore_ascii_case("python_executable")
                    })
            }),
            (Checker::Mypy | Checker::Pyrefly, Some("pyproject.toml")) => {
                let project = parse_table(contents)
                    .map_err(|error| format!("invalid Python checker config {path:?}: {error}"))?;
                let tool = if checker == Checker::Mypy {
                    "mypy"
                } else {
                    "pyrefly"
                };
                let options = project
                    .get("tool")
                    .and_then(|tools| tools.get(tool))
                    .and_then(TomlValue::as_table);
                options.is_some_and(|options| match checker {
                    Checker::Mypy => ["plugins", "python_executable"]
                        .iter()
                        .any(|key| options.contains_key(*key)),
                    Checker::Pyrefly => ["script-command", "build-system", "extends"]
                        .iter()
                        .any(|key| options.contains_key(*key)),
                    Checker::Ty | Checker::Pyright => false,
                })
            }
            _ => false,
        };
        if has_execution_options {
            return Err(format!(
                "{path:?} requests executable Python checker configuration"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod snapshot_boundary_tests;
