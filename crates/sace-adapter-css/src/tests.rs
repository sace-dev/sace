//! Unit tests: lossless splitting of all four dialects, symbol ids / kinds / spans, contracts,
//! reference edges, validation (with hostile inputs), `parse_symbol` and projection.

use super::{CssAdapter, LANGUAGE, members};
use crate::scan::{self, Dialect};
use sace_engine::{CompatClass, LanguageAdapter};
use sace_model::{Contract, Diagnostic, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use std::collections::BTreeSet;

const CSS: &str = "@charset \"UTF-8\";\n/* Design tokens */\n:root {\n  --color-primary: #0af;\n  --space: 4px;\n}\n\n.btn {\n  color: var(--color-primary);\n  padding: calc(var(--space) * 2);\n  animation: spin 1s linear infinite;\n} /* trailing */\n#header, .btn { margin: 0; }\n.btn { color: red; }\n@media (min-width: 600px) {\n  .btn { padding: 0; }\n  @supports (display: grid) {\n    .grid { display: grid; }\n  }\n}\n@keyframes spin {\n  from { transform: rotate(0deg); }\n  to { transform: rotate(360deg); }\n}\n@font-face {\n  font-family: \"Inter\";\n  src: url(/fonts/inter.woff2) format(\"woff2\");\n}\n@layer base, components;\n@layer base {\n  html { color: black; }\n}\n@container card (min-width: 400px) {\n  .title { font-size: 2rem; }\n}\n@property --angle {\n  syntax: \"<angle>\";\n  inherits: false;\n  initial-value: 0deg;\n}\n@import url(\"theme.css\") layer(theme);\n.icon { background: url(data:image/png;base64,iVBOR//w0K=); }\n";
const SCSS: &str = "@use \"sass:math\";\n@use \"tokens\" as t;\n// Brand colour\n$primary: #0af !default;\n$gap_size: 8px;\n\n@mixin button-variant($bg, $fg: white) {\n  background: $bg;\n  color: $fg;\n  &:hover { background: darken($bg, 10%); }\n}\n\n@function rem($px) {\n  @return math.div($px, 16px) * 1rem;\n}\n\n%card-base { border-radius: 4px; }\n\n.btn {\n  @include button-variant($primary);\n  padding: rem(12px) $gap-size;\n  color: t.$ink;\n  &--primary { color: $primary; }\n  &__icon { width: 1em; }\n  .no-#{$primary} { x: y; }\n}\n\n.card {\n  @extend %card-base;\n}\n\n@if $primary == red {\n  .warn { color: red; }\n} @else if $primary == blue {\n  .warn { color: blue; }\n} @else {\n  .warn { color: gray; }\n}\n@each $name, $glyph in $icons {\n  .icon-#{$name}:before { content: $glyph; }\n}\n";
const TOKENS_SCSS: &str = "$ink: #111;\n";
const LESS: &str = "// Less variables\n@primary: #0af;\n@detached: { background: red; };\n.bordered(@width: 2px; @style: solid) {\n  border: @width @style black;\n}\n#header {\n  color: @primary;\n  .bordered(4px);\n  .nav { &:extend(.inline); }\n  @media (min-width: 768px) { float: left; }\n  .@{primary}-x { y: z; }\n}\n.inline { display: inline; }\n.guard when (@mode = dark) { color: white; }\n";
const SASS: &str = "// Indented Sass\n$primary: #0af\n\n=large-text($size: 2em)\n  font-size: $size\n  font-weight: bold\n\n.page-title\n  +large-text\n  color: $primary\n  &:hover\n    color: red\n\n// footer\n.footer,\n.aside\n  padding: 0\n@media (min-width: 600px)\n  .page-title\n    font-size: 3em\n";

fn import(files: &[(&str, &str)]) -> Snapshot {
    let owned: Vec<(String, String)> = files
        .iter()
        .map(|(p, t)| ((*p).to_string(), (*t).to_string()))
        .collect();
    CssAdapter.import_texts(&owned)
}

fn cid_of(snap: &Snapshot, path: &str) -> String {
    snap.containers
        .values()
        .find(|c| c.path_meta == path)
        .map(|c| c.container_id.clone())
        .unwrap()
}

fn syms<'a>(snap: &'a Snapshot, path: &str) -> Vec<&'a SymbolVersion> {
    members(snap, &cid_of(snap, path))
}

fn sym<'a>(snap: &'a Snapshot, path: &str, display: &str) -> &'a SymbolVersion {
    syms(snap, path)
        .into_iter()
        .find(|s| s.display_name == display)
        .unwrap_or_else(|| {
            let all: Vec<&str> = syms(snap, path)
                .iter()
                .map(|s| s.display_name.as_str())
                .collect();
            panic!("no `{display}` in {path}: {all:?}")
        })
}

fn projected(snap: &Snapshot, path: &str) -> String {
    CssAdapter
        .project_container(snap, &cid_of(snap, path))
        .unwrap()
        .files[path]
        .clone()
}

fn refs_to<'a>(snap: &'a Snapshot, sv: &SymbolVersion) -> BTreeSet<&'a str> {
    sv.refs
        .iter()
        .filter(|e| e.kind == EdgeKind::References)
        .filter_map(|e| snap.symbols.get(&e.to))
        .map(|t| t.display_name.as_str())
        .collect()
}

/// Edit `display` in `path` (`from` -> `to`) and validate it.
fn edit(
    path: &str,
    text: &str,
    display: &str,
    from: &str,
    to: &str,
) -> Result<(), Vec<Diagnostic>> {
    let mut snap = import(&[(path, text)]);
    let mut sv = sym(&snap, path, display).clone();
    assert!(sv.body.contains(from), "`{from}` not in {}", sv.body);
    sv.body = sv.body.replacen(from, to, 1);
    sv.rehash();
    let id = sv.symbol_id.clone();
    snap.symbols.insert(id.clone(), sv);
    CssAdapter.validate_scoped(&snap, &BTreeSet::from([id]))
}

fn assert_lossless(text: &str, d: Dialect) {
    let sp = scan::split(text, d);
    let mut pos = 0;
    let mut joined = String::new();
    for it in &sp.items {
        assert_eq!(it.start, pos, "contiguous items in {d:?}");
        assert!(it.start <= it.head && it.head <= it.end);
        joined.push_str(&text[it.start..it.end]);
        pos = it.end;
    }
    assert_eq!(joined, text, "lossless partition ({d:?})");
}

// ─── Splitting / round trip ─────────────────────────────────────────────────────────────────

#[test]
fn every_dialect_round_trips_byte_for_byte() {
    for (path, text) in [
        ("a.css", CSS),
        ("b.scss", SCSS),
        ("_tokens.scss", TOKENS_SCSS),
        ("c.less", LESS),
        ("d.sass", SASS),
    ] {
        let d = Dialect::from_path(path).unwrap();
        assert_lossless(text, d);
        assert!(
            scan::split(text, d).errors.is_empty(),
            "{path}: {:?}",
            scan::split(text, d).errors
        );
        let snap = import(&[(path, text)]);
        assert_eq!(projected(&snap, path), text, "{path}");
        let all: BTreeSet<SymbolId> = snap.symbols.keys().cloned().collect();
        CssAdapter.validate_scoped(&snap, &all).unwrap();
    }
}

#[test]
fn css_symbols_kinds_ids_and_duplicates() {
    let snap = import(&[("styles/a.css", CSS)]);
    let kinds: Vec<(&str, &str)> = syms(&snap, "styles/a.css")
        .iter()
        .map(|s| (s.kind.as_str(), s.display_name.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("charset", "@charset \"UTF-8\""),
            ("rule", ":root"),
            ("rule", ".btn"),
            ("rule", "#header, .btn"),
            ("rule", ".btn (2)"),
            ("media", "@media (min-width: 600px)"),
            ("keyframes", "@keyframes spin"),
            ("font-face", "@font-face Inter"),
            ("layer", "@layer base, components"),
            ("layer", "@layer base"),
            ("container", "@container card (min-width: 400px)"),
            ("property", "@property --angle"),
            ("import", "@import url(\"theme.css\") layer(theme)"),
            ("rule", ".icon"),
        ]
    );
    let ids: Vec<&str> = syms(&snap, "styles/a.css")
        .iter()
        .map(|s| s.symbol_id.as_str())
        .collect();
    let path_hash = sace_model::sha256_hex(b"styles/a.css");
    for tail in ["rule_btn", "rule_btn_2", "keyframes_keyframes_spin"] {
        let expected = format!("sym_css_{path_hash}__{tail}");
        assert!(ids.contains(&expected.as_str()), "{ids:?}");
    }
    assert_eq!(
        ids.iter().collect::<BTreeSet<_>>().len(),
        ids.len(),
        "collision-free"
    );
    // Deterministic: a second import yields the same ids and hashes.
    assert_eq!(
        import(&[("styles/a.css", CSS)]).snapshot_id,
        snap.snapshot_id
    );
    let root = sym(&snap, "styles/a.css", ":root");
    assert_eq!(root.doc, "Design tokens");
    assert!(root.body.starts_with("/* Design tokens */\n:root {"));
    assert_eq!(root.namespace, "styles/a.css");
    assert!(
        sym(&snap, "styles/a.css", ".btn")
            .body
            .ends_with("} /* trailing */\n")
    );
    let ctr = &snap.containers[&cid_of(&snap, "styles/a.css")];
    assert_eq!(ctr.container_id, format!("ctr_css_{path_hash}"));
    assert!(ctr.ordering_sensitive);
}

#[test]
fn spans_are_exact_one_based_source_lines() {
    let sp = scan::split(CSS, Dialect::Css);
    let lines = scan::item_lines(CSS, &sp);
    assert_eq!(lines[0], (1, 1));
    assert_eq!(lines[1], (2, 6), ":root with its leading comment");
    assert_eq!(lines[2], (7, 12), ".btn with the blank line before it");
    let last = *lines.last().unwrap();
    assert_eq!(last.1 as usize, CSS.lines().count());
    // Item heads land on the line of their selector.
    assert_eq!(scan::line_of(CSS, sp.items[1].head), 3);
    assert_eq!(scan::line_of(CSS, sp.items[2].head), 8);
}

#[test]
fn scss_items_contracts_and_if_else_chain() {
    let snap = import(&[("src/b.scss", SCSS), ("src/_tokens.scss", TOKENS_SCSS)]);
    let kinds: Vec<(&str, &str)> = syms(&snap, "src/b.scss")
        .iter()
        .map(|s| (s.kind.as_str(), s.display_name.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("use", "@use \"sass:math\""),
            ("use", "@use \"tokens\" as t"),
            ("variable", "$primary"),
            ("variable", "$gap_size"),
            ("mixin", "@mixin button-variant"),
            ("function", "@function rem"),
            ("rule", "%card-base"),
            ("rule", ".btn"),
            ("rule", ".card"),
            ("if", "@if $primary == red"),
            ("each", "@each $name, $glyph in $icons"),
        ]
    );
    let chain = sym(&snap, "src/b.scss", "@if $primary == red");
    assert!(
        chain
            .body
            .contains("} @else {\n  .warn { color: gray; }\n}\n")
    );
    assert_eq!(sym(&snap, "src/b.scss", "$primary").doc, "Brand colour");
    let mixin = sym(&snap, "src/b.scss", "@mixin button-variant");
    assert!(
        mixin
            .contract
            .surface
            .contains("mixin button-variant($bg, $fg: white)"),
        "{}",
        mixin.contract.surface
    );
    let btn = sym(&snap, "src/b.scss", ".btn");
    for want in ["class .btn", "class .btn--primary", "class .btn__icon"] {
        assert!(
            btn.contract.surface.contains(want),
            "{want}: {}",
            btn.contract.surface
        );
    }
    assert!(
        !btn.contract.surface.contains("no-"),
        "interpolated names stay out"
    );
    assert!(
        sym(&snap, "src/b.scss", "$gap_size")
            .contract
            .surface
            .contains("variable $gap-size")
    );
    assert!(
        sym(&snap, "src/b.scss", "@use \"tokens\" as t")
            .contract
            .surface
            .contains("import tokens as t")
    );
}

#[test]
fn scss_reference_edges() {
    let snap = import(&[("src/b.scss", SCSS), ("src/_tokens.scss", TOKENS_SCSS)]);
    let btn = sym(&snap, "src/b.scss", ".btn");
    let refs = refs_to(&snap, btn);
    for want in [
        "@mixin button-variant",
        "$primary",
        "$gap_size",
        "@function rem",
        "$ink",
    ] {
        assert!(refs.contains(want), "{want}: {refs:?}");
    }
    let card = sym(&snap, "src/b.scss", ".card");
    assert_eq!(refs_to(&snap, card), BTreeSet::from(["%card-base"]));
    let use_tokens = sym(&snap, "src/b.scss", "@use \"tokens\" as t");
    assert_eq!(
        refs_to(&snap, use_tokens),
        BTreeSet::from(["$ink"]),
        "@use -> first symbol of _tokens.scss"
    );
    let mixin = sym(&snap, "src/b.scss", "@mixin button-variant");
    assert!(
        refs_to(&snap, mixin).is_empty(),
        "parameters are local: {:?}",
        mixin.refs
    );
    let each = sym(&snap, "src/b.scss", "@each $name, $glyph in $icons");
    assert!(refs_to(&snap, each).is_empty(), "loop variables are local");
    // Reverse impact: the mixin's users.
    let impacted = CssAdapter.impacted(&snap, &mixin.symbol_id);
    assert!(impacted.contains(&btn.symbol_id));
    assert!(CssAdapter.impacted(&snap, &card.symbol_id).is_empty());
}

#[test]
fn css_reference_edges_var_keyframes_and_fonts() {
    let snap = import(&[("a.css", CSS), ("theme.css", ":root { --ink: #000; }\n")]);
    let btn = sym(&snap, "a.css", ".btn");
    let refs = refs_to(&snap, btn);
    assert!(
        refs.contains(":root") && refs.contains("@keyframes spin"),
        "{refs:?}"
    );
    let import = sym(&snap, "a.css", "@import url(\"theme.css\") layer(theme)");
    assert_eq!(import.refs.len(), 1, "@import -> theme.css");
    let root = sym(&snap, "a.css", ":root");
    for want in [
        "custom-property --color-primary",
        "custom-property --space",
        "= :root",
    ] {
        assert!(
            root.contract.surface.contains(want),
            "{}",
            root.contract.surface
        );
    }
    assert!(
        sym(&snap, "a.css", "@property --angle")
            .contract
            .surface
            .contains("custom-property --angle")
    );
    assert!(
        sym(&snap, "a.css", "@layer base, components")
            .contract
            .surface
            .contains("layer components")
    );
    assert!(
        sym(&snap, "a.css", "@font-face Inter")
            .contract
            .surface
            .contains("font-family Inter")
    );
    let header = sym(&snap, "a.css", "#header, .btn");
    assert!(
        header.contract.surface.contains("id #header")
            && header.contract.surface.contains("class .btn")
    );
}

#[test]
fn less_symbols_and_edges() {
    let snap = import(&[("c.less", LESS)]);
    let kinds: Vec<(&str, &str)> = syms(&snap, "c.less")
        .iter()
        .map(|s| (s.kind.as_str(), s.display_name.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("variable", "@primary"),
            ("variable", "@detached"),
            ("mixin", ".bordered()"),
            ("rule", "#header"),
            ("rule", ".inline"),
            ("rule", ".guard when (@mode = dark)"),
        ]
    );
    let header = sym(&snap, "c.less", "#header");
    let refs = refs_to(&snap, header);
    for want in ["@primary", ".bordered()", ".inline"] {
        assert!(refs.contains(want), "{want}: {refs:?}");
    }
    assert!(
        sym(&snap, "c.less", ".bordered()")
            .contract
            .surface
            .contains("less-mixin .bordered(@width: 2px; @style: solid)")
    );
    assert_eq!(sym(&snap, "c.less", "@primary").doc, "Less variables");
}

#[test]
fn indented_sass_symbols_and_edges() {
    let snap = import(&[("d.sass", SASS)]);
    let kinds: Vec<(&str, &str)> = syms(&snap, "d.sass")
        .iter()
        .map(|s| (s.kind.as_str(), s.display_name.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("variable", "$primary"),
            ("mixin", "@mixin large-text"),
            ("rule", ".page-title"),
            ("rule", ".footer, .aside"),
            ("media", "@media (min-width: 600px)"),
        ]
    );
    let title = sym(&snap, "d.sass", ".page-title");
    assert!(
        title.body.starts_with("\n.page-title\n")
            && title
                .body
                .ends_with("      color: red\n".trim_start_matches("  "))
    );
    let refs = refs_to(&snap, title);
    assert!(
        refs.contains("@mixin large-text") && refs.contains("$primary"),
        "{refs:?}"
    );
    assert_eq!(sym(&snap, "d.sass", ".footer, .aside").doc, "footer");
    let sp = scan::split(SASS, Dialect::Sass);
    assert_eq!(scan::item_lines(SASS, &sp)[2], (7, 12));
}

// ─── Hostile input ──────────────────────────────────────────────────────────────────────────

fn errors(text: &str, d: Dialect) -> Vec<(u32, String)> {
    assert_lossless(text, d);
    scan::split(text, d)
        .errors
        .iter()
        .map(|e| (scan::line_of(text, e.offset), e.message.clone()))
        .collect()
}

fn has(errs: &[(u32, String)], line: u32, needle: &str) -> bool {
    errs.iter().any(|(l, m)| *l == line && m.contains(needle))
}

#[test]
fn hostile_lexical_errors_are_located_and_lossless() {
    let e = errors(
        ".a { color: red; }\n/* never closed\n.b { }\n",
        Dialect::Css,
    );
    assert!(has(&e, 2, "unclosed comment"), "{e:?}");
    let e = errors(".a {\n  content: \"oops;\n}\n", Dialect::Css);
    assert!(has(&e, 2, "unclosed string"), "{e:?}");
    let e = errors(".a {\n  color: red;\n.b { x: y; }\n", Dialect::Css);
    assert!(has(&e, 1, "unclosed block"), "{e:?}");
    let e = errors(".a { x: y; }\n}\n.b { x: y; }\n", Dialect::Css);
    assert!(has(&e, 2, "unexpected `}`"), "{e:?}");
    let e = errors(".a {\n  width: calc(1px + (2px);\n}\n", Dialect::Css);
    assert!(has(&e, 2, "unclosed `(`"), "{e:?}");
    let e = errors(".a { background: url(foo.png;\n}\n", Dialect::Css);
    assert!(has(&e, 1, "unclosed `url(`"), "{e:?}");
    let e = errors("$x: 1\n.a { }\n", Dialect::Scss);
    assert!(e.is_empty() || !has(&e, 1, "unclosed"), "{e:?}");
    let e = errors(".a { x: y; }\n@import \"x\"", Dialect::Css);
    assert!(has(&e, 2, "unterminated statement"), "{e:?}");
    let e = errors(".a { x: #{$y; }\n", Dialect::Scss);
    assert!(
        has(&e, 1, "unclosed block"),
        "the closing brace ended the interpolation: {e:?}"
    );
    // In plain CSS `//` is not a comment, in SCSS it hides the `{`.
    assert!(errors(".a { } // .b {\n", Dialect::Scss).is_empty());
    // `//` inside an unquoted url is not a comment.
    assert!(
        errors(
            ".a { background: url(//cdn.example/x.png); }\n",
            Dialect::Scss
        )
        .is_empty()
    );
}

#[test]
fn hostile_shapes_never_panic() {
    let deep = "{".repeat(100_000);
    assert!(!errors(&deep, Dialect::Css).is_empty());
    let deep_parens = format!(".a {{ x: {}; }}", "(".repeat(50_000));
    assert!(!errors(&deep_parens, Dialect::Scss).is_empty());
    // `&&` nesting doubles selectors per level; `"#{` nests interpolations without end.
    let amps = format!(".a{{{}", "&&{".repeat(60));
    let interps = format!(".a{{b:{}", "\"#{".repeat(50_000));
    for d in [Dialect::Css, Dialect::Scss, Dialect::Less, Dialect::Sass] {
        let _ = crate::model::Facts::of(&amps, d);
        let _ = crate::model::Facts::of(&interps, d);
    }
    let closers = "}".repeat(10_000);
    assert_eq!(scan::split(&closers, Dialect::Less).items.len(), 10_000);
    for text in [
        "",
        "   \n\n",
        "/* only a comment */\n",
        "// line\n",
        "\u{feff}.a{}",
        ".é { content: \"ü\\\n\"; }\r\n.b{}\r\n",
        "\\",
        "@",
        "\"",
        "url(",
        "/*",
        "#{",
        ".a{b:c}}}}{{{",
        "@media screen { .a { color: red; } ",
        ";;;;",
        "a\u{0}b{}",
    ] {
        for d in [Dialect::Css, Dialect::Scss, Dialect::Less, Dialect::Sass] {
            assert_lossless(text, d);
            let _ = crate::model::Facts::of(text, d);
            let _ = crate::check::check(&scan::parse(text, d).nodes, d);
        }
        let _ = CssAdapter.parse_symbol(text);
    }
    // Braces inside a custom property value are value tokens, not a block.
    assert!(
        errors(
            ":root {\n  --tpl: {{value}};\n  --set: { a: b };\n}\n",
            Dialect::Css
        )
        .is_empty()
    );
    let snap = import(&[("w.css", "\n\n")]);
    let all: BTreeSet<SymbolId> = snap.symbols.keys().cloned().collect();
    CssAdapter
        .validate_scoped(&snap, &all)
        .expect("a whitespace-only file validates");
    let snap = import(&[("x.css", "/* only a comment */\n"), ("e.css", "")]);
    assert_eq!(syms(&snap, "x.css")[0].kind, "comment");
    assert!(syms(&snap, "e.css").is_empty());
    assert_eq!(projected(&snap, "e.css"), "");
}

#[test]
fn indented_sass_hostile_input() {
    let e = errors(".a\n  color: red;\n", Dialect::Sass);
    assert!(has(&e, 2, "semicolons are not allowed"), "{e:?}");
    let e = errors(".a {\n  color: red\n", Dialect::Sass);
    assert!(has(&e, 1, "braces are not allowed"), "{e:?}");
    let e = errors(".a\n    color: red\n  margin: 0\n", Dialect::Sass);
    assert!(has(&e, 3, "inconsistent indentation"), "{e:?}");
    let e = errors(".a\n\tcolor: red\n.b\n  margin: 0\n", Dialect::Sass);
    assert!(has(&e, 4, "tabs and spaces"), "{e:?}");
    let e = errors(".a\n  content: \"x\n", Dialect::Sass);
    assert!(has(&e, 2, "unclosed string"), "{e:?}");
    let e = errors(".a\n  width: calc(1px +\n", Dialect::Sass);
    assert!(has(&e, 2, "unclosed `(`"), "{e:?}");
    assert!(errors("$map: (a: 1,\n  b: 2)\n.x\n  y: z\n", Dialect::Sass).is_empty());
    // Dedenting back to an existing sibling level is consistent.
    let ok = ".m\n  top: 0\n    nested: 1\n\n    &:hover\n      a: b\n\n    &:focus\n      c: d\n";
    assert!(
        errors(ok, Dialect::Sass).is_empty(),
        "{:?}",
        errors(ok, Dialect::Sass)
    );
}

// ─── Validation ─────────────────────────────────────────────────────────────────────────────

fn first(r: Result<(), Vec<Diagnostic>>) -> Diagnostic {
    r.unwrap_err().into_iter().next().unwrap()
}

#[test]
fn validation_rejects_syntax_errors_at_symbol_and_line() {
    let snap = import(&[("a.css", CSS)]);
    let btn = sym(&snap, "a.css", ".btn").symbol_id.clone();
    let d = first(edit("a.css", CSS, ".btn", "padding: calc", "padding calc"));
    assert_eq!((d.symbol_id.as_str(), d.line), (btn.as_str(), 4), "{d:?}");
    assert!(
        d.message.contains("expected `property: value`") && d.message.contains("`a.css:10`"),
        "{d:?}"
    );
    let d = first(edit(
        "a.css",
        CSS,
        ".btn",
        "linear infinite;\n}",
        "linear infinite;\n",
    ));
    assert!(d.message.contains("unclosed block"), "{d:?}");
    let d = first(edit(
        "a.css",
        CSS,
        ".btn",
        "var(--color-primary)",
        "\"var(--color-primary)",
    ));
    assert!(
        d.message.contains("unclosed string") && d.line == 3,
        "{d:?}"
    );
    let d = first(edit(
        "a.css",
        CSS,
        ".btn",
        "} /* trailing */",
        "} /* trailing",
    ));
    assert!(d.message.contains("unclosed comment"), "{d:?}");
    let d = first(edit(
        "a.css",
        CSS,
        ".btn",
        "color: var(--color-primary);",
        "color: ;",
    ));
    assert!(
        d.message.contains("property `color` has no value") && d.line == 3,
        "{d:?}"
    );
    let d = first(edit("a.css", CSS, ".btn", "} /* trailing */\n", "}\n}\n"));
    assert!(d.message.contains("unexpected `}`"), "{d:?}");
    let d = first(edit(
        "a.css",
        CSS,
        ".btn",
        "} /* trailing */\n",
        "}\n.extra { x: y; }\n",
    ));
    assert!(
        d.message.contains("more than one top-level item") && d.line == 7,
        "{d:?}"
    );
    let d = first(edit(
        "a.css",
        CSS,
        "@keyframes spin",
        "from {",
        "color: red; from {",
    ));
    assert!(
        d.message
            .contains("not allowed directly inside `@keyframes`"),
        "{d:?}"
    );
    let d = first(edit("a.css", CSS, "@keyframes spin", "to {", "sideways {"));
    assert!(d.message.contains("invalid keyframe selector"), "{d:?}");
    let d = first(edit(
        "a.css",
        CSS,
        "@layer base, components",
        "@layer base, components;",
        "@media screen;",
    ));
    assert!(d.message.contains("`@media` needs a `{ }` block"), "{d:?}");
    let d = first(edit("a.css", CSS, ".btn (2)", ".btn {", "{"));
    assert!(d.message.contains("without a selector"), "{d:?}");
    let d = first(edit("a.css", CSS, ".btn (2)", ".btn {", "@media print {"));
    assert!(d.message.contains("body is now a `media`"), "{d:?}");
    // Valid edits pass, including nested CSS and comment changes.
    edit(
        "a.css",
        CSS,
        ".btn",
        "color: var(--color-primary);",
        "color: blue; &:hover { color: red; }",
    )
    .unwrap();
    edit(
        "a.css",
        CSS,
        ":root",
        "/* Design tokens */",
        "/* Tokens, edited */",
    )
    .unwrap();
}

#[test]
fn validation_scss_less_and_sass_grammar() {
    let d = first(edit(
        "b.scss",
        SCSS,
        "$primary",
        "$primary: #0af !default;",
        "$primary #0af;",
    ));
    assert!(d.message.contains("expected `$name: value`"), "{d:?}");
    let d = first(edit(
        "b.scss",
        SCSS,
        ".btn",
        "padding: rem(12px) $gap-size;",
        "padding: rem(12px $gap-size;",
    ));
    assert!(d.message.contains("unclosed `(`") && d.line == 4, "{d:?}");
    let d = first(edit(
        "b.scss",
        SCSS,
        "@mixin button-variant",
        "@mixin button-variant($bg, $fg: white) {",
        "@mixin {",
    ));
    assert!(d.message.contains("`@mixin` needs a name"), "{d:?}");
    let d = first(edit(
        "b.scss",
        SCSS,
        "@use \"sass:math\"",
        "@use \"sass:math\";",
        "@use \"sass:math\" { }",
    ));
    assert!(d.message.contains("`@use` is a statement"), "{d:?}");
    edit(
        "b.scss",
        SCSS,
        ".btn",
        "&__icon { width: 1em; }",
        "&__icon { width: 2em; }",
    )
    .unwrap();
    let d = first(edit(
        "c.less",
        LESS,
        "#header",
        "color: @primary;",
        "color @primary;",
    ));
    assert!(d.message.contains("expected `property: value`"), "{d:?}");
    edit(
        "c.less",
        LESS,
        "#header",
        ".bordered(4px);",
        ".bordered(8px);",
    )
    .unwrap();
    let d = first(edit(
        "d.sass",
        SASS,
        ".page-title",
        "color: $primary",
        "color: $primary;",
    ));
    assert!(
        d.message.contains("semicolons are not allowed") && d.line == 4,
        "{d:?}"
    );
    let d = first(edit(
        "d.sass",
        SASS,
        ".page-title",
        "  &:hover\n    color: red\n",
        "  &:hover\n",
    ));
    assert!(
        d.message
            .contains("expected `property: value`, found `&:hover`"),
        "{d:?}"
    );
    let d = first(edit(
        "d.sass",
        SASS,
        "$primary",
        "$primary: #0af\n",
        "$primary: #0af",
    ));
    assert!(d.message.contains("must end with a newline"), "{d:?}");
}

#[test]
fn final_statement_without_semicolon_and_module_assignments_are_valid() {
    for (path, text) in [
        (
            "m.scss",
            "@use \"sass:string\";\n$codes: (\n  a: string.unquote(\"\\\"\\\\\"),\n)\n",
        ),
        ("n.scss", "@use \"x\";\n.a {\n  x.$depth: 2;\n}\n"),
        ("i.css", ".a { b: c; }\n@import \"x.css\""),
    ] {
        let snap = import(&[(path, text)]);
        assert_eq!(projected(&snap, path), text);
        let all: BTreeSet<SymbolId> = snap.symbols.keys().cloned().collect();
        CssAdapter.validate_scoped(&snap, &all).unwrap();
    }
    // ... but not in the middle of a file.
    let d = first(edit(
        "i.css",
        ".a { b: c; }\n@import \"x.css\";\n.z { }\n",
        "@import \"x.css\"",
        "\";",
        "\"",
    ));
    assert!(d.message.contains("unterminated statement"), "{d:?}");
}

#[test]
fn structure_check_catches_merging_bodies() {
    // A trailing `//` comment without a newline would swallow the next item.
    let text = "$a: 1;\n.b { c: d; }\n";
    let snap = import(&[("x.scss", text)]);
    let mut sv = sym(&snap, "x.scss", "$a").clone();
    sv.body = "$a: 1; // note".into();
    sv.rehash();
    let id = sv.symbol_id.clone();
    let mut overlay = snap.clone();
    overlay.symbols.insert(id.clone(), sv);
    let d = first(CssAdapter.validate_scoped(&overlay, &BTreeSet::from([id.clone()])));
    assert!(
        d.message.contains("no longer re-imports") && d.symbol_id == id,
        "{d:?}"
    );
}

// ─── parse_symbol / compat / projection / paths ─────────────────────────────────────────────

#[test]
fn parse_symbol_reports_kind_display_and_errors() {
    let p = CssAdapter
        .parse_symbol("/* doc */\n.card {\n  color: red;\n}\n")
        .unwrap();
    assert!(p.ok);
    assert_eq!(p.kind.as_deref(), Some("rule"));
    assert_eq!(p.display_name.as_deref(), Some(".card"));
    assert_eq!(p.doc.as_deref(), Some("doc"));
    assert!(p.contract.unwrap().surface.contains("class .card"));
    let p = CssAdapter.parse_symbol("=mixin-x\n  color: red\n").unwrap();
    assert_eq!(p.kind.as_deref(), Some("mixin"), "indented Sass guessed");
    let p = CssAdapter.parse_symbol(".a {\n  color: red;\n").unwrap();
    assert!(!p.ok);
    assert_eq!(p.syntax_error.unwrap().line, 1);
    let p = CssAdapter.parse_symbol(".a { }\n.b { }\n").unwrap();
    assert!(!p.ok && p.syntax_error.unwrap().line == 2);
    let p = CssAdapter.parse_symbol(".a {\n  color red;\n}\n").unwrap();
    assert!(!p.ok && p.syntax_error.unwrap().line == 2);
    assert!(!CssAdapter.parse_symbol("  \n").unwrap().ok);
}

#[test]
fn compat_and_language_routing() {
    let a = Contract::new(LANGUAGE, "= .a\nclass .a");
    let b = Contract::new(LANGUAGE, "= .a\nclass .a\nclass .a--x");
    assert_eq!(
        CssAdapter.classify_compat(&a, &a.clone()),
        CompatClass::Identical
    );
    assert_eq!(CssAdapter.classify_compat(&a, &b), CompatClass::Compatible);
    assert_eq!(CssAdapter.classify_compat(&b, &a), CompatClass::Breaking);
    for p in ["a.css", "x/_b.SCSS", "c.less", "d.sass"] {
        assert_eq!(
            CssAdapter.language_for_path(p).as_deref(),
            Some(LANGUAGE),
            "{p}"
        );
    }
    for p in ["a.cssx", "README.md", ".css", "style"] {
        assert_eq!(CssAdapter.language_for_path(p), None, "{p}");
    }
}

#[test]
fn projection_maps_and_header_lines() {
    let mut snap = import(&[("a.css", ".a { b: c; }\n.d { e: f; }\n")]);
    let cid = cid_of(&snap, "a.css");
    let p = CssAdapter.project_container(&snap, &cid).unwrap();
    let map = &p.maps["a.css"];
    assert_eq!(map.len(), 2);
    assert_eq!(
        (map[0].start_byte, map[0].end_byte, map[1].end_byte),
        (0, 13, 26)
    );
    snap.containers.get_mut(&cid).unwrap().external_imports = vec!["@charset \"UTF-8\";".into()];
    let text = projected(&snap, "a.css");
    assert!(text.starts_with("@charset \"UTF-8\";\n.a {"));
}

#[test]
fn derived_writes_relink_dependents_of_a_renamed_keyframes() {
    let text = "@keyframes spin { to { transform: rotate(1turn); } }\n.a { animation: spin 1s; }\n";
    let snap = import(&[("a.css", text)]);
    let kf = sym(&snap, "a.css", "@keyframes spin").clone();
    let user = sym(&snap, "a.css", ".a").clone();
    assert!(user.refs.iter().any(|e| e.to == kf.symbol_id));
    let mut renamed = kf.clone();
    renamed.body = renamed.body.replace("spin", "rotate");
    let (refs, contract) = CssAdapter.analyze_symbol(&snap, &renamed).unwrap();
    renamed.refs = refs;
    renamed.contract = contract;
    renamed.rehash();
    let writes = std::collections::BTreeMap::from([(renamed.symbol_id.clone(), renamed)]);
    let derived = CssAdapter.compute_derived_writes(&snap, &writes);
    let next = &derived[&user.symbol_id];
    assert!(
        next.refs.iter().all(|e| e.to != kf.symbol_id),
        "{:?}",
        next.refs
    );
    assert!(
        CssAdapter
            .impacted(&snap, &kf.symbol_id)
            .contains(&user.symbol_id)
    );
    let seeds = CssAdapter.analysis_seed_patterns(&user);
    assert!(seeds.contains(&"spin".to_string()), "{seeds:?}");
}

#[test]
fn container_ids_do_not_depend_on_import_batch() {
    let shared_prefix = "x".repeat(110);
    let deep_a = format!("{shared_prefix}/a.css");
    let deep_b = format!("{shared_prefix}/b.css");
    let paths = ["a/b.css", "a_b.css", "A_B.css", &deep_a, &deep_b];
    let files = paths.map(|path| (path, ".rule {}\n"));

    let full = import(&files);
    assert_eq!(full.containers.len(), files.len());
    for file in files {
        let partial = import(&[file]);
        assert_eq!(
            cid_of(&full, file.0),
            cid_of(&partial, file.0),
            "{}",
            file.0
        );
        assert_eq!(
            syms(&full, file.0)[0].symbol_id,
            syms(&partial, file.0)[0].symbol_id
        );
    }
}

#[test]
fn standalone_import_files_honours_git_excludes_like_import_repo() {
    let root = std::env::temp_dir().join(format!("sace-css-ignore-parity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for dir in ["styles", "sub", "tmp", "node_modules/pkg"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let git = sace_host::command("git")
        .args(["init", "-q"])
        .current_dir(&root)
        .status();
    assert!(git.unwrap().success());
    let files = [
        "main.css",
        "styles/keep.scss",
        "styles/drop.scss",
        "sub/hidden.less",
        "sub/shown.less",
        "excluded.css",
        "tmp/t.css",
        "node_modules/pkg/r.css",
    ];
    for file in files {
        std::fs::write(root.join(file), ".a { color: red; }\n").unwrap();
    }
    std::fs::write(
        root.join(".gitignore"),
        "styles/*.scss\n!styles/keep.scss\ntmp/\n",
    )
    .unwrap();
    std::fs::write(root.join("sub/.gitignore"), "hidden.less\n").unwrap();
    std::fs::write(root.join(".git/info/exclude"), "excluded.css\n").unwrap();
    let repo = root.to_str().unwrap();
    let paths = |snap: &Snapshot| -> BTreeSet<String> {
        snap.containers
            .values()
            .map(|container| container.path_meta.clone())
            .collect()
    };
    let expected: BTreeSet<String> = ["main.css", "styles/keep.scss", "sub/shown.less"]
        .map(String::from)
        .into();
    let requested: Vec<String> = files.map(String::from).into();
    assert_eq!(paths(&CssAdapter.import_repo(repo).unwrap()), expected);
    assert_eq!(
        paths(&CssAdapter.import_files(repo, &requested).unwrap()),
        expected
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn import_is_identical_across_worker_counts() {
    // Give each test process its own environment.
    const CHILD: &str = "SACE_IMPORT_DETERMINISM_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let mut files = vec![("_tokens.scss".into(), TOKENS_SCSS.into())];
        files.extend((0..11).map(|i| (format!("page-{i:02}.scss"), SCSS.into())));
        let snapshot = CssAdapter.import_texts(&files);
        assert_eq!(snapshot.containers.len(), 12);
        println!("snapshot: {snapshot:?}");
        return;
    }
    let run = |jobs: &str| {
        let output = sace_host::command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::import_is_identical_across_worker_counts",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("SACE_IMPORT_JOBS", jobs)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .find(|line| line.starts_with("snapshot: "))
            .unwrap()
            .to_owned()
    };
    assert_eq!(run("1"), run("4"));
}

#[test]
fn css_modules_composition_is_scoped_to_its_source_file() {
    let source = ":global(.reset) { margin: 0; }\n:local { .local { color: red; } }\n:local(.state):hover { color: blue; }\n.button { composes: local; composes: foo bar from './base.module.css'; }\n";
    let snap = import(&[
        ("button.module.css", source),
        ("base.module.css", ".first {} .foo {} .bar {}"),
        ("other.module.css", ".foo {} .local {}"),
    ]);
    assert_eq!(projected(&snap, "button.module.css"), source);
    assert_eq!(
        CssAdapter.validate_scoped(&snap, &snap.symbols.keys().cloned().collect()),
        Ok(())
    );
    let button = sym(&snap, "button.module.css", ".button");
    assert_eq!(
        button
            .refs
            .iter()
            .map(|edge| (edge.kind.clone(), edge.to.as_str()))
            .collect::<BTreeSet<_>>(),
        [
            sym(&snap, "button.module.css", ":local"),
            sym(&snap, "base.module.css", ".foo"),
            sym(&snap, "base.module.css", ".bar")
        ]
        .into_iter()
        .map(|target| (EdgeKind::References, target.symbol_id.as_str()))
        .collect()
    );
}

#[test]
fn modern_css_and_tailwind_round_trip_without_diagnostics() {
    let source = r#"@theme { --color-primary: red; }
@utility content-auto { content-visibility: auto; }
@variant dark { .panel { color: white; } }
@custom-variant dark (&:where(.dark, .dark *));
@custom-variant wide { @media (width > 80rem) { @slot; } }
@source "./src";
@reference "./base.css";
@plugin "@tailwindcss/typography";
@config "./tailwind.config.js";
.parent {
  @apply p-2;
  & .child { margin-inline-start: 1rem; field-sizing: content; }
  &:hover { text-wrap: balance; }
  .child {
    position-anchor: --target;
    animation-timeline: scroll();
    view-transition-name: child;
    scrollbar-width: thin;
    interpolate-size: allow-keywords;
    overlay: auto;
  }
  @media (width > 40rem) { padding: 2rem; }
  @supports (display: grid) { display: grid; }
  @container (width > 10rem) { color: red; }
  @scope (.title) { & { color: green; } }
  @starting-style { opacity: 0; }
}
[popover]:popover-open { opacity: 1; }
svg { fill: red; stroke: blue; stop-color: red; vector-effect: non-scaling-stroke; }
"#;
    assert_stylesheet_clean("modern.css", source);
}

fn assert_stylesheet_clean(path: &str, source: &str) {
    let snap = import(&[(path, source)]);
    let ids = snap.symbols.keys().cloned().collect();
    assert_eq!(projected(&snap, path), source);
    assert_eq!(CssAdapter.validate_scoped(&snap, &ids), Ok(()));
    assert_eq!(CssAdapter.advisories_scoped(&snap, &ids), []);
}

#[test]
fn sass_namespaces_link_to_the_exported_members_in_both_dialects() {
    let partial = "$first: 1;\n$ink: black;\n@mixin button-variant($ink) { color: $ink; }\n@function rem($n) { @return $n * 1rem; }\n@function min($n) { @return $n; }\n";
    for (path, source) in [
        (
            "app.scss",
            "@use 'tokens' as local_tokens;\n.button { $ink: red; color: local_tokens.$ink; @include local_tokens.button-variant(blue); width: local_tokens.rem(2); height: local_tokens.min(1px); }\n",
        ),
        (
            "app.sass",
            "@use 'tokens'\n.button\n  $ink: red\n  color: tokens.$ink\n  @include tokens.button-variant(blue)\n  width: tokens.rem(2)\n  height: tokens.min(1px)\n",
        ),
    ] {
        let snap = import(&[
            (path, source),
            ("_tokens.scss", partial),
            ("other.scss", partial),
        ]);
        assert_eq!(projected(&snap, path), source);
        let ids = snap.symbols.keys().cloned().collect();
        assert_eq!(CssAdapter.validate_scoped(&snap, &ids), Ok(()));
        assert_eq!(CssAdapter.advisories_scoped(&snap, &ids), []);
        let button = sym(&snap, path, ".button");
        let targets = [
            "$ink",
            "@mixin button-variant",
            "@function rem",
            "@function min",
        ];
        let expected = targets.map(|name| sym(&snap, "_tokens.scss", name).symbol_id.as_str());
        assert_eq!(
            button
                .refs
                .iter()
                .map(|edge| edge.to.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(expected)
        );
    }
    let snap = import(&[
        (
            "app.scss",
            "@use 'tokens' as t; .button { color: t.$missing; }",
        ),
        ("_tokens.scss", partial),
    ]);
    assert_eq!(
        refs_to(&snap, sym(&snap, "app.scss", ".button")),
        BTreeSet::from(["$first"])
    );
}

#[test]
fn mdn_advisories_are_scoped_nonfatal_and_located() {
    let snap = import(&[(
        "mixed.css",
        "/* header */\n.ok { image-orientation: from-image; word-wrap: break-word; }\n         .warn {\n backgroud-color: red;\n clip: auto;\n @unknown-demo;\n }\n         .outside { another-typo: 0; }",
    )]);
    let warning = sym(&snap, "mixed.css", ".warn");
    let ids = BTreeSet::from([warning.symbol_id.clone()]);
    assert_eq!(CssAdapter.validate_scoped(&snap, &ids), Ok(()));
    let findings = CssAdapter.advisories_scoped(&snap, &ids);
    assert_eq!(findings.len(), 3, "{findings:?}");
    assert_eq!(
        findings
            .iter()
            .map(|item| (item.code.as_str(), item.suggestion.as_deref()))
            .collect::<Vec<_>>(),
        [
            ("css/unknown-property", Some("background-color")),
            ("css/deprecated-property", None),
            ("css/unknown-at-rule", None)
        ]
    );
    for (finding, needle) in findings
        .iter()
        .zip(["backgroud-color", "clip", "@unknown-demo"])
    {
        assert_eq!(finding.symbol_id, warning.symbol_id);
        assert_eq!(finding.container_path, "mixed.css");
        assert_eq!(
            finding.line,
            scan::line_of(&warning.body, warning.body.find(needle).unwrap())
        );
    }
    assert_eq!(
        CssAdapter.advisories_scoped(
            &snap,
            &BTreeSet::from([sym(&snap, "mixed.css", ".ok").symbol_id.clone()])
        ),
        []
    );
}

#[test]
fn mdn_advisories_accept_descriptors_and_dialect_extensions() {
    assert_stylesheet_clean(
        "dialect.module.css",
        r#"
@FONT-FACE { font-family: test; src: url("test.woff2"); font-display: swap;
  unicode-range: U+000-5FF; font-stretch: 20% 80%; }
@property --angle { syntax: "<angle>"; inherits: false; initial-value: 0deg; }
@counter-style test { system: cyclic; symbols: x; suffix: "."; prefix: "("; fallback: decimal;
  pad: 1 "0"; range: 0 1; speak-as: auto; additive-symbols: 1 x; negative: "-"; }
@page { size: A4; marks: crop; @top-center { content: "Title"; } }
@position-try --right { left: anchor(right); }
@view-transition { navigation: auto; }
@font-feature-values test { @styleset { custom-name: 1; } }
@-webkit-keyframes spin { to { transform: rotate(1turn); } }
@-moz-document url-prefix() { :global(.reset) { color: red; } }
:local(.parent) { composes: foo from global; --custom-prop: 0; -webkit-mask-image: none; }
"#,
    );
    assert_stylesheet_clean(
        "dialect.scss",
        "$name: color;\n.x { #{$name}: red; font: { size: 1rem; } }\n@#{$name} { .x { color: red; } }\n",
    );
    assert_stylesheet_clean(
        "dialect.less",
        "@name: color;\n.x { @{name}: red; border-@{name}: red; }\n@{name} { color: red; }\n",
    );
    assert_stylesheet_clean(
        "dialect.sass",
        "$name: color\n.x\n  #{$name}: red\n  &:hover\n    background-color: blue\n",
    );
}

#[test]
fn malformed_dialects_round_trip_and_keep_errors_in_validation() {
    for (path, source) in [
        ("bad.css", ".x { backgroud-color: red; color: 'oops"),
        ("bad.scss", ".x { border-#{foo: 1;"),
        ("bad.sass", ".x\n  color:\n  /* unclosed"),
        ("bad.less", ".x { @{name}: ;"),
    ] {
        let snap = import(&[(path, source)]);
        let ids = snap.symbols.keys().cloned().collect();
        assert_eq!(projected(&snap, path), source);
        assert!(CssAdapter.validate_scoped(&snap, &ids).is_err(), "{path}");
        assert_eq!(CssAdapter.advisories_scoped(&snap, &ids), [], "{path}");
    }
}

#[test]
fn indexed_relink_adds_and_retires_native_links_in_untouched_stylesheets() {
    use sace_engine::{IndexedImport, MemoryStore, ObjectStore};
    use std::collections::BTreeMap;
    use std::path::Path;

    const USES_THEME: &str = "@use \"theme\";\n.consumer { color: var(--brand); }\n";
    const THEME: &str = ":root { --brand: red; }\n";
    let consumer = "style/consumer.scss";
    let provider = "style/_theme.scss";
    let missing = import(&[(consumer, USES_THEME)]);
    let resolved = import(&[(consumer, USES_THEME), (provider, THEME)]);

    for (before, after, adding) in [(&missing, &resolved, true), (&resolved, &missing, false)] {
        let mut store = MemoryStore::new();
        let base_snapshot = store.put_snapshot(before.clone()).unwrap();
        let paths = BTreeSet::from([provider.to_string()]);
        let empty_paths = BTreeSet::new();
        let replaced = if adding {
            BTreeSet::new()
        } else {
            BTreeSet::from([cid_of(before, provider)])
        };
        let aliases = BTreeMap::new();
        let target_path_exists: sace_engine::PinnedSourceLookup =
            std::sync::Arc::new(|_: &str| true);
        let input = IndexedImport {
            store: &store,
            base_snapshot: &base_snapshot,
            baseline: &|| Err("indexed link tried to read the source tree".into()),
            target_root: Path::new(""),
            target_path_exists: &target_path_exists,
            before_source: "before",
            target_source: "after",
            changed_paths: if adding { &paths } else { &empty_paths },
            removed_paths: if adding { &empty_paths } else { &paths },
            replaced_container_ids: &replaced,
            aliases: &aliases,
            excluded_bridge_languages: &BTreeSet::new(),
            trace: None,
        };
        let mut partial = if adding {
            import(&[(provider, THEME)])
        } else {
            Snapshot::default()
        };
        if adding {
            let staged = partial.clone();
            {
                let _ceiling = sace_host::sync_memory::scope_batch_limit(|| 1);
                assert!(
                    CssAdapter
                        .reconcile_indexed_import(&input, &mut partial)
                        .unwrap()
                        .is_none()
                );
            }
            assert_eq!(partial, staged);
        }
        assert!(
            CssAdapter
                .reconcile_indexed_import(&input, &mut partial)
                .unwrap()
                .is_some()
        );
        assert!(
            partial
                .containers
                .values()
                .all(|ctr| ctr.path_meta == provider)
        );

        let consumer_id = cid_of(before, consumer);
        let changed: Vec<_> = partial
            .symbols
            .values()
            .filter(|sv| sv.container_id == consumer_id)
            .collect();
        assert_eq!(changed.len(), 2);
        for symbol in changed {
            assert_eq!(*symbol, after.symbols[symbol.symbol_id.as_str()]);
        }
    }
}
