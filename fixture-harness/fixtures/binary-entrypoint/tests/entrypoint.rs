fn observe(argument: Option<&str>) {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_process-contract"))
        .args(argument)
        .output()
        .expect("spawn the Cargo-built binary");
    let accepted = argument == Some("accept");
    assert_eq!(output.status.code(), Some(if accepted { 0 } else { 7 }));
    assert_eq!(
        output.stdout,
        if accepted {
            b"accepted\n".as_slice()
        } else {
            b""
        }
    );
    assert_eq!(
        output.stderr,
        if accepted {
            b"".as_slice()
        } else {
            b"refused\n"
        }
    );
}
mod tests {
    mod main {
        #[test]
        fn observes_process() {
            for argument in [Some("accept"), Some("reject"), None] {
                super::super::observe(argument);
            }
        }
    }
}
mod proptests {
    mod main {
        use proptest::prelude::*;
        proptest! {
            #[test]
            fn observes_generated_arguments(suffix in "[a-z]{0,8}") {
                super::super::observe(Some("accept"));
                super::super::observe(Some(&format!("reject_{suffix}")));
            }
        }
    }
}
