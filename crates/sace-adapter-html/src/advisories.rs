use crate::lexer::{Attr, Kind, Lexed};
use crate::mdn_data::{
    ARIA_ATTRIBUTES, ARIA_ROLES, HTML5_ELEMENTS, MATHML_ELEMENTS, SVG_ELEMENTS, id_targets,
    is_static,
};
use crate::{Dialect, HtmlAdapter, LANGUAGE};
use sace_model::{AdapterAdvisory, Snapshot, SymbolId};
use std::collections::BTreeSet;

pub(crate) fn scoped(snapshot: &Snapshot, checked: &BTreeSet<SymbolId>) -> Vec<AdapterAdvisory> {
    let containers: BTreeSet<_> = checked
        .iter()
        .filter_map(|id| snapshot.symbols.get(id))
        .filter(|symbol| symbol.language == LANGUAGE)
        .map(|symbol| &symbol.container_id)
        .collect();
    let mut out = BTreeSet::new();
    for cid in containers {
        let Some(container) = snapshot.containers.get(cid) else {
            continue;
        };
        let path = &container.path_meta;
        let dialect = Dialect::from_path(path).unwrap_or(Dialect::Html);
        let mut text = String::new();
        let mut starts = Vec::new();
        let members = HtmlAdapter::members(snapshot, cid);
        for member in &members {
            starts.push(text.len());
            text.push_str(&member.body);
        }
        let lexed = Lexed::new(&text, dialect);
        let mut ids = BTreeSet::new();
        let mut full_document = dialect.is_xml();
        let mut dynamic_ids = false;
        for token in &lexed.tokens {
            if let Kind::StartTag { name, attrs, .. } = &token.kind {
                full_document |= name == "html";
                ids.extend(Lexed::static_attr(attrs, "id"));
                dynamic_ids |= Lexed::attr(attrs, "id")
                    .and_then(|attr| attr.value.as_deref())
                    .is_some_and(|value| !is_static(value))
                    || ["[id]", "[attr.id]", ":id", "bind-id"]
                        .iter()
                        .any(|name| Lexed::attr(attrs, name).is_some());
            } else if token.kind == Kind::Declaration {
                full_document |= Lexed::slice(&text, token)
                    .to_ascii_lowercase()
                    .starts_with("<!doctype");
            }
        }
        for token in &lexed.tokens {
            let Kind::StartTag { name, attrs, .. } = &token.kind else {
                continue;
            };
            let idx = starts
                .partition_point(|start| *start <= token.start)
                .saturating_sub(1);
            let Some(member) = members.get(idx).filter(|m| checked.contains(&m.symbol_id)) else {
                continue;
            };
            let mut emit = |code: &str, at: usize, message: String| {
                out.insert(AdapterAdvisory {
                    code: code.into(),
                    symbol_id: member.symbol_id.clone(),
                    container_path: path.clone(),
                    line: HtmlAdapter::line_in(&member.body, at - starts[idx]),
                    message,
                    suggestion: None,
                });
            };
            let original = Lexed::slice(&text, token)
                .get(1..1 + name.len())
                .unwrap_or(name);
            if !known_element(name, original, dialect) {
                emit(
                    "html/unknown-element",
                    token.start,
                    format!("Unknown element `<{name}>`"),
                );
            }
            if name == "img" && missing_alt(attrs) {
                emit(
                    "html/missing-img-alt",
                    token.start,
                    "Image has no alt attribute".into(),
                );
            }
            for attr in attrs {
                attribute(attr, &mut emit);
                if !dynamic_ids {
                    for target in id_targets(name, attr).filter(|id| !ids.contains(id)) {
                        if full_document
                            || (!dialect.has_blade() && !target.contains([':', '[', ']', '#', '%']))
                        {
                            emit(
                                "html/dangling-id-ref",
                                attr.start,
                                format!("`{}` refers to missing id `{target}`", attr.name),
                            );
                        }
                    }
                }
            }
        }
    }
    out.into_iter().collect()
}

fn known_element(name: &str, original: &str, dialect: Dialect) -> bool {
    let lower = name.to_ascii_lowercase();
    [&HTML5_ELEMENTS, &SVG_ELEMENTS, &MATHML_ELEMENTS]
        .iter()
        .any(|table| table.binary_search(&lower.as_str()).is_ok())
        || (!dialect.is_xml()
            && original
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_uppercase))
        || (lower.contains('-')
            && lower.starts_with(|c: char| c.is_ascii_lowercase())
            && lower
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.') || c >= '\u{b7}'))
        || (dialect.has_blade() && lower.starts_with("x-"))
        || matches!(
            lower.as_str(),
            "ng-container" | "ng-template" | "ng-content"
        )
}

fn missing_alt(attrs: &[Attr]) -> bool {
    !["alt", "[alt]", "[attr.alt]", "bind-alt", "bind-attr.alt"]
        .iter()
        .any(|name| Lexed::attr(attrs, name).is_some())
        && !Lexed::static_attr(attrs, "role").is_some_and(|role| {
            role.split_ascii_whitespace()
                .find(|role| ARIA_ROLES.binary_search(role).is_ok())
                .is_some_and(|role| matches!(role, "presentation" | "none"))
        })
        && !Lexed::static_attr(attrs, "aria-hidden")
            .is_some_and(|value| value.eq_ignore_ascii_case("true"))
}

fn attribute(attr: &Attr, emit: &mut impl FnMut(&str, usize, String)) {
    let name = attr.name.to_ascii_lowercase();
    let name = name
        .strip_prefix("[attr.")
        .and_then(|name| name.strip_suffix(']'))
        .unwrap_or(&name);
    if name.starts_with("aria-") && ARIA_ATTRIBUTES.binary_search(&name).is_err() {
        emit(
            "html/unknown-aria-attr",
            attr.start,
            format!("Unknown ARIA attribute `{name}`"),
        );
    }
    if name == "role"
        && let Some(value) = attr.value.as_deref().filter(|value| is_static(value))
    {
        for role in value
            .split_ascii_whitespace()
            .filter(|role| ARIA_ROLES.binary_search(role).is_err())
        {
            emit(
                "html/unknown-aria-role",
                attr.start,
                format!("Unknown ARIA role `{role}`"),
            );
        }
    }
}
