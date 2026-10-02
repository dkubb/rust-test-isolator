//! The command-line surface of ARCHITECTURE Section 3.
//!
//! With no selection, the CLI uses `HEAD`. Explicit positional selectors,
//! exact `--function` queries, their intersection, and `--all-functions`
//! retain their existing meanings. Selector meaning belongs to the Git
//! adapter, so clap preserves the value without interpreting it.
//! `--coverage` and `--mutate` select one of four closed workflows;
//! with neither present the workflow is the default test mode. `--jobs` is a non-zero integer and
//! `--fail-fast` changes scheduling, not the definition of a passing
//! task. `--verbose` renders skipped-construct diagnostics without
//! changing structured output or the verdict.

#![expect(
    clippy::implicit_return,
    reason = "the surface code uses expression tails for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the documented command-surface order of ARCHITECTURE Section 3"
)]

use crate::model::selection::FunctionQueryIngress;
use alloc::sync::Arc;
use clap::builder::{StringValueParser, TypedValueParser as _};
use clap::{ArgGroup, Parser};
use core::num::NonZeroUsize;

/// The raw command surface clap collects.
#[expect(
    clippy::exhaustive_structs,
    reason = "the surface is the closed CLI contract of ARCHITECTURE Section 3"
)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "clap flags preserve the documented command surface; mode validation constrains their combinations"
)]
#[derive(Debug, Parser)]
#[command(
    name = "rust-test-isolator",
    disable_help_subcommand = true,
    group(
        ArgGroup::new("selection")
            .multiple(true)
            .args(["selector", "functions", "all_functions"])
    )
)]
pub struct Cli {
    /// Select every supported production function active in the current
    /// checkout.
    #[arg(long, conflicts_with_all = ["selector", "functions"])]
    pub all_functions: bool,

    /// Run each applicable test class in a separate isolated coverage
    /// task and require zero uncovered target functions, lines,
    /// regions, and branches. Combine with `--mutate` to gate mutation
    /// behind successful coverage.
    #[arg(long)]
    pub coverage: bool,

    /// Run target-scoped mutation testing in separate applicable-class tasks.
    /// Combine with `--coverage` to run it only after coverage passes.
    #[arg(long)]
    pub mutate: bool,

    /// Maximum concurrent verification tasks; defaults to the
    /// platform's available CPU count.
    #[arg(long, value_name = "N")]
    pub jobs: Option<NonZeroUsize>,

    /// Cancel outstanding tasks after the first failing task.
    #[arg(long)]
    pub fail_fast: bool,

    /// render deterministic skipped-construct diagnostics to standard
    /// error.
    #[arg(long)]
    pub verbose: bool,

    /// One exact current-function projection. Repeat to select more than one
    /// function; combine with `SELECTOR` to intersect both target sets.
    #[arg(
        long = "function",
        value_name = "FUNCTION",
        value_parser = {
            let ingress = Arc::new(FunctionQueryIngress::new());
            StringValueParser::new().try_map(move |text: String| ingress.accept(text))
        }
    )]
    pub functions: Vec<String>,

    /// An optional change selector: `HEAD`, `<start>..<end>`, or
    /// `<start>..`. Defaults to `HEAD` without another selection. Selector
    /// meaning belongs to the Git adapter, not the shell.
    #[arg(value_name = "SELECTOR")]
    pub selector: Option<String>,
}

impl Cli {
    /// An omitted selection means the current `HEAD` change, except when an
    /// explicit function or all-functions selection owns the invocation.
    #[inline]
    #[must_use]
    pub fn effective_selector(&self) -> Option<String> {
        self.selector.clone().or_else(|| {
            (self.functions.is_empty() && !self.all_functions).then(|| "HEAD".to_owned())
        })
    }

    /// The closed verification workflow the flags select.
    #[inline]
    #[must_use]
    pub const fn workflow(&self) -> Workflow {
        match (self.coverage, self.mutate) {
            (false, false) => Workflow::Test,
            (true, false) => Workflow::Coverage,
            (false, true) => Workflow::Mutation,
            (true, true) => Workflow::CoverageMutation,
        }
    }
}

/// One of the four closed invocation workflows selected by the CLI.
#[expect(
    clippy::exhaustive_enums,
    reason = "the workflow set is closed by IDEA Section 3: adding one must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workflow {
    /// Run only the default isolated test phase.
    Test,
    /// Run only the isolated coverage phase.
    Coverage,
    /// Run only the target-scoped mutation phase.
    Mutation,
    /// Run coverage, then mutation only after coverage passes.
    CoverageMutation,
}

impl Workflow {
    /// The single task mode for a non-combined workflow.
    #[inline]
    #[must_use]
    pub const fn single_mode(self) -> Option<Mode> {
        match self {
            Self::Test => Some(Mode::Test),
            Self::Coverage => Some(Mode::Coverage),
            Self::Mutation => Some(Mode::Mutation),
            Self::CoverageMutation => None,
        }
    }

    /// The stable lowercase name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Coverage => "coverage",
            Self::Mutation => "mutation",
            Self::CoverageMutation => "coverage-mutation",
        }
    }
}

impl From<Mode> for Workflow {
    #[inline]
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Test => Self::Test,
            Mode::Coverage => Self::Coverage,
            Mode::Mutation => Self::Mutation,
        }
    }
}

/// One of the three mutually exclusive verification modes of IDEA
/// Section 3.
#[expect(
    clippy::exhaustive_enums,
    reason = "the mode set is closed by IDEA Section 3: adding a mode must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Run the scoped unit and property tests for each target function.
    Test,
    /// Run isolated per-class coverage tasks for each target function.
    Coverage,
    /// Run target-scoped mutation testing in separate applicable-class tasks.
    Mutation,
}

impl Mode {
    /// The stable lowercase name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Coverage => "coverage",
            Self::Mutation => "mutation",
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::inline_modules,
    reason = "property contracts stay inline with their CLI semantic owners"
)]
mod proptests {
    mod mode {
        mod name {
            use crate::cli::Mode;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn names_each_generated_verification_mode(mode in prop_oneof![
                    Just(Mode::Test),
                    Just(Mode::Coverage),
                    Just(Mode::Mutation),
                ]) {
                    let expected = match mode {
                        Mode::Test => "test",
                        Mode::Coverage => "coverage",
                        Mode::Mutation => "mutation",
                    };
                    prop_assert_eq!(mode.name(), expected);
                }
            }
        }
    }

    mod cli {
        #[expect(
            clippy::expect_used,
            reason = "generated bounded selector and function names are valid CLI inputs"
        )]
        mod effective_selector {
            use crate::cli::Cli;
            use clap::Parser as _;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn defaults_generated_workflows_without_selection(
                    coverage in any::<bool>(),
                    mutate in any::<bool>(),
                ) {
                    let mut arguments = vec!["rust-test-isolator"];
                    if coverage {
                        arguments.push("--coverage");
                    }
                    if mutate {
                        arguments.push("--mutate");
                    }
                    let cli = Cli::try_parse_from(arguments)
                        .expect("every generated workflow must parse without selection");
                    prop_assert_eq!(cli.effective_selector(), Some("HEAD".to_owned()));
                }

                #[test]
                fn preserves_generated_all_functions_workflows(
                    coverage in any::<bool>(),
                    mutate in any::<bool>(),
                ) {
                    let mut arguments = vec!["rust-test-isolator", "--all-functions"];
                    if coverage {
                        arguments.push("--coverage");
                    }
                    if mutate {
                        arguments.push("--mutate");
                    }
                    let cli = Cli::try_parse_from(arguments)
                        .expect("every generated exhaustive workflow must parse");
                    prop_assert_eq!(cli.effective_selector(), None);
                }

                #[test]
                fn preserves_generated_explicit_ranges(
                    start in "[a-z][a-z0-9]{0,12}",
                ) {
                    let range = format!("{start}..HEAD");
                    let cli = Cli::try_parse_from(["rust-test-isolator", range.as_str()])
                        .expect("a generated range must parse");
                    let effective = cli.effective_selector();
                    prop_assert_eq!(effective.as_deref(), Some(range.as_str()));
                }

                #[test]
                fn omits_head_for_generated_function_queries(
                    name in "[a-z][a-z0-9_]{0,12}",
                ) {
                    let cli = Cli::try_parse_from(["rust-test-isolator", "--function", name.as_str()])
                        .expect("a generated function query must parse");
                    prop_assert_eq!(cli.effective_selector(), None);
                }
            }
        }

        #[expect(
            clippy::expect_used,
            reason = "all generated flag states with HEAD are valid CLI inputs"
        )]
        mod workflow {
            use crate::cli::{Cli, Workflow};
            use clap::Parser as _;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn flags_select_exactly_one_workflow(coverage in any::<bool>(), mutate in any::<bool>()) {
                    let mut arguments = vec!["rust-test-isolator", "HEAD"];
                    if coverage {
                        arguments.push("--coverage");
                    }
                    if mutate {
                        arguments.push("--mutate");
                    }
                    let cli = Cli::try_parse_from(arguments)
                        .expect("every generated flag combination must parse");
                    let expected = match (coverage, mutate) {
                        (false, false) => Workflow::Test,
                        (true, false) => Workflow::Coverage,
                        (false, true) => Workflow::Mutation,
                        (true, true) => Workflow::CoverageMutation,
                    };

                    prop_assert_eq!(cli.workflow(), expected);
                }
            }
        }
    }

    mod workflow {
        mod single_mode {
            use crate::cli::{Mode, Workflow};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn narrows_only_generated_standalone_choices(coverage in any::<bool>(), mutate in any::<bool>()) {
                    let (workflow, expected) = match (coverage, mutate) {
                        (false, false) => (Workflow::Test, Some(Mode::Test)),
                        (true, false) => (Workflow::Coverage, Some(Mode::Coverage)),
                        (false, true) => (Workflow::Mutation, Some(Mode::Mutation)),
                        (true, true) => (Workflow::CoverageMutation, None),
                    };

                    prop_assert_eq!(workflow.single_mode(), expected);
                }
            }
        }

        mod name {
            use crate::cli::Workflow;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn names_every_generated_phase_choice(coverage in any::<bool>(), mutate in any::<bool>()) {
                    let (workflow, expected) = match (coverage, mutate) {
                        (false, false) => (Workflow::Test, "test"),
                        (true, false) => (Workflow::Coverage, "coverage"),
                        (false, true) => (Workflow::Mutation, "mutation"),
                        (true, true) => (Workflow::CoverageMutation, "coverage-mutation"),
                    };

                    prop_assert_eq!(workflow.name(), expected);
                }
            }
        }

        mod from {
            mod mode {
                use crate::cli::{Mode, Workflow};
                use proptest::prelude::*;

                proptest! {
                    #[test]
                    fn maps_every_generated_standalone_mode(mode in prop_oneof![
                        Just(Mode::Test),
                        Just(Mode::Coverage),
                        Just(Mode::Mutation),
                    ]) {
                        let workflow = Workflow::from(mode);
                        prop_assert_eq!(workflow.single_mode(), Some(mode));
                        prop_assert_ne!(workflow, Workflow::CoverageMutation);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
/// Command-surface tests: the happy path per flag plus the
/// design-defining refusals, grouped by the function under test.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the surface documents them"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
mod tests {
    use super::Cli;
    use clap::Parser as _;

    mod workflow {
        mod single_mode {
            use crate::cli::{Mode, Workflow};

            #[test]
            fn narrows_only_standalone_workflows() {
                assert_eq!(Workflow::Test.single_mode(), Some(Mode::Test));
                assert_eq!(Workflow::Coverage.single_mode(), Some(Mode::Coverage));
                assert_eq!(Workflow::Mutation.single_mode(), Some(Mode::Mutation));
                assert_eq!(Workflow::CoverageMutation.single_mode(), None);
            }
        }

        mod name {
            use crate::cli::Workflow;

            #[test]
            fn names_every_workflow_for_evidence() {
                assert_eq!(Workflow::Test.name(), "test");
                assert_eq!(Workflow::Coverage.name(), "coverage");
                assert_eq!(Workflow::Mutation.name(), "mutation");
                assert_eq!(Workflow::CoverageMutation.name(), "coverage-mutation");
            }
        }

        mod from {
            mod mode {
                use crate::cli::{Mode, Workflow};

                #[test]
                fn converts_every_standalone_mode() {
                    assert_eq!(Workflow::from(Mode::Test), Workflow::Test);
                    assert_eq!(Workflow::from(Mode::Coverage), Workflow::Coverage);
                    assert_eq!(Workflow::from(Mode::Mutation), Workflow::Mutation);
                }
            }
        }
    }

    mod cli {
        mod effective_selector {
            use super::super::parse;

            #[test]
            fn uses_head_only_for_an_omitted_selection() {
                for flags in [
                    &[][..],
                    &["--coverage"][..],
                    &["--mutate"][..],
                    &["--coverage", "--mutate"][..],
                ] {
                    let cli = parse(flags).expect("a workflow needs no explicit selector");
                    assert_eq!(cli.effective_selector().as_deref(), Some("HEAD"));
                }
                assert_eq!(
                    parse(&["--function", "evidence::render"])
                        .expect("function-only selection must parse")
                        .effective_selector(),
                    None
                );
                assert_eq!(
                    parse(&["--all-functions"])
                        .expect("all-functions selection must parse")
                        .effective_selector(),
                    None
                );
            }
        }

        mod workflow {
            use super::super::parse;
            use crate::cli::Workflow;

            #[test]
            fn selects_each_closed_flag_state() {
                for (flags, expected) in [
                    (&[][..], Workflow::Test),
                    (&["--coverage"][..], Workflow::Coverage),
                    (&["--mutate"][..], Workflow::Mutation),
                    (&["--coverage", "--mutate"][..], Workflow::CoverageMutation),
                ] {
                    let mut arguments = flags.to_vec();
                    arguments.push("HEAD");
                    let cli = parse(&arguments).expect("each closed flag state must parse");
                    assert_eq!(cli.workflow(), expected);
                }
            }
        }
    }

    mod readme {
        const README: &str = include_str!("../README.md");

        fn block_between(start: &str, end: &str) -> &'static str {
            let (_before, after) = README
                .split_once(start)
                .expect("the README must retain the contract block start");
            let (block, _after) = after
                .split_once(end)
                .expect("the README must retain the contract block end");
            block
        }

        #[test]
        fn documents_exact_tool_identity_compatibility() {
            let expected = concat!(
                "Preflight retains each tool's complete normalized first-line identity. The\n",
                "planners compare those identities with the exact Stage 0 compatibility pins:\n\n",
                "| Boundary | Required compatibility |\n",
                "| --- | --- |\n",
                "| every plan | `cargo 1.98.1 (797e8a9bc 2026-08-05)`, `rustc ",
                "1.98.1 (48a229cea 2026-09-01)`, and `cargo-nextest ",
                "0.9.122 (14513ce84 2026-01-14)` identities |\n",
                "| coverage plan | normalized `cargo-llvm-cov 0.8.7`, `cargo ",
                "1.100.0-nightly (b2e9d5f9d 2026-09-02)`, and `rustc 1.100.0-nightly ",
                "(2e2b193f8 2026-09-02)` identities |\n",
                "| mutation plan | normalized `cargo-mutants 27.1.0` identity |\n",
                "| coverage report parser | `llvm.coverage.json.export` schema version ",
                "`3.1.0` |\n\n",
                "The comparison includes normalized build metadata, so another build with the\n",
                "same semantic version refuses. It does not compare irrelevant trailing lines or\n",
                "whitespace from `--version` output.\n",
            );

            let actual = block_between("```\n\n", "\n## Use");

            assert_eq!(actual, expected);
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "the exact published schema text is one snapshot assertion"
        )]
        fn documents_constructive_terminal_reports_after_planning() {
            let expected = concat!(
                "Standalone workflows emit JSONL schema version `13`. A combined planned run\n",
                "emits the existing V13 Coverage and Mutation phase documents, followed by one\n",
                "V14 `workflow_summary` with ordered phase status, phase-tagged terminal tasks,\n",
                "the workflow verdict, and cleanup state. When Mutation is skipped, its phase\n",
                "entry names the reason and has no fabricated Mutation run or task outcomes.\n",
                "A combined refusal before planning emits one V14 `invocation_failure` with\n",
                "`workflow: coverage-mutation` rather than a standalone mode.\n",
                "If Mutation setup refuses after Coverage passed, the document retains the V13\n",
                "Coverage phase, adds the source-authored Mutation refusal when available, and\n",
                "ends with a failed V14 workflow summary; no Mutation task is fabricated.\n",
                "The schema number,\n",
                "event names, field meanings, and exit-status table are compatibility surface.\n",
                "Consumers must inspect `schema_version` and reject versions they do not\n",
                "implement. Standalone V13 planned reports contain `task_observation` events\n",
                "followed by `run_summary`; a source-proven refusal before planning emits one\n",
                "`invocation_failure` event.\n\n",
                "Every planned V13 event retains V5's `cargo_execution_inputs`: independent\n",
                "non-secret fingerprints for the complete captured Cargo configuration graph,\n",
                "selected workspace lock state and bytes, and inherited child environment after\n",
                "the mandatory scrub policy. Those identities contribute to `run_id`. Raw\n",
                "configuration, lock, and environment values are not published.\n",
                "\n",
                "Once a plan exists, every planned task receives one terminal state and the\n",
                "invocation emits one current-schema task event per task in canonical order,\n",
                "followed by one canonical `run_summary`. A setup refusal that has no child\n",
                "observation uses `refused`; it does not fabricate empty output. A later report-\n",
                "collection refusal preserves the exact task outcomes already collected.\n\n",
                "Every V13 planned-task failure states what was checked and found, embeds its\n",
                "structured function identity and exact contract classes, retains the relevant\n",
                "exact tool table, and gives the next useful corrective action. If a child\n",
                "reached the process boundary, `command` retains its program and argument\n",
                "boundaries with state `attempted`; a refusal before that boundary records state\n",
                "`not-observed` instead of fabricating a command. The structured target includes\n",
                "the canonical function `name` and a closed `owner` object: free, inherent with\n",
                "`type_path`, or trait with `trait_path` and `type_path`. A V11 trait path\n",
                "retains every supported generic type-path argument.\n",
                "Nextest list observations remain attached through inventory parsing and exact\n",
                "selection comparison. Cargo-mutants execution observations likewise remain\n",
                "attached through outcome parsing and total accounting, so either post-child\n",
                "refusal is an observed failed task rather than an observation-free refusal.\n",
                "Completed Git children also remain attached through command, snapshot,\n",
                "resolution, normalization, and source-read projection; a source path is absent\n",
                "only after a successful exact-path tree listing proves absence. Completed\n",
                "cargo-mutants initial, global, and target listings retain their exact bounded\n",
                "artifact through exit, parse, and selection-projection refusals.\n\n",
                "Every planned V13 event also carries one normalized `selection` object. Its\n",
                "closed kind is `all-functions`, `change`, `functions`, or `changed-functions`.\n",
                "An all-functions selection contains separate `functions` and `exclusions`\n",
                "arrays with structured identities, dispositions, and exact exclusion reasons;\n",
                "it never fabricates caller queries. A Git selector\n",
                "retains its original spelling and normalized meaning, while every distinct\n",
                "function query retains its exact active current target and final `selected` or\n",
                "`outside-change` disposition. Query spelling does not change `run_id` after it\n",
                "resolves to the same structured target and disposition.\n\n",
                "The V13 summary retains V4's execution, postflight, cleanup, and termination\n",
                "independently. Execution or report collection can be refused while postflight\n",
                "still records stable or refused inputs; cleanup can be removed, retained, or\n",
                "unverified without erasing either earlier result. Combined failures remain\n",
                "siblings in the same terminal report. Indeterminate termination fails closed\n",
                "with internal status.\n",
                "\n",
                "An empty successful production selection emits only an explicit summary saying\n",
                "that no function verification ran. A source-proven refusal before a plan exists\n",
                "emits one schema-V13 `invocation_failure` instead: it has no fabricated run ID,\n",
                "task, outcome, or verdict. It names the exact pre-plan stage; when a child\n",
                "completed before a later refusal, it also retains the exact request and bounded\n",
                "child result. Metadata, workspace, compiler, exact-tool, and inventory\n",
                "projections all preserve that completed evidence. Current-directory and\n",
                "invocation-root creation failures emit the same taskless document with an empty\n",
                "retained-artifact set because no root existed. Its `selection` object preserves\n",
                "the bounded raw target request without claiming resolution. Its non-empty\n",
                "shapes use `all-functions`, `change`, `functions`, or `changed-functions`;\n",
                "the taskless-only `missing` kind records an invalid\n",
                "embedding request with neither operand. Command-line parsing rejects that\n",
                "shape before constructing a request and emits no partial JSONL document.\n",
                "\n",
                "Schema V11 retains every completed child that causally contributed to a later\n",
                "taskless refusal. An ordinary completed-child refusal carries a non-empty\n",
                "`children` array of exact request and bounded-result pairs in issue order; a\n",
                "Cargo configuration disagreement therefore keeps both the first target probe\n",
                "and the conflicting probe. A source-read projection after acquisition carries\n",
                "a non-empty `acquisitions` array. Each acquisition names its path and present-\n",
                "or-absent state and contains a non-empty `calls` array: present source has the\n",
                "successful exact-path `ls-tree` call followed by `cat-file`, while proven\n",
                "absence has only the successful listing. Unobserved seams never fabricate a\n",
                "call. Non-colliding V1 through V10 rendering remains byte-compatible. If two\n",
                "distinct current tasks project to one legacy identity, the complete legacy\n",
                "document is refused with a typed collision before any event is composed. V7\n",
                "through V10 project a supported generic trait owner to its base trait path,\n",
                "while V11 retains its ordered arguments in run identity, selection, task and\n",
                "target identity, failure detail, and contract prefixes. V1 through V9\n",
                "compatibility renderers project proven candidate absence onto the prior\n",
                "`passed` task with a blank observation and explicit empty mutation evidence.\n",
                "Schema V12 adds `binary-entrypoint` to the contract visibility vocabulary.\n",
                "A standard root binary `main` requires both unit and property process contracts\n",
                "from integration-test binaries with the same package and target name. Its\n",
                "parameter-free Rust signature does not remove the property-contract requirement.\n",
                "V1 through V11 refuse reports containing such targets before emitting events.\n",
                "\n",
                "Schema V13 adds exhaustive current-function selection and exclusion evidence\n",
                "without changing any V1-through-V12 compatibility rendering.\n",
                "\n",
                "Production standalone runs emit V13; combined runs end with V14. Consumers\n",
                "must reject every version they do not implement.\n",
                "\n",
                "Every non-colliding schema-sensitive identity, task, and contract-scope set is\n",
                "canonically ordered after that projection. Legacy run IDs and task arrays\n",
                "therefore retain their published order even when V11 generic arguments would\n",
                "sort the source targets differently. A colliding projection is never silently\n",
                "deduplicated. The `selection.queries` array continues to retain caller-query\n",
                "order.\n",
            );

            let actual = block_between(
                "go to standard error.\n\n",
                "\nDuring an active CLI invocation",
            );

            assert_eq!(actual, expected);
        }

        #[test]
        fn separates_skipped_constructs_from_discovery_refusals() {
            let expected = (
                concat!(
                    "Syntactically valid unsupported, inactive, and other non-targeting Rust\n",
                    "constructs are skipped silently by default. `--verbose` reports those skip\n",
                    "diagnostics without turning the constructs into targets or failures.\n\n",
                ),
                concat!(
                    "| 5 | `discovery` | source read, parse, or range failure; ambiguity; ",
                    "or unsafe historical mapping |",
                ),
            );

            let actual = (
                block_between("invent a direct private-test surface.\n\n", "### Test"),
                block_between(
                    concat!(
                        "| 4 | `selector` | invalid, empty, or unsupported selector or ",
                        "function-query syntax |\n",
                    ),
                    "\n| 6 | `contract` |",
                ),
            );

            assert_eq!(actual, expected);
        }

        #[test]
        #[expect(
            clippy::too_many_lines,
            reason = "the exact published artifact text is one snapshot assertion"
        )]
        fn limits_descriptor_confinement_to_descriptor_backed_artifacts() {
            let expected_artifacts = concat!(
                "Each invocation owns one unique mode-0700 temporary root outside the repository;\n",
                "task outputs are descendants of that root. Descriptor-backed mutation and\n",
                "configured Git process artifacts use no-follow, descriptor-relative creation,\n",
                "opening, and revalidation. Their artifact files are mode 0600, and diagnostic\n",
                "pathnames never authorize a reopen or read.\n\n",
                "Before any Cargo-aware discovery or verification child runs, the command\n",
                "captures the complete inherited child environment after removing variables\n",
                "that could redirect repository or build outputs. It derives Cargo home from\n",
                "that same capture, checks the exact Cargo build identity, and uses that Cargo\n",
                "to select a workspace\n",
                "inside the Git repository with `cargo locate-project --workspace`. It records\n",
                "that workspace relative to the repository and captures the selected workspace's\n",
                "`Cargo.lock` as present bytes or explicit absence. A present lockfile is copied\n",
                "mode 0600 into the invocation root without regeneration; the following metadata\n",
                "probe and every dependency-resolving child validate it with `--locked`. An\n",
                "absent lockfile is generated only in that root. Metadata, inventory, tool\n",
                "probes, test, coverage, and mutation\n",
                "children all run from the selected workspace and share that one lockfile\n",
                "through `CARGO_RESOLVER_LOCKFILE_PATH`. Every dependency-resolving command\n",
                "after preparation also carries `--locked`, directly or as its driver-specific\n",
                "Cargo argument. Inventory and every verification task also select the captured\n",
                "host target and `test` profile explicitly. Inventory selects each package\n",
                "owning a selected function with `--package`; unrelated workspace members are\n",
                "not compiled for discovery. Default test and coverage tasks select their exact\n",
                "owning package too. Coverage forwards the profile to nextest as\n",
                "`--cargo-profile test`; it does not use nextest's distinct `--profile`\n",
                "configuration selector. Package scoping preserves every selected contract and\n",
                "the default adapter's exact list/run round-trip.\n",
                "The mutation adapter disables\n",
                "cargo-mutants configuration and forwards the target and lock options through\n",
                "its Cargo-argument interface. Initial and global mutation listings pass\n",
                "`--workspace`; target relistings and executions pass the exact owning\n",
                "`--package`. Discovery asks Cargo to drive rustc for every\n",
                "production target under those same axes and uses the compiler-visible cfg and\n",
                "feature set, except that the test profile's `cfg(test)` atom is removed before\n",
                "production discovery so test-only helpers remain non-targeting; targets in one\n",
                "package must agree. Every nextest use receives an\n",
                "invocation-owned configuration and store, so repository or user nextest\n",
                "settings cannot change the contract or create `target/nextest`. Coverage also\n",
                "disables cargo-llvm-cov's added `coverage` cfgs. Postflight rechecks the\n",
                "selected workspace's lockfile, every captured Cargo configuration source, and\n",
                "the scrubbed inherited environment, so the command neither creates nor\n",
                "silently updates the repository lockfile or continues after an ambient\n",
                "execution input changes.\n\n",
                "Successful pristine inventories may seed an owner-only dependency cache\n",
                "under the operating system's temporary directory. Cache keys separate the\n",
                "canonical workspace path, captured Cargo configuration, inherited build\n",
                "environment, lockfile, toolchain, target, profile, and features. Only dependencies\n",
                "under Cargo's registry source and Git checkout roots are treated as immutable\n",
                "and eligible. Workspace units,\n",
                "mutable path dependencies, procedural macros and their dependent units, and\n",
                "artifacts with captured target paths are rebuilt in each private target;\n",
                "packages with build scripts and their dependent units are also rebuilt.\n",
                "Incremental state, test results, generated outputs, and coverage profiles are\n",
                "excluded. The immutable source roots come from the captured Cargo home.\n",
                "Cargo still checks each retained unit's fingerprint, and all selected contracts\n",
                "still execute. Source bytes under the immutable roots are trusted and not\n",
                "rechecked: editing registry or Git sources there can leave cached units stale.\n",
                "Unsupported depinfo names, including spaces, backslashes, colons, embedded\n",
                "newlines, or other whitespace, cause a seed refusal or rebuild the affected\n",
                "unit. Seed build paths must exclude these bytes so rustc's raw rule targets\n",
                "cannot hide sources behind forged lines.\n",
                "Cache admission, restoration, and publication misses leave\n",
                "verification to a cold build without changing terminal diagnostics. Copies\n",
                "publish transactionally into an absent\n",
                "destination; preparation preserves and refuses an existing destination. Default\n",
                "tasks require a fresh target before running any child.\n",
                "\n",
                "Copies use independent files: macOS can share their storage through copy-on-write,\n",
                "while other supported systems copy bytes. Completion manifests reject partially\n",
                "reaped seeds by checking artifact presence and sizes. Empty seeds are refused.\n",
                "Restoration holds a shared publication lock, and control-file reads are bounded\n",
                "to 8 MiB. Oversized inputs fall back to cold builds.\n",
                "Publication uses a nonblocking lock and refuses new snapshots once\n",
                "the private root contains eight retained directories or the resulting retained\n",
                "bytes would exceed 2 GiB. Older and incomplete entries count toward these bounds;\n",
                "the cache performs no eviction. The eight-directory bound is shared across all\n",
                "workspaces and environments for this user. Each distinct workspace path or\n",
                "captured environment produces a separate key and can consume another directory.\n",
                "The directory bound is checked before copying;\n",
                "the byte bound is also checked after copying the candidate. A damaged snapshot\n",
                "for the same key can be replaced within the projected bounds. Temporary\n",
                "publication staging is additional disk usage.\n",
                "Links and special files in retained snapshots block publication until removed.\n",
                "The cache directory is `<tmp>/rust-test-isolator-build-cache-<uid>`.\n",
                "With RTI invocations stopped, deleting that directory safely resets the cache;\n",
                "the next invocation builds cold. Changing shell environment values can produce\n",
                "new keys and exhaust the directory bound even when dependencies are unchanged.\n",
                "Manifest changes can also leave a valid snapshot whose units Cargo no longer\n",
                "uses; reset the cache to publish the current units.\n",
                "Mutation targets remain fresh within their descriptor-confined artifact parents.\n",
                "Coverage and mutation preflight can reuse stable inventory dependencies.\n",
                "Coverage builds retain their normal cold targets and profile cleaning. The\n",
                "pinned nightly's nested build-output layout has not qualified for reuse, and\n",
                "compiler pins remain unchanged.\n",
                "\n",
                "Coverage has a separate pathname boundary: its adapter creates target and report\n",
                "directories by pathname and reads the JSON export from the reported path after the\n",
                "child succeeds. Coverage task roots are disjoint, but the current implementation\n",
                "does not claim descriptor authority or no-follow reopening for them. Unrelated\n",
                "same-UID actors must remain quiescent from coverage directory preparation through\n",
                "export reading.\n\n",
                "Ordinary completion and every primary refusal make one explicit cleanup attempt\n",
                "before terminal rendering.\n",
            );
            let expected_trust = concat!(
                "The command is not a sandbox. Cargo, Git, and the external verification tools\n",
                "compile, execute, and inspect repository content with the invoking user's\n",
                "authority, just as the equivalent selected commands would. Repository content\n",
                "is never interpolated through an extra shell. Evidence records each logical\n",
                "program and ordered argument boundary, its exact reported version identity, and\n",
                "the inherited-environment fingerprint that resolves it; it does not claim a\n",
                "separately resolved executable pathname or file digest. Descriptor confinement\n",
                "for mutation and Git artifacts proves opened object identity, not protection from\n",
                "continuously racing unrelated same-UID namespace or content actors. Those actors\n",
                "must remain quiescent while descriptor authority is established and through\n",
                "immediate consumption of a retained reader.\n",
            );

            let actual_artifacts = block_between(
                "## Artifacts, Cleanup, and Trust\n\n",
                "\nSuccessful cleanup",
            );
            let actual_trust = block_between(
                "typed causes without retrying cleanup or fabricating a task observation.\n\n",
                "\n## Project Documents",
            );

            assert_eq!(
                (actual_artifacts, actual_trust),
                (expected_artifacts, expected_trust)
            );
        }
    }

    /// Parses argv through the real clap surface.
    fn parse(arguments: &[&str]) -> Result<Cli, clap::Error> {
        let mut argv = vec!["rust-test-isolator"];
        argv.extend_from_slice(arguments);
        Cli::try_parse_from(argv)
    }

    mod try_parse_from {
        use super::super::Cli;
        use super::parse;
        use crate::model::selection::{MAX_FUNCTION_QUERIES, MAX_FUNCTION_QUERY_BYTES};
        use clap::Parser as _;
        use clap::error::ErrorKind;
        use core::num::NonZeroUsize;

        fn function_arguments(values: &[String]) -> Vec<String> {
            let mut arguments = vec!["rust-test-isolator".to_owned()];
            for value in values {
                arguments.push("--function".to_owned());
                arguments.push(value.clone());
            }
            arguments
        }

        #[test]
        fn accepts_a_bare_selector_with_default_flags() {
            let cli = parse(&["HEAD"]).expect("a bare selector must parse");
            assert_eq!(cli.selector.as_deref(), Some("HEAD"));
            assert!(cli.functions.is_empty());
            assert!(!cli.all_functions);
            assert!(!cli.coverage);
            assert!(!cli.mutate);
            assert!(!cli.fail_fast);
            assert!(!cli.verbose);
            assert_eq!(cli.jobs, None);
        }

        #[test]
        fn accepts_exhaustive_current_selection() {
            let cli = parse(&["--all-functions", "--jobs", "2", "--fail-fast"])
                .expect("exhaustive selection must parse");

            assert!(cli.all_functions);
            assert_eq!(cli.selector, None);
            assert!(cli.functions.is_empty());
            assert_eq!(cli.jobs, NonZeroUsize::new(2));
            assert!(cli.fail_fast);
        }

        #[test]
        fn refuses_to_narrow_exhaustive_selection() {
            for arguments in [
                &["--all-functions", "HEAD"][..],
                &["--all-functions", "--function", "evidence::render"][..],
            ] {
                let error = parse(arguments).expect_err("exhaustive selection must not narrow");
                assert_eq!(error.kind(), ErrorKind::ArgumentConflict);
            }
        }

        #[test]
        fn preserves_a_range_selector_verbatim() {
            let cli = parse(&["main..HEAD"]).expect("a range selector must parse");
            assert_eq!(cli.selector.as_deref(), Some("main..HEAD"));
        }

        #[test]
        fn accepts_repeatable_function_queries_without_a_selector() {
            let cli = parse(&[
                "--coverage",
                "--function",
                "evidence::render",
                "--function",
                "pipeline::run",
            ])
            .expect("function-only selection must parse");

            assert_eq!(cli.selector, None);
            assert_eq!(cli.functions, ["evidence::render", "pipeline::run"]);
        }

        #[test]
        fn accepts_the_exact_raw_query_count_and_total_byte_ceilings() {
            let query = "a".repeat(256);
            let values = vec![query; MAX_FUNCTION_QUERIES];
            let arguments = function_arguments(&values);

            let cli = Cli::try_parse_from(arguments)
                .expect("the exact raw query count and total-byte ceilings must parse");

            assert_eq!(cli.functions, values);
        }

        #[test]
        fn refuses_the_first_query_above_the_per_query_byte_ceiling() {
            let values = vec!["a".repeat(MAX_FUNCTION_QUERY_BYTES + 1)];
            let arguments = function_arguments(&values);

            let error = Cli::try_parse_from(arguments)
                .expect_err("the first query above the byte ceiling must refuse");

            assert_eq!(error.kind(), ErrorKind::ValueValidation);
        }

        #[test]
        fn refuses_the_first_query_above_the_count_ceiling() {
            let values = vec!["a".to_owned(); MAX_FUNCTION_QUERIES + 1];
            let arguments = function_arguments(&values);

            let error = Cli::try_parse_from(arguments)
                .expect_err("the first query above the count ceiling must refuse");

            assert_eq!(error.kind(), ErrorKind::ValueValidation);
        }

        #[test]
        fn refuses_the_first_byte_above_the_total_query_ceiling() {
            let mut values = vec!["a".repeat(256); 255];
            values.push("a".repeat(257));
            let arguments = function_arguments(&values);

            let error = Cli::try_parse_from(arguments)
                .expect_err("the first aggregate byte above the ceiling must refuse");

            assert_eq!(error.kind(), ErrorKind::ValueValidation);
        }

        #[test]
        fn composes_function_queries_with_a_selector_on_either_side_of_a_delimiter() {
            let before = parse(&[
                "--coverage",
                "--function",
                "evidence::render",
                "HEAD^..HEAD",
            ])
            .expect("combined selection must parse");
            let after = parse(&[
                "--coverage",
                "--function",
                "evidence::render",
                "--",
                "HEAD^..HEAD",
            ])
            .expect("the positional delimiter must be semantically invisible");

            assert_eq!(before.selector, after.selector);
            assert_eq!(before.functions, after.functions);
            assert_eq!(before.selector.as_deref(), Some("HEAD^..HEAD"));
            assert_eq!(before.functions, ["evidence::render"]);
        }

        #[test]
        fn accepts_jobs_and_fail_fast() {
            let cli = parse(&["--jobs", "2", "--fail-fast", "HEAD"]).expect("the flags must parse");
            assert_eq!(cli.jobs, NonZeroUsize::new(2));
            assert!(cli.fail_fast);
        }

        #[test]
        fn accepts_verbose_diagnostics() {
            let cli = parse(&["--verbose", "HEAD"]).expect("the flag must parse");
            assert!(cli.verbose);
        }

        #[test]
        fn defaults_each_workflow_to_head_without_an_explicit_selection() {
            for flags in [
                &[][..],
                &["--coverage"][..],
                &["--mutate"][..],
                &["--coverage", "--mutate"][..],
            ] {
                let implicit = parse(flags).expect("a missing selection must parse");
                let mut explicit_arguments = flags.to_vec();
                explicit_arguments.push("HEAD");
                let explicit = parse(&explicit_arguments).expect("an explicit HEAD must parse");

                assert_eq!(implicit.effective_selector(), explicit.effective_selector());
                assert_eq!(implicit.workflow(), explicit.workflow());
            }
        }

        #[test]
        fn preserves_explicit_function_and_all_functions_selection() {
            let range = parse(&["main..HEAD"]).expect("a range must parse");
            let functions = parse(&["--function", "evidence::render"])
                .expect("a function-only selection must parse");
            let all = parse(&["--all-functions"]).expect("all-functions selection must parse");

            assert_eq!(range.effective_selector().as_deref(), Some("main..HEAD"));
            assert_eq!(functions.effective_selector(), None);
            assert_eq!(all.effective_selector(), None);
        }

        #[test]
        fn accepts_coverage_with_mutate_and_one_selector() {
            let cli = parse(&["--coverage", "--mutate", "HEAD"])
                .expect("the combined workflow must parse");
            assert_eq!(cli.selector.as_deref(), Some("HEAD"));
            assert!(cli.coverage);
            assert!(cli.mutate);
        }

        #[test]
        fn refuses_zero_jobs() {
            let error = parse(&["--jobs", "0", "HEAD"]).expect_err("zero jobs must refuse");
            assert_eq!(error.kind(), ErrorKind::ValueValidation);
        }

        #[test]
        fn renders_help() {
            let error = parse(&["--help"]).expect_err("help is delivered as a typed clap error");
            let rendered = error.to_string();
            let expected = concat!(
                "The raw command surface clap collects\n\n",
                "Usage: rust-test-isolator [OPTIONS] [SELECTOR]\n\n",
                "Arguments:\n",
                "  [SELECTOR]  An optional change selector: `HEAD`, `<start>..<end>`, or ",
                "`<start>..`. Defaults to `HEAD` without another selection. Selector meaning ",
                "belongs to the Git adapter, not the shell\n\n",
                "Options:\n",
                "      --all-functions        Select every supported production function active in ",
                "the current checkout\n",
                "      --coverage             Run each applicable test class in a separate isolated coverage ",
                "task and require zero uncovered target functions, lines, regions, and branches. Combine with ",
                "`--mutate` to gate mutation behind successful coverage\n",
                "      --mutate               Run target-scoped mutation testing in separate ",
                "applicable-class tasks. Combine with `--coverage` to run it only after coverage passes\n",
                "      --jobs <N>             Maximum concurrent verification tasks; defaults to the ",
                "platform's available CPU count\n",
                "      --fail-fast            Cancel outstanding tasks after the first failing task\n",
                "      --verbose              render deterministic skipped-construct diagnostics to ",
                "standard error\n",
                "      --function <FUNCTION>  One exact current-function projection. Repeat to ",
                "select more than one function; combine with `SELECTOR` to intersect both target sets\n",
                "  -h, --help                 Print help\n",
            );

            assert_eq!(
                (error.kind(), rendered.as_str()),
                (ErrorKind::DisplayHelp, expected)
            );
        }
    }

    mod mode {
        use super::super::Workflow;
        use super::parse;

        mod name {
            use crate::cli::Mode;

            #[test]
            fn every_mode_carries_its_stable_lowercase_name() {
                let expected = [
                    (Mode::Test, "test"),
                    (Mode::Coverage, "coverage"),
                    (Mode::Mutation, "mutation"),
                ];
                for (mode, name) in expected {
                    assert_eq!(mode.name(), name, "name mismatch for {mode:?}");
                }
            }
        }

        #[test]
        fn defaults_to_test() {
            let cli = parse(&["HEAD"]).expect("the flags must parse");
            assert_eq!(cli.workflow(), Workflow::Test);
        }

        #[test]
        fn selects_coverage() {
            let cli = parse(&["--coverage", "HEAD"]).expect("the flags must parse");
            assert_eq!(cli.workflow(), Workflow::Coverage);
        }

        #[test]
        fn selects_mutation() {
            let cli = parse(&["--mutate", "HEAD"]).expect("the flags must parse");
            assert_eq!(cli.workflow(), Workflow::Mutation);
        }

        #[test]
        fn selects_coverage_then_mutation() {
            let cli = parse(&["--coverage", "--mutate", "HEAD"]).expect("the flags must parse");
            assert_eq!(cli.workflow(), Workflow::CoverageMutation);
        }
    }

    mod name {
        use super::super::Workflow;

        #[test]
        fn every_workflow_carries_its_stable_lowercase_name() {
            let expected = [
                (Workflow::Test, "test"),
                (Workflow::Coverage, "coverage"),
                (Workflow::Mutation, "mutation"),
                (Workflow::CoverageMutation, "coverage-mutation"),
            ];
            for (workflow, name) in expected {
                assert_eq!(workflow.name(), name, "name mismatch for {workflow:?}");
            }
        }
    }
}
