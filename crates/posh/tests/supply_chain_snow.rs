//! posh's build has exactly one `snow`, and it is posh's own copy under
//! third_party/snow (P-384 added, ruling r-d86bbf, posh#286), never the
//! published crate.

const WORKSPACE_LOCK: &str = include_str!("../../../Cargo.lock");
const POSH_MANIFEST: &str = include_str!("../Cargo.toml");

/// The `source` of every `snow` package in a Cargo.lock: `None` for a path
/// dependency, `Some(registry or git url)` otherwise.
fn snow_sources(lock: &str) -> Vec<Option<String>> {
    lock.split("[[package]]")
        .skip(1)
        .filter_map(|block| {
            let mut name = None;
            let mut source = None;
            for line in block.lines().map(str::trim) {
                if let Some(value) = line.strip_prefix("name = ") {
                    name = Some(value.trim_matches('"').to_owned());
                } else if let Some(value) = line.strip_prefix("source = ") {
                    source = Some(value.trim_matches('"').to_owned());
                }
            }
            (name.as_deref() == Some("snow")).then_some(source)
        })
        .collect()
}

fn is_only_posh_s_copy(lock: &str) -> bool {
    snow_sources(lock) == vec![None]
}

#[test]
fn the_build_has_exactly_one_snow_and_it_is_a_path_dependency() {
    assert!(
        is_only_posh_s_copy(WORKSPACE_LOCK),
        "Cargo.lock must hold exactly one snow, posh's copy in third_party/snow; found sources {:?}",
        snow_sources(WORKSPACE_LOCK)
    );
}

#[test]
fn posh_depends_on_the_copy_in_third_party() {
    assert!(
        POSH_MANIFEST.contains(r#"snow = { path = "../../third_party/snow""#),
        "crates/posh must take snow from third_party/snow"
    );
}

#[test]
fn the_check_fails_when_the_published_snow_is_put_in() {
    let with_published = format!(
        "{WORKSPACE_LOCK}\n[[package]]\nname = \"snow\"\nversion = \"0.10.3\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
    );
    assert!(
        !is_only_posh_s_copy(&with_published),
        "the check must refuse a lock with the published snow in it"
    );

    let published_only = "[[package]]\nname = \"snow\"\nversion = \"0.10.3\"\n\
         source = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
    assert!(
        !is_only_posh_s_copy(published_only),
        "the check must refuse a lock whose only snow is the published one"
    );
}
