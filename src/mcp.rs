use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use crate::repository::Snapshot;
use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::{ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, watch};

#[derive(Clone)]
enum Warmup {
    Starting,
    Searchable(Snapshot),
    Finished,
}

use crate::query::{next_offset, symbol_location};
use crate::{Repository, impact, storage};
use rusqlite::{OptionalExtension, params};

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
    /// Directory in the target Git worktree. Use an absolute path for a client workspace.
    /// Defaults to the server's positional checkout or launch directory.
    repository: Option<PathBuf>,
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
    /// Directory in the target Git worktree. Use an absolute path for a client workspace.
    /// Defaults to the server's positional checkout or launch directory.
    repository: Option<PathBuf>,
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
    /// Directory in the target Git worktree. Use an absolute path for a client workspace.
    /// Defaults to the server's positional checkout or launch directory.
    repository: Option<PathBuf>,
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

struct Workspace {
    repository: Arc<Mutex<Repository>>,
    worktree: PathBuf,
    startup: watch::Receiver<Warmup>,
}

struct Leyline {
    default_directory: PathBuf,
    source_roots: Vec<PathBuf>,
    // Keep the last checkout warm. In-flight requests retain their own workspace.
    cached: Arc<std::sync::Mutex<Option<Arc<Workspace>>>>,
    tool_router: ToolRouter<Self>,
}

type ServeError = Box<dyn std::error::Error + Send + Sync>;

pub fn serve(repository: Repository) -> Result<(), ServeError> {
    let directory = repository.root.clone();
    let roots = repository.roots.iter().map(PathBuf::from).collect();
    serve_stdio(directory, roots, Some(repository))
}

pub fn serve_directories(directory: PathBuf, source_roots: Vec<PathBuf>) -> Result<(), ServeError> {
    serve_stdio(directory, source_roots, None)
}

fn serve_stdio(
    directory: PathBuf,
    source_roots: Vec<PathBuf>,
    initial: Option<Repository>,
) -> Result<(), ServeError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let cached = initial.map(Workspace::new).transpose()?.map(Arc::new);
            let service = Leyline {
                default_directory: directory,
                source_roots,
                cached: Arc::new(std::sync::Mutex::new(cached)),
                tool_router: Leyline::tool_router(),
            }
            .serve(rmcp::transport::stdio())
            .await?;
            service.waiting().await?;
            Ok(())
        })
}

impl Workspace {
    fn new(repository: Repository) -> io::Result<Self> {
        let (progress, startup) = watch::channel(Warmup::Starting);
        if repository.has_published_graph() {
            progress.send_replace(Warmup::Finished);
        } else {
            let mut builder = repository.reopen()?;
            tokio::task::spawn_blocking(move || {
                if let Err(error) = builder.scan_background(&|snapshot| {
                    progress.send_replace(Warmup::Searchable(snapshot));
                }) {
                    eprintln!("background index: {error}");
                }
                progress.send_replace(Warmup::Finished);
            });
        }
        Ok(Self {
            worktree: repository.root.clone(),
            repository: Arc::new(Mutex::new(repository)),
            startup,
        })
    }
}

impl Leyline {
    async fn workspace(
        &self,
        directory: Option<PathBuf>,
    ) -> Result<Arc<Workspace>, CallToolResult> {
        let directory = directory.unwrap_or_else(|| self.default_directory.clone());
        let cache = self.cached.clone();
        let roots = self.source_roots.clone();
        tokio::task::spawn_blocking(move || -> io::Result<_> {
            let git_root = Repository::worktree_root(&directory).map_err(|err| {
                io::Error::new(err.kind(), format!("Cannot open {} as a Git worktree: {err}. Supply repository with a directory in the target checkout.", directory.display()))
            })?;
            let canonical = git_root.canonicalize()?;
            let mut cached = cache.lock().expect("workspace cache poisoned");
            if let Some(workspace) = cached.as_ref().filter(|w| w.worktree == canonical) {
                return Ok(workspace.clone());
            }
            let workspace = Arc::new(Workspace::new(Repository::open_root(git_root, &roots)?)?);
            *cached = Some(workspace.clone());
            Ok(workspace)
        }).await.map_err(tool_error)?.map_err(tool_error)
    }
}

#[tool_handler(
    router = self.tool_router,
    name = "leyline",
    instructions = "Inspect static definitions, references, and change impact in local Git worktrees. Supply the current workspace directory in the repository argument on each call when the server launch directory may differ."
)]
impl ServerHandler for Leyline {}

#[tool_router]
impl Leyline {
    #[tool(
        description = "Compare the working tree with a Git commit and show changes and their statically resolved dependents, with witness paths and uncertainties.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn blast_radius(&self, Parameters(args): Parameters<ImpactArgs>) -> CallToolResult {
        let workspace = match self.workspace(args.repository.clone()).await {
            Ok(workspace) => workspace,
            Err(error) => return error,
        };
        workspace
            .run(move |repository| {
                check_range("depth", args.depth, impact::MAX_DEPTH)?;
                check_range("limit", args.limit, MAX_RESULTS)?;
                Ok(impact::analyze_page(
                    repository,
                    &args.base,
                    args.depth,
                    args.offset,
                    args.limit,
                )?)
            })
            .await
    }

    #[tool(
        description = "Find local definitions by name, qualified name, path, or ID. Use their exact IDs to inspect references.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn search_symbols(&self, Parameters(args): Parameters<SearchArgs>) -> CallToolResult {
        if let Err(error) = check_range("limit", args.limit, MAX_RESULTS) {
            return tool_error(error);
        }
        let query = args.query.trim().to_lowercase();
        if query.is_empty() {
            return tool_error("query must contain a non-whitespace character");
        }
        let workspace = match self.workspace(args.repository).await {
            Ok(workspace) => workspace,
            Err(error) => return error,
        };
        let mut startup = workspace.startup.clone();
        let phase = startup
            .wait_for(|state| !matches!(state, Warmup::Starting))
            .await
            .map(|state| state.clone())
            .unwrap_or(Warmup::Finished);
        let (offset, limit) = (args.offset, args.limit);
        if let Warmup::Searchable(snapshot) = phase {
            // A concurrent reference request can hold the graph writer until indexing
            // finishes. Search only needs a read transaction and current file stamps.
            let worktree = workspace.worktree.clone();
            let early_query = query.clone();
            let early = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                if snapshot.matches_worktree(&worktree)? {
                    return Ok(Some(symbol_page(
                        &snapshot,
                        &early_query,
                        offset,
                        limit,
                        false,
                    )?));
                }
                Ok(None)
            })
            .await;
            match early {
                Ok(Ok(Some(page))) => return CallToolResult::structured(page),
                Ok(Ok(None)) => {}
                Ok(Err(error)) => return tool_error(error),
                Err(error) => return tool_error(error),
            }
        }
        workspace
            .run(move |repository| {
                repository.scan()?;
                symbol_page(&repository.snapshot(), &query, offset, limit, true)
            })
            .await
    }

    #[tool(
        description = "Find incoming or outgoing static references for an exact symbol ID and show their lines in the source symbol's file.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn references(&self, Parameters(args): Parameters<ReferencesArgs>) -> CallToolResult {
        let workspace = match self.workspace(args.repository.clone()).await {
            Ok(workspace) => workspace,
            Err(error) => return error,
        };
        workspace
            .run(move |repository| {
                check_range("limit", args.limit, MAX_RESULTS)?;
                if args.symbol_id.trim().is_empty() {
                    return Err(
                        invalid_input("symbol_id must contain a non-whitespace character").into(),
                    );
                }
                repository.scan()?;
                reference_page(&repository.snapshot(), &args)
            })
            .await
    }
}

impl Workspace {
    async fn run(
        &self,
        run: impl FnOnce(&mut Repository) -> anyhow::Result<Value> + Send + 'static,
    ) -> CallToolResult {
        // Serialize scans of this cached graph without blocking the protocol runtime.
        let mut repository = Arc::clone(&self.repository).lock_owned().await;
        let result = tokio::task::spawn_blocking(move || {
            let result = run(&mut repository);
            // An idle MCP client must not pin the WAL while another process edits the index.
            repository.release_reader();
            result
        })
        .await;
        match result {
            Ok(Ok(value)) => CallToolResult::structured(value),
            Ok(Err(error)) => CallToolResult::error(vec![ContentBlock::text(error.to_string())]),
            Err(_) => CallToolResult::error(vec![ContentBlock::text("repository scan failed")]),
        }
    }
}

fn tool_error(error: impl std::fmt::Display) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(error.to_string())])
}

fn symbol_page(
    snapshot: &Snapshot,
    query: &str,
    offset: usize,
    limit: usize,
    indexed: bool,
) -> anyhow::Result<Value> {
    let (total, page) = storage::search_page(&snapshot.db(), &[query], offset, limit, indexed)?;
    let symbols = page.iter().map(symbol_location).collect::<Vec<_>>();
    Ok(
        json!({"total":total, "symbols":symbols, "next_offset":next_offset(offset,symbols.len(),total),
        "revision":snapshot.revision}),
    )
}

fn reference_page(
    snapshot: &crate::repository::Snapshot,
    args: &ReferencesArgs,
) -> anyhow::Result<Value> {
    let db = snapshot.db();
    let (key, symbol): (i64, Value) = db
        .prepare_cached("SELECT key,data FROM symbols WHERE id=?")?
        .query_row([&args.symbol_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?
        .ok_or_else(|| {
            invalid_input(
                "symbol ID not found in this scan. Use search_symbols to find a current ID",
            )
        })?;
    let condition = match args.direction {
        Direction::Incoming => "dst=?1",
        Direction::Outgoing => "src=?1",
        Direction::Both => "src=?1 OR dst=?1",
    };
    let total = storage::count(
        &db,
        &format!("SELECT count(*) FROM refs WHERE {condition}"),
        [key],
    )?;
    let sql = format!(
        "SELECT a.data,b.data,r.kind,r.n,
                     (SELECT json_group_array(line) FROM
                        (SELECT line FROM sites WHERE edge=r.key ORDER BY ord LIMIT {MAX_RESULTS}))
                     FROM (SELECT * FROM refs WHERE {condition}
                           ORDER BY src_ord,dst_ord,kind LIMIT ?2 OFFSET ?3) r
                     JOIN symbols a ON a.key=r.src JOIN symbols b ON b.key=r.dst
                     ORDER BY r.src_ord,r.dst_ord,r.kind"
    );
    let offset = i64::try_from(args.offset).unwrap_or(i64::MAX);
    let references = db
        .prepare_cached(&sql)?
        .query_map(params![key, args.limit, offset], |row| {
            Ok(json!({
                "source":symbol_location(&row.get(0)?),
                "target":symbol_location(&row.get(1)?),
                "kind":row.get::<_,String>(2)?,
                "total_lines":row.get::<_,usize>(3)?,
                "lines":row.get::<_,Value>(4)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({
        "symbol":symbol_location(&symbol),"total":total,"references":references,
        "next_offset":next_offset(args.offset,references.len(),total),"revision":snapshot.revision,
    }))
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
