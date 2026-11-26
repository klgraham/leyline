use super::{BrowserQuery, BrowserReply, error_reply, invalid_query, json_reply, result_reply};
use crate::{Repository, impact, repository::Snapshot, storage};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{io::Read, path::Path};

const PAGE: usize = 50;

/// Repository views name a graph operation and the declarations it applies to.
#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct View {
    title: String,
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    symbol: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    query: CallQuery,
}

#[derive(Clone, Copy, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum CallQuery {
    Callers,
    ExternalCallers,
    Callees,
}

pub(super) fn views(repository: &Repository) -> anyhow::Result<Value> {
    let Some(file) = repository.open_source(Path::new(".leyline/views.json"))? else {
        return Ok(json!([]));
    };
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() <= 65536, ".leyline/views.json exceeds 64 KiB");
    let views: Vec<View> = serde_json::from_slice(&bytes)?;
    let mut titles = std::collections::HashSet::new();
    for view in &views {
        anyhow::ensure!(
            !view.title.trim().is_empty() && titles.insert(&view.title),
            "Each custom view needs a unique, nonempty title"
        );
    }
    Ok(json!(views))
}

pub(super) fn calls(snapshot: &Snapshot, params: &BrowserQuery<'_>) -> BrowserReply {
    let Some(((id, query), offset)) = params
        .get("id")
        .zip(params.get("query"))
        .zip(params.offset("offset"))
    else {
        return invalid_query();
    };
    let Ok(query) = serde_json::from_value::<CallQuery>(json!(query)) else {
        return invalid_query();
    };
    result_reply(call_page(snapshot, id, query, offset))
}

fn call_page(
    snapshot: &Snapshot,
    id: &str,
    query: CallQuery,
    offset: usize,
) -> anyhow::Result<Value> {
    let db = snapshot.db();
    let (endpoint, peer) = match query {
        CallQuery::Callees => ("src", "dst"),
        _ => ("dst", "src"),
    };
    let scope = if matches!(query, CallQuery::ExternalCallers) {
        "AND p.file != s.file"
    } else {
        ""
    };
    let joins = format!(
        "FROM symbols s JOIN refs r ON r.{endpoint}=s.key JOIN symbols p ON p.key=r.{peer}
        WHERE s.id=?1 AND r.kind='calls' {scope}"
    );
    let total = storage::count(&db, &format!("SELECT count(*) {joins}"), [id])?;
    let sql = format!("SELECT p.data, (SELECT line FROM sites WHERE edge=r.key ORDER BY ord LIMIT 1) AS first_line, r.n
        {joins} ORDER BY first_line,p.id LIMIT ?2 OFFSET ?3");
    let mut stmt = db.prepare_cached(&sql)?;
    let sql_offset = i64::try_from(offset).unwrap_or(i64::MAX);
    let items = stmt
        .query_map(params![id, PAGE, sql_offset], |row| {
            Ok(json!({
                "peer": crate::query::symbol_location(&row.get(0)?),
                "line": row.get::<_, Option<usize>>(1)?,
                "count": row.get::<_, usize>(2)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(
        json!({"revision":snapshot.revision,"total":total,"offset":offset,"page_size":PAGE,
        "next_offset":crate::query::next_offset(offset,items.len(),total),"items":items}),
    )
}

pub(super) fn change(repository: &mut Repository, params: &BrowserQuery<'_>) -> BrowserReply {
    let Some(offset) = params.offset("offset") else {
        return invalid_query();
    };
    if params.get("side").is_none() {
        return match impact::analyze_page(repository, "HEAD", impact::DEFAULT_DEPTH, offset, PAGE) {
            Ok(mut report) => {
                report["revision"] = json!(repository.revision());
                json_reply(report)
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => (
                422,
                Some(super::TEXT),
                b"Git changes require a HEAD commit to compare with the working tree."
                    .as_slice()
                    .into(),
            ),
            Err(e) => error_reply(e),
        };
    }
    let Some((side, id)) = params.get("side").zip(params.get("id")) else {
        return invalid_query();
    };
    let snapshot = repository.snapshot();
    let base_index;
    let db = match side {
        "base" => {
            let Some(commit) = params
                .get("commit")
                .filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|c| c.is_ascii_hexdigit()))
            else {
                return invalid_query();
            };
            base_index = match impact::base_index(repository, commit) {
                Ok(index) => index,
                Err(e) => return error_reply(e),
            };
            base_index.read()
        }
        "worktree"
            if params.get("revision").and_then(|s| s.parse().ok()) == Some(snapshot.revision) =>
        {
            snapshot.db()
        }
        "worktree" => {
            return (
                409,
                Some(super::TEXT),
                "The working tree changed. Reopen the change from Git changes."
                    .as_bytes()
                    .into(),
            );
        }
        _ => return invalid_query(),
    };
    let symbol = match storage::value(&db, "SELECT data FROM symbols WHERE id=?", [id]) {
        Ok(Some(symbol)) => symbol,
        Ok(None) => {
            return (
                404,
                Some(super::TEXT),
                b"Definition unavailable in this snapshot".as_slice().into(),
            );
        }
        Err(e) => return error_reply(e),
    };
    if let Some(line) = params.get("line") {
        let Some(line) = line.parse::<usize>().ok().filter(|&n| n > 0) else {
            return invalid_query();
        };
        return result_reply((|| {
            let file = symbol["file"].as_str().unwrap_or_default();
            let (text, _) = storage::source_text(&db, file)?
                .ok_or_else(|| anyhow::anyhow!("Source unavailable"))?;
            let first = line.saturating_sub(4).max(1);
            let lines = text.lines().skip(first - 1).take(9).collect::<Vec<_>>();
            Ok(json!({"file":file,"first":first,"line":line,"lines":lines}))
        })());
    }
    result_reply(impact::symbol_dependents(&db, id, offset, PAGE))
}
