//! `CommitEngine` integration tests for the HTML / SVG / Blade adapter: lossless import,
//! cross-container edges, concurrent edits of separate sections / SVG groups / Blade
//! `@section`s, validation rejections with exact symbol + line, reverse impact through SVG
//! `<use>` references, `create_symbol` of a new block and hostile inputs.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design"
)]

use sace_adapter_html::{HtmlAdapter, LANGUAGE, PartKind};
use sace_engine::{CommitEngine, CommitError, LanguageAdapter, MemoryStore, ObjectStore, TxId};
use sace_model::{Diagnostic, EdgeKind, Snapshot, SymbolVersion};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

/// The fixture repo: a static site, an SVG sprite and a Laravel view tree (the last view is
/// the `adapters/php` Laravel fixture, whose `@php` block holds invalid PHP while the Blade
/// structure stays balanced).
const FILES: &[(&str, &str)] = &[
    (
        "site/index.html",
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n  <meta charset=\"utf-8\">\n  <title>Acme</title>\n  <link rel=\"stylesheet\" href=\"css/app.css\">\n  <script src=\"js/app.js\" defer></script>\n</head>\n<body>\n  <!-- Site header -->\n  <header id=\"top\">\n    <nav aria-label=\"Main\"><a href=\"about.html\">About</a> <a href=\"#features\">Features</a></nav>\n  </header>\n  <main>\n    <section id=\"hero\" class=\"hero big\">\n      <h1>Build faster</h1>\n      <p>Ship it.</p>\n    </section>\n    <section id=\"features\">\n      <h2>Features</h2>\n      <ul><li>One<li>Two</ul>\n    </section>\n  </main>\n  <form name=\"signup\" action=\"/signup\" method=\"post\"><label for=\"email\">Email</label><input id=\"email\" name=\"email\"></form>\n  <template id=\"row-tpl\"><tr><td></td></tr></template>\n  <footer><p>&copy; Acme</p></footer>\n</body>\n</html>\n",
    ),
    (
        "site/about.html",
        "<!DOCTYPE html>\n<html>\n<head><title>About</title></head>\n<body>\n  <main id=\"about\"><a href=\"index.html#top\">Home</a></main>\n</body>\n</html>\n",
    ),
    (
        "site/icons.svg",
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\">\n  <defs>\n    <linearGradient id=\"grad\"><stop offset=\"0\" stop-color=\"#fff\"/></linearGradient>\n  </defs>\n  <symbol id=\"icon-star\" viewBox=\"0 0 24 24\">\n    <path d=\"M12 2 L15 9 L22 9 Z\"/>\n  </symbol>\n  <g id=\"layer-a\">\n    <rect width=\"10\" height=\"10\" fill=\"url(#grad)\"/>\n  </g>\n  <g id=\"layer-b\">\n    <use href=\"#icon-star\" x=\"12\"/>\n  </g>\n</svg>\n",
    ),
    (
        "resources/views/layouts/app.blade.php",
        "<!DOCTYPE html>\n<html lang=\"{{ str_replace('_', '-', app()->getLocale()) }}\">\n<head>\n  <title>@yield('title', 'Acme')</title>\n  @vite(['resources/css/app.css', 'resources/js/app.js'])\n</head>\n<body>\n  @include('partials.nav')\n  <main class=\"container\">\n    @yield('content')\n  </main>\n  @stack('scripts')\n</body>\n</html>\n",
    ),
    (
        "resources/views/partials/nav.blade.php",
        "<nav class=\"navbar\">\n  <a href=\"{{ route('home') }}\">Home</a>\n  @auth\n    <a href=\"{{ route('dashboard') }}\">Dashboard</a>\n  @else\n    <a href=\"{{ route('login') }}\">Log in</a>\n  @endauth\n</nav>\n",
    ),
    (
        "resources/views/components/alert.blade.php",
        "@props(['type' => 'info', 'message'])\n\n<div {{ $attributes->merge(['class' => 'alert alert-'.$type]) }} role=\"alert\">\n  {{ $message ?? $slot }}\n</div>\n",
    ),
    (
        "resources/views/home.blade.php",
        "@extends('layouts.app')\n\n@section('title', 'Home')\n\n@section('content')\n  <x-alert type=\"success\">Welcome back, {{ $user->name }}!</x-alert>\n  @foreach ($posts as $post)\n    <article id=\"post-{{ $post->id }}\">\n      <h2>{{ $post->title }}</h2>\n      {!! $post->html !!}\n    </article>\n  @endforeach\n@endsection\n\n@section('sidebar')\n  <aside><a href=\"{{ route('posts.index') }}\">All posts</a></aside>\n@endsection\n\n@push('scripts')\n  <script>window.user = @json($user);</script>\n@endpush\n",
    ),
    (
        "resources/views/welcome.blade.php",
        "<!DOCTYPE html>\n<html lang=\"{{ str_replace('_', '-', app()->getLocale()) }}\">\n    <head>\n        <title>{{ config('app.name') }}</title>\n    </head>\n    <body>\n        @if (Route::has('login'))\n            <a href=\"{{ url('/dashboard') }}\">Dashboard</a>\n        @endif\n        @php\n            $broken = ;\n        @endphp\n    </body>\n</html>\n",
    ),
];

struct Repo {
    dir: PathBuf,
    store: MemoryStore,
    engine: CommitEngine,
    adapter: HtmlAdapter,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Repo {
    fn with_files(name: &str, files: &[(&str, &str)]) -> Self {
        let dir = std::env::temp_dir().join(format!("sace-html-e2e-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (rel, text) in files {
            let p = dir.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        // Files the adapter must ignore.
        fs::create_dir_all(dir.join("vendor/composer")).unwrap();
        fs::write(
            dir.join("vendor/composer/installed.json"),
            "{\"packages\": []}",
        )
        .unwrap();
        fs::create_dir_all(dir.join("vendor/pkg")).unwrap();
        fs::write(dir.join("vendor/pkg/x.html"), "<p>").unwrap();
        fs::write(dir.join("app.php"), "<?php echo 1;").unwrap();
        let adapter = HtmlAdapter::new();
        let snap = adapter.import_repo(dir.to_str().unwrap()).unwrap();
        let (store, _) = MemoryStore::init_with_root(snap, "main");
        Self {
            dir,
            store,
            engine: CommitEngine::new(4),
            adapter,
        }
    }

    fn new(name: &str) -> Self {
        Self::with_files(name, FILES)
    }

    fn file(path: &str) -> &'static str {
        FILES.iter().find(|(p, _)| *p == path).unwrap().1
    }

    fn head(&self) -> Snapshot {
        self.store.head_snapshot("main").unwrap().1
    }

    fn sym(&self, path: &str, display: &str) -> SymbolVersion {
        let head = self.head();
        head.live_symbols()
            .map(|(_, sv)| sv)
            .find(|sv| {
                sv.display_name == display
                    && head
                        .containers
                        .get(&sv.container_id)
                        .is_some_and(|c| c.path_meta == path)
            })
            .cloned()
            .unwrap_or_else(|| {
                let names: Vec<String> = head
                    .live_symbols()
                    .filter(|(_, s)| s.namespace == path)
                    .map(|(_, s)| s.display_name.clone())
                    .collect();
                panic!("no symbol `{display}` in `{path}`: {names:?}")
            })
    }

    fn begin(&mut self, agent: &str) -> TxId {
        self.engine
            .begin_tx(&mut self.store, agent, "main")
            .unwrap()
    }

    fn stage(&mut self, tx: TxId, path: &str, display: &str, from: &str, to: &str) {
        let mut sv = self.sym(path, display);
        assert!(
            sv.body.contains(from),
            "`{from}` not in {display}: {}",
            sv.body
        );
        sv.body = sv.body.replacen(from, to, 1);
        sv.rehash();
        self.engine
            .stage_write(&self.store, &self.adapter, tx, sv, BTreeSet::new())
            .unwrap();
    }

    fn commit(&mut self, tx: TxId) -> Result<(), Vec<Diagnostic>> {
        match self.engine.commit(&mut self.store, &self.adapter, tx) {
            Ok(_) => Ok(()),
            Err(CommitError::ValidationFailed(d)) => {
                let _ = self.engine.abort(&mut self.store, tx);
                Err(d)
            }
            Err(e) => panic!("unexpected commit error: {e}"),
        }
    }

    fn projected(&self, path: &str) -> String {
        let head = self.head();
        let cid = head
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap()
            .container_id
            .clone();
        self.adapter.project_container(&head, &cid).unwrap().files[path].clone()
    }
}

/// One-shot tx replacing `from` with `to` in one symbol.
fn edit(
    repo: &mut Repo,
    path: &str,
    display: &str,
    from: &str,
    to: &str,
) -> Result<(), Vec<Diagnostic>> {
    let tx = repo.begin("agent");
    repo.stage(tx, path, display, from, to);
    repo.commit(tx)
}

/// Display names of `path`'s symbols in projection order.
fn displays(repo: &Repo, path: &str) -> Vec<String> {
    let head = repo.head();
    let cid = head
        .containers
        .values()
        .find(|c| c.path_meta == path)
        .unwrap()
        .container_id
        .clone();
    HtmlAdapter::members(&head, &cid)
        .iter()
        .map(|s| s.display_name.clone())
        .collect()
}

fn has(diags: &[Diagnostic], symbol_id: &str, line: u32, needle: &str) -> bool {
    diags
        .iter()
        .any(|d| d.symbol_id == symbol_id && d.line == line && d.message.contains(needle))
}

#[test]
fn import_is_lossless_and_names_blocks() {
    let repo = Repo::new("import");
    let head = repo.head();
    let paths: BTreeSet<&str> = head
        .containers
        .values()
        .map(|c| c.path_meta.as_str())
        .collect();
    assert_eq!(
        paths.len(),
        FILES.len(),
        "vendor/ and plain .php are skipped: {paths:?}"
    );
    for (path, text) in FILES {
        assert_eq!(
            &repo.projected(path),
            text,
            "byte-exact round trip of {path}"
        );
    }
    assert_eq!(
        displays(&repo, "site/index.html"),
        [
            "preamble",
            "head",
            "markup",
            "header#top",
            "main",
            "form[name=signup]",
            "template#row-tpl",
            "footer",
            "epilogue"
        ]
    );
    assert_eq!(
        displays(&repo, "site/icons.svg"),
        [
            "preamble",
            "defs",
            "symbol#icon-star",
            "g#layer-a",
            "g#layer-b",
            "epilogue"
        ]
    );
    assert_eq!(
        displays(&repo, "resources/views/home.blade.php"),
        [
            "@extends(layouts.app)",
            "@section(title)",
            "@section(content)",
            "@section(sidebar)",
            "@push(scripts)"
        ]
    );
    assert_eq!(
        displays(&repo, "resources/views/components/alert.blade.php"),
        ["@props", "div"]
    );
    let header = repo.sym("site/index.html", "header#top");
    assert_eq!(header.kind, PartKind::Element.as_str());
    assert!(
        header.body.starts_with("  <!-- Site header -->\n  <header"),
        "{}",
        header.body
    );
    assert_eq!(header.visibility, "public");
    assert_eq!(header.language, LANGUAGE);
    let main = repo.sym("site/index.html", "main");
    assert_eq!(
        main.contract.surface,
        "element main\nid #features\nid #hero"
    );
    assert_eq!(main.doc, "Build faster");
    let form = repo.sym("site/index.html", "form[name=signup]");
    assert!(
        form.contract
            .surface
            .contains("form signup action=/signup method=post")
    );
    // Same-document id ref: the nav link `#features` points at the `main` symbol.
    assert!(
        header
            .refs
            .iter()
            .any(|e| e.to == main.symbol_id && e.kind == EdgeKind::References)
    );
    // Cross-container link: `about.html` resolves to that file's first symbol.
    let about_first = repo.sym("site/about.html", "preamble");
    assert!(
        header.refs.iter().any(|e| e.to == about_first.symbol_id),
        "{:?}",
        header.refs
    );
    // CSS / JS files are not HTML containers: deterministic unresolved keys.
    let head_sym = repo.sym("site/index.html", "head");
    assert_eq!(head_sym.doc, "Acme");
    for key in ["html-ref:site/css/app.css", "html-ref:site/js/app.js"] {
        assert!(
            head_sym
                .refs
                .iter()
                .any(|e| e.to == key && e.kind == EdgeKind::Unresolved),
            "{key}: {:?}",
            head_sym.refs
        );
    }
    assert!(
        repo.sym("site/index.html", "main")
            .refs
            .iter()
            .any(|e| e.to == "html-class:hero")
    );
    // SVG: `<use href="#icon-star">` -> the symbol, `url(#grad)` -> defs.
    let star = repo.sym("site/icons.svg", "symbol#icon-star");
    let defs = repo.sym("site/icons.svg", "defs");
    assert!(star.contract.surface.contains("svg-symbol #icon-star"));
    assert!(defs.contract.surface.contains("svg-def #grad"));
    assert!(
        repo.sym("site/icons.svg", "g#layer-b")
            .refs
            .iter()
            .any(|e| e.to == star.symbol_id)
    );
    assert!(
        repo.sym("site/icons.svg", "g#layer-a")
            .refs
            .iter()
            .any(|e| e.to == defs.symbol_id)
    );
    // Blade: @extends / <x-alert> / @include resolve to views, @section fills -> @yield.
    let content = repo.sym("resources/views/home.blade.php", "@section(content)");
    let extends = repo.sym("resources/views/home.blade.php", "@extends(layouts.app)");
    let layout_first = repo.sym("resources/views/layouts/app.blade.php", "preamble");
    let layout_main = repo.sym("resources/views/layouts/app.blade.php", "main");
    let alert_props = repo.sym("resources/views/components/alert.blade.php", "@props");
    assert!(
        extends.refs.iter().any(|e| e.to == layout_first.symbol_id),
        "{:?}",
        extends.refs
    );
    assert!(
        content.refs.iter().any(|e| e.to == alert_props.symbol_id),
        "{:?}",
        content.refs
    );
    assert!(
        content.refs.iter().any(|e| e.to == layout_main.symbol_id),
        "{:?}",
        content.refs
    );
    assert!(content.contract.surface.contains("blade-section content"));
    assert!(
        alert_props
            .contract
            .surface
            .contains("blade-props message, type")
    );
    assert!(layout_main.contract.surface.contains("blade-yield content"));
    let nav_include = repo.sym(
        "resources/views/layouts/app.blade.php",
        "@include(partials.nav)",
    );
    let nav = repo.sym("resources/views/partials/nav.blade.php", "nav");
    assert!(nav_include.refs.iter().any(|e| e.to == nav.symbol_id));
    assert!(
        nav.refs
            .iter()
            .any(|e| e.to == "blade-route:dashboard" && e.kind == EdgeKind::Unresolved)
    );
    // `callers` of the layout's `main` (store reverse lookup) lists the filling section.
    let head_id = repo.store.head_snapshot("main").unwrap().0.snapshot_id;
    let callers = repo
        .store
        .reverse_callers_in_snapshot(&head_id, &layout_main.symbol_id)
        .unwrap();
    assert!(callers.contains(&content.symbol_id), "{callers:?}");
    // Source maps carry the 1-based first line of every symbol.
    let cid = head
        .containers
        .values()
        .find(|c| c.path_meta == "site/index.html")
        .unwrap()
        .container_id
        .clone();
    let proj = repo.adapter.project_container(&head, &cid).unwrap();
    let lines: Vec<u32> = proj.maps["site/index.html"]
        .iter()
        .map(|m| m.line_offset)
        .collect();
    assert_eq!(lines, [1, 3, 9, 10, 14, 24, 25, 26, 27]);
}

#[test]
fn concurrent_edits_in_separate_blocks_land_without_conflicts() {
    let mut repo = Repo::new("concurrent");
    for (path, a, a_from, a_to, b, b_from, b_to) in [
        (
            "site/index.html",
            "header#top",
            "About</a>",
            "About us</a>",
            "footer",
            "&copy; Acme",
            "&copy; 2026 Acme",
        ),
        (
            "site/icons.svg",
            "g#layer-a",
            "width=\"10\"",
            "width=\"11\"",
            "g#layer-b",
            "x=\"12\"",
            "x=\"13\"",
        ),
        (
            "resources/views/home.blade.php",
            "@section(content)",
            "Welcome back",
            "Hello again",
            "@section(sidebar)",
            "All posts",
            "Every post",
        ),
    ] {
        let t1 = repo.begin("agent-1");
        let t2 = repo.begin("agent-2");
        repo.stage(t1, path, a, a_from, a_to);
        repo.stage(t2, path, b, b_from, b_to);
        repo.commit(t1)
            .unwrap_or_else(|d| panic!("{path} agent-1: {d:#?}"));
        repo.commit(t2)
            .unwrap_or_else(|d| panic!("{path} agent-2: {d:#?}"));
        let original = Repo::file(path);
        let expect = original.replacen(a_from, a_to, 1).replacen(b_from, b_to, 1);
        assert_eq!(repo.projected(path), expect, "byte-exact export of {path}");
    }
}

#[test]
fn broken_markup_is_rejected_with_symbol_and_line() {
    let mut repo = Repo::new("reject");
    let main = repo.sym("site/index.html", "main").symbol_id;
    // Unclosed `<div>` on line 4 of the `main` symbol.
    let err = edit(
        &mut repo,
        "site/index.html",
        "main",
        "<p>Ship it.</p>",
        "<p>Ship it.</p><div>",
    )
    .unwrap_err();
    assert!(
        has(&err, &main, 4, "`<div>` is not closed before `</section>`"),
        "{err:#?}"
    );
    // Mismatched closing tag.
    let err = edit(&mut repo, "site/index.html", "main", "</h2>", "</h3>").unwrap_err();
    assert!(has(&err, &main, 7, "stray end tag `</h3>`"), "{err:#?}");
    // Duplicate id across two symbols: reported on the edited one, whether it holds the
    // first occurrence (`header#top`, above `main`) or the second (`footer`).
    let header = repo.sym("site/index.html", "header#top").symbol_id;
    let err = edit(
        &mut repo,
        "site/index.html",
        "header#top",
        "<nav aria-label",
        "<nav id=\"hero\" aria-label",
    )
    .unwrap_err();
    assert!(
        has(
            &err,
            &header,
            3,
            "duplicate id=\"hero\" (defined again on line 15)"
        ),
        "{err:#?}"
    );
    let footer = repo.sym("site/index.html", "footer").symbol_id;
    let err = edit(
        &mut repo,
        "site/index.html",
        "footer",
        "<footer>",
        "<footer id=\"hero\">",
    )
    .unwrap_err();
    assert!(
        has(
            &err,
            &footer,
            1,
            "duplicate id=\"hero\" (first defined on line 15)"
        ),
        "{err:#?}"
    );
    // Unclosed comment / attribute value.
    let err = edit(
        &mut repo,
        "site/index.html",
        "footer",
        "<p>",
        "<p class=\"x>",
    )
    .unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.symbol_id == footer && d.message.contains("attribute `class`")),
        "{err:#?}"
    );
    // SVG: unquoted attribute; Blade: unbalanced directive and unclosed echo.
    let layer = repo.sym("site/icons.svg", "g#layer-a").symbol_id;
    let err = edit(
        &mut repo,
        "site/icons.svg",
        "g#layer-a",
        "width=\"10\"",
        "width=10",
    )
    .unwrap_err();
    assert!(
        has(&err, &layer, 2, "unquoted value of attribute `width`"),
        "{err:#?}"
    );
    let content = repo
        .sym("resources/views/home.blade.php", "@section(content)")
        .symbol_id;
    let err = edit(
        &mut repo,
        "resources/views/home.blade.php",
        "@section(content)",
        "  @endforeach\n",
        "",
    )
    .unwrap_err();
    assert!(
        has(
            &err,
            &content,
            4,
            "`@foreach` is not closed before `@endsection`"
        ),
        "{err:#?}"
    );
    // An echo whose `}}` only comes in a later section swallows the directives in between
    // (exactly as Blade's echo regex would): rejected, blamed on the edited section.
    let err = edit(
        &mut repo,
        "resources/views/home.blade.php",
        "@section(content)",
        "{{ $post->title }}",
        "{{ $post->title",
    )
    .unwrap_err();
    assert!(err.iter().any(|d| d.symbol_id == content), "{err:#?}");
    // A truly unclosed echo.
    let sidebar = repo
        .sym("resources/views/home.blade.php", "@section(sidebar)")
        .symbol_id;
    let err = edit(
        &mut repo,
        "resources/views/home.blade.php",
        "@section(sidebar)",
        "{{ route('posts.index') }}",
        "{{ route('posts.index')",
    )
    .unwrap_err();
    assert!(
        has(&err, &sidebar, 3, "Blade echo `{{` is never closed"),
        "{err:#?}"
    );
    let err = edit(
        &mut repo,
        "resources/views/home.blade.php",
        "@section(content)",
        "    </article>\n",
        "",
    )
    .unwrap_err();
    assert!(
        has(&err, &content, 5, "`<article>` opened inside `@foreach`"),
        "{err:#?}"
    );
    // Nothing above landed.
    for (path, text) in FILES {
        assert_eq!(&repo.projected(path), text, "{path} untouched");
    }
}

#[test]
fn renaming_an_svg_symbol_rechecks_its_use_sites() {
    let mut repo = Repo::new("impact");
    let layer_b = repo.sym("site/icons.svg", "g#layer-b").symbol_id;
    let err = edit(
        &mut repo,
        "site/icons.svg",
        "symbol#icon-star",
        "id=\"icon-star\"",
        "id=\"icon-star-2\"",
    )
    .unwrap_err();
    assert!(
        has(&err, &layer_b, 2, "`#icon-star` points at no element"),
        "{err:#?}"
    );
    // Rename + use-site fix in ONE tx lands.
    let tx = repo.begin("agent");
    repo.stage(
        tx,
        "site/icons.svg",
        "symbol#icon-star",
        "id=\"icon-star\"",
        "id=\"icon-star-2\"",
    );
    repo.stage(
        tx,
        "site/icons.svg",
        "g#layer-b",
        "#icon-star",
        "#icon-star-2",
    );
    repo.commit(tx).unwrap();
    let star = repo.sym("site/icons.svg", "symbol#icon-star");
    assert!(star.contract.surface.contains("svg-symbol #icon-star-2"));
    assert!(
        repo.sym("site/icons.svg", "g#layer-b")
            .refs
            .iter()
            .any(|e| e.to == star.symbol_id)
    );
    // Deleting the symbol is caught at its user too.
    let tx = repo.begin("agent");
    repo.engine
        .stage_write(
            &repo.store,
            &repo.adapter,
            tx,
            star.deleted(),
            BTreeSet::new(),
        )
        .unwrap();
    let err = repo.commit(tx).unwrap_err();
    assert!(has(&err, &layer_b, 2, "`#icon-star-2`"), "{err:#?}");
}

#[test]
fn blocks_stay_one_per_symbol_and_new_blocks_use_create_symbol() {
    let mut repo = Repo::new("structure");
    let footer = repo.sym("site/index.html", "footer").symbol_id;
    let err = edit(
        &mut repo,
        "site/index.html",
        "footer",
        "</footer>\n",
        "</footer>\n  <aside>x</aside>\n",
    )
    .unwrap_err();
    assert!(
        has(&err, &footer, 2, "second top-level block `aside`"),
        "{err:#?}"
    );
    // A new top-level block is its own symbol, placed after the footer.
    let tx = repo.begin("agent");
    let parsed = repo
        .adapter
        .parse_symbol("  <aside id=\"promo\">Sale</aside>\n")
        .unwrap();
    assert!(parsed.ok);
    assert_eq!(parsed.kind.as_deref(), Some("element"));
    assert_eq!(parsed.display_name.as_deref(), Some("aside#promo"));
    let mut sv = repo.sym("site/index.html", "footer");
    sv.symbol_id = "sym_html_site_index_html__aside_promo".into();
    sv.display_name = "aside#promo".into();
    sv.body = "  <aside id=\"promo\">Sale</aside>\n".into();
    sv.order_rank += 1;
    sv.rehash();
    repo.engine
        .stage_create_symbol(&repo.store, &repo.adapter, tx, sv, None)
        .unwrap();
    repo.commit(tx).unwrap();
    let text = repo.projected("site/index.html");
    assert_eq!(
        text,
        Repo::file("site/index.html").replace(
            "</footer>\n",
            "</footer>\n  <aside id=\"promo\">Sale</aside>\n"
        )
    );
    assert!(
        repo.sym("site/index.html", "aside#promo")
            .contract
            .surface
            .contains("id #promo")
    );
    // Removing the `<body>` wrapper breaks the document: caught although only markup changed.
    let markup = repo.sym("site/index.html", "markup").symbol_id;
    let err = edit(
        &mut repo,
        "site/index.html",
        "markup",
        "<body>\n",
        "<body>\n<div>\n",
    )
    .unwrap_err();
    assert!(err.iter().any(|d| d.symbol_id == markup), "{err:#?}");
}

#[test]
fn hostile_inputs_import_losslessly_and_validate_without_panics() {
    let hostile: &[(&str, &str)] = &[
        ("h/unclosed.html", "<div><p>text\n<span>more"),
        ("h/stray.html", "</div></section>\n<p>a</p></p>\n"),
        (
            "h/garbage.html",
            "<<<>>>&&& <a href=\"x\" <b>> <!-- -- --> <!DOCTYPE\n",
        ),
        ("h/comment.html", "<main>\n<!-- never closed\n</main>\n"),
        ("h/dup.html", "<p id=\"a\"></p>\n<p id=\"a\"></p>\n"),
        (
            "h/crlf.html",
            "<header>\r\n  x\r\n</header>\r\n<footer>y</footer>",
        ),
        ("h/bom.html", "\u{feff}<section>é ü 漢字</section>\n"),
        ("h/empty.html", ""),
        ("h/broken.svg", "<svg><g><rect width=1></svg><svg/>"),
        ("h/notsvg.svg", "<html><body></body></html>"),
        (
            "h/bad.blade.php",
            "@section('a')\n@if($x)\n<div>{{ $y\n@endsection\n@endif\n{!! $z\n@verbatim\n",
        ),
        (
            "h/mixed.blade.php",
            "<div @if($a) class=\"x\" @endif data-x=\"{{ $b ? \"y\" : 'z' }}\">{{-- <p> --}}</div>\n@php($n = 1)\n@include('a', ['b' => '@endif'])\n<x-slot:title>T</x-slot:title>\n",
        ),
    ];
    let repo = Repo::with_files("hostile", hostile);
    let head = repo.head();
    for (path, text) in hostile {
        assert_eq!(&repo.projected(path), text, "lossless {path}");
    }
    let all: BTreeSet<String> = head.live_symbols().map(|(id, _)| id.clone()).collect();
    let verdict = repo.adapter.validate_scoped(&head, &all);
    let diags = verdict.unwrap_err();
    for (path, needle) in [
        ("h/unclosed.html", "`<div>` is never closed"),
        ("h/stray.html", "stray end tag `</div>`"),
        ("h/comment.html", "HTML comment"),
        ("h/dup.html", "duplicate id=\"a\""),
        ("h/broken.svg", "after the root"),
        ("h/notsvg.svg", "expected `<svg>`"),
        ("h/bad.blade.php", "Blade echo `{{`"),
        ("h/bad.blade.php", "`@verbatim` is never closed"),
    ] {
        assert!(
            diags
                .iter()
                .any(|d| d.message.starts_with(&format!("`{path}`")) && d.message.contains(needle)),
            "{path}: {needle}: {diags:#?}"
        );
    }
    for ok in ["h/crlf.html", "h/bom.html", "h/mixed.blade.php"] {
        assert!(
            !diags
                .iter()
                .any(|d| d.message.starts_with(&format!("`{ok}`"))),
            "{ok} is valid: {diags:#?}"
        );
    }
    assert!(
        diags
            .iter()
            .all(|d| d.line >= 1 && all.contains(&d.symbol_id))
    );
    // The Laravel fixture view is structurally valid Blade.
    let fixture = Repo::with_files(
        "welcome",
        &[(
            "resources/views/welcome.blade.php",
            Repo::file("resources/views/welcome.blade.php"),
        )],
    );
    let fhead = fixture.head();
    let ids: BTreeSet<String> = fhead.live_symbols().map(|(id, _)| id.clone()).collect();
    assert_eq!(fixture.adapter.validate_scoped(&fhead, &ids), Ok(()));
}

#[test]
fn parse_symbol_and_paths() {
    let a = HtmlAdapter::new();
    let one = a
        .parse_symbol("@section('content')\n<p>{{ $x }}</p>\n@endsection\n")
        .unwrap();
    assert!(one.ok);
    assert_eq!(one.kind.as_deref(), Some("directive"));
    assert_eq!(one.display_name.as_deref(), Some("@section(content)"));
    assert!(
        one.contract
            .unwrap()
            .surface
            .contains("blade-section content")
    );
    let two = a
        .parse_symbol("<header></header>\n<main></main>\n")
        .unwrap();
    assert!(!two.ok);
    assert_eq!(two.syntax_error.unwrap().line, 2);
    assert!(!a.parse_symbol("  \n").unwrap().ok);
    assert_eq!(
        a.parse_symbol("</body>\n").unwrap().kind.as_deref(),
        Some("markup")
    );
    assert_eq!(
        a.language_for_path("resources/views/x.blade.php")
            .as_deref(),
        Some(LANGUAGE)
    );
    assert_eq!(a.language_for_path("a/b.htm").as_deref(), Some(LANGUAGE));
    assert_eq!(a.language_for_path("logo.SVG").as_deref(), Some(LANGUAGE));
    assert_eq!(a.language_for_path("app/Models/User.php"), None);
    assert_eq!(a.language(), LANGUAGE);
}

/// Angular templates <-> TypeScript `@Component` classes through the polyglot router (#64): the
/// real HTML adapter plus an in-process TypeScript stand-in that stores each class exactly like
/// the TypeScript adapter does (one symbol holding its decorator and every member).
mod angular_bridge {
    use super::*;
    use sace_engine::{CompatClass, RouterAdapter, SoundnessMode};
    use sace_model::{
        Container, ContainerId, Contract, DependencyEdge, ProjectedContainer, SymbolId,
    };
    use std::collections::BTreeMap;

    const NG_LIST_HTML: &str = "src/app/asset-list/asset-list.component.html";
    const NG_CARD_HTML: &str = "src/app/asset-card/asset-card.component.html";

    /// Angular templates (the HTML side of the fixture) plus a plain page that is not one.
    const NG_FILES: &[(&str, &str)] = &[
        (
            NG_LIST_HTML,
            "<ss-header [title]=\"pageTitle\"></ss-header>\n<section class=\"assets\">\n  <input #q [(ngModel)]=\"query\" (keyup.enter)=\"search(q.value)\">\n  <button type=\"button\" (click)=\"onSave()\" [disabled]=\"isSaving || !assets().length\">Save</button>\n  @for (a of assets(); track a.id) {\n    <app-asset-card [asset]=\"a\" (selected)=\"select(a)\" />\n  } @empty {\n    <p>{{ emptyText }}</p>\n  }\n</section>\n@if (error) {\n  <p class=\"err\">{{ error }}</p>\n}\n",
        ),
        (
            NG_CARD_HTML,
            "<article class=\"card\" (click)=\"selected.emit(asset)\">{{ asset.name | uppercase }}</article>\n",
        ),
        ("site/plain.html", "<p>Plain {{ notAngular }} page</p>\n"),
    ];

    /// `(container path, class name, class body)` exactly as the TypeScript adapter stores a class:
    /// ONE symbol holding its decorator and every member.
    const NG_TS: &[(&str, &str, &str)] = &[
        (
            "src/app/asset-list/asset-list.component.ts",
            "AssetListComponent",
            "@Component({\n  selector: 'app-asset-list',\n  standalone: true,\n  imports: [AssetCardComponent, HeaderComponent],\n  templateUrl: './asset-list.component.html',\n})\nexport class AssetListComponent {\n  readonly assets = signal<Asset[]>([]);\n  query = '';\n  isSaving = false;\n  pageTitle = 'Assets';\n  emptyText = 'None';\n  error = '';\n  onSave(): void {}\n  search(q: string): void {}\n  select(a: Asset): void {}\n}",
        ),
        (
            "src/app/asset-card/asset-card.component.ts",
            "AssetCardComponent",
            "@Component({ selector: \"app-asset-card\", templateUrl: \"./asset-card.component.html\" })\nexport class AssetCardComponent {\n  @Input() asset!: Asset;\n  @Output() selected = new EventEmitter<Asset>();\n}",
        ),
        (
            "src/app/header/header.component.ts",
            "HeaderComponent",
            "@Component({ selector: `ss-header`, template: `<h1>{{ title }}</h1>` })\nexport class HeaderComponent {\n  @Input() title = '';\n}",
        ),
    ];

    /// In-process stand-in for the TypeScript sidecar: keeps bodies and refs as staged, contract =
    /// first body line, always valid.
    #[derive(Debug)]
    struct TsStub;

    impl LanguageAdapter for TsStub {
        fn language(&self) -> &'static str {
            "typescript"
        }
        fn soundness_mode(&self) -> SoundnessMode {
            SoundnessMode::DynamicPartial
        }
        fn compute_derived_writes(
            &self,
            _snapshot: &Snapshot,
            _writes: &BTreeMap<SymbolId, SymbolVersion>,
        ) -> BTreeMap<SymbolId, SymbolVersion> {
            BTreeMap::new()
        }
        fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
            if old.contract_hash == new.contract_hash {
                CompatClass::Identical
            } else {
                CompatClass::Breaking
            }
        }
        fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
            BTreeSet::new()
        }
        fn validate_scoped(
            &self,
            _snapshot: &Snapshot,
            _to_check: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            Ok(())
        }
        fn project_container(
            &self,
            _snapshot: &Snapshot,
            _container_id: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            Err("not needed".into())
        }
        fn analyze_symbol(
            &self,
            _overlay: &Snapshot,
            symbol: &SymbolVersion,
        ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
            let face = symbol.body.lines().last().unwrap_or_default().to_string();
            Ok((symbol.refs.clone(), Contract::new("typescript", face)))
        }
    }

    fn ts_class(path: &str, name: &str, body: &str) -> (Container, SymbolVersion) {
        let slug = HtmlAdapter::id_slug(path);
        let cid = format!("ctr_ts_{slug}");
        let mut sv = SymbolVersion {
            symbol_id: format!("sym_ts_{slug}__{name}"),
            alive: true,
            language: "typescript".into(),
            kind: "class".into(),
            display_name: name.into(),
            namespace: "both".into(),
            container_id: cid.clone(),
            parent_id: None,
            visibility: "exported".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new("typescript", format!("class {name}")),
            refs: BTreeSet::new(),
            order_rank: 1024,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        let mut ctr = Container::new(cid, "typescript", "module", path, false);
        ctr.members = vec![sv.symbol_id.clone()];
        ctr.rehash();
        (ctr, sv)
    }

    fn ng_router() -> RouterAdapter {
        RouterAdapter::new()
            .with(LANGUAGE, Box::new(HtmlAdapter::new()))
            .with("typescript", Box::new(TsStub))
    }

    fn contract_targets(sv: &SymbolVersion) -> BTreeSet<String> {
        sv.refs
            .iter()
            .filter(|e| e.kind == EdgeKind::CrossLangContract)
            .map(|e| e.to.clone())
            .collect()
    }

    fn ng_sym<'a>(snap: &'a Snapshot, path: &str, display: &str) -> &'a SymbolVersion {
        snap.live_symbols()
            .map(|(_, sv)| sv)
            .find(|sv| {
                sv.display_name == display
                    && snap
                        .containers
                        .get(&sv.container_id)
                        .is_some_and(|c| c.path_meta == path)
            })
            .unwrap_or_else(|| panic!("no `{display}` in `{path}`"))
    }

    #[test]
    fn angular_templates_link_to_typescript_components_through_the_router() {
        let dir =
            std::env::temp_dir().join(format!("sace-html-e2e-angular-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (rel, text) in NG_FILES {
            let p = dir.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        let router = ng_router();
        let html = HtmlAdapter::new()
            .import_repo(dir.to_str().unwrap())
            .unwrap();
        let mut ts = Snapshot::default();
        let mut class_of: BTreeMap<&str, String> = BTreeMap::new();
        for (path, name, body) in NG_TS {
            let (ctr, sv) = ts_class(path, name, body);
            class_of.insert(name, sv.symbol_id.clone());
            ts.symbols.insert(sv.symbol_id.clone(), sv);
            ts.containers.insert(ctr.container_id.clone(), ctr);
        }
        ts.compute_id();
        let snap = RouterAdapter::merge_language_snapshots(vec![
            (LANGUAGE.into(), html),
            ("typescript".into(), ts),
        ])
        .unwrap();
        let (list, card, header) = (
            class_of["AssetListComponent"].clone(),
            class_of["AssetCardComponent"].clone(),
            class_of["HeaderComponent"].clone(),
        );

        // ── Import: every template block is linked to its own component and its child tags ──
        let header_tag = ng_sym(&snap, NG_LIST_HTML, "ss-header").clone();
        assert_eq!(
            contract_targets(&header_tag),
            BTreeSet::from([header.clone(), list.clone()])
        );
        assert!(
            header_tag.refs.contains(&DependencyEdge {
                to: format!("ng-member:{NG_LIST_HTML}:pageTitle"),
                kind: EdgeKind::Unresolved,
            }),
            "{:?}",
            header_tag.refs
        );
        let section = ng_sym(&snap, NG_LIST_HTML, "section").clone();
        assert_eq!(
            contract_targets(&section),
            BTreeSet::from([card.clone(), list.clone()])
        );
        // Template locals (`#q`, `@for (a of ...)`) and `$event`-style context never leak.
        for local in ["q", "a"] {
            let key = format!("ng-member:{NG_LIST_HTML}:{local}");
            assert!(!section.refs.iter().any(|e| e.to == key), "{key}");
        }
        let err_block = ng_sym(&snap, NG_LIST_HTML, "p");
        assert_eq!(contract_targets(err_block), BTreeSet::from([list.clone()]));
        let article = ng_sym(&snap, NG_CARD_HTML, "article");
        assert_eq!(contract_targets(article), BTreeSet::from([card.clone()]));
        assert!(contract_targets(ng_sym(&snap, "site/plain.html", "p")).is_empty());
        // Zero false validation errors, byte-exact projection.
        let all: BTreeSet<SymbolId> = snap.live_symbols().map(|(id, _)| id.clone()).collect();
        router
            .validate_scoped(&snap, &all)
            .expect("Angular templates validate cleanly");
        for (rel, text) in NG_FILES {
            let cid = snap
                .containers
                .values()
                .find(|c| c.path_meta == *rel)
                .unwrap()
                .container_id
                .clone();
            assert_eq!(
                &router.project_container(&snap, &cid).unwrap().files[*rel],
                text
            );
        }
        // Seeds pull the components into a closure slice before any edge exists.
        let seeds = router.analysis_seed_patterns(&section);
        for want in [
            "'app-asset-card'",
            "\"app-asset-card\"",
            "asset-list.component.html",
            "class AssetListComponent",
        ] {
            assert!(seeds.iter().any(|s| s == want), "{want}: {seeds:?}");
        }
        // An interpolation-only plain page (no Angular evidence) seeds nothing.
        let plain = ng_sym(&snap, "site/plain.html", "p").clone();
        assert!(router.analysis_seed_patterns(&plain).is_empty());
        assert!(
            router
                .analysis_seed_patterns(&snap.symbols[&list])
                .is_empty()
        );

        // ── `callers` (reverse edges) on the component classes ──
        let (mut store, _) = MemoryStore::init_with_root(snap, "main");
        let callers = |store: &MemoryStore, target: &str| -> BTreeSet<String> {
            let (commit, _) = store.head_snapshot("main").unwrap();
            store
                .reverse_callers_in_snapshot(&commit.snapshot_id, target)
                .unwrap()
        };
        let list_callers = callers(&store, &list);
        assert!(
            list_callers.contains(&section.symbol_id)
                && list_callers.contains(&header_tag.symbol_id),
            "callers(AssetListComponent) = {list_callers:?}"
        );
        assert!(callers(&store, &card).contains(&section.symbol_id));
        let head = |store: &MemoryStore| store.head_snapshot("main").unwrap().1;

        // ── Removing `<app-asset-card>` drops that edge (fresh refs, not the stored ones) ──
        let mut engine = CommitEngine::new(4);
        let tx = engine.begin_tx(&mut store, "agent", "main").unwrap();
        let mut sv = head(&store).symbols[&section.symbol_id].clone();
        sv.body = sv.body.replace(
            "    <app-asset-card [asset]=\"a\" (selected)=\"select(a)\" />\n",
            "    <span>{{ a.name }}</span>\n",
        );
        sv.rehash();
        engine
            .stage_write(&store, &router, tx, sv, BTreeSet::new())
            .unwrap();
        engine.commit(&mut store, &router, tx).unwrap();
        let now = head(&store);
        assert_eq!(
            contract_targets(&now.symbols[&section.symbol_id]),
            BTreeSet::from([list.clone()])
        );
        assert!(!callers(&store, &card).contains(&section.symbol_id));

        // ── A new block rendering a child component and an Angular control-flow block ──
        let tx = engine.begin_tx(&mut store, "agent", "main").unwrap();
        let mut created = Vec::new();
        for (i, body) in [
            "<app-asset-card [asset]=\"featured()\" />\n",
            "@if (isSaving) {\n  <app-spinner />\n}\n",
        ]
        .into_iter()
        .enumerate()
        {
            let parsed = router.parse_symbol_in_language(LANGUAGE, body).unwrap();
            assert!(parsed.ok, "{body}: {:?}", parsed.syntax_error);
            let mut sv = now.symbols[&section.symbol_id].clone();
            sv.symbol_id = format!("{}_new{i}", section.symbol_id);
            sv.display_name = parsed.display_name.unwrap();
            sv.kind = parsed.kind.unwrap();
            sv.body = body.into();
            sv.refs = BTreeSet::new();
            sv.order_rank = section.order_rank + 1 + u64::try_from(i).unwrap();
            sv.rehash();
            created.push(sv.symbol_id.clone());
            engine
                .stage_create_symbol(&store, &router, tx, sv, None)
                .unwrap();
        }
        engine.commit(&mut store, &router, tx).unwrap();
        let now = head(&store);
        assert_eq!(
            contract_targets(&now.symbols[&created[0]]),
            BTreeSet::from([card.clone(), list.clone()])
        );
        let spinner_block = &now.symbols[&created[1]];
        assert_eq!(
            contract_targets(spinner_block),
            BTreeSet::from([list.clone()])
        );
        assert!(spinner_block.refs.contains(&DependencyEdge {
            to: "ng-selector:app-spinner".into(),
            kind: EdgeKind::Unresolved,
        }));
        assert!(callers(&store, &card).contains(&created[0]));

        // ── A template block and the component it renders, created in ONE tx ──
        let tx = engine.begin_tx(&mut store, "agent", "main").unwrap();
        let mut badge_tag = now.symbols[&created[0]].clone();
        badge_tag.symbol_id = format!("{}_badge", section.symbol_id);
        badge_tag.display_name = "app-badge".into();
        badge_tag.body = "<app-badge [count]=\"assets().length\" />\n".into();
        badge_tag.order_rank = section.order_rank + 8;
        badge_tag.rehash();
        engine
            .stage_create_symbol(&store, &router, tx, badge_tag.clone(), None)
            .unwrap();
        let (badge_ctr, badge_cls) = ts_class(
            "src/app/badge/badge.component.ts",
            "BadgeComponent",
            "@Component({ selector: 'app-badge', template: '{{ count }}' })\nexport class BadgeComponent {\n  @Input() count = 0;\n}",
        );
        let mut badge_ctr = badge_ctr;
        badge_ctr.members.clear();
        engine
            .stage_create_container(&store, tx, badge_ctr)
            .unwrap();
        engine
            .stage_create_symbol(&store, &router, tx, badge_cls.clone(), None)
            .unwrap();
        engine.commit(&mut store, &router, tx).unwrap();
        let now = head(&store);
        assert!(
            contract_targets(&now.symbols[&badge_tag.symbol_id]).contains(&badge_cls.symbol_id),
            "template staged before its component must still link: {:?}",
            now.symbols[&badge_tag.symbol_id].refs
        );

        // ── A git-sync style partial re-import keeps the Angular edges ──
        let mut partial = router
            .import_files(dir.to_str().unwrap(), &[NG_LIST_HTML.to_string()])
            .unwrap();
        router.link_partial_import(&now, &mut partial).unwrap();
        let re_section = ng_sym(&partial, NG_LIST_HTML, "section");
        assert_eq!(contract_targets(re_section), BTreeSet::from([card, list]));

        let _ = fs::remove_dir_all(&dir);
    }
}
