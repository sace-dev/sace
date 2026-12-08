//! Angular template and decorator contracts.
//!
//! Template adapters publish unresolved member and selector keys. This bridge resolves those
//! keys against decorator metadata and existing child symbols in the polyglot snapshot.

use super::{
    assets::{Stylesheets, Token, relative_path, script, tokens},
    blank_comments, find_word,
};
use sace_model::{DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Unresolved-key prefix of a template's component member (see the module docs).
pub const MEMBER_PREFIX: &str = "ng-member:";

/// Unresolved-key prefix of a template's child component tag (see the module docs).
pub const SELECTOR_PREFIX: &str = "ng-selector:";

/// The decorator metadata this bridge reads from one `@Component` class.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComponentMeta {
    /// Element names of the `selector` (lowercase, hyphenated custom elements only).
    pub selectors: BTreeSet<String>,
    /// Repo-relative template path (`templateUrl` resolved, or the naming convention).
    pub template: Option<String>,
    /// Inline markup if the decorator supplies a static literal.
    pub inline_template: Option<String>,
    /// Repo-relative stylesheet paths.
    pub stylesheets: BTreeSet<String>,
}

/// Whether `refs` hold any Angular template key.
pub fn has_template_refs(refs: &BTreeSet<DependencyEdge>) -> bool {
    refs.iter().any(is_template_ref)
}

pub(super) fn is_template_ref(edge: &DependencyEdge) -> bool {
    edge.kind == EdgeKind::Unresolved
        && (edge.to.starts_with(MEMBER_PREFIX) || edge.to.starts_with(SELECTOR_PREFIX))
}

/// Byte index of the bracket closing the one at `open`; `'`, `"` and `` ` `` strings skipped.
fn close_of(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let (opener, closer) = match bytes.get(open)? {
        b'(' => (b'(', b')'),
        b'{' => (b'{', b'}'),
        _ => return None,
    };
    let (mut depth, mut quote, mut at) = (0usize, None, open);
    while at < bytes.len() {
        let byte = bytes[at];
        if let Some(q) = quote {
            if byte == b'\\' {
                at += 1;
            } else if byte == q {
                quote = None;
            }
        } else if matches!(byte, b'\'' | b'"' | b'`') {
            quote = Some(byte);
        } else if byte == opener {
            depth += 1;
        } else if byte == closer {
            depth -= 1;
            if depth == 0 {
                return Some(at);
            }
        }
        at += 1;
    }
    None
}

fn properties(args: &str) -> BTreeMap<&str, Vec<&str>> {
    let mut props = BTreeMap::new();
    let mut stream = tokens(args).peekable();
    let mut depth = 0usize;
    while let Some(token) = stream.next() {
        match token {
            Token::Punct('{' | '(' | '[') => depth += 1,
            Token::Punct('}' | ')' | ']') => depth = depth.saturating_sub(1),
            Token::Word(key) | Token::Literal(key)
                if depth == 1 && stream.peek() == Some(&Token::Punct(':')) =>
            {
                stream.next();
                let value = match stream.peek() {
                    Some(Token::Literal(value)) => {
                        let value = *value;
                        stream.next();
                        vec![value]
                    }
                    Some(Token::Punct('[')) => {
                        stream.next();
                        let mut values = Vec::new();
                        while let Some(token) = stream.peek() {
                            match token {
                                Token::Literal(value) => values.push(*value),
                                Token::Punct(',') => {}
                                Token::Punct(']') => {
                                    stream.next();
                                    break;
                                }
                                _ => {
                                    values.clear();
                                    depth += 1;
                                    break;
                                }
                            }
                            stream.next();
                        }
                        values
                    }
                    _ => Vec::new(),
                };
                props.insert(key, value);
            }
            _ => {}
        }
    }
    props
}

fn metadata<'a>(text: &'a str, decorator: &str) -> Option<BTreeMap<&'a str, Vec<&'a str>>> {
    let mut from = 0;
    while let Some(at) = find_word(text, decorator, from) {
        from = at + decorator.len();
        if at > 0 && text.as_bytes()[at - 1] == b'@' {
            let rest = text[from..].trim_start();
            if rest.starts_with('(') {
                let close = close_of(rest, 0)?;
                return Some(properties(&rest[1..close]));
            }
        }
    }
    None
}

/// Angular class decorators that introduce graph participants.
pub fn decorator(body: &str) -> Option<&'static str> {
    let mut stream = tokens(body);
    while let Some(token) = stream.next() {
        if token == Token::Word("class") {
            break;
        }
        if token == Token::Punct('@')
            && let Some(Token::Word(name)) = stream.next()
            && let Some(decorator) = ["Component", "Directive", "Pipe", "Injectable", "Service"]
                .into_iter()
                .find(|decorator| *decorator == name)
            && stream.next() == Some(Token::Punct('('))
        {
            return Some(decorator);
        }
    }
    None
}

fn attributes(selector: &str) -> impl Iterator<Item = String> + '_ {
    selector.split('[').skip(1).filter_map(|tail| {
        let name = tail.split_once(']')?.0.split('=').next()?.trim();
        (!name.is_empty()).then(|| format!("[{}]", name.to_ascii_lowercase()))
    })
}

/// Element names of a (comma-separated) component selector.
fn element_names(selector: &str) -> BTreeSet<String> {
    selector
        .split(',')
        .filter_map(|one| {
            let tag: String = one
                .trim()
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                .collect();
            (tag.contains('-') && tag.starts_with(|c: char| c.is_ascii_alphabetic()))
                .then(|| tag.to_ascii_lowercase())
        })
        .collect()
}

/// The `@Component({...})` metadata of class body `body` declared in file `file`
/// (repo-relative), or `None` when the body carries no `@Component` decorator.
pub fn component_meta(body: &str, file: &str) -> Option<ComponentMeta> {
    if decorator(body) != Some("Component") {
        return None;
    }
    let text = blank_comments(body, false);
    let props = metadata(&text, "Component")?;
    let value = |key| props.get(key).and_then(|values| values.first()).copied();
    let mut meta = ComponentMeta {
        selectors: value("selector").map_or_else(BTreeSet::new, element_names),
        inline_template: value("template").map(str::to_string),
        stylesheets: ["styleUrl", "styleUrls"]
            .into_iter()
            .flat_map(|key| props.get(key).into_iter().flatten())
            .map(|url| relative_path(file, url))
            .collect(),
        ..ComponentMeta::default()
    };
    meta.template = match value("templateUrl") {
        Some(url) => Some(relative_path(file, url)),
        None if !props.contains_key("template") => file
            .strip_suffix(".ts")
            .or_else(|| file.strip_suffix(".js"))
            .map(|stem| format!("{stem}.html")),
        None => None,
    };
    Some(meta)
}

/// Every live `@Component` class of a snapshot, by selector element and by template path.
#[derive(Debug, Default)]
pub struct ComponentIndex {
    by_selector: BTreeMap<String, BTreeSet<SymbolId>>,
    by_template: BTreeMap<String, BTreeSet<SymbolId>>,
    children: BTreeMap<SymbolId, BTreeMap<String, BTreeSet<SymbolId>>>,
}

impl ComponentIndex {
    /// Index the live TypeScript / JavaScript `@Component` classes of `snapshot`.
    pub fn build(snapshot: &Snapshot) -> Self {
        let mut idx = Self::default();
        let mut components = BTreeSet::new();
        for (sid, sv) in snapshot.live_symbols() {
            let Some(kind) = indexed_decorator(sv) else {
                continue;
            };
            let file = snapshot
                .containers
                .get(&sv.container_id)
                .map_or("", |c| c.path_meta.as_str());
            if let Some(meta) = component_meta(&sv.body, file) {
                components.insert(sid);
                for tag in meta.selectors {
                    idx.by_selector.entry(tag).or_default().insert(sid.clone());
                }
                if let Some(t) = meta.template {
                    idx.by_template.entry(t).or_default().insert(sid.clone());
                }
            }
            let text = blank_comments(&sv.body, false);
            if let Some(props) = metadata(&text, kind) {
                for selector in props.get("selector").into_iter().flatten() {
                    for attr in attributes(selector) {
                        idx.by_selector.entry(attr).or_default().insert(sid.clone());
                    }
                }
                if kind == "Pipe"
                    && let Some(name) = props.get("name").and_then(|values| values.first())
                {
                    idx.by_selector
                        .entry(format!("|{name}"))
                        .or_default()
                        .insert(sid.clone());
                }
            }
        }
        if !components.is_empty() {
            for (sid, symbol) in snapshot.live_symbols() {
                let Some(parent) = symbol
                    .parent_id
                    .as_ref()
                    .filter(|parent| components.contains(parent))
                else {
                    continue;
                };
                let name = symbol
                    .display_name
                    .rsplit('.')
                    .next()
                    .unwrap_or(&symbol.display_name);
                let name = name
                    .rsplit_once('#')
                    .filter(|(_, suffix)| {
                        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
                    })
                    .map_or(name, |(name, _)| name);
                idx.children
                    .entry(parent.clone())
                    .or_default()
                    .entry(name.into())
                    .or_default()
                    .insert(sid.clone());
            }
        }
        idx
    }

    /// The `CrossLangContract` edges a template symbol with `refs` should carry.
    pub fn edges(&self, refs: &BTreeSet<DependencyEdge>) -> BTreeSet<DependencyEdge> {
        let mut out = BTreeSet::new();
        for e in refs.iter().filter(|e| e.kind == EdgeKind::Unresolved) {
            if let Some((path, member)) =
                e.to.strip_prefix(MEMBER_PREFIX)
                    .and_then(|key| key.rsplit_once(':'))
            {
                for parent in self.by_template.get(path).into_iter().flatten() {
                    if let Some(children) = self
                        .children
                        .get(parent)
                        .and_then(|members| members.get(member))
                    {
                        out.extend(children.iter().map(edge));
                    } else {
                        out.insert(edge(parent));
                    }
                }
            } else if let Some(tag) = e.to.strip_prefix(SELECTOR_PREFIX) {
                out.extend(self.by_selector.get(tag).into_iter().flatten().map(edge));
            }
        }
        out
    }
}

pub(super) fn indexed_decorator(symbol: &SymbolVersion) -> Option<&str> {
    if !script(symbol) || symbol.parent_id.is_some() || !symbol.body.contains('@') {
        return None;
    }
    decorator(&symbol.body).filter(|kind| matches!(*kind, "Component" | "Directive" | "Pipe"))
}

fn edge(id: &SymbolId) -> DependencyEdge {
    DependencyEdge {
        to: id.clone(),
        kind: EdgeKind::CrossLangContract,
    }
}

pub(super) fn component_targets(
    sv: &SymbolVersion,
    meta: ComponentMeta,
    idx: &ComponentIndex,
    sheets: &Stylesheets<'_>,
) -> BTreeSet<DependencyEdge> {
    let mut out: BTreeSet<_> = meta
        .stylesheets
        .iter()
        .flat_map(|path| sheets.edges(path, None))
        .collect();
    if let Some(template) = meta.inline_template {
        let uses = super::inline_template::uses(&template);
        out.extend(
            uses.selectors
                .iter()
                .flat_map(|key| idx.by_selector.get(key).into_iter().flatten())
                .map(edge),
        );
        if let Some(children) = idx.children.get(&sv.symbol_id) {
            out.extend(
                uses.members
                    .iter()
                    .flat_map(|member| children.get(member).into_iter().flatten())
                    .map(edge),
            );
        }
    }
    out.retain(|edge| edge.to != sv.symbol_id);
    out
}

pub(super) fn component_edges(
    snapshot: &Snapshot,
    symbol: &SymbolVersion,
) -> BTreeSet<DependencyEdge> {
    component_of(snapshot, symbol).map_or_else(BTreeSet::new, |meta| {
        component_targets(
            symbol,
            meta,
            &ComponentIndex::build(snapshot),
            &Stylesheets::build(snapshot),
        )
    })
}

/// The decorator metadata of `symbol` when it is a script `@Component`.
pub(super) fn component_of(snapshot: &Snapshot, symbol: &SymbolVersion) -> Option<ComponentMeta> {
    if !script(symbol) || !symbol.body.contains("@Component") {
        return None;
    }
    let file = snapshot
        .containers
        .get(&symbol.container_id)
        .map_or("", |c| c.path_meta.as_str());
    component_meta(&symbol.body, file)
}

/// The Angular `CrossLangContract` edges of a symbol whose (fresh) refs are `refs`, against
/// `snapshot`; empty (and no snapshot scan) when `refs` hold no Angular template key.
pub fn template_edges(
    snapshot: &Snapshot,
    refs: &BTreeSet<DependencyEdge>,
) -> BTreeSet<DependencyEdge> {
    if has_template_refs(refs) {
        ComponentIndex::build(snapshot).edges(refs)
    } else {
        BTreeSet::new()
    }
}

/// Add the Angular edges of every live template symbol of `snapshot` to `updates` (one
/// index build); used by [`super::link_all_contract_edges`].
pub fn link_all(snapshot: &Snapshot, updates: &mut BTreeMap<SymbolId, BTreeSet<DependencyEdge>>) {
    let idx = ComponentIndex::build(snapshot);
    let sheets = Stylesheets::build(snapshot);
    for (_, sv) in snapshot.live_symbols() {
        let mut edges = idx.edges(&sv.refs);
        if script(sv) && sv.body.contains("@Component") {
            let file = snapshot
                .containers
                .get(&sv.container_id)
                .map_or("", |c| c.path_meta.as_str());
            if let Some(meta) = component_meta(&sv.body, file) {
                edges.extend(component_targets(sv, meta, &idx, &sheets));
            }
        }
        if !edges.is_empty() {
            updates
                .entry(sv.symbol_id.clone())
                .or_default()
                .extend(edges);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sace_model::{Container, Contract};

    fn sym(id: &str, language: &str, ctr: &str, body: &str, refs: &[&str]) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: language.into(),
            kind: "class".into(),
            display_name: id.into(),
            namespace: "both".into(),
            container_id: ctr.into(),
            parent_id: None,
            visibility: "exported".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new(language, id),
            refs: refs
                .iter()
                .map(|k| DependencyEdge {
                    to: (*k).to_string(),
                    kind: EdgeKind::Unresolved,
                })
                .collect(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        sv
    }

    fn snapshot(files: &[(&str, &str, Vec<SymbolVersion>)]) -> Snapshot {
        let mut s = Snapshot::default();
        for (cid, path, syms) in files {
            let lang = syms.first().map_or("typescript", |x| x.language.as_str());
            let mut c = Container::new((*cid).to_string(), lang, "module", *path, false);
            c.members = syms.iter().map(|x| x.symbol_id.clone()).collect();
            c.rehash();
            s.containers.insert((*cid).to_string(), c);
            for sv in syms {
                s.symbols.insert(sv.symbol_id.clone(), sv.clone());
            }
        }
        s.compute_id();
        crate::cross_lang::linker::checked_unlinked_and_linked(s)
    }

    const LIST_TS: &str = "@Component({\n  selector: 'app-asset-list, ss-assets',\n  standalone: true,\n  // selector: 'app-commented-out'\n  templateUrl: \"./asset-list.component.html\",\n  styleUrls: [`./asset-list.component.css`],\n})\nexport class AssetListComponent {\n  readonly assets = signal<Asset[]>([]);\n  onSave(e: Event): void {}\n}";
    const CARD_TS: &str = "@Component({ selector: `app-asset-card[compact], app-asset-card.wide`, template: '<p>{{ asset.name }}</p>' })\nexport class AssetCardComponent { @Input() asset!: Asset; }";
    const CONV_TS: &str =
        "@Component({ selector: 'ss-header' })\nexport class HeaderComponent { title = 'x'; }";

    #[test]
    fn component_metadata_selectors_and_templates() {
        let list = component_meta(LIST_TS, "src/app/asset-list/asset-list.component.ts")
            .expect("component");
        assert_eq!(
            list.selectors
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["app-asset-list", "ss-assets"]
        );
        assert_eq!(
            list.template.as_deref(),
            Some("src/app/asset-list/asset-list.component.html")
        );
        let card = component_meta(CARD_TS, "src/app/card.component.ts").expect("component");
        assert_eq!(
            card.selectors
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["app-asset-card"]
        );
        assert_eq!(card.template, None, "inline template: no file pairing");
        let conv =
            component_meta(CONV_TS, "src/app/header/header.component.ts").expect("component");
        assert_eq!(
            conv.template.as_deref(),
            Some("src/app/header/header.component.html")
        );
        let up = component_meta(
            "@Component({templateUrl: '../shared/x.html'}) class X {}",
            "src/app/a/x.ts",
        )
        .expect("component");
        assert_eq!(up.template.as_deref(), Some("src/app/shared/x.html"));
        assert!(component_meta("export class Plain {}", "a.ts").is_none());
        assert!(component_meta("@Injectable() class S { c = '@Component' }", "a.ts").is_none());
    }

    #[test]
    fn template_keys_link_to_component_classes() {
        let tpl = "src/app/asset-list/asset-list.component.html";
        let snap = snapshot(&[
            (
                "ctr_list",
                "src/app/asset-list/asset-list.component.ts",
                vec![sym("ts_list", "typescript", "ctr_list", LIST_TS, &[])],
            ),
            (
                "ctr_card",
                "src/app/card.component.ts",
                vec![sym("ts_card", "typescript", "ctr_card", CARD_TS, &[])],
            ),
            (
                "ctr_head",
                "src/app/header/header.component.ts",
                vec![sym("ts_head", "typescript", "ctr_head", CONV_TS, &[])],
            ),
            (
                "ctr_tpl",
                tpl,
                vec![sym(
                    "html_btn",
                    "html",
                    "ctr_tpl",
                    "<button (click)=\"onSave()\"></button>",
                    &[
                        "ng-member:src/app/asset-list/asset-list.component.html:onSave",
                        "ng-member:src/app/asset-list/asset-list.component.html:item",
                        "ng-selector:app-asset-card",
                        "ng-selector:ss-header",
                        "ng-selector:mat-icon",
                        "html-class:btn",
                    ],
                )],
            ),
        ]);
        let html = &snap.symbols["html_btn"];
        let targets: Vec<String> = template_edges(&snap, &html.refs)
            .into_iter()
            .map(|e| {
                assert_eq!(e.kind, EdgeKind::CrossLangContract);
                e.to
            })
            .collect();
        assert_eq!(targets, ["ts_card", "ts_head", "ts_list"]);
        // No Angular keys: no edges and no index build.
        assert!(template_edges(&snap, &snap.symbols["ts_list"].refs).is_empty());
        let mut all = BTreeMap::new();
        link_all(&snap, &mut all);
        assert_eq!(all.keys().collect::<Vec<_>>(), ["html_btn"]);
        // The whole-snapshot linker carries them as CrossLangContract edges.
        let mut linked = snap.clone();
        crate::cross_lang::link_all_contract_edges(&mut linked);
        assert_eq!(
            crate::cross_lang::contract_impacted(&linked, &"ts_list".to_string()),
            BTreeSet::from(["html_btn".to_string()])
        );
        let edges: BTreeSet<&str> = linked.symbols["html_btn"]
            .refs
            .iter()
            .filter(|e| e.kind == EdgeKind::CrossLangContract)
            .map(|e| e.to.as_str())
            .collect();
        assert_eq!(edges, BTreeSet::from(["ts_card", "ts_head", "ts_list"]));
        // A component whose template was deleted links nothing; dead classes are skipped.
        let mut dead = snap.clone();
        if let Some(sv) = dead.symbols.get_mut("ts_list") {
            sv.alive = false;
        }
        assert!(
            !template_edges(&dead, &html.refs)
                .iter()
                .any(|e| e.to == "ts_list")
        );
    }
    #[test]
    fn resolves_inline_external_member_directive_pipe_and_stylesheet_edges() {
        let mut child = sym("save_method", "typescript", "app", "save() {}", &[]);
        child.display_name = "App.save".into();
        child.parent_id = Some("app_class".into());
        let mut snap = snapshot(&[
            (
                "app",
                "src/app.ts",
                vec![
                    sym(
                        "app_class",
                        "typescript",
                        "app",
                        r#"@Component({styleUrl: './app.css', template: `<my-card [appHighlight]="active" (click)="save()">{{ title | myPipe }}</my-card>`}) export class App {}"#,
                        &[],
                    ),
                    child,
                ],
            ),
            (
                "ext",
                "src/ext.ts",
                vec![
                    sym(
                        "ext_class",
                        "typescript",
                        "ext",
                        "@Component({templateUrl: './app.html', styleUrls: ['./app.css']}) class Ext {}",
                        &[],
                    ),
                    {
                        let mut child =
                            sym("title_field", "typescript", "ext", "title = 'hello'", &[]);
                        child.display_name = "title".into();
                        child.parent_id = Some("ext_class".into());
                        child
                    },
                    sym(
                        "highlight",
                        "typescript",
                        "ext",
                        "@Directive({selector: '[appHighlight]'}) class Highlight {}",
                        &[],
                    ),
                    sym(
                        "pipe",
                        "typescript",
                        "ext",
                        "@Pipe({name: 'myPipe'}) class MyPipe {}",
                        &[],
                    ),
                    sym(
                        "card",
                        "typescript",
                        "ext",
                        "@Component({selector: 'my-card'}) class Card {}",
                        &[],
                    ),
                    sym(
                        "service",
                        "typescript",
                        "ext",
                        "@Service() class Store {}",
                        &[],
                    ),
                ],
            ),
            (
                "style",
                "src/app.css",
                vec![sym("style_anchor", "css", "style", ".main {}", &[])],
            ),
            (
                "html",
                "src/app.html",
                vec![sym(
                    "external",
                    "html",
                    "html",
                    "<p>{{ title }}</p>",
                    &[
                        "ng-member:src/app.html:title",
                        "ng-selector:[apphighlight]",
                        "ng-selector:|myPipe",
                    ],
                )],
            ),
        ]);
        super::super::link_all_contract_edges(&mut snap);
        let targets = |id: &str| {
            snap.symbols[id]
                .refs
                .iter()
                .filter(|edge| edge.kind == EdgeKind::CrossLangContract)
                .map(|edge| edge.to.as_str())
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(
            targets("app_class"),
            BTreeSet::from(["card", "highlight", "pipe", "save_method", "style_anchor"])
        );
        assert_eq!(
            targets("external"),
            BTreeSet::from(["highlight", "pipe", "title_field"])
        );
        assert_eq!(targets("ext_class"), BTreeSet::from(["style_anchor"]));
        assert_eq!(decorator(&snap.symbols["service"].body), Some("Service"));
        assert_eq!(
            super::super::extract_contract_edges(&snap, &snap.symbols["app_class"]),
            snap.symbols["app_class"].refs
        );
    }

    #[test]
    fn css_module_usage_targets_class_and_side_effect_targets_anchor() {
        let mut primary = sym(
            "primary",
            "css",
            "module",
            ".primary, .primary:hover {}",
            &[],
        );
        primary.contract = Contract::new("css", "= .primary, .primary:hover\nclass .primary");
        let mut ghost = sym("ghost", "css", "module", ".ghost {}", &[]);
        ghost.contract = Contract::new("css", "= .ghost\nclass .ghost");
        let mut snap = snapshot(&[
            (
                "view",
                "src/Button.tsx",
                vec![
                    sym(
                        "imports",
                        "typescript",
                        "view",
                        "import styles from './Button.module.scss'; import './Button.css';",
                        &[],
                    ),
                    sym(
                        "view",
                        "typescript",
                        "view",
                        "function View() { return <button className={styles.primary + styles['primary']}>Hi</button>; }",
                        &[],
                    ),
                    sym(
                        "unrelated",
                        "typescript",
                        "view",
                        "function Unrelated() { return 'styles.ghost'; }",
                        &[],
                    ),
                ],
            ),
            ("module", "src/Button.module.scss", vec![primary, ghost]),
            (
                "sheet",
                "src/Button.css",
                vec![sym("button_anchor", "css", "sheet", "button {}", &[])],
            ),
        ]);
        super::super::link_all_contract_edges(&mut snap);
        assert_eq!(
            snap.symbols["view"].refs,
            BTreeSet::from([edge(&"primary".into())])
        );
        assert_eq!(
            snap.symbols["imports"].refs,
            BTreeSet::from([edge(&"button_anchor".into())])
        );
        assert!(snap.symbols["unrelated"].refs.is_empty());
        assert_eq!(
            super::super::extract_contract_edges(&snap, &snap.symbols["view"]),
            snap.symbols["view"].refs
        );
    }
}
