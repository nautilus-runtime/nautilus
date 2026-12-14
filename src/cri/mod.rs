pub mod image_service;
mod list_stream;
pub mod runtime_service;
pub mod streaming;
mod transfer;
pub mod version;

pub use image_service::NautilusImageService;
pub use runtime_service::NautilusRuntimeService;

pub const AGENT_ANNOTATION: &str = "nautilus.ctl/agent-v1";
pub const STANDALONE_METADATA: &str = "nautilus-standalone";
pub const AUTO_REMOVE_ANNOTATION: &str = "nautilus.ctl/auto-remove";
