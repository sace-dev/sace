/// Selects bodies that may contain a computed specifier before the move planner parses them.
pub(crate) fn may_contain_computed_specifier(body: &str) -> bool {
    let boundary = |byte: Option<&u8>| {
        byte.is_none_or(|byte| !byte.is_ascii_alphanumeric() && !matches!(byte, b'_' | b'$'))
    };
    let starts_at_boundary = |index: usize| {
        boundary(
            index
                .checked_sub(1)
                .and_then(|prev| body.as_bytes().get(prev)),
        )
    };
    body.match_indices("import").any(|(index, word)| {
        starts_at_boundary(index)
            && body[index + word.len()..]
                .trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
                .starts_with(['(', '/'])
    }) || body.match_indices("require").any(|(index, word)| {
        starts_at_boundary(index) && boundary(body.as_bytes().get(index + word.len()))
    }) || body.contains(r"\u") // JavaScript identifiers can spell `require` with escapes.
}
