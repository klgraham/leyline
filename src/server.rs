mod browser;

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, Write};
use std::net::Ipv4Addr;
use std::sync::{Arc, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::repository::Snapshot;
use crate::{Repository, sha256};
use browser::{BrowserIndex, FocusQuery};

const TEXT: &str = "text/plain; charset=utf-8";

struct Publication {
    snapshot: Snapshot,
    error: Option<String>,
    graph: OnceLock<FullGraph>,
    browser: Option<Arc<BrowserIndex>>,
    instance: String,
    browser_revision: String,
    sources: HashMap<String, Option<Arc<str>>>,
}

struct FullGraph {
    json: Vec<u8>,
    etag: String,
}

impl Publication {
    fn new(repository: &Repository, error: Option<&str>, previous: Option<&Self>) -> Self {
        let snapshot = repository.snapshot();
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
        let browser = if let Some(previous) =
            previous.filter(|old| old.snapshot.revision == snapshot.revision)
        {
            previous.browser.clone()
        } else {
            BrowserIndex::needed(&snapshot).then(|| Arc::new(BrowserIndex::build(&snapshot)))
        };
        let mut sources = HashMap::new();
        for (digest, source) in repository.sources() {
            if let Some(text) = source {
                sources.insert(digest.to_owned(), Some(Arc::clone(text)));
            } else {
                sources.entry(digest.to_owned()).or_insert(None);
            }
        }
        Self {
            snapshot,
            error: error.map(str::to_owned),
            graph: OnceLock::new(),
            browser,
            instance,
            browser_revision,
            sources,
        }
    }

    fn full_graph(&self) -> &FullGraph {
        self.graph.get_or_init(|| {
            let json = serde_json::to_vec(&self.snapshot.view(self.error.as_deref()))
                .expect("serializable snapshot");
            let etag = format!("\"{}\"", sha256(&json));
            FullGraph { json, etag }
        })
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
    let current = Arc::new(RwLock::new(Arc::new(Publication::new(
        &repository,
        None,
        None,
    ))));
    let watcher = Arc::clone(&current);
    thread::Builder::new()
        .name("leyline-scan".to_owned())
        .spawn(move || watch(repository, watcher, interval))?;

    {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "http://{address}")?;
        stdout.flush()?;
    }
    loop {
        let request = server.recv()?;
        let publication = Arc::clone(&current.read().expect("publication lock"));
        respond(request, &publication, [&numeric_host, &named_host]);
    }
}

fn watch(mut repository: Repository, current: Arc<RwLock<Arc<Publication>>>, interval: Duration) {
    let mut last_error = None;
    loop {
        thread::sleep(interval);
        let error = match repository.scan() {
            Ok(changed) if changed || last_error.is_some() => None,
            Ok(_) => continue,
            Err(error) => {
                let error = error.to_string();
                if last_error.as_ref() == Some(&error) {
                    continue;
                }
                Some(error)
            }
        };
        let previous = Arc::clone(&current.read().expect("publication lock"));
        let next = Arc::new(Publication::new(
            &repository,
            error.as_deref(),
            Some(&previous),
        ));
        *current.write().expect("publication lock") = next;
        last_error = error;
    }
}

fn respond(request: Request, publication: &Publication, allowed_hosts: [&str; 2]) {
    let mut hosts = request
        .headers()
        .iter()
        .filter(|header| header.field.equiv("Host"));
    let local = hosts.next().is_some_and(|host| {
        allowed_hosts
            .iter()
            .any(|allowed| host.value.as_str().eq_ignore_ascii_case(allowed))
    }) && hosts.next().is_none();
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
    } else if path == "/api/graph" {
        let graph = publication.full_graph();
        etag = Some(&graph.etag);
        if unchanged(&request, &graph.etag) {
            (304, None, Cow::Borrowed(b""))
        } else {
            (200, Some("application/json"), Cow::Borrowed(&graph.json))
        }
    } else if path == "/api/browser" {
        let query = BrowserQuery::new(query);
        if let Some(offset) = query.offset("offset") {
            browser_etag = format!("\"{}-{offset}\"", publication.browser_revision);
            etag = Some(&browser_etag);
            if unchanged(&request, &browser_etag) {
                (304, None, Cow::Borrowed(b""))
            } else if let Some(browser) = &publication.browser {
                json_reply(browser.module_page(
                    &publication.snapshot,
                    publication.error.as_deref(),
                    offset,
                ))
            } else {
                (
                    200,
                    Some("application/json"),
                    Cow::Borrowed(&publication.full_graph().json),
                )
            }
        } else {
            invalid_query()
        }
    } else if matches!(path, "/api/browser/search" | "/api/browser/focus") {
        browser_reply(path, query, publication)
    } else if let Some(digest) = path.strip_prefix("/api/source/") {
        match publication.sources.get(digest) {
            Some(Some(source)) => (200, Some(TEXT), Cow::Borrowed(source.as_bytes())),
            Some(None) => (422, Some(TEXT), Cow::Borrowed(b"Cannot decode source\n")),
            None => (
                404,
                Some(TEXT),
                Cow::Borrowed(b"Source revision unavailable\n"),
            ),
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
    let Some(browser) = &publication.browser else {
        return (
            404,
            Some(TEXT),
            Cow::Borrowed(b"Browser pagination unavailable\n"),
        );
    };
    let params = BrowserQuery::new(query);
    if path == "/api/browser/search" {
        let Some((query, offset)) = params
            .get("query")
            .filter(|query| query.len() <= 1024)
            .zip(params.offset("offset"))
        else {
            return invalid_query();
        };
        json_reply(browser.search(&publication.snapshot, query, offset))
    } else {
        let Some(query) = params.focus() else {
            return invalid_query();
        };
        browser.focus(&publication.snapshot, query).map_or(
            (404, Some(TEXT), Cow::Borrowed(b"Symbol unavailable\n")),
            json_reply,
        )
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
