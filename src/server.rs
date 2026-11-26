use std::collections::HashMap;
use std::io::{self, Write};
use std::net::Ipv4Addr;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::Duration;

use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::{Repository, sha256};

const TEXT: &str = "text/plain; charset=utf-8";

struct Publication {
    graph: Vec<u8>,
    etag: String,
    sources: HashMap<String, Option<Vec<u8>>>,
}

impl Publication {
    fn new(repository: &Repository, error: Option<&str>) -> Self {
        let graph = repository.encode(error);
        let etag = format!("\"{}\"", sha256(&graph));
        let mut sources = HashMap::new();
        for (digest, source) in repository.sources() {
            if let Some(text) = source {
                sources.insert(digest.to_owned(), Some(text.as_bytes().to_vec()));
            } else {
                sources.entry(digest.to_owned()).or_insert(None);
            }
        }
        Self {
            graph,
            etag,
            sources,
        }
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
    let current = Arc::new(RwLock::new(Arc::new(Publication::new(&repository, None))));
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
        let next = Arc::new(Publication::new(&repository, error.as_deref()));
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
    let path = request.url().split('?').next().unwrap_or_default();
    let mut etag = None;
    let (status, content_type, body): (u16, Option<&str>, &[u8]) = if !local {
        (400, Some(TEXT), b"Use the local server address\n")
    } else if !matches!(request.method(), Method::Get | Method::Head) {
        (405, Some(TEXT), b"Method not allowed\n")
    } else if path == "/api/graph" {
        etag = Some(publication.etag.as_str());
        let unchanged = request.headers().iter().any(|header| {
            header.field.equiv("If-None-Match") && header.value.as_str() == publication.etag
        });
        if unchanged {
            (304, None, b"")
        } else {
            (200, Some("application/json"), &publication.graph)
        }
    } else if let Some(digest) = path.strip_prefix("/api/source/") {
        match publication.sources.get(digest) {
            Some(Some(source)) => (200, Some(TEXT), source),
            Some(None) => (422, Some(TEXT), b"Cannot decode source\n"),
            None => (404, Some(TEXT), b"Source revision unavailable\n"),
        }
    } else if let Some((content_type, asset)) = asset(path) {
        (200, Some(content_type), asset)
    } else {
        (404, Some(TEXT), b"Not found\n")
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
    if status == 405 {
        headers.push(header("Allow", "GET, HEAD"));
    }
    let response = Response::new(StatusCode(status), headers, body, Some(body.len()), None)
        .with_chunked_threshold(usize::MAX);
    let _ = request.respond(response);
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
