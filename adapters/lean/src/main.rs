mod lean_sidecar {
    mod syntax {
        //! Lossless source boundaries for Lean commands. Lean itself checks elaboration.

        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub(crate) enum TokenKind {
            Word,
            Doc,
            Literal,
            Punctuation,
        }

        #[derive(Clone, Copy, Debug)]
        pub(crate) struct Token<'a> {
            pub(crate) text: &'a str,
            pub(crate) start: usize,
            pub(crate) end: usize,
            pub(crate) kind: TokenKind,
        }

        fn block_comment_len(text: &str) -> usize {
            let mut depth = 1;
            let mut offset = 2;
            while let Some(rest) = text.get(offset..) {
                if rest.starts_with("/-") {
                    depth += 1;
                    offset += 2;
                } else if rest.starts_with("-/") {
                    depth -= 1;
                    offset += 2;
                    if depth == 0 {
                        return offset;
                    }
                } else if let Some(ch) = rest.chars().next() {
                    offset += ch.len_utf8();
                } else {
                    break;
                }
            }
            text.len()
        }

        fn string_len(text: &str) -> usize {
            let mut escaped = false;
            for (offset, ch) in text.char_indices().skip(1) {
                if ch == '"' && !escaped {
                    return offset + 1;
                }
                escaped = ch == '\\' && !escaped;
            }
            text.len()
        }

        fn word_len(text: &str) -> usize {
            let mut offset = 0;
            while let Some(rest) = text.get(offset..) {
                if let Some(quoted) = rest.strip_prefix('«') {
                    let length = quoted.find('»').map_or(rest.len(), |end| end + "«»".len());
                    offset += length;
                } else if let Some(ch) = rest.chars().next().filter(|ch| {
                    ch.is_alphanumeric()
                        || matches!(ch, '_' | '\'' | '!' | '?')
                        || (*ch == '.'
                            && rest
                                .get(1..)
                                .and_then(|tail| tail.chars().next())
                                .is_some_and(|next| {
                                    next.is_alphabetic() || matches!(next, '_' | '«')
                                }))
                }) {
                    offset += ch.len_utf8();
                } else {
                    break;
                }
            }
            offset
        }

        pub(crate) fn tokens(text: &str) -> Vec<Token<'_>> {
            let mut result = Vec::new();
            let mut start = 0;
            while let Some(rest) = text.get(start..) {
                let Some(ch) = rest.chars().next() else { break };
                let (length, kind) = if rest.starts_with("--") {
                    (rest.find('\n').unwrap_or(rest.len()), None)
                } else if rest.starts_with("/-") {
                    (
                        block_comment_len(rest),
                        rest.starts_with("/--").then_some(TokenKind::Doc),
                    )
                } else if ch.is_whitespace() {
                    (ch.len_utf8(), None)
                } else if ch == '"' {
                    (string_len(rest), Some(TokenKind::Literal))
                } else if ch.is_alphanumeric() || matches!(ch, '_' | '«') {
                    (word_len(rest), Some(TokenKind::Word))
                } else if rest.starts_with(":=") || rest.starts_with("@[") {
                    (2, Some(TokenKind::Punctuation))
                } else {
                    (ch.len_utf8(), Some(TokenKind::Punctuation))
                };
                let end = start + length;
                if let Some(kind) = kind {
                    result.push(Token {
                        text: &text[start..end],
                        start,
                        end,
                        kind,
                    });
                }
                start = end;
            }
            result
        }

        #[derive(Clone, Copy, Debug)]
        pub(crate) struct Command<'a> {
            pub(crate) start: usize,
            pub(crate) end: usize,
            pub(crate) keyword: &'a str,
            pub(crate) keyword_end: usize,
        }

        fn declaration(word: &str) -> bool {
            matches!(
                word,
                "theorem"
                    | "lemma"
                    | "def"
                    | "structure"
                    | "inductive"
                    | "class"
                    | "instance"
                    | "abbrev"
                    | "axiom"
                    | "opaque"
                    | "macro"
                    | "macro_rules"
                    | "syntax"
                    | "elab"
                    | "elab_rules"
                    | "notation"
                    | "prefix"
                    | "infix"
                    | "infixl"
                    | "infixr"
                    | "postfix"
            )
        }

        fn directive(word: &str) -> bool {
            matches!(
                word,
                "namespace"
                    | "section"
                    | "end"
                    | "open"
                    | "variable"
                    | "universe"
                    | "universes"
                    | "import"
                    | "prelude"
                    | "module"
                    | "attribute"
                    | "include"
                    | "omit"
                    | "set_option"
                    | "example"
                    | "export"
                    | "initialize"
                    | "builtin_initialize"
                    | "declare_syntax_cat"
                    | "mutual"
                    | "noncomputable"
                    | "#"
            )
        }

        fn command_keyword<'a>(tokens: &[Token<'a>], mut i: usize) -> Option<Token<'a>> {
            let first = *tokens.get(i)?;
            loop {
                let token = *tokens.get(i)?;
                match token.text {
                    "@[" => {
                        let mut depth = 1;
                        i += 1;
                        while depth > 0 {
                            match tokens.get(i)?.text {
                                "@[" | "[" => depth += 1,
                                "]" => depth -= 1,
                                _ => {}
                            }
                            i += 1;
                        }
                    }
                    "private" | "protected" | "public" | "noncomputable" | "partial" | "unsafe"
                    | "scoped" | "local" | "meta" => i += 1,
                    "class"
                        if tokens
                            .get(i + 1)
                            .is_some_and(|next| next.text == "inductive") =>
                    {
                        return tokens.get(i + 1).copied();
                    }
                    _ if token.kind == TokenKind::Doc => i += 1,
                    _ if declaration(token.text) || directive(token.text) => return Some(token),
                    _ => return directive(first.text).then_some(first),
                }
            }
        }

        pub(crate) fn commands<'a>(source: &'a str, lexed: &[Token<'a>]) -> Vec<Command<'a>> {
            let mut spans: Vec<Command<'a>> = Vec::new();
            let mut prefixed_until = 0;
            let mut mutual_depth = 0;
            let mut indentation = usize::MAX;
            for (index, token) in lexed.iter().enumerate() {
                let line_start = source[..token.start].rfind('\n').map_or(0, |line| line + 1);
                let line_prefix = &source[line_start..token.start];
                if token.start < prefixed_until || !line_prefix.trim().is_empty() {
                    continue;
                }
                let Some(keyword) = command_keyword(lexed, index) else {
                    continue;
                };
                if line_prefix.len() > indentation && mutual_depth == 0 {
                    continue;
                }
                indentation = indentation.min(line_prefix.len());
                prefixed_until = keyword.end;
                if keyword.text == "mutual" {
                    mutual_depth += 1;
                    if mutual_depth > 1 {
                        continue;
                    }
                } else if mutual_depth > 0 {
                    if keyword.text == "end" {
                        mutual_depth -= 1;
                    }
                    continue;
                }
                if let Some(previous) = spans.last_mut() {
                    previous.end = line_start;
                }
                spans.push(Command {
                    start: line_start,
                    end: source.len(),
                    keyword: keyword.text,
                    keyword_end: keyword.end,
                });
            }
            spans
        }

        pub(crate) fn is_declaration(keyword: &str) -> bool {
            declaration(keyword)
        }

        pub(crate) fn proof_header_end(source: &str) -> usize {
            let mut brackets = Vec::new();
            for token in tokens(source) {
                match token.text {
                    "(" | "[" | "@[" | "{" | "⟨" => brackets.push(token.text),
                    ")" | "]" | "}" | "⟩" => {
                        brackets.pop();
                    }
                    "let" | "have" | "show" if brackets.is_empty() => return source.len(),
                    ":=" | "where" if brackets.is_empty() => return token.start,
                    "|" if brackets.is_empty()
                        && source[..token.start]
                            .rsplit_once('\n')
                            .is_some_and(|(_, indent)| indent.trim().is_empty()) =>
                    {
                        return token.start;
                    }
                    _ => {}
                }
            }
            source.len()
        }
    }

    mod graph {
        use super::syntax::{
            Command, Token, TokenKind, commands, is_declaration, proof_header_end, tokens,
        };
        use sace_model::{
            Container, Contract, DependencyEdge, EdgeKind, ProjectedContainer, Snapshot,
            SymbolMapEntry, SymbolVersion, sha256_hex,
        };
        use std::collections::{BTreeMap, BTreeSet};
        use std::path::Path;

        pub(crate) const LANGUAGE: &str = "lean";

        #[derive(Debug)]
        pub(crate) struct Declaration {
            pub(crate) kind: String,
            pub(crate) name: Option<String>,
            pub(crate) visibility: &'static str,
            pub(crate) contract: Contract,
            pub(crate) doc: String,
        }

        fn declaration_name(keyword: &str, tail: &[Token<'_>]) -> Option<String> {
            if matches!(
                keyword,
                "macro"
                    | "macro_rules"
                    | "syntax"
                    | "elab"
                    | "elab_rules"
                    | "notation"
                    | "prefix"
                    | "postfix"
                    | "infix"
                    | "infixl"
                    | "infixr"
            ) {
                return tail.windows(5).find_map(|part| match part {
                    [open, name, assign, value, close]
                        if open.text == "("
                            && name.text == "name"
                            && assign.text == ":="
                            && value.kind == TokenKind::Word
                            && close.text == ")" =>
                    {
                        Some(value.text.to_owned())
                    }
                    _ => None,
                });
            }
            let first = tail.first()?;
            (first.kind == TokenKind::Word).then(|| first.text.to_owned())
        }

        pub(crate) fn declaration(body: &str) -> Option<Declaration> {
            let lexed = tokens(body);
            let spans = commands(body, &lexed);
            let [command] = spans.as_slice() else {
                return None;
            };
            if !is_declaration(command.keyword) {
                return None;
            }
            let prefix = lexed
                .iter()
                .filter(|token| token.end <= command.keyword_end);
            let visibility = if prefix.clone().any(|token| token.text == "private") {
                "private"
            } else if prefix.clone().any(|token| token.text == "protected") {
                "protected"
            } else {
                "public"
            };
            let doc = prefix
                .filter(|token| token.kind == TokenKind::Doc)
                .filter_map(|token| token.text.strip_prefix("/--")?.strip_suffix("-/"))
                .map(str::trim)
                .collect::<Vec<_>>()
                .join("\n");
            let tail = &lexed[lexed.partition_point(|token| token.end <= command.keyword_end)..];
            let name = declaration_name(command.keyword, tail);
            let end = if matches!(command.keyword, "theorem" | "lemma") {
                proof_header_end(body)
            } else {
                body.len()
            };
            // Preserve token adjacency in expressions such as universe applications.
            let mut surface = String::new();
            let mut previous = None;
            for token in lexed
                .iter()
                .filter(|token| token.end <= end && token.kind != TokenKind::Doc)
            {
                if previous.is_some_and(|offset| offset < token.start) {
                    surface.push(' ');
                }
                surface.push_str(token.text);
                previous = Some(token.end);
            }
            Some(Declaration {
                kind: command.keyword.into(),
                name,
                visibility,
                contract: Contract::new(LANGUAGE, surface),
                doc,
            })
        }

        fn scope_name<'a>(source: &'a str, span: Command<'_>) -> Option<&'a str> {
            let line = source[span.keyword_end..span.end].lines().next()?;
            let name = tokens(line).first().copied()?;
            (name.kind == TokenKind::Word).then_some(name.text)
        }

        fn namespace(scopes: &[Option<String>]) -> String {
            scopes
                .iter()
                .filter_map(Option::as_deref)
                .collect::<Vec<_>>()
                .join(".")
        }

        fn qualified_name(symbol: &SymbolVersion) -> String {
            if symbol.namespace.is_empty() {
                symbol.display_name.clone()
            } else {
                format!("{}.{}", symbol.namespace, symbol.display_name)
            }
        }

        fn symbol(
            container: &Container,
            index: usize,
            source: &str,
            span: Command<'_>,
            namespace: String,
        ) -> SymbolVersion {
            let body = &source[span.start..span.end];
            let extracted = declaration(body);
            let mut kind = span.keyword.to_string();
            let mut name = None;
            let mut visibility = "private";
            let mut doc = String::new();
            let mut contract = Contract::new(LANGUAGE, body.trim());
            if let Some(declaration) = extracted {
                kind = declaration.kind;
                name = declaration.name;
                visibility = declaration.visibility;
                doc = declaration.doc;
                contract = declaration.contract;
            }
            let display_name = name.unwrap_or_else(|| format!("#{kind}@{index}"));
            let (namespace, display_name) =
                if let Some(root_name) = display_name.strip_prefix("_root_.") {
                    (String::new(), root_name.to_owned())
                } else {
                    (namespace, display_name)
                };
            let identity = format!("{}\0{namespace}\0{display_name}", container.path_meta);
            let mut result = SymbolVersion {
                symbol_id: format!("sym_lean_{}", sha256_hex(identity.as_bytes())),
                alive: true,
                language: LANGUAGE.into(),
                kind,
                display_name,
                namespace,
                container_id: container.container_id.clone(),
                parent_id: None,
                visibility: visibility.into(),
                doc,
                body: body.into(),
                contract,
                refs: BTreeSet::new(),
                order_rank: u64::try_from(index + 1).unwrap_or(u64::MAX / 1024) * 1024,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: u32::try_from(
                    source[..span.start].bytes().filter(|b| *b == b'\n').count() + 1,
                )
                .ok(),
            };
            result.rehash();
            result
        }

        pub(crate) fn extract(
            snapshot: &mut Snapshot,
            path: &str,
            source: &str,
        ) -> Result<(), String> {
            let id = format!("ctr_lean_{}", sha256_hex(path.as_bytes()));
            let mut container = Container::new(id.clone(), LANGUAGE, "lean_module", path, true);
            let lexed = tokens(source);
            let commands = commands(source, &lexed);
            let header_end = commands
                .first()
                .map_or(source.len(), |command| command.start);
            if header_end != 0 {
                container.external_imports.push(source[..header_end].into());
            }
            let mut scopes = Vec::new();
            for (index, span) in commands.into_iter().enumerate() {
                let symbol = symbol(&container, index, source, span, namespace(&scopes));
                if snapshot.symbols.contains_key(&symbol.symbol_id) {
                    return Err(format!(
                        "duplicate Lean declaration {} in {path}",
                        qualified_name(&symbol)
                    ));
                }
                container.members.push(symbol.symbol_id.clone());
                snapshot.symbols.insert(symbol.symbol_id.clone(), symbol);
                match span.keyword {
                    "namespace" => scopes.push(scope_name(source, span).map(str::to_owned)),
                    "section" => scopes.push(None),
                    "end" => {
                        scopes.pop();
                    }
                    _ => {}
                }
            }
            container.rehash();
            snapshot.containers.insert(id, container);
            Ok(())
        }

        pub(crate) fn project(snapshot: &Snapshot, id: &str) -> Result<ProjectedContainer, String> {
            let container = snapshot
                .containers
                .get(id)
                .ok_or_else(|| format!("unknown Lean container {id}"))?;
            let mut text = container.external_imports.concat();
            let mut map = Vec::new();
            let mut symbols = snapshot
                .symbols
                .values()
                .filter(|s| s.alive && s.container_id == id)
                .collect::<Vec<_>>();
            symbols.sort_unstable_by(|a, b| {
                (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id))
            });
            for symbol in symbols {
                if !text.is_empty() && !text.ends_with('\n') && !symbol.body.starts_with('\n') {
                    text.push('\n');
                }
                let start = text.len();
                text.push_str(&symbol.body);
                map.push(SymbolMapEntry {
                    start_byte: start,
                    end_byte: text.len(),
                    symbol_id: Some(symbol.symbol_id.clone()),
                    line_offset: 1,
                });
            }
            let path = container.path_meta.clone();
            Ok(ProjectedContainer {
                files: BTreeMap::from([(path.clone(), text)]),
                maps: BTreeMap::from([(path, map)]),
            })
        }

        pub(crate) fn module_name(path: &Path) -> Option<String> {
            let base = path.with_extension("");
            let components = base
                .iter()
                .map(|part| part.to_str())
                .collect::<Option<Vec<_>>>()?;
            (!components.is_empty()).then(|| components.join("."))
        }

        #[derive(Debug, Default)]
        pub(crate) struct ReferenceIndex<'a> {
            declarations: BTreeMap<String, Vec<&'a SymbolVersion>>,
            modules: BTreeMap<String, Vec<&'a Container>>,
        }

        impl<'a> ReferenceIndex<'a> {
            pub(crate) fn new(snapshot: &'a Snapshot) -> Self {
                let mut result = Self::default();
                for symbol in snapshot.symbols.values().filter(|candidate| {
                    candidate.alive
                        && candidate.language == LANGUAGE
                        && is_declaration(&candidate.kind)
                }) {
                    let name = qualified_name(symbol);
                    if let Some((_, local)) = name.rsplit_once('.') {
                        result
                            .declarations
                            .entry(local.to_owned())
                            .or_default()
                            .push(symbol);
                    }
                    result.declarations.entry(name).or_default().push(symbol);
                }
                for container in snapshot
                    .containers
                    .values()
                    .filter(|c| c.language == LANGUAGE)
                {
                    let path = Path::new(&container.path_meta);
                    for parent in path.ancestors().skip(1) {
                        if let Some(module) = path.strip_prefix(parent).ok().and_then(module_name) {
                            result.modules.entry(module).or_default().push(container);
                        }
                    }
                }
                result
            }

            pub(crate) fn references(&self, symbol: &SymbolVersion) -> BTreeSet<DependencyEdge> {
                let lexed = tokens(&symbol.body);
                let mut refs = BTreeSet::new();
                for token in lexed
                    .into_iter()
                    .filter(|token| token.kind == TokenKind::Word)
                {
                    let spelling = token.text.strip_prefix("_root_.").unwrap_or(token.text);
                    if symbol.kind == "import" {
                        for container in self.modules.get(spelling).into_iter().flatten() {
                            refs.extend(container.members.iter().cloned().map(|to| {
                                DependencyEdge {
                                    to,
                                    kind: EdgeKind::References,
                                }
                            }));
                        }
                    } else if spelling != symbol.display_name && !is_declaration(spelling) {
                        for target in self.declarations.get(spelling).into_iter().flatten() {
                            if target.symbol_id != symbol.symbol_id
                                && (target.visibility != "private"
                                    || target.container_id == symbol.container_id)
                            {
                                refs.insert(DependencyEdge {
                                    to: target.symbol_id.clone(),
                                    kind: EdgeKind::References,
                                });
                            }
                        }
                    }
                }
                refs
            }
        }
    }

    mod validation {
        use super::adapter::relative_path;
        use super::graph::{LANGUAGE, project};
        use super::syntax::{TokenKind, tokens};
        use sace_model::{Diagnostic, ProjectedContainer, Snapshot};
        use std::collections::{BTreeMap, BTreeSet};
        use std::ffi::OsStr;
        use std::path::{Path, PathBuf};
        use std::process::{Command, Output};
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::Duration;
        use std::{fs, io};

        const CHECK_TIMEOUT: Duration = Duration::from_mins(2);

        const CONFIG: &[&str] = &[
            "lakefile.lean",
            "lakefile.toml",
            "lake-manifest.json",
            "lean-toolchain",
        ];

        fn selected(path: &Path) -> bool {
            path.extension() == Some(OsStr::new("lean"))
                || path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| CONFIG.contains(&name))
        }

        /// Every Lean source and Lake configuration file under `root` (the shared
        /// `sace_host::WorkspaceDiscovery`), keyed by its relative path.
        pub(crate) fn source_files(root: &Path) -> Result<BTreeMap<String, PathBuf>, String> {
            let listing = sace_host::WorkspaceDiscovery::new(root)
                .select(|relative| selected(Path::new(relative)))
                .git_timeout(Duration::from_secs(10))
                .discover()?;
            Ok(listing
                .paths
                .into_iter()
                .map(|relative| {
                    let path = root.join(&relative);
                    (relative, path)
                })
                .collect())
        }

        #[derive(Debug)]
        pub(crate) struct Mirror {
            path: PathBuf,
            files: BTreeSet<String>,
        }

        impl Drop for Mirror {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.path);
            }
        }

        fn diagnostic(id: impl Into<String>, line: u32, message: impl Into<String>) -> Diagnostic {
            Diagnostic {
                symbol_id: id.into(),
                line,
                message: message.into(),
                suggestion: None,
            }
        }

        fn project_sources(
            snapshot: &Snapshot,
        ) -> Result<BTreeMap<String, ProjectedContainer>, String> {
            snapshot
                .containers
                .values()
                .filter(|c| c.language == LANGUAGE)
                .map(|container| {
                    Ok((
                        container.path_meta.clone(),
                        project(snapshot, &container.container_id)?,
                    ))
                })
                .collect()
        }

        fn mismatch(path: &Path, bytes: &[u8]) -> bool {
            !fs::read(path).is_ok_and(|existing| existing == bytes)
        }

        fn location(text: &str, line: usize) -> Option<usize> {
            if line == 1 {
                return Some(0);
            }
            text.match_indices('\n')
                .nth(line.checked_sub(2)?)
                .map(|(index, _)| index + 1)
        }

        fn attribute(
            projected: &BTreeMap<String, ProjectedContainer>,
            path: &str,
            line: usize,
            message: &str,
        ) -> Option<Diagnostic> {
            let file = projected.get(path)?;
            let text = file.files.get(path)?;
            let position = location(text, line)?;
            let entry = file
                .maps
                .get(path)?
                .iter()
                .find(|entry| entry.start_byte <= position && position < entry.end_byte)?;
            let relative = text[entry.start_byte..position]
                .bytes()
                .filter(|b| *b == b'\n')
                .count()
                + 1;
            Some(diagnostic(
                entry.symbol_id.as_ref()?,
                u32::try_from(relative).ok()?,
                message,
            ))
        }

        fn package_dir(root: &Path, file: &Path) -> Option<PathBuf> {
            root.join(file)
                .ancestors()
                .skip(1)
                .take_while(|path| path.starts_with(root))
                .find(|path| {
                    path.join("lakefile.lean").is_file() || path.join("lakefile.toml").is_file()
                })
                .map(Path::to_path_buf)
        }

        fn lean_tool(executable: &str) -> PathBuf {
            std::env::var_os("ELAN_HOME")
                .filter(|home| !home.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    ["HOME", "USERPROFILE"]
                        .into_iter()
                        .filter_map(std::env::var_os)
                        .find(|home| !home.is_empty())
                        .map(|home| PathBuf::from(home).join(".elan"))
                })
                .map(|home| {
                    home.join("bin")
                        .join(format!("{executable}{}", std::env::consts::EXE_SUFFIX))
                })
                .filter(|tool| tool.is_file())
                .unwrap_or_else(|| PathBuf::from(executable))
        }

        /// Run `command` to completion or `timeout`. The child leads its own process group
        /// (`sace_host::spawn_in_group`), and a timeout kills its WHOLE tree
        /// (`sace_host::wait_bounded` -> `kill_tree`: POSIX `kill -s KILL -- -<pgid>`, Windows
        /// `taskkill /T /F`), so a `lake` that started `lean` workers never leaves them running.
        fn bounded_output(command: &mut Command, timeout: Duration) -> io::Result<Output> {
            // Files keep the wait independent of stdout/stderr capacity and inherited pipes.
            let capture = Mirror::new().map_err(io::Error::other)?;
            let stdout = capture.path.join("stdout");
            let stderr = capture.path.join("stderr");
            command
                .stdout(fs::File::create(&stdout)?)
                .stderr(fs::File::create(&stderr)?);
            let mut child = sace_host::spawn_in_group(command)?;
            let exit = sace_host::wait_bounded(&mut child, timeout)?;
            if exit.timed_out {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "command timed out"));
            }
            Ok(Output {
                status: exit.status,
                stdout: fs::read(stdout)?,
                stderr: fs::read(stderr)?,
            })
        }

        #[cfg(all(test, unix))]
        mod tests {
            use super::bounded_output;
            use std::io;
            use std::time::Duration;

            #[test]
            fn terminates_a_stalled_validation_command() {
                let mut command = sace_host::command("sh");
                command.args(["-c", "exec sleep 15"]);
                let error = bounded_output(&mut command, Duration::from_millis(50))
                    .expect_err("command should time out");
                assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            }

            /// The old loop only `child.kill()`ed the direct child: a `lake` whose `lean`
            /// worker (here a backgrounded `sleep`) outlived the timeout kept running.
            #[test]
            fn a_timed_out_command_loses_its_whole_process_tree() {
                let pid_file =
                    std::env::temp_dir().join(format!("sace-lean-tree-{}.pid", std::process::id()));
                let _ = std::fs::remove_file(&pid_file);
                let mut command = sace_host::command("sh");
                command
                    .args(["-c", "sleep 60 & echo $! > \"$1\"; wait", "sh"])
                    .arg(&pid_file);
                let error = bounded_output(&mut command, Duration::from_millis(400))
                    .expect_err("command should time out");
                assert_eq!(error.kind(), io::ErrorKind::TimedOut);
                let grandchild = std::fs::read_to_string(&pid_file).expect("pid file");
                let grandchild = grandchild.trim().to_string();
                let alive = || {
                    sace_host::command("kill")
                        .args(["-0", &grandchild])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                        .is_ok_and(|s| s.success())
                };
                let mut gone = false;
                for _ in 0..200 {
                    if !alive() {
                        gone = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _ = std::fs::remove_file(&pid_file);
                assert!(gone, "grandchild {grandchild} survived the timeout");
            }
        }

        fn output_diagnostics(
            output: &Output,
            root: &Path,
            cwd: &Path,
            projected: &BTreeMap<String, ProjectedContainer>,
        ) -> Vec<Diagnostic> {
            let logs = format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let mut diagnostics = Vec::new();
            for line in logs.lines() {
                let location = line
                    .strip_prefix("error: ")
                    .or_else(|| line.strip_prefix("warning: "))
                    .unwrap_or(line);
                let Some((file, suffix)) = location.split_once(".lean:") else {
                    continue;
                };
                let Some((number, rest)) = suffix.split_once(':') else {
                    continue;
                };
                let Ok(number) = number.trim().parse::<usize>() else {
                    continue;
                };
                let file = cwd.join(format!("{file}.lean"));
                let Ok(file) = file.strip_prefix(root) else {
                    continue;
                };
                let path = file
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/");
                let text = rest.split_once(':').map_or(rest, |(_, text)| text).trim();
                if let Some(diagnostic) = attribute(projected, &path, number, text) {
                    diagnostics.push(diagnostic);
                } else {
                    diagnostics.push(diagnostic("__adapter__", 1, line));
                }
            }
            if diagnostics.is_empty() && !output.status.success() {
                diagnostics.push(diagnostic(
                    "__adapter__",
                    1,
                    format!("Lean failed: {}", logs.trim()),
                ));
            }
            diagnostics
        }

        impl Mirror {
            pub(crate) fn new() -> Result<Self, String> {
                static NEXT: AtomicU64 = AtomicU64::new(0);
                loop {
                    let number = NEXT.fetch_add(1, Ordering::Relaxed);
                    let path = std::env::temp_dir()
                        .join(format!("sace-lean-{}-{number}", std::process::id()));
                    match fs::create_dir(&path) {
                        Ok(()) => {
                            let path = sace_host::canonical_plain(&path).map_err(|error| error.to_string())?;
                            return Ok(Self {
                                path,
                                files: BTreeSet::new(),
                            });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(error.to_string()),
                    }
                }
            }

            fn sync(
                &mut self,
                root: &Path,
                projected: &BTreeMap<String, ProjectedContainer>,
            ) -> Result<(), String> {
                let mut inputs: BTreeMap<String, Option<PathBuf>> = source_files(root)?
                    .into_iter()
                    .map(|(k, v)| (k, Some(v)))
                    .collect();
                inputs.extend(projected.keys().cloned().map(|path| (path, None)));
                let files = inputs.keys().cloned().collect::<BTreeSet<_>>();
                for path in self.files.difference(&files) {
                    fs::remove_file(self.path.join(relative_path(path)?))
                        .map_err(|error| format!("{path}: {error}"))?;
                }
                for (path, disk) in inputs {
                    let file = self.path.join(relative_path(&path)?);
                    let bytes = if let Some(disk) = disk {
                        fs::read(disk).map_err(|error| format!("{path}: {error}"))?
                    } else {
                        projected[&path].files[&path].as_bytes().to_vec()
                    };
                    if mismatch(&file, &bytes) {
                        if let Some(parent) = file.parent() {
                            fs::create_dir_all(parent)
                                .map_err(|error| format!("{path}: {error}"))?;
                        }
                        fs::write(file, bytes).map_err(|error| format!("{path}: {error}"))?;
                    }
                }
                self.files = files;
                Ok(())
            }

            pub(crate) fn validate(
                &mut self,
                root: &Path,
                snapshot: &Snapshot,
                wanted: &BTreeSet<String>,
            ) -> Result<Vec<Diagnostic>, String> {
                let mut targets = BTreeSet::new();
                let mut diagnostics = Vec::new();
                for id in wanted {
                    let Some(symbol) = snapshot.symbols.get(id).filter(|symbol| symbol.alive)
                    else {
                        continue;
                    };
                    let Some(container) = snapshot.containers.get(&symbol.container_id) else {
                        continue;
                    };
                    if container.language != LANGUAGE {
                        continue;
                    }
                    targets.insert(container.path_meta.clone());
                    for token in tokens(&symbol.body)
                        .into_iter()
                        .filter(|token| token.kind == TokenKind::Word)
                    {
                        if matches!(token.text, "sorry" | "admit" | "axiom") {
                            let line = symbol.body[..token.start]
                                .bytes()
                                .filter(|b| *b == b'\n')
                                .count()
                                + 1;
                            diagnostics.push(diagnostic(
                                id,
                                u32::try_from(line).unwrap_or(u32::MAX),
                                format!("Lean proof policy forbids {}", token.text),
                            ));
                        }
                    }
                }
                if targets.is_empty() || !diagnostics.is_empty() {
                    return Ok(diagnostics);
                }
                let projected = project_sources(snapshot)?;
                self.sync(root, &projected)?;
                for target in targets {
                    let relative = relative_path(&target)?;
                    let package = package_dir(&self.path, relative);
                    let (cwd, mut command) = if let Some(package) = &package {
                        let path = self.path.join(relative);
                        let path = path
                            .strip_prefix(package)
                            .map_err(|error| error.to_string())?;
                        let mut command = sace_host::command(lean_tool("lake"));
                        command.args(["--wfail", "--no-ansi", "build"]);
                        if path.file_name() != Some(OsStr::new("lakefile.lean")) {
                            command.arg(path);
                        }
                        (package.as_path(), command)
                    } else {
                        let mut command = sace_host::command(lean_tool("lean"));
                        command.arg("-DwarningAsError=true").arg(relative);
                        (self.path.as_path(), command)
                    };
                    let output = bounded_output(command.current_dir(cwd), CHECK_TIMEOUT)
                        .map_err(|error| format!("could not check {target}: {error}"))?;
                    diagnostics.extend(output_diagnostics(&output, &self.path, cwd, &projected));
                }
                Ok(diagnostics)
            }
        }
    }

    mod adapter {
        use super::graph::{LANGUAGE, ReferenceIndex, declaration, extract, project};
        use super::validation::Mirror;
        use sace_model::{Contract, Snapshot, SymbolVersion};
        use serde::Deserialize;
        use serde_json::{Value, json};
        use std::collections::{BTreeMap, BTreeSet};
        use std::io::{self, BufRead, Write};
        use std::path::{Path, PathBuf};

        #[derive(Debug, Deserialize)]
        struct Request {
            id: u64,
            method: String,
            params: Value,
        }

        #[derive(Debug, Default)]
        struct Adapter {
            root: Option<PathBuf>,
            mirror: Option<Mirror>,
        }

        fn field<T: serde::de::DeserializeOwned>(params: &Value, key: &str) -> Result<T, String> {
            serde_json::from_value(
                params
                    .get(key)
                    .cloned()
                    .ok_or_else(|| format!("missing {key}"))?,
            )
            .map_err(|error| format!("invalid {key}: {error}"))
        }

        pub(crate) fn relative_path(path: &str) -> Result<&Path, String> {
            let path = Path::new(path);
            if path.as_os_str().is_empty()
                || !path
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
            {
                return Err(format!("invalid Lean source path: {}", path.display()));
            }
            Ok(path)
        }

        fn parse(body: &str) -> Value {
            let Some(declaration) = declaration(body) else {
                return json!({"ok": false, "syntax_error": {"line": 1, "message": "expected one Lean declaration"}});
            };
            json!({
                "ok": true,
                "kind": declaration.kind,
                "display_name": declaration.name,
                "visibility": declaration.visibility,
                "contract": declaration.contract,
                "doc": declaration.doc
            })
        }

        fn analyze(snapshot: &Snapshot, symbol: &SymbolVersion) -> Result<Value, String> {
            let (contract, doc) = if super::syntax::is_declaration(&symbol.kind) {
                let declaration = declaration(&symbol.body).ok_or_else(|| {
                    "expected one Lean declaration in the edited symbol".to_string()
                })?;
                if declaration.kind != symbol.kind {
                    return Err(format!("expected Lean {} declaration", symbol.kind));
                }
                if let Some(name) = declaration.name
                    && name.strip_prefix("_root_.").unwrap_or(&name) != symbol.display_name
                {
                    return Err("Lean declaration name differs from its graph identity".into());
                }
                (declaration.contract, declaration.doc)
            } else {
                (Contract::new(LANGUAGE, symbol.body.trim()), String::new())
            };
            Ok(
                json!({"contract": contract, "doc": doc, "refs": ReferenceIndex::new(snapshot).references(symbol)}),
            )
        }

        impl Adapter {
            fn import(&mut self, method: &str, params: &Value) -> Result<Value, String> {
                let root: PathBuf = field(params, "repo_root")?;
                let root = sace_host::canonical_plain(&root)
                    .map_err(|e| format!("{}: {e}", root.display()))?;
                let workspace = sace_host::WorkspaceDiscovery::new(&root).select(|path| {
                    Path::new(path)
                        .extension()
                        .and_then(std::ffi::OsStr::to_str)
                        == Some("lean")
                });
                let loaded = if params.get("files").is_some() {
                    let files: Vec<String> = field(params, "files")?;
                    workspace.load_files(&files)?
                } else if method == "import_files" {
                    let files: Vec<String> = if params.get("paths").is_some() {
                        field(params, "paths")?
                    } else if params.get("rel_paths").is_some() {
                        field(params, "rel_paths")?
                    } else {
                        return Err("missing files".to_string());
                    };
                    workspace.load_files(&files)?
                } else {
                    workspace.load_repo()?
                };
                loaded.report("sace-adapter-lean");
                let mut snapshot = Snapshot::default();
                for (path, source) in loaded.files {
                    extract(&mut snapshot, &path, &source)?;
                }
                let index = ReferenceIndex::new(&snapshot);
                let refs = snapshot
                    .symbols
                    .values()
                    .map(|symbol| (symbol.symbol_id.clone(), index.references(symbol)))
                    .collect::<BTreeMap<_, _>>();
                for (id, refs) in refs {
                    if let Some(symbol) = snapshot.symbols.get_mut(&id) {
                        symbol.refs = refs;
                        symbol.rehash();
                    }
                }
                self.root = Some(root);
                snapshot.compute_id();
                serde_json::to_value(snapshot).map_err(|e| e.to_string())
            }

            fn handle(&mut self, method: &str, params: &Value) -> Result<Value, String> {
                match method {
                    "classify_compat" => {
                        let old: Contract = field(params, "old")?;
                        let new: Contract = field(params, "new")?;
                        Ok(json!({"compat": if old == new { "Identical" } else { "Breaking" }}))
                    }
                    "parse_symbol" => Ok(parse(&field::<String>(params, "body")?)),
                    "import_repo" | "import_files" => self.import(method, params),
                    "project_container" => {
                        let snapshot = field(params, "snapshot")?;
                        let id: String = field(params, "container_id")?;
                        serde_json::to_value(project(&snapshot, &id)?).map_err(|e| e.to_string())
                    }
                    "analyze_symbol" => {
                        let snapshot: Snapshot = field(params, "snapshot")?;
                        let id: String = field(params, "symbol_id")?;
                        let symbol = snapshot
                            .symbols
                            .get(&id)
                            .ok_or_else(|| format!("unknown symbol {id}"))?;
                        analyze(&snapshot, symbol)
                    }
                    "compute_derived_writes" => Ok(json!({"derived_writes": {}})),
                    "impacted" => {
                        let snapshot: Snapshot = field(params, "snapshot")?;
                        let target: String = field(params, "target")?;
                        let callers: BTreeSet<_> = snapshot
                            .symbols
                            .values()
                            .filter(|symbol| {
                                symbol.alive && symbol.refs.iter().any(|edge| edge.to == target)
                            })
                            .map(|symbol| &symbol.symbol_id)
                            .collect();
                        Ok(json!({"impacted": callers}))
                    }
                    "validate_scoped" => {
                        let snapshot = field(params, "snapshot")?;
                        let ids = field(params, "to_check")?;
                        let root = std::env::var_os("SACE_LEAN_ROOT")
                            .map(PathBuf::from)
                            .or_else(|| std::env::var_os("SACE_REPO_ROOT").map(PathBuf::from))
                            .or_else(|| self.root.clone())
                            .ok_or_else(|| {
                                "set SACE_LEAN_ROOT to the Lean repository root".to_string()
                            })?;
                        if self.mirror.is_none() {
                            self.mirror = Some(Mirror::new()?);
                        }
                        let mirror = self
                            .mirror
                            .as_mut()
                            .ok_or_else(|| "missing Lean mirror".to_string())?;
                        let diagnostics = mirror.validate(&root, &snapshot, &ids)?;
                        Ok(json!({"diagnostics": diagnostics}))
                    }
                    _ => Err(format!("unsupported Lean adapter method: {method}")),
                }
            }
        }

        pub(crate) fn run() -> io::Result<()> {
            let mut adapter = Adapter::default();
            let mut output = io::stdout().lock();
            for line in io::stdin().lock().lines() {
                let line = line?;
                let response = match serde_json::from_str::<Request>(&line) {
                    Ok(request) => match adapter.handle(&request.method, &request.params) {
                        Ok(result) => json!({"id": request.id, "ok": true, "result": result}),
                        Err(error) => json!({"id": request.id, "ok": false, "error": error}),
                    },
                    Err(error) => json!({"id": 0, "ok": false, "error": error.to_string()}),
                };
                serde_json::to_writer(&mut output, &response)?;
                writeln!(output)?;
                output.flush()?;
            }
            Ok(())
        }
    }

    pub(super) use adapter::run;
}

fn main() -> std::io::Result<()> {
    lean_sidecar::run()
}
