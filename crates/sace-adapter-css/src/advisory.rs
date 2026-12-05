//! Spec advisories for stylesheet symbols. The grammar checker owns hard errors.

use crate::check::{self, colon, valid_property};
use crate::mdn_data::{
    DEPRECATED_PROPERTIES, DESCRIPTORS, PREPROCESSOR_AND_TAILWIND_AT_RULES, STANDARD_AT_RULES,
    STANDARD_PROPERTIES,
};
use crate::model::{at_name, is_less_var};
use crate::scan::{Dialect, Node, line_of, split};
use sace_model::{AdapterAdvisory, SymbolVersion};

fn vendor_prefixed(name: &str) -> bool {
    ["-webkit-", "-moz-", "-ms-", "-o-"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn known_descriptor(rule: &str, name: &str) -> bool {
    // Font feature blocks define author-named aliases, not CSS properties.
    matches!(
        rule,
        "annotation" | "character-variant" | "ornaments" | "styleset" | "stylistic" | "swash"
    ) || DESCRIPTORS.binary_search(&(rule, name)).is_ok()
}

fn property_advisory(prelude: &str, enclosing_rule: &str) -> Option<(&'static str, String)> {
    let name = prelude.get(..colon(prelude)?)?.trim();
    if !valid_property(name) || name.starts_with("--") || name.contains(['{', '\\']) {
        return None;
    }
    let name = name.to_ascii_lowercase();
    if name == "composes" || vendor_prefixed(&name) || known_descriptor(enclosing_rule, &name) {
        return None;
    }
    if DEPRECATED_PROPERTIES.binary_search(&name.as_str()).is_ok() {
        return Some(("css/deprecated-property", name));
    }
    if STANDARD_PROPERTIES.binary_search(&name.as_str()).is_err() {
        return Some(("css/unknown-property", name));
    }
    None
}

pub(crate) fn collect(
    symbol: &SymbolVersion,
    path: &str,
    dialect: Dialect,
) -> Vec<AdapterAdvisory> {
    let parsed = split(&symbol.body, dialect);
    let [item] = parsed.items.as_slice() else {
        return Vec::new();
    };
    if !parsed.errors.is_empty() || !check::check(&item.nodes, dialect).is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut pending: Vec<(&Node, String)> = item
        .nodes
        .iter()
        .rev()
        .map(|node| (node, String::new()))
        .collect();
    while let Some((node, enclosing_rule)) = pending.pop() {
        let prelude = &node.prelude;
        let at_rule = prelude.strip_prefix('@').is_some_and(|head| {
            let interpolated = head.starts_with("#{") || head.starts_with('{');
            let less_variable = dialect == Dialect::Less && is_less_var(prelude);
            !(interpolated || less_variable)
        });
        let name = if at_rule {
            at_name(prelude)
        } else {
            String::new()
        };
        let finding = if at_rule {
            (!name.is_empty()
                && !vendor_prefixed(&name)
                && STANDARD_AT_RULES.binary_search(&name.as_str()).is_err()
                && PREPROCESSOR_AND_TAILWIND_AT_RULES
                    .binary_search(&name.as_str())
                    .is_err())
            .then(|| ("css/unknown-at-rule", name.clone()))
        } else if node.children.is_none() {
            property_advisory(prelude, &enclosing_rule)
        } else {
            None
        };
        if let Some((code, name)) = finding {
            let (message, suggestion) = match code {
                "css/unknown-at-rule" => (format!("Unknown CSS at-rule `@{name}`"), None),
                "css/deprecated-property" => (format!("Deprecated CSS property `{name}`"), None),
                _ => (
                    format!("Unknown CSS property `{name}`"),
                    closest_property(&name).map(str::to_string),
                ),
            };
            out.push(AdapterAdvisory {
                code: code.into(),
                symbol_id: symbol.symbol_id.clone(),
                container_path: path.into(),
                line: line_of(&symbol.body, node.start),
                message,
                suggestion,
            });
        }
        if let Some(children) = &node.children {
            // Sass nested property groups use suffixes such as `size` inside `font:`.
            // A suffix alone is insufficient for a property advisory.
            if dialect.is_sassy() && prelude.ends_with(':') {
                continue;
            }
            pending.extend(children.iter().rev().map(|child| (child, name.clone())));
        }
    }
    out
}

pub(crate) fn closest_property(name: &str) -> Option<&'static str> {
    const MAX_DISTANCE: usize = 2;
    if !name.is_ascii() {
        return None;
    }
    STANDARD_PROPERTIES
        .iter()
        .copied()
        .filter(|candidate| name.len().abs_diff(candidate.len()) <= MAX_DISTANCE)
        .map(|candidate| (edit_distance(name, candidate), candidate))
        .filter(|(distance, _)| *distance <= MAX_DISTANCE)
        .min()
        .map(|(_, candidate)| candidate)
}

fn edit_distance(name: &str, candidate: &str) -> usize {
    let mut row: Vec<usize> = (0..=candidate.len()).collect();
    for (index, input) in name.bytes().enumerate() {
        let mut diagonal = row[0];
        row[0] = index + 1;
        let mut left = row[0];
        for (cell, target) in row[1..].iter_mut().zip(candidate.bytes()) {
            let distance = (diagonal + usize::from(input != target)).min(1 + left.min(*cell));
            diagonal = *cell;
            *cell = distance;
            left = distance;
        }
    }
    row[candidate.len()]
}
