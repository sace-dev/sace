use super::{
    CheckContext, ValidationSource, compiler_byte, diagnostic, map_compiler_diagnostic,
    map_diagnostic,
};
use crate::Checker;
use crate::lsp::LspPool;
use sace_model::{Diagnostic, SymbolId};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::ExitStatus;
use std::time::Duration;

/// File name of the synthetic validation config, written beside the project's config.
pub(super) const WRAPPER_CONFIG: &str = ".sace-validate.tsconfig.json";

/// A source added to every checked project with one deliberate type error. `tsc` skips type
/// checking altogether after a configuration, global or syntax error (a missing `types`
/// package is TS2688), so only a run that reports the probe's TS2322 checked the code.
pub(super) const PROBE_SOURCE: &str = ".sace-validate.probe.ts";

pub(super) const PROBE_TEXT: &str = "export const __saceSemanticProbe__: number = \"\";\n";
const PROBE_CODE: &str = "2322";

/// Where the probe sits: beside `path`, one of the checked sources, so it is inside the
/// project's `rootDir` whenever they are.
pub(super) fn probe_path(path: &str) -> String {
    path.rsplit_once('/').map_or_else(
        || PROBE_SOURCE.to_owned(),
        |(directory, _)| format!("{directory}/{PROBE_SOURCE}"),
    )
}

/// The validation config for `paths` and its repository-relative location: in the
/// directory of `project` (the scratch root without one), extending it by file name, so
/// the checker resolves `compilerOptions.types`, automatic `@types` roots and relative
/// paths from the project's directory exactly as `tsc -p <project>` does (#247).
pub(super) fn compiler_config(project: Option<&str>, paths: &[&str]) -> (String, Value) {
    let (directory, name) = match project {
        Some(project) => project
            .rsplit_once('/')
            .map_or(("", Some(project)), |(directory, name)| {
                (directory, Some(name))
            }),
        None => ("", None),
    };
    let mut options = json!({
        "allowJs": true,
        "noCheck": false,
        "skipLibCheck": true,
        "emitDeclarationOnly": false,
        "tsBuildInfoFile": "./.sace-validate.tsbuildinfo",
        "incremental": true,
    });
    if project.is_none() {
        options["target"] = json!("ES2022");
        options["module"] = json!("ESNext");
        options["moduleResolution"] = json!("Bundler");
        options["jsx"] = json!("react-jsx");
        options["strict"] = json!(true);
        options["allowImportingTsExtensions"] = json!(true);
    }
    let files: Vec<_> = paths
        .iter()
        .map(|path| relative_to(directory, path))
        .collect();
    let mut config =
        json!({"compilerOptions": options, "files": files, "include": [], "exclude": []});
    if let Some(name) = name {
        config["extends"] = json!(format!("./{name}"));
    }
    let wrapper = if directory.is_empty() {
        WRAPPER_CONFIG.to_owned()
    } else {
        format!("{directory}/{WRAPPER_CONFIG}")
    };
    (wrapper, config)
}

/// Repository-relative `path` as seen from repository-relative `directory` (`/`-separated).
fn relative_to(directory: &str, path: &str) -> String {
    if directory.is_empty() {
        return format!("./{path}");
    }
    if let Some(rest) = path
        .strip_prefix(directory)
        .and_then(|rest| rest.strip_prefix('/'))
    {
        return format!("./{rest}");
    }
    format!("{}{path}", "../".repeat(directory.split('/').count()))
}

#[derive(Debug)]
pub(super) struct ToolOutput {
    pub(super) status: ExitStatus,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

pub(super) fn run_type_checker(
    checker: Checker,
    root: &Path,
    project_dir: &Path,
    scratch: &Path,
    config_path: &Path,
) -> Result<ToolOutput, String> {
    let args = [
        OsString::from("--noEmit"),
        OsString::from("--pretty"),
        OsString::from("false"),
        OsString::from("--project"),
        config_path.as_os_str().to_owned(),
    ];
    // Each compiler the checker allows, in preference order; for each, the project's own
    // (pinned in its `node_modules`) wins over a global one, so a project on TypeScript
    // 5.4 that selects `tsc` is checked by 5.4.
    let bins = sace_host::ProjectBins {
        start: project_dir,
        root,
    };
    select_checker(checker.tools(), |tool| {
        let executable = if tool == "tsgo" {
            project_tool(tool, bins)
                .or_else(|| project_package_bin(bins, "node_modules/tsc-native/bin/tsc"))
                .or_else(|| sace_host::resolve_program(tool, None))
        } else {
            project_tool(tool, bins).or_else(|| sace_host::resolve_program(tool, None))
        }
        .ok_or(io::ErrorKind::NotFound)?;
        run_tool(tool, Some(executable), &args, root, scratch)
    })
}

/// `program` in the project's own `node_modules/.bin` (from `bins.start` up to the
/// scratch root), through `PATHEXT` on Windows where npm tools are `.cmd` shims.
pub(super) fn project_tool(program: &str, bins: sace_host::ProjectBins<'_>) -> Option<PathBuf> {
    sace_host::find_program(
        program,
        Some(bins),
        None,
        std::env::var("PATHEXT").ok().as_deref(),
        cfg!(windows),
        Path::is_file,
    )
    .map(|path| sace_host::plain_path(&path))
}

/// Run the first of `tools` that is installed: only a missing tool (`NotFound`) falls
/// through to the next; any other failure of an installed one is the answer.
pub(super) fn select_checker(
    tools: &[&str],
    mut run: impl FnMut(&str) -> io::Result<ToolOutput>,
) -> Result<ToolOutput, String> {
    for tool in tools {
        match run(tool) {
            Ok(output) => return Ok(output),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("could not run {tool}: {error}")),
        }
    }
    Err(format!(
        "could not run TypeScript checker: none of {} is installed (project \
         `node_modules/.bin` or PATH)",
        tools.join(", ")
    ))
}

pub(super) fn run_oxlint(
    root: &Path,
    scratch: &Path,
    targets: &[&str],
) -> Result<ToolOutput, String> {
    let mut args = vec![OsString::from("--format=json"), OsString::from("--")];
    args.extend(
        targets
            .iter()
            .map(|path| OsString::from(format!("./{path}"))),
    );
    let executable = sace_host::resolve_program("oxlint", Some(sace_host::ProjectBins::only(root)));
    run_tool("oxlint", executable, &args, root, scratch)
        .map_err(|error| format!("could not run enabled TypeScript linter oxlint: {error}"))
}

/// Default deadline of one external TypeScript tool run; `SACE_TS_EXTERNAL_TIMEOUT_MS`
/// overrides it (a cold `tsc` on a large monorepo can need longer).
const TOOL_TIMEOUT: Duration = Duration::from_mins(1);

/// Run `program` from `executable` (resolved through `PATHEXT` by the caller) in the
/// plain scratch `root`. A tool found nowhere (`None`) is `NotFound`, so
/// [`select_checker`] still falls back from `tsgo` to `tsc`. Past its deadline the tool's
/// whole process tree is killed (an npm shim starts the compiler as a separate process).
fn run_tool(
    program: &str,
    executable: Option<PathBuf>,
    args: &[OsString],
    root: &Path,
    scratch: &Path,
) -> io::Result<ToolOutput> {
    let Some(executable) = executable else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{program} is not in node_modules/.bin or PATH"),
        ));
    };
    let out = scratch.join("tool.stdout");
    let err = scratch.join("tool.stderr");
    let mut command = sace_host::command(executable);
    command
        .args(args)
        .current_dir(sace_host::plain_path(root))
        .env_clear()
        .stdout(File::create(&out)?)
        .stderr(File::create(&err)?);
    for key in [
        "PATH",
        "HOME",
        "USERPROFILE",
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "TEMP",
        "TMP",
        "TMPDIR",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    let timeout = sace_host::timeout_from_env("SACE_TS_EXTERNAL_TIMEOUT_MS", TOOL_TIMEOUT);
    let mut child = sace_host::spawn_in_group(&mut command)?;
    let exit = sace_host::wait_bounded(&mut child, timeout)?;
    if exit.timed_out {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "{program} exceeded its {} ms timeout (SACE_TS_EXTERNAL_TIMEOUT_MS)",
                timeout.as_millis()
            ),
        ));
    }
    Ok(ToolOutput {
        status: exit.status,
        stdout: read_tool_output(&out).map_err(io::Error::other)?,
        stderr: read_tool_output(&err).map_err(io::Error::other)?,
    })
}

fn read_tool_output(path: &Path) -> io::Result<String> {
    const OUTPUT_LIMIT: u64 = 1_048_576;
    let mut text = String::new();
    File::open(path)?
        .take(OUTPUT_LIMIT + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > OUTPUT_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "TypeScript tool output exceeded 1 MiB",
        ));
    }
    Ok(text)
}

#[derive(Debug)]
pub(super) struct CompilerDiagnostic<'a> {
    pub(super) location: Option<(&'a str, usize, usize)>,
    pub(super) code: &'a str,
    message: String,
}

pub(super) fn parse_compiler_diagnostic(line: &str) -> Option<CompilerDiagnostic<'_>> {
    let (location, detail) = if let Some(detail) = line.strip_prefix("error TS") {
        (None, detail)
    } else {
        let (head, detail) = line.split_once("): error TS")?;
        let (path, coordinates) = head.rsplit_once('(')?;
        let (source_line, column) = coordinates.split_once(',')?;
        (
            Some((path, source_line.parse().ok()?, column.parse().ok()?)),
            detail,
        )
    };
    let (code, message) = detail.split_once(": ")?;
    if code.is_empty() || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(CompilerDiagnostic {
        location,
        code,
        message: message.to_owned(),
    })
}

fn diagnostic_path(raw: &str, root: &Path) -> Option<String> {
    let normalized = raw.replace('\\', "/");
    let path = Path::new(normalized.strip_prefix("//?/").unwrap_or(&normalized));
    if path.is_absolute() {
        let root = root.to_string_lossy().replace('\\', "/");
        let root = root.strip_prefix("//?/").unwrap_or(&root);
        return path
            .strip_prefix(root)
            .ok()
            .map(|relative| relative.to_string_lossy().replace('\\', "/"));
    }
    if path.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    Some(normalized.trim_start_matches("./").to_owned())
}

/// Map the checker's output onto symbols. Unless it reports the error planted in `probe`, its
/// semantic pass did not run and every finding is marked as unchecked.
pub(super) fn collect_compiler_diagnostics(
    output: &ToolOutput,
    root: &Path,
    context: &CheckContext<'_>,
    probe: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), String> {
    if !matches!(output.status.code(), Some(0..=2)) {
        return Err(tool_failure("TypeScript checker", output));
    }
    let mut records: Vec<CompilerDiagnostic<'_>> = Vec::new();
    for line in output
        .stdout
        .lines()
        .chain(output.stderr.lines())
        .filter(|line| !line.trim().is_empty())
    {
        if let Some(record) = parse_compiler_diagnostic(line) {
            records.push(record);
        } else if line.starts_with(char::is_whitespace)
            && let Some(previous) = records.last_mut()
        {
            previous.message.push('\n');
            previous.message.push_str(line);
        } else {
            return Err(tool_failure("TypeScript checker", output));
        }
    }
    if records.is_empty() && !output.status.success() {
        return Err(tool_failure("TypeScript checker", output));
    }
    let CheckContext {
        overlay, fallback, ..
    } = *context;
    let (first, mut type_checked) = (diagnostics.len(), false);
    for record in records {
        let message = format!("TS{}: {}", record.code, record.message);
        let Some((path, line, column)) = record.location else {
            diagnostics.push(diagnostic(fallback, 1, message));
            continue;
        };
        let relative = diagnostic_path(path, root);
        if relative.as_deref() == Some(probe) {
            type_checked |= record.code == PROBE_CODE;
        } else if let Some((source_path, file)) = relative
            .as_ref()
            .and_then(|path| overlay.sources.get_key_value(path))
        {
            if !context.check_all
                && file.checked.is_none()
                && overlay.ambient_only.contains(source_path)
            {
                continue;
            }
            let byte = compiler_byte(&file.text, line, column).ok_or_else(|| {
                format!("invalid TypeScript checker location {path}({line},{column})")
            })?;
            diagnostics.extend(map_compiler_diagnostic(file, byte, message, context));
        } else if relative.as_ref().is_some_and(|path| {
            overlay.configs.contains_key(path) || path.rsplit('/').next() == Some(WRAPPER_CONFIG)
        }) {
            diagnostics.push(diagnostic(fallback, 1, message));
        } else {
            return Err(format!(
                "TypeScript checker reported an unprojected file {path:?}: {message}"
            ));
        }
    }
    if !type_checked {
        mark_unchecked(diagnostics, first, fallback);
    }
    Ok(())
}

/// The run that produced `diagnostics[first..]` never type-checked: none of it may be excused
/// as inherited, and it fails even when no finding maps onto a checked symbol.
fn mark_unchecked(diagnostics: &mut Vec<Diagnostic>, first: usize, fallback: &SymbolId) {
    for found in diagnostics.iter_mut().skip(first) {
        *found = found.clone().incomplete();
    }
    diagnostics.push(Diagnostic::not_run(
        fallback.clone(),
        1,
        "TypeScript checker skipped type checking: a configuration, global or syntax error \
         stopped it first"
            .into(),
        Some("fix that error, e.g. install the missing `types` package"),
    ));
}

pub(super) fn collect_lint_diagnostics(
    output: &ToolOutput,
    root: &Path,
    sources: &BTreeMap<String, ValidationSource>,
    to_check: &BTreeSet<SymbolId>,
    fallback: &SymbolId,
    check_all: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), String> {
    if !matches!(output.status.code(), Some(0 | 1)) || !output.stderr.trim().is_empty() {
        return Err(tool_failure("oxlint", output));
    }
    let parsed: Value =
        serde_json::from_str(&output.stdout).map_err(|_| tool_failure("oxlint", output))?;
    let records = parsed["diagnostics"]
        .as_array()
        .ok_or_else(|| tool_failure("oxlint", output))?;
    if records.is_empty() && !output.status.success() {
        return Err(tool_failure("oxlint", output));
    }
    for record in records {
        let message = record["message"]
            .as_str()
            .ok_or_else(|| tool_failure("oxlint", output))?;
        let path = record["filename"]
            .as_str()
            .and_then(|path| diagnostic_path(path, root))
            .ok_or_else(|| tool_failure("oxlint", output))?;
        let file = sources
            .get(&path)
            .ok_or_else(|| format!("oxlint reported an unprojected file {path:?}"))?;
        let byte = record["labels"][0]["span"]["offset"]
            .as_u64()
            .and_then(|offset| usize::try_from(offset).ok())
            .filter(|offset| *offset <= file.text.len())
            .ok_or_else(|| tool_failure("oxlint", output))?;
        let description = record["code"].as_str().unwrap_or("diagnostic");
        if let Some(diagnostic) = map_diagnostic(
            file,
            byte,
            format!("oxlint {description}: {message}"),
            to_check,
            fallback,
            check_all,
        ) {
            diagnostics.push(diagnostic);
        }
    }
    Ok(())
}

fn tool_failure(program: &str, output: &ToolOutput) -> String {
    let detail: String = output
        .stderr
        .trim()
        .chars()
        .chain(output.stdout.trim().chars())
        .take(400)
        .collect();
    format!("{program} failed ({}): {detail}", output.status)
}

/// Locate a workspace package binary at `rel` (e.g. `node_modules/tsc-native/bin/tsc`),
/// walking upward from `bins.start` to `bins.root`.
fn project_package_bin(bins: sace_host::ProjectBins<'_>, rel: &str) -> Option<PathBuf> {
    project_package_bin_for_platform(bins, rel, cfg!(windows))
}

fn is_ts7_version_output(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.contains("tsgo") || trimmed.contains("tsc-native") {
        return true;
    }
    trimmed.split_whitespace().any(|word| {
        let candidate = word.strip_prefix('v').unwrap_or(word);
        let Some((major, rest)) = candidate.split_once('.') else {
            return false;
        };
        rest.chars().next().is_some_and(|ch| ch.is_ascii_digit())
            && major.parse::<u32>().is_ok_and(|num| num >= 7)
    })
}

/// Probe whether `executable` speaks TypeScript 7 (which supports `--lsp --stdio`).
pub(crate) fn probe_ts7_lsp_capability(executable: &Path) -> bool {
    let Ok(scratch) = sace_host::ScratchDir::new("sace-ts-probe") else {
        return false;
    };
    let root = sace_host::plain_path(scratch.path());
    let args = [OsString::from("--version")];
    let Ok(output) = run_tool("tsc", Some(executable.to_path_buf()), &args, &root, &root) else {
        return false;
    };
    output.status.success() && is_ts7_version_output(&output.stdout)
}

/// Discover a TS 7 `--lsp` capable binary in preference order:
/// 1. `node_modules/.bin/tsgo`
/// 2. `node_modules/tsc-native/bin/tsc`
/// 3. `tsgo` on `PATH`
/// 4. `node_modules/.bin/tsc` (when `--version` probe confirms TS 7, cached per `(path, mtime)`)
pub(crate) fn discover_ts7_lsp(bins: sace_host::ProjectBins<'_>, lsp: &LspPool) -> Option<PathBuf> {
    // @sace-calls cached_capability
    if let Some(tsgo) = project_tool("tsgo", bins) {
        return Some(tsgo);
    }
    if let Some(tsc_native) = project_package_bin(bins, "node_modules/tsc-native/bin/tsc") {
        return Some(tsc_native);
    }
    if let Some(tsgo) = sace_host::resolve_program("tsgo", None) {
        return Some(tsgo);
    }
    if let Some(tsc) = project_tool("tsc", bins)
        && lsp.cached_capability(&tsc, probe_ts7_lsp_capability)
    {
        return Some(tsc);
    }
    None
}

/// Locate a workspace package binary at `rel`, checking Windows extensions before bare shims
/// and refusing to walk outside `bins.root`.
pub(crate) fn project_package_bin_for_platform(
    bins: sace_host::ProjectBins<'_>,
    rel: &str,
    windows: bool,
) -> Option<PathBuf> {
    let mut dir = Some(bins.start);
    while let Some(current) = dir {
        if !current.starts_with(bins.root) {
            break;
        }
        let candidate = current.join(rel);
        if windows {
            for ext in ["cmd", "exe", "bat"] {
                let with_ext = candidate.with_extension(ext);
                if with_ext.is_file() {
                    return Some(sace_host::plain_path(&with_ext));
                }
            }
        }
        if candidate.is_file() {
            return Some(sace_host::plain_path(&candidate));
        }
        if current == bins.root {
            break;
        }
        dir = current.parent();
    }
    None
}
