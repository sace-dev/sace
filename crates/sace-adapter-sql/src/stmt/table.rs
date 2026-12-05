use super::{
    ColRef, Cursor, QName, RefRole, Stmt, Tok, ident, is_name_token, normalize, normalize_type,
    split_commas,
};
use crate::lexer::TokKind;

/// Whether a `CREATE TABLE` element is a table constraint / index / `LIKE` clause, not a column.
pub fn is_constraint_element(el: &[Tok<'_>]) -> bool {
    let Some(first) = el.first() else {
        return false;
    };
    let w = first.text.to_ascii_lowercase();
    first.kind == TokKind::Word
        && (matches!(
            w.as_str(),
            "constraint"
                | "primary"
                | "unique"
                | "foreign"
                | "check"
                | "exclude"
                | "like"
                | "period"
        ) || (matches!(w.as_str(), "key" | "index" | "fulltext" | "spatial")
            && el.get(1).is_some_and(|t| {
                (t.kind == TokKind::Punct && t.text == "(")
                    || (is_name_token(t)
                        && el
                            .get(2)
                            .is_some_and(|u| u.kind == TokKind::Punct && u.text == "("))
            })))
}

/// Contract line of one `CREATE TABLE` element (column or table constraint).
pub fn table_element(el: &[Tok<'_>]) -> String {
    const STOPS: &[&str] = &[
        "constraint",
        "not",
        "null",
        "primary",
        "unique",
        "references",
        "default",
        "check",
        "collate",
        "generated",
        "auto_increment",
        "autoincrement",
        "comment",
        "on",
        "as",
        "identity",
        "key",
        "charset",
    ];
    if is_constraint_element(el) {
        return normalize(el);
    }
    let first = el[0];
    let col = ident(&first);
    let mut depth = 0usize;
    let mut k = 1;
    while let Some(t) = el.get(k) {
        match (t.kind, t.text) {
            (TokKind::Punct, "(") => depth += 1,
            (TokKind::Punct, ")") => depth = depth.saturating_sub(1),
            (TokKind::Word, x) if depth == 0 => {
                let lw = x.to_ascii_lowercase();
                if STOPS.contains(&lw.as_str())
                    || (lw == "character"
                        && el
                            .get(k + 1)
                            .is_some_and(|n| n.text.eq_ignore_ascii_case("set")))
                {
                    break;
                }
            }
            _ => {}
        }
        k += 1;
    }
    let ty = normalize_type(&el[1..k]);
    let mut flags = String::new();
    let mut j = k;
    while let Some(t) = el.get(j) {
        let kw = |n: usize, w: &str| {
            el.get(n)
                .is_some_and(|x| x.kind == TokKind::Word && x.text.eq_ignore_ascii_case(w))
        };
        if kw(j, "not") && kw(j + 1, "null") {
            flags.push_str(" not null");
            j += 2;
            continue;
        }
        if kw(j, "primary") && kw(j + 1, "key") {
            flags.push_str(" primary key");
            j += 2;
            continue;
        }
        if kw(j, "unique") {
            flags.push_str(" unique");
        }
        if kw(j, "references") {
            let mut q = Cursor { t: el, i: j + 1 };
            if let Some(target) = q.qname() {
                flags.push_str(" references ");
                flags.push_str(&target.dotted());
                if q.is_punct("(") {
                    let close = q.close_of(q.i);
                    flags.push_str(&normalize(&el[q.i..(close + 1).min(el.len())]));
                    q.i = close + 1;
                }
            }
            j = q.i.max(j + 1);
            continue;
        }
        if t.kind == TokKind::Punct && t.text == "(" {
            j = Cursor { t: el, i: j }.close_of(j) + 1;
            continue;
        }
        j += 1;
    }
    if ty.is_empty() {
        format!("{col}{flags}")
    } else {
        format!("{col} {ty}{flags}")
    }
}

/// Column list / `AS query` / `PARTITION OF` / `USING module(...)` after `CREATE TABLE name`.
pub fn parse_table_body(p: &mut Cursor<'_, '_>, st: &mut Stmt, name: &QName) {
    let mut lines = vec![format!("table {}", name.dotted())];
    if p.is_punct("(") {
        let open = p.i;
        let close = p.close_of(open);
        let elems = split_commas(p.t, open + 1, close);
        let count = elems.len();
        for (k, el) in elems.iter().enumerate() {
            if el.is_empty() {
                if count > 1 {
                    let at = if k == 0 {
                        p.t.get(open + 1).map_or(0, |t| t.start)
                    } else {
                        // The comma that precedes an empty element.
                        elems[k - 1]
                            .last()
                            .and_then(|t| p.t.iter().find(|x| x.start > t.start))
                            .map_or(0, |t| t.start)
                    };
                    st.errors.push((
                        at,
                        format!(
                            "malformed CREATE TABLE `{}`: empty column definition (stray comma)",
                            name.dotted()
                        ),
                    ));
                }
                continue;
            }
            if is_constraint_element(el) {
                st.columns_open |= el[0].text.eq_ignore_ascii_case("like");
            } else {
                st.columns.push(ident(&el[0]).to_lowercase());
            }
            lines.push(format!("  {}", table_element(el)));
        }
        p.i = close + 1;
        st.columns_open |= p.find_kw(p.i, "inherits").is_some();
    } else if p.is_kw("as") {
        p.i += 1;
        st.columns_open = true;
        lines[0].push_str(" as query");
    } else if p.is_kw("partition") && p.is_kw_at(p.i + 1, "of") {
        p.i += 2;
        st.columns_open = true;
        if let Some(parent) = p.qname() {
            lines[0].push_str(" partition of ");
            lines[0].push_str(&parent.dotted());
        }
    } else if p.is_kw("using") || p.is_kw("like") || p.is_kw("of") || p.is_kw("clone") {
        st.columns_open = true;
        lines[0].push(' ');
        lines[0].push_str(&normalize(&p.t[p.i..]));
    } else {
        st.columns_open = true;
        st.errors.push((
            p.offset(),
            format!(
                "malformed CREATE TABLE `{}`: missing column list `( ... )` or `AS <query>`",
                name.dotted()
            ),
        ));
    }
    st.contract = lines.join("\n");
}

/// Lowercased columns an `ALTER TABLE` action list (`t[from..]`) adds or renames to: `ADD
/// [COLUMN] [IF NOT EXISTS] c ...`, `MySQL` `ADD (c ..., d ...)`, `RENAME [COLUMN] a TO c` and
/// `MySQL` `CHANGE [COLUMN] a c ...`.
pub fn alter_added_columns(t: &[Tok<'_>], from: usize) -> Vec<String> {
    const NOT_COLUMN: &[&str] = &[
        "constraint",
        "primary",
        "unique",
        "foreign",
        "check",
        "exclude",
        "index",
        "key",
        "fulltext",
        "spatial",
        "partition",
        "to",
    ];
    let kw = |a: &[Tok<'_>], k: usize, w: &str| {
        a.get(k)
            .is_some_and(|x| x.kind == TokKind::Word && x.text.eq_ignore_ascii_case(w))
    };
    let mut out = Vec::new();
    for a in split_commas(t, from, t.len()) {
        let (add, rename, change) = (kw(a, 0, "add"), kw(a, 0, "rename"), kw(a, 0, "change"));
        if !(add || rename || change) {
            continue;
        }
        let mut k = 1;
        if kw(a, k, "column") {
            k += 1;
        }
        if add && kw(a, k, "if") {
            k += if kw(a, k + 1, "not") { 3 } else { 2 };
        }
        let Some(name) = a.get(k) else { continue };
        if add && name.kind == TokKind::Punct && name.text == "(" {
            let close = Cursor { t: a, i: k }.close_of(k);
            for el in split_commas(a, k + 1, close) {
                if let Some(first) = el.first()
                    && !is_constraint_element(el)
                    && is_name_token(first)
                {
                    out.push(ident(first).to_lowercase());
                }
            }
            continue;
        }
        let column = is_name_token(name)
            && !(name.kind == TokKind::Word
                && NOT_COLUMN.iter().any(|w| name.text.eq_ignore_ascii_case(w)));
        if !column {
            continue;
        }
        let new = if add {
            Some(name)
        } else if rename {
            a.get(k + 2).filter(|_| kw(a, k + 1, "to"))
        } else {
            a.get(k + 1)
        };
        if let Some(n) = new.filter(|n| is_name_token(n)) {
            out.push(ident(n).to_lowercase());
        }
    }
    out
}

/// Plain column items of the list `t[from..to]` as `(lowercased name, byte offset)`: a lone
/// identifier, or (with `modifiers`) one followed only by words such as `DESC`, `NULLS LAST`,
/// `COLLATE "C"` or an operator class. Expression items (`lower(email)`, `(a + b)`, `a::text`,
/// `t.a`) are skipped.
pub fn plain_columns(
    t: &[Tok<'_>],
    from: usize,
    to: usize,
    modifiers: bool,
) -> Vec<(String, usize)> {
    split_commas(t, from, to)
        .iter()
        .filter_map(|item| {
            let first = item.first()?;
            let plain = is_name_token(first)
                && item.get(1).is_none_or(|second| {
                    modifiers
                        && item[1..]
                            .iter()
                            .all(|x| matches!(x.kind, TokKind::Word | TokKind::QuotedIdent))
                        && second.kind == TokKind::Word
                });
            plain.then(|| (ident(first).to_lowercase(), first.start))
        })
        .collect()
}

/// Top-level `REFERENCES t (x, y)` column lists of `toks` (`REFERENCES t` without a list names
/// the primary key and is not column-checked).
pub fn reference_columns(toks: &[Tok<'_>], out: &mut Vec<ColRef>) {
    for (k, t) in toks.iter().enumerate() {
        if t.kind != TokKind::Word || !t.text.eq_ignore_ascii_case("references") {
            continue;
        }
        let mut cur = Cursor { t: toks, i: k + 1 };
        let Some(table) = cur.qname() else { continue };
        if !cur.is_punct("(") {
            continue;
        }
        let columns = plain_columns(toks, cur.i + 1, cur.close_of(cur.i), false);
        if !columns.is_empty() {
            out.push(ColRef {
                role: RefRole::ForeignKey,
                table,
                columns,
            });
        }
    }
}
