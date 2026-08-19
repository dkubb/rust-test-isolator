//! Exact-source integration tests for the binary-private signal adapter.

#![forbid(unsafe_code)]

use clap as _;
use fixture_harness as _;
use proc_macro2 as _;
use proptest as _;
#[cfg(unix)]
use rustix as _;
use serde as _;
use serde_json as _;
use syn as _;
use tempfile as _;
use toml as _;

#[path = "../src/bin/rust-test-isolator/interrupt.rs"]
mod interrupt;
