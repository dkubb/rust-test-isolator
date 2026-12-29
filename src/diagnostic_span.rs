//! Diagnostic span overlap decision rule for compiler and lint attribution.

use crate::{DiagnosticSpan, EditRange};

::vstd::prelude::verus! {
    /// Match a nonempty primary diagnostic to changed bytes or to the location of a deletion.
    #[expect(
        clippy::redundant_pub_crate,
        reason = "crate-visible decision rule inside private module satisfies RTI visibility ownership"
    )]
    pub(crate) const fn diagnostic_overlaps(
        diagnostic: DiagnosticSpan,
        edit: EditRange,
    ) -> (matches: bool)
        ensures
            matches == if edit.spec_start() == edit.spec_end() {
                vstd::prelude::SpecOrd::spec_le(diagnostic.spec_lo(), edit.spec_start())
                    && vstd::prelude::SpecOrd::spec_lt(edit.spec_start(), diagnostic.spec_hi())
            } else {
                vstd::prelude::SpecOrd::spec_lt(diagnostic.spec_lo(), edit.spec_end())
                    && vstd::prelude::SpecOrd::spec_lt(edit.spec_start(), diagnostic.spec_hi())
            },
    {
        let lo = *diagnostic.lo();
        let hi = *diagnostic.hi();
        let start = *edit.start();
        let end = *edit.end();
        start < hi && (lo < end || lo == start)
    }
}

#[cfg(test)]
mod tests {
    mod diagnostic_overlaps {
        #![expect(
            clippy::expect_used,
            reason = "fixed test spans satisfy ordering bounds"
        )]
        use super::super::diagnostic_overlaps;
        use crate::{DiagnosticSpan, DiagnosticSpanError, EditRange, EditRangeError};

        #[test]
        fn rejects_invalid_spans_and_matches_overlap_and_point_deletion() {
            assert_eq!(
                DiagnosticSpan::try_new(5, 5),
                Err(DiagnosticSpanError::EmptyOrInverted)
            );
            assert_eq!(
                DiagnosticSpan::try_new(6, 5),
                Err(DiagnosticSpanError::EmptyOrInverted)
            );
            assert_eq!(EditRange::try_new(6, 5), Err(EditRangeError::Inverted));

            let diag = DiagnosticSpan::try_new(8, 10).expect("8 < 10");
            assert!(diagnostic_overlaps(
                diag,
                EditRange::try_new(8, 8).expect("point deletion")
            ));
            assert!(diagnostic_overlaps(
                diag,
                EditRange::try_new(9, 9).expect("interior deletion")
            ));
            assert!(!diagnostic_overlaps(
                diag,
                EditRange::try_new(10, 10).expect("past-end deletion")
            ));
            assert!(!diagnostic_overlaps(
                diag,
                EditRange::try_new(6, 8).expect("adjacent left")
            ));
            assert!(!diagnostic_overlaps(
                diag,
                EditRange::try_new(10, 12).expect("adjacent right")
            ));
            assert!(diagnostic_overlaps(
                diag,
                EditRange::try_new(7, 9).expect("overlapping")
            ));
        }
    }
}

#[cfg(test)]
mod proptests {
    mod diagnostic_overlaps {
        #![expect(
            clippy::expect_used,
            reason = "proptest strategies construct ordered diagnostic and edit spans"
        )]
        use super::super::diagnostic_overlaps;
        use crate::{DiagnosticSpan, EditRange};
        use proptest::prelude::*;
        use proptest::test_runner::Config;

        const ZERO: u64 = 0;
        const ONE: u64 = 1;

        proptest! {
            #![proptest_config(Config::with_cases(32))]
            #[test]
            fn matches_nonempty_interval_overlap_rule(
                lo in ZERO..1000,
                diag_len in ONE..500,
                start in ZERO..1500,
                edit_len in ONE..500,
            ) {
                let hi = lo.checked_add(diag_len).expect("bounded sum");
                let end = start.checked_add(edit_len).expect("bounded sum");
                let diagnostic = DiagnosticSpan::try_new(lo, hi).expect("lo < hi");
                let edit = EditRange::try_new(start, end).expect("start < end");
                prop_assert_eq!(diagnostic_overlaps(diagnostic, edit), lo < end && start < hi);
            }

            #[test]
            fn matches_point_deletion_at_lower_interior_and_upper_boundaries(
                lo in ONE..1000,
                left_len in ONE..250,
                right_len in ONE..250,
            ) {
                let interior = lo.checked_add(left_len).expect("bounded interior");
                let hi = interior.checked_add(right_len).expect("bounded upper");
                let diagnostic = DiagnosticSpan::try_new(lo, hi).expect("lo < hi");

                let before = lo.checked_sub(1).expect("lo >= 1");
                let before_edit = EditRange::try_new(before, before).expect("point before");
                prop_assert!(!diagnostic_overlaps(diagnostic, before_edit));

                let lower_edit = EditRange::try_new(lo, lo).expect("lower boundary point");
                prop_assert!(diagnostic_overlaps(diagnostic, lower_edit));

                let interior_edit = EditRange::try_new(interior, interior).expect("interior point");
                prop_assert!(diagnostic_overlaps(diagnostic, interior_edit));

                let upper_edit = EditRange::try_new(hi, hi).expect("upper boundary point");
                prop_assert!(!diagnostic_overlaps(diagnostic, upper_edit));
            }
        }
    }
}
