//! Ядро gydm: модель, дерево с галочками, движок скачивания, очередь, хранение.

pub mod engine;
pub mod error;
pub mod fmt;
pub mod http;
pub mod model;
pub mod names;
pub mod provider;
pub mod settings;
pub mod store;
pub mod system;
pub mod tree;
pub mod update;

pub use error::{Error, Result};
pub use model::*;
pub use provider::{AuthSource, Ctx, Provider, Request};
