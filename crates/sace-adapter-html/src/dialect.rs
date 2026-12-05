//! Source dialects handled by the adapter: HTML5 (`.html`, `.htm`), SVG as XML (`.svg`) and
//! Laravel Blade templates (`.blade.php`, HTML5 plus directives, echoes and components).

/// The markup dialect of one file, chosen by its file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Dialect {
    /// HTML5: case-insensitive tag names, void elements, raw-text `<script>` / `<style>`.
    Html,
    /// SVG parsed as XML: case-sensitive tag names, no void elements, quoted attributes only.
    Svg,
    /// Laravel Blade: HTML5 plus `@directives`, `{{ echoes }}`, `{{-- comments --}}` and
    /// `<x-components>`.
    Blade,
}

impl Dialect {
    /// Dialect of repo-relative `path` (`.blade.php` is tested before any `.php` handling), or
    /// `None` when the file is not markup this adapter owns.
    pub fn from_path(path: &str) -> Option<Self> {
        let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let lower = file.to_ascii_lowercase();
        let stem_ok = |ext: &str| lower.len() > ext.len() && lower.ends_with(ext);
        if stem_ok(".blade.php") {
            Some(Self::Blade)
        } else if stem_ok(".html") || stem_ok(".htm") {
            Some(Self::Html)
        } else if stem_ok(".svg") {
            Some(Self::Svg)
        } else {
            None
        }
    }

    /// Best-effort dialect of a lone symbol body whose file path is unknown (`parse_symbol`):
    /// Blade when it holds an echo, a Blade comment or a line-leading known directive, else HTML
    /// (the HTML rules accept every SVG body too).
    pub fn sniff(body: &str) -> Self {
        if Self::looks_angular(body) {
            return Self::Html;
        }
        if body.contains("{{") || body.contains("{!!") {
            return Self::Blade;
        }
        let leading_directive = body.lines().any(|line| {
            line.trim_start().strip_prefix('@').is_some_and(|rest| {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                let args = rest[name.len()..]
                    .trim_start()
                    .starts_with('(')
                    .then_some("x");
                crate::blade::Role::of(&name, args).is_known()
            })
        });
        if leading_directive {
            Self::Blade
        } else {
            Self::Html
        }
    }

    /// Whether `body` uses Angular template syntax Blade never produces: a `(event)="..."`,
    /// `[prop]="..."` or `[(model)]="..."` binding, a `*ngX` structural directive, or a
    /// line-leading built-in control-flow block (`@if (...) {`, `} @else {`, `@for (...) {`).
    pub fn looks_angular(body: &str) -> bool {
        if body.contains(" *ng") || body.contains("\t*ng") || body.contains("\n*ng") {
            return true;
        }
        let bytes = body.as_bytes();
        let binding = body
            .match_indices("=\"")
            .chain(body.match_indices("='"))
            .any(|(eq, _)| {
                let close = eq
                    .checked_sub(1)
                    .and_then(|k| bytes.get(k).map(|c| (k, *c)));
                let Some((close_at, close)) = close.filter(|(_, c)| matches!(c, b')' | b']'))
                else {
                    return false;
                };
                let open = if close == b')' { b'(' } else { b'[' };
                let mut k = close_at;
                while k > 0
                    && (bytes[k - 1].is_ascii_alphanumeric()
                        || matches!(bytes[k - 1], b'.' | b'-' | b'_' | b'@' | b'$'))
                {
                    k -= 1;
                }
                k < close_at
                    && k > 0
                    && bytes[k - 1] == open
                    && k > 1
                    && (bytes[k - 2].is_ascii_whitespace()
                        || (open == b'(' && bytes[k - 2] == b'['))
            });
        binding
            || body.lines().any(|line| {
                let l = line.trim_start();
                let l = l.strip_prefix('}').map_or(l, str::trim_start);
                let Some(rest) = l.strip_prefix('@') else {
                    return false;
                };
                let name: String = rest.chars().take_while(char::is_ascii_alphabetic).collect();
                if !matches!(
                    name.as_str(),
                    "if" | "else"
                        | "for"
                        | "switch"
                        | "case"
                        | "default"
                        | "defer"
                        | "empty"
                        | "placeholder"
                        | "loading"
                        | "error"
                ) {
                    return false;
                }
                let mut after = rest[name.len()..].trim_start();
                if name == "else" {
                    after = after.strip_prefix("if").map_or(after, str::trim_start);
                }
                if after.starts_with('(') {
                    let mut depth = 0usize;
                    let mut end = None;
                    for (k, c) in after.char_indices() {
                        match c {
                            '(' => depth += 1,
                            ')' => {
                                depth = depth.saturating_sub(1);
                                if depth == 0 {
                                    end = Some(k + 1);
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    after = end.map_or("", |e| after[e..].trim_start());
                }
                after.starts_with('{') && !after.starts_with("{{")
            })
    }

    /// Stable lowercase name (`html`, `svg`, `blade`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Html => "html",
            Self::Svg => "svg",
            Self::Blade => "blade",
        }
    }

    /// XML rules: case-sensitive names, no void elements, no optional end tags, quoted
    /// attribute values, one `<svg>` root element.
    pub fn is_xml(self) -> bool {
        self == Self::Svg
    }

    /// Whether Blade constructs (`@directive`, `{{ }}`, `{!! !!}`, `{{-- --}}`) are lexed.
    pub fn has_blade(self) -> bool {
        self == Self::Blade
    }

    /// Element name as compared by this dialect: ASCII-lowercased for HTML / Blade, verbatim
    /// for SVG (`linearGradient`, `clipPath`).
    pub fn fold(self, name: &str) -> String {
        if self.is_xml() {
            name.to_string()
        } else {
            name.to_ascii_lowercase()
        }
    }

    /// HTML5 void element (never has content or an end tag). Always `false` for SVG.
    pub fn is_void(self, name: &str) -> bool {
        !self.is_xml() && crate::mdn_data::VOID_ELEMENTS.binary_search(&name).is_ok()
    }

    /// Element whose content is raw text up to its own end tag (no markup inside).
    pub fn is_raw_text(self, name: &str) -> bool {
        matches!(name, "script" | "style")
            || (!self.is_xml()
                && crate::mdn_data::RAW_TEXT_ELEMENTS
                    .binary_search(&name)
                    .is_ok())
    }

    /// HTML5 element whose end tag may be omitted (`<p>`, `<li>`, table rows / cells, ...): it
    /// is closed implicitly by a sibling start tag or by its parent's end tag. `html`, `head`
    /// and `body` are deliberately NOT optional here: a file that opens them must close them.
    pub fn has_optional_end(self, name: &str) -> bool {
        !self.is_xml()
            && matches!(
                name,
                "p" | "li"
                    | "dt"
                    | "dd"
                    | "option"
                    | "optgroup"
                    | "tr"
                    | "td"
                    | "th"
                    | "thead"
                    | "tbody"
                    | "tfoot"
                    | "colgroup"
                    | "caption"
                    | "rt"
                    | "rp"
            )
    }

    /// Whether start tag `next` implicitly closes the open element `open` (HTML5 optional end
    /// tag rules, simplified to the direct-sibling cases).
    pub fn closes_on_start(self, open: &str, next: &str) -> bool {
        if !self.has_optional_end(open) {
            return false;
        }
        match open {
            "p" => matches!(
                next,
                "address"
                    | "article"
                    | "aside"
                    | "blockquote"
                    | "details"
                    | "dialog"
                    | "div"
                    | "dl"
                    | "fieldset"
                    | "figcaption"
                    | "figure"
                    | "footer"
                    | "form"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "header"
                    | "hgroup"
                    | "hr"
                    | "main"
                    | "menu"
                    | "nav"
                    | "ol"
                    | "p"
                    | "pre"
                    | "section"
                    | "table"
                    | "ul"
            ),
            "li" => next == "li",
            "dt" | "dd" => matches!(next, "dt" | "dd"),
            "option" => matches!(next, "option" | "optgroup"),
            "optgroup" => next == "optgroup",
            "tr" => matches!(next, "tr" | "tbody" | "thead" | "tfoot"),
            "td" | "th" => matches!(next, "td" | "th" | "tr" | "tbody" | "thead" | "tfoot"),
            "thead" | "tbody" | "tfoot" => matches!(next, "tbody" | "tfoot"),
            "rt" | "rp" => matches!(next, "rt" | "rp"),
            "colgroup" | "caption" => !matches!(next, "col"),
            _ => false,
        }
    }

    /// Document wrapper element at the current nesting: `html` at the top and `body` directly
    /// under it (or at the top) for HTML / Blade; the root `svg` for SVG. Wrappers are not
    /// symbols: their children are.
    pub fn is_wrapper(self, name: &str, open: &[String]) -> bool {
        if self.is_xml() {
            return name == "svg" && open.is_empty();
        }
        match name {
            "html" => open.is_empty(),
            "body" => open.is_empty() || (open.len() == 1 && open[0] == "html"),
            _ => false,
        }
    }
}

/// Whether repo-relative `path` is a file this adapter imports (`.html`, `.htm`, `.svg`,
/// The nearest namespace root or HTML integration point determines child element rules.
pub(crate) fn in_foreign<'a>(mut ancestors: impl Iterator<Item = &'a str>) -> bool {
    ancestors
        .find_map(|name| match name {
            "svg" | "math" => Some(true),
            "foreignobject" | "annotation-xml" | "mi" | "mo" | "mn" | "ms" | "mtext" => Some(false),
            _ => None,
        })
        .unwrap_or(false)
}

/// `.blade.php`; a plain `.php` file is not markup).
pub fn is_html_path(path: &str) -> bool {
    Dialect::from_path(path).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions_route_blade_before_php() {
        assert_eq!(Dialect::from_path("a/index.html"), Some(Dialect::Html));
        assert_eq!(Dialect::from_path("A/INDEX.HTM"), Some(Dialect::Html));
        assert_eq!(Dialect::from_path("icons/x.svg"), Some(Dialect::Svg));
        assert_eq!(
            Dialect::from_path("resources/views/welcome.blade.php"),
            Some(Dialect::Blade)
        );
        assert_eq!(Dialect::from_path("app/Http/Kernel.php"), None);
        assert_eq!(Dialect::from_path(".html"), None);
        assert_eq!(Dialect::from_path("notes.md"), None);
        assert!(is_html_path("x.blade.php") && !is_html_path("x.php"));
    }

    #[test]
    fn element_rules() {
        let h = Dialect::Html;
        assert!(h.is_void("br") && !Dialect::Svg.is_void("br"));
        assert!(h.is_raw_text("script") && h.is_raw_text("title"));
        assert!(Dialect::Svg.is_raw_text("style") && !Dialect::Svg.is_raw_text("title"));
        assert!(h.closes_on_start("p", "div") && !h.closes_on_start("p", "span"));
        assert!(h.closes_on_start("li", "li") && !h.closes_on_start("div", "div"));
        assert!(!Dialect::Svg.closes_on_start("p", "p"));
        assert_eq!(Dialect::Svg.fold("linearGradient"), "linearGradient");
        assert_eq!(h.fold("DIV"), "div");
        assert!(h.is_wrapper("body", &["html".to_string()]));
        assert!(!h.is_wrapper("body", &["html".to_string(), "main".to_string()]));
        assert!(Dialect::Svg.is_wrapper("svg", &[]) && !Dialect::Svg.is_wrapper("g", &[]));
    }

    #[test]
    fn sniffs_blade_bodies() {
        assert_eq!(Dialect::sniff("<p>{{ $x }}</p>"), Dialect::Blade);
        assert_eq!(
            Dialect::sniff("@section('a')\n<p></p>\n@endsection\n"),
            Dialect::Blade
        );
        assert_eq!(
            Dialect::sniff("<style>@media print {}</style>"),
            Dialect::Html
        );
        assert_eq!(
            Dialect::sniff("<a href=\"mailto:a@b.c\">m</a>"),
            Dialect::Html
        );
    }

    #[test]
    fn sniffs_angular_templates_as_html() {
        for body in [
            "<button (click)=\"onSave()\">{{ label }}</button>",
            "<app-card [asset]=\"a\" [(ngModel)]=\"q\"></app-card>",
            "<li *ngFor=\"let x of xs\">{{ x }}</li>",
            "@if (loading()) {\n  <p>{{ msg }}</p>\n} @else {\n  <p>ok</p>\n}\n",
            "@for (a of assets(); track a.id) {\n  <app-card />\n}\n",
            "} @else if (x) {\n<b>{{ y }}</b>",
            "@defer {\n  <app-chart />\n}",
        ] {
            assert!(Dialect::looks_angular(body), "{body}");
            assert_eq!(Dialect::sniff(body), Dialect::Html, "{body}");
        }
        for body in [
            "<p>{{ $x }}</p>",
            "@if ($a) {{ $b }} @endif",
            "@section('a')\n<p>{{ $x }}</p>\n@endsection\n",
            "<x-alert :type=\"$t\" @click=\"open = true\" />",
            "<a href=\"x\" title=\"(a)\">[b]</a>",
        ] {
            assert!(!Dialect::looks_angular(body), "{body}");
        }
    }
}
