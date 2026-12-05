use super::{
    Capture, Kind, MAX_PREFIXES, MAX_RULES, MAX_RULES_BYTES, MAX_TOKEN, RULES_PATH, Role, Rule,
    RuleError, normalize_key,
};
use crate::cross_lang::http;
use sace_model::{Diagnostic, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Value {
    Str(String),
    Bool(bool),
    Array(Vec<String>),
}

/// Minimal TOML-subset reader: `[[rule]]` tables of `key = value` pairs whose values are basic /
/// literal strings, booleans or (multi-line) arrays of strings, `#` comments. Single pass,
/// linear in the input, no recursion.
struct Reader<'a> {
    src: &'a [u8],
    pos: usize,
    line: u32,
}

impl Reader<'_> {
    fn err(&self, message: impl Into<String>) -> RuleError {
        RuleError {
            line: self.line,
            message: message.into(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let c = self.peek()?;
        self.pos += 1;
        if c == b'\n' {
            self.line += 1;
        }
        Some(c)
    }

    /// Skip spaces / tabs (and, with `newlines`, line breaks and comments).
    fn skip(&mut self, newlines: bool) {
        while let Some(c) = self.peek() {
            match c {
                b' ' | b'\t' | b'\r' => {
                    self.bump();
                }
                b'\n' if newlines => {
                    self.bump();
                }
                b'#' if newlines => {
                    while self.peek().is_some_and(|c| c != b'\n') {
                        self.bump();
                    }
                }
                _ => break,
            }
        }
    }

    /// The rest of the line must be blank or a comment.
    fn end_of_line(&mut self) -> Result<(), RuleError> {
        self.skip(false);
        match self.peek() {
            None | Some(b'\n') => Ok(()),
            Some(b'#') => {
                while self.peek().is_some_and(|c| c != b'\n') {
                    self.bump();
                }
                Ok(())
            }
            Some(_) => Err(self.err("unexpected text after the value")),
        }
    }

    fn string(&mut self, quote: u8) -> Result<String, RuleError> {
        self.bump();
        let mut out: Vec<u8> = Vec::new();
        loop {
            let Some(c) = self.bump() else {
                return Err(self.err("unterminated string"));
            };
            match c {
                b'\n' => return Err(self.err("unterminated string (line break)")),
                c if c == quote => break,
                b'\\' if quote == b'"' => {
                    let e = self.bump().ok_or_else(|| self.err("unterminated escape"))?;
                    out.push(match e {
                        b'"' => b'"',
                        b'\\' => b'\\',
                        b'n' => b'\n',
                        b't' => b'\t',
                        _ => {
                            return Err(self.err(format!(
                                "unsupported escape `\\{}` (use \\\" \\\\ \\n or \\t)",
                                char::from(e)
                            )));
                        }
                    });
                }
                c => out.push(c),
            }
            if out.len() > MAX_TOKEN {
                return Err(self.err(format!("string longer than {MAX_TOKEN} bytes")));
            }
        }
        String::from_utf8(out).map_err(|_| self.err("string is not valid UTF-8"))
    }

    fn value(&mut self) -> Result<Value, RuleError> {
        match self.peek() {
            Some(q @ (b'"' | b'\'')) => {
                if self.src.get(self.pos..self.pos + 3) == Some(&[q, q, q][..]) {
                    return Err(self.err("multi-line strings are not supported"));
                }
                self.string(q).map(Value::Str)
            }
            Some(b't') if self.src[self.pos..].starts_with(b"true") => {
                self.pos += 4;
                Ok(Value::Bool(true))
            }
            Some(b'f') if self.src[self.pos..].starts_with(b"false") => {
                self.pos += 5;
                Ok(Value::Bool(false))
            }
            Some(b'[') => {
                self.bump();
                let mut items = Vec::new();
                loop {
                    self.skip(true);
                    match self.peek() {
                        Some(b']') => {
                            self.bump();
                            return Ok(Value::Array(items));
                        }
                        Some(q @ (b'"' | b'\'')) => {
                            items.push(self.string(q)?);
                            if items.len() > MAX_PREFIXES {
                                return Err(
                                    self.err(format!("array longer than {MAX_PREFIXES} items"))
                                );
                            }
                            self.skip(true);
                            match self.peek() {
                                Some(b',') => {
                                    self.bump();
                                }
                                Some(b']') => {}
                                _ => return Err(self.err("expected `,` or `]` in array")),
                            }
                        }
                        None => return Err(self.err("unterminated array")),
                        Some(_) => return Err(self.err("arrays may only hold strings")),
                    }
                }
            }
            _ => Err(self.err("expected a string, `true`, `false` or an array of strings")),
        }
    }

    fn key(&mut self) -> Result<String, RuleError> {
        let start = self.pos;
        while self
            .peek()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        {
            self.bump();
        }
        if start == self.pos {
            return Err(self.err("expected a key"));
        }
        Ok(String::from_utf8_lossy(&self.src[start..self.pos]).into_owned())
    }
}

type RawRule = (u32, BTreeMap<String, Value>);

fn read_tables(text: &str) -> Result<Vec<RawRule>, RuleError> {
    let mut r = Reader {
        src: text.as_bytes(),
        pos: 0,
        line: 1,
    };
    let mut tables: Vec<RawRule> = Vec::new();
    loop {
        r.skip(true);
        let Some(c) = r.peek() else {
            return Ok(tables);
        };
        if c == b'[' {
            let line = r.line;
            let end = r.src[r.pos..]
                .iter()
                .position(|b| *b == b'\n')
                .map_or(r.src.len(), |n| r.pos + n);
            let header = String::from_utf8_lossy(&r.src[r.pos..end]);
            let header = header.split('#').next().unwrap_or_default().trim();
            let inner = header
                .strip_prefix("[[")
                .and_then(|h| h.strip_suffix("]]"))
                .map(str::trim);
            if inner != Some("rule") {
                return Err(r.err(format!(
                    "unsupported table `{header}` (only `[[rule]]` tables are allowed)"
                )));
            }
            if tables.len() == MAX_RULES {
                return Err(r.err(format!("more than {MAX_RULES} rules")));
            }
            r.pos = end;
            tables.push((line, BTreeMap::new()));
            continue;
        }
        let Some((_, table)) = tables.last_mut() else {
            return Err(r.err("keys must follow a `[[rule]]` header"));
        };
        let key = r.key()?;
        r.skip(false);
        if r.bump() != Some(b'=') {
            return Err(r.err(format!("expected `=` after `{key}`")));
        }
        r.skip(false);
        let value = r.value()?;
        r.end_of_line()?;
        if table.insert(key.clone(), value).is_some() {
            return Err(r.err(format!("duplicate key `{key}`")));
        }
    }
}

fn take_str(t: &mut BTreeMap<String, Value>, key: &str) -> Result<Option<String>, String> {
    match t.remove(key) {
        None => Ok(None),
        Some(Value::Str(s)) => Ok(Some(s)),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

fn take_list(t: &mut BTreeMap<String, Value>, key: &str) -> Result<Option<Vec<String>>, String> {
    match t.remove(key) {
        None => Ok(None),
        Some(Value::Array(a)) => Ok(Some(a)),
        Some(_) => Err(format!("`{key}` must be an array of strings")),
    }
}

fn take_bool(t: &mut BTreeMap<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match t.remove(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(b)),
        Some(_) => Err(format!("`{key}` must be `true` or `false`")),
    }
}

fn build_rule(line: u32, mut t: BTreeMap<String, Value>) -> Result<Rule, String> {
    let name = take_str(&mut t, "name")?.ok_or("missing `name`")?;
    if name.is_empty() || name.len() > 64 {
        return Err("`name` must be 1-64 characters".into());
    }
    let role = match take_str(&mut t, "role")?.as_deref() {
        Some("provides") => Role::Provides,
        Some("consumes") => Role::Consumes,
        Some(other) => return Err(format!("unknown role `{other}` (provides or consumes)")),
        None => return Err("missing `role` (provides or consumes)".into()),
    };
    let kind_word = take_str(&mut t, "kind")?.ok_or("missing `kind`")?;
    let kind = Kind::parse(&kind_word).ok_or_else(|| {
        format!("unknown kind `{kind_word}` (http, sql, env, event, script or contract)")
    })?;
    let mut prefixes = take_list(&mut t, "prefixes")?.unwrap_or_default();
    if let Some(p) = take_str(&mut t, "prefix")? {
        prefixes.insert(0, p);
    }
    if prefixes.is_empty() {
        return Err("missing `prefix` / `prefixes`".into());
    }
    let methods = take_list(&mut t, "methods")?;
    let method = take_str(&mut t, "method")?;
    if method.is_some() && kind != Kind::Http {
        return Err("`method` is only allowed on `http` rules".into());
    }
    let templated = prefixes.iter().any(|p| p.contains("{method}"));
    let mut expanded = Vec::new();
    match (&methods, templated) {
        (Some(ms), true) if !ms.is_empty() => {
            if method.is_some() {
                return Err("`method` and `methods` are mutually exclusive".into());
            }
            for m in ms {
                if m.is_empty() || m.len() > 16 || !m.chars().all(|c| c.is_ascii_alphabetic()) {
                    return Err(format!("invalid method `{m}`"));
                }
                for p in &prefixes {
                    expanded.push((p.replace("{method}", m), http::normalize_method(m)));
                }
            }
        }
        (_, true) => return Err("`{method}` in a prefix needs a non-empty `methods`".into()),
        (Some(_), false) => {
            return Err("`methods` needs a `{method}` placeholder in a prefix".into());
        }
        (None, false) => {
            let m = http::normalize_method(method.as_deref().unwrap_or("*"));
            expanded.extend(prefixes.into_iter().map(|p| (p, m.clone())));
        }
    }
    if expanded.len() > MAX_PREFIXES {
        return Err(format!("more than {MAX_PREFIXES} prefixes"));
    }
    if let Some((p, _)) = expanded
        .iter()
        .find(|(p, _)| p.is_empty() || p.len() > 128 || p.contains('\n'))
    {
        return Err(format!("invalid prefix `{p}` (1-128 bytes, one line)"));
    }
    let capture = if take_bool(&mut t, "quote")?.unwrap_or(true) {
        Capture::Quoted
    } else {
        Capture::Ident
    };
    let runner = take_str(&mut t, "runner")?;
    match (kind, &runner) {
        (Kind::Script, None) => return Err("`script` rules need a `runner`".into()),
        (Kind::Script, Some(r)) if normalize_key(&format!("script:{r}:x")).is_none() => {
            return Err(format!("invalid runner `{r}`"));
        }
        (Kind::Script, Some(_)) | (_, None) => {}
        (_, Some(_)) => return Err("`runner` is only allowed on `script` rules".into()),
    }
    let mount = take_str(&mut t, "mount")?;
    let relative = take_bool(&mut t, "relative")?.unwrap_or(false);
    if kind != Kind::Http && (mount.is_some() || relative) {
        return Err("`mount` / `relative` are only allowed on `http` rules".into());
    }
    let languages = take_list(&mut t, "languages")?.unwrap_or_default();
    if let Some(unknown) = t.keys().next() {
        return Err(format!(
            "unknown key `{unknown}` (name, languages, role, kind, prefix, prefixes, method, methods, quote, runner, mount, relative)"
        ));
    }
    Ok(Rule {
        name,
        languages,
        role,
        kind,
        prefixes: expanded,
        capture,
        runner,
        mount,
        relative,
        line,
        origin: None,
    })
}

/// Parse a rules file (the [`RULES_PATH`] format):
///
/// ```toml
/// [[rule]]
/// name = "bus-publish"                   # required, unique
/// languages = ["typescript", "python"]  # optional filter (default: every code language)
/// role = "consumes"                     # or "provides"
/// kind = "event"                        # http | sql | env | event | script | contract
/// prefix = "eventBus.publish("          # or prefixes = [...]; `{method}` expands `methods`
/// quote = true                          # first string literal (default); false = identifier
/// ```
///
/// `http` rules also take `method` (default any), `methods` (with `{method}` prefixes), `mount`
/// (a prefix whose first string literal is prepended to every path, e.g. `@Controller(`) and
/// `relative` (accept paths without a leading `/`); `script` rules need `runner`. Anything else
/// (unknown keys or tables, duplicate names, a file over [`MAX_RULES_BYTES`]) is an error: the
/// whole file is rejected, never partially applied.
pub fn parse_rules(text: &str) -> Result<Vec<Rule>, Vec<RuleError>> {
    if text.len() > MAX_RULES_BYTES {
        return Err(vec![RuleError {
            line: 1,
            message: format!("rules file larger than {MAX_RULES_BYTES} bytes"),
        }]);
    }
    let tables = read_tables(text).map_err(|e| vec![e])?;
    let mut rules: Vec<Rule> = Vec::new();
    let mut errors = Vec::new();
    for (line, table) in tables {
        match build_rule(line, table) {
            Ok(rule) if rules.iter().any(|r| r.name == rule.name) => errors.push(RuleError {
                line,
                message: format!("duplicate rule name `{}`", rule.name),
            }),
            Ok(rule) => rules.push(rule),
            Err(message) => errors.push(RuleError {
                line,
                message: format!("invalid rule: {message}"),
            }),
        }
    }
    if errors.is_empty() {
        Ok(rules)
    } else {
        Err(errors)
    }
}

/// Built-in TypeScript / JavaScript rules (Express / Fastify / Hono / `NestJS` routes,
/// `process.env` / `import.meta.env` reads), in the [`RULES_PATH`] format.
pub const BUILTIN_RULES: &str = r#"
[[rule]]
name = "ts-env-member"
languages = ["typescript", "javascript"]
role = "consumes"
kind = "env"
prefixes = ["process.env.", "import.meta.env.", "Bun.env."]
quote = false

[[rule]]
name = "ts-env-index"
languages = ["typescript", "javascript"]
role = "consumes"
kind = "env"
prefixes = ["process.env[", "import.meta.env[", "Bun.env[", "Deno.env.get("]

[[rule]]
name = "ts-http-routes"
languages = ["typescript", "javascript"]
role = "provides"
kind = "http"
prefixes = ["app.{method}(", "router.{method}(", "server.{method}(", "fastify.{method}("]
methods = ["get", "post", "put", "patch", "delete", "head", "options", "all"]

[[rule]]
name = "ts-nest-routes"
languages = ["typescript", "javascript"]
role = "provides"
kind = "http"
prefixes = ["@{method}("]
methods = ["Get", "Post", "Put", "Patch", "Delete", "Head", "Options", "All"]
mount = "@Controller("
relative = true
"#;

/// The parsed [`BUILTIN_RULES`] (a parse failure is a bug caught by the unit tests; it yields
/// no rules rather than a panic).
pub fn builtin_rules() -> Vec<Rule> {
    parse_rules(BUILTIN_RULES).unwrap_or_default()
}

/// Live members of the [`RULES_PATH`] container of `snapshot`, in file order.
fn rules_members(snapshot: &Snapshot) -> Option<Vec<&SymbolVersion>> {
    let ctr = snapshot
        .containers
        .values()
        .find(|c| c.path_meta == RULES_PATH)?;
    let mut mems: Vec<&SymbolVersion> = snapshot
        .live_symbols()
        .filter(|(_, sv)| sv.container_id == ctr.container_id)
        .map(|(_, sv)| sv)
        .collect();
    mems.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
    Some(mems)
}

fn file_text(mems: &[&SymbolVersion]) -> String {
    let mut text = String::new();
    for sv in mems {
        text.push_str(&sv.body);
        if !sv.body.ends_with('\n') {
            text.push('\n');
        }
    }
    text
}

/// `(first file line, symbol)` of each member, in file order.
fn line_starts<'a>(mems: &[&'a SymbolVersion]) -> Vec<(u32, &'a SymbolId)> {
    let mut starts = Vec::new();
    let mut line = 1u32;
    for sv in mems {
        starts.push((line, &sv.symbol_id));
        let n = sv.body.lines().count().max(1);
        line = line.saturating_add(u32::try_from(n).unwrap_or(u32::MAX));
    }
    starts
}

/// The member holding file line `line`, and the line within it.
fn line_owner<'a>(starts: &[(u32, &'a SymbolId)], line: u32) -> Option<(&'a SymbolId, u32)> {
    starts
        .iter()
        .rev()
        .find(|(s, _)| *s <= line)
        .map(|(s, sid)| (*sid, line - s + 1))
}

/// The repo's [`RULES_PATH`] rules in `snapshot`, each with its declaring symbol as `origin`
/// (none when absent or malformed: a malformed file is reported by [`validate_rules`], never
/// partially applied).
pub fn repo_rules(snapshot: &Snapshot) -> Vec<Rule> {
    let Some(mems) = rules_members(snapshot) else {
        return Vec::new();
    };
    let Ok(mut rules) = parse_rules(&file_text(&mems)) else {
        return Vec::new();
    };
    let starts = line_starts(&mems);
    for r in &mut rules {
        r.origin = line_owner(&starts, r.line).map(|(sid, _)| sid.clone());
    }
    rules
}

/// Built-in plus repo rules active in `snapshot`.
pub fn active_rules(snapshot: &Snapshot) -> Vec<Rule> {
    let mut rules = builtin_rules();
    rules.extend(repo_rules(snapshot));
    rules
}

/// Diagnostics for a malformed [`RULES_PATH`] when one of its symbols is in `to_check`, each
/// anchored to the member symbol (and line within it) the error falls in.
pub fn validate_rules(snapshot: &Snapshot, to_check: &BTreeSet<SymbolId>) -> Vec<Diagnostic> {
    let Some(mems) = rules_members(snapshot) else {
        return Vec::new();
    };
    if !mems.iter().any(|sv| to_check.contains(&sv.symbol_id)) {
        return Vec::new();
    }
    let Err(errors) = parse_rules(&file_text(&mems)) else {
        return Vec::new();
    };
    let starts = line_starts(&mems);
    errors
        .into_iter()
        .map(|e| {
            let (sid, line) = line_owner(&starts, e.line).unwrap_or((&mems[0].symbol_id, 1));
            Diagnostic {
                symbol_id: sid.clone(),
                line,
                message: format!("{RULES_PATH}: {}", e.message),
                suggestion: Some(
                    "fix the rule (see sace_engine::bridges::parse_rules); a malformed rules file applies no repo rules".into(),
                ),
            }
        })
        .collect()
}
