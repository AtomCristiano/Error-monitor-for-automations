//! Win32 helpers for automon: machine lock, process inspection and closing,
//! Job Object runner with captured output, Running Object Table and
//! Credential Manager access.
//!
//! This crate is Windows-only and does not depend on `automon-core`.

#![cfg(windows)]
#![warn(missing_docs)]

pub mod credential;
pub mod lock;
pub mod procs;
pub mod rot;
pub mod runner;
