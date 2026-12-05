use std::collections::BTreeSet;

use super::lex::{Lexed, SyntaxError, Tok, TokKind, lex};
use super::{MAX_NESTING, line_of};

/// One block (`type "label" ... { ... }`) at body nesting `depth` (0 = top level).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub kind: String,
    pub labels: Vec<String>,
    /// Byte offset of the block type.
    pub at: usize,
    /// Byte offset just past the closing `}`.
    pub end: usize,
    pub depth: usize,
    /// Index (in [`Parsed::blocks`]) of the enclosing block.
    pub parent: Option<usize>,
}

/// One attribute (`name = expr`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attr {
    pub name: String,
    pub at: usize,
    pub depth: usize,
    pub parent: Option<usize>,
    /// Byte range of the value expression.
    pub value: (usize, usize),
    /// Token index range of the value in [`Lexed::toks`].
    pub value_toks: (usize, usize),
}

/// A structurally parsed HCL body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    pub lexed: Lexed,
    pub blocks: Vec<Block>,
    pub attrs: Vec<Attr>,
    /// First lexical or structural error (empty when the body is valid HCL).
    pub errors: Vec<SyntaxError>,
}

pub(super) fn is_punct(src: &str, t: &Tok, p: &str) -> bool {
    t.kind == TokKind::Punct && src.get(t.start..t.end) == Some(p)
}

pub(super) fn text<'a>(src: &'a str, t: &Tok) -> &'a str {
    src.get(t.start..t.end).unwrap_or_default()
}

fn closer_of(open: &str) -> &'static str {
    match open {
        "{" => "}",
        "[" => "]",
        _ => ")",
    }
}

fn is_operand(src: &str, t: &Tok) -> bool {
    match t.kind {
        TokKind::Ident => !matches!(text(src, t), "for" | "in" | "if"),
        TokKind::Number | TokKind::Str | TokKind::Heredoc => true,
        TokKind::Punct | TokKind::Newline => false,
    }
}

fn ends_operand(src: &str, t: &Tok) -> bool {
    is_operand(src, t) || (t.kind == TokKind::Punct && matches!(text(src, t), ")" | "]" | "}"))
}

/// Scan one expression starting at `*i`. Single-line mode stops (without consuming) at a newline
/// outside brackets or at a `}` closing the enclosing body; multi-line mode (template
/// interpolations) runs to the end of `toks`.
fn scan_expr(src: &str, toks: &[Tok], i: &mut usize, multiline: bool) -> Result<(), SyntaxError> {
    let mut stack: Vec<(&str, usize)> = Vec::new();
    let mut prev: Option<Tok> = None;
    while let Some(t) = toks.get(*i) {
        match t.kind {
            TokKind::Newline if stack.is_empty() && !multiline => return Ok(()),
            TokKind::Newline => {
                prev = None;
                *i += 1;
                continue;
            }
            TokKind::Punct => match text(src, t) {
                open @ ("{" | "[" | "(") => {
                    if stack.len() >= MAX_NESTING {
                        return Err(SyntaxError {
                            at: t.start,
                            message: "expression is nested too deeply".into(),
                            suggestion: "flatten the expression into locals",
                        });
                    }
                    stack.push((open, t.start));
                }
                close @ ("}" | "]" | ")") => match stack.pop() {
                    Some((open, _)) if closer_of(open) == close => {}
                    Some((open, at)) => {
                        return Err(SyntaxError {
                            at: t.start,
                            message: format!(
                                "mismatched `{close}`: expected `{}` to close the `{open}` opened at line {}",
                                closer_of(open),
                                line_of(src, at)
                            ),
                            suggestion: "balance the brackets",
                        });
                    }
                    None if close == "}" && !multiline => return Ok(()),
                    None => {
                        return Err(SyntaxError {
                            at: t.start,
                            message: format!("unexpected `{close}` with no matching opener"),
                            suggestion: "remove the stray bracket or add its opener",
                        });
                    }
                },
                _ => {}
            },
            _ => {}
        }
        if let Some(p) = prev
            && ends_operand(src, &p)
            && is_operand(src, t)
        {
            return Err(SyntaxError {
                at: t.start,
                message: format!(
                    "unexpected `{}` after `{}`: expected an operator, `,` or a newline",
                    text(src, t),
                    text(src, &p)
                ),
                suggestion: "put each attribute on its own line, and separate list / argument items with `,`",
            });
        }
        prev = Some(*t);
        *i += 1;
    }
    if let Some((open, at)) = stack.last() {
        return Err(SyntaxError {
            at: *at,
            message: format!(
                "`{open}` opened at line {} is never closed: missing `{}`",
                line_of(src, *at),
                closer_of(open)
            ),
            suggestion: "add the missing closing bracket",
        });
    }
    Ok(())
}

pub(super) fn label_of(src: &str, t: &Tok) -> Result<String, SyntaxError> {
    let raw = text(src, t);
    if t.kind == TokKind::Ident {
        return Ok(raw.to_string());
    }
    let inner = raw
        .strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .unwrap_or(raw);
    if inner.contains("${") || inner.contains("%{") {
        return Err(SyntaxError {
            at: t.start,
            message: "block labels cannot contain template interpolations".into(),
            suggestion: "use a literal label",
        });
    }
    Ok(inner.to_string())
}

struct BodyFrame {
    block: Option<usize>,
    names: BTreeSet<String>,
}

/// Lex and structurally parse an HCL body (a whole file or one symbol of it).
pub fn parse(src: &str) -> Parsed {
    let lexed = lex(src);
    let mut p = Parsed {
        errors: lexed.errors.clone(),
        lexed,
        ..Parsed::default()
    };
    if !p.errors.is_empty() {
        return p;
    }
    if let Err(e) = parse_structure(src, &mut p) {
        p.errors.push(e);
        return p;
    }
    for stream in &p.lexed.interps {
        let mut i = 0;
        if let Err(e) = scan_expr(src, stream, &mut i, true) {
            p.errors.push(e);
            return p;
        }
    }
    p
}

fn parse_structure(src: &str, p: &mut Parsed) -> Result<(), SyntaxError> {
    let toks = p.lexed.toks.clone();
    let err = |at: usize, message: String, suggestion: &'static str| SyntaxError {
        at,
        message,
        suggestion,
    };
    let mut bodies = vec![BodyFrame {
        block: None,
        names: BTreeSet::new(),
    }];
    let mut i = 0;
    loop {
        while toks.get(i).is_some_and(|t| t.kind == TokKind::Newline) {
            i += 1;
        }
        let Some(t) = toks.get(i).copied() else { break };
        if is_punct(src, &t, "}") {
            let Some(frame) = bodies.pop().filter(|f| f.block.is_some()) else {
                return Err(err(
                    t.start,
                    "unexpected `}`: no block is open here".into(),
                    "remove the stray `}`",
                ));
            };
            if let Some(b) = frame.block.and_then(|b| p.blocks.get_mut(b)) {
                b.end = t.end;
            }
            i += 1;
            if let Some(nx) = toks.get(i)
                && nx.kind != TokKind::Newline
                && !is_punct(src, nx, "}")
            {
                return Err(err(
                    nx.start,
                    format!(
                        "unexpected `{}` after a block's closing `}}`: a block must end its line",
                        text(src, nx)
                    ),
                    "start the next attribute or block on a new line",
                ));
            }
            continue;
        }
        if t.kind != TokKind::Ident {
            return Err(err(
                t.start,
                format!(
                    "expected an attribute name or block type, found `{}`",
                    text(src, &t)
                ),
                "start each body item with an identifier (`name = value` or `type \"label\" { ... }`)",
            ));
        }
        let name = text(src, &t).to_string();
        let depth = bodies.len() - 1;
        let parent = bodies.last().and_then(|f| f.block);
        i += 1;
        if toks.get(i).is_some_and(|eq| is_punct(src, eq, "=")) {
            if let Some(frame) = bodies.last_mut()
                && !frame.names.insert(name.clone())
            {
                return Err(err(
                    t.start,
                    format!("attribute `{name}` is defined more than once in the same body"),
                    "keep a single definition of the attribute",
                ));
            }
            i += 1;
            let vstart = i;
            scan_expr(src, &toks, &mut i, false)?;
            let (Some(first), Some(last)) = (
                toks.get(vstart).filter(|_| i > vstart),
                i.checked_sub(1).and_then(|l| toks.get(l)),
            ) else {
                return Err(err(
                    t.start,
                    format!("attribute `{name}` has no value"),
                    "write an expression after `=`",
                ));
            };
            p.attrs.push(Attr {
                name,
                at: t.start,
                depth,
                parent,
                value: (first.start, last.end),
                value_toks: (vstart, i),
            });
            continue;
        }
        let mut labels = Vec::new();
        while let Some(l) = toks
            .get(i)
            .filter(|l| matches!(l.kind, TokKind::Str | TokKind::Ident))
        {
            labels.push(label_of(src, l)?);
            i += 1;
        }
        match toks.get(i) {
            Some(o) if is_punct(src, o, "{") => {
                if bodies.len() >= MAX_NESTING {
                    return Err(err(
                        o.start,
                        "blocks are nested too deeply".into(),
                        "flatten the configuration",
                    ));
                }
                p.blocks.push(Block {
                    kind: name,
                    labels,
                    at: t.start,
                    end: o.end,
                    depth,
                    parent,
                });
                bodies.push(BodyFrame {
                    block: Some(p.blocks.len() - 1),
                    names: BTreeSet::new(),
                });
                i += 1;
            }
            Some(o) if o.kind == TokKind::Newline && labels.is_empty() => {
                return Err(err(
                    t.start,
                    format!(
                        "`{name}` is neither an attribute (`{name} = ...`) nor a block (`{name} {{ ... }}`)"
                    ),
                    "add `= value` or a `{ ... }` body",
                ));
            }
            Some(o) => {
                return Err(err(
                    o.start,
                    format!(
                        "expected `=` or `{{` after `{name}`, found `{}`",
                        if o.kind == TokKind::Newline {
                            "newline"
                        } else {
                            text(src, o)
                        }
                    ),
                    "write `name = value` for an attribute or `type \"label\" { ... }` for a block",
                ));
            }
            None => {
                return Err(err(
                    t.start,
                    format!("`{name}` is incomplete: expected `=` or a `{{ ... }}` body"),
                    "complete the attribute or block",
                ));
            }
        }
    }
    if let Some(b) = bodies
        .last()
        .and_then(|f| f.block)
        .and_then(|b| p.blocks.get(b))
    {
        return Err(err(
            b.at,
            format!(
                "block `{}` opened at line {} is never closed: missing `}}`",
                block_title(b),
                line_of(src, b.at)
            ),
            "add the closing `}`",
        ));
    }
    Ok(())
}

fn block_title(b: &Block) -> String {
    std::iter::once(b.kind.clone())
        .chain(b.labels.iter().map(|l| format!("\"{l}\"")))
        .collect::<Vec<_>>()
        .join(" ")
}
