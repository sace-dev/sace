use super::{Cursor, NameRef, RefRole, Tok, code_tokens, ident, is_name_token};
use crate::lexer::{Dialect, TokKind};

/// Collect `REFERENCES` / `FROM` / `JOIN` / `INTO` / `UPDATE` / `EXECUTE FUNCTION` names of
/// `toks`, descending into dollar-quoted (and, for routines, `'...'`) bodies.
pub fn scan_refs(toks: &[Tok<'_>], routine: bool, dialect: Dialect, out: &mut Vec<NameRef>) {
    let mut ctes: Vec<String> = Vec::new();
    for (k, t) in toks.iter().enumerate() {
        if t.kind == TokKind::Word
            && toks
                .get(k + 1)
                .is_some_and(|a| a.kind == TokKind::Word && a.text.eq_ignore_ascii_case("as"))
            && toks
                .get(k + 2)
                .is_some_and(|o| o.text == "(" || o.text.eq_ignore_ascii_case("materialized"))
        {
            ctes.push(ident(t));
        }
    }
    let mut found = Vec::new();
    // `true` for parens of EXTRACT(.. FROM ..)-style calls.
    let mut parens: Vec<bool> = Vec::new();
    let mut k = 0;
    while k < toks.len() {
        let t = toks[k];
        let prev = k.checked_sub(1).map(|j| toks[j]);
        let prev_word = prev
            .filter(|x| x.kind == TokKind::Word)
            .map(|x| x.text.to_ascii_lowercase())
            .unwrap_or_default();
        match t.kind {
            TokKind::Punct if t.text == "(" => {
                parens.push(matches!(
                    prev_word.as_str(),
                    "extract" | "substring" | "trim" | "overlay" | "position"
                ));
            }
            TokKind::Punct if t.text == ")" => {
                parens.pop();
            }
            TokKind::DollarStr => {
                if routine {
                    nested_refs(t, dialect, out);
                }
            }
            TokKind::Str => {
                if routine && prev_word == "as" {
                    nested_refs(t, dialect, out);
                }
            }
            TokKind::Word => {
                let word = t.text.to_ascii_lowercase();
                let mut cur = Cursor { t: toks, i: k + 1 };
                match word.as_str() {
                    "references" => {
                        let at = cur.offset();
                        if let Some(n) = cur.qname() {
                            found.push((RefRole::ForeignKey, n, at));
                        }
                    }
                    "from" | "join" => {
                        if parens.last().copied().unwrap_or(false) || prev_word == "distinct" {
                            k += 1;
                            continue;
                        }
                        let role = if prev_word == "delete" {
                            RefRole::Write
                        } else {
                            RefRole::Read
                        };
                        loop {
                            cur.eat_kw("only");
                            cur.eat_kw("lateral");
                            let at = cur.offset();
                            let Some(n) = cur.qname() else { break };
                            if cur.is_punct("(") {
                                break;
                            }
                            found.push((role, n, at));
                            if word != "from" {
                                break;
                            }
                            cur.eat_kw("as");
                            if cur.peek().is_some_and(|x| is_name_token(&x)) {
                                cur.i += 1;
                            }
                            if !cur.is_punct(",") {
                                break;
                            }
                            cur.i += 1;
                        }
                    }
                    "into" => {
                        let back = toks[k.saturating_sub(3)..k].iter().any(|b| {
                            b.kind == TokKind::Word
                                && ["insert", "replace", "merge", "ignore"]
                                    .iter()
                                    .any(|x| b.text.eq_ignore_ascii_case(x))
                        });
                        if back {
                            let at = cur.offset();
                            if let Some(n) = cur.qname() {
                                found.push((RefRole::Write, n, at));
                            }
                        }
                    }
                    "update" if k > 0 => {
                        let starts = prev.is_some_and(|x| {
                            (x.kind == TokKind::Punct && (x.text == "(" || x.text == ";"))
                                || (x.kind == TokKind::Word
                                    && ["begin", "then", "else", "loop", "as"]
                                        .iter()
                                        .any(|b| x.text.eq_ignore_ascii_case(b)))
                        });
                        if starts {
                            cur.eat_kw("only");
                            if cur.eat_kw("or") {
                                cur.i += 1;
                            }
                            let at = cur.offset();
                            if let Some(n) = cur.qname() {
                                found.push((RefRole::Write, n, at));
                            }
                        }
                    }
                    "execute" if cur.is_kw("function") || cur.is_kw("procedure") => {
                        cur.i += 1;
                        let at = cur.offset();
                        if let Some(n) = cur.qname() {
                            found.push((RefRole::Exec, n, at));
                        }
                    }
                    "inherits" if cur.is_punct("(") => {
                        cur.i += 1;
                        loop {
                            let at = cur.offset();
                            let Some(n) = cur.qname() else { break };
                            found.push((RefRole::Read, n, at));
                            if !cur.is_punct(",") {
                                break;
                            }
                            cur.i += 1;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        k += 1;
    }
    for (role, name, offset) in found {
        if role == RefRole::Read && name.0.len() == 1 && ctes.contains(&name.0[0]) {
            continue;
        }
        out.push(NameRef { role, name, offset });
    }
}

/// References inside a dollar-quoted / string routine body (offsets point at the body token).
pub fn nested_refs(t: Tok<'_>, dialect: Dialect, out: &mut Vec<NameRef>) {
    let inner = match t.kind {
        TokKind::DollarStr => {
            let tag_len = t.text[1..].find('$').map_or(t.text.len(), |k| k + 2);
            if t.text.len() >= 2 * tag_len && t.text.ends_with(&t.text[..tag_len]) {
                t.text[tag_len..t.text.len() - tag_len].to_string()
            } else {
                return;
            }
        }
        _ if t.text.len() >= 2 && t.text.ends_with('\'') => {
            let open = t.text.find('\'').map_or(0, |k| k + 1);
            t.text[open..t.text.len() - 1].replace("''", "'")
        }
        _ => return,
    };
    let toks = code_tokens(&inner, dialect);
    let mut nested = Vec::new();
    scan_refs(&toks, true, dialect, &mut nested);
    for mut r in nested {
        r.offset = t.start;
        out.push(r);
    }
}
