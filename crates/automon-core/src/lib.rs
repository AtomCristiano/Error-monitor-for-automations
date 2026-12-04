//! Core logic of automon: settings, mode rules, automation discovery, path
//! templates, sandbox sync, workbook relinking, result classification, event
//! log, CSV fallback and the monitor API client. No Win32 FFI lives here.

pub mod api;
pub mod automations;
pub mod events;
pub mod mode;
pub mod pathconfig;
pub mod relink;
pub mod result;
pub mod runctl;
pub mod sandbox;
pub mod settings;

mod fsutil;
mod winpath;

pub use automations::{Automation, Category};
pub use mode::Mode;
pub use result::{LocalResult, RunStatus};
pub use settings::{ResolvedSettings, Settings};
