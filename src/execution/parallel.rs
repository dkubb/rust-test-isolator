//! Bounded parallel mutation scheduling plan with Verus-verified concurrency bounds.

use core::num::NonZeroUsize;

vstd::prelude::verus! {
    /// Compute `(workers, per_worker_verus_threads)` for a parallel campaign when both `jobs >= 2`
    /// and `selected_count >= 2`, guaranteeing `2 <= workers <= jobs`, `workers <= selected_count`,
    /// `threads >= 1`, and `workers * threads <= jobs`.
    #[expect(
        clippy::arithmetic_side_effects,
        clippy::integer_division,
        clippy::integer_division_remainder_used,
        reason = "Verus proves workers >= 2, threads >= 1, and workers * threads <= jobs"
    )]
    const fn parallel_budget(jobs: usize, selected_count: usize) -> (budget: Option<(usize, usize)>)
        ensures
            match budget {
                None => {
                    vstd::prelude::SpecOrd::spec_le(jobs, 1_usize)
                        || vstd::prelude::SpecOrd::spec_le(selected_count, 1_usize)
                }
                Some((workers, threads)) => {
                    vstd::prelude::SpecOrd::spec_ge(workers, 2_usize)
                        && vstd::prelude::SpecOrd::spec_le(workers, jobs)
                        && vstd::prelude::SpecOrd::spec_le(workers, selected_count)
                        && vstd::prelude::SpecOrd::spec_ge(threads, 1_usize)
                        && vstd::prelude::SpecOrd::spec_le(
                            vstd::prelude::SpecMul::spec_mul(workers, threads),
                            jobs,
                        )
                }
            },
    {
        if jobs <= 1 || selected_count <= 1 {
            return None;
        }
        let workers = if jobs < selected_count {
            jobs
        } else {
            selected_count
        };
        let threads = jobs / workers;
        assert(vstd::prelude::SpecOrd::spec_ge(workers, 2_usize));
        assert(vstd::prelude::SpecOrd::spec_le(workers, jobs));
        assert(vstd::prelude::SpecOrd::spec_ge(threads, 1_usize)) by (nonlinear_arith)
            requires
                vstd::prelude::SpecOrd::spec_ge(workers, 2_usize),
                vstd::prelude::SpecOrd::spec_le(workers, jobs),
                threads == vstd::prelude::SpecEuclideanOrRealDiv::spec_euclidean_or_real_div(
                    jobs,
                    workers,
                ),
        ;
        assert(vstd::prelude::SpecOrd::spec_le(
            vstd::prelude::SpecMul::spec_mul(workers, threads),
            jobs,
        )) by (nonlinear_arith)
            requires
                vstd::prelude::SpecOrd::spec_ge(workers, 2_usize),
                vstd::prelude::SpecOrd::spec_le(workers, jobs),
                threads == vstd::prelude::SpecEuclideanOrRealDiv::spec_euclidean_or_real_div(
                    jobs,
                    workers,
                ),
        ;
        Some((workers, threads))
    }
}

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

/// Execution schedule chosen for a mutation campaign.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Schedule {
    /// Execute mutations across isolated scratch clones and per-worker target directories.
    Parallel(ParallelBudget),
    /// Execute mutations serially in place inside the live checkout with zero clone overhead.
    Serial {
        /// Optional Verus solver thread bound forwarded to `RTI_VERUS_THREADS`.
        verus_threads: Option<NonZeroUsize>,
    },
}

impl Schedule {
    /// Select a serial or bounded parallel mutation schedule from `--jobs` and the selected mutant count.
    #[inline]
    #[must_use]
    pub fn from_jobs(jobs: Option<NonZeroUsize>, selected_count: usize) -> Self {
        let Some(limit) = jobs else {
            return Self::Serial {
                verus_threads: None,
            };
        };
        parallel_budget(limit.get(), selected_count)
            .and_then(|(workers, threads)| {
                let workers_nz = NonZeroUsize::new(workers)?;
                let threads_nz = NonZeroUsize::new(threads)?;
                ParallelBudget::try_new(limit, selected_count, workers_nz, threads_nz)
            })
            .map_or(
                Self::Serial {
                    verus_threads: Some(limit),
                },
                Self::Parallel,
            )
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

    mod schedule {
        //! Boundary unit tests for `Schedule::from_jobs`.

        mod from_jobs {
            #![expect(
                clippy::expect_used,
                reason = "constant positive counts construct valid NonZeroUsize inputs"
            )]

            use super::super::super::{ParallelBudget, Schedule};
            use core::num::NonZeroUsize;

            fn nz(value: usize) -> NonZeroUsize {
                NonZeroUsize::new(value).expect("positive")
            }

            #[test]
            fn selects_serial_for_unset_single_job_or_single_mutant() {
                assert_eq!(
                    Schedule::from_jobs(None, 0),
                    Schedule::Serial {
                        verus_threads: None
                    }
                );
                assert_eq!(
                    Schedule::from_jobs(None, 8),
                    Schedule::Serial {
                        verus_threads: None
                    }
                );
                assert_eq!(
                    Schedule::from_jobs(Some(nz(1)), 8),
                    Schedule::Serial {
                        verus_threads: Some(nz(1))
                    }
                );
                assert_eq!(
                    Schedule::from_jobs(Some(nz(4)), 0),
                    Schedule::Serial {
                        verus_threads: Some(nz(4))
                    }
                );
                assert_eq!(
                    Schedule::from_jobs(Some(nz(4)), 1),
                    Schedule::Serial {
                        verus_threads: Some(nz(4))
                    }
                );
            }

            #[test]
            fn bounds_workers_and_total_verus_threads_for_parallel_campaigns() {
                assert_eq!(
                    Schedule::from_jobs(Some(nz(4)), 10),
                    Schedule::Parallel(
                        ParallelBudget::try_new(nz(4), 10, nz(4), nz(1)).expect("v")
                    )
                );
                assert_eq!(
                    Schedule::from_jobs(Some(nz(4)), 2),
                    Schedule::Parallel(ParallelBudget::try_new(nz(4), 2, nz(2), nz(2)).expect("v"))
                );
                assert_eq!(
                    Schedule::from_jobs(Some(nz(8)), 3),
                    Schedule::Parallel(ParallelBudget::try_new(nz(8), 3, nz(3), nz(2)).expect("v"))
                );
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    //! Universal scheduling invariants across generated job and mutant counts.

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

    mod schedule {
        //! Property checks for `Schedule::from_jobs`.

        mod from_jobs {
            #![expect(
                clippy::expect_used,
                reason = "proptest range guarantees positive job counts"
            )]

            use super::super::super::{ParallelBudget, Schedule};
            use core::num::NonZeroUsize;
            use proptest::option;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const MIN_JOBS: usize = 1;
            const MAX_JOBS: usize = 64;
            const ZERO: usize = 0;

            proptest! {
                #![proptest_config(Config::with_cases(64))]

                #[test]
                fn preserves_serial_fallback_and_total_z3_concurrency_bound(
                    jobs_opt in option::of(MIN_JOBS..=MAX_JOBS),
                    selected_count in ZERO..=MAX_JOBS,
                ) {
                    let jobs = jobs_opt.map(|n| NonZeroUsize::new(n).expect("positive jobs"));
                    let plan = Schedule::from_jobs(jobs, selected_count);
                    match jobs {
                        None => {
                            prop_assert_eq!(plan, Schedule::Serial { verus_threads: None });
                        }
                        Some(limit) if limit.get() <= 1 || selected_count <= 1 => {
                            prop_assert_eq!(
                                plan,
                                Schedule::Serial {
                                    verus_threads: Some(limit),
                                }
                            );
                        }
                        Some(limit) => {
                            let expected_workers = limit.get().min(selected_count);
                            let expected_threads = limit
                                .get()
                                .checked_div(expected_workers)
                                .expect("workers >= 2");
                            let expected = ParallelBudget::try_new(
                                limit,
                                selected_count,
                                NonZeroUsize::new(expected_workers).expect("positive workers"),
                                NonZeroUsize::new(expected_threads).expect("positive threads"),
                            )
                            .expect("valid schedule budget");
                            prop_assert_eq!(plan, Schedule::Parallel(expected));
                            if let Schedule::Parallel(budget) = plan {
                                prop_assert_eq!(budget.jobs(), limit);
                                prop_assert!(budget.workers().get() >= 2);
                                prop_assert!(budget.workers().get() <= limit.get());
                                prop_assert!(budget.workers().get() <= selected_count);
                                prop_assert!(budget.verus_threads().get() >= 1);
                                prop_assert!(
                                    budget
                                        .workers()
                                        .get()
                                        .checked_mul(budget.verus_threads().get())
                                        .is_some_and(|total| total <= limit.get())
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
