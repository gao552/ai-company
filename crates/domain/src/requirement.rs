//! Original fragments must occur verbatim, in order, without overlap.
pub fn valid_fragments<'a>(
    mut original: &str,
    fragments: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> bool {
    let mut seen = std::collections::HashSet::new();
    for (key, text) in fragments {
        if key.is_empty()
            || key.len() > 64
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            || !seen.insert(key)
            || text.trim().is_empty()
        {
            return false;
        }
        let Some((_, rest)) = original.split_once(text) else {
            return false;
        };
        original = rest;
    }
    !seen.is_empty()
}
