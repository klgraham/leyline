use std::io;
use std::sync::Arc;

use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::{ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::query::{SymbolIndex, next_offset, symbol_location};
use crate::{Graph, Repository, impact};

const MAX_RESULTS: usize = 100;

const fn default_limit() -> usize {
    25
}

const fn default_depth() -> usize {
    impact::DEFAULT_DEPTH
}

fn default_base() -> String {
    impact::DEFAULT_BASE.to_owned()
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ImpactArgs {
    /// Commit to compare with the current working tree.
    #[serde(default = "default_base")]
    base: String,
    /// Maximum dependency distance.
    #[serde(default = "default_depth")]
    #[schemars(range(min = 1, max = impact::MAX_DEPTH))]
    depth: usize,
    /// Maximum entries per report section. The report counts any omitted entries.
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1, max = MAX_RESULTS))]
    limit: usize,
    /// Start offset applied independently to each report section.
    #[serde(default)]
    offset: usize,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    /// Case-insensitive substring of a symbol name, qualified name, path, or ID.
    #[schemars(length(min = 1))]
    query: String,
    /// Maximum number of matching symbols.
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1, max = MAX_RESULTS))]
    limit: usize,
    /// Offset returned by the preceding page of the same query.
    #[serde(default)]
    offset: usize,
}

#[derive(Default, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Direction {
    Incoming,
    Outgoing,
    #[default]
    Both,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReferencesArgs {
    /// Exact ID returned by search_symbols.
    #[schemars(length(min = 1))]
    symbol_id: String,
    /// Incoming references use the symbol. Outgoing references are used by it.
    #[serde(default)]
    direction: Direction,
    /// Maximum number of related reference edges.
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1, max = MAX_RESULTS))]
    limit: usize,
    /// Offset returned by the preceding page for this symbol and direction.
    #[serde(default)]
    offset: usize,
}

struct Leyline {
    repository: Arc<Mutex<LocalRepository>>,
    tool_router: ToolRouter<Self>,
}

struct LocalRepository {
    source: Repository,
    queries: SymbolIndex,
}

impl LocalRepository {
    fn refresh_queries(&mut self) -> io::Result<(&Graph, &SymbolIndex)> {
        self.source.scan()?;
        let graph = self.source.graph();
        let revision = self.source.revision();
        if revision != self.queries.revision {
            self.queries = SymbolIndex::build(graph, revision);
        }
        Ok((graph, &self.queries))
    }
}

type ServeError = Box<dyn std::error::Error + Send + Sync>;

pub fn serve(repository: Repository) -> Result<(), ServeError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let service = Leyline {
                repository: Arc::new(Mutex::new(LocalRepository {
                    source: repository,
                    queries: SymbolIndex::default(),
                })),
                tool_router: Leyline::tool_router(),
            }
            .serve(rmcp::transport::stdio())
            .await?;
            service.waiting().await?;
            Ok(())
        })
}

#[tool_handler(
    router = self.tool_router,
    name = "leyline",
    instructions = "Inspect static definitions, references, and change impact in the configured Git working tree."
)]
impl ServerHandler for Leyline {}

#[tool_router]
impl Leyline {
    #[tool(
        description = "Compare the working tree with a Git commit and show changes and their statically resolved dependents, with witness paths and uncertainties.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn blast_radius(&self, Parameters(args): Parameters<ImpactArgs>) -> CallToolResult {
        self.run(move |repository| {
            check_range("depth", args.depth, impact::MAX_DEPTH)?;
            check_range("limit", args.limit, MAX_RESULTS)?;
            impact::analyze_page(
                &mut repository.source,
                &args.base,
                args.depth,
                args.offset,
                args.limit,
            )
        })
        .await
    }

    #[tool(
        description = "Find local definitions by name, qualified name, path, or ID. Use their exact IDs to inspect references.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn search_symbols(&self, Parameters(args): Parameters<SearchArgs>) -> CallToolResult {
        self.run(move |repository| {
            check_range("limit", args.limit, MAX_RESULTS)?;
            let query = args.query.trim().to_lowercase();
            if query.is_empty() {
                return Err(invalid_input(
                    "query must contain a non-whitespace character",
                ));
            }
            let (graph, queries) = repository.refresh_queries()?;
            let (total, matches) = queries.search(&[&query], args.offset, args.limit);
            let symbols = matches
                .into_iter()
                .map(|index| symbol_location(&graph.symbols[index]))
                .collect::<Vec<_>>();
            Ok(json!({
                "total": total, "symbols": symbols,
                "next_offset": next_offset(args.offset, symbols.len(), total),
                "revision": queries.revision,
            }))
        })
        .await
    }

    #[tool(
        description = "Find incoming or outgoing static references for an exact symbol ID and show their lines in the source symbol's file.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn references(&self, Parameters(args): Parameters<ReferencesArgs>) -> CallToolResult {
        self.run(move |repository| {
            check_range("limit", args.limit, MAX_RESULTS)?;
            if args.symbol_id.trim().is_empty() {
                return Err(invalid_input(
                    "symbol_id must contain a non-whitespace character",
                ));
            }
            let (graph, queries) = repository.refresh_queries()?;
            let &symbol_index = queries.by_id.get(&args.symbol_id).ok_or_else(|| {
                invalid_input(
                    "symbol ID not found in this scan. Use search_symbols to find a current ID",
                )
            })?;
            let edges = &queries.edges[symbol_index];
            let edges = match args.direction {
                Direction::Incoming => &edges.incoming,
                Direction::Outgoing => &edges.outgoing,
                Direction::Both => &edges.both,
            };
            let references = edges
                .iter()
                .skip(args.offset)
                .take(args.limit)
                .map(|&index| {
                    let edge = &queries.references[index];
                    let value = &graph.symbol_edges[edge.index];
                    let lines = value["lines"]
                        .as_array()
                        .expect("reference lines are an array");
                    json!({
                        "kind": value["kind"],
                        "source": symbol_location(&graph.symbols[edge.source]),
                        "target": symbol_location(&graph.symbols[edge.target]),
                        "total_lines": lines.len(), "lines": &lines[..lines.len().min(MAX_RESULTS)],
                    })
                })
                .collect::<Vec<_>>();
            Ok(json!({
                "symbol": symbol_location(&graph.symbols[symbol_index]),
                "total": edges.len(), "references": references,
                "next_offset": next_offset(args.offset, references.len(), edges.len()),
                "revision": queries.revision,
            }))
        })
        .await
    }

    async fn run(
        &self,
        run: impl FnOnce(&mut LocalRepository) -> io::Result<Value> + Send + 'static,
    ) -> CallToolResult {
        // Serialize scans of this cached graph without blocking the protocol runtime.
        let mut repository = Arc::clone(&self.repository).lock_owned().await;
        let result = tokio::task::spawn_blocking(move || run(&mut repository)).await;
        match result {
            Ok(Ok(value)) => CallToolResult::structured(value),
            Ok(Err(error)) => CallToolResult::error(vec![ContentBlock::text(error.to_string())]),
            Err(_) => CallToolResult::error(vec![ContentBlock::text("repository scan failed")]),
        }
    }
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn check_range(name: &str, value: usize, max: usize) -> io::Result<()> {
    if (1..=max).contains(&value) {
        Ok(())
    } else {
        Err(invalid_input(format!("{name} must be between 1 and {max}")))
    }
}
