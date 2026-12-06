//! Deterministic, language-aware identifier rewriting for refactoring `rename_symbol`.
//!
//! [`rename_identifier_in_code`] renames every whole-identifier token equal to `old_name` in a
//! declaration body while leaving comments and string / char / template literal TEXT alone
//! (code embedded in literals — JS/TS `${...}`, Python f-string `{...}` — IS rewritten). It is a
//! lexer, not a parser: shadowing locals named like the target are renamed too, which is why
//! callers re-validate every rewritten symbol through the adapter before commit. Adapters that
//! want a full AST rename can override at the `LanguageAdapter` level later; this is the
//! language-agnostic default.

/// Lexical flavour of a language's comments and literals.
#[derive(Debug, Clone, Copy, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one orthogonal lexical feature per flag; an enum-set would only obscure them"
)]
struct Syntax {
    /// `// line` and `/* block */` comments.
    slash_comments: bool,
    /// Block comments nest (`/* /* */ */`, Rust).
    nested_block_comments: bool,
    /// `# line` comments (Python, Ruby, shell, TOML, YAML).
    hash_comments: bool,
    /// `'...'` is a string / char literal with backslash escapes.
    single_quote_strings: bool,
    /// Rust: `'x'` / `'\n'` are char literals, `'a` is a lifetime / label (never renamed).
    rust_quotes: bool,
    /// Rust raw / byte strings: `r"..."`, `r#"..."#`, `b"..."`, `br#"..."#`.
    rust_raw_strings: bool,
    /// JS/TS template literals: `` `text ${code} text` ``.
    template_literals: bool,
    /// Go raw strings: `` `...` `` (no escapes, no interpolation).
    raw_backticks: bool,
    /// Python `'''...'''` / `"""..."""`.
    triple_quotes: bool,
    /// Python string prefixes (`r`, `b`, `f`, `rb`, `fr`, ...); `f` strings interpolate `{...}`.
    python_prefixes: bool,
    /// `$` is an identifier character (JS/TS, PHP-ish).
    dollar_idents: bool,
}

fn syntax_for(language: &str) -> Syntax {
    let lang = language.to_ascii_lowercase();
    match lang.as_str() {
        "typescript" | "javascript" | "ts" | "js" | "tsx" | "jsx" => Syntax {
            slash_comments: true,
            single_quote_strings: true,
            template_literals: true,
            dollar_idents: true,
            ..Syntax::default()
        },
        "rust" | "rs" => Syntax {
            slash_comments: true,
            nested_block_comments: true,
            rust_quotes: true,
            rust_raw_strings: true,
            ..Syntax::default()
        },
        "python" | "py" => Syntax {
            hash_comments: true,
            single_quote_strings: true,
            triple_quotes: true,
            python_prefixes: true,
            ..Syntax::default()
        },
        "go" => Syntax {
            slash_comments: true,
            single_quote_strings: true,
            raw_backticks: true,
            ..Syntax::default()
        },
        "ruby" | "rb" | "shell" | "sh" | "bash" | "zsh" | "perl" | "toml" | "yaml" | "yml"
        | "r" => Syntax {
            hash_comments: true,
            single_quote_strings: true,
            ..Syntax::default()
        },
        // C, C++, Java, Kotlin, C#, Swift, Scala, mock, unknown: C-like.
        _ => Syntax {
            slash_comments: true,
            single_quote_strings: true,
            ..Syntax::default()
        },
    }
}

fn is_ident_start(c: char, syn: Syntax) -> bool {
    c == '_' || c.is_alphabetic() || (syn.dollar_idents && c == '$')
}

fn is_ident_continue(c: char, syn: Syntax) -> bool {
    c == '_' || c.is_alphanumeric() || (syn.dollar_idents && c == '$')
}

/// Whether `name` is a single identifier token in `language`.
pub fn is_identifier(language: &str, name: &str) -> bool {
    let syn = syntax_for(language);
    let mut chars = name.chars();
    chars.next().is_some_and(|c| is_ident_start(c, syn)) && chars.all(|c| is_ident_continue(c, syn))
}

struct Lexer<'a> {
    s: Vec<char>,
    i: usize,
    out: String,
    count: usize,
    old: &'a str,
    new: &'a str,
    syn: Syntax,
    /// Import-line mode: a token followed by `::` / `.` is a module path segment, and a token
    /// immediately following `as` is a local alias target, not the imported name.
    skip_path_segments: bool,
    /// Import-line mode: whether the immediately preceding non-whitespace/comment token was `as`.
    prev_was_as: bool,
}

impl Lexer<'_> {
    fn peek(&self, k: usize) -> Option<char> {
        self.s.get(self.i + k).copied()
    }

    fn copy(&mut self, n: usize) {
        for _ in 0..n {
            if let Some(&c) = self.s.get(self.i) {
                self.out.push(c);
                self.i += 1;
            }
        }
    }

    fn starts_with(&self, pat: &str) -> bool {
        pat.chars()
            .enumerate()
            .all(|(k, c)| self.peek(k) == Some(c))
    }

    /// Lex code until end of input or (when `in_braces`) the `}` closing the current
    /// interpolation, which is left unconsumed.
    fn code(&mut self, in_braces: bool) {
        let mut depth = 0usize;
        while let Some(c) = self.peek(0) {
            if in_braces {
                if c == '{' {
                    depth += 1;
                } else if c == '}' {
                    if depth == 0 {
                        return;
                    }
                    depth -= 1;
                }
            }
            if self.syn.slash_comments && c == '/' && self.peek(1) == Some('/') {
                self.line_comment();
            } else if self.syn.slash_comments && c == '/' && self.peek(1) == Some('*') {
                self.block_comment();
            } else if self.syn.hash_comments && c == '#' {
                self.line_comment();
            } else if c == '"' {
                self.prev_was_as = false;
                self.quoted('"', false, false);
            } else if c == '\'' && self.syn.rust_quotes {
                self.prev_was_as = false;
                self.rust_quote();
            } else if c == '\'' && self.syn.single_quote_strings {
                self.prev_was_as = false;
                self.quoted('\'', false, false);
            } else if c == '`' && self.syn.template_literals {
                self.prev_was_as = false;
                self.template();
            } else if c == '`' && self.syn.raw_backticks {
                self.prev_was_as = false;
                self.copy(1);
                while let Some(d) = self.peek(0) {
                    self.copy(1);
                    if d == '`' {
                        break;
                    }
                }
            } else if is_ident_start(c, self.syn) {
                self.ident();
            } else if c.is_ascii_digit() {
                self.prev_was_as = false;
                // Number literal (incl. suffixes like `1u32`, `0xFF`, `1e5`): never an identifier.
                while self
                    .peek(0)
                    .is_some_and(|d| is_ident_continue(d, self.syn) || d == '.')
                    && !(self.peek(0) == Some('.') && self.peek(1) == Some('.'))
                {
                    self.copy(1);
                }
            } else {
                if !c.is_whitespace() {
                    self.prev_was_as = false;
                }
                self.copy(1);
            }
        }
    }

    fn line_comment(&mut self) {
        while let Some(c) = self.peek(0) {
            if c == '\n' {
                break;
            }
            self.copy(1);
        }
    }

    fn block_comment(&mut self) {
        self.copy(2);
        let mut depth = 1usize;
        while self.peek(0).is_some() {
            if self.syn.nested_block_comments && self.starts_with("/*") {
                depth += 1;
                self.copy(2);
            } else if self.starts_with("*/") {
                self.copy(2);
                depth -= 1;
                if depth == 0 {
                    return;
                }
            } else {
                self.copy(1);
            }
        }
    }

    /// A `quote`-delimited string (the opening quote is at `i`). `raw` disables escapes;
    /// `interpolate` treats `{...}` as code (Python f-strings, `{{` escapes).
    fn quoted(&mut self, quote: char, raw: bool, interpolate: bool) {
        let triple =
            self.syn.triple_quotes && self.peek(1) == Some(quote) && self.peek(2) == Some(quote);
        let width = if triple { 3 } else { 1 };
        self.copy(width);
        while let Some(c) = self.peek(0) {
            if c == '\\' && !raw {
                self.copy(2);
            } else if c == quote
                && (!triple || (self.peek(1) == Some(quote) && self.peek(2) == Some(quote)))
            {
                self.copy(width);
                return;
            } else if c == '\n' && !triple && quote != '`' {
                // Unterminated single-line literal: resume code on the next line.
                return;
            } else if interpolate && c == '{' {
                if self.peek(1) == Some('{') {
                    self.copy(2);
                } else {
                    self.copy(1);
                    self.code(true);
                    self.copy(1);
                }
            } else {
                self.copy(1);
            }
        }
    }

    /// JS/TS template literal with `${...}` code holes (the opening backtick is at `i`).
    fn template(&mut self) {
        self.copy(1);
        while let Some(c) = self.peek(0) {
            if c == '\\' {
                self.copy(2);
            } else if c == '`' {
                self.copy(1);
                return;
            } else if c == '$' && self.peek(1) == Some('{') {
                self.copy(2);
                self.code(true);
                self.copy(1);
            } else {
                self.copy(1);
            }
        }
    }

    /// Rust `'`: char literal (`'x'`, `'\n'`, `'\u{1F600}'`) or lifetime / label (`'a`).
    fn rust_quote(&mut self) {
        if self.peek(1) == Some('\\') {
            self.copy(3);
            while let Some(c) = self.peek(0) {
                self.copy(1);
                if c == '\'' || c == '\n' {
                    break;
                }
            }
        } else if self.peek(2) == Some('\'') {
            self.copy(3);
        } else {
            // Lifetime / label: copy the name verbatim (never renamed).
            self.copy(1);
            while self.peek(0).is_some_and(|c| is_ident_continue(c, self.syn)) {
                self.copy(1);
            }
        }
    }

    /// Rust raw string starting at `i` (after an `r` / `br` prefix already copied).
    fn rust_raw(&mut self) {
        let mut hashes = 0usize;
        while self.peek(0) == Some('#') {
            hashes += 1;
            self.copy(1);
        }
        if self.peek(0) != Some('"') {
            return;
        }
        self.copy(1);
        let closing: String = std::iter::once('"')
            .chain(std::iter::repeat_n('#', hashes))
            .collect();
        while self.peek(0).is_some() {
            if self.starts_with(&closing) {
                self.copy(closing.chars().count());
                return;
            }
            self.copy(1);
        }
    }

    fn ident(&mut self) {
        let start = self.i;
        while self.peek(0).is_some_and(|c| is_ident_continue(c, self.syn)) {
            self.i += 1;
        }
        let word: String = self.s[start..self.i].iter().collect();
        let next = self.peek(0);
        // String prefixes: the identifier is part of a literal, not a name.
        if self.syn.python_prefixes
            && matches!(next, Some('"' | '\''))
            && word.len() <= 2
            && word
                .chars()
                .all(|c| matches!(c.to_ascii_lowercase(), 'r' | 'b' | 'f' | 'u'))
        {
            self.prev_was_as = false;
            self.out.push_str(&word);
            let lower = word.to_ascii_lowercase();
            let quote = next.unwrap_or('"');
            self.quoted(quote, lower.contains('r'), lower.contains('f'));
            return;
        }
        if self.syn.rust_raw_strings && matches!(word.as_str(), "r" | "br" | "b" | "c" | "cr") {
            if matches!(word.as_str(), "r" | "br" | "cr") && matches!(next, Some('"' | '#')) {
                self.prev_was_as = false;
                self.out.push_str(&word);
                self.rust_raw();
                return;
            }
            if next == Some('"') {
                self.prev_was_as = false;
                self.out.push_str(&word);
                self.quoted('"', false, false);
                return;
            }
            if word == "b" && next == Some('\'') {
                self.prev_was_as = false;
                self.out.push_str(&word);
                self.rust_quote();
                return;
            }
        }
        let path_segment = self.skip_path_segments
            && (next == Some('.') || (next == Some(':') && self.peek(1) == Some(':')));
        let alias_target = self.skip_path_segments && self.prev_was_as;
        if word == self.old && !path_segment && !alias_target {
            self.out.push_str(self.new);
            self.count += 1;
        } else {
            self.out.push_str(&word);
        }
        self.prev_was_as = self.skip_path_segments && word == "as";
    }
}

/// Rename every whole-identifier token `old_name` -> `new_name` in `body`, skipping comments and
/// literal text (see the module docs). Returns the rewritten body and the number of renamed
/// tokens. A non-identifier `old_name` (or `old_name == new_name`) is a no-op.
pub fn rename_identifier_in_code(
    language: &str,
    body: &str,
    old_name: &str,
    new_name: &str,
) -> (String, usize) {
    rename_with(language, body, old_name, new_name, false)
}

/// [`rename_identifier_in_code`] for ONE verbatim import / header line: tokens that are module
/// path segments (followed by `::` or `.`) are kept, so renaming a function `money` leaves
/// `use crate::money::Money;` alone while renaming `Money` rewrites it.
pub fn rename_identifier_in_import_line(
    language: &str,
    line: &str,
    old_name: &str,
    new_name: &str,
) -> (String, usize) {
    rename_with(language, line, old_name, new_name, true)
}

fn rename_with(
    language: &str,
    body: &str,
    old_name: &str,
    new_name: &str,
    skip_path_segments: bool,
) -> (String, usize) {
    if old_name == new_name || !is_identifier(language, old_name) {
        return (body.to_string(), 0);
    }
    let mut lx = Lexer {
        s: body.chars().collect(),
        i: 0,
        out: String::with_capacity(body.len()),
        count: 0,
        old: old_name,
        new: new_name,
        syn: syntax_for(language),
        skip_path_segments,
        prev_was_as: false,
    };
    lx.code(false);
    (lx.out, lx.count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typescript_skips_comments_strings_and_renames_template_holes() {
        let src = "export function total(a: number) {\n  // total of a\n  const s = \"total\";\n  /* total */ return totalize(a) + total(a) + `total ${total(1)}` + 'total';\n}";
        let (out, n) = rename_identifier_in_code("typescript", src, "total", "sum");
        assert_eq!(n, 3, "{out}");
        assert_eq!(
            out,
            "export function sum(a: number) {\n  // total of a\n  const s = \"total\";\n  /* total */ return totalize(a) + sum(a) + `total ${sum(1)}` + 'total';\n}"
        );
        // `#private` fields are not comments in TS.
        let (out, n) = rename_identifier_in_code("typescript", "class A { #x = f(); }", "f", "g");
        assert_eq!((out.as_str(), n), ("class A { #x = g(); }", 1));
    }

    #[test]
    fn rust_lifetimes_chars_raw_strings_and_nested_comments() {
        let src = "#[inline]\npub fn add<'add>(a: &'add str) -> char {\n  /* add /* nested add */ add */\n  let _ = r#\"add \"quoted\" add\"#;\n  let _ = b\"add\";\n  let c = 'a';\n  add(a, '\\'', add)\n}";
        let (out, n) = rename_identifier_in_code("rust", src, "add", "plus");
        assert_eq!(n, 3, "{out}");
        assert!(
            out.starts_with("#[inline]\npub fn plus<'add>(a: &'add str)"),
            "{out}"
        );
        assert!(out.contains("/* add /* nested add */ add */"));
        assert!(out.contains("r#\"add \"quoted\" add\"#"));
        assert!(out.contains("b\"add\""));
        assert!(out.contains("plus(a, '\\'', plus)"));
    }

    #[test]
    fn python_comments_triple_quotes_and_fstrings() {
        let src = "def calc(x):\n    \"\"\"calc docs\"\"\"\n    # calc comment\n    return f\"calc={calc(x)} {{calc}}\" + r'calc' + calc_two(x) + calc(x)";
        let (out, n) = rename_identifier_in_code("python", src, "calc", "compute");
        assert_eq!(n, 3, "{out}");
        assert_eq!(
            out,
            "def compute(x):\n    \"\"\"calc docs\"\"\"\n    # calc comment\n    return f\"calc={compute(x)} {{calc}}\" + r'calc' + calc_two(x) + compute(x)"
        );
    }

    #[test]
    fn import_lines_keep_module_path_segments() {
        let (out, n) =
            rename_identifier_in_import_line("rust", "use crate::money::Money;", "Money", "Cash");
        assert_eq!((out.as_str(), n), ("use crate::money::Cash;", 1));
        let (out, n) =
            rename_identifier_in_import_line("rust", "use crate::money::Money;", "money", "cash");
        assert_eq!((out.as_str(), n), ("use crate::money::Money;", 0));
        let (out, n) = rename_identifier_in_import_line(
            "typescript",
            "import { shout } from \"./shout.js\";",
            "shout",
            "yell",
        );
        assert_eq!(
            (out.as_str(), n),
            ("import { yell } from \"./shout.js\";", 1)
        );
        let (out, _) = rename_identifier_in_import_line(
            "python",
            "from .strings import shout",
            "shout",
            "yell",
        );
        assert_eq!(out, "from .strings import yell");
        let (out, n) = rename_identifier_in_import_line(
            "typescript",
            "import { shout as s } from \"./shout.js\";",
            "shout",
            "yell",
        );
        assert_eq!(
            (out.as_str(), n),
            ("import { yell as s } from \"./shout.js\";", 1)
        );
        let (out, n) = rename_identifier_in_import_line(
            "typescript",
            "import { other as shout } from \"./other.js\";",
            "shout",
            "yell",
        );
        assert_eq!(
            (out.as_str(), n),
            ("import { other as shout } from \"./other.js\";", 0)
        );
        let (out, n) = rename_identifier_in_import_line(
            "rust",
            "use crate::money::other as Money;",
            "Money",
            "Cash",
        );
        assert_eq!((out.as_str(), n), ("use crate::money::other as Money;", 0));
    }

    #[test]
    fn noop_on_non_identifier_or_identity() {
        assert_eq!(rename_identifier_in_code("rust", "a + b", "a b", "c").1, 0);
        assert_eq!(rename_identifier_in_code("rust", "a + b", "a", "a").1, 0);
        assert_eq!(
            rename_identifier_in_code("go", "x := `foo` + foo", "foo", "bar").0,
            "x := `foo` + bar"
        );
        assert_eq!(
            rename_identifier_in_code("rust", "1u32 + u32", "u32", "u64").0,
            "1u32 + u64"
        );
    }
}
