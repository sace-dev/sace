use super::{
    ColRef, Cursor, NameRef, QName, RefRole, Stmt, Tok, alter_added_columns, ident, is_name_token,
    normalize, normalize_type, param_type, parse_table_body, plain_columns, select_list,
    split_commas,
};
use crate::lexer::TokKind;
use crate::split::is_object_word;

/// Non-`CREATE` statements: verb + target object.
pub fn parse_other(p: &mut Cursor<'_, '_>, st: &mut Stmt, first: Tok<'_>) {
    let w0 = first.text.to_ascii_lowercase();
    if first.kind != TokKind::Word {
        st.verb = normalize(&[first]);
        return;
    }
    let mut verb = vec![w0.clone()];
    match w0.as_str() {
        "alter" | "drop" | "truncate" | "refresh" | "lock" | "reindex" | "cluster" | "vacuum"
        | "analyze" | "copy" => {
            let mut n = 0;
            while let Some(t) = p.peek() {
                if t.kind != TokKind::Word || n >= 3 {
                    break;
                }
                let w = t.text.to_ascii_lowercase();
                if is_object_word(&w) || matches!(w.as_str(), "materialized" | "foreign") {
                    verb.push(w);
                    p.i += 1;
                    n += 1;
                } else if matches!(w.as_str(), "concurrently" | "only" | "verbose" | "full") {
                    p.i += 1;
                } else {
                    break;
                }
            }
            p.eat_if_exists();
            p.eat_kw("concurrently");
            p.eat_kw("only");
            let at = p.offset();
            if let Some(target) = p.qname() {
                let relation = verb.len() == 1
                    || verb[1..]
                        .iter()
                        .any(|w| matches!(w.as_str(), "table" | "view" | "materialized"));
                if relation {
                    st.refs.push(NameRef {
                        role: RefRole::Write,
                        name: target.clone(),
                        offset: at,
                    });
                }
                if w0 == "alter" && verb.len() == 2 && verb[1] == "table" {
                    st.columns = alter_added_columns(p.t, p.i);
                }
                st.name = Some(target);
            }
        }
        "comment" => {
            if p.eat_kw("on") {
                verb.push("on".into());
                while let Some(t) = p.peek() {
                    let w = t.text.to_ascii_lowercase();
                    if t.kind == TokKind::Word
                        && (is_object_word(&w)
                            || matches!(w.as_str(), "column" | "materialized" | "constraint"))
                    {
                        verb.push(w);
                        p.i += 1;
                    } else {
                        break;
                    }
                }
                st.name = p.qname();
            }
        }
        "grant" | "revoke" => {
            if let Some(on) = p.find_kw(1, "on") {
                p.i = on + 1;
                while p.peek().is_some_and(|t| {
                    t.kind == TokKind::Word
                        && (is_object_word(t.text)
                            || ["all", "tables", "sequences", "functions", "in"]
                                .iter()
                                .any(|k| t.text.eq_ignore_ascii_case(k)))
                }) {
                    p.i += 1;
                }
                let at = p.offset();
                if let Some(target) = p.qname() {
                    st.refs.push(NameRef {
                        role: RefRole::Read,
                        name: target.clone(),
                        offset: at,
                    });
                    st.name = Some(target);
                }
            }
        }
        "update" => {
            p.eat_kw("only");
            if p.eat_kw("or") {
                p.i += 1;
            }
            let at = p.offset();
            if let Some(target) = p.qname() {
                st.refs.push(NameRef {
                    role: RefRole::Write,
                    name: target.clone(),
                    offset: at,
                });
                st.name = Some(target);
            }
        }
        "call" => {
            let at = p.offset();
            if let Some(target) = p.qname() {
                st.refs.push(NameRef {
                    role: RefRole::Exec,
                    name: target.clone(),
                    offset: at,
                });
                st.name = Some(target);
            }
        }
        "insert" | "replace" | "delete" | "select" | "with" | "values" | "merge" | "begin"
        | "commit" | "rollback" | "start" | "end" | "savepoint" | "release" | "do" | "explain" => {}
        _ => {
            p.eat_kw("local");
            p.eat_kw("session");
            if let Some(t) = p.peek()
                && is_name_token(&t)
            {
                st.name = p.qname();
            }
        }
    }
    st.verb = verb.join("_");
}

/// `CREATE ...` statements.
pub fn parse_create(p: &mut Cursor<'_, '_>, st: &mut Stmt) {
    let create_at = p.t.first().map_or(0, |t| t.start);
    let mut materialized = false;
    let mut obj: Option<String> = None;
    while let Some(t) = p.peek() {
        if t.kind == TokKind::Punct && t.text == "(" {
            break;
        }
        p.i += 1;
        if t.kind != TokKind::Word {
            continue;
        }
        let w = t.text.to_ascii_lowercase();
        match w.as_str() {
            "materialized" => materialized = true,
            "replace" | "alter" => st.soft_create = true,
            _ if is_object_word(&w) => {
                obj = Some(w);
                break;
            }
            _ => {}
        }
    }
    let Some(obj) = obj else {
        st.verb = "create".into();
        st.errors.push((
            create_at,
            "malformed CREATE statement: missing object type (TABLE, VIEW, INDEX, FUNCTION, ...)"
                .into(),
        ));
        st.contract = normalize(p.t);
        return;
    };
    st.verb = format!("create_{obj}");
    if obj == "index" {
        p.eat_kw("concurrently");
    }
    if p.eat_if_exists() {
        st.soft_create = true;
    }
    let upper = obj.to_ascii_uppercase();
    let missing_name = |p: &Cursor<'_, '_>, st: &mut Stmt| {
        st.errors.push((
            p.offset(),
            format!("malformed CREATE {upper}: missing {obj} name"),
        ));
    };
    match obj.as_str() {
        "table" => {
            st.kind = "table";
            let Some(name) = p.qname() else {
                missing_name(p, st);
                return;
            };
            st.name = Some(name.clone());
            parse_table_body(p, st, &name);
        }
        "view" => {
            st.kind = if materialized {
                "materialized_view"
            } else {
                "view"
            };
            let Some(name) = p.qname() else {
                missing_name(p, st);
                return;
            };
            st.name = Some(name.clone());
            let mut cols: Vec<String> = Vec::new();
            if p.is_punct("(") {
                let close = p.close_of(p.i);
                cols = split_commas(p.t, p.i + 1, close)
                    .iter()
                    .map(|c| normalize(c))
                    .collect();
                p.i = close + 1;
            }
            match p.find_kw(p.i, "as") {
                None => st.errors.push((
                    p.offset(),
                    format!(
                        "malformed CREATE VIEW `{}`: missing `AS <query>`",
                        name.dotted()
                    ),
                )),
                Some(as_at) => {
                    if cols.is_empty() {
                        cols = select_list(p, as_at + 1);
                    }
                }
            }
            let label = if materialized {
                "materialized view"
            } else {
                "view"
            };
            st.contract = format!("{label} {}({})", name.dotted(), cols.join(", "));
        }
        "index" => {
            st.kind = "index";
            let unique =
                p.t.iter()
                    .take(4)
                    .any(|t| t.kind == TokKind::Word && t.text.eq_ignore_ascii_case("unique"));
            let name = if p.is_kw("on") { None } else { p.qname() };
            if !p.eat_kw("on") {
                st.errors.push((
                    p.offset(),
                    format!(
                        "malformed CREATE INDEX{}: missing `ON <table>`",
                        name.as_ref()
                            .map(|n| format!(" `{}`", n.dotted()))
                            .unwrap_or_default()
                    ),
                ));
                st.name = name;
                st.contract = normalize(p.t);
                return;
            }
            p.eat_kw("only");
            let at = p.offset();
            let Some(table) = p.qname() else {
                st.errors.push((
                    at,
                    "malformed CREATE INDEX: missing table name after `ON`".into(),
                ));
                st.name = name;
                st.contract = normalize(p.t);
                return;
            };
            st.refs.push(NameRef {
                role: RefRole::On,
                name: table.clone(),
                offset: at,
            });
            let rest_from = p.i;
            let col_list = (rest_from..p.t.len())
                .find(|&k| p.t[k].kind == TokKind::Punct && p.t[k].text == "(");
            if let Some(open) = col_list {
                let columns = plain_columns(p.t, open + 1, p.close_of(open), true);
                if !columns.is_empty() {
                    st.col_refs.push(ColRef {
                        role: RefRole::On,
                        table: table.clone(),
                        columns,
                    });
                }
            }
            let cols: Vec<String> = col_list
                .map(|open| {
                    let close = p.close_of(open);
                    split_commas(p.t, open + 1, close)
                        .iter()
                        .filter(|c| c.len() == 1 && is_name_token(&c[0]))
                        .map(|c| ident(&c[0]))
                        .collect()
                })
                .unwrap_or_default();
            st.synthesized_name = name.is_none();
            let name = name.unwrap_or_else(|| {
                let tail = if cols.is_empty() {
                    "expr".to_string()
                } else {
                    cols.join("_")
                };
                let mut parts = table.0.clone();
                let last = parts.pop().unwrap_or_default();
                parts.push(format!("{last}_{tail}_idx"));
                QName(parts)
            });
            st.contract = format!(
                "{}index {} on {} {}",
                if unique { "unique " } else { "" },
                name.dotted(),
                table.dotted(),
                normalize(&p.t[rest_from.min(p.t.len())..])
            )
            .trim_end()
            .to_string();
            st.name = Some(name);
        }
        "function" | "procedure" => {
            st.kind = if obj == "function" {
                "function"
            } else {
                "procedure"
            };
            let Some(name) = p.qname() else {
                missing_name(p, st);
                return;
            };
            st.name = Some(name.clone());
            if !p.is_punct("(") {
                st.errors.push((
                    p.offset(),
                    format!(
                        "malformed CREATE {upper} `{}`: missing parameter list `( ... )`",
                        name.dotted()
                    ),
                ));
                st.contract = format!("{obj} {}()", name.dotted());
                return;
            }
            let close = p.close_of(p.i);
            let params: Vec<String> = split_commas(p.t, p.i + 1, close)
                .iter()
                .filter(|c| !c.is_empty())
                .map(|c| param_type(c))
                .collect();
            p.i = close + 1;
            let mut contract = format!("{obj} {}({})", name.dotted(), params.join(", "));
            if let Some(r) = p.find_kw(p.i, "returns") {
                const STOP: &[&str] = &[
                    "language",
                    "as",
                    "immutable",
                    "stable",
                    "volatile",
                    "strict",
                    "security",
                    "cost",
                    "rows",
                    "parallel",
                    "set",
                    "called",
                    "begin",
                    "return",
                    "leakproof",
                    "window",
                    "support",
                    "transform",
                    "not",
                    "deterministic",
                    "reads",
                    "modifies",
                    "no",
                    "contains",
                    "comment",
                    "sql",
                ];
                let mut k = r + 1;
                let mut depth = 0usize;
                while let Some(t) = p.get(k) {
                    match (t.kind, t.text) {
                        (TokKind::Punct, "(") => depth += 1,
                        (TokKind::Punct, ")") => depth = depth.saturating_sub(1),
                        (TokKind::Str | TokKind::DollarStr, _) if depth == 0 => break,
                        (TokKind::Word, w)
                            if depth == 0 && STOP.iter().any(|s| w.eq_ignore_ascii_case(s)) =>
                        {
                            break;
                        }
                        _ => {}
                    }
                    k += 1;
                }
                let ret = &p.t[(r + 1).min(k)..k];
                contract.push_str(" returns ");
                contract.push_str(&normalize_type(ret));
            }
            st.contract = contract;
        }
        "trigger" => {
            st.kind = "trigger";
            let Some(name) = p.qname() else {
                missing_name(p, st);
                return;
            };
            st.name = Some(name.clone());
            let stop = [p.find_kw(p.i, "begin"), p.find_kw(p.i, "execute")]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(p.t.len());
            match p.find_kw(p.i, "on").filter(|k| *k < stop) {
                None => st.errors.push((
                    p.offset(),
                    format!(
                        "malformed CREATE TRIGGER `{}`: missing `ON <table>`",
                        name.dotted()
                    ),
                )),
                Some(on) => {
                    p.i = on + 1;
                    let at = p.offset();
                    match p.qname() {
                        Some(table) => st.refs.push(NameRef {
                            role: RefRole::On,
                            name: table,
                            offset: at,
                        }),
                        None => st.errors.push((
                            at,
                            "malformed CREATE TRIGGER: missing table name after `ON`".into(),
                        )),
                    }
                }
            }
            st.contract = normalize(&p.t[..stop.min(p.t.len())]);
        }
        "type" => {
            let Some(name) = p.qname() else {
                missing_name(p, st);
                return;
            };
            st.name = Some(name.clone());
            st.kind = if p.is_kw("as") && p.is_kw_at(p.i + 1, "enum") {
                "enum"
            } else {
                "type"
            };
            st.contract = normalize(p.t);
        }
        "domain" | "policy" | "sequence" => {
            st.kind = match obj.as_str() {
                "domain" => "domain",
                "policy" => "policy",
                _ => "sequence",
            };
            let Some(name) = p.qname() else {
                missing_name(p, st);
                return;
            };
            st.name = Some(name.clone());
            if obj == "policy" {
                if p.eat_kw("on") {
                    let at = p.offset();
                    match p.qname() {
                        Some(table) => st.refs.push(NameRef {
                            role: RefRole::On,
                            name: table,
                            offset: at,
                        }),
                        None => st.errors.push((
                            at,
                            "malformed CREATE POLICY: missing table name after `ON`".into(),
                        )),
                    }
                } else {
                    st.errors.push((
                        p.offset(),
                        format!(
                            "malformed CREATE POLICY `{}`: missing `ON <table>`",
                            name.dotted()
                        ),
                    ));
                }
            }
            st.contract = normalize(p.t);
        }
        _ => {
            st.kind = "statement";
            st.name = p.qname();
            st.contract = normalize(p.t);
        }
    }
}
