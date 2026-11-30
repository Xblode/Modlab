//! Tauri commands, split out of the shell root. `generate_handler!` stays in `lib.rs`.
pub(crate) mod assistant;
pub(crate) mod browser;
pub(crate) mod data_move;
pub(crate) mod downloads;
pub(crate) mod free_space;
pub(crate) mod instance_move;
pub(crate) mod launch;
pub(crate) mod loadouts;
pub(crate) mod mc_loader;
pub(crate) mod mods;
pub(crate) mod msa;
pub(crate) mod paths;
pub(crate) mod redownload;
pub(crate) mod settings;
pub(crate) mod shell;
pub(crate) mod trash;
