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
mod storage;
mod syntax;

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

pub(crate) trait GraphWriter {
    fn wants_references(&self) -> bool {
        true
    }

    fn node(&mut self, value: Value) -> anyhow::Result<()>;
    fn symbol(&mut self, value: Value) -> anyhow::Result<()>;
    fn reference(&mut self, value: Value) -> anyhow::Result<()>;
    fn import(&mut self, value: Value) -> anyhow::Result<()>;
}
impl GraphWriter for Graph {
    fn node(&mut self, v: Value) -> anyhow::Result<()> {
        self.nodes.push(v);
        Ok(())
    }
    fn symbol(&mut self, v: Value) -> anyhow::Result<()> {
        self.symbols.push(v);
        Ok(())
    }
    fn reference(&mut self, v: Value) -> anyhow::Result<()> {
        self.symbol_edges.push(v);
        Ok(())
    }
    fn import(&mut self, v: Value) -> anyhow::Result<()> {
        self.edges.push(v);
        Ok(())
    }
}
