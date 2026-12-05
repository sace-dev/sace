use crate::{Checker, Dialect, Facts, HtmlAdapter, Partition};
use sace_engine::LanguageAdapter;
use sace_model::{EdgeKind, Snapshot};
use std::collections::BTreeSet;

fn snapshot(path: &str, text: &str) -> Snapshot {
    let (container, symbols) = HtmlAdapter::build_file(path, text, "fixture");
    let mut snapshot = Snapshot::from_maps(
        symbols
            .into_iter()
            .map(|symbol| (symbol.symbol_id.clone(), symbol))
            .collect(),
        [(container.container_id.clone(), container)]
            .into_iter()
            .collect(),
    );
    HtmlAdapter::relink(&mut snapshot, None);
    snapshot
}

fn all_ids(snapshot: &Snapshot) -> BTreeSet<String> {
    snapshot.symbols.keys().cloned().collect()
}

#[test]
fn id_reference_edges_and_advisories_are_scoped() {
    let text = concat!(
        "<!doctype html><html><body>\n",
        "<label for='name' aria-labelledby='heading detail'>Name</label>\n",
        "<section id='name'></section><h1 id='heading'>Heading</h1><p id='detail'>Detail</p>\n",
        "<button popovertarget='panel'>Open</button><div id='panel' popover></div>\n",
        "<bogus role='invalid button' aria-lable='typo' aria-controls='missing'></bogus>\n",
        "<figure><img src='example.png'></figure></body></html>",
    );
    let snapshot = snapshot("index.html", text);
    let checked: BTreeSet<_> = snapshot.symbols.keys().cloned().collect();
    let adapter = HtmlAdapter;
    assert_eq!(adapter.validate_scoped(&snapshot, &checked), Ok(()));
    let actual: BTreeSet<_> = adapter
        .advisories_scoped(&snapshot, &checked)
        .into_iter()
        .map(|a| a.code)
        .collect();
    let expected = [
        "dangling-id-ref",
        "unknown-aria-role",
        "unknown-aria-attr",
        "unknown-element",
        "missing-img-alt",
    ]
    .map(|rule| format!("html/{rule}"))
    .into_iter()
    .collect();
    assert_eq!(actual, expected);
    for (from, to) in [
        ("label", vec!["h1#heading", "p#detail", "section#name"]),
        ("button", vec!["div#panel"]),
    ] {
        let symbol = snapshot
            .symbols
            .values()
            .find(|s| s.display_name == from)
            .expect("source symbol");
        let targets: BTreeSet<_> = symbol
            .refs
            .iter()
            .filter(|e| e.kind == EdgeKind::References)
            .map(|e| snapshot.symbols[&e.to].display_name.as_str())
            .collect();
        assert_eq!(targets, to.into_iter().collect());
    }
    assert!(
        adapter
            .advisories_scoped(&snapshot, &BTreeSet::new())
            .is_empty()
    );
}

#[test]
fn foreign_namespaces_and_dynamic_advisory_exemptions() {
    let text = concat!(
        "<div><svg><path d='M0 0' /><rect /></svg><math><mspace /></math>",
        "<my-widget /><MyComponent></MyComponent><img [alt]='name'><img [attr.alt]='name'>",
        "<img aria-hidden='true'><img role='presentation'><img alt=''>",
        "<div role='{{ role }}' [attr.aria-label]='name' aria-labelledby='{{ prefix }}-label'></div>",
        "<div [attr.id]='generated' aria-describedby='generated-help'></div></div>",
    );
    let snapshot = snapshot("app.component.html", text);
    let checked = snapshot.symbols.keys().cloned().collect();
    assert_eq!(HtmlAdapter.validate_scoped(&snapshot, &checked), Ok(()));
    assert!(
        HtmlAdapter
            .advisories_scoped(&snapshot, &checked)
            .is_empty()
    );
    assert!(!Checker::check("<div><br></br></div>", Dialect::Html).is_empty());
    assert!(!Checker::check("<div/>", Dialect::Html).is_empty());
    assert!(Checker::check("@if($show)<x-card />@endif", Dialect::Blade).is_empty());
}

#[test]
fn angular_template_delimiters_and_member_edges() {
    let text = r#"
@let local = title();
@if (ready) {
  <form [config]="{ ...cardDefaults, disabled: isReadOnly }">
    <input [field]="userForm.name" [(value)]="query">
    <button (click)="() => save()" (keyup)="/foo/gi.test(query)" [project]="(x) => x.id">{{ local }}</button>
  </form>
} @else if (pending) { <p>Wait</p> } @else { <p>No</p> }
@for (row of rows; track row.id) { <p>{{ row.name }}</p> } @empty { <p>Empty</p> }
@switch (mode) {
  @case ('a') <!-- fallback --> @case ('b') { <div appHighlight>{{ label | myPipe }}</div> }
  @defaultNever;
}
@switch (mode) { @case ('a') {} @default never; }
@defer (hydrate on viewport; hydrate when visible) { <app-card /> }
@placeholder (minimum 1s) { <p>Placeholder</p> }
@loading (after 10ms) { <p>Loading</p> }
@error { <p>Error</p> }
<p>{{ value instanceof Type && 'key' in config ? typeof value : void (base ** power) }}</p>
<p>{{ format`literal ${count}` }} {{ /[}]/gi.test(value) }}</p>
"#;
    let issues = Checker::check(text, Dialect::Html);
    assert!(issues.is_empty(), "{issues:?}");
    let facts = Facts::of(text, Dialect::Html);
    for member in [
        "title",
        "isReadOnly",
        "cardDefaults",
        "userForm",
        "query",
        "save",
        "ready",
        "pending",
        "rows",
        "mode",
        "label",
        "visible",
        "value",
        "Type",
        "config",
        "base",
        "power",
        "format",
        "count",
    ] {
        assert!(
            facts.ng_members.contains(member),
            "{member}: {:?}",
            facts.ng_members
        );
    }
    for excluded in [
        "x",
        "id",
        "local",
        "row",
        "hydrate",
        "viewport",
        "instanceof",
        "in",
        "typeof",
        "void",
        "gi",
        "test",
        "literal",
    ] {
        assert!(
            !facts.ng_members.contains(excluded),
            "{excluded}: {:?}",
            facts.ng_members
        );
    }
    assert!(facts.ng_directives_and_pipes.contains("[apphighlight]"));
    assert!(facts.ng_directives_and_pipes.contains("|myPipe"));
    assert!(!Checker::check("@if (ready) { <p>Hello</p>", Dialect::Html).is_empty());
    assert!(!Checker::check("@if (ready)", Dialect::Html).is_empty());
    assert!(!Checker::check("@switch (mode) { @case ('a') }", Dialect::Html).is_empty());
    let snapshot = snapshot("view.component.html", text);
    let checked = snapshot.symbols.keys().cloned().collect();
    assert_eq!(HtmlAdapter.validate_scoped(&snapshot, &checked), Ok(()));
    assert!(
        !snapshot
            .symbols
            .values()
            .any(|symbol| symbol.refs.iter().any(|edge| edge.to.ends_with(":local")))
    );
    for (cut, _) in text.char_indices() {
        let prefix = &text[..cut];
        let partition = Partition::new(prefix, Dialect::Html);
        let projected: String = partition
            .parts
            .iter()
            .map(|part| &prefix[part.start..part.end])
            .collect();
        assert_eq!(projected, prefix);
        let _ = Checker::check(prefix, Dialect::Html);
    }
}

#[test]
fn renaming_an_id_relinks_its_callers_and_resolves_new_references() {
    let snapshot = snapshot(
        "form.html",
        "<label for='before'>Old</label><label for='after'>New</label><section id='before'></section>",
    );
    let target = snapshot
        .symbols
        .values()
        .find(|s| s.display_name == "section#before")
        .expect("target");
    let old_label = snapshot
        .symbols
        .values()
        .find(|s| s.display_name == "label")
        .expect("old caller");
    let new_label = snapshot
        .symbols
        .values()
        .find(|s| s.display_name == "label:2")
        .expect("new caller");
    assert_eq!(
        HtmlAdapter.impacted(&snapshot, &target.symbol_id),
        BTreeSet::from([old_label.symbol_id.clone()])
    );
    let mut next = target.clone();
    next.body = next.body.replace("before", "after");
    let derived = HtmlAdapter.compute_derived_writes(
        &snapshot,
        &[(next.symbol_id.clone(), next)].into_iter().collect(),
    );
    assert!(
        derived[&old_label.symbol_id]
            .refs
            .iter()
            .any(|edge| edge.kind == EdgeKind::Unresolved && edge.to.ends_with(":before"))
    );
    assert!(
        derived[&new_label.symbol_id]
            .refs
            .iter()
            .any(|edge| edge.kind == EdgeKind::References && edge.to == target.symbol_id)
    );
}

#[test]
fn angular_case_fallthrough_into_default_is_valid_but_default_never_is_rejected() {
    let direct = "@switch (status) { @case ('pending') @default { <p>Other</p> } }";
    let direct_snap = snapshot("app.component.html", direct);
    assert_eq!(
        HtmlAdapter.validate_scoped(&direct_snap, &all_ids(&direct_snap)),
        Ok(())
    );

    let commented =
        "@switch (status) { @case ('pending') <!-- fallback --> @default { <p>Other</p> } }";
    let commented_snap = snapshot("app.component.html", commented);
    assert_eq!(
        HtmlAdapter.validate_scoped(&commented_snap, &all_ids(&commented_snap)),
        Ok(())
    );

    let invalid = "@switch (status) { @case ('pending') @defaultNever; }";
    let invalid_snap = snapshot("app.component.html", invalid);
    assert!(
        HtmlAdapter
            .validate_scoped(&invalid_snap, &all_ids(&invalid_snap))
            .is_err(),
        "fallthrough into @defaultNever; must remain a hard validation error"
    );

    let invalid_commented = "@switch (status) { @case ('pending') <!-- bad --> @default never; }";
    let invalid_commented_snap = snapshot("app.component.html", invalid_commented);
    assert!(
        HtmlAdapter
            .validate_scoped(&invalid_commented_snap, &all_ids(&invalid_commented_snap))
            .is_err(),
        "commented fallthrough into @default never; must remain a hard validation error"
    );
}
