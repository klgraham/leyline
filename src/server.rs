mod browser;
mod inspect;

use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, Seek, Write};
use std::net::Ipv4Addr;
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::repository::Snapshot;
use crate::{Repository, sha256};
use browser::{BrowserIndex, FocusQuery};

const TEXT: &str = "text/plain; charset=utf-8";

struct Publication {
    complete: bool,
    snapshot: Snapshot,
    error: Option<String>,
    graph: OnceLock<FullGraph>,
    browser: Option<Arc<BrowserIndex>>,
    instance: String,
    browser_revision: String,
}

struct FullGraph {
    file: tempfile::NamedTempFile,
    size: usize,
    etag: String,
}

impl Publication {
    fn new(
        snapshot: Snapshot,
        complete: bool,
        error: Option<&str>,
        previous: Option<&Self>,
    ) -> anyhow::Result<Self> {
        let instance = previous.map(|old| old.instance.clone()).unwrap_or_else(|| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            format!("{}-{}", std::process::id(), now.as_nanos())
        });
        let browser_revision = format!(
            "{instance}-{}-{}",
            snapshot.revision,
            sha256(error.unwrap_or_default().as_bytes())
        );
        let browser = if !complete {
            None
        } else if let Some(previous) =
            previous.filter(|old| old.complete && old.snapshot.revision == snapshot.revision)
        {
            previous.browser.clone()
        } else {
            BrowserIndex::new(&snapshot)?.map(Arc::new)
        };
        Ok(Self {
            complete,
            snapshot,
            error: error.map(str::to_owned),
            graph: OnceLock::new(),
            browser,
            instance,
            browser_revision,
        })
    }

    fn full_graph(&self) -> anyhow::Result<&FullGraph> {
        if let Some(graph) = self.graph.get() {
            return Ok(graph);
        }
        let mut file = tempfile::NamedTempFile::new()?;
        {
            let mut out = io::BufWriter::new(&mut file);
            self.snapshot.export(&mut out, self.error.as_deref())?;
            out.flush()?;
        }
        file.rewind()?;
        let mut hash = Sha256::new();
        let size = usize::try_from(io::copy(&mut file, &mut hash)?)?;
        let etag = format!("\"{:x}\"", hash.finalize());
        Ok(self.graph.get_or_init(|| FullGraph { file, size, etag }))
    }
}

pub fn serve(
    repository: Repository,
    port: u16,
    interval: Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let server = Server::http((Ipv4Addr::LOCALHOST, port))?;
    let address = server.server_addr().to_ip().expect("IPv4 loopback address");
    let numeric_host = address.to_string();
    let named_host = format!("localhost:{}", address.port());
    let current = Arc::new((
        Mutex::new(Arc::new(Publication::new(
            repository.snapshot(),
            false,
            None,
            None,
        )?)),
        Condvar::new(),
    ));
    let watcher = Arc::clone(&current);
    let (inspections, jobs) = mpsc::sync_channel::<Request>(16);
    thread::Builder::new()
        .name("leyline-scan".into())
        .spawn(move || watch(repository, watcher, interval, jobs))?;

    // Keep older API clients waiting for a complete graph without tying up the
    // HTTP loop that serves assets, startup status and early symbol searches.
    let (pending, requests) = mpsc::sync_channel::<Request>(32);
    let waiting = current.clone();
    let hosts = [numeric_host.clone(), named_host.clone()];
    thread::Builder::new()
        .name("leyline-initial-requests".into())
        .spawn(move || {
            for request in requests {
                let guard = waiting.0.lock().expect("publication lock");
                let ready = waiting
                    .1
                    .wait_while(guard, |p| !p.complete && p.error.is_none())
                    .expect("publication lock")
                    .clone();
                respond(request, &ready, [&hosts[0], &hosts[1]]);
            }
        })?;

    {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "http://{address}")?;
        stdout.flush()?;
    }
    loop {
        let request = server.recv()?;
        let publication = current.0.lock().expect("publication lock").clone();
        let (path, query) = request.url().split_once('?').unwrap_or((request.url(), ""));
        let polling =
            path == "/api/browser" && BrowserQuery::new(query).get("startup") == Some("1");
        if matches!(path, "/api/browser/impact" | "/api/browser/views")
            && allowed_host(&request, [&numeric_host, &named_host])
            && matches!(request.method(), Method::Get | Method::Head)
            && (publication.complete || publication.error.is_none())
        {
            if let Err(mpsc::TrySendError::Full(request)) = inspections.try_send(request) {
                let _ =
                    request.respond(Response::empty(503).with_header(header("Retry-After", "1")));
            }
            continue;
        }
        if !publication.complete
            && allowed_host(&request, [&numeric_host, &named_host])
            && matches!(request.method(), Method::Get | Method::Head)
            && publication.error.is_none()
            && path.starts_with("/api/")
            && !polling
            && !(path == "/api/browser/search" && publication.snapshot.index.is_some())
        {
            if let Err(mpsc::TrySendError::Full(request)) = pending.try_send(request) {
                let _ =
                    request.respond(Response::empty(503).with_header(header("Retry-After", "1")));
            }
        } else {
            respond(request, &publication, [&numeric_host, &named_host]);
        }
    }
}

type Current = Arc<(Mutex<Arc<Publication>>, Condvar)>;

fn publish(
    current: &Current,
    snapshot: Snapshot,
    complete: bool,
    error: Option<&str>,
) -> anyhow::Result<()> {
    let previous = current.0.lock().expect("publication lock").clone();
    let next = Publication::new(snapshot, complete, error, Some(&previous))?;
    *current.0.lock().expect("publication lock") = Arc::new(next);
    current.1.notify_all();
    Ok(())
}

fn watch(
    mut repository: Repository,
    current: Current,
    interval: Duration,
    jobs: mpsc::Receiver<Request>,
) {
    let mut last_error = None;
    loop {
        let scan = repository.scan_background(&|preview| {
            if let Err(error) = publish(&current, preview, false, None) {
                eprintln!("cannot publish symbols: {error}");
            }
        });
        let result = scan.and_then(|changed| {
            if changed || last_error.is_some() {
                publish(&current, repository.snapshot(), true, None)?;
            }
            Ok(())
        });
        if let Err(error) = result {
            let error = error.to_string();
            if last_error.as_ref() != Some(&error) {
                let previous = current.0.lock().expect("publication lock").clone();
                // Retain the last successfully published snapshot, including its
                // browser index, when either scanning or publication fails.
                if let Err(e) = publish(
                    &current,
                    previous.snapshot.clone(),
                    previous.complete,
                    Some(&error),
                ) {
                    eprintln!("cannot report scan failure: {e}");
                }
                last_error = Some(error);
            }
        } else {
            last_error = None;
        }
        let start = std::time::Instant::now();
        loop {
            let Ok(request) = jobs.recv_timeout(interval.saturating_sub(start.elapsed())) else {
                break;
            };
            let (path, query) = request.url().split_once('?').unwrap_or((request.url(), ""));
            let (status, mime, bytes) = if path == "/api/browser/views" {
                match inspect::views(&repository) {
                    Ok(views) => json_reply(views),
                    Err(error) => (422, Some(TEXT), Cow::Owned(error.to_string().into_bytes())),
                }
            } else if repository.snapshot().index.is_none() {
                (
                    503,
                    Some(TEXT),
                    Cow::Borrowed(b"Index unavailable".as_slice()),
                )
            } else {
                inspect::change(&mut repository, &BrowserQuery::new(query))
            };
            // Impact analysis can refresh the same repository between scheduled scans.
            let published_revision = current
                .0
                .lock()
                .expect("publication lock")
                .snapshot
                .revision;
            if published_revision != repository.revision()
                && let Err(e) = publish(&current, repository.snapshot(), true, None)
            {
                eprintln!("cannot publish impact scan: {e}");
            }
            let response = Response::from_data(bytes.into_owned())
                .with_status_code(status)
                .with_header(header("Content-Type", mime.unwrap_or(TEXT)))
                .with_header(header("Cache-Control", "no-store"))
                .with_header(header("X-Content-Type-Options", "nosniff"));
            let _ = request.respond(response);
            if start.elapsed() >= interval {
                break;
            }
        }
    }
}

fn allowed_host(request: &Request, allowed_hosts: [&str; 2]) -> bool {
    let mut hosts = request
        .headers()
        .iter()
        .filter(|header| header.field.equiv("Host"));
    hosts.next().is_some_and(|host| {
        allowed_hosts
            .iter()
            .any(|allowed| host.value.as_str().eq_ignore_ascii_case(allowed))
    }) && hosts.next().is_none()
}

fn respond(request: Request, publication: &Publication, allowed_hosts: [&str; 2]) {
    let local = allowed_host(&request, allowed_hosts);
    let (path, query) = request.url().split_once('?').unwrap_or((request.url(), ""));
    let mut etag: Option<&str> = None;
    let browser_etag;
    let (status, content_type, body): (u16, Option<&str>, Cow<'_, [u8]>) = if !local {
        (
            400,
            Some(TEXT),
            Cow::Borrowed(b"Use the local server address\n"),
        )
    } else if !matches!(request.method(), Method::Get | Method::Head) {
        (405, Some(TEXT), Cow::Borrowed(b"Method not allowed\n"))
    } else if path.starts_with("/api/") && !publication.complete && publication.error.is_some() {
        (
            503,
            Some(TEXT),
            Cow::Owned(
                publication
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .as_bytes()
                    .to_vec(),
            ),
        )
    } else if path == "/api/browser" && !publication.complete {
        let status = if publication.snapshot.index.is_some() {
            "searchable"
        } else {
            "collecting"
        };
        (202, Some("application/json"), Cow::Owned(serde_json::to_vec(&serde_json::json!({"indexing":status,"revision":publication.snapshot.revision})).unwrap()))
    } else if path == "/api/graph" {
        return serve_full(request, publication, None);
    } else if path == "/api/browser" {
        let query = BrowserQuery::new(query);
        if let Some(offset) = query.offset("offset") {
            browser_etag = format!("\"{}-{offset}\"", publication.browser_revision);
            etag = Some(&browser_etag);
            if unchanged(&request, &browser_etag) {
                (304, None, Cow::Borrowed(b""))
            } else if let Some(browser) = &publication.browser {
                result_reply(browser.module_page(
                    &publication.snapshot,
                    publication.error.as_deref(),
                    offset,
                ))
            } else {
                return serve_full(request, publication, Some(&browser_etag));
            }
        } else {
            invalid_query()
        }
    } else if path == "/api/browser/calls" {
        inspect::calls(&publication.snapshot, &BrowserQuery::new(query))
    } else if matches!(path, "/api/browser/search" | "/api/browser/focus") {
        browser_reply(path, query, publication)
    } else if let Some(digest) = path.strip_prefix("/api/source/") {
        let source=publication.snapshot.db().prepare_cached("SELECT CASE WHEN decodable THEN CAST(coalesce(decoded,raw) AS BLOB) END FROM contents JOIN inputs USING(digest,lang) WHERE digest=? AND lang!='manifest' ORDER BY decodable DESC LIMIT 1")
            .and_then(|mut stmt|stmt.query_row([digest],|r|r.get::<_,Option<Vec<u8>>>(0)).optional());
        match source {
            Ok(Some(Some(bytes))) => (200, Some(TEXT), Cow::Owned(bytes)),
            Ok(Some(None)) => (422, Some(TEXT), Cow::Borrowed(b"Cannot decode source\n")),
            Ok(None) => (
                404,
                Some(TEXT),
                Cow::Borrowed(b"Source revision unavailable\n"),
            ),
            Err(e) => error_reply(e),
        }
    } else if let Some((content_type, asset)) = asset(path) {
        (200, Some(content_type), Cow::Borrowed(asset))
    } else {
        (404, Some(TEXT), Cow::Borrowed(b"Not found\n"))
    };
    let mut headers = vec![
        header("Cache-Control", "no-store"),
        header("X-Content-Type-Options", "nosniff"),
        header(
            "Content-Security-Policy",
            "default-src 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
    ];
    if let Some(content_type) = content_type {
        headers.push(header("Content-Type", content_type));
    }
    if let Some(etag) = etag {
        headers.push(header("ETag", etag));
    }
    if matches!(
        path,
        "/api/browser" | "/api/browser/search" | "/api/browser/focus"
    ) {
        headers.push(header("X-Leyline-Instance", &publication.instance));
    }
    if status == 405 {
        headers.push(header("Allow", "GET, HEAD"));
    }
    let response = Response::new(
        StatusCode(status),
        headers,
        body.as_ref(),
        Some(body.len()),
        None,
    )
    .with_chunked_threshold(usize::MAX);
    let _ = request.respond(response);
}

fn unchanged(request: &Request, etag: &str) -> bool {
    request
        .headers()
        .iter()
        .any(|header| header.field.equiv("If-None-Match") && header.value.as_str() == etag)
}

struct BrowserQuery<'a>(HashMap<Cow<'a, str>, Cow<'a, str>>);

impl<'a> BrowserQuery<'a> {
    fn new(query: &'a str) -> Self {
        Self(form_urlencoded::parse(query.as_bytes()).collect())
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(Cow::as_ref)
    }

    fn offset(&self, key: &str) -> Option<usize> {
        self.get(key).map_or(Some(0), |value| value.parse().ok())
    }

    fn focus(&self) -> Option<FocusQuery<'_>> {
        Some(FocusQuery {
            id: self.get("id").filter(|id| !id.is_empty())?,
            members_offset: self.offset("members_offset")?,
            incoming_offset: self.offset("incoming_offset")?,
            outgoing_offset: self.offset("outgoing_offset")?,
            local_outgoing_offset: self.offset("local_outgoing_offset")?,
        })
    }
}

type BrowserReply = (u16, Option<&'static str>, Cow<'static, [u8]>);

fn json_reply(value: serde_json::Value) -> BrowserReply {
    let bytes = serde_json::to_vec(&value).expect("serializable browser response");
    (200, Some("application/json"), Cow::Owned(bytes))
}

fn invalid_query() -> BrowserReply {
    (400, Some(TEXT), Cow::Borrowed(b"Invalid browser query\n"))
}

fn browser_reply(path: &str, query: &str, publication: &Publication) -> BrowserReply {
    let params = BrowserQuery::new(query);
    if path == "/api/browser/search" {
        let Some((query, offset)) = params
            .get("query")
            .filter(|query| query.len() <= 1024)
            .zip(params.offset("offset"))
        else {
            return invalid_query();
        };
        result_reply(BrowserIndex::search(
            &publication.snapshot,
            query,
            offset,
            publication.complete,
        ))
    } else {
        let Some(browser) = &publication.browser else {
            return (
                404,
                Some(TEXT),
                Cow::Borrowed(b"Browser pagination unavailable\n"),
            );
        };
        let Some(query) = params.focus() else {
            return invalid_query();
        };
        match browser.focus(&publication.snapshot, query) {
            Ok(Some(v)) => json_reply(v),
            Ok(None) => (404, Some(TEXT), Cow::Borrowed(b"Symbol unavailable\n")),
            Err(e) => error_reply(e),
        }
    }
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("ASCII HTTP header")
}

fn asset(path: &str) -> Option<(&'static str, &'static [u8])> {
    match path {
        "/" => Some((
            "text/html; charset=utf-8",
            include_bytes!("../web/index.html"),
        )),
        "/icon.svg" => Some(("image/svg+xml", include_bytes!("../web/icon.svg"))),
        "/app.js" => Some((
            "text/javascript; charset=utf-8",
            include_bytes!("../web/app.js"),
        )),
        "/inspect.js" => Some((
            "text/javascript; charset=utf-8",
            include_bytes!("../web/inspect.js"),
        )),
        "/ui.js" => Some((
            "text/javascript; charset=utf-8",
            include_bytes!("../web/ui.js"),
        )),
        "/graph.js" => Some((
            "text/javascript; charset=utf-8",
            include_bytes!("../web/graph.js"),
        )),
        "/style.css" => Some((
            "text/css; charset=utf-8",
            include_bytes!("../web/style.css"),
        )),
        _ => None,
    }
}

fn result_reply(value: anyhow::Result<serde_json::Value>) -> BrowserReply {
    match value {
        Ok(v) => json_reply(v),
        Err(e) => error_reply(e),
    }
}
fn error_reply(error: impl std::fmt::Display) -> BrowserReply {
    eprintln!("cannot read index: {error}");
    (500, Some(TEXT), Cow::Borrowed(b"Cannot read index\n"))
}
fn serve_full(request: Request, publi: &Publication, browser_etag: Option<&str>) {
    let graph = match publi.full_graph() {
        Ok(g) => g,
        Err(e) => {
            let _ = request.respond(Response::from_string(e.to_string()).with_status_code(500));
            return;
        }
    };
    let etag = browser_etag.unwrap_or(&graph.etag);
    let mut headers: Vec<_> = vec![
        header("ETag", etag),
        header("Cache-Control", "no-store"),
        header("X-Content-Type-Options", "nosniff"),
        header(
            "Content-Security-Policy",
            "default-src 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
    ];
    if browser_etag.is_some() {
        headers.push(header("X-Leyline-Instance", &publi.instance));
    }
    if unchanged(&request, etag) {
        let _ = request.respond(Response::new(
            StatusCode(304),
            headers,
            io::empty(),
            Some(0),
            None,
        ));
        return;
    }
    headers.push(header("Content-Type", "application/json"));
    match graph.file.reopen() {
        Ok(file) => {
            let _ = request.respond(
                Response::new(StatusCode(200), headers, file, Some(graph.size), None)
                    .with_chunked_threshold(usize::MAX),
            );
        }
        Err(e) => {
            let _ = request.respond(Response::from_string(e.to_string()).with_status_code(500));
        }
    }
}
