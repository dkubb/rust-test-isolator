//! Member package hidden by the workspace root's default-member set.

/// Returns the fixture's stable witness value.
pub const fn witness() -> u8 {
    1
}

#[cfg(test)]
mod tests {
    mod witness {
        #[test]
        fn returns_one() {
            assert_eq!(crate::witness(), 1);
        }
    }
}
