//! Crowmark: a board of cards per project, and Claude Code in Docker
//! sandboxes. A card moved to todo gets its own worktree and a read-only plan;
//! you approve the exact plan; the build runs (manual, assisted or auto), is
//! checked and reviewed, and you push the branch.

pub mod admission;
pub mod api;
pub mod app;
pub mod attach;
pub mod auth;
pub mod auto;
pub mod blocks;
pub mod board;
pub mod build;
pub mod config;
pub mod import;
pub mod journal;
pub mod master;
pub mod private;
pub mod model;
pub mod opener;
pub mod projects;
pub mod rules;
pub mod runner;
pub mod secrets;
pub mod server;
pub mod service;
pub mod slot;
pub mod state;
pub mod term;
pub mod usage;
pub mod workspaces;

/// Build modes the approval gate accepts.
pub const BUILD_MODES: &[&str] = &["manual", "assisted", "auto"];
