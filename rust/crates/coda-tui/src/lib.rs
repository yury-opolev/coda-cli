//! Coda terminal user interface.

pub mod api;
pub mod app;
pub mod appearance;
pub mod branding;
pub mod browsers;
pub mod cli;
pub mod commands;
pub mod composer;
pub mod config;
pub mod coverage;
pub mod detail;
pub mod diagnostics;
pub mod exit;
pub mod hint;
pub mod input;
pub mod keymap;
pub mod lifecycle;
pub mod local;
pub mod render;
pub use render::draw;
pub mod overlay;
pub mod pin;
pub mod preflight;
pub mod progress;
pub mod remote;
pub mod selection;
pub mod setup;
pub mod startup;
pub mod state;
pub mod surface;
pub mod terminal;
pub mod timeline;
pub mod transcript;
pub mod viewport;
pub mod widgets;

#[cfg(test)]
coda_test_home::guard!();
