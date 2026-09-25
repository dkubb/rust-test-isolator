//! The deterministic digest the run identity of ARCHITECTURE
//! Section 11.1 is built from.
//!
//! The digest exists to correlate evidence, not to resist an
//! adversary: identical invocations intentionally share a run
//! identity, and no security decision reads one. What it must
//! guarantee is that two different input tuples cannot collapse into
//! one identity by accident of framing, so the encoder length-prefixes
//! every field. `a` followed by `bc` and `ab` followed by `c` produce
//! different byte strings, which a plain concatenation would not.
//!
//! The mixing function is FNV-1a over 128 bits: small, dependency
//! free, and fully specified here, so the identity is reproducible
//! from this file alone.

#![expect(
    clippy::implicit_return,
    reason = "the digest uses expression tails for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the composition order from encoder to digest"
)]

use core::fmt;

/// The FNV-1a 128-bit offset basis.
const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;

/// The FNV-1a 128-bit prime.
const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

/// One deterministic 128-bit digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Digest(u128);

impl Digest {
    /// The digest of an already framed byte string.
    #[inline]
    #[must_use]
    pub fn of_bytes(bytes: &[u8]) -> Self {
        let mut state = OFFSET_BASIS;
        for byte in bytes {
            state ^= u128::from(*byte);
            state = state.wrapping_mul(PRIME);
        }
        Self(state)
    }

    /// The digest value.
    #[inline]
    #[must_use]
    pub const fn get(self) -> u128 {
        self.0
    }
}

impl fmt::Display for Digest {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

/// An injective encoder for the fields a digest is taken over.
///
/// Each field is written as its decimal byte length, a colon, and its
/// bytes. The decimal length is self-delimiting up to the colon, so
/// the encoding of a field sequence determines that sequence: no two
/// different sequences share an encoding, and therefore no two
/// different input tuples share a digest by framing accident.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Encoder(Vec<u8>);

impl Encoder {
    /// An encoder with no fields.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    /// Appends one field.
    #[inline]
    pub fn field(&mut self, value: &str) -> &mut Self {
        self.field_bytes(value.as_bytes())
    }

    /// Appends one arbitrary byte field without a lossy text conversion.
    #[inline]
    pub fn field_bytes(&mut self, value: &[u8]) -> &mut Self {
        self.0.extend_from_slice(value.len().to_string().as_bytes());
        self.0.push(b':');
        self.0.extend_from_slice(value);
        self
    }

    /// The framed byte string.
    #[inline]
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }

    /// The digest of every appended field.
    #[inline]
    #[must_use]
    pub fn finish(&self) -> Digest {
        Digest::of_bytes(&self.0)
    }
}

/// Digest tests grouped by contract function.
#[cfg(test)]
mod tests {
    mod digest {
        mod get {
            use crate::model::digest::{Digest, OFFSET_BASIS};

            #[test]
            fn returns_the_digest_value_of_empty_bytes() {
                assert_eq!(Digest::of_bytes(&[]).get(), OFFSET_BASIS);
            }

            #[test]
            fn distinguishes_nonempty_bytes_from_the_empty_digest() {
                assert_ne!(Digest::of_bytes(b"a").get(), OFFSET_BASIS);
            }
        }

        mod of_bytes {
            use crate::model::digest::Digest;

            #[test]
            fn matches_known_fnv_vectors() {
                assert_eq!(
                    Digest::of_bytes(&[]).get(),
                    0x6c62_272e_07bb_0142_62b8_2175_6295_c58d
                );
                assert_eq!(
                    Digest::of_bytes(b"a").get(),
                    0xd228_cb69_6f1a_8caf_7891_2b70_4e4a_8964
                );
                assert_eq!(
                    Digest::of_bytes(b"abc").get(),
                    0xa68d_622c_ec8b_5822_836d_bc79_77af_7f3b
                );
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::digest::{Digest, Encoder};
                    use core::fmt::{self, Write as _};

                    struct RefusingWriter;

                    #[expect(
                        clippy::missing_trait_methods,
                        reason = "the provided defaults route through write_str"
                    )]
                    impl fmt::Write for RefusingWriter {
                        fn write_str(&mut self, _text: &str) -> fmt::Result {
                            Err(fmt::Error)
                        }
                    }

                    #[test]
                    fn renders_thirty_two_lowercase_hexadecimal_digits() {
                        let rendered = Encoder::new().finish().to_string();
                        assert_eq!(rendered.len(), 32);
                        assert!(rendered.chars().all(|digit| digit.is_ascii_hexdigit()));
                        assert!(!rendered.chars().any(|digit| digit.is_ascii_uppercase()));
                    }

                    #[test]
                    fn pads_a_small_digest_to_the_full_width() {
                        let digest = Digest::of_bytes(&[]);
                        assert_eq!(digest.to_string(), "6c62272e07bb014262b821756295c58d");
                        assert_eq!(format!("{:032x}", digest.get()), digest.to_string());
                    }

                    #[test]
                    fn propagates_a_writer_refusal() {
                        let digest = Digest::of_bytes(b"abc");
                        let mut sink = RefusingWriter;

                        assert_eq!(write!(sink, "{digest}"), Err(fmt::Error));
                    }
                }
            }
        }
    }

    mod encoder {
        mod bytes {
            use crate::model::digest::Encoder;

            #[test]
            fn returns_the_current_framed_bytes_without_consuming_them() {
                let mut encoder = Encoder::new();
                assert_eq!(encoder.bytes(), b"");

                encoder.field_bytes(b"ab");
                assert_eq!(encoder.bytes(), b"2:ab");
                assert_eq!(encoder.bytes(), b"2:ab");
            }
        }

        mod field {
            use crate::model::digest::Encoder;

            #[test]
            fn frames_text_by_utf8_byte_length() {
                let mut encoder = Encoder::new();
                assert_eq!(encoder.field("\u{e9}").bytes(), "2:\u{e9}".as_bytes());
                assert_eq!(
                    encoder.field("\u{1f642}").bytes(),
                    "2:\u{e9}4:\u{1f642}".as_bytes(),
                );
            }
        }

        mod field_bytes {
            use crate::model::digest::Encoder;

            #[test]
            fn frames_non_utf8_bytes_without_loss() {
                let mut encoder = Encoder::new();
                encoder.field_bytes(&[0xff, 0x00]);
                assert_eq!(encoder.bytes(), b"2:\xff\0");
            }

            #[test]
            fn distinguishes_empty_fields_from_no_fields() {
                let mut encoder = Encoder::new();
                assert_eq!(encoder.field_bytes(b"").bytes(), b"0:");
                assert_eq!(encoder.field_bytes(b"").bytes(), b"0:0:");
            }
        }

        mod finish {
            use crate::model::digest::{Digest, Encoder};

            #[test]
            fn digests_the_current_framed_bytes_without_consuming_them() {
                let mut encoder = Encoder::new();
                assert_eq!(encoder.finish(), Digest::of_bytes(b""));

                encoder.field("a");
                assert_eq!(encoder.finish(), Digest::of_bytes(b"1:a"));
                assert_eq!(encoder.finish(), Digest::of_bytes(b"1:a"));

                encoder.field("b");
                assert_eq!(encoder.finish(), Digest::of_bytes(b"1:a1:b"));
            }
        }

        mod new {
            use crate::model::digest::Encoder;

            #[test]
            fn starts_with_no_framed_bytes() {
                let encoder = Encoder::new();

                assert!(encoder.bytes().is_empty());
                assert_eq!(encoder, Encoder::default());
            }
        }
    }

    /// The `Encoder::field` contract.
    mod encoder_field {
        use crate::model::digest::Encoder;

        /// The digest of one field sequence.
        fn digest(fields: &[&str]) -> String {
            let mut encoder = Encoder::new();
            for field in fields {
                encoder.field(field);
            }
            encoder.finish().to_string()
        }

        #[test]
        fn frames_one_field_with_its_length() {
            let mut encoder = Encoder::new();
            encoder.field("abc");
            assert_eq!(encoder.bytes(), b"3:abc");
        }

        #[test]
        fn frames_an_empty_field() {
            let mut encoder = Encoder::new();
            encoder.field("");
            assert_eq!(encoder.bytes(), b"0:");
        }

        #[test]
        fn distinguishes_a_regrouped_field_sequence() {
            assert_ne!(digest(&["a", "bc"]), digest(&["ab", "c"]));
        }

        #[test]
        fn distinguishes_a_reordered_field_sequence() {
            assert_ne!(digest(&["a", "b"]), digest(&["b", "a"]));
        }

        #[test]
        fn distinguishes_an_extra_empty_field() {
            assert_ne!(digest(&["a"]), digest(&["a", ""]));
        }

        #[test]
        fn repeats_the_digest_for_one_field_sequence() {
            assert_eq!(digest(&["a", "b"]), digest(&["a", "b"]));
        }
    }
}

/// Property tests for the digest, grouped by contract function.
#[cfg(test)]
mod proptests {
    mod digest {
        mod get {
            use crate::model::digest::{Digest, OFFSET_BASIS, PRIME};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_the_reference_value_for_generated_bytes(
                    bytes in prop::collection::vec(any::<u8>(), 0..128),
                ) {
                    let expected = bytes.iter().fold(OFFSET_BASIS, |state, byte| {
                        (state ^ u128::from(*byte)).wrapping_mul(PRIME)
                    });

                    prop_assert_eq!(Digest::of_bytes(&bytes).get(), expected);
                }
            }
        }

        mod of_bytes {
            use crate::model::digest::{Digest, OFFSET_BASIS, PRIME};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn matches_the_reference_fold_for_generated_bytes(
                    bytes in prop::collection::vec(any::<u8>(), 0..128),
                ) {
                    let expected = bytes.iter().fold(OFFSET_BASIS, |state, byte| {
                        (state ^ u128::from(*byte)).wrapping_mul(PRIME)
                    });

                    prop_assert_eq!(Digest::of_bytes(&bytes).get(), expected);
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::digest::Digest;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_digest_values_as_fixed_lowercase_hex(
                            bytes in prop::collection::vec(any::<u8>(), 0..128),
                        ) {
                            let digest = Digest::of_bytes(&bytes);

                            prop_assert_eq!(digest.to_string(), format!("{:032x}", digest.get()));
                        }
                    }
                }
            }
        }
    }

    mod encoder {
        mod bytes {
            use crate::model::digest::Encoder;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn reads_back_each_generated_field_sequence(
                    fields in prop::collection::vec(
                        prop::collection::vec(any::<u8>(), 0..32),
                        0..8,
                    ),
                ) {
                    let mut encoder = Encoder::new();
                    let mut expected = Vec::new();

                    for field in fields {
                        encoder.field_bytes(&field);
                        expected.extend_from_slice(field.len().to_string().as_bytes());
                        expected.push(b':');
                        expected.extend_from_slice(&field);
                        prop_assert_eq!(encoder.bytes(), expected.as_slice());
                    }

                    prop_assert_eq!(encoder.bytes(), expected.as_slice());
                }
            }
        }

        mod field {
            use crate::model::digest::Encoder;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn frames_generated_text_by_encoded_byte_length(
                    first in any::<String>(),
                    second in any::<String>(),
                ) {
                    let mut encoder = Encoder::new();
                    encoder.field(&first).field(&second);

                    let expected = format!(
                        "{}:{}{}:{}",
                        first.len(), first, second.len(), second,
                    );
                    prop_assert_eq!(encoder.bytes(), expected.as_bytes());
                }
            }
        }

        mod field_bytes {
            use crate::model::digest::Encoder;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn frames_generated_arbitrary_bytes_without_loss(
                    first in prop::collection::vec(any::<u8>(), 0..128),
                    second in prop::collection::vec(any::<u8>(), 0..128),
                ) {
                    let mut encoder = Encoder::new();
                    encoder.field_bytes(&first).field_bytes(&second);

                    let mut expected = format!("{}:", first.len()).into_bytes();
                    expected.extend_from_slice(&first);
                    expected.extend_from_slice(format!("{}:", second.len()).as_bytes());
                    expected.extend_from_slice(&second);
                    prop_assert_eq!(encoder.bytes(), expected);
                }
            }
        }

        mod finish {
            use crate::model::digest::{Encoder, OFFSET_BASIS, PRIME};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn digests_generated_framed_fields(
                    fields in prop::collection::vec(
                        prop::collection::vec(any::<u8>(), 0..32),
                        0..8,
                    ),
                ) {
                    let mut encoder = Encoder::new();
                    let mut framed = Vec::new();
                    for field in fields {
                        encoder.field_bytes(&field);
                        framed.extend_from_slice(field.len().to_string().as_bytes());
                        framed.push(b':');
                        framed.extend_from_slice(&field);
                    }

                    let expected = framed.iter().fold(OFFSET_BASIS, |state, byte| {
                        (state ^ u128::from(*byte)).wrapping_mul(PRIME)
                    });
                    prop_assert_eq!(encoder.finish().get(), expected);
                }
            }
        }

        mod new {
            use crate::model::digest::Encoder;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn starts_empty_before_each_generated_field(
                    bytes in prop::collection::vec(any::<u8>(), 0..128),
                ) {
                    let mut encoder = Encoder::new();
                    prop_assert!(encoder.bytes().is_empty());

                    encoder.field_bytes(&bytes);
                    let mut expected = format!("{}:", bytes.len()).into_bytes();
                    expected.extend_from_slice(&bytes);
                    prop_assert_eq!(encoder.bytes(), expected);
                }
            }
        }
    }

    /// The `Encoder::field` contract.
    mod encoder_field {
        use crate::model::digest::Encoder;
        use proptest::collection::vec;
        use proptest::prelude::{any, prop_assert, prop_assert_eq, proptest};

        /// The framed encoding of one field sequence.
        fn encode(fields: &[String]) -> Vec<u8> {
            let mut encoder = Encoder::new();
            for field in fields {
                encoder.field(field);
            }
            encoder.bytes().to_vec()
        }

        proptest! {
            #[test]
            fn framing_is_injective(
                left in vec(any::<String>(), 0..4),
                right in vec(any::<String>(), 0..4),
            ) {
                if left == right {
                    prop_assert_eq!(encode(&left), encode(&right));
                } else {
                    prop_assert!(encode(&left) != encode(&right));
                }
            }

            #[test]
            fn one_field_sequence_always_digests_alike(fields in vec(any::<String>(), 0..4)) {
                let mut first = Encoder::new();
                let mut second = Encoder::new();
                for field in &fields {
                    first.field(field);
                    second.field(field);
                }
                prop_assert_eq!(first.finish(), second.finish());
            }

            #[test]
            fn a_rendered_digest_is_always_thirty_two_digits(
                fields in vec(any::<String>(), 0..4)
            ) {
                let mut encoder = Encoder::new();
                for field in &fields {
                    encoder.field(field);
                }
                prop_assert_eq!(encoder.finish().to_string().len(), 32);
            }
        }
    }
}
