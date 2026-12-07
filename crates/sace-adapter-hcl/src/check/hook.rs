use std::fs;
use std::io;
use std::path::Path;
use std::process::ExitStatus;
use std::time::Duration;

use sace_host::spawn_bounded;
use sace_model::{Diagnostic, SymbolId};

use super::validate::{ModuleFiles, diag, module_name};
use super::{DEFAULT_VALIDATE_TIMEOUT_MS, VALIDATE_ENV, VALIDATE_TIMEOUT_ENV, file_name};

/// Configuration of the opt-in external validator (see [`VALIDATE_ENV`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidateHook {
    /// Candidate binaries, tried in order; empty disables the hook.
    pub binaries: Vec<String>,
    /// Timeout of each command in milliseconds.
    pub timeout_ms: u64,
    /// Fail the commit when no candidate can run (or `init` / the output fails).
    pub required: bool,
}

impl Default for ValidateHook {
    fn default() -> Self {
        Self::disabled()
    }
}

impl ValidateHook {
    /// The hook switched off (the default).
    pub fn disabled() -> Self {
        Self {
            binaries: Vec::new(),
            timeout_ms: DEFAULT_VALIDATE_TIMEOUT_MS,
            required: false,
        }
    }

    /// Configuration from [`VALIDATE_ENV`] / [`VALIDATE_TIMEOUT_ENV`].
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Configuration from an environment lookup function.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let raw = get(VALIDATE_ENV).unwrap_or_default();
        let value = raw.trim();
        let auto = || vec!["tofu".to_string(), "terraform".to_string()];
        let (binaries, required) = match value.to_ascii_lowercase().as_str() {
            "" | "0" | "off" | "false" | "no" => (Vec::new(), false),
            "1" | "on" | "true" | "yes" | "auto" => (auto(), false),
            "require" | "required" | "strict" => (auto(), true),
            _ => match value.strip_prefix("require:") {
                Some(bin) if !bin.trim().is_empty() => (vec![bin.trim().to_string()], true),
                _ => (vec![value.to_string()], false),
            },
        };
        let timeout_ms = get(VALIDATE_TIMEOUT_ENV)
            .and_then(|t| t.trim().parse::<u64>().ok())
            .filter(|t| *t > 0)
            .unwrap_or(DEFAULT_VALIDATE_TIMEOUT_MS);
        Self {
            binaries,
            timeout_ms,
            required,
        }
    }

    /// Whether the hook runs at all.
    pub fn is_enabled(&self) -> bool {
        !self.binaries.is_empty()
    }
}

/// One projected module file and the 1-based line span `[start, end)` of each member.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HookFile {
    name: String,
    text: String,
    spans: Vec<(SymbolId, u32, u32)>,
}

fn project(files: &ModuleFiles<'_>) -> Vec<HookFile> {
    files
        .iter()
        .map(|(path, mems)| {
            let mut text = String::new();
            let mut spans = Vec::new();
            let mut line = 1u32;
            for sv in mems {
                let start = line;
                text.push_str(&sv.body);
                let mut nl = u32::try_from(sv.body.matches('\n').count()).unwrap_or(u32::MAX);
                if !sv.body.is_empty() && !sv.body.ends_with('\n') {
                    text.push('\n');
                    nl = nl.saturating_add(1);
                }
                line = line.saturating_add(nl);
                spans.push((sv.symbol_id.clone(), start, line.max(start + 1)));
            }
            HookFile {
                name: file_name(path).to_string(),
                text,
                spans,
            }
        })
        .collect()
}

/// One error diagnostic of `validate -json`: `(summary, detail, file name, start line)`.
type ToolDiag = (String, String, Option<String>, Option<u32>);

/// Error diagnostics of `validate -json` output (`None` when it is not a JSON verdict).
pub(super) fn parse_validate_json(out: &str) -> Option<Vec<ToolDiag>> {
    let v: serde_json::Value = serde_json::from_str(out.trim()).ok()?;
    let diags = v.get("diagnostics")?.as_array()?;
    Some(
        diags
            .iter()
            .filter(|d| d.get("severity").and_then(serde_json::Value::as_str) == Some("error"))
            .map(|d| {
                let s = |k: &str| {
                    d.get(k)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                };
                let range = d.get("range");
                let file = range
                    .and_then(|r| r.get("filename"))
                    .and_then(serde_json::Value::as_str)
                    .map(|f| file_name(f).to_string());
                let line = range
                    .and_then(|r| r.get("start"))
                    .and_then(|r| r.get("line"))
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|l| u32::try_from(l).ok());
                (s("summary"), s("detail"), file, line)
            })
            .collect(),
    )
}

pub(super) fn scratch_dir() -> io::Result<sace_host::ScratchDir> {
    let dir = sace_host::ScratchDir::new("sace-hcl-validate")?;
    fs::create_dir_all(dir.path().join("module"))?;
    Ok(dir)
}

/// Run `bin args` in `cwd` with output captured to files in `scratch` (no pipe deadlocks) and a
/// timeout that kills the child process tree, including provider plugins.
pub(super) fn run_cmd(
    bin: &str,
    args: &[&str],
    cwd: &Path,
    scratch: &Path,
    timeout_ms: u64,
) -> io::Result<(ExitStatus, String, String)> {
    let out_p = scratch.join("stdout.txt");
    let err_p = scratch.join("stderr.txt");
    let mut command = sace_host::command(bin);
    command
        .args(args)
        .current_dir(cwd)
        .env("TF_IN_AUTOMATION", "1")
        .env("TF_INPUT", "0")
        .stdout(fs::File::create(&out_p)?)
        .stderr(fs::File::create(&err_p)?);
    let exit = spawn_bounded(&mut command, Duration::from_millis(timeout_ms))?;
    if exit.timed_out {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("timed out after {timeout_ms} ms"),
        ));
    }
    Ok((
        exit.status,
        fs::read_to_string(&out_p).unwrap_or_default(),
        fs::read_to_string(&err_p).unwrap_or_default(),
    ))
}

fn tail(s: &str) -> String {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(3)..].join(" | ")
}

/// Outcome of one hook run.
enum HookOutcome {
    /// The validator ran; its error diagnostics.
    Ran(Vec<Diagnostic>),
    /// The validator could not produce a verdict (not installed, `init` failed, ...).
    Unavailable(String),
}

pub(super) fn run_hook(
    hook: &ValidateHook,
    files: &ModuleFiles<'_>,
    fallback: &SymbolId,
    dir: &str,
) -> Vec<Diagnostic> {
    let projected = project(files);
    let outcome = match scratch_dir() {
        Ok(scratch) => run_hook_in(hook, &projected, scratch.path(), fallback),
        Err(e) => HookOutcome::Unavailable(format!("could not create a scratch directory: {e}")),
    };
    match outcome {
        // `validate` stops at the first configuration it cannot load, so any error may hide
        // others.
        HookOutcome::Ran(diags) => diags.into_iter().map(Diagnostic::incomplete).collect(),
        HookOutcome::Unavailable(why) if hook.required => vec![Diagnostic::not_run(
            fallback.clone(),
            1,
            format!(
                "external validation of module `{}` is required ({VALIDATE_ENV}) but could not run: {why}",
                module_name(dir)
            ),
            Some(
                "install `tofu` / `terraform` (or fix `init`), or relax the hook to SACE_HCL_VALIDATE=auto",
            ),
        )],
        HookOutcome::Unavailable(_) => Vec::new(),
    }
}

fn run_hook_in(
    hook: &ValidateHook,
    projected: &[HookFile],
    scratch: &Path,
    fallback: &SymbolId,
) -> HookOutcome {
    let module = scratch.join("module");
    for f in projected {
        if let Err(e) = fs::write(module.join(&f.name), &f.text) {
            return HookOutcome::Unavailable(format!("could not write `{}`: {e}", f.name));
        }
    }
    let init = ["init", "-backend=false", "-input=false", "-no-color"];
    let validate = ["validate", "-json", "-no-color"];
    for bin in &hook.binaries {
        let tool = Path::new(bin)
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or(bin);
        match run_cmd(bin, &init, &module, scratch, hook.timeout_ms) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return HookOutcome::Unavailable(format!("`{bin} init` could not run: {e}")),
            Ok((st, _, err)) if !st.success() => {
                return HookOutcome::Unavailable(format!(
                    "`{bin} init -backend=false` failed: {}",
                    tail(&err)
                ));
            }
            Ok(_) => {}
        }
        let (stdout, stderr) = match run_cmd(bin, &validate, &module, scratch, hook.timeout_ms) {
            Ok((_, out, err)) => (out, err),
            Err(e) => {
                return HookOutcome::Unavailable(format!("`{bin} validate` could not run: {e}"));
            }
        };
        let Some(found) = parse_validate_json(&stdout) else {
            return HookOutcome::Unavailable(format!(
                "`{bin} validate -json` printed no JSON verdict: {}",
                tail(&stderr)
            ));
        };
        return HookOutcome::Ran(
            found
                .into_iter()
                .map(|(summary, detail, file, line)| {
                    let at = file
                        .as_deref()
                        .and_then(|f| projected.iter().find(|p| p.name == f))
                        .zip(line)
                        .and_then(|(p, l)| {
                            p.spans
                                .iter()
                                .find(|(_, s, e)| *s <= l && l < *e)
                                .map(|(sid, s, _)| (sid.clone(), l - s + 1))
                        });
                    let (sid, rel) = at.unwrap_or_else(|| (fallback.clone(), 1));
                    let detail = detail.trim();
                    let message = if detail.is_empty() {
                        format!("{tool} validate: {summary}")
                    } else {
                        format!("{tool} validate: {summary}: {detail}")
                    };
                    diag(
                        &sid,
                        rel,
                        message,
                        "fix the configuration so `validate` passes (the hook is opt-in via SACE_HCL_VALIDATE)",
                    )
                })
                .collect(),
        );
    }
    HookOutcome::Unavailable(format!(
        "none of {} is installed",
        hook.binaries
            .iter()
            .map(|b| format!("`{b}`"))
            .collect::<Vec<_>>()
            .join(" / ")
    ))
}
