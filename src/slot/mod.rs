//! Crows and their sandboxes: crow.toml, Docker sandboxes (sbx), clones and
//! worktrees, hooks, secrets, and headless Claude runs. (Grew out of the
//! `slot` tool, hence the module's name; Crowmark never runs that tool, and
//! only reads its folders when importing one.)

pub mod config;
pub mod env;
pub mod git;
pub mod headless;
pub mod hooks;
pub mod ops;
pub mod paths;
pub mod sbx;
pub mod sessions;
pub mod trust;
pub mod ui;
