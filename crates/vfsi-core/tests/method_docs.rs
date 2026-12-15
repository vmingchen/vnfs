//! Keep the task tables in sync with the method summaries shown by IDEs.
fn check_method_index(source: &str) {
    let (docs, declaration) = source.split_once("\npub trait ").unwrap();
    let (body, _) = declaration.split_once("\n}").unwrap();
    let index = docs.split_once("/// # Methods by task\n").unwrap().1;
    let mut rows = index
        .lines()
        .take_while(|line| !line.starts_with("/// # "))
        .filter(|line| line.starts_with("/// | [`"));

    let mut summary = None;
    let mut hidden = false;
    for line in body.lines() {
        if let Some(text) = line.strip_prefix("    /// ") {
            summary.get_or_insert(text);
        } else if line == "    #[doc(hidden)]" {
            hidden = true;
        } else if line.starts_with("    type ") {
            summary = None;
        } else if let Some(signature) = line.strip_prefix("    fn ") {
            let name = signature.split(['(', '<']).next().unwrap();
            let first = summary.take();
            if std::mem::take(&mut hidden) {
                continue;
            }
            let first = first.unwrap_or_else(|| panic!("missing summary for {name}"));
            assert!(first.ends_with('.'), "incomplete summary for {name}");
            let expected = format!("/// | [`{name}`](Self::{name}) | {first} |");
            assert_eq!(rows.next(), Some(expected.as_str()), "index row for {name}");
        }
    }
    assert_eq!(rows.next(), None, "unexpected method in the index");
}

#[test]
fn vfsi_ext_index_matches_public_methods() {
    check_method_index(include_str!("../src/api/extensions.rs"));
}

#[test]
fn vfsi_index_matches_public_methods() {
    check_method_index(include_str!("../src/api/vfsi.rs"));
}
