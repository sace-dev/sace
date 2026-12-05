use super::{
    Warning, Workspace, attribute_dir, declaration_target, default_candidates, line_u32, normalize,
    parent, path_attribute, relative, scope_dir,
};
use crate::resolve::{ModKey, flatten_use};
use proc_macro2::Span;
use std::ops::Range;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

pub(super) struct Edit {
    pub(super) range: Range<usize>,
    pub(super) text: String,
}

pub(super) struct Source<'a> {
    pub(super) workspace: &'a Workspace<'a>,
    pub(super) path: &'a str,
    pub(super) old: ModKey,
    pub(super) new: ModKey,
    pub(super) inline: Vec<String>,
    pub(super) edits: Vec<Edit>,
    pub(super) warnings: Vec<Warning>,
    pub(super) name: Option<String>,
}

impl Source<'_> {
    fn replace(&mut self, span: Span, text: String) {
        self.edits.push(Edit {
            range: span.byte_range(),
            text,
        });
    }

    fn warn(&mut self, span: Span, snippet: String, reason: &'static str) {
        self.warnings.push(Warning {
            path: self.path.to_string(),
            line: line_u32(span.start().line),
            snippet,
            reason: reason.to_owned(),
        });
    }

    fn rewrite_module(&mut self, item: &syn::ItemMod) {
        let name = item.ident.to_string();
        let attr = path_attribute(item);
        let explicit = attr.map(|(_, lit)| lit.value());
        let old_explicit = self.workspace.old_explicit_path.contains(self.path);
        let Some(target) = declaration_target(
            self.path,
            &self.inline,
            &name,
            explicit.as_deref(),
            &self.workspace.paths,
            old_explicit,
        ) else {
            return;
        };
        let output = self.workspace.moved(&target);
        let file = self.workspace.moved(self.path);
        let new_explicit = self.workspace.new_explicit_path.contains(self.path);
        if output == target && file == self.path && old_explicit == new_explicit {
            return;
        }
        let Some(decl) = self.workspace.parents.get(&target) else {
            return;
        };
        let new_name = &decl.new_name;
        if new_name != &name {
            self.replace(item.ident.span(), new_name.clone());
            if self.inline.is_empty() {
                self.name = Some(new_name.clone());
            }
        }
        let uses_default =
            default_candidates(&scope_dir(file, &self.inline, new_explicit), new_name)
                .iter()
                .any(|candidate| candidate == output);
        if let Some((_, lit)) = attr {
            let dir = attribute_dir(file, &self.inline, new_explicit);
            if normalize(&dir, &lit.value()).as_deref() != Some(output) {
                self.replace(lit.span(), format!("{:?}", relative(&dir, output)));
                self.warn(
                    lit.span(),
                    lit.value(),
                    "review the updated #[path] module target",
                );
            }
        } else if !uses_default {
            let dir = attribute_dir(file, &self.inline, new_explicit);
            let start = item.span().byte_range().start;
            self.edits.push(Edit {
                range: start..start,
                text: format!("#[path = {:?}]\n", relative(&dir, output)),
            });
        }
    }
}

impl<'ast> Visit<'ast> for Source<'_> {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if let Some((_, items)) = &item.content {
            let name = item.ident.to_string();
            self.inline.push(name.clone());
            self.old.path.push(name.clone());
            self.new.path.push(name);
            for item in items {
                self.visit_item(item);
            }
            self.inline.pop();
            self.old.path.pop();
            self.new.path.pop();
        } else {
            self.rewrite_module(item);
        }
    }

    fn visit_vis_restricted(&mut self, vis: &'ast syn::VisRestricted) {
        // Bare `pub(crate)`, `pub(self)`, and `pub(super)` omit `in` and preserve module
        // attachment across moves; rewriting them to `pub(crate::...)` without `in` is invalid
        // Rust syntax. Only rewrite explicit `pub(in <path>)` visibilities.
        if vis.in_token.is_some() {
            self.visit_path(&vis.path);
        }
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let identifiers: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        // Single-segment paths include method receivers (`self`, `self.field`, `self.method()`),
        // never multi-segment `self::...` or `super::...` module paths.
        if identifiers.len() <= 1 {
            visit::visit_path(self, path);
            return;
        }
        if let Some(next) = self.workspace.rewrite_path(
            &identifiers,
            &self.old,
            &self.new,
            path.leading_colon.is_none(),
        ) {
            let unchanged = identifiers
                .iter()
                .rev()
                .zip(next.iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            let before = identifiers.len() - unchanged;
            let after = next.len() - unchanged;
            // Replace only the changed prefix, leaving generic arguments and the tail untouched.
            if before > 0
                && after > 0
                && path
                    .segments
                    .iter()
                    .take(before)
                    .all(|s| s.arguments.is_empty())
                && let (Some(first), Some(last)) =
                    (path.segments.first(), path.segments.iter().nth(before - 1))
            {
                self.edits.push(Edit {
                    range: first.ident.span().byte_range().start
                        ..last.ident.span().byte_range().end,
                    text: next[..after].join("::"),
                });
            }
        }
        visit::visit_path(self, path);
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        let mut imports = Vec::new();
        let mut globs = Vec::new();
        flatten_use(&item.tree, &mut Vec::new(), &mut imports, &mut globs);
        let mut changed = false;
        let mut entries = Vec::new();
        for (alias, path) in imports {
            let path = self
                .workspace
                .rewrite_path(&path, &self.old, &self.new, item.leading_colon.is_none())
                .map_or(path, |new| {
                    changed = true;
                    new
                });
            let name = path.join("::");
            entries.push(if path.last() == Some(&alias) {
                name
            } else {
                format!("{name} as {alias}")
            });
        }
        for path in globs {
            let path = self
                .workspace
                .rewrite_path(&path, &self.old, &self.new, item.leading_colon.is_none())
                .map_or(path, |new| {
                    changed = true;
                    new
                });
            entries.push(format!("{}::*", path.join("::")));
        }
        if changed {
            let text = if entries.len() == 1 {
                entries.join("")
            } else {
                format!("{{{}}}", entries.join(", "))
            };
            self.replace(item.tree.span(), text);
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if mac.path.get_ident().is_some_and(|name| {
            matches!(
                name.to_string().as_str(),
                "include" | "include_str" | "include_bytes"
            )
        }) {
            if let Ok(lit) = syn::parse2::<syn::LitStr>(mac.tokens.clone()) {
                let rel = lit.value();
                if let Some(target) = normalize(parent(self.path), &rel)
                    && (self.workspace.renames.contains_key(&target)
                        || self.workspace.renames.contains_key(self.path))
                {
                    self.warn(
                        lit.span(),
                        rel,
                        "include path may need updating after the Rust move",
                    );
                }
            } else if mac.tokens.to_string().contains("CARGO_MANIFEST_DIR")
                && (self.workspace.renames.contains_key(self.path)
                    || self.workspace.renames.keys().any(|from| {
                        let name = from.rsplit('/').next().unwrap_or(from);
                        mac.tokens.to_string().contains(name)
                    }))
            {
                self.warn(
                    mac.span(),
                    mac.tokens.to_string(),
                    "review the computed include path after the Rust move",
                );
            }
        }
        visit::visit_macro(self, mac);
    }
}
