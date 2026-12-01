//! Assistant mail capabilities, model protocol and Web execution loop.
#[path = "../../../src-tauri/src/agent"]
mod shared {
    pub mod capabilities;
    pub mod llm;
    pub mod mail_search;
}
pub use shared::{capabilities, llm, mail_search};
pub mod chat;
