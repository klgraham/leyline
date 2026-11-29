use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Params, params};
use serde_json::Value;

use crate::repository::Changes;
use crate::sha256;
use crate::source::{Language, Parsers};

// Bump when the schema, file-local facts or resolution rules change.
const FORMAT: &str = "leyline-index-v5";
const SCHEMA: &str = include_str!("storage.sql");
pub(crate) const SEARCH_FIELDS: [&str; 5] = ["name", "qualname", "file", "id", "kind"];

pub(crate) fn cache_path(root: &Path, roots: &[String]) -> Result<PathBuf> {
    let dir = match std::env::var_os("LEYLINE_CACHE_DIR") {
        Some(path) => PathBuf::from(path),
        None => directories::BaseDirs::new()
            .context("cannot locate user cache directory")?
            .cache_dir()
            .join("leyline"),
    };
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    let mut key = root.as_os_str().as_encoded_bytes().to_vec();
    key.push(0);
    key.extend(serde_json::to_vec(&(
        FORMAT,
        cfg!(target_endian = "little"),
        roots,
    ))?);
    Ok(dir.join(format!("{}.sqlite3", sha256(&key))))
}

pub(crate) fn connect(path: &Path) -> Result<Connection> {
    let db = Connection::open(path).with_context(|| format!("open index {}", path.display()))?;
    db.busy_timeout(Duration::from_secs(120))?;
    db.execute_batch(
        "PRAGMA cache_size=-8192; PRAGMA temp_store=FILE; PRAGMA trusted_schema=OFF;",
    )?;
    Ok(db)
}

pub(crate) fn writer(path: &Path) -> Result<Connection> {
    let db = connect(path)?;
    // Concurrent first opens can race to upgrade the journal from DELETE to WAL.
    // SQLite can return BUSY immediately for this upgrade despite the busy timeout.
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    loop {
        match db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0)) {
            Ok(mode) if mode == "wal" => break,
            Ok(mode) => anyhow::bail!("index requires WAL, SQLite selected {mode}"),
            Err(e)
                if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e).context("enable WAL on index"),
        }
    }
    db.execute_batch("PRAGMA synchronous=NORMAL;")?;
    if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 0 {
        db.execute_batch(SCHEMA)?;
    }
    Ok(db)
}

pub(crate) fn attach_sources(db: &Connection, path: &Path) -> Result<()> {
    db.execute(
        "ATTACH DATABASE ? AS source_cache",
        [path.to_str().context("cache path is not UTF-8")?],
    )?;
    db.execute_batch("CREATE TEMP VIEW contents AS SELECT * FROM source_cache.contents")?;
    Ok(())
}

#[derive(Clone)]
pub(crate) struct Index(Arc<Mutex<Connection>>);
impl Index {
    pub(crate) fn pin(path: &Path, sources: Option<&Path>) -> Result<(Self, u64, String, Changes)> {
        let db = connect(path)?;
        if let Some(path) = sources {
            // A commit index and its retained content rows are immutable. Holding a
            // read transaction here would prevent checkpointing the live worktree.
            attach_sources(&db, path)?;
        } else {
            db.execute_batch("BEGIN")?;
        }
        let (revision, date, changes): (_, _, String) =
            db.query_row("SELECT revision,date,changes FROM publication", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        let changes = serde_json::from_str(&changes)?;
        Ok((Self(Arc::new(Mutex::new(db))), revision, date, changes))
    }
    pub(crate) fn read(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().expect("index reader lock")
    }
}

pub(crate) fn values(
    db: &Connection,
    sql: &str,
    args: impl Params,
) -> rusqlite::Result<Vec<Value>> {
    db.prepare_cached(sql)?
        .query_map(args, |r| r.get(0))?
        .collect()
}
pub(crate) fn value(
    db: &Connection,
    sql: &str,
    args: impl Params,
) -> rusqlite::Result<Option<Value>> {
    db.prepare_cached(sql)?
        .query_row(args, |r| r.get(0))
        .optional()
}
pub(crate) fn count(db: &Connection, sql: &str, args: impl Params) -> rusqlite::Result<usize> {
    db.prepare_cached(sql)?.query_row(args, |r| r.get(0))
}

pub(crate) fn store_content(
    db: &Connection,
    path: &str,
    bytes: &[u8],
    parsers: &mut Parsers,
) -> Result<String> {
    let digest = sha256(bytes);
    let language = Language::for_path(path);
    let group = language.map_or("manifest", Language::name);
    let exists = count(
        db,
        "SELECT count(*) FROM contents WHERE digest=? AND lang=?",
        (&digest, group),
    )? != 0;
    if !exists {
        PreparedContent::new(language, bytes, &digest, parsers)?
            .insert(db, &digest, group, bytes)?;
    }
    Ok(digest)
}

pub(crate) struct PreparedContent {
    decoded: Option<String>,
    decodable: bool,
    error: Option<String>,
    facts: Option<Vec<u8>>,
    oid1: String,
    oid256: String,
}

impl PreparedContent {
    pub(crate) fn new(
        language: Option<Language>,
        bytes: &[u8],
        digest: &str,
        parsers: &mut Parsers,
    ) -> Result<Self> {
        let (decoded, decodable, error, facts) = if let Some(language) = language {
            let source = parsers.parse(language, bytes, digest.to_owned());
            let facts = if let Some(tree) = source.tree.as_ref() {
                Some(crate::syntax::encode(tree.root_node())?)
            } else {
                source.go.as_ref().map(postcard::to_allocvec).transpose()?
            };
            let text = source.decoded_source();
            (
                text.filter(|s| s.as_bytes() != bytes)
                    .map(|s| s.to_string()),
                text.is_some(),
                source.error,
                facts,
            )
        } else {
            (None, true, None, None)
        };
        let oid1 = crate::impact::blob_hash(bytes, bytes.len() as u64, false)?;
        let oid256 = crate::impact::blob_hash(bytes, bytes.len() as u64, true)?;
        Ok(Self {
            decoded,
            decodable,
            error,
            facts,
            oid1,
            oid256,
        })
    }

    pub(crate) fn insert(
        &self,
        db: &Connection,
        digest: &str,
        group: &str,
        bytes: &[u8],
    ) -> Result<()> {
        db.prepare_cached("INSERT OR IGNORE INTO contents VALUES(?,?,?,?,?,?,?,?,?)")?
            .execute(params![
                digest,
                group,
                bytes,
                self.decoded,
                self.decodable,
                self.error,
                self.facts,
                self.oid1,
                self.oid256
            ])?;
        Ok(())
    }
}

pub(crate) fn source_text(db: &Connection, path: &str) -> Result<Option<(String, bool)>> {
    Ok(db.prepare_cached("SELECT CASE WHEN decodable THEN CAST(coalesce(decoded,raw) AS BLOB) ELSE x'' END,error IS NOT NULL FROM inputs JOIN contents USING(digest,lang) WHERE path=?")?
       .query_row([path],|r| {
           let bytes: Vec<u8> = r.get(0)?;
           Ok((String::from_utf8_lossy(&bytes).replace("\r\n","\n").replace('\r',"\n"),r.get(1)?))
       }).optional()?)
}

pub(crate) fn clear_graph(db: &Connection) -> Result<()> {
    db.execute_batch("DELETE FROM packages; DELETE FROM go_owners; DELETE FROM go_groups; DELETE FROM sites; DELETE FROM refs; DELETE FROM imports; DELETE FROM nodes; DELETE FROM symbols; INSERT INTO search(search) VALUES('delete-all');")?;
    Ok(())
}

pub(crate) fn put_node(db: &Connection, node: &Value) -> Result<()> {
    db.prepare_cached("INSERT OR REPLACE INTO nodes(id,data) VALUES(?,?)")?
        .execute(params![node["id"].as_str(), node])?;
    Ok(())
}
pub(crate) fn put_symbol(db: &Connection, s: &Value) -> Result<i64> {
    db.prepare_cached("INSERT INTO symbols(id,file,parent,line,data) VALUES(?,?,?,?,?)")?
        .execute(params![
            s["id"].as_str(),
            s["file"].as_str(),
            s["parent"].as_str(),
            s["line"].as_u64(),
            s
        ])?;
    Ok(db.last_insert_rowid())
}

fn build_search_index(db: &Connection) -> Result<()> {
    db.create_scalar_function(
        "leyline_lower",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| Ok(ctx.get::<String>(0)?.to_lowercase()),
    )?;
    db.execute_batch("INSERT INTO search(rowid,name,qual,file,id,kind)
        SELECT key,leyline_lower(data->>'name'),leyline_lower(data->>'qualname'),leyline_lower(file),
               leyline_lower(id),leyline_lower(data->>'kind') FROM symbols ORDER BY key")?;
    Ok(())
}
pub(crate) fn put_edge(
    db: &Connection,
    src: i64,
    dst: i64,
    kind: &str,
    lines: &[Value],
) -> Result<()> {
    db.prepare_cached("INSERT INTO refs(src,dst,kind,n,src_ord,dst_ord) SELECT a.key,b.key,?3,?4,a.edge_ord,b.edge_ord FROM symbols a,symbols b WHERE a.key=?1 AND b.key=?2")?
        .execute(params![src, dst, kind, lines.len()])?;
    let edge = db.last_insert_rowid();
    let mut sites = db.prepare_cached("INSERT INTO sites VALUES(?,?,?)")?;
    for (ord, line) in lines.iter().enumerate() {
        sites.execute(params![edge, ord, line.as_u64()])?;
    }
    Ok(())
}
#[derive(Copy, Clone, PartialEq, Eq)]
enum Pass {
    Complete,
    Declarations,
    Relationships,
}

struct SqlWriter<'a> {
    db: &'a Connection,
    pass: Pass,
}
impl crate::GraphWriter for SqlWriter<'_> {
    fn wants_references(&self) -> bool {
        self.pass != Pass::Declarations
    }
    fn node(&mut self, mut node: Value) -> Result<()> {
        if self.pass == Pass::Relationships {
            return Ok(());
        }
        node["sha256"] = self
            .db
            .prepare_cached("SELECT digest FROM inputs WHERE path=?")?
            .query_row([node["id"].as_str()], |r| r.get::<_, String>(0))?
            .into();
        put_node(self.db, &node)
    }
    fn symbol(&mut self, v: Value) -> Result<()> {
        if self.pass == Pass::Relationships {
            return Ok(());
        }
        put_symbol(self.db, &v)?;
        Ok(())
    }
    fn import(&mut self, v: Value) -> Result<()> {
        if !self.wants_references() {
            return Ok(());
        }
        self.db
            .prepare_cached("INSERT INTO imports(src,dst,data) VALUES(?,?,?)")?
            .execute(params![v["importer"].as_str(), v["dependency"].as_str(), v])?;
        Ok(())
    }
    fn reference(&mut self, v: Value) -> Result<()> {
        if !self.wants_references() {
            return Ok(());
        }
        let (src, dst) = self
            .db
            .prepare_cached("SELECT a.key,b.key FROM symbols a,symbols b WHERE a.id=? AND b.id=?")?
            .query_row(params![v["source"].as_str(), v["target"].as_str()], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        put_edge(
            self.db,
            src,
            dst,
            v["kind"].as_str().unwrap(),
            v["lines"].as_array().unwrap(),
        )
    }
}

const EDGE_JSON: &str = "SELECT json_object('source',a.id,'target',b.id,'kind',r.kind,'lines',json((SELECT json_group_array(line ORDER BY ord) FROM sites WHERE edge=r.key))) FROM refs r JOIN symbols a ON a.key=r.src JOIN symbols b ON b.key=r.dst ORDER BY r.src_ord,r.dst_ord,r.kind";
pub(crate) const ARRAYS: [(&str, &str); 4] = [
    ("nodes", "SELECT data FROM nodes ORDER BY id"),
    ("edges", "SELECT data FROM imports ORDER BY src,dst"),
    ("symbols", "SELECT data FROM symbols ORDER BY seq"),
    ("symbol_edges", EDGE_JSON),
];
/// Serialize matching rows one at a time for the pretty-printed CLI snapshot.
pub(crate) struct JsonRows<'a>(pub(crate) Option<&'a Connection>, pub(crate) &'static str);

impl serde::Serialize for JsonRows<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{Error, SerializeSeq};
        let mut sequence = serializer.serialize_seq(None)?;
        if let Some(db) = self.0 {
            let mut statement = db.prepare(self.1).map_err(S::Error::custom)?;
            let mut rows = statement.query([]).map_err(S::Error::custom)?;
            while let Some(row) = rows.next().map_err(S::Error::custom)? {
                let value: Value = row.get(0).map_err(S::Error::custom)?;
                sequence.serialize_element(&value)?;
            }
        }
        sequence.end()
    }
}
pub(crate) fn export(db: &Connection, metadata: Value, mut out: impl Write) -> Result<()> {
    let mut header = serde_json::to_vec(&metadata)?;
    header.pop();
    out.write_all(&header)?;
    for (label, sql) in ARRAYS {
        write!(out, ",\"{label}\":[")?;
        let mut stmt = db.prepare(sql)?;
        let mut rows = stmt.query([])?;
        let mut first = true;
        while let Some(row) = rows.next()? {
            if !first {
                out.write_all(b",")?;
            }
            first = false;
            out.write_all(row.get_ref(0)?.as_bytes()?)?;
        }
        out.write_all(b"]")?;
    }
    out.write_all(b"}")?;
    Ok(())
}

pub(crate) fn search_page(
    db: &Connection,
    terms: &[&str],
    offset: usize,
    limit: usize,
    indexed: bool,
) -> Result<(usize, Vec<Value>)> {
    let mut grams = std::collections::BTreeSet::new();
    for term in terms.iter().filter(|t| indexed && !t.contains('\0')) {
        // FTS stores only the presence of each trigram. Sample the ends of each
        // literal and verify the full substring and field boundaries in the ranker.
        let mut chars = term.chars();
        let start: String = chars.by_ref().take(3).collect();
        if start.chars().count() == 3 {
            grams.insert(start);
            let tail: Vec<_> = term.chars().rev().take(3).collect();
            grams.insert(tail.into_iter().rev().collect());
        }
    }
    let fts = grams
        .iter()
        .map(|g| format!("\"{}\"", g.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" AND ");
    let owned = terms.iter().map(|t| t.to_string()).collect::<Vec<_>>();
    db.create_scalar_function(
        "leyline_rank",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        move |ctx| {
            let symbol: Value = ctx.get(0)?;
            let fields =
                SEARCH_FIELDS.map(|f| symbol[f].as_str().unwrap_or_default().to_lowercase());
            Ok(owned
                .iter()
                .map(|t| {
                    fields
                        .iter()
                        .map(|f| {
                            if f == t {
                                0
                            } else if f.starts_with(t) {
                                1
                            } else if f.contains(t) {
                                2
                            } else {
                                3
                            }
                        })
                        .min()
                        .unwrap()
                })
                .max()
                .unwrap_or(0))
        },
    )?;
    let candidates = if fts.is_empty() {
        ""
    } else {
        "WHERE key IN (SELECT rowid FROM search WHERE search MATCH ?1)"
    };
    let sql = format!(
        "WITH ranked AS MATERIALIZED (SELECT key,leyline_rank(data) rank FROM symbols {candidates}) SELECT s.data,count(*) OVER() FROM ranked JOIN symbols s USING(key) WHERE rank<3 ORDER BY rank,s.file,s.line,s.id LIMIT ?2 OFFSET ?3"
    );
    let mut stmt = db.prepare(&sql)?;
    let mut rows = stmt.query(params![
        fts,
        limit,
        i64::try_from(offset).unwrap_or(i64::MAX)
    ])?;
    let mut total = 0;
    let mut page = Vec::new();
    while let Some(row) = rows.next()? {
        total = row.get(1)?;
        page.push(row.get(0)?);
    }
    if page.is_empty() && offset > 0 {
        let sql = format!(
            "SELECT count(*) FROM (SELECT data FROM symbols {candidates}) WHERE leyline_rank(data)<3"
        );
        total = if fts.is_empty() {
            count(db, &sql, [])?
        } else {
            count(db, &sql, [fts])?
        };
    }
    Ok((total, page))
}

pub(crate) fn load_go(db: &Connection, path: &str) -> Result<crate::SourceFile> {
    let (digest,raw,error,facts):(String,Vec<u8>,Option<String>,Option<Vec<u8>>)=db.prepare_cached("SELECT digest,CAST(coalesce(decoded,raw) AS BLOB),error,facts FROM inputs JOIN contents USING(digest,lang) WHERE path=?")?
        .query_row([path],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
    let text = String::from_utf8(raw).unwrap_or_default();
    let text = if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text
    };
    Ok(crate::SourceFile {
        text: text.into(),
        tree: None,
        go: facts
            .map(|b| postcard::from_bytes(&b))
            .transpose()?
            .map(Arc::new),
        error,
        sha256: digest,
        source: crate::source::SourceText::SameAsParsed,
    })
}

pub(crate) fn resolve(db: &Connection, roots: &[String]) -> Result<()> {
    collect_declarations(db, roots, Pass::Complete)?;
    finish_graph(db)
}

pub(crate) fn declare(db: &Connection, roots: &[String]) -> Result<()> {
    collect_declarations(db, roots, Pass::Declarations)
}

fn collect_declarations(db: &Connection, roots: &[String], pass: Pass) -> Result<()> {
    clear_graph(db)?;
    analyze_languages(db, roots, pass)?;
    crate::native::declare_go(db, &crate::native::directory_files(db, None)?, false)?;
    Ok(())
}

fn analyze_languages(db: &Connection, roots: &[String], pass: Pass) -> Result<()> {
    for language in [
        Language::Python,
        Language::JavaScript,
        Language::Rust,
        Language::Zig,
    ] {
        resolve_language(db, language, roots, pass)?;
    }
    if pass != Pass::Relationships {
        for language in [Language::Ruby, Language::TypeScript, Language::Tsx] {
            resolve_language(db, language, roots, pass)?;
        }
    }
    Ok(())
}

pub(crate) fn finish_checkpoint(db: &Connection, roots: &[String]) -> Result<()> {
    analyze_languages(db, roots, Pass::Relationships)?;
    finish_graph(db)
}

fn finish_graph(db: &Connection) -> Result<()> {
    order_symbols(db)?;
    crate::native::resolve_go(
        db,
        &manifests(db)?,
        crate::native::directory_files(db, None)?,
        None,
    )?;
    build_search_index(db)?;
    Ok(())
}

pub(crate) fn order_symbols(db: &Connection) -> Result<()> {
    // Order native file roots before declarations. Python and JS sort
    // references by the public IDs.
    db.execute_batch("CREATE TEMP TABLE ordered AS SELECT s.key,i.lang,
        row_number() OVER(ORDER BY CASE i.lang WHEN 'python' THEN 0 WHEN 'javascript' THEN 1 ELSE CASE WHEN s.parent IS NULL THEN 2 WHEN i.lang='rust' THEN 3 WHEN i.lang='go' THEN 4 ELSE 5 END END,
          CASE WHEN s.parent IS NULL AND i.lang NOT IN ('python','javascript') THEN s.file WHEN i.lang='go' THEN g.first END,s.key) AS seq
        FROM symbols s JOIN inputs i ON i.path=s.file LEFT JOIN go_groups g ON g.path=s.file;
        CREATE TEMP TABLE ranks AS SELECT o.key,o.seq,row_number() OVER(ORDER BY CASE o.lang WHEN 'python' THEN 0 WHEN 'javascript' THEN 1 ELSE 2 END,CASE WHEN o.lang IN ('python','javascript') THEN s.id END,o.seq) AS edge_ord FROM ordered o JOIN symbols s USING(key);
        UPDATE symbols SET seq=r.seq,edge_ord=r.edge_ord FROM ranks r WHERE symbols.key=r.key;
        UPDATE refs SET src_ord=(SELECT edge_ord FROM symbols WHERE key=src),dst_ord=(SELECT edge_ord FROM symbols WHERE key=dst);
        DROP TABLE temp.ranks; DROP TABLE temp.ordered;")?;
    Ok(())
}

pub(crate) fn manifests(db: &Connection) -> Result<std::collections::BTreeMap<String, String>> {
    let manifests = db
        .prepare(
            "SELECT path,raw FROM inputs JOIN contents USING(digest,lang) WHERE lang='manifest'",
        )?
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                String::from_utf8_lossy(r.get_ref(1)?.as_blob()?).into_owned(),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(manifests)
}

fn resolve_language(
    db: &Connection,
    language: Language,
    roots: &[String],
    pass: Pass,
) -> Result<()> {
    // A single private mapping supplies stable borrows to the language resolver.
    // Only the file being copied and SQLite's page cache need heap storage.
    let mut scratch = tempfile::tempfile()?;
    let mut ranges = Vec::new();
    let mut pos = 0usize;
    let mut stmt=db.prepare("SELECT path,CASE WHEN decodable THEN CAST(coalesce(decoded,raw) AS BLOB) ELSE x'' END,error,facts FROM inputs JOIN contents USING(digest,lang) WHERE lang=? ORDER BY path")?;
    let mut rows = stmt.query([language.name()])?;
    {
        let mut out = std::io::BufWriter::new(&mut scratch);
        while let Some(row) = rows.next()? {
            let raw = std::str::from_utf8(row.get_ref(1)?.as_blob()?)?;
            let normalized = if raw.contains('\r') {
                std::borrow::Cow::Owned(raw.replace("\r\n", "\n").replace('\r', "\n"))
            } else {
                std::borrow::Cow::Borrowed(raw)
            };
            let text = pos..pos + normalized.len();
            out.write_all(normalized.as_bytes())?;
            pos = text.end;
            let padding = (4 - pos % 4) % 4;
            out.write_all(&[0; 3][..padding])?;
            pos += padding;
            let facts = row.get_ref(3)?.as_blob_or_null()?.unwrap_or_default();
            let start = pos;
            if !facts.is_empty() {
                pos += usize::try_from(std::io::copy(
                    &mut lz4_flex::frame::FrameDecoder::new(facts),
                    &mut out,
                )?)?;
            }
            let tree = start..pos;
            ranges.push((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(2)?,
                text,
                tree,
            ));
        }
        if ranges.is_empty() {
            return Ok(());
        }
        out.write_all(&[0])?; // A language containing only empty invalid inputs still has a mapping.
        out.flush()?;
    }
    // SAFETY: scratch is anonymous, never shared, and has no writers after this point.
    let map = unsafe { memmap2::Mmap::map(&scratch) }?;
    let grammar = language.grammar();
    let mut files = std::collections::BTreeMap::new();
    for (path, error, text, tree) in &ranges {
        files.insert(
            path.clone(),
            crate::syntax::AnalysisFile {
                root: if tree.is_empty() {
                    None
                } else {
                    Some(crate::syntax::Node::root(&map[tree.clone()], &grammar)?)
                },
                text: std::str::from_utf8(&map[text.clone()])?,
                error: error.as_deref(),
            },
        );
    }
    let mut sink = SqlWriter { db, pass };
    match language {
        Language::Python => crate::python::analyze(&files, roots, &mut sink),
        Language::JavaScript => crate::javascript::analyze(&files, &mut sink),
        Language::Rust | Language::Zig | Language::Ruby | Language::TypeScript | Language::Tsx => {
            crate::native::analyze(language, &files, &mut sink)
        }
        Language::Go => unreachable!("Go uses package facts"),
    }
}
