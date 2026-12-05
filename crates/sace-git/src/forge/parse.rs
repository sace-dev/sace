//! Validation and CLI output parsing helpers for forge ports.

use super::{ExistingPr, ForgeError, OpenedPr};
use crate::pr::is_plain_git_name;
use std::collections::BTreeMap;
use std::iter::Peekable;
use std::str::Chars;

/// The `gh pr list --jq` filter: same-repository PRs as `number<TAB>url<TAB>base` lines.
pub(super) const GH_FIND_JQ: &str =
    ".[] | select(.isCrossRepository == false) | [.number,.url,.baseRefName] | @tsv";

pub(super) fn check_branch(name: &str) -> Result<(), ForgeError> {
    if is_plain_git_name(name) {
        Ok(())
    } else {
        Err(ForgeError::Invalid(format!("invalid branch name `{name}`")))
    }
}

fn is_pr_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())
}

pub(super) fn check_pr_id(id: &str) -> Result<(), ForgeError> {
    if is_pr_id(id) {
        Ok(())
    } else {
        Err(ForgeError::Invalid(format!(
            "pull request id `{id}` is not a number"
        )))
    }
}

pub(super) fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| String::from(*arg)).collect()
}

pub(super) fn parse_error(program: &str, output: &str) -> ForgeError {
    ForgeError::Parse {
        program: program.to_owned(),
        output: output.chars().take(200).collect(),
    }
}

/// The candidate into `base_branch`, else the first one.
pub(super) fn pick_existing(candidates: Vec<ExistingPr>, base_branch: &str) -> Option<ExistingPr> {
    let mut candidates = candidates.into_iter();
    let first = candidates.next()?;
    if first.base_branch == base_branch {
        return Some(first);
    }
    Some(
        candidates
            .find(|pr| pr.base_branch == base_branch)
            .unwrap_or(first),
    )
}

/// Reads `gh pr list ... --jq GH_FIND_JQ` output.
pub(super) fn parse_gh_pr_list(output: &str) -> Result<Vec<ExistingPr>, ForgeError> {
    output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let mut fields = line.split('\t');
            match (fields.next(), fields.next(), fields.next(), fields.next()) {
                (Some(id), Some(url), Some(base), None) if is_pr_id(id) => Ok(ExistingPr {
                    id: id.to_owned(),
                    url: url.to_owned(),
                    base_branch: base.to_owned(),
                }),
                _ => Err(parse_error("gh", line)),
            }
        })
        .collect()
}

/// Reads `glab mr list --output json`: the top-level `iid`, `target_branch` and `web_url` of
/// each merge request (nested `author` / `assignee` objects carry their own `web_url`), skipping
/// merge requests from a fork.
pub(super) fn parse_glab_mr_list(
    output: &str,
    base_url: &str,
) -> Result<Vec<ExistingPr>, ForgeError> {
    if output.trim().is_empty() {
        return Ok(Vec::new());
    }
    let objects = json_array_of_objects(output).ok_or_else(|| parse_error("glab", output))?;
    let mut found = Vec::new();
    for fields in objects {
        if let (Some(source), Some(target)) = (
            fields.get("source_project_id"),
            fields.get("target_project_id"),
        ) && source != target
        {
            continue;
        }
        let (Some(id), Some(base)) = (fields.get("iid"), fields.get("target_branch")) else {
            return Err(parse_error("glab", output));
        };
        if !is_pr_id(id) {
            return Err(parse_error("glab", output));
        }
        let url = fields
            .get("web_url")
            .cloned()
            .unwrap_or_else(|| format!("{base_url}/-/merge_requests/{id}"));
        found.push(ExistingPr {
            id: id.clone(),
            url,
            base_branch: base.clone(),
        });
    }
    Ok(found)
}

/// The pull request URL `gh pr create` / `glab mr create` printed (the last token containing
/// `url_marker`) and the number it ends with.
pub(super) fn opened_from_output(
    program: &str,
    output: &str,
    url_marker: &str,
) -> Result<OpenedPr, ForgeError> {
    output
        .split_whitespace()
        .rev()
        .find(|token| token.contains(url_marker))
        .and_then(|url| {
            let id = url.trim_end_matches('/').rsplit('/').next()?;
            is_pr_id(id).then(|| OpenedPr {
                id: id.to_owned(),
                url: url.to_owned(),
            })
        })
        .ok_or_else(|| parse_error(program, output))
}

/// The top-level scalar fields of each object in a JSON array (`[{"k": v, ...}, ...]`): strings
/// unescaped, numbers / booleans / `null` verbatim, nested objects and arrays skipped. `None`
/// when the text is not such an array. Enough to read CLI output without a JSON dependency.
pub(super) fn json_array_of_objects(text: &str) -> Option<Vec<BTreeMap<String, String>>> {
    let mut scan = JsonScan {
        chars: text.chars().peekable(),
    };
    let mut objects = Vec::new();
    scan.eat('[')?;
    if scan.eat(']').is_none() {
        loop {
            objects.push(scan.object()?);
            if scan.eat(',').is_some() {
                continue;
            }
            scan.eat(']')?;
            break;
        }
    }
    scan.skip_whitespace();
    scan.chars.peek().is_none().then_some(objects)
}

struct JsonScan<'a> {
    chars: Peekable<Chars<'a>>,
}

impl JsonScan<'_> {
    fn skip_whitespace(&mut self) {
        while self.chars.next_if(|c| c.is_whitespace()).is_some() {}
    }

    fn eat(&mut self, want: char) -> Option<()> {
        self.skip_whitespace();
        self.chars.next_if_eq(&want).map(|_| ())
    }

    fn object(&mut self) -> Option<BTreeMap<String, String>> {
        self.eat('{')?;
        let mut fields = BTreeMap::new();
        if self.eat('}').is_some() {
            return Some(fields);
        }
        loop {
            let key = self.string()?;
            self.eat(':')?;
            self.skip_whitespace();
            match self.chars.peek().copied()? {
                '"' => {
                    fields.insert(key, self.string()?);
                }
                '{' | '[' => self.skip_nested()?,
                _ => {
                    fields.insert(key, self.scalar()?);
                }
            }
            if self.eat(',').is_some() {
                continue;
            }
            self.eat('}')?;
            return Some(fields);
        }
    }

    fn string(&mut self) -> Option<String> {
        self.eat('"')?;
        let mut out = String::new();
        loop {
            match self.chars.next()? {
                '"' => return Some(out),
                '\\' => match self.chars.next()? {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    'u' => {
                        let hex: String =
                            (0..4).map(|_| self.chars.next()).collect::<Option<_>>()?;
                        let code = u32::from_str_radix(&hex, 16).ok()?;
                        out.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
                    }
                    escaped => out.push(escaped),
                },
                c => out.push(c),
            }
        }
    }

    fn scalar(&mut self) -> Option<String> {
        let mut out = String::new();
        while let Some(c) = self
            .chars
            .next_if(|c| !c.is_whitespace() && !matches!(c, ',' | '}' | ']'))
        {
            out.push(c);
        }
        (!out.is_empty()).then_some(out)
    }

    /// Skips one object or array (the next char is `{` or `[`), strings included.
    fn skip_nested(&mut self) -> Option<()> {
        let mut depth = 0_usize;
        loop {
            let c = self.chars.peek().copied()?;
            if c == '"' {
                self.string()?;
                continue;
            }
            self.chars.next();
            if c == '{' || c == '[' {
                depth += 1;
            } else if c == '}' || c == ']' {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(());
                }
            }
        }
    }
}
