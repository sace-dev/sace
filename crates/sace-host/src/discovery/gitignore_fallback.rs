use std::path::Path;

/// The simple patterns of a root `.gitignore` (`*`, `**`, `?`, anchored and directory-only
/// rules), the non-Git fallback of [`super::WorkspaceDiscovery`]. Negations are never applied: they
/// must not hide a file by accident.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RootGitignore {
    /// `(pattern, anchored, dir_only)`
    pub(super) rules: Vec<(String, bool, bool)>,
}

impl RootGitignore {
    /// The rules of `root/.gitignore` (none when it is unreadable).
    pub fn load(root: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(root.join(".gitignore")) else {
            return Self::default();
        };
        Self::parse(&text)
    }

    /// The rules of a root `.gitignore` whose contents are `text`.
    pub fn parse(text: &str) -> Self {
        let mut rules = Vec::new();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                continue;
            }
            let dir_only = line.ends_with('/');
            let pat = line.trim_end_matches('/');
            let anchored = pat.starts_with('/') || pat.trim_start_matches('/').contains('/');
            let pat = pat.trim_start_matches('/').to_string();
            if !pat.is_empty() {
                rules.push((pat, anchored, dir_only));
            }
        }
        Self { rules }
    }

    /// Whether repo-relative `rel` itself (a directory when `is_dir`) is ignored.
    pub fn ignored(&self, rel: &str, is_dir: bool) -> bool {
        self.rules.iter().any(|(pat, anchored, dir_only)| {
            if *dir_only && !is_dir {
                return false;
            }
            let subject = if *anchored {
                rel
            } else {
                rel.rsplit('/').next().unwrap_or(rel)
            };
            glob(pat.as_bytes(), subject.as_bytes())
        })
    }

    /// Whether file `rel` or one of its directories is ignored.
    pub fn ignores_path(&self, rel: &str) -> bool {
        let mut prefix = String::new();
        let mut parts = rel.split('/').peekable();
        while let Some(part) = parts.next() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if self.ignored(&prefix, parts.peek().is_some()) {
                return true;
            }
        }
        false
    }
}

/// `*` (within a segment), `**` (across segments; `**/` matches whole segments) and `?` glob
/// match of `p` against `s`.
pub(super) fn glob(p: &[u8], s: &[u8]) -> bool {
    let Some((&first, rest)) = p.split_first() else {
        return s.is_empty();
    };
    let tail = |k: usize| s.get(k..).unwrap_or_default();
    match first {
        b'*' if rest.first() == Some(&b'*') => {
            let slash = rest.get(1) == Some(&b'/');
            let rest = rest.get(if slash { 2 } else { 1 }..).unwrap_or_default();
            (0..=s.len())
                .any(|k| (!slash || k == 0 || s.get(k - 1) == Some(&b'/')) && glob(rest, tail(k)))
        }
        b'*' => (0..=s.len())
            .take_while(|&k| k == 0 || s.get(k - 1) != Some(&b'/'))
            .any(|k| glob(rest, tail(k))),
        b'?' => s
            .split_first()
            .is_some_and(|(&c, tail)| c != b'/' && glob(rest, tail)),
        c => s
            .split_first()
            .is_some_and(|(&d, tail)| d == c && glob(rest, tail)),
    }
}
