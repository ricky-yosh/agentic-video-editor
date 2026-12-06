//! AVE project data and local JSON-RPC client.

#![forbid(unsafe_code)]

pub mod jobs;
/// Editing state, project storage, and timeline data.
#[path = "project.rs"]
pub mod model;
pub mod recent;
mod render;
pub mod rpc;
pub mod session;
pub mod settings;
pub mod title;
mod title_image;
pub mod transition;
