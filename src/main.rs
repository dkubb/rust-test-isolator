//! Check changed Rust functions by applying one mutation at a time.

#![expect(
    clippy::question_mark_used,
    reason = "report subprocess and I/O failures to the caller"
)]
#![expect(
    clippy::single_call_fn,
    reason = "keep argument dispatch separate from result formatting"
)]

mod cli;

use rust_test_isolator::{checkout, discovery, driver, execution, foundation};
use std::{env, ffi::OsString, io, process::ExitCode};

use {
    ctrlc as _, notify as _, proc_macro2 as _, quote as _, rustix as _, serde as _, syn as _,
    tempfile as _, thiserror as _, toml as _, verin as _, verus_syn as _, vstd as _,
};

/// Select the invoking process's role, then preserve its status for the shell.
fn main() -> cli::Invocation {
    use rust_test_isolator::nominal;
    use std::path::Path;

    if let Some(bundle) = env::var_os("RTI_NOMINAL_VERUS_EXPANSION") {
        return cli::Invocation(
            nominal::expand_verus(Path::new(&bundle), env::args_os().skip(1)).map_err(Into::into),
        );
    }
    if env::var_os("RTI_VERUS_CARGO_PROXY").is_some() {
        return cli::Invocation(
            execution::verus_cargo_proxy(env::args_os().skip(1)).map_err(Into::into),
        );
    }
    let arguments = env::args_os()
        .skip(1)
        .map(OsString::into_string)
        .collect::<Result<Vec<_>, _>>();
    let Ok(args) = arguments else {
        return cli::Invocation(Err(anyhow::anyhow!("RTI arguments must be valid UTF-8")));
    };
    if let Some(outcome) = checkout::lifecycle_callback(
        env::var_os(checkout::LIFECYCLE_SOCKET),
        args.iter().cloned(),
    ) {
        return cli::Invocation(outcome.map(|()| ExitCode::SUCCESS).map_err(Into::into));
    }
    cli::Invocation(cli::invoke(
        &args,
        &mut io::stdout(),
        |request, options| {
            let root = if options.mutate {
                discovery::preflight()
                    .map_err(|err| format!("{:#}", anyhow::Error::from(err)))
                    .and_then(|_| {
                        checkout::root().map_err(|err| format!("{:#}", anyhow::Error::from(err)))
                    })
            } else {
                checkout::root().map_err(|err| format!("{:#}", anyhow::Error::from(err)))
            };
            driver::verify_with_options(
                request,
                options,
                root,
                &driver::Verification {
                    inventory: discovery::inventory,
                    foundation: |source, project| {
                        foundation::verify_with(source.root(), Some(project), |cmd| {
                            source
                                .run(cmd, &[])
                                .map_err(foundation::FoundationError::runner)
                        })
                    },
                    evaluate: execution::run,
                },
            )
        },
        |dir, phase, key| execution::oracle(dir, phase, key).map_err(Into::into),
        || Ok(nominal::capture(&checkout::root()?)?.into_inner()),
    ))
}
