fn command(argument: Option<&str>) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_process-contract"));
    command.args(argument);
    command
}

mod tests {
    mod main {
        #[test]
        fn accepts_the_named_argument() {
            let output = super::super::command(Some("accept"))
                .output()
                .expect("spawn the Cargo-built binary");

            assert_eq!(output.status.code(), Some(0));
            assert_eq!(output.stdout, b"accepted\n");
            assert_eq!(output.stderr, b"");
        }

        #[test]
        fn refuses_an_unknown_argument() {
            let output = super::super::command(Some("reject"))
                .output()
                .expect("spawn the Cargo-built binary");

            assert_eq!(output.status.code(), Some(7));
            assert_eq!(output.stdout, b"");
            assert_eq!(output.stderr, b"refused\n");
        }

        #[test]
        fn refuses_a_missing_argument() {
            let output = super::super::command(None)
                .output()
                .expect("spawn the Cargo-built binary");

            assert_eq!(output.status.code(), Some(7));
            assert_eq!(output.stdout, b"");
            assert_eq!(output.stderr, b"refused\n");
        }
    }
}

mod proptests {
    mod main {
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn observes_generated_arguments(
                accepted in any::<bool>(),
                suffix in "[a-z]{0,8}",
            ) {
                let argument = if accepted {
                    "accept".to_owned()
                } else {
                    format!("reject_{suffix}")
                };
                let output = super::super::command(Some(&argument))
                    .output()
                    .expect("spawn the Cargo-built binary");

                prop_assert_eq!(output.status.code(), Some(if accepted { 0 } else { 7 }));
                prop_assert_eq!(output.stdout, if accepted { b"accepted\n".as_slice() } else { b"".as_slice() });
                prop_assert_eq!(output.stderr, if accepted { b"".as_slice() } else { b"refused\n".as_slice() });
            }
        }
    }
}
