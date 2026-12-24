//! Single-entry invariant and validation for SAL file layout directives in `external_imports`.
//!
//! `sal-sace` stores non-default file layout metadata as one `# sal-layout <json>` header line.
//! Two such lines break projection (`FileLayout::of` refuses the file), so concurrent merges,
//! rebases, container writes, and commit validation treat `# sal-layout ` as a singleton slot
//! and reject duplicate or unreadable entries.

use sace_model::Diagnostic;
use serde::Deserialize;
use std::collections::BTreeMap;

/// Exact prefix used by `sal-sace` to record file layout metadata in `external_imports`.
pub(crate) const SAL_LAYOUT_PREFIX: &str = "# sal-layout ";

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SalLayoutSpot {
    above: Option<String>,
    shares: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SalLayoutRecord {
    as_written: bool,
    gap: Option<String>,
    end: Option<String>,
    symbols: BTreeMap<String, SalLayoutSpot>,
}

/// Whether `line` is a recorded SAL file layout directive (`# sal-layout ...`).
pub(crate) fn is_sal_layout_line(line: &str) -> bool {
    line.starts_with(SAL_LAYOUT_PREFIX)
}

/// Extract the unique `# sal-layout ` line in `imports`, or `Err(())` if more than one exists.
pub(crate) fn single_sal_layout(imports: &[String]) -> Result<Option<&String>, ()> {
    let mut iter = imports.iter().filter(|line| is_sal_layout_line(line));
    let first = iter.next();
    if iter.next().is_some() {
        return Err(());
    }
    Ok(first)
}

/// Validate that `imports` contains at most one `# sal-layout ` directive and that its JSON
/// payload is readable by `sal-sace`.
pub(crate) fn validate_sal_layout_imports(
    container_id: &str,
    path: &str,
    imports: &[String],
) -> Result<(), Diagnostic> {
    let Ok(line) = single_sal_layout(imports) else {
        return Err(Diagnostic {
            symbol_id: container_id.to_owned(),
            line: 1,
            message: format!("`{path}` has more than one `# sal-layout` line"),
            suggestion: Some(
                "keep at most one `# sal-layout` line, or write the whole file again".into(),
            ),
        });
    };
    let Some(line) = line else {
        return Ok(());
    };
    let payload = line.strip_prefix(SAL_LAYOUT_PREFIX).unwrap_or_default();
    if let Err(err) = serde_json::from_str::<SalLayoutRecord>(payload) {
        return Err(Diagnostic {
            symbol_id: container_id.to_owned(),
            line: 1,
            message: format!("the recorded layout of `{path}` is not readable: {err}"),
            suggestion: Some(
                "fix or remove the `# sal-layout` line, or write the whole file again".into(),
            ),
        });
    }
    Ok(())
}
