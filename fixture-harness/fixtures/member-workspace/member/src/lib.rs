//! Member package hidden by the workspace root's default-member set.

/// Returns the fixture's stable witness value.
pub const fn witness() -> u8 {
    1
}

/// A public iterator-returning method for which cargo-mutants 27.1.0
/// generates no mutation candidate.
pub struct Store<T> {
    values: Vec<T>,
}

impl<T> Store<T> {
    /// Enumerates every stored value without adding an artificial branch.
    pub fn values(&self) -> impl ExactSizeIterator<Item = &T> {
        self.values.iter()
    }
}

#[cfg(test)]
mod tests {
    mod values {
        #[test]
        fn enumerates_every_stored_value() {
            let store = crate::Store { values: vec![1, 2] };
            assert_eq!(store.values().copied().collect::<Vec<_>>(), [1, 2]);
        }
    }

    mod witness {
        #[test]
        fn returns_one() {
            assert_eq!(crate::witness(), 1);
        }
    }
}
