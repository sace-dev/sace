//! Language- and runner-specific test symbol and test-path classification.

use super::regex_escape;
use sace_engine::LanguageAdapter;
use sace_model::SymbolVersion;
use std::collections::BTreeSet;

/// The test runner owning a test symbol and the names selecting it, or `None` when `sv` (in
/// the container at `path`) is not a test. A test whose names cannot be derived yields
/// `Some((runner, []))`. PHP tests keep the adapter's `Class::method` name as their
/// `phpunit --filter` name. Go tests are top-level `Test*` / `Benchmark*` / `Fuzz*` /
/// `Example*` functions in `*_test.go` (runner `go`). Quint tests are `run` definitions in a
/// `.qnt` module (runner `quint`, see [`quint_file_filters`]).
pub fn classify_test(sv: &SymbolVersion, path: &str) -> Option<(&'static str, Vec<String>)> {
    classify_test_with(None, sv, path)
}

/// [`classify_test`] that also asks `adapter` whether a JVM symbol under `src/test/` is a test
/// by its language's syntax ([`LanguageAdapter::is_test`], e.g. a `@Test` annotation): the
/// runner layer owns runner selection and test names, never language syntax.
pub fn classify_test_with(
    adapter: Option<&dyn LanguageAdapter>,
    sv: &SymbolVersion,
    path: &str,
) -> Option<(&'static str, Vec<String>)> {
    if !sv.alive {
        return None;
    }
    let ext = path.rsplit_once('.').map_or("", |(_, e)| e);
    let file = path.rsplit('/').next().unwrap_or(path);
    let lang = sv.language.to_ascii_lowercase();
    if lang == "rust" || ext == "rs" {
        return rust_test_names(sv).map(|n| ("cargo", n));
    }
    if lang == "python" || ext == "py" {
        let stem = file.strip_suffix(".py").unwrap_or(file);
        let test_file = file == "tests.py" || stem.starts_with("test_") || stem.ends_with("_test");
        let named = sv.display_name.starts_with("test") || sv.display_name.starts_with("Test");
        return (test_file && named).then(|| ("pytest", vec![sv.display_name.clone()]));
    }
    if lang == "php" || ext == "php" {
        let test_file =
            file.ends_with("Test.php") || path.starts_with("tests/") || path.contains("/tests/");
        return (test_file && is_phpunit_test(sv))
            .then(|| ("phpunit", vec![sv.display_name.clone()]));
    }
    if lang == "go" || ext == "go" {
        if !file.ends_with("_test.go") {
            return None;
        }
        return go_test_name(sv).map(|name| ("go", vec![name]));
    }
    if matches!(ext, "java" | "kt" | "groovy" | "scala")
        && (path.starts_with("src/test/") || path.contains("/src/test/"))
        && (sv.kind == "test"
            || matches!(sv.kind.as_str(), "class" | "struct" | "object")
            || adapter.is_some_and(|adapter| adapter.is_test(sv)))
    {
        return Some(("gradle", vec![sv.display_name.clone()]));
    }
    if matches!(ext, "m" | "mm")
        && sv.display_name.contains("test")
        && path.split('/').any(|p| p.ends_with("Tests"))
    {
        return Some(("xcode", vec![sv.display_name.clone()]));
    }
    if lang == "quint" || ext == "qnt" {
        return quint_test_names(sv).map(|names| ("quint", names));
    }
    if lang == "swift" || ext == "swift" {
        return swift_test_names(sv, path).map(|names| ("swift", names));
    }
    let js = matches!(
        ext,
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"
    ) || lang.contains("script");
    if js {
        if sv.kind == "test" {
            return Some(("node", vec![sv.display_name.clone()]));
        }
        if !is_js_test_path(path) {
            return None;
        }
        return js_test_name(&sv.body).map(|n| ("node", n.into_iter().collect()));
    }
    None
}

/// Rust test names in `sv`: `[display_name]` for a test function, every function under a test
/// attribute for a test-bearing module / macro call (`mod tests`, `proptest! { .. }`).
fn rust_test_names(sv: &SymbolVersion) -> Option<Vec<String>> {
    let fns = rust_attributed_fns(&sv.body);
    if fns.is_empty() {
        return None;
    }
    if sv.kind == "function" {
        return Some(vec![sv.display_name.clone()]);
    }
    let names: BTreeSet<String> = fns.into_iter().flatten().collect();
    Some(names.into_iter().collect())
}

/// One entry per test attribute in `body`: the name of the next `fn` after it (`None` when none
/// follows).
fn rust_attributed_fns(body: &str) -> Vec<Option<String>> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(at) = rest.find("#[") {
        let after = &rest[at + 2..];
        let end = after.find([']', '(']).unwrap_or(after.len());
        let path: String = after[..end]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        rest = &after[end..];
        let last = path.rsplit("::").next().unwrap_or(&path);
        let is_test = last == "test"
            || last == "rstest"
            || last == "test_case"
            || last == "wasm_bindgen_test"
            || last == "quickcheck";
        if is_test {
            out.push(next_fn_name(rest));
        }
    }
    out
}

/// Identifier after the next `fn ` keyword in `text`.
fn next_fn_name(text: &str) -> Option<String> {
    let mut search = text;
    loop {
        let at = search.find("fn ")?;
        let boundary = at == 0
            || !search[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
        let tail = &search[at + 3..];
        if boundary {
            let name: String = tail
                .trim_start()
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            return (!name.is_empty()).then_some(name);
        }
        search = tail;
    }
}

/// `Some({name})` for a top-level test registration with a literal name, including Vitest's
/// conditional registrations. An unproven name yields `Some({})`.
pub(super) fn js_test_name(body: &str) -> Option<BTreeSet<String>> {
    let mut text = body.trim_start();
    for prefix in ["await ", "void "] {
        text = text.strip_prefix(prefix).unwrap_or(text).trim_start();
    }
    let callee_len = text
        .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .unwrap_or(text.len());
    let callee = &text[..callee_len];
    let base = callee.split('.').next().unwrap_or(callee);
    if !matches!(base, "test" | "it" | "describe" | "suite") {
        return None;
    }
    let args = text[callee_len..]
        .trim_start()
        .strip_prefix('(')?
        .trim_start();
    let args = if matches!(callee.rsplit('.').next(), Some("skipIf" | "runIf")) {
        // Vitest takes the condition in a separate call before the name and body.
        let Some(args) = conditional_test_arguments(args) else {
            return Some(BTreeSet::new());
        };
        args
    } else {
        args
    };
    let mut names = BTreeSet::new();
    if let Some(quote) = args
        .chars()
        .next()
        .filter(|q| matches!(q, '"' | '\'' | '`'))
    {
        let lit = &args[quote.len_utf8()..];
        if let Some(end) = lit.find(quote) {
            let name = &lit[..end];
            let after = lit[end + quote.len_utf8()..].trim_start();
            if !name.is_empty()
                && !name.contains(['\\', '\n', '\r'])
                && !name.contains("${")
                && after.starts_with([',', ')'])
            {
                names.insert(name.to_string());
            }
        }
    }
    Some(names)
}

/// Skip the condition's balanced call. Unsupported lexical forms leave the name unproven.
fn conditional_test_arguments(mut condition: &str) -> Option<&str> {
    let mut depth = 1usize;
    while let Some(ch) = condition.chars().next() {
        let tail = &condition[ch.len_utf8()..];
        condition = match ch {
            '(' => {
                depth += 1;
                tail
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return tail.trim_start().strip_prefix('(').map(str::trim_start);
                }
                tail
            }
            '\'' | '"' => after_quoted_condition_text(tail, ch)?,
            '/' => {
                if let Some(comment) = tail.strip_prefix('*') {
                    comment.split_once("*/")?.1
                } else {
                    tail.strip_prefix('/')?
                        .split_once(['\n', '\r', '\u{2028}', '\u{2029}'])?
                        .1
                }
            }
            // Template substitutions or JSX text may contain unmatched parentheses.
            '`' | '<' => return None,
            _ => tail,
        };
    }
    None
}

fn after_quoted_condition_text(text: &str, quote: char) -> Option<&str> {
    let mut chars = text.char_indices();
    while let Some((index, ch)) = chars.next() {
        if ch == quote {
            return Some(&text[index + ch.len_utf8()..]);
        }
        if ch == '\\' {
            chars.next()?;
        }
    }
    None
}

/// The `go test -run` name of Go symbol `sv` (in a `*_test.go` file) when it is a function `go
/// test` runs: a top-level (receiver-less) `func` named `Test` / `Benchmark` / `Fuzz` /
/// `Example` optionally followed by a name that does not start with a lowercase letter
/// (`TestFoo`, `Test_foo`, `Test`; never `Testify`). Qualified display names (`pkg.TestFoo`)
/// keep their last segment. Testify suite methods (`func (s *S) TestX`) are not selectable by
/// `-run` alone, so they yield `None` (a seed there falls back via its test-file path).
fn go_test_name(sv: &SymbolVersion) -> Option<String> {
    if sv.kind == "method" {
        return None;
    }
    let name = sv
        .display_name
        .rsplit('.')
        .next()
        .unwrap_or(&sv.display_name);
    let named = ["Test", "Benchmark", "Fuzz", "Example"]
        .iter()
        .any(|prefix| {
            name.strip_prefix(prefix)
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_lowercase()))
        });
    if !named {
        return None;
    }
    let mut rest = sv.body.as_str();
    while let Some(at) = rest.find("func") {
        let tail = &rest[at + "func".len()..];
        let boundary = rest[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        let declared = tail
            .strip_prefix(char::is_whitespace)
            .map(str::trim_start)
            .and_then(|t| t.strip_prefix(name))
            .is_some_and(|t| t.trim_start().starts_with('('));
        if boundary && declared {
            return Some(name.to_string());
        }
        rest = tail;
    }
    None
}

/// `quint test --match` names of a Quint `run` definition (`kind == "run"`): `[run_name]`, or
/// `[]` (no derivable filter: the plan then falls back to a full run) when the name is not a
/// plain Quint identifier. `None` for every other Quint declaration (`val`, `def`, `action`, ...).
fn quint_test_names(sv: &SymbolVersion) -> Option<Vec<String>> {
    if sv.kind != "run" {
        return None;
    }
    let name = sv
        .display_name
        .rsplit("::")
        .next()
        .unwrap_or(&sv.display_name);
    let ident = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    Some(if ident {
        vec![name.to_string()]
    } else {
        Vec::new()
    })
}

/// Whether the PHP symbol `sv` (in a test file) is a method `PHPUnit` runs as a test: named
/// `test*` (`test_x` / `testX`) or marked `#[Test]` / `@test`, and declared public and
/// non-static. Accepts both qualified (`ClassName::test_x`, as the PHP adapter emits) and bare
/// method names.
fn is_phpunit_test(sv: &SymbolVersion) -> bool {
    let qualified = sv.display_name.rsplit_once("::");
    let method = sv.kind == "method" || (sv.kind == "function" && qualified.is_some());
    if !method {
        return false;
    }
    let short = qualified.map_or(sv.display_name.as_str(), |(_, m)| m);
    let named = short.starts_with("test");
    let marked = has_php_test_marker(&sv.body) || has_php_test_marker(&sv.doc);
    if !(named || marked) {
        return false;
    }
    // No parsable declaration: trust the name / marker (a filter naming no test is harmless).
    php_method_modifiers(&sv.body, short).is_none_or(|mods| {
        !mods.iter().any(|m| {
            matches!(
                m.to_ascii_lowercase().as_str(),
                "private" | "protected" | "static" | "abstract"
            )
        })
    })
}

/// Whether `text` carries a `PHPUnit` test marker: an `@test` docblock tag (not `@testdox` /
/// `@testWith`) or a `#[Test]` attribute (also `#[\PHPUnit\Framework\Attributes\Test]` and
/// grouped `#[Test, Group('x')]`).
fn has_php_test_marker(text: &str) -> bool {
    let tag = text.match_indices("@test").any(|(at, tag)| {
        text.get(at + tag.len()..)
            .and_then(|rest| rest.chars().next())
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'))
    });
    tag || text.split("#[").skip(1).any(|group| {
        group
            .split(']')
            .next()
            .unwrap_or_default()
            .split(',')
            .any(|item| {
                let item = item.trim();
                let leaf = item.rsplit('\\').next().unwrap_or(item);
                leaf == "Test" || leaf.starts_with("Test(")
            })
    })
}

/// The modifier keywords (`public`, `static`, ...) of the `function name(` declaration in the
/// PHP `body` (only its header, never closures in the method body), or `None` when `body`
/// declares no such function.
fn php_method_modifiers<'a>(body: &'a str, name: &str) -> Option<Vec<&'a str>> {
    let mut rest = body;
    while let Some((head, tail)) = rest.split_once("function") {
        let decl = tail.trim_start().trim_start_matches('&').trim_start();
        let declares = decl
            .strip_prefix(name)
            .is_some_and(|after| after.trim_start().starts_with('('));
        if declares {
            let start = head
                .rfind(['\n', ']', '/', ';', '{', '}'])
                .map_or(0, |i| i + 1);
            return Some(
                head.get(start..)
                    .unwrap_or_default()
                    .split_whitespace()
                    .collect(),
            );
        }
        rest = tail;
    }
    None
}

/// Whether `path` names a test file or lives under a test directory (`tests/`, `test/`,
/// `__tests__/`, `*Test.php`, `*_test.*`, `*_spec.*`, `*.test.*`, `*.spec.*`, `test_*.py`,
/// `tests.rs`). A seed there selecting no test fails safe (see [`find_impacted_tests`]).
/// Swift test names in `sv` (in the container at `path`), as `swift test --filter` names
/// (`Suite.method` when the adapter qualifies the method, `::` / `/` separators normalized to
/// `.`, any `(..)` signature suffix dropped): a Swift Testing `@Test` function / method (any
/// file), an `XCTestCase` `func test*()` instance method without parameters (test files only),
/// or a test-bearing type (an `XCTestCase` subclass, an `@Suite`, a type declaring `@Test`
/// functions, or a test-file type / extension declaring `XCTest` methods), which selects all of
/// its tests by its own name. `None` for anything else.
fn swift_test_names(sv: &SymbolVersion, path: &str) -> Option<Vec<String>> {
    let raw = sv.display_name.split('(').next().unwrap_or_default().trim();
    let name = raw.replace("::", ".").replace('/', ".");
    if name.is_empty() {
        return None;
    }
    let header = sv.body.split('{').next().unwrap_or_default();
    let test_file = is_test_path(path);
    let is_test = match sv.kind.as_str() {
        "function" | "method" => {
            let short = name.rsplit('.').next().unwrap_or_default();
            has_swift_attr(header, "Test")
                || has_swift_attr(&sv.doc, "Test")
                || (test_file && short.starts_with("test") && swift_xctest_method(&sv.body, short))
        }
        "class" | "struct" | "actor" | "enum" | "extension" => {
            let xctest_case = header
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|word| word == "XCTestCase");
            xctest_case
                || has_swift_attr(header, "Suite")
                || has_swift_attr(&sv.doc, "Suite")
                || has_swift_attr(&sv.body, "Test")
                || (test_file && swift_declares_xctest(&sv.body))
        }
        _ => false,
    };
    is_test.then(|| vec![name])
}

/// Whether `text` carries the Swift attribute `@<attr>` (bare or with arguments, e.g.
/// `@Test("adds", .tags(.fast))`), never a longer identifier such as `@TestFixture`.
fn has_swift_attr(text: &str, attr: &str) -> bool {
    let needle = format!("@{attr}");
    text.match_indices(needle.as_str()).any(|(at, m)| {
        text.get(at + m.len()..)
            .and_then(|rest| rest.chars().next())
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
    })
}

/// Whether the `func name(` declaration in the Swift `body` is one `XCTest` runs: no
/// parameters and no `static` / `class` / `private` / `fileprivate` modifier. `true` when `body`
/// declares no such function (trust the name: a filter naming no test is harmless).
fn swift_xctest_method(body: &str, name: &str) -> bool {
    let mut rest = body;
    while let Some((head, tail)) = rest.split_once("func ") {
        rest = tail;
        let Some(params) = tail
            .trim_start()
            .strip_prefix(name)
            .and_then(|after| after.trim_start().strip_prefix('('))
        else {
            continue;
        };
        let start = head.rfind(['\n', ';', '{', '}', ')']).map_or(0, |i| i + 1);
        let excluded = head
            .get(start..)
            .unwrap_or_default()
            .split_whitespace()
            .any(|m| matches!(m, "static" | "class" | "private" | "fileprivate"));
        return !excluded && params.trim_start().starts_with(')');
    }
    true
}

/// Whether the Swift type `body` declares an `XCTest` method (`func test*()`, see
/// [`swift_xctest_method`]).
fn swift_declares_xctest(body: &str) -> bool {
    body.split("func ").skip(1).any(|tail| {
        let name: String = tail
            .trim_start()
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        name.starts_with("test") && swift_xctest_method(body, &name)
    })
}

/// The `swift test --filter` regex selecting the Swift test `name` (`Suite.method`): each
/// `.`-separated segment escaped and joined by `[./]`, so it matches both the `XCTest`
/// specifier `<Target>.Suite/method` and the Swift Testing id `<Module>.Suite/method()`.
pub(super) fn swift_filter_regex(name: &str) -> String {
    name.split('.')
        .map(regex_escape)
        .collect::<Vec<_>>()
        .join("[./]")
}

/// Whether `path` names a test file or lives under a test directory (`tests/`, `test/`,
/// `__tests__/`, `*Test.php`, `*_test.*`, `*_spec.*`, `*.test.*`, `*.spec.*`, `test_*.py`,
/// `tests.rs`). A seed there selecting no test fails safe (see [`find_impacted_tests`]).
pub(super) fn is_test_path(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    let (stem, ext) = file.split_once('.').unwrap_or((file, ""));
    let in_test_dir = path
        .split('/')
        .rev()
        .skip(1)
        .any(|dir| matches!(dir, "tests" | "test" | "__tests__"));
    in_test_dir
        || file.ends_with("Test.php")
        || file.contains(".test.")
        || file.contains(".spec.")
        || stem.ends_with("_test")
        || stem.ends_with("_spec")
        || stem == "tests"
        || (ext == "py" && (stem.starts_with("test_") || stem == "tests"))
        || (ext == "swift" && is_swift_test_path(path, stem))
}

/// Whether the Swift file `path` (file stem `stem`) is test code: `*Tests.swift` /
/// `*Test.swift`, or under a `SwiftPM` / Xcode test target directory (`Tests/`, `*Tests/`).
fn is_swift_test_path(path: &str, stem: &str) -> bool {
    stem.ends_with("Tests")
        || stem.ends_with("Test")
        || path
            .split('/')
            .rev()
            .skip(1)
            .any(|dir| dir.ends_with("Tests"))
}

pub(crate) fn is_js_test_path(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    [".test.", ".spec.", "_test.", "_spec."]
        .iter()
        .any(|part| file.contains(part))
        || file
            .split_once('.')
            .is_some_and(|(stem, _)| matches!(stem, "test" | "spec"))
        || path.split('/').any(|p| p == "__tests__")
}
