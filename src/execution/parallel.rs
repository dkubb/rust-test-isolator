//! Bounded parallel mutation scheduling plan with Verus-verified concurrency bounds.

use core::num::NonZeroUsize;

/// Validated concurrency budget for a parallel mutation campaign.
///
/// Guarantees `workers >= 2`, `workers <= jobs`, `verus_threads >= 1`, and
/// `workers * verus_threads <= jobs` by construction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParallelBudget {
    /// Total `--jobs` budget capping combined worker and solver concurrency.
    jobs: NonZeroUsize,
    /// Per-worker Verus solver thread cap (`workers * verus_threads <= jobs`).
    verus_threads: NonZeroUsize,
    /// Number of concurrent isolated worker sandboxes (`>= 2`).
    workers: NonZeroUsize,
}

impl ParallelBudget {
    /// Construct a validated budget when `workers >= 2`, `workers <= selected_count`, and
    /// `workers * verus_threads <= jobs`.
    #[inline]
    #[must_use]
    pub const fn try_new(
        jobs: NonZeroUsize,
        selected_count: usize,
        workers: NonZeroUsize,
        verus_threads: NonZeroUsize,
    ) -> Option<Self> {
        let Some(total) = workers.get().checked_mul(verus_threads.get()) else {
            return None;
        };
        if workers.get() < 2 || workers.get() > selected_count || total > jobs.get() {
            return None;
        }
        Some(Self {
            jobs,
            verus_threads,
            workers,
        })
    }

    /// Return the total `--jobs` concurrency budget.
    #[inline]
    #[must_use]
    pub const fn jobs(self) -> NonZeroUsize {
        self.jobs
    }

    /// Return the per-worker Verus solver thread cap (`workers * verus_threads <= jobs`).
    #[inline]
    #[must_use]
    pub const fn verus_threads(self) -> NonZeroUsize {
        self.verus_threads
    }

    /// Return the number of concurrent isolated worker sandboxes (`>= 2`).
    #[inline]
    #[must_use]
    pub const fn workers(self) -> NonZeroUsize {
        self.workers
    }
}

#[cfg(test)]
mod tests {
    //! Deterministic boundary tests for mutation concurrency scheduling.

    mod parallel_budget {
        //! Direct unit checks for `ParallelBudget` construction and accessors.

        mod try_new {
            #![expect(
                clippy::expect_used,
                reason = "constant positive counts construct valid NonZeroUsize inputs"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;

            fn nz(value: usize) -> NonZeroUsize {
                NonZeroUsize::new(value).expect("positive")
            }

            #[test]
            fn validates_bounds_and_rejects_underflow_overflow_and_oversubscription() {
                let valid =
                    ParallelBudget::try_new(nz(8), 5, nz(4), nz(2)).expect("valid 4x2 <= 8");
                assert_eq!(valid.jobs(), nz(8));
                assert_eq!(valid.workers(), nz(4));
                assert_eq!(valid.verus_threads(), nz(2));
                assert!(ParallelBudget::try_new(nz(4), 4, nz(1), nz(1)).is_none());
                assert!(ParallelBudget::try_new(nz(4), 2, nz(3), nz(1)).is_none());
                assert!(ParallelBudget::try_new(nz(4), 4, nz(2), nz(3)).is_none());
                assert!(
                    ParallelBudget::try_new(nz(usize::MAX), usize::MAX, nz(usize::MAX), nz(2))
                        .is_none()
                );
            }
        }

        mod jobs {
            #![expect(
                clippy::expect_used,
                reason = "constant positive counts construct valid NonZeroUsize inputs"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;

            #[test]
            fn returns_configured_total_jobs() {
                let jobs = NonZeroUsize::new(6).expect("6");
                let workers = NonZeroUsize::new(3).expect("3");
                let threads = NonZeroUsize::new(2).expect("2");
                let budget = ParallelBudget::try_new(jobs, 3, workers, threads).expect("valid");
                assert_eq!(budget.jobs(), jobs);
            }
        }

        mod workers {
            #![expect(
                clippy::expect_used,
                reason = "constant positive counts construct valid NonZeroUsize inputs"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;

            #[test]
            fn returns_configured_worker_count() {
                let jobs = NonZeroUsize::new(6).expect("6");
                let workers = NonZeroUsize::new(3).expect("3");
                let threads = NonZeroUsize::new(2).expect("2");
                let budget = ParallelBudget::try_new(jobs, 5, workers, threads).expect("valid");
                assert_eq!(budget.workers(), workers);
            }
        }

        mod verus_threads {
            #![expect(
                clippy::expect_used,
                reason = "constant positive counts construct valid NonZeroUsize inputs"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;

            #[test]
            fn returns_configured_per_worker_verus_threads() {
                let jobs = NonZeroUsize::new(6).expect("6");
                let workers = NonZeroUsize::new(2).expect("2");
                let threads = NonZeroUsize::new(3).expect("3");
                let budget = ParallelBudget::try_new(jobs, 5, workers, threads).expect("valid");
                assert_eq!(budget.verus_threads(), threads);
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    //! Universal scheduling invariants.

    mod parallel_budget {
        //! Property checks for `ParallelBudget` constructors and accessors.

        mod try_new {
            #![expect(
                clippy::expect_used,
                reason = "proptest ranges guarantee positive job, worker, and thread counts"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const ONE: usize = 1;
            const MAX_DIM: usize = 32;

            proptest! {
                #![proptest_config(Config::with_cases(64))]

                #[test]
                fn accepts_exactly_valid_budgets(
                    jobs_raw in ONE..=MAX_DIM,
                    selected in 0..=MAX_DIM,
                    workers_raw in ONE..=MAX_DIM,
                    threads_raw in ONE..=MAX_DIM,
                ) {
                    let jobs = NonZeroUsize::new(jobs_raw).expect("jobs");
                    let workers = NonZeroUsize::new(workers_raw).expect("workers");
                    let threads = NonZeroUsize::new(threads_raw).expect("threads");
                    let expected_ok = workers_raw >= 2
                        && workers_raw <= selected
                        && workers_raw
                            .checked_mul(threads_raw)
                            .is_some_and(|total| total <= jobs_raw);
                    let built = ParallelBudget::try_new(jobs, selected, workers, threads);
                    prop_assert_eq!(built.is_some(), expected_ok);
                    if let Some(budget) = built {
                        prop_assert_eq!(budget.jobs(), jobs);
                        prop_assert_eq!(budget.workers(), workers);
                        prop_assert_eq!(budget.verus_threads(), threads);
                    }
                }
            }
        }

        mod jobs {
            #![expect(
                clippy::expect_used,
                reason = "proptest range guarantees positive counts"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const MIN_W: usize = 2;
            const MAX_W: usize = 16;

            proptest! {
                #![proptest_config(Config::with_cases(32))]

                #[test]
                fn returns_exact_total_jobs(workers_raw in MIN_W..=MAX_W, extra in 0..=MAX_W) {
                    let jobs_raw = workers_raw.checked_add(extra).expect("bounded");
                    let jobs = NonZeroUsize::new(jobs_raw).expect("jobs");
                    let workers = NonZeroUsize::new(workers_raw).expect("workers");
                    let budget =
                        ParallelBudget::try_new(jobs, workers_raw, workers, NonZeroUsize::MIN)
                            .expect("valid");
                    prop_assert_eq!(budget.jobs(), jobs);
                }
            }
        }

        mod workers {
            #![expect(
                clippy::expect_used,
                reason = "proptest range guarantees positive counts"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const MIN_W: usize = 2;
            const MAX_W: usize = 16;

            proptest! {
                #![proptest_config(Config::with_cases(32))]

                #[test]
                fn returns_exact_workers(workers_raw in MIN_W..=MAX_W, extra in 0..=MAX_W) {
                    let jobs = NonZeroUsize::new(workers_raw.checked_add(extra).expect("bounded"))
                        .expect("jobs");
                    let workers = NonZeroUsize::new(workers_raw).expect("workers");
                    let budget =
                        ParallelBudget::try_new(jobs, workers_raw, workers, NonZeroUsize::MIN)
                            .expect("valid");
                    prop_assert_eq!(budget.workers(), workers);
                }
            }
        }

        mod verus_threads {
            #![expect(
                clippy::expect_used,
                reason = "proptest range guarantees positive counts"
            )]

            use super::super::super::ParallelBudget;
            use core::num::NonZeroUsize;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const MIN_W: usize = 2;
            const MAX_W: usize = 8;
            const MIN_T: usize = 1;
            const MAX_T: usize = 8;

            proptest! {
                #![proptest_config(Config::with_cases(32))]

                #[test]
                fn returns_exact_verus_threads(
                    workers_raw in MIN_W..=MAX_W,
                    threads_raw in MIN_T..=MAX_T,
                ) {
                    let jobs_raw = workers_raw.checked_mul(threads_raw).expect("bounded");
                    let jobs = NonZeroUsize::new(jobs_raw).expect("jobs");
                    let workers = NonZeroUsize::new(workers_raw).expect("workers");
                    let threads = NonZeroUsize::new(threads_raw).expect("threads");
                    let budget =
                        ParallelBudget::try_new(jobs, workers_raw, workers, threads).expect("valid");
                    prop_assert_eq!(budget.verus_threads(), threads);
                }
            }
        }
    }
}
