//! Parse ordinary Rust and Verus source with one syntax representation.

use quote::ToTokens as _;
use syn::visit_mut::VisitMut;
use verus_syn::visit_mut::VisitMut as VerusVisitMut;

/// Ordinary source may legally bind identifiers which Verus treats as contextual keywords.
struct EscapeKeywords;

#[expect(
    clippy::missing_trait_methods,
    reason = "the visitor only overrides ordinary identifier handling"
)]
impl VisitMut for EscapeKeywords {
    #[expect(
        clippy::renamed_function_params,
        reason = "use the descriptive identifier name instead of the trait parameter i"
    )]
    fn visit_ident_mut(&mut self, ident: &mut proc_macro2::Ident) {
        let name = ident.to_string();
        if matches!(
            name.as_str(),
            "spec"
                | "proof"
                | "axiom"
                | "exec"
                | "open"
                | "closed"
                | "uninterp"
                | "ghost"
                | "tracked"
                | "requires"
                | "recommends"
                | "ensures"
                | "default_ensures"
                | "returns"
                | "decreases"
                | "with"
                | "opens_invariants"
                | "invariant_except_break"
                | "no_unwind"
                | "invariant"
                | "invariant_ensures"
                | "assert"
                | "assume"
                | "reveal"
                | "reveal_with_fuel"
                | "hide"
                | "implies"
                | "by"
                | "forall"
                | "exists"
                | "choose"
                | "is"
                | "isnt"
                | "FnSpec"
                | "spec_fn"
                | "proof_fn"
                | "via"
                | "when"
                | "any"
                | "none"
                | "has"
                | "hasnt"
                | "global"
                | "size_of"
                | "layout"
                | "matches"
                | "broadcast"
                | "group"
                | "assume_specification"
                | "atomically"
                | "outer_mask"
                | "inner_mask"
                | "no_abort"
        ) {
            *ident = proc_macro2::Ident::new_raw(&name, ident.span());
        }
    }
}

/// Structured failure parsing ordinary Rust or Verus source text.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ParseError {
    /// Escaped ordinary Rust tokens could not be converted back into a `verus_syn::File`.
    #[error("ordinary Rust conversion failed")]
    Conversion(#[source] verus_syn::Error),
    /// Both `verus_syn` and ordinary `syn` rejected the source.
    #[error("source parse failed at {line}:{column} (ordinary Rust: {ordinary})")]
    Syntax {
        /// Zero-based column reported by `verus_syn`.
        column: usize,
        /// One-based line number reported by `verus_syn`.
        line: usize,
        /// Error produced by the ordinary Rust fallback parser.
        ordinary: syn::Error,
        /// Error produced by the Verus parser.
        #[source]
        verus: verus_syn::Error,
    },
}

/// Undo parser-only escapes without changing identifiers explicitly written in raw form.
struct RestoreKeywords;

#[expect(
    clippy::missing_trait_methods,
    reason = "the visitor restores only synthetic identifier spelling"
)]
impl VerusVisitMut for RestoreKeywords {
    #[expect(
        clippy::renamed_function_params,
        reason = "use the descriptive identifier name instead of the trait parameter i"
    )]
    fn visit_ident_mut(&mut self, ident: &mut proc_macro2::Ident) {
        let spelling = ident.to_string();
        let span = ident.span();
        if let Some(name) = spelling
            .strip_prefix("r#")
            .filter(|name| span.source_text().as_deref() == Some(*name))
        {
            *ident = proc_macro2::Ident::new(name, span);
        }
    }
}

/// The ordinary parser preserves the original spans and leaves macro bodies opaque.
#[expect(
    clippy::question_mark_used,
    reason = "preserve diagnostics from either source parser"
)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "the parser is shared within this crate only"
)]
pub(crate) fn parse_file(source: &str) -> Result<verus_syn::File, ParseError> {
    use crate::foundation::bind_verus_wrappers;
    let source_error = match verus_syn::parse_file(source) {
        Ok(mut file) => {
            bind_verus_wrappers(&mut file.items);
            return Ok(file);
        }
        Err(error) => error,
    };
    let mut plain = syn::parse_file(source).map_err(|ordinary| ParseError::Syntax {
        column: source_error.span().start().column,
        line: source_error.span().start().line,
        ordinary,
        verus: source_error,
    })?;
    EscapeKeywords.visit_file_mut(&mut plain);
    let mut parsed: verus_syn::File =
        verus_syn::parse2(plain.to_token_stream()).map_err(ParseError::Conversion)?;
    parsed.shebang = plain.shebang;
    VerusVisitMut::visit_file_mut(&mut RestoreKeywords, &mut parsed);
    bind_verus_wrappers(&mut parsed.items);
    Ok(parsed)
}

#[cfg(test)]
mod test_support {
    use proptest::test_runner::{Config, FileFailurePersistence};
    use quote::ToTokens as _;

    /// Keep replay seeds under the checkout's declared regression output.
    pub(super) fn cases() -> Config {
        Config {
            cases: 16,
            failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                "proptest-regressions/lib.txt",
            ))),
            ..Config::default()
        }
    }

    #[expect(clippy::expect_used, reason = "a malformed fixture must fail its test")]
    pub(super) fn preserves_spelling(name: &str) {
        let source =
            format!("pub fn {name}() {{ let tracked = 1; let _ = tracked; }} mod r#type {{}}");
        let parsed = super::parse_file(&source).expect("parse ordinary Rust contextual identifier");
        let rendered = parsed.to_token_stream().to_string();
        assert!(rendered.contains(&format!("fn {name}")));
        assert!(rendered.contains("let tracked"));
        assert!(!rendered.contains("r#tracked"));
        assert!(rendered.contains("mod r#type"));
    }
}

#[cfg(test)]
mod tests {
    mod escape_keywords {
        mod visit_mut {
            mod visit_ident_mut {
                #[test]
                fn escapes_the_contextual_binding_for_conversion() {
                    super::super::super::super::test_support::preserves_spelling("read");
                }
            }
        }
    }

    mod restore_keywords {
        mod verus_visit_mut {
            mod visit_ident_mut {
                #[test]
                fn restores_only_synthetic_escapes() {
                    super::super::super::super::test_support::preserves_spelling("read");
                }
            }
        }
    }

    mod parse_error {
        use super::super::ParseError;
        use core::error::Error as _;
        use proc_macro2::Span;

        #[test]
        fn formats_conversion_and_syntax_variants_with_error_source() {
            let verus_err = verus_syn::Error::new(Span::call_site(), "verus failure");
            let conversion = ParseError::Conversion(verus_err);
            assert_eq!(conversion.to_string(), "ordinary Rust conversion failed");
            assert_eq!(
                conversion
                    .source()
                    .and_then(|source| source.downcast_ref::<verus_syn::Error>())
                    .map(ToString::to_string),
                Some(String::from("verus failure"))
            );
            let conversion_chain = format!("{:#}", anyhow::Error::from(conversion));
            assert_eq!(
                conversion_chain,
                "ordinary Rust conversion failed: verus failure"
            );
            assert_eq!(conversion_chain.matches("verus failure").count(), 1);

            let syntax = ParseError::Syntax {
                column: 4,
                line: 2,
                ordinary: syn::Error::new(Span::call_site(), "syn failure"),
                verus: verus_syn::Error::new(Span::call_site(), "verus failure"),
            };
            assert_eq!(
                syntax.to_string(),
                "source parse failed at 2:4 (ordinary Rust: syn failure)"
            );
            assert_eq!(
                syntax
                    .source()
                    .and_then(|source| source.downcast_ref::<verus_syn::Error>())
                    .map(ToString::to_string),
                Some(String::from("verus failure"))
            );
            let syntax_chain = format!("{:#}", anyhow::Error::from(syntax));
            assert_eq!(
                syntax_chain,
                "source parse failed at 2:4 (ordinary Rust: syn failure): verus failure"
            );
            assert_eq!(syntax_chain.matches("verus failure").count(), 1);
        }
    }

    mod parse_file {
        use super::super::{ParseError, parse_file};

        #[test]
        fn preserves_ordinary_and_explicit_raw_spelling() {
            super::super::test_support::preserves_spelling("read");
        }

        #[test]
        fn reports_structured_syntax_error_with_location() {
            let error = parse_file("fn broken(").err();
            let text = error.as_ref().map(ToString::to_string);
            let details = match error {
                Some(ParseError::Syntax {
                    column,
                    line,
                    ordinary,
                    verus,
                }) => Some((line, column, verus.to_string(), ordinary.to_string())),
                Some(ParseError::Conversion(_)) | None => None,
            };
            assert!(details.is_some());
            if let Some((line, column, verus, ordinary)) = details {
                assert_eq!(line, 1);
                assert!(column > 0);
                assert_ne!(verus, "");
                assert_ne!(ordinary, "");
            }
            if let Some(rendered) = text {
                assert!(rendered.starts_with("source parse failed at 1:"));
                assert!(rendered.contains(" (ordinary Rust: "));
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod escape_keywords {
        mod visit_mut {
            mod visit_ident_mut {
                proptest::proptest! {
                    #![proptest_config(super::super::super::super::test_support::cases())]
                    #[test]
                    fn escapes_a_binding_inside_each_generated_owner(name in "read_[a-z]{1,8}") {
                        super::super::super::super::test_support::preserves_spelling(&name);
                    }
                }
            }
        }
    }

    mod restore_keywords {
        mod verus_visit_mut {
            mod visit_ident_mut {
                proptest::proptest! {
                    #![proptest_config(super::super::super::super::test_support::cases())]
                    #[test]
                    fn restores_spelling_inside_each_generated_owner(name in "read_[a-z]{1,8}") {
                        super::super::super::super::test_support::preserves_spelling(&name);
                    }
                }
            }
        }
    }

    mod parse_file {
        use super::super::{ParseError, parse_file};

        proptest::proptest! {
            #![proptest_config(super::super::test_support::cases())]
            #[test]
            fn preserves_spelling_inside_each_generated_owner(name in "read_[a-z]{1,8}") {
                super::super::test_support::preserves_spelling(&name);
                let broken = format!("fn {name}(");
                let syntax_ok = match parse_file(&broken) {
                    Ok(_) | Err(ParseError::Conversion(_)) => false,
                    Err(ParseError::Syntax {
                        column,
                        line,
                        ordinary,
                        verus,
                    }) => {
                        line == 1
                            && column > 0
                            && !ordinary.to_string().is_empty()
                            && !verus.to_string().is_empty()
                    }
                };
                proptest::prop_assert!(syntax_ok);
            }
        }
    }
}
