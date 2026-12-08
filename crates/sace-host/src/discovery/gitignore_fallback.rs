use super::IgnoreMatch;
use std::collections::BTreeMap;
use std::path::Path;

/// Native matching for an ignore file when Git is unavailable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RootGitignore {
    rules: Vec<Rule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    original: String,
    line: usize,
    anchored: bool,
    dir_only: bool,
    negated: bool,
    pattern: Vec<Token>,
}

impl RootGitignore {
    /// The rules of `root/.gitignore` (none when the file is absent or unreadable).
    pub fn load(root: &Path) -> Self {
        let path = root.join(".gitignore");
        if !std::fs::symlink_metadata(&path).is_ok_and(|entry| entry.is_file()) {
            return Self::default();
        }
        std::fs::read(path).map_or_else(|_| Self::default(), |bytes| Self::from_bytes(&bytes))
    }

    /// The rules of an ignore file whose contents are `text`.
    pub fn parse(text: &str) -> Self {
        Self::from_bytes(text.as_bytes())
    }

    pub(super) fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            rules: bytes
                .strip_prefix(b"\xef\xbb\xbf")
                .unwrap_or(bytes)
                .split(|byte| *byte == b'\n')
                .enumerate()
                .filter_map(|(line, raw)| Rule::parse(line + 1, raw))
                .collect(),
        }
    }

    fn matching_rule(&self, rel: &str, is_dir: bool) -> Option<&Rule> {
        self.rules
            .iter()
            .rev()
            .find(|rule| rule.matches(rel, is_dir))
    }

    /// Whether repo-relative `rel` itself (a directory when `is_dir`) is ignored.
    pub fn ignored(&self, rel: &str, is_dir: bool) -> bool {
        self.matching_rule(rel, is_dir)
            .is_some_and(|rule| !rule.negated)
    }

    /// Whether file `rel` or one of its directories is ignored.
    pub fn ignores_path(&self, rel: &str) -> bool {
        self.match_path(rel, "")
            .is_some_and(|rule| !rule.pattern.starts_with('!'))
    }

    pub(super) fn match_path(&self, rel: &str, source: &str) -> Option<IgnoreMatch> {
        match_hierarchy(rel, |prefix, is_dir| {
            self.matching_rule(prefix, is_dir)
                .map(|rule| rule.provenance(source))
        })
    }
}

impl Rule {
    fn parse(line: usize, raw: &[u8]) -> Option<Self> {
        let raw = trim_trailing_spaces(raw.strip_suffix(b"\r").unwrap_or(raw));
        if raw.is_empty() || raw.first() == Some(&b'#') {
            return None;
        }
        let negated = raw.first() == Some(&b'!');
        let pattern = raw.get(usize::from(negated)..)?;
        let dir_only = pattern.ends_with(b"/");
        let pattern = pattern.strip_suffix(b"/").unwrap_or(pattern);
        let anchored = pattern.contains(&b'/');
        let pattern = pattern.strip_prefix(b"/").unwrap_or(pattern);
        if pattern.is_empty() {
            return None;
        }
        Some(Self {
            original: String::from_utf8_lossy(raw).into_owned(),
            line,
            anchored,
            dir_only,
            negated,
            pattern: parse_pattern(pattern)?,
        })
    }

    fn matches(&self, rel: &str, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        let subject = if self.anchored {
            rel
        } else {
            rel.rsplit('/').next().unwrap_or(rel)
        };
        matches_pattern(&self.pattern, subject.as_bytes())
    }

    fn provenance(&self, source: &str) -> IgnoreMatch {
        IgnoreMatch {
            source: source.to_owned(),
            line: self.line,
            pattern: self.original.clone(),
        }
    }
}

fn trim_trailing_spaces(mut raw: &[u8]) -> &[u8] {
    while let Some(prefix) = raw.strip_suffix(b" ") {
        let backslashes = prefix
            .iter()
            .rev()
            .take_while(|byte| **byte == b'\\')
            .count();
        if backslashes % 2 == 1 {
            break;
        }
        raw = prefix;
    }
    raw
}

fn match_hierarchy(
    rel: &str,
    mut match_entry: impl FnMut(&str, bool) -> Option<IgnoreMatch>,
) -> Option<IgnoreMatch> {
    let path = rel.trim_end_matches('/');
    for (end, _) in path.match_indices('/') {
        if let Some(rule) = match_entry(&path[..end], true)
            && !rule.pattern.starts_with('!')
        {
            return Some(rule);
        }
    }
    match_entry(path, path != rel)
}

pub(super) fn workspace_matches(root: &Path, paths: &[String]) -> BTreeMap<String, IgnoreMatch> {
    let mut rule_files = BTreeMap::new();
    paths
        .iter()
        .filter(|path| {
            let rel = path.trim_end_matches('/');
            super::plain_relative(rel) && !rel.split('/').any(super::policy::vcs_metadata)
        })
        .filter_map(|path| {
            let rule = match_hierarchy(path, |entry, is_dir| {
                let parent = entry.rsplit_once('/').map_or("", |(dir, _)| dir);
                let mut dirs = std::iter::successors(Some(parent), |dir| {
                    dir.rsplit_once('/')
                        .map(|(ancestor, _)| ancestor)
                        .or_else(|| (!dir.is_empty()).then_some(""))
                });
                dirs.find_map(|dir| {
                    let relative = if dir.is_empty() {
                        Some(entry)
                    } else {
                        entry.get((dir.len() + 1)..)
                    }?;
                    let rules = rule_files.entry(dir.to_owned()).or_insert_with(|| {
                        let source = if dir.is_empty() {
                            ".gitignore".to_owned()
                        } else {
                            format!("{dir}/.gitignore")
                        };
                        (source, RootGitignore::load(&root.join(dir)))
                    });
                    rules
                        .1
                        .matching_rule(relative, is_dir)
                        .map(|rule| rule.provenance(&rules.0))
                })
            })?;
            Some((path.clone(), rule))
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Literal(u8),
    Character,
    Segment,
    Directories,
    Path,
    Class {
        entries: Vec<ClassEntry>,
        negated: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClassEntry {
    Byte(u8),
    Range(u8, u8),
    Named(Vec<u8>),
}

impl ClassEntry {
    fn contains(&self, byte: u8) -> bool {
        match self {
            Self::Byte(literal) => *literal == byte,
            Self::Range(start, end) => (*start..=*end).contains(&byte),
            Self::Named(name) => class_contains(name, byte).unwrap_or_default(),
        }
    }
}

fn class_contains(name: &[u8], byte: u8) -> Option<bool> {
    Some(match name {
        b"alnum" => byte.is_ascii_alphanumeric(),
        b"alpha" => byte.is_ascii_alphabetic(),
        b"blank" => matches!(byte, b' ' | b'\t'),
        b"cntrl" => byte.is_ascii_control(),
        b"digit" => byte.is_ascii_digit(),
        b"graph" => byte.is_ascii_graphic(),
        b"lower" => byte.is_ascii_lowercase(),
        b"print" => byte.is_ascii_graphic() || byte == b' ',
        b"punct" => byte.is_ascii_punctuation(),
        b"space" => matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c),
        b"upper" => byte.is_ascii_uppercase(),
        b"xdigit" => byte.is_ascii_hexdigit(),
        _ => return None,
    })
}

fn class_byte(pattern: &[u8]) -> Option<(u8, &[u8])> {
    match pattern {
        [b'\\', byte, rest @ ..] | [byte, rest @ ..] => Some((*byte, rest)),
        [] => None,
    }
}

fn parse_class(mut pattern: &[u8]) -> Option<(Token, &[u8])> {
    let negated = matches!(pattern.first(), Some(b'!' | b'^'));
    pattern = pattern.get(usize::from(negated)..)?;
    let mut entries = Vec::new();
    while !pattern.is_empty() {
        if let Some(rest) = pattern.strip_prefix(b"]")
            && !entries.is_empty()
        {
            return Some((Token::Class { entries, negated }, rest));
        }
        if let Some(class) = pattern.strip_prefix(b"[:") {
            let end = class.windows(2).position(|bytes| bytes == b":]")?;
            let name = class.get(..end)?;
            class_contains(name, 0)?;
            entries.push(ClassEntry::Named(name.to_vec()));
            pattern = class.get(end + 2..)?;
            continue;
        }
        let (start, rest) = class_byte(pattern)?;
        if let [b'-', next, ..] = rest
            && *next != b']'
        {
            let (end, after) = class_byte(rest.get(1..)?)?;
            entries.push(ClassEntry::Range(start, end));
            pattern = after;
            continue;
        }
        entries.push(ClassEntry::Byte(start));
        pattern = rest;
    }
    None
}

fn parse_pattern(mut pattern: &[u8]) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    while let Some((&first, rest)) = pattern.split_first() {
        pattern = rest;
        let token = match first {
            b'?' => Token::Character,
            b'\\' => {
                let (&literal, after) = rest.split_first()?;
                pattern = after;
                Token::Literal(literal)
            }
            b'[' => {
                let (class, after) = parse_class(rest)?;
                pattern = after;
                class
            }
            b'*' => {
                let repeats = rest.iter().take_while(|byte| **byte == b'*').count();
                pattern = rest.get(repeats..)?;
                let starts_segment =
                    tokens.is_empty() || tokens.last() == Some(&Token::Literal(b'/'));
                if repeats > 0 && starts_segment && pattern.is_empty() {
                    Token::Path
                } else if repeats > 0 && starts_segment && pattern.starts_with(b"/") {
                    pattern = pattern.get(1..)?;
                    Token::Directories
                } else {
                    Token::Segment
                }
            }
            byte => Token::Literal(byte),
        };
        tokens.push(token);
    }
    Some(tokens)
}

fn matches_pattern(tokens: &[Token], subject: &[u8]) -> bool {
    if let [Token::Literal(first), ..] = tokens
        && subject.first() != Some(first)
    {
        return false;
    }
    // Match positions for successive pattern tokens keep wildcard work linear in the product
    // of the pattern and subject lengths, including adversarial inputs such as "*a*a*a*".
    let mut reachable = vec![false; subject.len() + 1];
    let mut next = reachable.clone();
    reachable[0] = true;
    for token in tokens {
        let repeat = matches!(token, Token::Path | Token::Segment | Token::Directories);
        next[0] = repeat && reachable[0];
        let mut scanning_directories = next[0];
        for (index, byte) in subject.iter().copied().enumerate() {
            next[index + 1] = match token {
                Token::Literal(value) => reachable[index] && *value == byte,
                Token::Character => reachable[index] && byte != b'/',
                Token::Segment => reachable[index + 1] || next[index] && byte != b'/',
                Token::Path => reachable[index + 1] || next[index],
                Token::Directories => {
                    scanning_directories |= reachable[index];
                    reachable[index + 1] || scanning_directories && byte == b'/'
                }
                Token::Class { entries, negated } => {
                    reachable[index]
                        && byte != b'/'
                        && *negated != entries.iter().any(|entry| entry.contains(byte))
                }
            };
        }
        if !next.iter().any(|position| *position) {
            return false;
        }
        std::mem::swap(&mut reachable, &mut next);
    }
    reachable[subject.len()]
}

#[cfg(test)]
pub(super) fn glob(pattern: &[u8], subject: &[u8]) -> bool {
    parse_pattern(pattern).is_some_and(|tokens| matches_pattern(&tokens, subject))
}
