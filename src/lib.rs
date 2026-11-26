use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tree_sitter::Tree;

mod javascript;
mod native;
mod python;
mod query;
mod repository;
mod source;

pub mod impact;
pub mod mcp;
pub mod server;

pub use repository::Repository;

#[derive(Clone)]
pub struct SourceFile {
    pub text: Arc<str>,
    pub tree: Option<Tree>,
    pub(crate) go: Option<Arc<native::GoFile>>,
    pub error: Option<String>,
    sha256: String,
    source: source::SourceText,
    decoded_equals_input: bool,
}

#[derive(Default, Serialize)]
pub struct Graph {
    pub nodes: Vec<Value>,
    pub edges: Vec<Value>,
    pub symbols: Vec<Value>,
    pub symbol_edges: Vec<Value>,
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
