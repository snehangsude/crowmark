//! Slots and sandboxes, from the `slot` tool: sandbox.toml, Docker sandboxes
//! (sbx), clones and worktrees, hooks, secrets, and headless Claude runs.
//! Crowmark reads an existing slot layout as is.

pub mod config;
pub mod env;
pub mod git;
pub mod headless;
pub mod hooks;
pub mod ops;
pub mod paths;
pub mod sbx;
pub mod ui;
