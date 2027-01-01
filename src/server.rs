use crate::allowlist::{is_allowed, parse_authority};
use crate::cache_key::{canonical_host, redacted_path_and_query, CacheKey};
use crate::config::{parse_prefetch_url, parse_time_of_day, Config, UnknownHostPolicy};
use crate::disk::{dir_size_bounded, file_size, filesystem_for};
use crate::maintenance::{
    freshness, is_due, local_clock, next_run_label, refresh_candidates, refresh_decision,
    Freshness, NightlyStatus, RefreshDecision,
};
use crate::metrics::{ActivityEvent, Metrics};
use crate::observation::{Observation, ObservationLog};
use crate::panel::PANEL_HTML;
use crate::range::{is_multi_range, parse_content_range, parse_range};
use crate::software::{verify_and_open as verify_software, version_path, Catalog, SoftwareFile};
use crate::store::{now, ObjectMeta, Store, VerifyStatus};
use crate::update::{
    apply_update, check_latest, clear_pending_marker, current_version, read_pending_marker,
    restore_prev, ReleaseInfo,
};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerKind {
    Proxy,
    Management,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct RuntimeState {
    cache_stopped: bool,
    nightly: NightlyStatus,
}

pub struct AppState {
    config: RwLock<Config>,
    config_path: Option<PathBuf>,
    runtime_state_path: PathBuf,
    pub store: Store,
    pub observations: ObservationLog,
    fills: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    /// canonical key -> legacy/shard keys, built once from metadata
    /// so objects (complete or partial) stored under a host variant,
    /// download shard, or signed query are found, rekeyed, and
    /// merged instead of wasted/redownloaded.
    legacy_index: Mutex<Option<HashMap<String, Vec<String>>>>,
    pub metrics: Metrics,
    cache_paused: AtomicBool,
    nightly: Mutex<NightlyStatus>,
    nightly_running: AtomicBool,
    restart_enabled: AtomicBool,
    restart_requested: AtomicBool,
    disk_cache: Mutex<Option<(Instant, serde_json::Value)>>,
    update_cache: Mutex<Option<(Instant, ReleaseInfo)>>,
    update_status: Mutex<UpdateStatus>,
    update_running: AtomicBool,
    /// Serializes settings read-modify-save so concurrent panel saves
    /// cannot clobber each other.
    settings_lock: Mutex<()>,
    /// Microsoft host allowlist saved to disk but not yet active
    /// (needs a restart). Kept separately so a later settings save
    /// does not overwrite the pending change with the runtime list.
    pending_hosts: Mutex<Option<Vec<String>>>,
    /// Serializes runtime-state mutation + persistence.
    runtime_lock: Mutex<()>,
    /// Bytes reserved by in-flight fills for quota admission.
    reserved_bytes: Arc<Mutex<u64>>,
    /// Earliest unix time a failed scheduled nightly run may retry.
    nightly_retry_after: AtomicU64,
    /// Short-lived cache-usage cache for quota admission, so a burst
    /// of Delivery Optimization chunk fills does not rescan every
    /// object's metadata per chunk. In-flight reservations cover the
    /// staleness window; post-commit pruning still enforces the cap.
    usage_cache: Mutex<Option<(Instant, u64)>>,
    /// Last MeshyGate (OpenWrt) heartbeat, if the router reports in.
    router_heartbeat: Mutex<Option<serde_json::Value>>,
}

#[derive(Debug, Clone, Default)]
struct UpdateStatus {
    state: String,
    message: String,
    checked_at: u64,
    error: String,
}

impl AppState {
    pub fn new(config: Config) -> Self {
        Self::with_options(config, None, false)
    }

    pub fn with_options(
        config: Config,
        config_path: Option<PathBuf>,
        restart_enabled: bool,
    ) -> Self {
        let store = Store::new(config.cache_dir.clone());
        let observations = ObservationLog::new(config.observation_log.clone());
        let metrics = Metrics::load(config.metrics_path.clone());
        // Never reuse a log number: continue after both the persisted
        // metrics sequence and whatever the observation log implies
        // (legacy lines count by position).
        metrics.ensure_last_seq_at_least(ObservationLog::existing_max_seq(&config.observation_log));
        let runtime_state_path = config
            .metrics_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(|parent| parent.join("service-state.json"))
            .unwrap_or_else(|| PathBuf::from("service-state.json"));
        let runtime: RuntimeState = fs::read(&runtime_state_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let mut nightly = runtime.nightly;
        nightly.running = false;
        Self {
            config: RwLock::new(config),
            config_path,
            runtime_state_path,
            store,
            observations,
            fills: Arc::new(Mutex::new(HashMap::new())),
            legacy_index: Mutex::new(None),
            metrics,
            cache_paused: AtomicBool::new(runtime.cache_stopped),
            nightly: Mutex::new(nightly),
            nightly_running: AtomicBool::new(false),
            restart_enabled: AtomicBool::new(restart_enabled),
            restart_requested: AtomicBool::new(false),
            disk_cache: Mutex::new(None),
            update_cache: Mutex::new(None),
            update_status: Mutex::new(UpdateStatus {
                state: "idle".to_owned(),
                ..Default::default()
            }),
            update_running: AtomicBool::new(false),
            settings_lock: Mutex::new(()),
            pending_hosts: Mutex::new(None),
            runtime_lock: Mutex::new(()),
            reserved_bytes: Arc::new(Mutex::new(0)),
            nightly_retry_after: AtomicU64::new(0),
            usage_cache: Mutex::new(None),
            router_heartbeat: Mutex::new(None),
        }
    }

    pub fn config(&self) -> Config {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn replace_config(&self, config: Config) {
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = config;
    }

    pub fn cache_paused(&self) -> bool {
        self.cache_paused.load(Ordering::Relaxed)
    }

    pub fn set_cache_paused(&self, paused: bool) {
        let _guard = self.runtime_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cache_paused.store(paused, Ordering::Relaxed);
        self.persist_runtime_state_locked();
    }

    fn nightly_status(&self) -> NightlyStatus {
        self.nightly
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn update_nightly(&self, status: NightlyStatus) {
        let _guard = self.runtime_lock.lock().unwrap_or_else(|e| e.into_inner());
        *self.nightly.lock().unwrap_or_else(|e| e.into_inner()) = status;
        self.persist_runtime_state_locked();
    }

    /// Caller holds `runtime_lock`, so the snapshot and the write are
    /// atomic against other runtime-state changes: an older snapshot
    /// can never rename over a newer one.
    fn persist_runtime_state_locked(&self) {
        let runtime = RuntimeState {
            cache_stopped: self.cache_paused(),
            nightly: self.nightly_status(),
        };
        if let Some(parent) = self.runtime_state_path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
        let temp = self.runtime_state_path.with_extension(format!(
            "json.tmp-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let written = (|| -> io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            file.write_all(&serde_json::to_vec_pretty(&runtime).map_err(io::Error::other)?)?;
            file.sync_all()?;
            fs::rename(&temp, &self.runtime_state_path)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temp);
        }
    }

    fn request_restart(self: &Arc<Self>) -> bool {
        if self.restart_enabled.load(Ordering::Relaxed) {
            self.restart_requested.store(true, Ordering::Relaxed);
            let state = self.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(400));
                // Drain: give in-flight proxy transfers up to 15s to
                // finish instead of cutting downloads mid-body. New
                // proxy requests during the drain get 503 (see
                // handle_connection), so the count can actually fall.
                let deadline = Instant::now() + Duration::from_secs(15);
                while (state.metrics.active_proxy_count() > 0
                    || state.metrics.active_management_count() > 0)
                    && Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(200));
                }
                // systemd Restart=always relaunches the service. Outside
                // systemd this simply exits, which the docs call out.
                std::process::exit(0);
            });
            true
        } else {
            false
        }
    }

    fn fill_lock(&self, normalized_key: &str) -> FillGuard {
        let lock = {
            let mut fills = self.fills.lock().unwrap_or_else(|e| e.into_inner());
            fills
                .entry(normalized_key.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        FillGuard {
            // Field order matters: the mutex guard drops first, then
            // the registry entry is cleaned up.
            // SAFETY: the Arc keeping the mutex alive is stored in
            // the same guard and drops after the mutex guard.
            guard: Some(unsafe {
                std::mem::transmute::<
                    std::sync::MutexGuard<'_, ()>,
                    std::sync::MutexGuard<'static, ()>,
                >(lock.lock().unwrap_or_else(|e| e.into_inner()))
            }),
            fills: self.fills.clone(),
            key: normalized_key.to_owned(),
            lock,
        }
    }
}

/// Held while one fill downloads. On drop the registry entry is
/// removed when no waiter still holds it, so the fill-lock map does
/// not grow forever with distinct objects/ranges.
struct FillGuard {
    guard: Option<std::sync::MutexGuard<'static, ()>>,
    fills: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    key: String,
    lock: Arc<Mutex<()>>,
}

impl Drop for FillGuard {
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut fills = self.fills.lock().unwrap_or_else(|e| e.into_inner());
        // Only the registry and this guard reference the lock: no
        // holder or waiter remains, so a future fill may create a
        // fresh lock for the key.
        if Arc::strong_count(&self.lock) == 2
            && fills
                .get(&self.key)
                .is_some_and(|registered| Arc::ptr_eq(registered, &self.lock))
        {
            fills.remove(&self.key);
        }
    }
}

/// Canonical fill-lock key: the canonical object key plus the range
/// parsed to numbers, so `bytes=0-99`, `bytes = 0 - 99` and
/// `BYTES=0-99` coalesce instead of downloading twice. Unparseable
/// ranges fall back to their trimmed lowercase form.
fn fill_lock_key(key: &CacheKey, range_header: Option<&str>) -> String {
    match range_header {
        None => key.as_str().to_owned(),
        Some(range) => {
            let compact: String = range
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .to_ascii_lowercase();
            let normalized = compact
                .strip_prefix("bytes=")
                .and_then(|spec| spec.split_once('-'))
                .and_then(|(start, end)| {
                    let start = if start.is_empty() {
                        None
                    } else {
                        Some(start.parse::<u64>().ok()?)
                    };
                    let end = if end.is_empty() {
                        None
                    } else {
                        Some(end.parse::<u64>().ok()?)
                    };
                    Some(match (start, end) {
                        (Some(start), Some(end)) => format!("{start}-{end}"),
                        (Some(start), None) => format!("{start}-"),
                        (None, Some(suffix)) => format!("-{suffix}"),
                        (None, None) => return None,
                    })
                })
                .unwrap_or(compact);
            format!("{}:{normalized}", key.as_str())
        }
    }
}

pub fn serve(config: Config) -> io::Result<()> {
    serve_with_config_path(config, None)
}

pub fn serve_with_config_path(config: Config, config_path: Option<PathBuf>) -> io::Result<()> {
    fs::create_dir_all(&config.cache_dir)?;
    fs::create_dir_all(&config.software_dir)?;
    let proxy_listen = config.proxy_listen;
    let management_listen = config.management_listen;
    let state = Arc::new(AppState::with_options(config, config_path, true));
    let proxy = TcpListener::bind(proxy_listen)?;
    let management = TcpListener::bind(management_listen)?;
    eprintln!(
        "cache-meshy proxy listening on {}, management on {}",
        proxy_listen, management_listen
    );
    // Post-update health check: if the previous version armed the
    // pending marker for this version, prove the management listener
    // answers /healthz, then clear it. If it cannot serve, restore
    // the previous binary and exit so systemd relaunches it. (A
    // binary that crashes before this point cannot roll itself back;
    // see the manual rollback in the operations doc.)
    {
        let config = state.config();
        if read_pending_marker(&config.binary_path).as_deref() == Some(current_version()) {
            let binary_path = config.binary_path.clone();
            thread::spawn(move || {
                let mut healthy = false;
                for _ in 0..25 {
                    if health_check(management_listen) {
                        healthy = true;
                        break;
                    }
                    thread::sleep(Duration::from_millis(200));
                }
                if healthy {
                    clear_pending_marker(&binary_path);
                    eprintln!("post-update health check passed for {}", current_version());
                } else {
                    eprintln!(
                        "post-update health check failed for {}; rolling back to the previous binary",
                        current_version()
                    );
                    match restore_prev(&binary_path) {
                        Ok(()) => {
                            clear_pending_marker(&binary_path);
                            std::process::exit(1);
                        }
                        Err(error) => {
                            eprintln!("rollback failed: {error}; staying on the new binary");
                            clear_pending_marker(&binary_path);
                        }
                    }
                }
            });
        }
    }
    let scheduler_state = state.clone();
    thread::spawn(move || nightly_scheduler(scheduler_state));
    let management_state = state.clone();
    thread::spawn(move || accept_loop(management, management_state, ListenerKind::Management));
    accept_loop(proxy, state, ListenerKind::Proxy)
}

fn health_check(management_listen: SocketAddr) -> bool {
    let ip = if management_listen.ip().is_unspecified() {
        if management_listen.is_ipv6() {
            std::net::IpAddr::from([0, 0, 0, 0, 0, 0, 0, 1])
        } else {
            std::net::IpAddr::from([127, 0, 0, 1])
        }
    } else {
        management_listen.ip()
    };
    let address = SocketAddr::new(ip, management_listen.port());
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_secs(2)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    if stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut response = String::new();
    stream.read_to_string(&mut response).is_ok() && response.starts_with("HTTP/1.1 200")
}

fn nightly_scheduler(state: Arc<AppState>) {
    loop {
        thread::sleep(Duration::from_secs(20));
        let config = state.config();
        if !config.nightly.enabled || state.nightly_running.load(Ordering::Relaxed) {
            continue;
        }
        let Ok(configured) = parse_time_of_day(&config.nightly.time) else {
            continue;
        };
        if now() < state.nightly_retry_after.load(Ordering::Relaxed) {
            continue;
        }
        let clock = local_clock(config.timezone.as_deref());
        // Catch-up included in is_due (at/after the configured time).
        // The date is recorded only after a successful run, so a
        // failed or interrupted run stays due and retries after the
        // throttle instead of being marked done.
        if is_due(
            &clock,
            configured,
            &state.nightly_status().last_scheduled_date,
        ) {
            start_nightly(state.clone(), Some(clock.date.clone()));
        }
    }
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
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

const MAX_HEADER_LINE: usize = 8192;
const MAX_HEADER_TOTAL: usize = 64 * 1024;
const MAX_HEADER_COUNT: usize = 128;
const HEADER_DEADLINE: Duration = Duration::from_secs(10);
/// Hop marker sent in the upstream `Via` header. A request arriving
/// with it has already passed through this cache, so fetching it again
/// would loop forever (router steering that includes the cache itself,
/// a target resolving to our own address, ...).
const VIA_MARKER: &str = "cache-meshy";
/// Custom header the panel sends on every API call. A cross-site form
/// or simple request cannot set it without a CORS preflight, which
/// this server never approves, so requiring it blocks CSRF.
const CSRF_HEADER: &str = "x-cache-meshy-request";

/// Buffered socket reader that enforces an overall deadline while a
/// header block is read: every underlying read gets only the time
/// remaining, so a slow-drip header cannot hold a thread past the
/// deadline one byte at a time. The deadline is cleared before a
/// long body transfer.
struct DeadlineReader {
    stream: TcpStream,
    buffer: [u8; 8192],
    pos: usize,
    end: usize,
    deadline: Option<Instant>,
}

impl DeadlineReader {
    fn new(stream: TcpStream, deadline: Instant) -> Self {
        Self {
            stream,
            buffer: [0_u8; 8192],
            pos: 0,
            end: 0,
            deadline: Some(deadline),
        }
    }

    fn clear_deadline(&mut self, timeout: Duration) -> io::Result<()> {
        self.deadline = None;
        self.stream.set_read_timeout(Some(timeout))
    }
}

impl Read for DeadlineReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let count = {
            let available = self.fill_buf()?;
            let count = available.len().min(out.len());
            out[..count].copy_from_slice(&available[..count]);
            count
        };
        self.consume(count);
        Ok(count)
    }
}

impl BufRead for DeadlineReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pos >= self.end {
            if let Some(deadline) = self.deadline {
                let remaining =
                    deadline
                        .checked_duration_since(Instant::now())
                        .ok_or_else(|| {
                            io::Error::new(io::ErrorKind::TimedOut, "header read deadline exceeded")
                        })?;
                self.stream.set_read_timeout(Some(remaining))?;
            }
            self.end = self.stream.read(&mut self.buffer)?;
            self.pos = 0;
        }
        Ok(&self.buffer[self.pos..self.end])
    }

    fn consume(&mut self, amount: usize) {
        self.pos = (self.pos + amount).min(self.end);
    }
}

/// Read one header line with a hard length cap. `take` stops the read
/// at the cap instead of buffering an endless line in memory first and
/// checking its length afterwards.
fn read_line_limited(
    reader: &mut impl BufRead,
    line: &mut String,
    limit: usize,
) -> io::Result<usize> {
    line.clear();
    let read = reader.by_ref().take(limit as u64 + 1).read_line(line)?;
    if line.len() > limit {
        return Err(invalid("header line too long"));
    }
    Ok(read)
}

/// An upstream fetch failure. `partial` is set when response headers
/// (and possibly part of the body) already reached the client: the
/// caller must not append a second error response then, only log
/// ERROR-PARTIAL with the bytes actually sent.
struct FetchFailure {
    error: io::Error,
    status: u16,
    partial: Option<(u16, u64)>,
}

impl From<io::Error> for FetchFailure {
    fn from(error: io::Error) -> Self {
        Self {
            error,
            status: 502,
            partial: None,
        }
    }
}

impl FetchFailure {
    fn partial(error: io::Error, status: u16, sent: u64) -> Self {
        Self {
            error,
            status,
            partial: Some((status, sent)),
        }
    }
}

fn read_request(stream: &TcpStream, allow_body: bool) -> io::Result<Option<Request>> {
    let mut reader = DeadlineReader::new(stream.try_clone()?, Instant::now() + HEADER_DEADLINE);
    let mut first = String::new();
    if read_line_limited(&mut reader, &mut first, MAX_HEADER_LINE)? == 0 {
        return Ok(None);
    }
    let parts: Vec<&str> = first.split_whitespace().collect();
    if parts.len() != 3 || !parts[2].starts_with("HTTP/1.") {
        return Err(invalid("invalid HTTP request line"));
    }
    let mut headers = HashMap::new();
    let mut total = first.len();
    loop {
        let mut line = String::new();
        let read = read_line_limited(&mut reader, &mut line, MAX_HEADER_LINE)?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        total += line.len();
        if total > MAX_HEADER_TOTAL || headers.len() >= MAX_HEADER_COUNT {
            return Err(invalid("request headers too large"));
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| invalid("invalid HTTP header"))?;
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_owned();
        // Header values are echoed upstream (Via, Range, User-Agent);
        // a bare CR or other control would be header injection there.
        if name.is_empty()
            || name.chars().any(|c| c.is_control() || c.is_whitespace())
            || value.chars().any(|c| c.is_control() && c != '\t')
        {
            return Err(invalid("invalid HTTP header"));
        }
        // Conflicting duplicate Content-Length headers are a classic
        // request-smuggling shape; never guess which one wins.
        if name == "content-length" {
            if let Some(existing) = headers.get(&name) {
                if *existing != value {
                    return Err(invalid("conflicting Content-Length headers"));
                }
            }
        }
        headers.insert(name, value);
    }
    if headers.contains_key("transfer-encoding") {
        return Err(invalid("chunked request bodies are not supported"));
    }
    let content_length = match headers.get("content-length") {
        Some(value) => value
            .parse::<usize>()
            .map_err(|_| invalid("invalid Content-Length"))?,
        None => 0,
    };
    // Proxy requests never carry a body. Management control calls may
    // carry a small JSON body, strictly bounded.
    const MAX_MANAGEMENT_BODY: usize = 16 * 1024;
    if content_length > 0 && !allow_body {
        return Err(invalid("request bodies are not supported by this cache"));
    }
    if content_length > MAX_MANAGEMENT_BODY {
        return Err(invalid("management request body too large"));
    }
    let mut body = vec![0_u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }
    Ok(Some(Request {
        method: parts[0].to_ascii_uppercase(),
        target: parts[1].to_owned(),
        headers,
        body,
    }))
}

fn handle_connection(
    mut stream: TcpStream,
    state: &Arc<AppState>,
    kind: ListenerKind,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let Some(request) = read_request(&stream, kind == ListenerKind::Management)? else {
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
    // Draining for a restart/update: refuse new proxy work with a
    // retryable 503 so in-flight transfers can finish and the
    // process can exit. Management (panel/health) stays up.
    if kind == ListenerKind::Proxy && state.restart_requested.load(Ordering::Relaxed) {
        return send_text(
            &mut stream,
            503,
            "Service Unavailable",
            "cache is restarting; retry shortly\n",
            &[("Retry-After", "5")],
        )
        .map(|_| ());
    }
    match kind {
        ListenerKind::Management => handle_management(&mut stream, state, &request),
        ListenerKind::Proxy => handle_proxy(&mut stream, state, &request),
    }
}

fn handle_management(
    stream: &mut TcpStream,
    state: &Arc<AppState>,
    request: &Request,
) -> io::Result<()> {
    let path = request.target.split('?').next().unwrap_or("/");
    if path == "/healthz" && (request.method == "GET" || request.method == "HEAD") {
        return send_text(stream, 200, "OK", "ok\n", &[]).map(|_| ());
    }
    // The static panel page holds no data and must load without a token
    // so it can prompt for one; otherwise setting a token locks the
    // user out of the only place that asks for it. Every API and the
    // software downloads below stay token-protected.
    if (path == "/" || path == "/panel") && (request.method == "GET" || request.method == "HEAD") {
        return send_bytes(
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
        .map(|_| ());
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
    if let Err(message) = management_request_allowed(request) {
        return send_json_error(stream, 403, message);
    }
    match (request.method.as_str(), path) {
        ("GET" | "HEAD", "/status" | "/api/metrics") => {
            send_json(stream, 200, &metrics_json(state), request.method == "HEAD")
        }
        ("GET", "/api/cache") => send_json(stream, 200, &inventory_json(state), false),
        ("GET", "/api/system") => send_json(stream, 200, &crate::system::system_json(), false),
        ("GET", "/api/router") => send_json(
            stream,
            200,
            &serde_json::json!({ "router": state.router_heartbeat.lock().unwrap().clone() }),
            false,
        ),
        ("POST", "/api/router/heartbeat") => {
            let body: serde_json::Value =
                serde_json::from_slice(&request.body).unwrap_or(serde_json::json!({}));
            let now = crate::store::now();
            let prev = state.router_heartbeat.lock().unwrap().clone();
            let prev_clients = prev
                .as_ref()
                .and_then(|p| p.get("clients"))
                .and_then(|c| c.as_array())
                .cloned()
                .unwrap_or_default();
            // Bounded, sanitized client list from MeshyGate (DHCP +
            // per-client steering counters). LAN-only data, token-gated.
            let clients: Vec<serde_json::Value> = body
                .get("clients")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .take(64)
                        .filter_map(|c| {
                            let ip: String = c
                                .get("ip")?
                                .as_str()?
                                .chars()
                                .filter(|ch| ch.is_ascii_digit() || *ch == '.')
                                .take(45)
                                .collect();
                            if ip.is_empty() {
                                return None;
                            }
                            let bytes = c
                                .get("steered_bytes")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            let prev_c = prev_clients
                                .iter()
                                .find(|p| p.get("ip").and_then(|v| v.as_str()) == Some(&ip));
                            let prev_bytes = prev_c
                                .and_then(|p| p.get("steered_bytes"))
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            let active_at = if bytes > prev_bytes {
                                now
                            } else {
                                prev_c
                                    .and_then(|p| p.get("active_at"))
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0)
                            };
                            Some(serde_json::json!({
                                "ip": ip,
                                "mac": c.get("mac").and_then(|v| v.as_str()).unwrap_or("").chars().filter(|ch| ch.is_ascii_hexdigit() || *ch == ':').take(17).collect::<String>(),
                                "hostname": c.get("hostname").and_then(|v| v.as_str()).unwrap_or("").chars().filter(|ch| !ch.is_control()).take(64).collect::<String>(),
                                "steered_packets": c.get("steered_packets").and_then(|v| v.as_u64()).unwrap_or(0),
                                "steered_bytes": bytes,
                                "last_seen": now,
                                "active_at": active_at,
                            }))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let clean = serde_json::json!({
                "router_ip": body.get("router_ip").and_then(|v| v.as_str()).unwrap_or("").chars().take(45).collect::<String>(),
                "healthy": body.get("healthy").and_then(|v| v.as_bool()).unwrap_or(false),
                "steering": body.get("steering").and_then(|v| v.as_str()).unwrap_or("").chars().take(16).collect::<String>(),
                "version": body.get("version").and_then(|v| v.as_str()).unwrap_or("").chars().take(16).collect::<String>(),
                "hostname": body.get("hostname").and_then(|v| v.as_str()).unwrap_or("").chars().filter(|ch| !ch.is_control()).take(64).collect::<String>(),
                "uptime_seconds": body.get("uptime_seconds").and_then(|v| v.as_u64()).unwrap_or(0),
                "clients": clients,
                "seen_at": now,
            });
            *state.router_heartbeat.lock().unwrap() = Some(clean);
            send_json(stream, 200, &serde_json::json!({"ok": true}), false)
        }
        ("POST", "/api/cache/pause") => {
            state.set_cache_paused(true);
            send_json(
                stream,
                200,
                &serde_json::json!({"ok": true, "cache_paused": true}),
                false,
            )
        }
        ("POST", "/api/cache/resume") => {
            state.set_cache_paused(false);
            send_json(
                stream,
                200,
                &serde_json::json!({"ok": true, "cache_paused": false}),
                false,
            )
        }
        ("POST", "/api/cache/verify-all") => {
            let outcome = state.store.verify_all()?;
            state.metrics.record_integrity_counts(
                outcome.verified,
                outcome.legacy_backfilled,
                outcome.corrupt_removed,
            );
            send_json(
                stream,
                200,
                &serde_json::json!({
                    "ok": true,
                    "checked": outcome.checked,
                    "verified": outcome.verified,
                    "legacy_backfilled": outcome.legacy_backfilled,
                    "corrupt_removed": outcome.corrupt_removed,
                    "missing": outcome.missing,
                    "errors": outcome.errors,
                    "bytes_checked": outcome.bytes_checked,
                }),
                false,
            )
        }
        ("POST", "/api/cache/prune") => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(error) => return send_json_error(stream, 400, &error),
            };
            let config = state.config();
            let quota = match body.get("quota_bytes") {
                None | Some(serde_json::Value::Null) => effective_microsoft_cap(&config),
                Some(value) => match value.as_u64() {
                    Some(quota) if quota <= config.quotas.total_bytes => quota,
                    _ => return send_json_error(stream, 400, "invalid quota_bytes"),
                },
            };
            let outcome = state.store.prune_to_quota_outcome(quota)?;
            send_json(
                stream,
                200,
                &serde_json::json!({
                    "ok": true,
                    "quota_bytes": quota,
                    "removed_objects": outcome.objects,
                    "removed_bytes": outcome.bytes,
                }),
                false,
            )
        }
        ("POST", "/api/cache/clear") => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(error) => return send_json_error(stream, 400, &error),
            };
            if body.get("confirm").and_then(|v| v.as_bool()) != Some(true) {
                return send_json_error(stream, 400, "confirm:true is required");
            }
            let keep_pinned = body
                .get("keep_pinned")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let outcome = state.store.clear(keep_pinned)?;
            send_json(
                stream,
                200,
                &serde_json::json!({
                    "ok": true,
                    "keep_pinned": keep_pinned,
                    "removed_objects": outcome.objects,
                    "removed_bytes": outcome.bytes,
                }),
                false,
            )
        }
        ("POST", "/api/metrics/reset") => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(error) => return send_json_error(stream, 400, &error),
            };
            if body.get("confirm").and_then(|v| v.as_bool()) != Some(true) {
                return send_json_error(stream, 400, "confirm:true is required");
            }
            state.metrics.reset();
            send_json(stream, 200, &serde_json::json!({"ok": true}), false)
        }
        ("GET", "/api/settings") => send_json(stream, 200, &settings_json(state), false),
        ("POST", "/api/settings") => handle_settings_update(stream, state, request),
        ("POST", "/api/service/stop") => {
            state.set_cache_paused(true);
            send_json(
                stream,
                200,
                &serde_json::json!({"ok": true, "cache_stopped": true, "cache_paused": true}),
                false,
            )
        }
        ("POST", "/api/service/start") => {
            state.set_cache_paused(false);
            send_json(
                stream,
                200,
                &serde_json::json!({"ok": true, "cache_stopped": false, "cache_paused": false}),
                false,
            )
        }
        ("POST", "/api/service/restart") => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(error) => return send_json_error(stream, 400, &error),
            };
            if body.get("confirm").and_then(|v| v.as_bool()) != Some(true) {
                return send_json_error(stream, 400, "confirm:true is required");
            }
            let will_exit = state.request_restart();
            send_json(
                stream,
                200,
                &serde_json::json!({
                    "ok": true,
                    "restart_requested": true,
                    "process_will_exit": will_exit,
                }),
                false,
            )
        }
        ("GET", "/api/update/status") => send_json(stream, 200, &update_json(state, false), false),
        ("GET", "/api/update/check") => {
            let force = request.target.contains("force=1");
            match refresh_update_cache(state, force) {
                Ok(()) => send_json(stream, 200, &update_json(state, true), false),
                Err(error) => {
                    set_update_status(state, "error", "", &error);
                    send_json_error(stream, 502, &error)
                }
            }
        }
        ("POST", "/api/update/apply") => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(error) => return send_json_error(stream, 400, &error),
            };
            if body.get("confirm").and_then(|v| v.as_bool()) != Some(true) {
                return send_json_error(stream, 400, "confirm:true is required");
            }
            if state
                .update_running
                .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
            {
                return send_json(
                    stream,
                    200,
                    &serde_json::json!({"ok": true, "started": false, "already_running": true}),
                    false,
                );
            }
            set_update_status(state, "checking", "", "");
            let worker = state.clone();
            thread::spawn(move || run_update(&worker));
            send_json(
                stream,
                202,
                &serde_json::json!({"ok": true, "started": true}),
                false,
            )
        }
        ("GET", "/api/nightly") => send_json(stream, 200, &nightly_json(state), false),
        ("GET", "/api/diagnostics/download") => {
            let query = request.target.split('?').nth(1).unwrap_or("");
            let lines = crate::diagnostics::parse_lines(query);
            let generated = now();
            let bundle = crate::diagnostics::build_bundle(
                &state.config(),
                &metrics_json(state),
                generated,
                lines,
            );
            let disposition =
                format!("attachment; filename=\"cache-meshy-diagnostics-{generated}.txt\"");
            send_bytes(
                stream,
                200,
                "OK",
                bundle.as_bytes(),
                &[
                    ("Content-Type", "text/plain; charset=utf-8"),
                    ("Content-Disposition", disposition.as_str()),
                    ("Cache-Control", "no-store"),
                    ("X-Content-Type-Options", "nosniff"),
                ],
                false,
            )
            .map(|_| ())
        }
        ("POST", "/api/nightly/run") => {
            let started = start_nightly(state.clone(), None);
            send_json(
                stream,
                if started { 202 } else { 200 },
                &serde_json::json!({"ok": true, "started": started, "already_running": !started}),
                false,
            )
        }
        _ if path.starts_with("/software/")
            && (request.method == "GET" || request.method == "HEAD") =>
        {
            serve_software(stream, state, request, path)
        }
        _ if path.starts_with("/api/cache/") => handle_cache_object(stream, state, request, path),
        _ => send_json_error(stream, 404, "not found"),
    }
}

fn set_update_status(state: &AppState, status: &str, message: &str, error: &str) {
    let mut guard = state
        .update_status
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.state = status.to_owned();
    guard.message = message.to_owned();
    guard.error = error.to_owned();
}

fn refresh_update_cache(state: &AppState, force: bool) -> Result<(), String> {
    {
        let cache = state.update_cache.lock().unwrap_or_else(|e| e.into_inner());
        if !force {
            if let Some((at, _)) = cache.as_ref() {
                if at.elapsed() < Duration::from_secs(3600) {
                    return Ok(());
                }
            }
        }
    }
    let release = check_latest()?;
    let mut cache = state.update_cache.lock().unwrap_or_else(|e| e.into_inner());
    *cache = Some((Instant::now(), release));
    let mut status = state
        .update_status
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    status.checked_at = now();
    if status.state == "error" {
        status.state = "idle".to_owned();
        status.error.clear();
    }
    Ok(())
}

fn update_json(state: &AppState, _checked: bool) -> serde_json::Value {
    let status = state
        .update_status
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let release = state
        .update_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|(_, release)| release.clone());
    serde_json::json!({
        "ok": true,
        "current_version": current_version(),
        "check_on_panel_load": state.config().updates.check_on_panel_load,
        "state": status.state,
        "message": status.message,
        "error": status.error,
        "checked_at": status.checked_at,
        "running": state.update_running.load(Ordering::Relaxed),
        "latest": release,
    })
}

fn run_update(state: &Arc<AppState>) {
    let outcome = (|| -> Result<String, String> {
        refresh_update_cache(state, true)?;
        let release = state
            .update_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(_, release)| release.clone())
            .ok_or("no release information")?;
        if !release.update_available {
            return Err(format!(
                "already on the latest version ({})",
                current_version()
            ));
        }
        if !release.assets_ready {
            return Err(format!(
                "release {} has no binary/SHA256SUMS assets attached yet; update unavailable",
                release.tag
            ));
        }
        let target = state.config().binary_path;
        let progress_state = state.clone();
        let prev = apply_update(&release, &target, &|step| {
            set_update_status(&progress_state, "working", step, "");
        })?;
        // Validate the new binary against the real config before
        // restarting into it. On failure, roll back immediately
        // while the old process is still running and healthy.
        if let Some(config_path) = &state.config_path {
            set_update_status(state, "working", "validating-config", "");
            let check = std::process::Command::new(&target)
                .arg("check-config")
                .arg("--config")
                .arg(config_path)
                .output();
            let ok = check
                .as_ref()
                .map(|output| output.status.success())
                .unwrap_or(false);
            if !ok {
                let detail = check
                    .map(|output| {
                        String::from_utf8_lossy(&output.stderr)
                            .trim()
                            .chars()
                            .take(200)
                            .collect::<String>()
                    })
                    .unwrap_or_else(|e| e.to_string());
                clear_pending_marker(&target);
                restore_prev(&target)?;
                return Err(format!(
                    "new version failed check-config ({detail}); rolled back, still running {}",
                    current_version()
                ));
            }
        }
        Ok(format!(
            "installed {} (previous kept at {})",
            release.version,
            prev.display()
        ))
    })();
    match outcome {
        Ok(message) => {
            state.update_running.store(false, Ordering::Relaxed);
            // systemd Restart=always relaunches with the new binary.
            if state.request_restart() {
                set_update_status(state, "restarting", &message, "");
            } else {
                set_update_status(
                    state,
                    "installed",
                    &format!("{message}; restart the service manually to run it"),
                    "",
                );
            }
        }
        Err(error) => {
            set_update_status(state, "error", "", &error);
            state.update_running.store(false, Ordering::Relaxed);
        }
    }
}

/// Bytes of catalog software actually present on disk.
fn software_stored_bytes(config: &Config) -> u64 {
    let catalog = Catalog::load(&config.catalog_path).unwrap_or_default();
    let mut total = 0_u64;
    for app in &catalog.apps {
        for version in &app.versions {
            if let Ok(metadata) = fs::metadata(version_path(&config.software_dir, app, version)) {
                total += metadata.len();
            }
        }
    }
    total
}

/// Effective Microsoft-cache cap: its own quota, further limited so
/// Microsoft + software stay within the total quota. Software bytes
/// beyond the software quota are attributed to the software side
/// (flagged over-quota in the panel) instead of wiping the Microsoft
/// cache to compensate for manually placed files.
fn effective_microsoft_cap(config: &Config) -> u64 {
    let software = software_stored_bytes(config).min(config.quotas.software_bytes);
    config
        .quotas
        .microsoft_bytes
        .min(config.quotas.total_bytes.saturating_sub(software))
}

/// Held by an in-flight fill; releases its quota reservation on drop.
struct QuotaReservation {
    reserved: Arc<Mutex<u64>>,
    bytes: u64,
}

impl Drop for QuotaReservation {
    fn drop(&mut self) {
        let mut reserved = self.reserved.lock().unwrap_or_else(|e| e.into_inner());
        *reserved = reserved.saturating_sub(self.bytes);
    }
}

/// Quota admission for one fill: reserve `additional` bytes against
/// the effective cap, pruning LRU first to make room. Concurrent
/// fills reserve under the same lock, so parallel downloads cannot
/// each pass admission against the same free space. `None` means
/// stream uncached (over quota, or pinned objects fill the cap).
fn try_reserve_quota(
    state: &AppState,
    config: &Config,
    additional: u64,
) -> Option<QuotaReservation> {
    let cap = effective_microsoft_cap(config);
    if additional > cap {
        return None;
    }
    let mut reserved = state
        .reserved_bytes
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let cached_usage = {
        let cache = state.usage_cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(5))
            .map(|(_, usage)| usage)
    };
    let mut usage = match cached_usage {
        Some(usage) => usage,
        None => {
            let usage = state.store.usage_bytes().unwrap_or(0);
            *state.usage_cache.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((Instant::now(), usage));
            usage
        }
    };
    if usage + *reserved + additional > cap {
        let target = cap.saturating_sub(*reserved + additional);
        let _ = state.store.prune_to_quota(target);
        usage = state.store.usage_bytes().unwrap_or(usage);
        *state.usage_cache.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((Instant::now(), usage));
    }
    if usage + *reserved + additional > cap {
        return None;
    }
    *reserved += additional;
    Some(QuotaReservation {
        reserved: state.reserved_bytes.clone(),
        bytes: additional,
    })
}

fn settings_json(state: &AppState) -> serde_json::Value {
    let config = state.config();
    // Show the saved (pending-restart) allowlist when one exists, so
    // the panel does not appear to revert the operator's change.
    let pending_hosts = state
        .pending_hosts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    serde_json::json!({
        "ok": true,
        "setup_completed": config.setup_completed,
        "config_path": state.config_path.as_ref().map(|p| p.display().to_string()),
        "quotas": {
            "microsoft_bytes": config.quotas.microsoft_bytes,
            "software_bytes": config.quotas.software_bytes,
            "total_bytes": config.quotas.total_bytes,
        },
        "unknown_host_policy": match config.unknown_host_policy {
            UnknownHostPolicy::Passthrough => "passthrough",
            UnknownHostPolicy::Reject => "reject",
        },
        "management_token_set": config.management_token.is_some(),
        "timezone": config.timezone,
        "network": { "ipv4_only": config.network.ipv4_only },
        "upstream_timeout_seconds": config.upstream_timeout_seconds,
        "microsoft_hosts": pending_hosts.clone().unwrap_or_else(|| config.microsoft_hosts.clone()),
        "microsoft_hosts_pending_restart": pending_hosts.is_some(),
        "background_downloads": {
            "max_concurrent": config.background_downloads.max_concurrent,
            "max_bytes_per_second": config.background_downloads.max_bytes_per_second,
        },
        "nightly": {
            "enabled": config.nightly.enabled,
            "time": config.nightly.time,
            "prefetch_urls": config.nightly.prefetch_urls,
            "refresh_recent": config.nightly.refresh_recent,
            "refresh_limit": config.nightly.refresh_limit,
            "verify_all": config.nightly.verify_all,
            "prune_to_quota": config.nightly.prune_to_quota,
            "cleanup_tmp_after_hours": config.nightly.cleanup_tmp_after_hours,
            "cleanup_quarantine_after_days": config.nightly.cleanup_quarantine_after_days,
        },
        "updates": {
            "check_on_panel_load": config.updates.check_on_panel_load,
        },
        "cache_stopped": state.cache_paused(),
    })
}

fn nightly_json(state: &AppState) -> serde_json::Value {
    let config = state.config();
    let status = state.nightly_status();
    let next_run = if config.nightly.enabled {
        parse_time_of_day(&config.nightly.time)
            .map(|configured| {
                next_run_label(
                    &local_clock(config.timezone.as_deref()),
                    configured,
                    &status.last_scheduled_date,
                )
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    serde_json::json!({
        "ok": true,
        "enabled": config.nightly.enabled,
        "time": config.nightly.time,
        "timezone": config.timezone,
        "next_run": next_run,
        "running": state.nightly_running.load(Ordering::Relaxed),
        "last_started_at": status.last_started_at,
        "last_finished_at": status.last_finished_at,
        "last_result": status.last_result,
        "prefetch_checked": status.prefetch_checked,
        "prefetch_stored": status.prefetch_stored,
        "prefetch_skipped_cached": status.prefetch_skipped_cached,
        "prefetch_not_stored": status.prefetch_not_stored,
        "refresh_checked": status.refresh_checked,
        "refresh_stale_removed": status.refresh_stale_removed,
        "verified": status.verified,
        "corrupt_removed": status.corrupt_removed,
        "pruned_objects": status.pruned_objects,
        "pruned_bytes": status.pruned_bytes,
        "tmp_removed": status.tmp_removed,
        "quarantine_removed": status.quarantine_removed,
        "errors": status.errors,
    })
}

fn handle_settings_update(
    stream: &mut TcpStream,
    state: &Arc<AppState>,
    request: &Request,
) -> io::Result<()> {
    let body = match json_body(request) {
        Ok(body) => body,
        Err(error) => return send_json_error(stream, 400, &error),
    };
    // Serialize the whole read-modify-save-apply cycle: concurrent
    // saves must not clobber each other.
    let _settings_guard = state
        .settings_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut config = state.config();
    // Start from the pending allowlist if one was saved earlier, so
    // this save (which may not mention hosts at all) cannot clobber
    // the pending change back to the runtime list on disk.
    if let Some(pending) = state
        .pending_hosts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        config.microsoft_hosts = pending;
    }
    let mut restart_required = false;

    if let Some(value) = body.get("setup_completed") {
        match value.as_bool() {
            Some(v) => config.setup_completed = v,
            None => return send_json_error(stream, 400, "setup_completed must be boolean"),
        }
    }
    if let Some(quotas) = body.get("quotas") {
        for (field, target) in [
            ("microsoft_bytes", &mut config.quotas.microsoft_bytes),
            ("software_bytes", &mut config.quotas.software_bytes),
            ("total_bytes", &mut config.quotas.total_bytes),
        ] {
            if let Some(value) = quotas.get(field) {
                match value.as_u64() {
                    Some(v) if v > 0 => *target = v,
                    _ => return send_json_error(stream, 400, "quota values must be positive"),
                }
            }
        }
    }
    if let Some(value) = body.get("unknown_host_policy") {
        match value.as_str() {
            Some("passthrough") => config.unknown_host_policy = UnknownHostPolicy::Passthrough,
            Some("reject") => config.unknown_host_policy = UnknownHostPolicy::Reject,
            _ => return send_json_error(stream, 400, "invalid unknown_host_policy"),
        }
    }
    if let Some(value) = body.get("upstream_timeout_seconds") {
        match value.as_u64() {
            Some(v) if (1..=600).contains(&v) => config.upstream_timeout_seconds = v,
            _ => return send_json_error(stream, 400, "invalid upstream_timeout_seconds"),
        }
    }
    // Token: absent = keep, null/"" with clear flag = remove, string = set.
    if body.get("clear_management_token").and_then(|v| v.as_bool()) == Some(true) {
        config.management_token = None;
    } else if let Some(value) = body.get("management_token") {
        match value.as_str() {
            Some(token) if !token.trim().is_empty() => {
                config.management_token = Some(token.trim().to_owned())
            }
            _ => return send_json_error(stream, 400, "management_token must not be empty"),
        }
    }
    if let Some(background) = body.get("background_downloads") {
        if let Some(value) = background.get("max_concurrent") {
            match value.as_u64() {
                Some(v) if (1..=8).contains(&v) => {
                    config.background_downloads.max_concurrent = v as usize
                }
                _ => return send_json_error(stream, 400, "invalid max_concurrent"),
            }
        }
        if let Some(value) = background.get("max_bytes_per_second") {
            match value.as_u64() {
                Some(v) => config.background_downloads.max_bytes_per_second = v,
                None => return send_json_error(stream, 400, "invalid max_bytes_per_second"),
            }
        }
    }
    if let Some(nightly) = body.get("nightly") {
        if let Some(value) = nightly.get("enabled") {
            match value.as_bool() {
                Some(v) => config.nightly.enabled = v,
                None => return send_json_error(stream, 400, "nightly.enabled must be boolean"),
            }
        }
        if let Some(value) = nightly.get("time") {
            match value.as_str() {
                Some(v) => config.nightly.time = v.to_owned(),
                None => return send_json_error(stream, 400, "nightly.time must be HH:MM"),
            }
        }
        if let Some(value) = nightly.get("prefetch_urls") {
            let Some(items) = value.as_array() else {
                return send_json_error(stream, 400, "nightly.prefetch_urls must be an array");
            };
            let mut urls = Vec::new();
            for item in items {
                match item.as_str() {
                    Some(url) if !url.trim().is_empty() => urls.push(url.trim().to_owned()),
                    _ => return send_json_error(stream, 400, "invalid prefetch URL"),
                }
            }
            config.nightly.prefetch_urls = urls;
        }
        for (field, target) in [
            ("refresh_recent", &mut config.nightly.refresh_recent),
            ("verify_all", &mut config.nightly.verify_all),
            ("prune_to_quota", &mut config.nightly.prune_to_quota),
        ] {
            if let Some(value) = nightly.get(field) {
                match value.as_bool() {
                    Some(v) => *target = v,
                    None => return send_json_error(stream, 400, "nightly toggles must be boolean"),
                }
            }
        }
        if let Some(value) = nightly.get("refresh_limit") {
            match value.as_u64() {
                Some(v) if v <= 200 => config.nightly.refresh_limit = v as usize,
                _ => return send_json_error(stream, 400, "invalid nightly.refresh_limit"),
            }
        }
        if let Some(value) = nightly.get("cleanup_tmp_after_hours") {
            match value.as_u64() {
                Some(v) => config.nightly.cleanup_tmp_after_hours = v,
                None => return send_json_error(stream, 400, "invalid cleanup_tmp_after_hours"),
            }
        }
        if let Some(value) = nightly.get("cleanup_quarantine_after_days") {
            match value.as_u64() {
                Some(v) => config.nightly.cleanup_quarantine_after_days = v,
                None => {
                    return send_json_error(stream, 400, "invalid cleanup_quarantine_after_days")
                }
            }
        }
    }
    if let Some(updates) = body.get("updates") {
        if let Some(value) = updates.get("check_on_panel_load") {
            match value.as_bool() {
                Some(v) => config.updates.check_on_panel_load = v,
                None => {
                    return send_json_error(
                        stream,
                        400,
                        "updates.check_on_panel_load must be boolean",
                    )
                }
            }
        }
    }
    if let Some(value) = body.get("timezone") {
        match value {
            // null or "" = back to the server's system local time.
            serde_json::Value::Null => config.timezone = None,
            serde_json::Value::String(v) if v.trim().is_empty() => config.timezone = None,
            serde_json::Value::String(v) => config.timezone = Some(v.trim().to_owned()),
            _ => return send_json_error(
                stream,
                400,
                "timezone must be an IANA name like Asia/Tehran, or empty for system local time",
            ),
        }
    }
    if let Some(network) = body.get("network") {
        match network.get("ipv4_only").and_then(|v| v.as_bool()) {
            Some(v) => config.network.ipv4_only = v,
            None => return send_json_error(stream, 400, "network.ipv4_only must be boolean"),
        }
    }
    // Fields the panel does not edit today: if a client sends different
    // values they are persisted but need a restart to take effect.
    if let Some(value) = body.get("microsoft_hosts") {
        if let Some(items) = value.as_array() {
            let hosts: Vec<String> = items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect();
            if hosts.len() != items.len() || hosts.is_empty() {
                return send_json_error(stream, 400, "invalid microsoft_hosts");
            }
            if hosts != state.config().microsoft_hosts {
                restart_required = true;
            }
            config.microsoft_hosts = hosts;
        }
    }

    if let Err(error) = config.validate() {
        return send_json_error(stream, 400, &error);
    }
    let persisted = match &state.config_path {
        Some(path) => match config.save_atomic(path) {
            Ok(()) => true,
            Err(error) => return send_json_error(stream, 500, &error),
        },
        None => false,
    };
    // Runtime-apply everything the panel edits; listeners/paths/hosts in
    // the file only change on restart (hosts flagged above).
    let runtime_hosts = state.config().microsoft_hosts;
    let mut runtime = config.clone();
    if config.microsoft_hosts != runtime_hosts {
        restart_required = true;
        runtime.microsoft_hosts = runtime_hosts;
        *state
            .pending_hosts
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(config.microsoft_hosts.clone());
    } else {
        *state
            .pending_hosts
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
    state.replace_config(runtime);
    if config.nightly.prune_to_quota {
        let _ = state.store.prune_to_quota(effective_microsoft_cap(&config));
    }
    let restart = body.get("restart").and_then(|v| v.as_bool()) == Some(true);
    let will_exit = if restart {
        state.request_restart()
    } else {
        false
    };
    send_json(
        stream,
        200,
        &serde_json::json!({
            "ok": true,
            "persisted": persisted,
            "applied": true,
            "restart_required": restart_required,
            "restart_requested": restart,
            "process_will_exit": will_exit,
            "settings": settings_json(state),
        }),
        false,
    )
}

fn start_nightly(state: Arc<AppState>, scheduled_date: Option<String>) -> bool {
    if state
        .nightly_running
        .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }
    thread::spawn(move || {
        run_nightly(&state, scheduled_date.as_deref());
        state.nightly_running.store(false, Ordering::Relaxed);
    });
    true
}

fn run_nightly(state: &AppState, scheduled_date: Option<&str>) {
    let config = state.config();
    let mut status = state.nightly_status();
    status.running = true;
    status.last_started_at = now();
    status.last_result = if scheduled_date.is_some() {
        "running (scheduled)".to_owned()
    } else {
        "running (manual)".to_owned()
    };
    status.prefetch_checked = 0;
    status.prefetch_stored = 0;
    status.prefetch_skipped_cached = 0;
    status.prefetch_not_stored = 0;
    status.refresh_checked = 0;
    status.refresh_stale_removed = 0;
    status.verified = 0;
    status.corrupt_removed = 0;
    status.pruned_objects = 0;
    status.pruned_bytes = 0;
    status.tmp_removed = 0;
    status.quarantine_removed = 0;
    status.errors = 0;
    state.update_nightly(status.clone());

    // Pause/stop is rechecked between (and within) phases: stopping
    // the cache mid-run must not let later phases keep downloading,
    // deleting, or pruning behind the operator's back.
    let mut stopped = state.cache_paused();

    // 1) Prefetch explicitly configured allowlisted URLs. This cannot
    //    discover a PC's future KB/driver payloads; the first PC still
    //    fills those, then every other PC hits.
    if !stopped {
        for url in &config.nightly.prefetch_urls {
            if state.cache_paused() {
                stopped = true;
                break;
            }
            status.prefetch_checked += 1;
            match prefetch_url(state, &config, url) {
                Ok(PrefetchOutcome::Stored) => status.prefetch_stored += 1,
                Ok(PrefetchOutcome::AlreadyCached) => status.prefetch_skipped_cached += 1,
                Ok(PrefetchOutcome::NotStored) => status.prefetch_not_stored += 1,
                Err(error) => {
                    status.errors += 1;
                    eprintln!("nightly prefetch failed for {url}: {error}");
                }
            }
        }
    }

    // 2) Revalidate recent objects with HEAD where the stored path is
    //    usable (signed/redacted paths cannot be reconstructed). Stale
    //    objects are removed so the next client refetches fresh bytes.
    if !stopped && config.nightly.refresh_recent && config.nightly.refresh_limit > 0 {
        // Filter (pinned, redacted, not allowlisted) before applying
        // the limit; complete objects longest-unrevalidated first.
        let objects = refresh_candidates(
            state.store.list().unwrap_or_default(),
            &config.microsoft_hosts,
            config.nightly.refresh_limit,
        );
        for meta in objects {
            if state.cache_paused() {
                stopped = true;
                break;
            }
            status.refresh_checked += 1;
            match head_upstream(state, &config, &meta.host, &meta.path_and_query) {
                Ok((status_code, headers)) => {
                    match refresh_decision(&meta, status_code, &headers, now()) {
                        RefreshDecision::Remove => {
                            // Rechecked under lock: never removes a
                            // pinned or since-replaced generation.
                            if state
                                .store
                                .delete_if_generation(&CacheKey(meta.key.clone()), &meta)
                                .unwrap_or(false)
                            {
                                status.refresh_stale_removed += 1;
                            }
                        }
                        RefreshDecision::Keep {
                            etag,
                            last_modified,
                            fresh_until,
                        } => {
                            // Validators update only on this 200.
                            let _ = state.store.mark_revalidated(
                                &CacheKey(meta.key.clone()),
                                &meta,
                                etag,
                                last_modified,
                                Some(fresh_until),
                            );
                        }
                        RefreshDecision::Ignore => {}
                    }
                }
                Err(_) => status.errors += 1,
            }
        }
    }

    // 3) Integrity, LRU prune to quota, stale tmp/quarantine cleanup.
    if !stopped && state.cache_paused() {
        stopped = true;
    }
    if !stopped && config.nightly.verify_all {
        match state.store.verify_all() {
            Ok(outcome) => {
                status.verified = outcome.verified + outcome.legacy_backfilled;
                status.corrupt_removed = outcome.corrupt_removed;
                // Per-object errors are counted, not fatal to the rest.
                status.errors += outcome.errors;
                state.metrics.record_integrity_counts(
                    outcome.verified,
                    outcome.legacy_backfilled,
                    outcome.corrupt_removed,
                );
            }
            Err(_) => status.errors += 1,
        }
    }
    if !stopped && state.cache_paused() {
        stopped = true;
    }
    if !stopped && config.nightly.prune_to_quota {
        match state
            .store
            .prune_to_quota_outcome(effective_microsoft_cap(&config))
        {
            Ok(outcome) => {
                status.pruned_objects = outcome.objects;
                status.pruned_bytes = outcome.bytes;
            }
            Err(_) => status.errors += 1,
        }
    }
    if !stopped && state.cache_paused() {
        stopped = true;
    }
    if !stopped {
        match state.store.cleanup_old(
            config.nightly.cleanup_tmp_after_hours.saturating_mul(3600),
            config
                .nightly
                .cleanup_quarantine_after_days
                .saturating_mul(86_400),
        ) {
            Ok((tmp, quarantine)) => {
                status.tmp_removed = tmp;
                status.quarantine_removed = quarantine;
            }
            Err(_) => status.errors += 1,
        }
    }

    status.running = false;
    status.last_finished_at = now();
    let success = !stopped && status.errors == 0;
    status.last_result = if stopped {
        "stopped (cache paused)".to_owned()
    } else if status.errors == 0 {
        "ok".to_owned()
    } else {
        format!("completed with {} error(s)", status.errors)
    };
    // Only a successful scheduled run marks the date done. A failed
    // or stopped run stays due; the scheduler retries after an hour
    // instead of hammering every 20 seconds.
    if let Some(date) = scheduled_date {
        if success {
            status.last_scheduled_date = date.to_owned();
            state.nightly_retry_after.store(0, Ordering::Relaxed);
        } else {
            state
                .nightly_retry_after
                .store(now() + 3600, Ordering::Relaxed);
        }
    }
    state.update_nightly(status);
}

enum PrefetchOutcome {
    Stored,
    AlreadyCached,
    /// Fetched but not stored (non-200, no-store, over quota, ...).
    NotStored,
}

fn prefetch_url(state: &AppState, config: &Config, url: &str) -> io::Result<PrefetchOutcome> {
    let (host, path) = parse_prefetch_url(url).map_err(|e| invalid(&e))?;
    if !is_allowed(&config.microsoft_hosts, &host) {
        return Err(invalid("prefetch host is not allowlisted"));
    }
    let key = CacheKey::new("microsoft", &host, &path, None);
    let legacy = CacheKey::legacy_new("microsoft", &host, &path, None);
    let mut prefetch_candidates = vec![key.clone(), legacy];
    prefetch_candidates.extend(legacy_index_lookup(state, &key));
    let already_complete = prefetch_candidates.iter().any(|k| {
        state
            .store
            .peek_meta(k)
            .ok()
            .flatten()
            .is_some_and(|meta| meta.complete && meta.is_fresh(now()))
    });
    if already_complete {
        return Ok(PrefetchOutcome::AlreadyCached);
    }
    let request = Request {
        method: "GET".to_owned(),
        target: path.clone(),
        headers: HashMap::new(),
        body: Vec::new(),
    };
    let mut sink = io::sink();
    let (status, sent, stored) = fetch_upstream(
        &mut sink,
        state,
        &request,
        &host,
        &path,
        Some(&key),
        config.background_downloads.max_bytes_per_second,
        // Prefetch downloads from the internet but serves no client PC.
        false,
        None,
    )
    .map_err(|failure| failure.error)?;
    // Prefetch bytes are internet bytes even though no client PC was
    // served; count them in the persisted totals.
    state.metrics.record_prefetch(&host, sent, status >= 400);
    Ok(if stored {
        PrefetchOutcome::Stored
    } else {
        PrefetchOutcome::NotStored
    })
}

/// Connect to an upstream host trying every resolved address:
/// IPv4 first (shop LANs are IPv4; an AAAA-first answer otherwise
/// burns the whole timeout or fails "Network is unreachable" and
/// masks the real IPv4 error), short per-address cap, and for
/// Delivery Optimization shard names the canonical
/// dl.delivery.mp.microsoft.com addresses appended as fallback
/// (same signed path, original Host header kept by the caller).
/// Failure detail names every address tried.
fn connect_upstream(
    config: &Config,
    host: &str,
    own_addr: Option<SocketAddr>,
    timeout: Duration,
) -> io::Result<TcpStream> {
    let connect_host = config.upstream_connect_host.as_deref().unwrap_or(host);
    let mut addresses: Vec<SocketAddr> = (connect_host, config.upstream_port)
        .to_socket_addrs()
        .map(|iter| iter.collect())
        .unwrap_or_default();
    if config.upstream_connect_host.is_none()
        && host.ends_with(".dl.delivery.mp.microsoft.com")
        && host != "dl.delivery.mp.microsoft.com"
    {
        if let Ok(extra) = ("dl.delivery.mp.microsoft.com", config.upstream_port).to_socket_addrs()
        {
            addresses.extend(extra);
        }
    }
    addresses.retain(|address| !is_self_address(address, config, own_addr));
    if config.network.ipv4_only {
        addresses.retain(|address| address.is_ipv4());
    }
    addresses.sort_by_key(|address| address.is_ipv6());
    addresses.dedup();
    if addresses.is_empty() {
        return Err(invalid(if config.network.ipv4_only {
            "upstream host has no IPv4 address (ipv4_only is on)"
        } else {
            "upstream host did not resolve"
        }));
    }
    let per_address = timeout.min(Duration::from_secs(5));
    let mut failures = Vec::new();
    for address in &addresses {
        match TcpStream::connect_timeout(address, per_address) {
            Ok(stream) => return Ok(stream),
            Err(error) => failures.push(format!("{address}: {error}")),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::ConnectionRefused,
        format!("upstream connect failed ({})", failures.join("; ")),
    ))
}

fn head_upstream(
    _state: &AppState,
    config: &Config,
    host: &str,
    path: &str,
) -> io::Result<(u16, HashMap<String, String>)> {
    let timeout = Duration::from_secs(config.upstream_timeout_seconds);
    let mut upstream = connect_upstream(config, host, None, timeout)?;
    upstream.set_read_timeout(Some(timeout))?;
    upstream.set_write_timeout(Some(timeout))?;
    upstream.write_all(
        format!(
            "HEAD {path} HTTP/1.1\r\nHost: {host}\r\nAccept-Encoding: identity\r\nVia: 1.1 {VIA_MARKER}\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )?;
    let mut reader = DeadlineReader::new(upstream, Instant::now() + timeout);
    let (status, _reason, headers) = read_response_head(&mut reader)?;
    Ok((status, headers))
}

fn handle_cache_object(
    stream: &mut TcpStream,
    state: &AppState,
    request: &Request,
    path: &str,
) -> io::Result<()> {
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    // /api/cache/<key>[/verify|/pin|/delete]
    if parts.len() < 3 || parts.len() > 4 {
        return send_json_error(stream, 404, "not found");
    }
    let Some(key) = CacheKey::parse(parts[2]) else {
        return send_json_error(stream, 400, "invalid cache key");
    };
    match (request.method.as_str(), parts.get(3).copied()) {
        ("POST", Some("verify")) => {
            let outcome = state.store.verify(&key)?;
            state.metrics.record_integrity(outcome.status);
            let status = if outcome.status == VerifyStatus::Missing {
                404
            } else {
                200
            };
            send_json(
                stream,
                status,
                &serde_json::json!({
                    "ok": outcome.status != VerifyStatus::Missing,
                    "key": key.as_str(),
                    "integrity": outcome.status.as_str(),
                    "sha256": outcome.meta.as_ref().and_then(|m| m.sha256.clone()),
                    "verified_at": outcome.meta.as_ref().and_then(|m| m.verified_at),
                }),
                false,
            )
        }
        ("POST", Some("pin")) => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(error) => return send_json_error(stream, 400, &error),
            };
            let Some(pinned) = body.get("pinned").and_then(|v| v.as_bool()) else {
                return send_json_error(stream, 400, "pinned boolean is required");
            };
            match state.store.set_pinned(&key, pinned)? {
                Some(meta) => send_json(
                    stream,
                    200,
                    &serde_json::json!({"ok": true, "key": key.as_str(), "pinned": meta.pinned}),
                    false,
                ),
                None => send_json_error(stream, 404, "cache object not found"),
            }
        }
        ("DELETE", None) | ("POST", Some("delete")) => {
            let deleted = state.store.delete(&key)?;
            send_json(
                stream,
                if deleted { 200 } else { 404 },
                &serde_json::json!({"ok": deleted, "key": key.as_str(), "deleted": deleted}),
                false,
            )
        }
        _ => send_json_error(stream, 405, "method not allowed"),
    }
}

fn json_body(request: &Request) -> Result<serde_json::Value, String> {
    if request.body.is_empty() {
        return Ok(serde_json::json!({}));
    }
    if let Some(content_type) = request.header("content-type") {
        if !content_type
            .to_ascii_lowercase()
            .starts_with("application/json")
        {
            return Err("Content-Type must be application/json".to_owned());
        }
    }
    let value: serde_json::Value =
        serde_json::from_slice(&request.body).map_err(|e| format!("invalid JSON body: {e}"))?;
    if !value.is_object() {
        return Err("JSON body must be an object".to_owned());
    }
    Ok(value)
}

fn send_json(
    stream: &mut TcpStream,
    status: u16,
    value: &serde_json::Value,
    head_only: bool,
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "OK",
    };
    send_bytes(
        stream,
        status,
        reason,
        value.to_string().as_bytes(),
        &[
            ("Content-Type", "application/json"),
            ("Cache-Control", "no-store"),
            ("X-Content-Type-Options", "nosniff"),
        ],
        head_only,
    )
    .map(|_| ())
}

fn send_json_error(stream: &mut TcpStream, status: u16, message: &str) -> io::Result<()> {
    send_json(
        stream,
        status,
        &serde_json::json!({"ok": false, "error": message}),
        false,
    )
}

fn inventory_json(state: &AppState) -> serde_json::Value {
    let items = state.store.inventory().unwrap_or_default();
    let current = now();
    let objects: Vec<serde_json::Value> = items
        .iter()
        .map(|item| {
            let meta = &item.meta;
            let integrity = match item.actual_length {
                None => "missing-data",
                Some(actual) if actual != meta.length => "length-mismatch",
                Some(_) if !meta.complete => "partial-hash-recorded",
                Some(_) if meta.sha256.is_some() => "hash-recorded",
                Some(_) => "legacy-unverified",
            };
            serde_json::json!({
                "key": meta.key,
                "service": meta.service,
                "host": meta.host,
                "path_and_query": meta.path_and_query,
                "length": meta.length,
                "stored_bytes": meta.stored_bytes(),
                "complete": meta.complete,
                "coverage_percent": meta.coverage_percent(),
                "actual_length": item.actual_length,
                "content_type": meta.content_type,
                "etag": meta.etag,
                "last_modified": meta.last_modified,
                "created_at": meta.created_at,
                "last_accessed_at": meta.last_accessed_at,
                "age_seconds": current.saturating_sub(meta.created_at),
                "pinned": meta.pinned,
                "sha256": meta.sha256,
                "verified_at": meta.verified_at,
                "integrity": integrity,
            })
        })
        .collect();
    serde_json::json!({
        "ok": true,
        "cache_paused": state.cache_paused(),
        "objects": objects,
        "total_objects": items.len(),
        "total_bytes": items.iter().map(|i| i.meta.stored_bytes()).sum::<u64>(),
    })
}

fn authorized(state: &AppState, request: &Request) -> bool {
    let config = state.config();
    let Some(expected) = config.management_token.as_deref() else {
        return true;
    };
    request.header("x-cache-meshy-token") == Some(expected)
        || request
            .header("authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            == Some(expected)
}

/// CSRF gate for the management API. State-changing calls must carry
/// the panel's custom header and a JSON content type (neither can be
/// produced by a cross-site form or simple request), and a present
/// `Origin` must match `Host` on every API call.
fn management_request_allowed(request: &Request) -> Result<(), &'static str> {
    if let Some(origin) = request.header("origin") {
        if !origin_matches_host(origin, request.header("host")) {
            return Err("cross-origin management request rejected");
        }
    }
    let state_changing = matches!(request.method.as_str(), "POST" | "PUT" | "PATCH" | "DELETE");
    if state_changing {
        match request.header(CSRF_HEADER) {
            Some(value) if !value.trim().is_empty() => {}
            _ => return Err("missing X-Cache-Meshy-Request header"),
        }
        let json = request.header("content-type").is_some_and(|value| {
            value
                .trim()
                .to_ascii_lowercase()
                .starts_with("application/json")
        });
        if !json {
            return Err("Content-Type must be application/json");
        }
    }
    Ok(())
}

fn origin_matches_host(origin: &str, host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    let Some(authority) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = authority.split('/').next().unwrap_or("");
    !authority.is_empty() && !authority.contains('@') && authority.eq_ignore_ascii_case(host.trim())
}

fn metrics_json(state: &AppState) -> serde_json::Value {
    let config = state.config();
    let snapshot = state.metrics.snapshot();
    let catalog = Catalog::load(&config.catalog_path).unwrap_or_default();
    let mut software_versions = 0_u64;
    let mut software_files_present = 0_u64;
    let mut software_stored_bytes = 0_u64;
    for app in &catalog.apps {
        for version in &app.versions {
            software_versions += 1;
            let path = version_path(&config.software_dir, app, version);
            if let Ok(metadata) = fs::metadata(path) {
                software_files_present += 1;
                software_stored_bytes += metadata.len();
            }
        }
    }
    let inventory = state.store.inventory().unwrap_or_default();
    let cached_objects = inventory.len();
    let cached_bytes: u64 = inventory.iter().map(|i| i.meta.stored_bytes()).sum();
    let hashed_objects = inventory
        .iter()
        .filter(|i| i.meta.sha256.is_some() || !i.meta.complete)
        .count();
    let legacy_objects = cached_objects - hashed_objects;
    let pinned_objects = inventory.iter().filter(|i| i.meta.pinned).count();
    let length_mismatch_objects = inventory
        .iter()
        .filter(|i| i.actual_length != Some(i.meta.length))
        .count();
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
            "cache_paused".to_owned(),
            serde_json::json!(state.cache_paused()),
        );
        object.insert(
            "cache_stopped".to_owned(),
            serde_json::json!(state.cache_paused()),
        );
        object.insert(
            "setup_completed".to_owned(),
            serde_json::json!(config.setup_completed),
        );
        object.insert("timezone".to_owned(), serde_json::json!(config.timezone));
        object.insert(
            "miss_reasons".to_owned(),
            serde_json::json!(snapshot.counters.miss_reasons),
        );
        object.insert("nightly".to_owned(), nightly_json(state));
        object.insert(
            "router".to_owned(),
            state
                .router_heartbeat
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(serde_json::Value::Null),
        );
        object.insert(
            "integrity".to_owned(),
            serde_json::json!({
                "hashed_objects": hashed_objects,
                "legacy_objects": legacy_objects,
                "pinned_objects": pinned_objects,
                "length_mismatch_objects": length_mismatch_objects,
                "verified_total": snapshot.counters.integrity_verified,
                "legacy_backfilled_total": snapshot.counters.integrity_legacy_backfilled,
                "corrupt_removed_total": snapshot.counters.integrity_corrupt_removed,
            }),
        );
        object.insert(
            "paths".to_owned(),
            serde_json::json!({
                "cache_dir": config.cache_dir.display().to_string(),
                "objects_dir": config.cache_dir.join("objects").display().to_string(),
                "quarantine_dir": config.cache_dir.join("quarantine").display().to_string(),
                "software_dir": config.software_dir.display().to_string(),
                "catalog_path": config.catalog_path.display().to_string(),
                "metrics_path": config.metrics_path.display().to_string(),
                "observation_log": config.observation_log.display().to_string(),
            }),
        );
        object.insert(
            "disk".to_owned(),
            disk_json(state, &config, cached_bytes, software_stored_bytes),
        );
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
                "microsoft_bytes": config.quotas.microsoft_bytes,
                "software_bytes": config.quotas.software_bytes,
                "total_bytes": config.quotas.total_bytes,
                "microsoft_used_bytes": cached_bytes,
                "software_used_bytes": software_stored_bytes,
                "total_used_bytes": cached_bytes + software_stored_bytes,
                "microsoft_over_quota": cached_bytes > config.quotas.microsoft_bytes,
                "software_over_quota": software_stored_bytes > config.quotas.software_bytes,
                "total_over_quota": cached_bytes + software_stored_bytes > config.quotas.total_bytes,
                "effective_microsoft_cap_bytes": effective_microsoft_cap(&config),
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

fn disk_json(
    state: &AppState,
    config: &Config,
    microsoft_bytes: u64,
    software_bytes: u64,
) -> serde_json::Value {
    // Directory walks + df are cached for 30s; the panel refreshes every 5s.
    if let Ok(cache) = state.disk_cache.lock() {
        if let Some((at, value)) = &*cache {
            if at.elapsed() < Duration::from_secs(30) {
                return value.clone();
            }
        }
    }
    let cache_tree = dir_size_bounded(&config.cache_dir, 200_000);
    let software_tree = dir_size_bounded(&config.software_dir, 200_000);
    let other_files = file_size(&config.metrics_path)
        + file_size(&config.observation_log)
        + file_size(&config.catalog_path);
    let app_total = cache_tree + software_tree + other_files;
    let other_app = app_total.saturating_sub(microsoft_bytes + software_bytes);

    let cache_fs = filesystem_for(&config.cache_dir);
    let software_fs = filesystem_for(&config.software_dir);
    let same = match (&cache_fs, &software_fs) {
        (Some(a), Some(b)) => a.filesystem == b.filesystem && a.mount_point == b.mount_point,
        _ => false,
    };
    let mut disks = Vec::new();
    let mut push_disk = |info: &Option<crate::disk::FilesystemInfo>,
                         roles: Vec<&str>,
                         app_bytes: u64,
                         path: &Path| {
        let (total, used, available) = match info {
            Some(i) => (
                Some(i.total_bytes),
                Some(i.used_bytes),
                Some(i.available_bytes),
            ),
            None => (None, None, None),
        };
        let pct = |n: u64| {
            total
                .filter(|t| *t > 0)
                .map(|t| n as f64 * 100.0 / t as f64)
        };
        disks.push(serde_json::json!({
            "roles": roles,
            "path": path.display().to_string(),
            "filesystem": info.as_ref().map(|i| i.filesystem.clone()),
            "mount_point": info.as_ref().map(|i| i.mount_point.clone()),
            "total_bytes": total,
            "used_bytes": used,
            "available_bytes": available,
            "used_percent": used.and_then(pct),
            "app_bytes": app_bytes,
            "app_percent_of_disk": pct(app_bytes),
            "app_percent_of_used": used.filter(|u| *u > 0).map(|u| app_bytes as f64 * 100.0 / u as f64),
            "other_used_bytes": used.map(|u| u.saturating_sub(app_bytes)),
        }));
    };
    if same {
        push_disk(
            &cache_fs,
            vec!["cache", "software"],
            app_total,
            &config.cache_dir,
        );
    } else {
        push_disk(
            &cache_fs,
            vec!["cache"],
            cache_tree + other_files,
            &config.cache_dir,
        );
        push_disk(
            &software_fs,
            vec!["software"],
            software_tree,
            &config.software_dir,
        );
    }
    let value = serde_json::json!({
        "disks": disks,
        "app_bytes": app_total,
        "breakdown": {
            "microsoft_cache_bytes": microsoft_bytes,
            "software_bytes": software_bytes,
            "other_app_bytes": other_app,
        },
    });
    if let Ok(mut cache) = state.disk_cache.lock() {
        *cache = Some((Instant::now(), value.clone()));
    }
    value
}

fn serve_software(
    stream: &mut TcpStream,
    state: &AppState,
    request: &Request,
    path: &str,
) -> io::Result<()> {
    let config = state.config();
    // Percent-decode each segment separately and reject anything that
    // decodes to a separator/NUL, so an encoded name can match the
    // catalog but can never traverse out of the software directory.
    let parts: Option<Vec<String>> = path
        .trim_start_matches('/')
        .split('/')
        .map(percent_decode_segment)
        .collect();
    let Some(parts) = parts.filter(|parts| parts.len() == 4) else {
        return send_text(stream, 404, "Not Found", "not found\n", &[]).map(|_| ());
    };
    let catalog = match Catalog::load(&config.catalog_path) {
        Ok(catalog) => catalog,
        Err(error) => {
            record_software(state, stream, request, path, "SOFTWARE-ERROR", 500, 0);
            return send_text(stream, 500, "Internal Server Error", &error, &[]).map(|_| ());
        }
    };
    let Some((app, version)) = catalog.find(&parts[1], &parts[2]) else {
        record_software(state, stream, request, path, "SOFTWARE-ERROR", 404, 0);
        return send_text(stream, 404, "Not Found", "not found\n", &[]).map(|_| ());
    };
    if version.filename != parts[3] {
        record_software(state, stream, request, path, "SOFTWARE-ERROR", 404, 0);
        return send_text(stream, 404, "Not Found", "not found\n", &[]).map(|_| ());
    }
    // Software quota admission: a single installer larger than the
    // whole software quota can never fit; refuse it loudly instead
    // of silently exceeding the quota. (Files already placed by the
    // operator are never deleted by quota enforcement; the panel
    // flags the repository over-quota instead.)
    if version.size_bytes > config.quotas.software_bytes {
        record_software(state, stream, request, path, "SOFTWARE-ERROR", 507, 0);
        return send_text(
            stream,
            507,
            "Insufficient Storage",
            "installer exceeds the software quota\n",
            &[],
        )
        .map(|_| ());
    }
    // Size and SHA-256 are verified before any byte is served, and
    // the verified handle is what gets served.
    let file = match verify_software(&config.software_dir, app, version) {
        Ok(SoftwareFile::Verified(file)) => file,
        Ok(SoftwareFile::Missing) => {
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
        Ok(SoftwareFile::Corrupt) => {
            record_software(state, stream, request, path, "SOFTWARE-ERROR", 500, 0);
            return send_text(
                stream,
                500,
                "Internal Server Error",
                "installer failed integrity check\n",
                &[],
            )
            .map(|_| ());
        }
        Err(_) => {
            record_software(state, stream, request, path, "SOFTWARE-ERROR", 500, 0);
            return send_text(
                stream,
                500,
                "Internal Server Error",
                "cannot read file\n",
                &[],
            )
            .map(|_| ());
        }
    };
    let (status, sent, result) = serve_open_file(
        stream,
        &state.metrics,
        file,
        version.size_bytes,
        request.header("range"),
        request.method == "HEAD",
        "application/octet-stream",
        "SOFTWARE",
    );
    record_software(
        state,
        stream,
        request,
        path,
        // HEAD is not a download, and a 416 error body is not
        // software bytes served.
        if result.is_err() || status == 416 {
            "SOFTWARE-ERROR"
        } else if request.method == "HEAD" {
            "SOFTWARE-HEAD"
        } else {
            "SOFTWARE"
        },
        status,
        if status == 416 { 0 } else { sent },
    );
    Ok(())
}

/// Decode one URL path segment. Rejects bad escapes, invalid UTF-8,
/// and decoded `/`, `\\` or NUL (path traversal), plus literal
/// backslashes. `+` stays literal, as it should in a path.
fn percent_decode_segment(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = segment.get(i + 1..i + 3)?;
                decoded.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            }
            b'\\' => return None,
            byte => {
                decoded.push(byte);
                i += 1;
            }
        }
    }
    let decoded = String::from_utf8(decoded).ok()?;
    if decoded.contains('/') || decoded.contains('\\') || decoded.contains('\0') {
        return None;
    }
    Some(decoded)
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
            seq: 0,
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
            miss_reason: None,
            coverage_percent: None,
            error: None,
        },
        false,
    );
}

fn handle_proxy(
    stream: &mut TcpStream,
    state: &Arc<AppState>,
    request: &Request,
) -> io::Result<()> {
    let config = state.config();
    let client = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".to_owned());
    let own_addr = stream.local_addr().ok();
    let (host, path) = match parse_proxy_target(request) {
        Ok(value) => value,
        Err(error) => {
            let sent = send_text(stream, 400, "Bad Request", &format!("{error}\n"), &[])?;
            log(
                state, &client, request, "", "/", false, "ERROR", 400, sent, None, None,
            );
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
            is_allowed(&config.microsoft_hosts, &host),
            "REJECTED",
            405,
            sent,
            None,
            None,
        );
        return Ok(());
    }
    let candidate = is_allowed(&config.microsoft_hosts, &host);
    // Loop guard, applied to pass-through exactly like cached hosts:
    // a request that already passed through this cache (Via marker),
    // or one aimed at this machine's own proxy/management address,
    // must never be fetched again or it recurses until threads run out.
    if request
        .header("via")
        .is_some_and(|via| via.to_ascii_lowercase().contains(VIA_MARKER))
        || is_self_target(&host, &config, own_addr)
    {
        let sent = send_text(
            stream,
            508,
            "Loop Detected",
            "request would loop through this cache\n",
            &[],
        )?;
        log(
            state, &client, request, &host, &path, candidate, "REJECTED", 508, sent, None, None,
        );
        return Ok(());
    }
    if !candidate && config.unknown_host_policy == UnknownHostPolicy::Reject {
        let sent = send_text(stream, 403, "Forbidden", "host is not allowlisted\n", &[])?;
        log(
            state, &client, request, &host, &path, false, "REJECTED", 403, sent, None, None,
        );
        return Ok(());
    }

    let key = CacheKey::new("microsoft", &host, &path, None);
    let legacy_key = CacheKey::legacy_new("microsoft", &host, &path, None);
    // Paused caching is a full bypass for allowlisted hosts too: no HIT
    // is served and nothing new is stored; traffic passes upstream.
    let caching_active = candidate && !state.cache_paused();
    let mut miss_info: Option<MissInfo> = if candidate && state.cache_paused() {
        Some(MissInfo {
            reason: "paused",
            coverage_percent: None,
        })
    } else {
        None
    };
    // A multi-range request is answered 200 with the full body (Range
    // ignored), so it behaves exactly like a plain GET here.
    let range_header = request
        .header("range")
        .filter(|range| !is_multi_range(range));
    if caching_active && request.method == "GET" {
        match try_serve_cached(
            stream,
            state,
            &config,
            request,
            &host,
            &path,
            &key,
            &legacy_key,
        )? {
            ServeOutcome::Served(status, sent, partial) => {
                log(
                    state,
                    &client,
                    request,
                    &host,
                    &path,
                    true,
                    if partial {
                        "ERROR-PARTIAL"
                    } else if status == 416 {
                        "RANGE-ERROR"
                    } else {
                        "HIT"
                    },
                    status,
                    sent,
                    None,
                    None,
                );
                return Ok(());
            }
            ServeOutcome::Miss(info) => miss_info = Some(info),
        }
    }

    // Coalesce simultaneous fills of the same object/range. Followers
    // wait, then re-check the cache instead of downloading the same
    // bytes again. Distinct Delivery Optimization ranges use distinct
    // locks, so parallel chunk downloads never serialize on each other.
    let _fill_guard = if caching_active && request.method == "GET" {
        Some(state.fill_lock(&fill_lock_key(&key, range_header)))
    } else {
        None
    };
    if caching_active && request.method == "GET" {
        match try_serve_cached(
            stream,
            state,
            &config,
            request,
            &host,
            &path,
            &key,
            &legacy_key,
        )? {
            ServeOutcome::Served(status, sent, partial) => {
                log(
                    state,
                    &client,
                    request,
                    &host,
                    &path,
                    true,
                    if partial {
                        "ERROR-PARTIAL"
                    } else if status == 416 {
                        "RANGE-ERROR"
                    } else {
                        "HIT"
                    },
                    status,
                    sent,
                    None,
                    None,
                );
                return Ok(());
            }
            ServeOutcome::Miss(info) => miss_info = Some(info),
        }
    }

    match fetch_upstream(
        stream,
        state,
        request,
        &host,
        &path,
        caching_active.then_some(&key),
        0,
        true,
        own_addr,
    ) {
        Ok((status, sent, cached)) => {
            log(
                state,
                &client,
                request,
                &host,
                &path,
                candidate,
                // HEAD transfers no body and an upstream 4xx/5xx is
                // not a cache MISS: neither may pollute the hit rate
                // or the fetched-bytes totals as a download.
                if request.method == "HEAD" {
                    "HEAD"
                } else if status >= 400 {
                    "UPSTREAM-ERROR"
                } else if cached {
                    "MISS-STORED"
                } else if caching_active {
                    "MISS"
                } else {
                    "PASSTHROUGH"
                },
                status,
                sent,
                miss_info.as_ref(),
                None,
            );
            Ok(())
        }
        Err(failure) => match failure.partial {
            // Headers (and part of the body) already reached the
            // client. Appending a 502 would corrupt the response;
            // close and log what was actually sent instead.
            Some((status, sent)) => {
                eprintln!(
                    "upstream fetch failed mid-response for {host}{path}: {}",
                    failure.error
                );
                log(
                    state,
                    &client,
                    request,
                    &host,
                    &path,
                    candidate,
                    "ERROR-PARTIAL",
                    status,
                    sent,
                    miss_info.as_ref(),
                    Some(&failure.error.to_string()),
                );
                Ok(())
            }
            None => {
                let reason = if failure.status == 508 {
                    "Loop Detected"
                } else {
                    "Bad Gateway"
                };
                let sent = send_text(
                    stream,
                    failure.status,
                    reason,
                    &format!("upstream fetch failed: {}\n", failure.error),
                    &[],
                )?;
                log(
                    state,
                    &client,
                    request,
                    &host,
                    &path,
                    candidate,
                    if failure.status == 508 {
                        "REJECTED"
                    } else {
                        "ERROR"
                    },
                    failure.status,
                    sent,
                    miss_info.as_ref(),
                    Some(&failure.error.to_string()),
                );
                Ok(())
            }
        },
    }
}

/// Why a cache candidate was not served, for logs/metrics.
#[derive(Debug, Clone)]
struct MissInfo {
    reason: &'static str,
    coverage_percent: Option<f64>,
}

enum ServeOutcome {
    /// (status, bytes sent, failed-after-headers)
    Served(u16, u64, bool),
    Miss(MissInfo),
}

/// Consolidate legacy/shard objects for this canonical key into the
/// canonical object: rekey the best one when canonical is absent,
/// merge the rest (partial coverage unions, complete wins). Runs
/// before serving/fetching so a chunk fill never splits coverage
/// across shard keys again. Incompatible objects are left in place
/// and forgotten for this process to avoid retrying every request.
fn migrate_legacy(state: &AppState, key: &CacheKey, legacy_key: &CacheKey) {
    let mut candidates: Vec<CacheKey> = Vec::new();
    if legacy_key != key {
        candidates.push(legacy_key.clone());
    }
    for indexed in legacy_index_lookup(state, key) {
        if &indexed != key && !candidates.contains(&indexed) {
            candidates.push(indexed);
        }
    }
    if candidates.is_empty() {
        return;
    }
    // Only objects that actually exist, best first (complete, then
    // most coverage) so the rekey seed is the most useful one.
    let mut existing: Vec<(CacheKey, ObjectMeta)> = candidates
        .into_iter()
        .filter_map(|candidate| {
            state
                .store
                .peek_meta(&candidate)
                .ok()
                .flatten()
                .map(|meta| (candidate, meta))
        })
        .collect();
    existing.sort_by_key(|(_, meta)| {
        (
            std::cmp::Reverse(meta.complete),
            std::cmp::Reverse(meta.stored_bytes()),
        )
    });
    if state.store.peek_meta(key).ok().flatten().is_none() {
        if let Some((seed, meta)) = existing.first().cloned() {
            if state
                .store
                .rekey(
                    &seed,
                    key,
                    &canonical_host(&meta.host),
                    &redacted_path_and_query(&meta.path_and_query),
                )
                .unwrap_or(false)
            {
                existing.retain(|(candidate, _)| candidate != &seed);
            }
        }
    }
    for (candidate, _) in &existing {
        let _ = state.store.merge_into(key, candidate);
    }
    legacy_index_forget(state, key);
}

#[allow(clippy::too_many_arguments)]
fn try_serve_cached(
    stream: &mut TcpStream,
    state: &AppState,
    config: &Config,
    request: &Request,
    host: &str,
    path: &str,
    key: &CacheKey,
    legacy_key: &CacheKey,
) -> io::Result<ServeOutcome> {
    migrate_legacy(state, key, legacy_key);
    let Some(mut meta) = state.store.peek_meta(key)? else {
        return Ok(ServeOutcome::Miss(MissInfo {
            reason: "no-object",
            coverage_percent: None,
        }));
    };
    // Multi-range: ignore Range and serve the full object with 200.
    let range_header = request
        .header("range")
        .filter(|range| !is_multi_range(range));
    let range = match range_header {
        Some(header) => match parse_range(header, meta.length) {
            Ok(range) => range,
            // Unsatisfiable/malformed: let upstream answer, unless
            // the object is complete and we can answer 416 exactly.
            Err(_) if meta.complete => None,
            Err(_) => {
                return Ok(ServeOutcome::Miss(MissInfo {
                    reason: "range-unsatisfiable",
                    coverage_percent: Some(meta.coverage_percent()),
                }))
            }
        },
        None => None,
    };
    if !meta.complete && range.is_none() {
        // Partial coverage cannot answer a full GET (or a bad range).
        return Ok(ServeOutcome::Miss(MissInfo {
            reason: "partial-coverage",
            coverage_percent: Some(meta.coverage_percent()),
        }));
    }
    if !meta.is_fresh(now()) {
        // Past its freshness window: conditional HEAD revalidation
        // first. Same generation extends freshness and serves a HIT;
        // gone/changed removes it; an inconclusive HEAD falls
        // through to the upstream fetch, whose compatible chunk
        // commit extends freshness instead of discarding.
        match revalidate_stale(state, config, host, path, key, &meta) {
            Revalidation::Fresh => {
                meta = state.store.peek_meta(key)?.unwrap_or(meta);
            }
            Revalidation::Removed => {
                return Ok(ServeOutcome::Miss(MissInfo {
                    reason: "stale-removed",
                    coverage_percent: Some(meta.coverage_percent()),
                }))
            }
            Revalidation::Inconclusive => {
                return Ok(ServeOutcome::Miss(MissInfo {
                    reason: "stale",
                    coverage_percent: Some(meta.coverage_percent()),
                }))
            }
        }
    }
    // Verify before serving any byte: whole-object SHA-256 for
    // complete objects, per-interval SHA-256 for partial ranges.
    // Corrupt data is dropped/quarantined and the caller refetches.
    let (outcome, file) = match range {
        Some(range) if !meta.complete => state.store.verify_range(key, range)?,
        _ => state.store.verify_and_open(key)?,
    };
    state.metrics.note_integrity(outcome.status);
    let (Some(meta), Some((file, _read_guard))) = (outcome.meta, file) else {
        return Ok(ServeOutcome::Miss(MissInfo {
            reason: if outcome.status == VerifyStatus::CorruptRemoved {
                "corrupt"
            } else if !meta.complete {
                "partial-coverage"
            } else {
                "no-object"
            },
            coverage_percent: Some(meta.coverage_percent()),
        }));
    };
    // _read_guard stays alive until after the serve below, so no
    // commit can overwrite the verified bytes mid-response.
    let _ = state.store.touch(key);
    let (status, sent, result) = serve_open_file(
        stream,
        &state.metrics,
        file,
        meta.length,
        range_header,
        false,
        meta.content_type
            .as_deref()
            .unwrap_or("application/octet-stream"),
        "HIT",
    );
    Ok(ServeOutcome::Served(status, sent, result.is_err()))
}

enum Revalidation {
    Fresh,
    Removed,
    Inconclusive,
}

fn revalidate_stale(
    state: &AppState,
    config: &Config,
    host: &str,
    path: &str,
    key: &CacheKey,
    meta: &ObjectMeta,
) -> Revalidation {
    let Ok((status_code, headers)) = head_upstream(state, config, host, path) else {
        return Revalidation::Inconclusive;
    };
    match refresh_decision(meta, status_code, &headers, now()) {
        RefreshDecision::Keep {
            etag,
            last_modified,
            fresh_until,
        } => {
            let _ = state
                .store
                .mark_revalidated(key, meta, etag, last_modified, Some(fresh_until));
            Revalidation::Fresh
        }
        RefreshDecision::Remove => {
            if state.store.delete_if_generation(key, meta).unwrap_or(false) {
                Revalidation::Removed
            } else {
                // Pinned or replaced since: fetch upstream; the
                // complete object itself is never deleted here.
                Revalidation::Inconclusive
            }
        }
        RefreshDecision::Ignore => Revalidation::Inconclusive,
    }
}

fn legacy_index_lookup(state: &AppState, canonical: &CacheKey) -> Vec<CacheKey> {
    let mut index = state.legacy_index.lock().unwrap_or_else(|e| e.into_inner());
    if index.is_none() {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for meta in state.store.list().unwrap_or_default() {
            // Complete and partial alike: shard partials hold real
            // coverage that must merge, not redownload.
            let computed = CacheKey::new("microsoft", &meta.host, &meta.path_and_query, None);
            if computed.as_str() != meta.key {
                let entry = map.entry(computed.as_str().to_owned()).or_default();
                if !entry.contains(&meta.key) {
                    entry.push(meta.key.clone());
                }
            }
        }
        *index = Some(map);
    }
    index
        .as_ref()
        .and_then(|map| map.get(canonical.as_str()))
        .map(|keys| keys.iter().map(|key| CacheKey(key.clone())).collect())
        .unwrap_or_default()
}

fn legacy_index_forget(state: &AppState, canonical: &CacheKey) {
    if let Some(map) = state
        .legacy_index
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
    {
        map.remove(canonical.as_str());
    }
}

fn parse_proxy_target(request: &Request) -> Result<(String, String), String> {
    if let Some(rest) = request.target.strip_prefix("http://") {
        let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, tail) = rest.split_at(authority_end);
        let path = if tail.is_empty() {
            "/".to_owned()
        } else if let Some(query) = tail.strip_prefix('?') {
            format!("/?{query}")
        } else {
            tail.to_owned()
        };
        // Rejects userinfo and any port other than 80 instead of
        // silently fetching port 80 for another service.
        return Ok((parse_authority(authority)?, path));
    }
    if request.target.starts_with("https://") || request.method == "CONNECT" {
        return Err("HTTPS interception is not supported".to_owned());
    }
    let authority = request
        .header("host")
        .ok_or_else(|| "missing Host header".to_owned())?;
    let path = if request.target.starts_with('/') {
        request.target.clone()
    } else {
        format!("/{}", request.target)
    };
    Ok((parse_authority(authority)?, path))
}

/// True when connecting to `address` would reach one of this process's
/// own listeners: the port is a listen port and the IP is loopback,
/// unspecified, a configured listen address, or the local address the
/// client connected to. Fetching it would recurse into ourselves.
fn is_self_address(address: &SocketAddr, config: &Config, own_addr: Option<SocketAddr>) -> bool {
    if address.port() != config.proxy_listen.port()
        && address.port() != config.management_listen.port()
    {
        return false;
    }
    let ip = address.ip();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip == config.proxy_listen.ip()
        || ip == config.management_listen.ip()
        || own_addr.is_some_and(|own| own.ip() == ip)
}

/// Host-level loop check before DNS: a literal loopback/own IP (or
/// `localhost`) fetched on a listen port is this cache itself. Names
/// that merely resolve to us are filtered again after resolution in
/// fetch_upstream, and the Via marker catches any remaining path.
fn is_self_target(host: &str, config: &Config, own_addr: Option<SocketAddr>) -> bool {
    if config.upstream_port != config.proxy_listen.port()
        && config.upstream_port != config.management_listen.port()
    {
        return false;
    }
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => is_self_address(&SocketAddr::new(ip, config.upstream_port), config, own_addr),
        Err(_) => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn fetch_upstream(
    client: &mut dyn Write,
    state: &AppState,
    request: &Request,
    host: &str,
    path: &str,
    cache_key: Option<&CacheKey>,
    max_bytes_per_second: u64,
    serve_to_client: bool,
    own_addr: Option<SocketAddr>,
) -> Result<(u16, u64, bool), FetchFailure> {
    let config = state.config();
    let timeout = Duration::from_secs(config.upstream_timeout_seconds);
    let mut upstream = connect_upstream(&config, host, own_addr, timeout)?;
    upstream.set_read_timeout(Some(timeout))?;
    upstream.set_write_timeout(Some(timeout))?;

    let mut outgoing = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nAccept-Encoding: identity\r\nConnection: close\r\n",
        request.method, path, host
    );
    // Hop marker: if this request ever comes back to us (steering
    // includes the cache, target resolves to our address), the Via
    // check in handle_proxy rejects it instead of looping.
    match request.header("via") {
        Some(via) if !via.trim().is_empty() => {
            outgoing.push_str(&format!("Via: {}, 1.1 {VIA_MARKER}\r\n", via.trim()))
        }
        _ => outgoing.push_str(&format!("Via: 1.1 {VIA_MARKER}\r\n")),
    }
    // Multi-range is answered with the full body: do not forward it,
    // or upstream may reply with a multipart response we cannot store.
    if let Some(range) = request.header("range").filter(|r| !is_multi_range(r)) {
        outgoing.push_str(&format!("Range: {range}\r\n"));
    }
    if let Some(user_agent) = request.header("user-agent") {
        outgoing.push_str(&format!("User-Agent: {user_agent}\r\n"));
    }
    outgoing.push_str("\r\n");
    upstream.write_all(outgoing.as_bytes())?;

    let mut reader = DeadlineReader::new(upstream, Instant::now() + timeout);
    let (status, reason, headers) = read_response_head(&mut reader)?;
    // The body may legitimately take far longer than the head deadline.
    reader.clear_deadline(timeout)?;
    let content_length = match headers.get("content-length") {
        Some(value) => Some(
            value
                .parse::<u64>()
                .map_err(|_| invalid("invalid upstream Content-Length"))?,
        ),
        None => None,
    };
    let chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let encoded = headers
        .get("content-encoding")
        .is_some_and(|v| !v.eq_ignore_ascii_case("identity"));
    // 1xx, 204 and 304 never carry a body, whatever Content-Length
    // claims; waiting for one would hang until the upstream closes.
    let body_allowed =
        request.method != "HEAD" && !(100..200).contains(&status) && status != 204 && status != 304;

    // Store complete 200 bodies, and 206 Delivery Optimization chunks
    // into the sparse object. An upstream that ignores Range and
    // answers 200 stores the complete object as before. Encoded bodies
    // are forwarded with their Content-Encoding but never stored: the
    // cache key does not distinguish encodings.
    let content_range = headers
        .get("content-range")
        .and_then(|value| parse_content_range(value));
    // Quota admission (below) decides whether these may be stored:
    // the effective cap is the Microsoft quota limited by the total
    // quota minus software, with in-flight fills reserved against it.
    // A sparse chunk is admitted by its covered bytes, not the full
    // object length.
    let store_full = cache_key.is_some()
        && request.method == "GET"
        && status == 200
        && body_allowed
        && content_length.is_some()
        && !encoded;
    let store_chunk = cache_key.is_some()
        && request.method == "GET"
        && status == 206
        && body_allowed
        && !encoded
        && content_range
            .is_some_and(|(range, _total)| content_length.is_none_or(|len| len == range.len()));
    // Freshness/privacy: no-store/private/no-cache, Set-Cookie, an
    // uncaptured Vary, or a request carrying credentials/cookies is
    // never stored. Mutable metadata gets a short TTL.
    let request_private = request.header("authorization").is_some()
        || request.header("cookie").is_some()
        || request.header("cache-control").is_some_and(|cc| {
            cc.split(',').any(|d| {
                matches!(
                    d.trim()
                        .split('=')
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .as_str(),
                    "no-store" | "no-cache"
                )
            })
        });
    let fresh_until = if request_private {
        None
    } else {
        match freshness(
            &headers,
            path,
            headers.get("content-type").map(String::as_str),
            now(),
        ) {
            Freshness::Store { fresh_until } => Some(fresh_until),
            Freshness::NoStore => None,
        }
    };
    let store_full = store_full && fresh_until.is_some();
    let store_chunk = store_chunk && fresh_until.is_some();
    // Reserve quota for the bytes this fill will add (minus what the
    // object already covers). Over quota: stream uncached.
    let _quota_reservation = if store_full || store_chunk {
        let key = cache_key.expect("checked");
        let existing = state
            .store
            .peek_meta(key)
            .ok()
            .flatten()
            .map(|meta| meta.stored_bytes())
            .unwrap_or(0);
        let additional = if store_full {
            content_length.unwrap_or(0).saturating_sub(existing)
        } else {
            content_range.map(|(range, _)| range.len()).unwrap_or(0)
        };
        match try_reserve_quota(state, &config, additional) {
            Some(reservation) => Some(reservation),
            None => {
                eprintln!(
                    "quota admission refused storing {host}{path} ({additional} new bytes); streaming uncached"
                );
                None
            }
        }
    } else {
        None
    };
    let can_store = (store_full || store_chunk) && _quota_reservation.is_some();
    let mut temp_file = None;
    let mut temp_path = None;
    if can_store {
        // A full disk or unwritable cache dir must not fail the client
        // request: stream the body uncached instead.
        match state
            .store
            .temp_path(cache_key.expect("checked"))
            .and_then(|path| File::create(&path).map(|file| (path, file)))
        {
            Ok((path, file)) => {
                temp_path = Some(path);
                temp_file = Some(file);
            }
            Err(error) => {
                eprintln!("cannot create cache temp file, streaming uncached: {error}");
            }
        }
    }

    let mut response_head = format!("HTTP/1.1 {status} {reason}\r\n");
    for name in [
        "content-type",
        "content-encoding",
        "etag",
        "last-modified",
        "content-range",
        "accept-ranges",
        // Without Location a CDN redirect reaches the client as a dead
        // 3xx with nowhere to go; the redirect itself is never stored.
        "location",
        "content-disposition",
        "cache-control",
        "expires",
        "set-cookie",
        "vary",
    ] {
        if let Some(value) = headers.get(name) {
            response_head.push_str(&format!("{}: {}\r\n", title_case(name), value));
        }
    }
    // Framing: a chunked upstream body is dechunked while streaming,
    // so its Content-Length (if any) describes different bytes and
    // must not be forwarded; the body is framed by connection close.
    // HEAD keeps the length a GET would have returned.
    if let Some(length) = content_length {
        if request.method == "HEAD" || (body_allowed && !chunked) {
            response_head.push_str(&format!("Content-Length: {length}\r\n"));
        }
    }
    response_head.push_str(&format!(
        "X-Cache: {}\r\nConnection: close\r\n\r\n",
        if cache_key.is_some() {
            "MISS"
        } else {
            "PASSTHROUGH"
        }
    ));
    if let Err(error) = client.write_all(response_head.as_bytes()) {
        drop(temp_file.take());
        if let Some(path) = &temp_path {
            let _ = fs::remove_file(path);
        }
        return Err(FetchFailure::partial(error, status, 0));
    }

    // MISS fill and pass-through both download from the internet and serve
    // the client at the same time; prefetch only downloads.
    let live = LiveCounting {
        metrics: &state.metrics,
        count_internet: true,
        count_client: serve_to_client,
    };
    let (sent, copy_result) = if !body_allowed {
        (0, Ok(()))
    } else if chunked {
        copy_chunked(
            &mut reader,
            client,
            &mut temp_file,
            max_bytes_per_second,
            live,
        )
    } else if let Some(length) = content_length {
        copy_exact(
            &mut reader,
            client,
            &mut temp_file,
            length,
            max_bytes_per_second,
            live,
        )
    } else {
        copy_to_eof(
            &mut reader,
            client,
            &mut temp_file,
            max_bytes_per_second,
            live,
        )
    };
    if let Err(error) = copy_result {
        // Headers already reached the client: report a partial failure
        // so the caller closes and logs instead of appending a 502.
        // Never leave a partial .part behind to be mistaken for data.
        drop(temp_file.take());
        if let Some(path) = &temp_path {
            let _ = fs::remove_file(path);
        }
        return Err(FetchFailure::partial(error, status, sent));
    }

    let mut stored = false;
    if let (Some(key), Some(temp_path)) = (cache_key, temp_path) {
        let template = ObjectMeta {
            key: key.as_str().to_owned(),
            service: "microsoft".to_owned(),
            host: canonical_host(host),
            path_and_query: redacted_path_and_query(path),
            length: sent,
            etag: headers.get("etag").cloned(),
            last_modified: headers.get("last-modified").cloned(),
            content_type: headers.get("content-type").cloned(),
            created_at: 0,
            last_accessed_at: 0,
            pinned: false,
            sha256: None,
            verified_at: None,
            complete: true,
            intervals: Vec::new(),
            fresh_until,
            revalidated_at: None,
        };
        // The client already has the full body. A commit failure now
        // (disk full, rename race) only loses the cache entry; it must
        // never turn a delivered response into an error.
        let commit = (|| -> io::Result<bool> {
            if store_full && Some(sent) == content_length {
                let Some(file) = temp_file.take() else {
                    return Ok(false);
                };
                file.sync_all()?;
                state.store.commit_temp(&temp_path, template)?;
                Ok(true)
            } else if store_chunk {
                let (range, total) = content_range.expect("checked by store_chunk");
                if sent != range.len() {
                    return Ok(false);
                }
                let Some(file) = temp_file.take() else {
                    return Ok(false);
                };
                file.sync_all()?;
                state
                    .store
                    .commit_chunk(&temp_path, template, total, range.start)
            } else {
                Ok(false)
            }
        })();
        match commit {
            Ok(value) => {
                stored = value;
                if stored {
                    let _ = state.store.prune_to_quota(effective_microsoft_cap(&config));
                }
            }
            Err(error) => {
                eprintln!("cannot store cached object for {host}{path}: {error}");
            }
        }
        if !stored {
            drop(temp_file.take());
            let _ = fs::remove_file(&temp_path);
        }
    }
    Ok((status, sent, stored))
}

fn read_response_head(
    reader: &mut impl BufRead,
) -> io::Result<(u16, String, HashMap<String, String>)> {
    let mut first = String::new();
    if read_line_limited(reader, &mut first, MAX_HEADER_LINE)? == 0 {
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
    // The reason phrase is echoed to the client; strip anything that
    // could break out of the status line.
    let reason: String = parts
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let mut headers = HashMap::new();
    let mut total = first.len();
    loop {
        let mut line = String::new();
        let read = read_line_limited(reader, &mut line, MAX_HEADER_LINE)?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        total += line.len();
        if total > MAX_HEADER_TOTAL || headers.len() >= MAX_HEADER_COUNT {
            return Err(invalid("upstream headers too large"));
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_owned();
            // A value containing a bare CR or other controls would be
            // header injection when forwarded to the client.
            if value.chars().any(|c| c.is_control() && c != '\t') {
                return Err(invalid("invalid upstream header value"));
            }
            if name == "content-length" {
                if let Some(existing) = headers.get(&name) {
                    if *existing != value {
                        return Err(invalid("conflicting upstream Content-Length headers"));
                    }
                }
            }
            headers.insert(name, value);
        }
    }
    Ok((status, reason, headers))
}

/// Which live-speed counters a copy loop feeds, per chunk, while the
/// transfer is still in flight.
#[derive(Clone, Copy)]
struct LiveCounting<'a> {
    metrics: &'a Metrics,
    count_internet: bool,
    count_client: bool,
}

impl LiveCounting<'_> {
    fn read_from_internet(&self, bytes: u64) {
        if self.count_internet {
            self.metrics.add_live_internet_bytes(bytes);
        }
    }

    fn written_to_client(&self, bytes: u64) {
        if self.count_client {
            self.metrics.add_live_client_bytes(bytes);
        }
    }
}

/// Write all bytes, reporting how many actually reached the client
/// even when the write fails part-way.
fn write_counting(client: &mut dyn Write, bytes: &[u8]) -> (u64, io::Result<()>) {
    let mut written = 0_u64;
    while (written as usize) < bytes.len() {
        match client.write(&bytes[written as usize..]) {
            Ok(0) => {
                return (
                    written,
                    Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "client write returned zero",
                    )),
                )
            }
            Ok(count) => written += count as u64,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return (written, Err(error)),
        }
    }
    (written, Ok(()))
}

/// Mirror bytes into the cache temp file. A temp write failure (disk
/// full above all) drops the temp file and keeps streaming to the
/// client uncached instead of failing the request.
fn write_temp(temp: &mut Option<File>, bytes: &[u8]) {
    if let Some(file) = temp.as_mut() {
        if let Err(error) = file.write_all(bytes) {
            eprintln!("cache temp write failed, streaming uncached: {error}");
            *temp = None;
        }
    }
}

fn throttle(sent: u64, max_bytes_per_second: u64, started: Instant) {
    if max_bytes_per_second > 0 {
        let expected = Duration::from_secs_f64(sent as f64 / max_bytes_per_second as f64);
        if let Some(wait) = expected.checked_sub(started.elapsed()) {
            thread::sleep(wait);
        }
    }
}

/// Copy exactly `remaining` bytes. Returns the bytes that reached the
/// client together with the result, so a mid-body failure can be
/// logged with the actual count.
fn copy_exact(
    reader: &mut impl Read,
    client: &mut dyn Write,
    temp: &mut Option<File>,
    mut remaining: u64,
    max_bytes_per_second: u64,
    live: LiveCounting<'_>,
) -> (u64, io::Result<()>) {
    let started = Instant::now();
    let mut sent = 0;
    let mut buffer = [0_u8; 64 * 1024];
    while remaining > 0 {
        let wanted = remaining.min(buffer.len() as u64) as usize;
        let read = match reader.read(&mut buffer[..wanted]) {
            Ok(0) => {
                return (
                    sent,
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "upstream body ended early",
                    )),
                )
            }
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return (sent, Err(error)),
        };
        live.read_from_internet(read as u64);
        let (written, result) = write_counting(client, &buffer[..read]);
        sent += written;
        live.written_to_client(written);
        if let Err(error) = result {
            return (sent, Err(error));
        }
        write_temp(temp, &buffer[..read]);
        remaining -= read as u64;
        throttle(sent, max_bytes_per_second, started);
    }
    (sent, Ok(()))
}

fn copy_to_eof(
    reader: &mut impl Read,
    client: &mut dyn Write,
    temp: &mut Option<File>,
    max_bytes_per_second: u64,
    live: LiveCounting<'_>,
) -> (u64, io::Result<()>) {
    let started = Instant::now();
    let mut sent = 0;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return (sent, Err(error)),
        };
        live.read_from_internet(read as u64);
        let (written, result) = write_counting(client, &buffer[..read]);
        sent += written;
        live.written_to_client(written);
        if let Err(error) = result {
            return (sent, Err(error));
        }
        write_temp(temp, &buffer[..read]);
        throttle(sent, max_bytes_per_second, started);
    }
    (sent, Ok(()))
}

fn copy_chunked(
    reader: &mut impl BufRead,
    client: &mut dyn Write,
    temp: &mut Option<File>,
    max_bytes_per_second: u64,
    live: LiveCounting<'_>,
) -> (u64, io::Result<()>) {
    let mut sent = 0;
    loop {
        let mut line = String::new();
        if let Err(error) = read_line_limited(reader, &mut line, MAX_HEADER_LINE) {
            return (sent, Err(error));
        }
        let size_text = line.trim().split(';').next().unwrap_or("0");
        let size = match u64::from_str_radix(size_text, 16) {
            Ok(size) => size,
            Err(_) => return (sent, Err(invalid("invalid upstream chunk size"))),
        };
        if size == 0 {
            let mut trailers = 0;
            loop {
                let mut trailer = String::new();
                match read_line_limited(reader, &mut trailer, MAX_HEADER_LINE) {
                    Ok(0) => break,
                    Ok(_) if trailer == "\r\n" || trailer == "\n" => break,
                    Ok(_) => {
                        trailers += 1;
                        if trailers > MAX_HEADER_COUNT {
                            return (sent, Err(invalid("upstream trailers too large")));
                        }
                    }
                    Err(error) => return (sent, Err(error)),
                }
            }
            break;
        }
        let (copied, result) = copy_exact(reader, client, temp, size, max_bytes_per_second, live);
        sent += copied;
        if let Err(error) = result {
            return (sent, Err(error));
        }
        let mut crlf = [0_u8; 2];
        if let Err(error) = reader.read_exact(&mut crlf) {
            return (sent, Err(error));
        }
    }
    (sent, Ok(()))
}

#[allow(clippy::too_many_arguments)]
fn serve_open_file(
    stream: &mut TcpStream,
    metrics: &Metrics,
    mut file: File,
    total: u64,
    range_header: Option<&str>,
    head_only: bool,
    content_type: &str,
    cache_result: &str,
) -> (u16, u64, io::Result<()>) {
    // Multi-range: ignore Range and serve the full body with 200,
    // which HTTP allows, instead of one wrong range or a 416.
    let range_header = range_header.filter(|range| !is_multi_range(range));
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
                if let Err(error) = stream.write_all(head.as_bytes()) {
                    return (416, 0, Err(error));
                }
                if head_only {
                    return (416, 0, Ok(()));
                }
                let (written, result) = write_counting(stream, body);
                return (416, written, result);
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
    if let Err(error) = stream.write_all(head.as_bytes()) {
        return (status, 0, Err(error));
    }
    if head_only {
        return (status, 0, Ok(()));
    }
    use std::io::Seek;
    if let Err(error) = file.seek(io::SeekFrom::Start(start)) {
        return (status, 0, Err(error));
    }
    // Cache HIT / software download: serving a client, no internet traffic.
    let mut no_temp = None;
    let (sent, result) = copy_exact(
        &mut file,
        stream,
        &mut no_temp,
        length,
        0,
        LiveCounting {
            metrics,
            count_internet: false,
            count_client: true,
        },
    );
    (status, sent, result)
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
    miss: Option<&MissInfo>,
    error: Option<&str>,
) {
    let mut observation = Observation {
        seq: 0,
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
        miss_reason: miss.map(|info| info.reason.to_owned()),
        coverage_percent: miss.and_then(|info| info.coverage_percent),
        error: error.map(str::to_owned),
    };
    observation.seq = state.metrics.record(
        ActivityEvent {
            seq: 0,
            timestamp: observation.timestamp,
            client: observation.client.clone(),
            method: observation.method.clone(),
            host: observation.host.clone(),
            path_and_query: observation.path_and_query.clone(),
            result: observation.cache_result.clone(),
            status: observation.status,
            bytes_sent: observation.bytes_sent,
            miss_reason: observation.miss_reason.clone(),
            coverage_percent: observation.coverage_percent,
            error: observation.error.clone(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn request(method: &str, headers: &[(&str, &str)]) -> Request {
        Request {
            method: method.to_owned(),
            target: "/api/cache/pause".to_owned(),
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            body: Vec::new(),
        }
    }

    #[test]
    fn ipv4_only_never_attempts_ipv6_upstream() {
        let listener = TcpListener::bind("[::1]:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut config = Config {
            upstream_port: port,
            upstream_connect_host: Some("::1".to_owned()),
            ..Config::default()
        };
        config.network.ipv4_only = true;
        let error = connect_upstream(
            &config,
            "download.windowsupdate.com",
            None,
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(error.to_string().contains("no IPv4"), "{error}");
        config.network.ipv4_only = false;
        assert!(connect_upstream(
            &config,
            "download.windowsupdate.com",
            None,
            Duration::from_secs(2),
        )
        .is_ok());
    }

    #[test]
    fn csrf_gate_requires_custom_header_and_json() {
        assert!(management_request_allowed(&request("POST", &[])).is_err());
        assert!(
            management_request_allowed(&request("POST", &[("x-cache-meshy-request", "1")]))
                .is_err()
        );
        assert!(management_request_allowed(&request(
            "POST",
            &[
                ("x-cache-meshy-request", "1"),
                ("content-type", "text/plain"),
            ]
        ))
        .is_err());
        assert!(management_request_allowed(&request(
            "DELETE",
            &[
                ("x-cache-meshy-request", "1"),
                ("content-type", "application/json"),
            ]
        ))
        .is_ok());
        // Reads are not state-changing and need no custom header.
        assert!(management_request_allowed(&request("GET", &[])).is_ok());
    }

    #[test]
    fn origin_must_match_host_when_present() {
        let good = request(
            "POST",
            &[
                ("x-cache-meshy-request", "1"),
                ("content-type", "application/json"),
                ("host", "192.168.1.118:8080"),
                ("origin", "http://192.168.1.118:8080"),
            ],
        );
        assert!(management_request_allowed(&good).is_ok());
        let evil = request(
            "POST",
            &[
                ("x-cache-meshy-request", "1"),
                ("content-type", "application/json"),
                ("host", "192.168.1.118:8080"),
                ("origin", "http://evil.example"),
            ],
        );
        assert!(management_request_allowed(&evil).is_err());
        assert!(!origin_matches_host("null", Some("192.168.1.118:8080")));
        assert!(!origin_matches_host("http://192.168.1.118:8080", None));
    }

    #[test]
    fn self_targets_are_detected() {
        let config = Config::default(); // proxy :80, management :8080, upstream :80
        let own: SocketAddr = "192.168.1.118:80".parse().unwrap();
        assert!(is_self_target("127.0.0.1", &config, None));
        assert!(is_self_target("::1", &config, None));
        assert!(is_self_target("localhost", &config, None));
        assert!(is_self_target("192.168.1.118", &config, Some(own)));
        assert!(!is_self_target("192.168.1.118", &config, None));
        assert!(!is_self_target(
            "dl.delivery.mp.microsoft.com",
            &config,
            Some(own)
        ));
        assert!(is_self_address(
            &"127.0.0.1:8080".parse().unwrap(),
            &config,
            None
        ));
        assert!(!is_self_address(
            &"127.0.0.1:9999".parse().unwrap(),
            &config,
            None
        ));
        // A test upstream on another port is not this cache.
        let test_config = Config {
            upstream_port: 9999,
            ..Config::default()
        };
        assert!(!is_self_target("127.0.0.1", &test_config, None));
    }

    #[test]
    fn proxy_target_rejects_non_80_ports() {
        let mut req = request("GET", &[("host", "example.com:8080")]);
        req.target = "/file".to_owned();
        assert!(parse_proxy_target(&req).is_err());
        req.headers
            .insert("host".to_owned(), "example.com:80".to_owned());
        assert_eq!(parse_proxy_target(&req).unwrap().0, "example.com");
        req.target = "http://example.com:443/file".to_owned();
        assert!(parse_proxy_target(&req).is_err());
        req.target = "http://user@example.com/file".to_owned();
        assert!(parse_proxy_target(&req).is_err());
        req.target = "http://example.com:80/file?x=1".to_owned();
        assert_eq!(
            parse_proxy_target(&req).unwrap(),
            ("example.com".to_owned(), "/file?x=1".to_owned())
        );
    }

    #[test]
    fn header_lines_are_bounded() {
        let mut reader = Cursor::new(b"short\r\n".to_vec());
        let mut line = String::new();
        assert_eq!(read_line_limited(&mut reader, &mut line, 8192).unwrap(), 7);
        let mut reader = Cursor::new(vec![b'x'; 100_000]);
        assert!(read_line_limited(&mut reader, &mut line, 8192).is_err());
        assert!(line.len() <= 8193, "line must not grow unbounded");
    }

    #[test]
    fn header_deadline_stops_slow_drip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(address).unwrap();
        client.write_all(b"GET / HTTP/1.1\r\nHost: x").unwrap();
        let (stream, _) = listener.accept().unwrap();
        let mut reader = DeadlineReader::new(stream, Instant::now() + Duration::from_millis(200));
        let started = Instant::now();
        let mut line = String::new();
        assert!(read_line_limited(&mut reader, &mut line, MAX_HEADER_LINE).is_ok());
        // Second line never completes: the deadline must cut it off.
        assert!(read_line_limited(&mut reader, &mut line, MAX_HEADER_LINE).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn temp_write_failure_keeps_streaming() {
        let metrics = Metrics::load(std::env::temp_dir().join("cache-meshy-test-metrics.json"));
        let live = LiveCounting {
            metrics: &metrics,
            count_internet: false,
            count_client: false,
        };
        // /dev/full fails every write with ENOSPC, like a full disk.
        let mut temp = Some(
            fs::OpenOptions::new()
                .write(true)
                .open("/dev/full")
                .unwrap(),
        );
        let mut client: Vec<u8> = Vec::new();
        let (sent, result) = copy_exact(
            &mut Cursor::new(b"0123456789".to_vec()),
            &mut client,
            &mut temp,
            10,
            0,
            live,
        );
        assert!(result.is_ok());
        assert_eq!(sent, 10);
        assert_eq!(client, b"0123456789");
        assert!(temp.is_none(), "failed temp file is dropped");
    }

    #[test]
    fn copy_exact_reports_partial_bytes() {
        let metrics = Metrics::load(std::env::temp_dir().join("cache-meshy-test-metrics.json"));
        let live = LiveCounting {
            metrics: &metrics,
            count_internet: false,
            count_client: false,
        };
        let mut temp = None;
        let mut client: Vec<u8> = Vec::new();
        // Upstream promises 10 bytes, delivers 4, then ends.
        let (sent, result) = copy_exact(
            &mut Cursor::new(b"abcd".to_vec()),
            &mut client,
            &mut temp,
            10,
            0,
            live,
        );
        assert_eq!(sent, 4);
        assert!(result.is_err());
        assert_eq!(client, b"abcd");
    }
    #[test]
    fn percent_decode_segment_blocks_traversal() {
        assert_eq!(
            percent_decode_segment("setup%20v1.exe").as_deref(),
            Some("setup v1.exe")
        );
        assert_eq!(
            percent_decode_segment("a+b.exe").as_deref(),
            Some("a+b.exe")
        );
        for bad in [
            "..%2fsecret",
            "%2e%2e%5csecret",
            "a%00b",
            "%zz",
            "%2",
            "a\\b",
        ] {
            assert_eq!(percent_decode_segment(bad), None, "{bad}");
        }
    }

    #[test]
    fn fill_lock_key_normalizes_range() {
        let key = CacheKey::new("microsoft", "example.com", "/f", None);
        assert_eq!(
            fill_lock_key(&key, Some("bytes=0-99")),
            fill_lock_key(&key, Some("BYTES = 0 - 99"))
        );
        assert_eq!(
            fill_lock_key(&key, Some("bytes=-100")),
            format!("{}:-100", key.as_str())
        );
        assert_ne!(
            fill_lock_key(&key, Some("bytes=0-99")),
            fill_lock_key(&key, Some("bytes=100-199"))
        );
        assert_eq!(fill_lock_key(&key, None), key.as_str());
    }
}
