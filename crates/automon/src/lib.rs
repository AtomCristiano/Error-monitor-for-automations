//! automon: automation launcher, monitor and debug runner.
//!
//! The binary (`src/main.rs`) runs the CLI when arguments are given and the
//! window otherwise. The run engine is shared by both and lives in
//! [`engine`]; machine-wide side effects go through [`engine::System`] so
//! tests can replace them.

pub mod cli;
pub mod engine;
pub mod gui;
pub mod sys;
