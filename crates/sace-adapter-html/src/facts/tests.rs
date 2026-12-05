use super::*;

#[test]
fn html_contract_refs_and_doc() {
    let body = "<section id=\"hero\" class=\"big {{ $x }} hero\">\n  <h2>Welcome <b>home</b></h2>\n  <template id=\"row\"><tr></tr></template>\n  <form name=\"login\" action=\"/login\" method=\"POST\"><label for=\"user\">U</label><input id=\"user\"></form>\n  <a href=\"#top\">top</a> <a href=\"docs/a.html?x=1#s\">a</a> <a href=\"https://x.y/\">x</a>\n  <img srcset=\"a.png 1x, b.png 2x\" src=\"/img/c.png\">\n</section>\n";
    let f = Facts::of(body, Dialect::Html);
    let ids: Vec<&str> = f.ids.iter().map(|(i, _)| i.as_str()).collect();
    assert_eq!(ids, ["hero", "row", "user"]);
    assert!(f.surface.contains("template #row"));
    assert!(f.surface.contains("form login action=/login method=post"));
    let refs: Vec<&str> = f.id_refs.iter().map(|(i, _, _)| i.as_str()).collect();
    assert_eq!(refs, ["user", "top"]);
    assert_eq!(
        f.urls.iter().map(String::as_str).collect::<Vec<_>>(),
        ["/img/c.png", "/login", "a.png", "b.png", "docs/a.html"]
    );
    assert!(f.classes.contains("big") && f.classes.contains("hero") && f.classes.len() == 2);
    assert_eq!(f.doc, "Welcome home");
    assert_eq!(
        f.contract_surface("element", "section").lines().next(),
        Some("element section")
    );
}

#[test]
fn svg_defs_symbols_and_paint_refs() {
    let body = "<defs><linearGradient id=\"g\"/><clipPath id=\"c\"></clipPath></defs><symbol id=\"s\"/><use href=\"#s\"/><rect fill=\"url(#g)\" style=\"clip-path: url('#c')\"/><style>.a{fill:url(#g)}</style>";
    let f = Facts::of(body, Dialect::Svg);
    assert!(f.surface.contains("svg-def #g") && f.surface.contains("svg-def #c"));
    assert!(f.surface.contains("svg-symbol #s") && !f.surface.contains("svg-def #s"));
    let strict: Vec<&str> = f
        .id_refs
        .iter()
        .filter(|r| r.2)
        .map(|r| r.0.as_str())
        .collect();
    assert_eq!(strict, ["s", "g", "c", "g"]);
}

#[test]
fn blade_views_sections_props_and_routes() {
    let body = "@extends('layouts.app')\n@section('content')\n<x-alert type=\"info\"/><x-slot:title>T</x-slot:title><x-forms.input name=\"q\"/>\n@include('partials.nav', ['a' => 1])\n<a href=\"{{ route('home') }}\">h</a><link href=\"{{ asset('css/app.css') }}\">\n@vite(['resources/js/app.js'])\n@yield('sub')\n@stack('scripts')\n@push('scripts') x @endpush\n@props(['type' => 'info', 'message'])\n@endsection\n";
    let f = Facts::of(body, Dialect::Blade);
    let views: Vec<String> = f.views.iter().map(|(k, v)| format!("{k}:{v}")).collect();
    assert_eq!(
        views,
        [
            "component:alert",
            "component:forms.input",
            "extends:layouts.app",
            "include:partials.nav"
        ]
    );
    assert!(f.routes.contains("home"));
    assert!(f.urls.contains("css/app.css") && f.urls.contains("resources/js/app.js"));
    for line in [
        "blade-extends layouts.app",
        "blade-section content",
        "blade-slot title",
        "blade-yield sub",
        "blade-stack scripts",
        "blade-push scripts",
        "blade-props message, type",
    ] {
        assert!(f.surface.contains(line), "{line}: {:?}", f.surface);
    }
    assert!(f.fills.contains(&("section".into(), "content".into())));
    assert!(
        f.slots_exposed
            .contains(&("stack".into(), "scripts".into()))
    );
    assert_eq!(f.doc, "@extends('layouts.app')");
    let head = Facts::of("<head><title> My  Page </title></head>", Dialect::Html);
    assert_eq!(head.doc, "My Page");
}

#[test]
fn angular_extraction_never_panics_on_any_prefix() {
    let s = "<ss-x [a]=\"b['é']\" (c)=\"d.e(`ü`)\" *ngFor=\"let i of xs; trackBy: f; index as j\" #r>{{ i<2 | p:'ü' }}</ss-x>\n@if (a(); as v) { <app-é [x]=\"v\" /> } @else if (b) {} @for (y of ys(); track y.id; let k = $index) {} @switch (m) { @case ('é') {} } @defer (when ok) {} @let n = 'ü'; {{ n ";
    for (cut, _) in s.char_indices() {
        let f = Facts::of(&s[..cut], Dialect::Html);
        assert!(f.ng_members.len() <= angular::CAP && f.ng_selectors.len() <= angular::CAP);
    }
    let all = Facts::of(s, Dialect::Html);
    assert!(all.ng_members.contains("xs") && all.ng_members.contains("ys"));
    assert!(!all.ng_members.contains("i") && !all.ng_members.contains("v"));
}

#[test]
fn angular_bindings_and_child_components() {
    let body = "<section class=\"assets\">\n  <ss-header [title]=\"pageTitle\" (logout)=\"auth.logout()\"></ss-header>\n  <input #searchInput [(ngModel)]=\"query\" (keyup.enter)=\"search(searchInput.value)\" [disabled]=\"isSaving\">\n  <button type=\"button\" (click)=\"onSave($event)\" [class.active]=\"isActive\" title=\"{{ saveLabel }}\">Save</button>\n  <div *ngIf=\"show; else empty\">{{ total() | number }}</div>\n  <ng-template #empty><p>None</p></ng-template>\n  <app-asset-card *ngFor=\"let item of items; trackBy: trackById\" [asset]=\"item\" (selected)=\"select(item)\"></app-asset-card>\n  <ng-container *ngTemplateOutlet=\"tpl\"></ng-container>\n</section>\n";
    let f = Facts::of(body, Dialect::Html);
    assert_eq!(
        f.ng_members.iter().map(String::as_str).collect::<Vec<_>>(),
        [
            "auth",
            "isActive",
            "isSaving",
            "items",
            "logout",
            "onSave",
            "pageTitle",
            "query",
            "saveLabel",
            "search",
            "select",
            "show",
            "total",
            "tpl",
            "trackById"
        ]
    );
    assert_eq!(
        f.ng_selectors
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["app-asset-card", "ss-header"]
    );
    let flow = Facts::of(
        "@if (isLoading()) {\n  <app-spinner />\n} @else {\n  <app-asset-list [assets]=\"assets()\" />\n}\n",
        Dialect::Html,
    );
    assert_eq!(
        flow.ng_members
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["assets", "isLoading"]
    );
    assert!(
        flow.ng_selectors.contains("app-spinner") && flow.ng_selectors.contains("app-asset-list")
    );
    // Blade and SVG never produce Angular references.
    let blade = Facts::of(
        "<x-alert :type=\"$t\"/><my-el>{{ $x }}</my-el>",
        Dialect::Blade,
    );
    assert!(blade.ng_members.is_empty() && blade.ng_selectors.is_empty());
}
