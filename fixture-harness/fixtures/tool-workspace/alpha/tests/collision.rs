//! Integration binary deliberately duplicating a library test name.

mod tests {
    mod describe {
        #[test]
        fn one_is_small() {
            assert_eq!(alpha::describe(1), "small");
        }
    }
}
