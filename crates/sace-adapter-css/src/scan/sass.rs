use super::{
    Atom, Dialect, MAX_DEPTH, Node, Parsed, ScanError, atom, closer_of, normalize, slice, too_deep,
    unclosed,
};

/// One physical line of an indented Sass file.
#[derive(Debug, Clone, Copy)]
struct Line {
    start: usize,
    /// End of the content (before `\r\n` / `\n`).
    content_end: usize,
    indent: usize,
    blank: bool,
    tabs: bool,
    spaces: bool,
}

/// Indented-Sass parser.
pub(super) struct Sass;

impl Sass {
    fn lines(text: &str) -> Vec<Line> {
        let mut out = Vec::new();
        let mut start = 0;
        for raw in text.split_inclusive('\n') {
            let content = raw.trim_end_matches(['\n', '\r']);
            let lead: Vec<u8> = content
                .bytes()
                .take_while(|c| *c == b' ' || *c == b'\t')
                .collect();
            out.push(Line {
                start,
                content_end: start + content.len(),
                indent: lead.len(),
                blank: content.trim().is_empty(),
                tabs: lead.contains(&b'\t'),
                spaces: lead.contains(&b' '),
            });
            start += raw.len();
        }
        out
    }

    fn is_comment(text: &str, l: &Line) -> bool {
        let t = slice(text, l.start + l.indent, l.content_end);
        t.starts_with("//") || t.starts_with("/*")
    }

    /// Lex one logical line: strings, comments, brackets. Returns the open-bracket stack.
    fn lex(
        text: &str,
        from: usize,
        to: usize,
        stack: &mut Vec<(u8, usize)>,
        errors: &mut Vec<ScanError>,
    ) {
        let b = text.as_bytes();
        let mut i = from;
        while i < to {
            match atom(b, i, Dialect::Sass) {
                Atom::Comment(end) | Atom::Skip(end) => {
                    i = end.max(i + 1);
                    continue;
                }
                Atom::Bad(end, e) => {
                    errors.push(e);
                    i = end.max(i + 1);
                    continue;
                }
                Atom::None => {}
            }
            let c = b[i];
            if c == b'#' && b.get(i + 1) == Some(&b'{') {
                stack.push((b'#', i));
                i += 2;
                continue;
            }
            match c {
                b'(' | b'[' => stack.push((c, i)),
                b')' | b']' | b'}' => {
                    if stack.last().is_some_and(|&(o, _)| closer_of(o) == c) {
                        stack.pop();
                    } else if c == b'}' {
                        errors.push(ScanError::new(
                            i,
                            "braces are not allowed in indented Sass (`.sass`)",
                            "nest with indentation instead of `{ }` (or rename the file to `.scss`)",
                        ));
                    } else {
                        errors.push(ScanError::new(
                            i,
                            format!("unexpected `{}` without a matching opener", c as char),
                            "remove it or add the matching opener",
                        ));
                    }
                }
                b'{' => errors.push(ScanError::new(
                    i,
                    "braces are not allowed in indented Sass (`.sass`)",
                    "nest with indentation instead of `{ }` (or rename the file to `.scss`)",
                )),
                b';' if stack.is_empty() => errors.push(ScanError::new(
                    i,
                    "semicolons are not allowed in indented Sass (`.sass`)",
                    "end the declaration at the line break (or rename the file to `.scss`)",
                )),
                _ => {}
            }
            i += 1;
        }
    }

    pub(super) fn parse(text: &str) -> Parsed {
        let lines = Self::lines(text);
        let mut errors = Vec::new();
        // (indent, node) of the open ancestors.
        let mut stack: Vec<(usize, Node)> = Vec::new();
        let mut top: Vec<Node> = Vec::new();
        let mut indent_style: Option<bool> = None;
        let mut k = 0;
        while k < lines.len() {
            let l = lines[k];
            if l.blank {
                k += 1;
                continue;
            }
            if l.tabs || l.spaces {
                let tabs = l.tabs && !l.spaces;
                if l.tabs && l.spaces {
                    errors.push(ScanError::new(
                        l.start,
                        "indentation mixes tabs and spaces",
                        "indent with only spaces or only tabs",
                    ));
                } else if indent_style.is_some_and(|t| t != tabs) {
                    errors.push(ScanError::new(
                        l.start,
                        "inconsistent indentation: this file is indented with both tabs and spaces",
                        "indent the whole file with only spaces or only tabs",
                    ));
                }
                indent_style.get_or_insert(tabs);
            }
            if Self::is_comment(text, &l) {
                // A comment swallows every following line indented deeper than it.
                k += 1;
                while k < lines.len() && (lines[k].blank || lines[k].indent > l.indent) {
                    k += 1;
                }
                continue;
            }
            // A logical line continues while brackets are open or it ends with `,`.
            let mut brackets = Vec::new();
            let mut last = k;
            Self::lex(
                text,
                l.start + l.indent,
                l.content_end,
                &mut brackets,
                &mut errors,
            );
            loop {
                let tail = normalize(
                    slice(text, lines[last].start, lines[last].content_end),
                    Dialect::Sass,
                );
                let more = !brackets.is_empty() || tail.ends_with(',');
                if !more || last + 1 >= lines.len() {
                    break;
                }
                last += 1;
                let nl = lines[last];
                Self::lex(
                    text,
                    nl.start + nl.indent,
                    nl.content_end,
                    &mut brackets,
                    &mut errors,
                );
            }
            if let Some(&(o, at)) = brackets.last() {
                errors.push(unclosed(o, at));
            }
            let start = l.start + l.indent;
            let end = lines[last].content_end;
            let node = Node {
                start,
                end,
                prelude: normalize(slice(text, start, end), Dialect::Sass),
                children: None,
            };
            // Dedenting must land exactly on the level of a closed sibling.
            let mut popped_deeper = false;
            let mut matched = false;
            while stack.last().is_some_and(|(ind, _)| *ind >= l.indent) {
                if let Some((ind, nd)) = stack.pop() {
                    popped_deeper |= ind > l.indent;
                    matched |= ind == l.indent;
                    Self::attach(&mut stack, &mut top, nd);
                }
            }
            if popped_deeper && !matched && stack.last().is_some_and(|(ind, _)| *ind < l.indent) {
                errors.push(ScanError::new(
                    l.start,
                    "inconsistent indentation: this line matches no enclosing level",
                    "indent the line exactly like its siblings",
                ));
            }
            if stack.is_empty() && l.indent > 0 {
                errors.push(ScanError::new(
                    l.start,
                    "unexpected indentation at the top level",
                    "start top-level rules in column 1",
                ));
            }
            if stack.len() >= MAX_DEPTH {
                errors.push(too_deep(l.start));
                if let Some((_, nd)) = stack.pop() {
                    Self::attach(&mut stack, &mut top, nd);
                }
            }
            stack.push((l.indent, node));
            k = last + 1;
        }
        while let Some((_, nd)) = stack.pop() {
            Self::attach(&mut stack, &mut top, nd);
        }
        Parsed { nodes: top, errors }
    }

    fn attach(stack: &mut [(usize, Node)], top: &mut Vec<Node>, nd: Node) {
        match stack.last_mut() {
            Some((_, parent)) => {
                parent.end = parent.end.max(nd.end);
                parent.children.get_or_insert_with(Vec::new).push(nd);
            }
            None => top.push(nd),
        }
    }
}

/// Sass item end: the last non-blank line before the next top-level item that is the item's
/// own line or indented (blank lines and column-1 comments go to the next item).
pub(super) fn sass_region_end(text: &str, node: &Node, next_head: usize) -> usize {
    let mut best = None;
    let mut pos = node.start;
    for raw in slice(text, node.start, next_head).split_inclusive('\n') {
        let content = raw.trim_end_matches(['\n', '\r']);
        let indented = content.starts_with([' ', '\t']);
        if !content.trim().is_empty() && (pos < node.end || indented) {
            best = Some(pos + raw.len());
        }
        pos += raw.len();
    }
    best.unwrap_or(next_head).min(next_head)
}
