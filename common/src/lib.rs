//! Shared messages and RPC transport for weasel-rs.

pub mod about;
#[cfg(windows)]
mod bindings;
pub mod command_menu;
#[cfg(windows)]
pub mod comrt;
pub mod data_frame;
pub mod deploy_protocol;
pub mod input;
pub mod logging;
pub mod message;
#[cfg(windows)]
pub mod pipe;
#[cfg(windows)]
pub mod process;
pub mod rime_task;
pub mod rpc;
#[cfg(windows)]
pub mod service_owner;
pub mod settings;
#[cfg(windows)]
pub mod task_dialog;
#[cfg(feature = "wasm-metadata")]
pub mod wasm_metadata;
pub mod windows_security;
