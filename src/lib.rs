use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tree_sitter::Tree;

mod javascript;
mod python;
mod repository;
mod source;

pub mod server;

pub use repository::Repository;

pub struct SourceFile {
    pub text: String,
    pub tree: Option<Tree>,
    pub error: Option<String>,
    sha256: String,
    source: source::SourceText,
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
