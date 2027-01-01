//! Interactive full-screen `flyco` TUI (`ratatui` + `crossterm`).
//!
//! Provides a dedicated terminal interface for cloud sessions across all four
//! harnesses (Claude Code, Codex, Devin, Antigravity), live session switching
//! (`/sessions`), inactive session resuming (`/resume`), model/harness
//! switching (`/model`, `/provider`), and unified same-harness native local
//! session resume (`/resume-codex`, `/resume-claude`, `/resume-agy`,
//! `/resume-devin`).

pub mod app;
mod browser;
pub mod cloud;
pub mod commands;
pub mod input;
pub mod link;
pub mod may;
mod may_access;
mod may_automation;
mod may_bots;
mod may_connections;
mod may_diagnostics;
mod may_library;
mod may_peers;
pub mod may_profiles;
pub mod may_questions;
mod may_rules;
mod may_secrets;
mod may_settings;
mod may_ssh;
pub mod may_timeline;
pub mod may_turns;
pub mod may_work;
mod may_workspace;
mod mcp_registry;
pub mod picker;
pub mod render;
mod screen;
pub mod transcript;

pub use app::{LaunchOptions, StartPicker, run};
