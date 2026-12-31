use crate::allowlist::{is_allowed, normalize_host};
use crate::cache_key::{redacted_path_and_query, CacheKey};
use crate::config::{Config, UnknownHostPolicy};
use crate::metrics::{ActivityEvent, Metrics};
use crate::observation::{Observation, ObservationLog};
use crate::panel::PANEL_HTML;
use crate::range::parse_range;
use crate::software::{version_path, Catalog};
use crate::store::{now, ObjectMeta, Store};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerKind {
    Proxy,
    Management,
}

pub struct AppState {
    pub config: Config,
    pub store: Store,
    pub observations: ObservationLog,
    fills: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    pub metrics: Metrics,
}

impl AppState {
    pub fn new(config: Config) -> Self {
        let store = Store::new(config.cache_dir.clone());
        let observations = ObservationLog::new(config.observation_log.clone());
        let metrics = Metrics::load(config.metrics_path.clone());
        Self {
            config,
            store,
            observations,
            fills: Mutex::new(HashMap::new()),
            metrics,
        }
    }

    fn fill_lock(&self, key: &CacheKey) -> Arc<Mutex<()>> {
        let mut fills = self.fills.lock().unwrap_or_else(|e| e.into_inner());
        fills
            .entry(key.as_str().to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

pub fn serve(config: Config) -> io::Result<()> {
    fs::create_dir_all(&config.cache_dir)?;
    fs::create_dir_all(&config.software_dir)?;
    let state = Arc::new(AppState::new(config));
    let proxy = TcpListener::bind(state.config.proxy_listen)?;
    let management = TcpListener::bind(state.config.management_listen)?;
    eprintln!(
        "cache-meshy proxy listening on {}, management on {}",
        state.config.proxy_listen, state.config.management_listen
    );
    let management_state = state.clone();
    thread::spawn(move || accept_loop(management, management_state, ListenerKind::Management));
    accept_loop(proxy, state, ListenerKind::Proxy)
}

pub fn accept_loop(
    listener: TcpListener,
    state: Arc<AppState>,
    kind: ListenerKind,
) -> io::Result<()> {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let state = state.clone();
                thread::spawn(move || {
                    if let Err(error) = handle_connection(stream, &state, kind) {
                        eprintln!("connection error: {error}");
                    }
                });
            }
            Err(error) => eprintln!("accept error: {error}"),
        }
    }
    Ok(())
}

#[derive(Debug)]
struct Request {
    method: String,
    target: String,
    headers: HashMap<String, String>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

fn read_request(stream: &TcpStream) -> io::Result<Option<Request>> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    if reader.read_line(&mut first)? == 0 {
        return Ok(None);
    }
    if first.len() > 8192 {
        return Err(invalid("request line too long"));
    }
    let parts: Vec<&str> = first.split_whitespace().collect();
    if parts.len() != 3 || !parts[2].starts_with("HTTP/1.") {
        return Err(invalid("invalid HTTP request line"));
    }
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if line.len() > 8192 || headers.len() > 128 {
            return Err(invalid("request headers too large"));
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| invalid("invalid HTTP header"))?;
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
    }
    if headers
        .get("content-length")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
        > 0
    {
        return Err(invalid("request bodies are not supported by this cache"));
    }
    Ok(Some(Request {
        method: parts[0].to_ascii_uppercase(),
        target: parts[1].to_owned(),
        headers,
    }))
}

fn handle_connection(
    mut stream: TcpStream,
    state: &AppState,
    kind: ListenerKind,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let Some(request) = read_request(&stream)? else {
        return Ok(());
    };
    // Panel/API/health polling must not make the service look busy; count
    // proxy work and explicit software downloads as active use.
    let _active = match kind {
        ListenerKind::Management
            if request
                .target
                .split('?')
                .next()
                .is_some_and(|path| path.starts_with("/software/")) =>
        {
            Some(state.metrics.active_management())
        }
        ListenerKind::Management => None,
        ListenerKind::Proxy => Some(state.metrics.active_proxy()),
    };
    match kind {
        ListenerKind::Management => handle_management(&mut stream, state, &request),
        ListenerKind::Proxy => handle_proxy(&mut stream, state, &request),
    }
}

fn handle_management(
    stream: &mut TcpStream,
    state: &AppState,
    request: &Request,
) -> io::Result<()> {
    if request.method != "GET" && request.method != "HEAD" {
        return send_text(
            stream,
            405,
            "Method Not Allowed",
            "method not allowed\n",
            &[],
        )
        .map(|_| ());
    }
    let path = request.target.split('?').next().unwrap_or("/");
    if path == "/healthz" {
        return send_text(stream, 200, "OK", "ok\n", &[]).map(|_| ());
    }
    if !authorized(state, request) {
        return send_text(
            stream,
            401,
            "Unauthorized",
            "management token required\n",
            &[("WWW-Authenticate", "Bearer")],
        )
        .map(|_| ());
    }
    match path {
        "/" | "/panel" => send_bytes(
            stream,
            200,
            "OK",
            PANEL_HTML.as_bytes(),
            &[
                ("Content-Type", "text/html; charset=utf-8"),
                ("Cache-Control", "no-store"),
                ("X-Content-Type-Options", "nosniff"),
                (
                    "Content-Security-Policy",
                    "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src data:",
                ),
            ],
            request.method == "HEAD",
        )
        .map(|_| ()),
        "/status" | "/api/metrics" => {
            let body = metrics_json(state).to_string();
            send_bytes(
                stream,
                200,
                "OK",
                body.as_bytes(),
                &[
                    ("Content-Type", "application/json"),
                    ("Cache-Control", "no-store"),
                    ("X-Content-Type-Options", "nosniff"),
                ],
                request.method == "HEAD",
            )
            .map(|_| ())
        }
        _ if path.starts_with("/software/") => serve_software(stream, state, request, path),
        _ => send_text(stream, 404, "Not Found", "not found\n", &[]).map(|_| ()),
    }
}

fn authorized(state: &AppState, request: &Request) -> bool {
    let Some(expected) = state.config.management_token.as_deref() else {
        return true;
    };
    request.header("x-cache-meshy-token") == Some(expected)
        || request
            .header("authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            == Some(expected)
}

fn metrics_json(state: &AppState) -> serde_json::Value {
    let snapshot = state.metrics.snapshot();
    let catalog = Catalog::load(&state.config.catalog_path).unwrap_or_default();
    let mut software_versions = 0_u64;
    let mut software_files_present = 0_u64;
    let mut software_stored_bytes = 0_u64;
    for app in &catalog.apps {
        for version in &app.versions {
            software_versions += 1;
            let path = version_path(&state.config.software_dir, app, version);
            if let Ok(metadata) = fs::metadata(path) {
                software_files_present += 1;
                software_stored_bytes += metadata.len();
            }
        }
    }
    let cached_objects = state.store.list().map(|v| v.len()).unwrap_or(0);
    let cached_bytes = state.store.usage_bytes().unwrap_or(0);
    let mut value = serde_json::to_value(&snapshot).unwrap_or_else(|_| serde_json::json!({}));
    if let Some(object) = value.as_object_mut() {
        object.remove("hosts");
        object.insert("service".to_owned(), serde_json::json!("cache-meshy"));
        object.insert(
            "version".to_owned(),
            serde_json::json!(env!("CARGO_PKG_VERSION")),
        );
        object.insert("healthy".to_owned(), serde_json::json!(true));
        object.insert(
            "cached_objects".to_owned(),
            serde_json::json!(cached_objects),
        );
        object.insert("cached_bytes".to_owned(), serde_json::json!(cached_bytes));
        object.insert(
            "software_apps".to_owned(),
            serde_json::json!(catalog.apps.len()),
        );
        object.insert(
            "software_versions".to_owned(),
            serde_json::json!(software_versions),
        );
        object.insert(
            "software_files_present".to_owned(),
            serde_json::json!(software_files_present),
        );
        object.insert(
            "software_stored_bytes".to_owned(),
            serde_json::json!(software_stored_bytes),
        );
        object.insert(
            "quotas".to_owned(),
            serde_json::json!({
                "microsoft_bytes": state.config.quotas.microsoft_bytes,
                "software_bytes": state.config.quotas.software_bytes,
                "total_bytes": state.config.quotas.total_bytes,
            }),
        );
        // Backward-compatible names from the first /status response.
        object.insert(
            "requests".to_owned(),
            serde_json::json!(snapshot.counters.total_requests),
        );
    }
    value
}

fn serve_software(
    stream: &mut TcpStream,
    state: &AppState,
    request: &Request,
    path: &str,
) -> io::Result<()> {
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if parts.len() != 4 {
        return send_text(stream, 404, "Not Found", "not found\n", &[]).map(|_| ());
    }
    let catalog = match Catalog::load(&state.config.catalog_path) {
        Ok(catalog) => catalog,
        Err(error) => {
            record_software(state, stream, request, path, "SOFTWARE-ERROR", 500, 0);
            return send_text(stream, 500, "Internal Server Error", &error, &[]).map(|_| ());
        }
    };
    let Some((app, version)) = catalog.find(parts[1], parts[2]) else {
        record_software(state, stream, request, path, "SOFTWARE-ERROR", 404, 0);
        return send_text(stream, 404, "Not Found", "not found\n", &[]).map(|_| ());
    };
    if version.filename != parts[3] {
        record_software(state, stream, request, path, "SOFTWARE-ERROR", 404, 0);
        return send_text(stream, 404, "Not Found", "not found\n", &[]).map(|_| ());
    }
    let file_path = version_path(&state.config.software_dir, app, version);
    if !file_path.exists() {
        record_software(state, stream, request, path, "SOFTWARE-ERROR", 404, 0);
        return send_text(
            stream,
            404,
            "Not Found",
            "installer not downloaded yet\n",
            &[],
        )
        .map(|_| ());
    }
    let sent = serve_file(
        stream,
        &file_path,
        version.size_bytes,
        request.header("range"),
        request.method == "HEAD",
        "application/octet-stream",
        "SOFTWARE",
    )?;
    record_software(
        state,
        stream,
        request,
        path,
        "SOFTWARE",
        if request.header("range").is_some() {
            206
        } else {
            200
        },
        sent,
    );
    Ok(())
}

fn record_software(
    state: &AppState,
    stream: &TcpStream,
    request: &Request,
    path: &str,
    result: &str,
    status: u16,
    sent: u64,
) {
    state.metrics.record(
        ActivityEvent {
            timestamp: now(),
            client: stream
                .peer_addr()
                .map(|a| a.to_string())
                .unwrap_or_else(|_| "unknown".to_owned()),
            method: request.method.clone(),
            host: "software-repository".to_owned(),
            path_and_query: redacted_path_and_query(path),
            result: result.to_owned(),
            status,
            bytes_sent: sent,
        },
        false,
    );
}

fn handle_proxy(stream: &mut TcpStream, state: &AppState, request: &Request) -> io::Result<()> {
    let client = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".to_owned());
    let (host, path) = match parse_proxy_target(request) {
        Ok(value) => value,
        Err(error) => {
            let sent = send_text(stream, 400, "Bad Request", &format!("{error}\n"), &[])?;
            log(state, &client, request, "", "/", false, "ERROR", 400, sent);
            return Ok(());
        }
    };
    if request.method != "GET" && request.method != "HEAD" {
        let sent = send_text(
            stream,
            405,
            "Method Not Allowed",
            "only GET and HEAD\n",
            &[],
        )?;
        log(
            state,
            &client,
            request,
            &host,
            &path,
            is_allowed(&state.config.microsoft_hosts, &host),
            "REJECTED",
            405,
            sent,
        );
        return Ok(());
    }
    let candidate = is_allowed(&state.config.microsoft_hosts, &host);
    if !candidate && state.config.unknown_host_policy == UnknownHostPolicy::Reject {
        let sent = send_text(stream, 403, "Forbidden", "host is not allowlisted\n", &[])?;
        log(
            state, &client, request, &host, &path, false, "REJECTED", 403, sent,
        );
        return Ok(());
    }

    let key = CacheKey::new("microsoft", &host, &path, None);
    if candidate && request.method == "GET" {
        if let Some(sent) = try_serve_cached(stream, state, request, &key)? {
            let _ = state.store.touch(&key);
            log(
                state, &client, request, &host, &path, true, "HIT", 200, sent,
            );
            return Ok(());
        }
    }

    // Coalesce simultaneous full-object fills. Followers wait, then re-check
    // the completed object instead of downloading the same bytes again.
    let fill_lock = if candidate && request.method == "GET" && request.header("range").is_none() {
        Some(state.fill_lock(&key))
    } else {
        None
    };
    let _fill_guard = fill_lock
        .as_ref()
        .map(|lock| lock.lock().unwrap_or_else(|e| e.into_inner()));
    if candidate && request.method == "GET" {
        if let Some(sent) = try_serve_cached(stream, state, request, &key)? {
            log(
                state, &client, request, &host, &path, true, "HIT", 200, sent,
            );
            return Ok(());
        }
    }

    match fetch_upstream(
        stream,
        state,
        request,
        &host,
        &path,
        candidate.then_some(&key),
    ) {
        Ok((status, sent, cached)) => {
            log(
                state,
                &client,
                request,
                &host,
                &path,
                candidate,
                if cached {
                    "MISS-STORED"
                } else if candidate {
                    "MISS"
                } else {
                    "PASSTHROUGH"
                },
                status,
                sent,
            );
            Ok(())
        }
        Err(error) => {
            let sent = send_text(
                stream,
                502,
                "Bad Gateway",
                &format!("upstream fetch failed: {error}\n"),
                &[],
            )?;
            log(
                state, &client, request, &host, &path, candidate, "ERROR", 502, sent,
            );
            Ok(())
        }
    }
}

fn try_serve_cached(
    stream: &mut TcpStream,
    state: &AppState,
    request: &Request,
    key: &CacheKey,
) -> io::Result<Option<u64>> {
    let Some((meta, path)) = state.store.get(key)? else {
        return Ok(None);
    };
    let sent = serve_file(
        stream,
        &path,
        meta.length,
        request.header("range"),
        false,
        meta.content_type
            .as_deref()
            .unwrap_or("application/octet-stream"),
        "HIT",
    )?;
    Ok(Some(sent))
}

fn parse_proxy_target(request: &Request) -> Result<(String, String), String> {
    if let Some(rest) = request.target.strip_prefix("http://") {
        let (host, path) = match rest.split_once('/') {
            Some((host, path)) => (host, format!("/{path}")),
            None => (rest, "/".to_owned()),
        };
        if host.is_empty() {
            return Err("missing upstream host".to_owned());
        }
        return Ok((normalize_host(host), path));
    }
    if request.target.starts_with("https://") || request.method == "CONNECT" {
        return Err("HTTPS interception is not supported".to_owned());
    }
    let host = request
        .header("host")
        .ok_or_else(|| "missing Host header".to_owned())?;
    let path = if request.target.starts_with('/') {
        request.target.clone()
    } else {
        format!("/{}", request.target)
    };
    Ok((normalize_host(host), path))
}

fn fetch_upstream(
    client: &mut TcpStream,
    state: &AppState,
    request: &Request,
    host: &str,
    path: &str,
    cache_key: Option<&CacheKey>,
) -> io::Result<(u16, u64, bool)> {
    let timeout = Duration::from_secs(state.config.upstream_timeout_seconds);
    let addresses: Vec<_> = (host, state.config.upstream_port)
        .to_socket_addrs()?
        .collect();
    if addresses.is_empty() {
        return Err(invalid("upstream host did not resolve"));
    }
    // Microsoft CDN names answer with both A and AAAA records. On an
    // IPv4-only LAN the first address may be unreachable IPv6, so try
    // every resolved address instead of failing on the first one.
    let mut upstream = None;
    let mut last_error = None;
    for address in &addresses {
        match TcpStream::connect_timeout(address, timeout) {
            Ok(stream) => {
                upstream = Some(stream);
                break;
            }
            Err(error) => last_error = Some(error),
        }
    }
    let mut upstream = match upstream {
        Some(stream) => stream,
        None => return Err(last_error.expect("at least one address was tried")),
    };
    upstream.set_read_timeout(Some(timeout))?;
    upstream.set_write_timeout(Some(timeout))?;

    let mut outgoing = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nAccept-Encoding: identity\r\nConnection: close\r\n",
        request.method, path, host
    );
    if let Some(range) = request.header("range") {
        outgoing.push_str(&format!("Range: {range}\r\n"));
    }
    if let Some(user_agent) = request.header("user-agent") {
        outgoing.push_str(&format!("User-Agent: {user_agent}\r\n"));
    }
    outgoing.push_str("\r\n");
    upstream.write_all(outgoing.as_bytes())?;

    let mut reader = BufReader::new(upstream);
    let (status, reason, headers) = read_response_head(&mut reader)?;
    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<u64>().ok());
    let chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let encoded = headers
        .get("content-encoding")
        .is_some_and(|v| !v.eq_ignore_ascii_case("identity"));

    let can_store = cache_key.is_some()
        && request.method == "GET"
        && request.header("range").is_none()
        && status == 200
        && content_length.is_some()
        && !encoded
        && content_length.unwrap_or(0) <= state.config.quotas.microsoft_bytes;
    let mut temp_file = None;
    let mut temp_path = None;
    if can_store {
        let path = state.store.temp_path(cache_key.expect("checked"))?;
        temp_file = Some(File::create(&path)?);
        temp_path = Some(path);
    }

    let mut response_head = format!("HTTP/1.1 {status} {reason}\r\n");
    for name in [
        "content-type",
        "etag",
        "last-modified",
        "content-range",
        "accept-ranges",
        // Without Location a CDN redirect reaches the client as a dead
        // 3xx with nowhere to go; the redirect itself is never stored.
        "location",
        "content-disposition",
    ] {
        if let Some(value) = headers.get(name) {
            response_head.push_str(&format!("{}: {}\r\n", title_case(name), value));
        }
    }
    if let Some(length) = content_length {
        response_head.push_str(&format!("Content-Length: {length}\r\n"));
    }
    response_head.push_str(&format!(
        "X-Cache: {}\r\nConnection: close\r\n\r\n",
        if cache_key.is_some() {
            "MISS"
        } else {
            "PASSTHROUGH"
        }
    ));
    client.write_all(response_head.as_bytes())?;

    let sent = if request.method == "HEAD" {
        0
    } else if chunked {
        copy_chunked(&mut reader, client, temp_file.as_mut())?
    } else if let Some(length) = content_length {
        copy_exact(&mut reader, client, temp_file.as_mut(), length)?
    } else {
        copy_to_eof(&mut reader, client, temp_file.as_mut())?
    };

    let mut stored = false;
    if let (Some(key), Some(temp_path)) = (cache_key, temp_path) {
        if can_store && Some(sent) == content_length {
            if let Some(file) = temp_file.take() {
                file.sync_all()?;
            }
            state.store.commit_temp(
                &temp_path,
                ObjectMeta {
                    key: key.as_str().to_owned(),
                    service: "microsoft".to_owned(),
                    host: host.to_owned(),
                    path_and_query: redacted_path_and_query(path),
                    length: sent,
                    etag: headers.get("etag").cloned(),
                    last_modified: headers.get("last-modified").cloned(),
                    content_type: headers.get("content-type").cloned(),
                    created_at: 0,
                    last_accessed_at: 0,
                    pinned: false,
                },
            )?;
            let _ = state
                .store
                .prune_to_quota(state.config.quotas.microsoft_bytes);
            stored = true;
        } else {
            let _ = fs::remove_file(temp_path);
        }
    }
    Ok((status, sent, stored))
}

fn read_response_head(
    reader: &mut BufReader<TcpStream>,
) -> io::Result<(u16, String, HashMap<String, String>)> {
    let mut first = String::new();
    if reader.read_line(&mut first)? == 0 {
        return Err(invalid("empty upstream response"));
    }
    let mut parts = first.trim_end().splitn(3, ' ');
    let _version = parts
        .next()
        .ok_or_else(|| invalid("bad upstream response"))?;
    let status: u16 = parts
        .next()
        .ok_or_else(|| invalid("bad upstream status"))?
        .parse()
        .map_err(|_| invalid("bad upstream status"))?;
    let reason = parts.next().unwrap_or("").to_owned();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    Ok((status, reason, headers))
}

fn copy_exact(
    reader: &mut impl Read,
    client: &mut TcpStream,
    mut temp: Option<&mut File>,
    mut remaining: u64,
) -> io::Result<u64> {
    let mut sent = 0;
    let mut buffer = [0_u8; 64 * 1024];
    while remaining > 0 {
        let wanted = remaining.min(buffer.len() as u64) as usize;
        let read = reader.read(&mut buffer[..wanted])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "upstream body ended early",
            ));
        }
        client.write_all(&buffer[..read])?;
        if let Some(file) = temp.as_deref_mut() {
            file.write_all(&buffer[..read])?;
        }
        sent += read as u64;
        remaining -= read as u64;
    }
    Ok(sent)
}

fn copy_to_eof(
    reader: &mut impl Read,
    client: &mut TcpStream,
    mut temp: Option<&mut File>,
) -> io::Result<u64> {
    let mut sent = 0;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        client.write_all(&buffer[..read])?;
        if let Some(file) = temp.as_deref_mut() {
            file.write_all(&buffer[..read])?;
        }
        sent += read as u64;
    }
    Ok(sent)
}

fn copy_chunked(
    reader: &mut BufReader<TcpStream>,
    client: &mut TcpStream,
    mut temp: Option<&mut File>,
) -> io::Result<u64> {
    let mut sent = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let size_text = line.trim().split(';').next().unwrap_or("0");
        let size = u64::from_str_radix(size_text, 16)
            .map_err(|_| invalid("invalid upstream chunk size"))?;
        if size == 0 {
            loop {
                let mut trailer = String::new();
                if reader.read_line(&mut trailer)? == 0 || trailer == "\r\n" || trailer == "\n" {
                    break;
                }
            }
            break;
        }
        sent += copy_exact(reader, client, temp.as_deref_mut(), size)?;
        let mut crlf = [0_u8; 2];
        reader.read_exact(&mut crlf)?;
    }
    Ok(sent)
}

fn serve_file(
    stream: &mut TcpStream,
    path: &Path,
    total: u64,
    range_header: Option<&str>,
    head_only: bool,
    content_type: &str,
    cache_result: &str,
) -> io::Result<u64> {
    let (status, reason, start, length, content_range) = match range_header {
        Some(header) => match parse_range(header, total) {
            Ok(Some(range)) => (
                206,
                "Partial Content",
                range.start,
                range.len(),
                Some(format!(
                    "bytes {}-{}/{}",
                    range.start, range.end_inclusive, total
                )),
            ),
            _ => {
                let body = b"range not satisfiable\n";
                let head = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes())?;
                stream.write_all(body)?;
                return Ok(body.len() as u64);
            }
        },
        None => (200, "OK", 0, total, None),
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {length}\r\nAccept-Ranges: bytes\r\nX-Cache: {cache_result}\r\nConnection: close\r\n"
    );
    if let Some(content_range) = content_range {
        head.push_str(&format!("Content-Range: {content_range}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if head_only {
        return Ok(0);
    }
    let mut file = File::open(path)?;
    use std::io::Seek;
    file.seek(io::SeekFrom::Start(start))?;
    copy_exact(&mut file, stream, None, length)
}

fn send_text(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> io::Result<u64> {
    send_bytes(stream, status, reason, body.as_bytes(), headers, false)
}

fn send_bytes(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &[u8],
    headers: &[(&str, &str)],
    head_only: bool,
) -> io::Result<u64> {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        head.push_str("Content-Type: text/plain; charset=utf-8\r\n");
    }
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if !head_only {
        stream.write_all(body)?;
        Ok(body.len() as u64)
    } else {
        Ok(0)
    }
}

#[allow(clippy::too_many_arguments)]
fn log(
    state: &AppState,
    client: &str,
    request: &Request,
    host: &str,
    path: &str,
    candidate: bool,
    result: &str,
    status: u16,
    sent: u64,
) {
    let observation = Observation {
        timestamp: now(),
        client: client.to_owned(),
        method: request.method.clone(),
        host: host.to_owned(),
        path_and_query: redacted_path_and_query(path),
        range: request.header("range").map(str::to_owned),
        cache_candidate: candidate,
        cache_result: result.to_owned(),
        status,
        bytes_sent: sent,
    };
    state.metrics.record(
        ActivityEvent {
            timestamp: observation.timestamp,
            client: observation.client.clone(),
            method: observation.method.clone(),
            host: observation.host.clone(),
            path_and_query: observation.path_and_query.clone(),
            result: observation.cache_result.clone(),
            status: observation.status,
            bytes_sent: observation.bytes_sent,
        },
        candidate,
    );
    if let Err(error) = state.observations.append(&observation) {
        eprintln!("cannot write observation log: {error}");
    }
}

fn title_case(name: &str) -> String {
    name.split('-')
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join("-")
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}
