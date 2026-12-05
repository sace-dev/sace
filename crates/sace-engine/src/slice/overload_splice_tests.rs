use super::{ProjectedSegment, splice_projection};

#[test]
fn splice_replaces_a_multi_statement_overload_group_member() {
    let group = "/** delay */\nexport function retry(a: number): number;\nexport function retry(a: string): string;\nexport function retry(a: number | string): number | string {\n  return a;\n}";
    let other = "export const limit = 3;";
    let header = "import { x } from \"./x.js\";";
    let segment = |id: Option<&str>, text: &str| ProjectedSegment {
        symbol_id: id.map(ToString::to_string),
        text: text.to_string(),
    };
    let side = |retry: &str| {
        vec![
            segment(None, &format!("{header}\n\n")),
            segment(Some("retry"), retry),
            segment(None, "\n\n"),
            segment(Some("limit"), other),
            segment(None, "\n"),
        ]
    };
    let base_text = format!("{header}\n\n{group}\n\n{other}\n");
    let edited = group.replace("return a;", "return typeof a === \"number\" ? a * 2 : a;");
    let out = splice_projection(&base_text, &side(group), &side(&edited));
    assert_eq!(out, Some(format!("{header}\n\n{edited}\n\n{other}\n")));
}
