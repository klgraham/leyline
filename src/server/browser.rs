use crate::query::{next_offset, symbol_location};
use crate::repository::Snapshot;
use crate::storage::{count, value, values};
use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

const MODULE_PAGE: usize = 40;
const DETAIL_PAGE: usize = 50;
const GRAPH_SYMBOLS_PER_MODULE: usize = 10;
const GRAPH_EDGES: usize = 400;
const DETAIL_TEXT: usize = 4096;

pub(super) struct BrowserIndex {
    modules: usize,
    definitions: usize,
}
pub(super) struct FocusQuery<'a> {
    pub id: &'a str,
    pub members_offset: usize,
    pub incoming_offset: usize,
    pub outgoing_offset: usize,
    pub local_outgoing_offset: usize,
}

impl BrowserIndex {
    pub(super) fn new(snapshot: &Snapshot) -> Result<Option<Self>> {
        let db = snapshot.db();
        let modules = count(&db, "SELECT count(*) FROM nodes", [])?;
        if modules <= MODULE_PAGE
            && count(&db, "SELECT count(*) FROM symbols", [])?
                <= MODULE_PAGE * GRAPH_SYMBOLS_PER_MODULE
            && count(&db, "SELECT count(*) FROM imports", [])? <= GRAPH_EDGES
            && count(&db, "SELECT count(*) FROM refs", [])? <= GRAPH_EDGES
        {
            return Ok(None);
        }
        Ok(Some(Self {
            modules,
            definitions: count(
                &db,
                "SELECT count(*) FROM symbols WHERE parent IS NOT NULL",
                [],
            )?,
        }))
    }
    pub(super) fn module_page(
        &self,
        snapshot: &Snapshot,
        error: Option<&str>,
        offset: usize,
    ) -> Result<Value> {
        let db = snapshot.db();
        let offset = offset.min(self.modules.saturating_sub(1) / MODULE_PAGE * MODULE_PAGE);
        let nodes = values(
            &db,
            "SELECT data FROM nodes ORDER BY id LIMIT ? OFFSET ?",
            (MODULE_PAGE, offset),
        )?
        .iter()
        .map(compact_node)
        .collect::<Vec<_>>();
        let mut symbols = Vec::new();
        let mut omitted = false;
        for node in &nodes {
            // The recursive queue visits children depth-first, in declaration order.
            let mut part = values(
                &db,
                "WITH RECURSIVE tree(id,k,depth,trail) AS (
                    SELECT id,key,0,'' FROM symbols WHERE id=?
                    UNION ALL SELECT s.id,s.key,depth+1,trail||printf('/%016x',s.key)
                    FROM tree JOIN symbols s ON s.parent=tree.id ORDER BY 3 DESC,2 LIMIT ?
                 ) SELECT data FROM tree JOIN symbols ON key=k ORDER BY trail",
                params![node["id"].as_str(), GRAPH_SYMBOLS_PER_MODULE + 2],
            )?;
            omitted |= part.len() > GRAPH_SYMBOLS_PER_MODULE + 1;
            part.truncate(GRAPH_SYMBOLS_PER_MODULE + 1);
            symbols.extend(part.iter().map(compact_symbol));
        }
        let selected = |rows: &[Value]| json!(rows.iter().map(|v| &v["id"]).collect::<Vec<_>>());
        let mut edges = values(
            &db,
            "SELECT json_object('importer',src,'dependency',dst) FROM json_each(?1) j JOIN imports ON src=j.value WHERE dst IN (SELECT value FROM json_each(?1)) ORDER BY j.key,dst LIMIT ?2",
            params![selected(&nodes), GRAPH_EDGES + 1],
        )?;
        let mut refs = values(
            &db,
            "SELECT json_object('source',a.id,'target',b.id,'kind',r.kind,'lines',json((SELECT json_group_array(line) FROM (SELECT line FROM sites WHERE edge=r.key ORDER BY ord LIMIT 20)))) FROM json_each(?1) j JOIN symbols a ON a.id=j.value JOIN refs r ON r.src=a.key JOIN symbols b ON b.key=r.dst WHERE b.id IN (SELECT value FROM json_each(?1)) ORDER BY j.key,r.src_ord,r.dst_ord,r.kind LIMIT ?2",
            params![selected(&symbols), GRAPH_EDGES + 1],
        )?;
        let edges_omitted = edges.len() > GRAPH_EDGES || refs.len() > GRAPH_EDGES;
        edges.truncate(GRAPH_EDGES);
        refs.truncate(GRAPH_EDGES);
        let changes = &snapshot.changes;
        Ok(
            json!({"schema_version":2,"repository":snapshot.repository,"revision":snapshot.revision,"scanned_at":snapshot.scanned_at,
        "scan_error":error.map(|t|short_text(t,DETAIL_TEXT)),"nodes":nodes,"symbols":symbols,"edges":edges,"symbol_edges":refs,
        "changes":{"added":&changes.added[..changes.added.len().min(DETAIL_PAGE)],"modified":&changes.modified[..changes.modified.len().min(DETAIL_PAGE)],"removed":&changes.removed[..changes.removed.len().min(DETAIL_PAGE)]},
        "browser":{"offset":offset,"page_size":MODULE_PAGE,"next_offset":next_offset(offset,nodes.len(),self.modules),"modules":self.modules,"definitions":self.definitions,"symbols_omitted":omitted,"edges_omitted":edges_omitted,
        "changes_omitted":changes.added.len().saturating_sub(DETAIL_PAGE)+changes.modified.len().saturating_sub(DETAIL_PAGE)+changes.removed.len().saturating_sub(DETAIL_PAGE)}}),
        )
    }
    pub(super) fn search(
        snapshot: &Snapshot,
        query: &str,
        offset: usize,
        indexed: bool,
    ) -> Result<Value> {
        let lower = query.to_lowercase();
        let terms = lower.split_whitespace().collect::<Vec<_>>();
        let (total, page) =
            crate::storage::search_page(&snapshot.db(), &terms, offset, DETAIL_PAGE, indexed)?;
        let mut result = page_json(page.iter().map(compact_symbol).collect(), offset, total);
        result["revision"] = json!(snapshot.revision);
        Ok(result)
    }
    pub(super) fn focus(&self, snapshot: &Snapshot, q: FocusQuery<'_>) -> Result<Option<Value>> {
        let db = snapshot.db();
        let symbol = value(&db, "SELECT data FROM symbols WHERE id=?", [q.id])?;
        let path = symbol
            .as_ref()
            .and_then(|s| s["file"].as_str())
            .unwrap_or(q.id);
        let file = value(&db, "SELECT data FROM nodes WHERE id=?", [path])?;
        if symbol.is_none() && file.is_none() {
            return Ok(None);
        }
        let entity = symbol
            .as_ref()
            .map(symbol_details)
            .unwrap_or_else(|| module(q.id));
        let members = values(
            &db,
            "SELECT data FROM symbols WHERE parent=? ORDER BY key LIMIT ? OFFSET ?",
            params![q.id, DETAIL_PAGE, sql_offset(q.members_offset)],
        )?;
        let members = page_json(
            members.iter().map(compact_symbol).collect(),
            q.members_offset,
            count(&db, "SELECT count(*) FROM symbols WHERE parent=?", [q.id])?,
        );
        let incoming = relations(&db, q.id, true, true, q.incoming_offset)?;
        let outgoing = relations(&db, q.id, false, true, q.outgoing_offset)?;
        let local = relations(&db, q.id, false, false, q.local_outgoing_offset)?;
        Ok(Some(
            json!({"revision":snapshot.revision,"entity":entity,"file":file.as_ref().map(compact_node),"members":members,"incoming":incoming,"outgoing":outgoing,"local_outgoing":local}),
        ))
    }
}

fn sql_offset(offset: usize) -> i64 {
    i64::try_from(offset).unwrap_or(i64::MAX)
}
fn module(id: &str) -> Value {
    json!({"id":id,"name":id,"file":id,"kind":"module"})
}
fn page_json(items: Vec<Value>, offset: usize, total: usize) -> Value {
    json!({"offset":offset,"page_size":DETAIL_PAGE,"total":total,"next_offset":next_offset(offset,items.len(),total),"items":items})
}

fn relations(
    db: &Connection,
    id: &str,
    incoming: bool,
    descendants: bool,
    offset: usize,
) -> Result<Value> {
    let (endpoint, other, import_endpoint, import_other) = if incoming {
        ("dst", "src", "dst", "src")
    } else {
        ("src", "dst", "src", "dst")
    };
    let recurse = if descendants {
        " UNION ALL SELECT s.key,s.id,trail||printf('/%016x',s.key) FROM tree JOIN symbols s ON s.parent=tree.id"
    } else {
        ""
    };
    let tree = format!(
        "WITH RECURSIVE tree(k,id,trail) AS (SELECT key,id,'' FROM symbols WHERE id=?1{recurse}) "
    );
    let join = format!(" FROM tree JOIN refs r ON r.{endpoint}=tree.k ");
    let count_refs = count(db, &format!("{tree} SELECT count(*) {join}"), [id])?;
    let sql=format!("{tree} SELECT p.data,CASE WHEN tree.id!=?1 THEN json_extract(o.data,'$.qualname') END,r.kind,r.n,
       (SELECT json_group_array(line) FROM (SELECT line FROM sites WHERE edge=r.key ORDER BY ord LIMIT 20))
       {join} JOIN symbols p ON p.key=r.{other} JOIN symbols o ON o.key=tree.k ORDER BY tree.trail,r.src_ord,r.dst_ord,r.kind LIMIT ?2 OFFSET ?3");
    let mut items=db.prepare_cached(&sql)?.query_map(params![id,DETAIL_PAGE,sql_offset(offset)],|r|
        Ok(json!({"peer":compact_symbol(&r.get(0)?),"origin":r.get::<_,Option<String>>(1)?,"kind":r.get::<_,String>(2)?,"line_count":r.get::<_,usize>(3)?,"lines":r.get::<_,Value>(4)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut total = count_refs;
    if descendants {
        total += count(
            db,
            &format!("SELECT count(*) FROM imports WHERE {import_endpoint}=?"),
            [id],
        )?;
        let sql = format!(
            "SELECT {import_other},data FROM imports WHERE {import_endpoint}=? ORDER BY {import_other} LIMIT ? OFFSET ?"
        );
        let mut stmt = db.prepare_cached(&sql)?;
        let mut rows = stmt.query(params![
            id,
            DETAIL_PAGE - items.len(),
            sql_offset(offset.saturating_sub(count_refs))
        ])?;
        while let Some(row) = rows.next()? {
            let data: Value = row.get(1)?;
            let lines = data["lines"].as_array().unwrap();
            items.push(json!({"peer":module(row.get_ref(0)?.as_str()?),"origin":null,"kind":"imports","line_count":lines.len(),"lines":&lines[..lines.len().min(20)]}));
        }
    }
    Ok(page_json(items, offset, total))
}
fn compact_node(node: &Value) -> Value {
    json!({
        "id": node["id"], "module": node["module"], "language": node["language"],
        "sha256": node["sha256"], "parse_error": node["parse_error"].as_str().map(|text| short_text(text, DETAIL_TEXT)),
    })
}

fn compact_symbol(symbol: &Value) -> Value {
    let mut detail = symbol_location(symbol);
    detail["parent"] = symbol["parent"].clone();
    detail
}

fn symbol_details(symbol: &Value) -> Value {
    let mut result = compact_symbol(symbol);
    for field in ["signature", "docstring", "summary"] {
        if let Some(text) = symbol[field].as_str() {
            result[field] = json!(short_text(text, DETAIL_TEXT));
        }
    }
    result
}

fn short_text(text: &str, max: usize) -> std::borrow::Cow<'_, str> {
    if text.len() <= max {
        text.into()
    } else {
        format!("{}…", &text[..text.floor_char_boundary(max)]).into()
    }
}
