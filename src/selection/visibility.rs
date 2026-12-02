//! Resolve whether an explicit visibility designates the declaring module itself.

use verus_syn::Visibility;

/// An item with module-private visibility is covered through the module’s public API.
pub(super) fn owns_tests(visibility: &Visibility, module: &[String]) -> bool {
    use verus_syn::ext::IdentExt as _;
    let Visibility::Restricted(restriction) = visibility else {
        return !matches!(visibility, Visibility::Inherited);
    };
    let path: Vec<_> = restriction
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.unraw().to_string())
        .collect();
    match path.as_slice() {
        [root, rest @ ..] if root == "crate" => rest != module,
        [scope] => scope != "self",
        _ => {
            let parents = path.iter().take_while(|part| *part == "super").count();
            let suffix = module
                .len()
                .checked_sub(parents)
                .and_then(|start| module.get(start..));
            suffix != path.get(parents..)
        }
    }
}

#[cfg(test)]
mod test_support {
    use super::owns_tests;
    #[expect(
        clippy::expect_used,
        reason = "all fixture visibility spellings are legal Rust"
    )]
    pub(super) fn scopes(name: &str) {
        let module = ["outer".to_owned(), name.to_owned()];
        for (visibility, owns) in [
            (String::new(), false),
            ("pub(self)".to_owned(), false),
            ("pub(in self)".to_owned(), false),
            (format!("pub(in crate::outer::{name})"), false),
            (format!("pub(in super::{name})"), false),
            (format!("pub(in crate::r#outer::r#{name})"), false),
            (format!("pub(in super::r#{name})"), false),
            ("pub(in crate::r#outer)".to_owned(), true),
            (format!("pub(in super::super::outer::{name})"), false),
            ("pub".to_owned(), true),
            ("pub(crate)".to_owned(), true),
            ("pub(in crate)".to_owned(), true),
            ("pub(super)".to_owned(), true),
            ("pub(in crate::outer)".to_owned(), true),
            ("pub(in super::super::outer)".to_owned(), true),
        ] {
            let parsed = verus_syn::parse_str(&visibility).expect("parse fixture visibility");
            assert_eq!(owns_tests(&parsed, &module), owns, "{visibility}");
        }
        for visibility in ["pub(crate)", "pub(in crate)"] {
            let parsed = verus_syn::parse_str(visibility).expect("parse crate visibility");
            assert!(!owns_tests(&parsed, &[]), "{visibility}");
        }
    }
}

#[cfg(test)]
mod tests {
    mod owns_tests {
        #[test]
        fn normalizes_all_local_visibility_spellings() {
            super::super::test_support::scopes("parser");
        }
    }
}

#[cfg(test)]
mod proptests {
    mod owns_tests {
        use crate::selection::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test]
            fn resolves_each_generated_module_relative_to_its_ancestors(name in "item_[a-z]{1,8}") {
                super::super::test_support::scopes(&name);
            }
        }
    }
}
