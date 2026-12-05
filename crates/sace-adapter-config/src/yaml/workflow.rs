use super::{Document, Entry, Parser, parse};
use crate::part::{Issue, line_spans};
use std::collections::{BTreeMap, BTreeSet};

/// One GitHub Actions job: its id, the jobs it `needs` and its `run:` steps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// Job id (its key under `jobs:`).
    pub id: String,
    /// `(job id, byte offset)` of every entry of its `needs:` (scalar, flow list or block list).
    pub needs: Vec<(String, usize)>,
    /// Every `run:` step, in order.
    pub runs: Vec<RunStep>,
}

/// One `run:` step of a GitHub Actions job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunStep {
    /// The shell script (`|` blocks de-indented, `>` blocks and multi-line plain scalars folded
    /// into one line).
    pub script: String,
    /// The step's `working-directory`, else the job's / workflow's `defaults.run` one, else `""`
    /// (the repository root).
    pub dir: String,
}

/// One GitHub Actions workflow document: a top-level `on:` plus a `jobs:` block mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workflow {
    /// Namespace of its job symbols: `jobs` (first document) or `doc<N>.jobs`.
    pub namespace: String,
    pub jobs: Vec<Job>,
}

/// Every GitHub Actions workflow document of `text` (none when it does not parse).
pub fn workflows(text: &str) -> Vec<Workflow> {
    parse(text).map_or_else(
        |_| Vec::new(),
        |(docs, _)| WorkflowSrc::new(text).workflows(&docs),
    )
}

/// Line access for the workflow extractor; the text has already parsed cleanly.
#[derive(Debug)]
pub(super) struct WorkflowSrc<'a> {
    text: &'a str,
    /// `(start, end)` of every line, line break included.
    spans: Vec<(usize, usize)>,
}

impl<'a> WorkflowSrc<'a> {
    pub(super) fn new(text: &'a str) -> Self {
        Self {
            text,
            spans: line_spans(text),
        }
    }

    /// The workflow documents among `docs` (documents with top-level `on` and `jobs` keys).
    pub(super) fn workflows(&self, docs: &[Document]) -> Vec<Workflow> {
        docs.iter()
            .enumerate()
            .filter(|(_, doc)| doc.entries.iter().any(|e| e.key == "on"))
            .filter_map(|(k, doc)| {
                let jobs = Self::child(&doc.entries, "jobs").filter(|e| e.value == "object")?;
                let workflow_dir = self.defaults_dir(&doc.entries);
                Some(Workflow {
                    namespace: if k == 0 {
                        "jobs".to_string()
                    } else {
                        format!("doc{}.jobs", k + 1)
                    },
                    jobs: jobs
                        .children
                        .iter()
                        .map(|job| self.job(job, &workflow_dir))
                        .collect(),
                })
            })
            .collect()
    }

    fn job(&self, entry: &Entry, workflow_dir: &str) -> Job {
        let job_dir = self.defaults_dir(&entry.children);
        let dir = if job_dir.is_empty() {
            workflow_dir
        } else {
            &job_dir
        };
        Job {
            id: entry.key.clone(),
            needs: Self::child(&entry.children, "needs")
                .map(|n| self.needs(n.line))
                .unwrap_or_default()
                .into_iter()
                // An alias (`*deps`) cannot be resolved here: it is neither checked nor linked.
                .filter(|(id, _)| !id.is_empty() && !id.starts_with('*'))
                .collect(),
            runs: Self::child(&entry.children, "steps")
                .map(|s| self.runs(s.line, dir))
                .unwrap_or_default(),
        }
    }

    fn child<'e>(entries: &'e [Entry], key: &str) -> Option<&'e Entry> {
        entries.iter().find(|e| e.key == key)
    }

    /// `defaults.run.working-directory` among `entries`, else `""`.
    fn defaults_dir(&self, entries: &[Entry]) -> String {
        Self::child(entries, "defaults")
            .and_then(|d| Self::child(&d.children, "run"))
            .and_then(|r| Self::child(&r.children, "working-directory"))
            .and_then(|w| {
                let line = self.line(w.line);
                Self::after_colon(line, Self::indent(line)).map(|v| Self::scalar(&line[v..]))
            })
            .unwrap_or_default()
    }

    /// Line `li` without its line break.
    fn line(&self, li: usize) -> &'a str {
        self.spans.get(li).map_or("", |&(s, e)| {
            self.text[s..e]
                .trim_end_matches('\n')
                .trim_end_matches('\r')
        })
    }

    fn offset(&self, li: usize, col: usize) -> usize {
        self.spans.get(li).map_or(self.text.len(), |l| l.0 + col)
    }

    fn indent(line: &str) -> usize {
        line.bytes().take_while(|b| *b == b' ').count()
    }

    /// A blank or comment-only line.
    fn skip(line: &str) -> bool {
        let t = line.trim_start();
        t.is_empty() || t.starts_with('#')
    }

    /// Column just after the `:` of the `key: value` entry whose key starts at `col` of `line`.
    fn after_colon(line: &str, col: usize) -> Option<usize> {
        let b = line.as_bytes();
        let mut i = col;
        if let Some(&q @ (b'"' | b'\'')) = b.get(i) {
            i += 1;
            while i < b.len() && b[i] != q {
                i += if q == b'"' && b[i] == b'\\' { 2 } else { 1 };
            }
            i += 1;
        }
        while i < b.len() {
            if b[i] == b':' && matches!(b.get(i + 1), None | Some(b' ' | b'\t')) {
                return Some(i + 1);
            }
            i += 1;
        }
        None
    }

    /// Decoded single-line scalar `raw`: `&anchor` / `!tag` dropped, quotes removed, a ` #`
    /// comment cut off.
    fn scalar(raw: &str) -> String {
        let mut t = raw.trim();
        while t.starts_with(['&', '!']) {
            t = t
                .split_once([' ', '\t'])
                .map_or("", |(_, r)| r.trim_start());
        }
        let b = t.as_bytes();
        if let Some(&q @ (b'"' | b'\'')) = b.first() {
            let mut i = 1;
            while i < b.len() {
                if b[i] == q {
                    if q == b'\'' && b.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    return Parser::unquote(&t[..=i]);
                }
                i += if q == b'"' && b[i] == b'\\' { 2 } else { 1 };
            }
            return t[1..].to_string();
        }
        let end = (1..b.len())
            .find(|&i| b[i] == b'#' && matches!(b[i - 1], b' ' | b'\t'))
            .unwrap_or(b.len());
        t[..end].trim_end().to_string()
    }

    /// `(job id, byte offset)` of every entry of the `needs:` value whose key is on line `li`.
    fn needs(&self, li: usize) -> Vec<(String, usize)> {
        let line = self.line(li);
        let ind = Self::indent(line);
        let Some(vcol) = Self::after_colon(line, ind) else {
            return Vec::new();
        };
        let mut col = Parser::skip_ws(line, vcol);
        while matches!(line.as_bytes().get(col), Some(b'&' | b'!')) {
            col = Parser::skip_ws(
                line,
                col + line[col..].find([' ', '\t']).unwrap_or(line.len() - col),
            );
        }
        let rest = &line[col..];
        if rest.is_empty() || rest.starts_with('#') {
            return self.block_items(li, ind);
        }
        if rest.starts_with('[') {
            return self.flow_items(self.offset(li, col) + 1);
        }
        vec![(Self::scalar(rest), self.offset(li, col))]
    }

    /// Items of the block sequence that is the value of the key indented `ind` on line `li`.
    fn block_items(&self, li: usize, ind: usize) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        for k in li + 1..self.spans.len() {
            let line = self.line(k);
            if Self::skip(line) {
                continue;
            }
            let i = Self::indent(line);
            let item = Parser::seq_item(&line[i..]);
            if i < ind || (i == ind && !item) {
                break;
            }
            if item {
                let c = Parser::skip_ws(line, i + 1);
                out.push((Self::scalar(&line[c..]), self.offset(k, c)));
            }
        }
        out
    }

    /// Items of the flow sequence whose first item starts at or after byte `start`.
    fn flow_items(&self, start: usize) -> Vec<(String, usize)> {
        let b = self.text.as_bytes();
        let mut out = Vec::new();
        let mut p = start;
        loop {
            while p < b.len() {
                match b[p] {
                    b' ' | b'\t' | b'\n' | b'\r' => p += 1,
                    b'#' => {
                        while p < b.len() && b[p] != b'\n' {
                            p += 1;
                        }
                    }
                    _ => break,
                }
            }
            let item = p;
            let mut quote = None;
            while p < b.len() {
                match (quote, b[p]) {
                    (Some(b'"'), b'\\') => p += 1,
                    (Some(q), c) if c == q => quote = None,
                    (None, q @ (b'"' | b'\'')) => quote = Some(q),
                    (None, b',' | b']') => break,
                    // A ` #` comment runs to the end of its line (commas in it separate nothing).
                    (None, b'#') if matches!(b[p - 1], b' ' | b'\t') => {
                        while p + 1 < b.len() && b[p + 1] != b'\n' {
                            p += 1;
                        }
                    }
                    _ => {}
                }
                p += 1;
            }
            let raw = self.text.get(item..p.min(b.len())).unwrap_or_default();
            if !raw.trim().is_empty() {
                out.push((Self::scalar(raw), item));
            }
            if p >= b.len() || b[p] == b']' {
                return out;
            }
            p += 1;
        }
    }

    /// Every `run:` step of the `steps:` sequence whose key is on line `li`.
    fn runs(&self, li: usize, default_dir: &str) -> Vec<RunStep> {
        let line = self.line(li);
        let ind = Self::indent(line);
        let inline = Self::after_colon(line, ind).is_none_or(|v| !Parser::rest_is_empty(line, v));
        let mut out = Vec::new();
        if inline {
            return out;
        }
        let mut item_ind: Option<usize> = None;
        let mut key_col: Option<usize> = None;
        let mut step: (Option<String>, Option<String>) = (None, None);
        let mut k = li + 1;
        while k < self.spans.len() {
            let line = self.line(k);
            if Self::skip(line) {
                k += 1;
                continue;
            }
            let i = Self::indent(line);
            let is_item = Parser::seq_item(&line[i..]);
            let n = *item_ind.get_or_insert(i);
            if i < n || i < ind || (i == n && !is_item) {
                break;
            }
            let col = if i == n {
                Self::flush(&mut out, &mut step, default_dir);
                let c = Parser::skip_ws(line, i + 1);
                if Parser::rest_is_empty(line, c) {
                    key_col = None;
                    k += 1;
                    continue;
                }
                key_col = Some(c);
                c
            } else {
                if *key_col.get_or_insert(i) != i {
                    k += 1;
                    continue;
                }
                i
            };
            k = self.step_key(k, col, &mut step);
        }
        Self::flush(&mut out, &mut step, default_dir);
        out
    }

    fn flush(
        out: &mut Vec<RunStep>,
        step: &mut (Option<String>, Option<String>),
        default_dir: &str,
    ) {
        let (run, dir) = std::mem::take(step);
        if let Some(script) = run {
            out.push(RunStep {
                script,
                dir: dir.unwrap_or_else(|| default_dir.to_string()),
            });
        }
    }

    /// Record the step entry whose key is at `(k, col)` when it is `run` or
    /// `working-directory`; returns the first line after its value.
    fn step_key(&self, k: usize, col: usize, step: &mut (Option<String>, Option<String>)) -> usize {
        let line = self.line(k);
        let mut end = k + 1;
        while end < self.spans.len() {
            let l = self.line(end);
            if !l.trim().is_empty() && Self::indent(l) <= col {
                break;
            }
            end += 1;
        }
        let Some(vcol) = Self::after_colon(line, col) else {
            return end;
        };
        let rest = line[vcol..].trim_start();
        match Self::scalar(&line[col..vcol - 1]).as_str() {
            "run" => step.0 = Some(self.value(rest, k + 1, end)),
            "working-directory" => step.1 = Some(Self::scalar(rest)),
            _ => {}
        }
        end
    }

    /// Text of a value whose inline part is `rest` and whose continuation lines are `from..to`.
    fn value(&self, rest: &str, from: usize, to: usize) -> String {
        let lines: Vec<&str> = (from..to).map(|k| self.line(k)).collect();
        if rest.starts_with(['|', '>']) {
            let strip = lines
                .iter()
                .filter(|l| !l.trim().is_empty())
                .map(|l| Self::indent(l))
                .min()
                .unwrap_or(0);
            let body: Vec<&str> = lines.iter().map(|l| l.get(strip..).unwrap_or("")).collect();
            return body.join(if rest.starts_with('>') { " " } else { "\n" });
        }
        let mut out = Self::scalar(rest);
        if !rest.starts_with(['"', '\'']) {
            for l in lines.iter().map(|l| l.trim()).filter(|l| !l.is_empty()) {
                out.push(' ');
                out.push_str(l);
            }
        }
        out
    }
}

/// `needs` defects of every workflow job: unknown job ids, self-dependencies and dependency
/// cycles (each job on a cycle is reported once, at its `needs` entry that leads back to it).
pub(super) fn workflow_issues(workflows: &[Workflow]) -> Vec<Issue> {
    let mut out = Vec::new();
    for wf in workflows {
        let ids: BTreeSet<&str> = wf.jobs.iter().map(|j| j.id.as_str()).collect();
        let known = ids.iter().copied().collect::<Vec<_>>().join("`, `");
        let mut graph: BTreeMap<&str, Vec<(&str, usize)>> = BTreeMap::new();
        for job in &wf.jobs {
            for (need, at) in &job.needs {
                if *need == job.id {
                    out.push(Issue::new(
                        *at,
                        format!("job `{}` needs itself", job.id),
                        "remove the job's own id from its `needs`",
                    ));
                } else if !ids.contains(need.as_str()) {
                    out.push(Issue::new(
                        *at,
                        format!(
                            "job `{}` needs unknown job `{need}` (jobs in this workflow: `{known}`)",
                            job.id
                        ),
                        "list only ids of jobs defined under `jobs:` in this workflow",
                    ));
                } else {
                    graph.entry(job.id.as_str()).or_default().push((need, *at));
                }
            }
        }
        // Peel off every job whose `needs` all (transitively) end: only the rest can be on a
        // cycle, so an acyclic workflow is checked in linear time.
        let mut pending: BTreeMap<&str, usize> = graph.iter().map(|(j, n)| (*j, n.len())).collect();
        let mut needed_by: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (job, needs) in &graph {
            for (need, _) in needs {
                needed_by.entry(need).or_default().push(job);
            }
        }
        let mut done: BTreeSet<&str> = BTreeSet::new();
        let mut ready: Vec<&str> = ids
            .iter()
            .copied()
            .filter(|j| !pending.contains_key(j))
            .collect();
        while let Some(job) = ready.pop() {
            if !done.insert(job) {
                continue;
            }
            for dependent in needed_by.get(job).into_iter().flatten() {
                if let Some(n) = pending.get_mut(dependent) {
                    *n = n.saturating_sub(1);
                    if *n == 0 {
                        ready.push(dependent);
                    }
                }
            }
        }
        for job in wf.jobs.iter().filter(|j| !done.contains(j.id.as_str())) {
            for (need, at) in graph.get(job.id.as_str()).into_iter().flatten() {
                if let Some(path) = needs_path(&graph, need, &job.id) {
                    out.push(Issue::new(
                        *at,
                        format!(
                            "dependency cycle between jobs: `{}` -> `{}`",
                            job.id,
                            path.join("` -> `")
                        ),
                        "remove one `needs` entry of the cycle",
                    ));
                    break;
                }
            }
        }
    }
    out
}

/// Shortest `needs` path `from` -> ... -> `to` (both included) in `graph`, if any.
fn needs_path<'g>(
    graph: &BTreeMap<&'g str, Vec<(&'g str, usize)>>,
    from: &'g str,
    to: &str,
) -> Option<Vec<&'g str>> {
    let mut parent: BTreeMap<&str, &'g str> = BTreeMap::new();
    let mut seen = BTreeSet::from([from]);
    let mut queue = std::collections::VecDeque::from([from]);
    while let Some(cur) = queue.pop_front() {
        if cur == to {
            let mut path = vec![cur];
            let mut at = cur;
            while let Some(&p) = parent.get(at) {
                path.push(p);
                at = p;
            }
            path.reverse();
            return Some(path);
        }
        for (next, _) in graph.get(cur).into_iter().flatten() {
            if seen.insert(*next) {
                parent.insert(next, cur);
                queue.push_back(next);
            }
        }
    }
    None
}
