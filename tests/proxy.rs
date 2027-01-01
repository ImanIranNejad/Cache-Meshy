use cache_meshy::config::{Config, UnknownHostPolicy};
use cache_meshy::server::{accept_loop, AppState, ListenerKind};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

fn request(address: std::net::SocketAddr, text: &str) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(text.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

#[test]
fn microsoft_object_is_stored_then_served_from_cache_with_range() {
    let root: PathBuf =
        std::env::temp_dir().join(format!("cache-meshy-integration-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("software/example/1")).unwrap();
    fs::write(root.join("software/example/1/setup.exe"), b"abc").unwrap();
    fs::write(
        root.join("software.toml"),
        r#"
[[apps]]
id = "example"
name = "Example"
source = "winget"
package_id = "Example.Example"
silent_args = ["/S"]

[[apps.versions]]
version = "1"
filename = "setup.exe"
sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
size_bytes = 3
released_at = "2026-01-01"
"#,
    )
    .unwrap();

    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    let upstream_requests = Arc::new(AtomicUsize::new(0));
    let counter = upstream_requests.clone();
    thread::spawn(move || {
        for stream in upstream.incoming() {
            let mut stream = stream.unwrap();
            counter.fetch_add(1, Ordering::Relaxed);
            let mut buffer = [0_u8; 4096];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let request_text = String::from_utf8_lossy(&buffer[..read]);
            if request_text.contains("/redirect") {
                stream
                    .write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/update.cab\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .unwrap();
            } else {
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nETag: \"gen1\"\r\nLast-Modified: Wed, 01 Jan 2027 00:00:00 GMT\r\nContent-Length: 10\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n0123456789",
                    )
                    .unwrap();
            }
        }
    });

    let config = Config {
        cache_dir: root.join("cache"),
        software_dir: root.join("software"),
        catalog_path: root.join("software.toml"),
        observation_log: root.join("observations.jsonl"),
        metrics_path: root.join("metrics.json"),
        microsoft_hosts: vec!["127.0.0.1".to_owned()],
        unknown_host_policy: UnknownHostPolicy::Reject,
        upstream_port,
        ..Config::default()
    };
    let state = Arc::new(AppState::new(config));

    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_address = proxy.local_addr().unwrap();
    let proxy_state = state.clone();
    thread::spawn(move || accept_loop(proxy, proxy_state, ListenerKind::Proxy));

    let management = TcpListener::bind("127.0.0.1:0").unwrap();
    let management_address = management.local_addr().unwrap();
    thread::spawn(move || accept_loop(management, state, ListenerKind::Management));

    let first = request(
        proxy_address,
        "GET http://127.0.0.1/update.cab?sig=secret HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    );
    assert!(first.contains("X-Cache: MISS"), "{first}");
    assert!(first.ends_with("0123456789"), "{first}");

    let second = request(
        proxy_address,
        "GET /update.cab?sig=different HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=2-5\r\n\r\n",
    );
    assert!(second.contains("206 Partial Content"), "{second}");
    assert!(second.contains("X-Cache: HIT"), "{second}");
    assert!(second.ends_with("2345"), "{second}");
    assert_eq!(upstream_requests.load(Ordering::Relaxed), 1);

    let rejected = request(
        proxy_address,
        "GET http://example.com/file HTTP/1.1\r\nHost: example.com\r\n\r\n",
    );
    assert!(rejected.contains("403 Forbidden"), "{rejected}");

    let health = request(
        management_address,
        "GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(health.ends_with("ok\n"), "{health}");

    let software = request(
        management_address,
        "GET /software/example/1/setup.exe HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(software.ends_with("abc"), "{software}");

    let panel = request(
        management_address,
        "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(panel.contains("200 OK"), "{panel}");
    assert!(panel.contains("Cache-Meshy"), "{panel}");
    assert!(panel.contains("/api/metrics"), "{panel}");
    assert!(panel.contains("dir=\"rtl\""), "{panel}");
    // Live speed cards + configurable auto-refresh at the top of the panel.
    assert!(panel.contains("speedInternet"), "{panel}");
    assert!(panel.contains("speedClient"), "{panel}");
    assert!(panel.contains("refreshInterval"), "{panel}");
    // Dashboard disk card shows live disk I/O speed, not usage.
    assert!(panel.contains("dio.read_bps"), "{panel}");
    assert!(panel.contains("dio.write_bps"), "{panel}");
    assert!(panel.contains("X-Cache-Meshy-Request"), "{panel}");
    assert!(
        panel.contains("https://github.com/ImanIranNejad/Cache-Meshy"),
        "panel sidebar links to the GitHub project"
    );
    for choice in ["1", "2", "5", "10", "30"] {
        assert!(
            panel.contains(&format!("<option value=\"{choice}\"")),
            "{panel}"
        );
    }

    let metrics = request(
        management_address,
        "GET /api/metrics HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(metrics.contains("\"total_requests\":4"), "{metrics}");
    assert!(metrics.contains("\"cache_candidates\":2"), "{metrics}");
    assert!(metrics.contains("\"cache_hits\":1"), "{metrics}");
    assert!(metrics.contains("\"cache_misses_stored\":1"), "{metrics}");
    assert!(metrics.contains("\"rejected_requests\":1"), "{metrics}");
    assert!(metrics.contains("\"bytes_from_cache\":4"), "{metrics}");
    assert!(metrics.contains("\"bytes_from_upstream\":10"), "{metrics}");
    assert!(metrics.contains("\"estimated_saved_bytes\":4"), "{metrics}");
    assert!(metrics.contains("\"cached_bytes\":10"), "{metrics}");
    assert!(metrics.contains("\"disk\""), "{metrics}");
    // Panel version comes from the crate version, never a hardcoded string.
    assert!(
        metrics.contains(&format!("\"version\":\"{}\"", env!("CARGO_PKG_VERSION"))),
        "{metrics}"
    );
    assert!(metrics.contains("\"internet_download_bps\":"), "{metrics}");
    assert!(metrics.contains("\"client_serve_bps\":"), "{metrics}");
    assert!(
        metrics.contains("\"live_rate_window_seconds\":"),
        "{metrics}"
    );
    assert!(metrics.contains("\"app_bytes\""), "{metrics}");
    assert!(
        metrics.contains("\"microsoft_cache_bytes\":10"),
        "{metrics}"
    );
    assert!(metrics.contains("\"software_downloads\":1"), "{metrics}");
    assert!(metrics.contains("\"software_stored_bytes\":3"), "{metrics}");
    assert!(!metrics.contains("secret"), "{metrics}");
    assert!(root.join("metrics.json").exists());

    // A CDN redirect must reach the client with its Location intact,
    // otherwise the download dies on a 3xx with nowhere to go.
    let redirect = request(
        proxy_address,
        "GET http://127.0.0.1/redirect HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    );
    assert!(redirect.contains("302 Found"), "{redirect}");
    assert!(
        redirect.contains("Location: http://127.0.0.1/update.cab"),
        "{redirect}"
    );

    let log = fs::read_to_string(root.join("observations.jsonl")).unwrap();
    assert!(log.contains("MISS-STORED"), "{log}");
    assert!(log.contains("REDACTED"), "{log}");
    assert!(!log.contains("secret"), "{log}");

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn management_token_protects_apis_but_not_panel_page_or_health() {
    let root: PathBuf =
        std::env::temp_dir().join(format!("cache-meshy-auth-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let config = Config {
        cache_dir: root.join("cache"),
        software_dir: root.join("software"),
        catalog_path: root.join("software.toml"),
        observation_log: root.join("observations.jsonl"),
        metrics_path: root.join("metrics.json"),
        management_token: Some("test-token".to_owned()),
        ..Config::default()
    };
    let state = Arc::new(AppState::new(config));
    let management = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = management.local_addr().unwrap();
    thread::spawn(move || accept_loop(management, state, ListenerKind::Management));

    let health = request(address, "GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(health.contains("200 OK"), "{health}");
    // The static panel page loads without a token so it can prompt for
    // one; it holds no data by itself.
    let panel = request(address, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(panel.contains("200 OK"), "{panel}");
    assert!(panel.contains("Cache-Meshy"), "{panel}");
    let denied = request(
        address,
        "GET /api/metrics HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(denied.contains("401 Unauthorized"), "{denied}");
    let denied_control = request(
        address,
        "POST /api/cache/clear HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 16\r\n\r\n{\"confirm\":true}",
    );
    assert!(
        denied_control.contains("401 Unauthorized"),
        "{denied_control}"
    );
    let allowed = request(
        address,
        "GET /api/metrics HTTP/1.1\r\nHost: localhost\r\nX-Cache-Meshy-Token: test-token\r\n\r\n",
    );
    assert!(allowed.contains("200 OK"), "{allowed}");
    assert!(allowed.contains("\"service\":\"cache-meshy\""), "{allowed}");
    // Diagnostics download: same token auth, attachment, all sections,
    // and the token value itself never inside the file.
    let denied_diag = request(
        address,
        "GET /api/diagnostics/download HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(denied_diag.contains("401 Unauthorized"), "{denied_diag}");
    let diag = request(
        address,
        "GET /api/diagnostics/download?lines=10 HTTP/1.1\r\nHost: localhost\r\nX-Cache-Meshy-Token: test-token\r\n\r\n",
    );
    assert!(diag.contains("200 OK"), "{diag}");
    assert!(diag.contains("Content-Disposition: attachment"), "{diag}");
    assert!(diag.contains("cache-meshy-diagnostics-"), "{diag}");
    assert!(
        diag.contains("== Effective settings (secrets redacted) =="),
        "{diag}"
    );
    assert!(diag.contains("== Metrics =="), "{diag}");
    assert!(
        diag.contains("== Observation log (last 10 lines) =="),
        "{diag}"
    );
    assert!(!diag.contains("test-token"), "token leaked: {diag}");
    // Server resources: same token auth, /proc-backed shape.
    let denied_sys = request(
        address,
        "GET /api/system HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(denied_sys.contains("401 Unauthorized"), "{denied_sys}");
    let sys = request(
        address,
        "GET /api/system HTTP/1.1\r\nHost: localhost\r\nX-Cache-Meshy-Token: test-token\r\n\r\n",
    );
    assert!(sys.contains("200 OK"), "{sys}");
    assert!(sys.contains("\"cores\""), "{sys}");
    assert!(sys.contains("\"processes\""), "{sys}");
    assert!(sys.contains("\"own_process\""), "{sys}");
    // MeshyGate heartbeat: token-protected, then visible via /api/router.
    let hb_body = r#"{"router_ip":"192.168.1.100","healthy":true,"steering":"on","version":"0.7.1","hostname":"router","uptime_seconds":3600,"clients":[{"ip":"192.168.1.150","mac":"aa:bb:cc:dd:ee:ff","hostname":"DESKTOP-TEST","steered_packets":10,"steered_bytes":1048576}]}"#;
    let hb = request(address, &format!("POST /api/router/heartbeat HTTP/1.1\r\nHost: localhost\r\nX-Cache-Meshy-Token: test-token\r\nX-Cache-Meshy-Request: meshygate\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", hb_body.len(), hb_body));
    assert!(hb.contains("200 OK"), "{hb}");
    let router = request(
        address,
        "GET /api/router HTTP/1.1\r\nHost: localhost\r\nX-Cache-Meshy-Token: test-token\r\n\r\n",
    );
    assert!(router.contains("192.168.1.100"), "{router}");
    assert!(router.contains("\"steering\":\"on\""), "{router}");
    assert!(router.contains("DESKTOP-TEST"), "{router}");
    assert!(router.contains("aa:bb:cc:dd:ee:ff"), "{router}");
    assert!(router.contains("\"steered_bytes\":1048576"), "{router}");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn corrupt_object_is_never_served_and_control_api_works() {
    let root: PathBuf =
        std::env::temp_dir().join(format!("cache-meshy-control-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    let upstream_requests = Arc::new(AtomicUsize::new(0));
    let counter = upstream_requests.clone();
    thread::spawn(move || {
        for stream in upstream.incoming() {
            let mut stream = stream.unwrap();
            counter.fetch_add(1, Ordering::Relaxed);
            let mut buffer = [0_u8; 4096];
            let _ = stream.read(&mut buffer);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nETag: \"gen1\"\r\nLast-Modified: Wed, 01 Jan 2027 00:00:00 GMT\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789",
                )
                .unwrap();
        }
    });
    let config = Config {
        cache_dir: root.join("cache"),
        software_dir: root.join("software"),
        catalog_path: root.join("software.toml"),
        observation_log: root.join("observations.jsonl"),
        metrics_path: root.join("metrics.json"),
        microsoft_hosts: vec!["127.0.0.1".to_owned()],
        unknown_host_policy: UnknownHostPolicy::Reject,
        upstream_port,
        ..Config::default()
    };
    let state = Arc::new(AppState::new(config));
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_address = proxy.local_addr().unwrap();
    let proxy_state = state.clone();
    thread::spawn(move || accept_loop(proxy, proxy_state, ListenerKind::Proxy));
    let management = TcpListener::bind("127.0.0.1:0").unwrap();
    let management_address = management.local_addr().unwrap();
    thread::spawn(move || accept_loop(management, state, ListenerKind::Management));

    let get = |address, target: &str| {
        request(
            address,
            &format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"),
        )
    };
    let post = |target: &str, body: &str| {
        request(
            management_address,
            &format!(
                "POST {target} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Cache-Meshy-Request: 1\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        )
    };

    assert!(get(proxy_address, "/driver.cab").contains("X-Cache: MISS"));
    assert!(get(proxy_address, "/driver.cab").contains("X-Cache: HIT"));
    assert_eq!(upstream_requests.load(Ordering::Relaxed), 1);

    // Inventory exposes the stored object with its recorded hash.
    let inventory = get(management_address, "/api/cache");
    assert!(inventory.contains("\"total_objects\":1"), "{inventory}");
    assert!(
        inventory.contains("\"integrity\":\"hash-recorded\""),
        "{inventory}"
    );
    let key_start = inventory.find("\"key\":\"").unwrap() + 7;
    let key = &inventory[key_start..key_start + 64];

    // Pin + verify through the control API.
    let pinned = post(&format!("/api/cache/{key}/pin"), "{\"pinned\":true}");
    assert!(pinned.contains("\"pinned\":true"), "{pinned}");
    let verified = post(&format!("/api/cache/{key}/verify"), "{}");
    assert!(
        verified.contains("\"integrity\":\"verified\""),
        "{verified}"
    );
    // Invalid keys cannot traverse paths.
    let bad_key = post("/api/cache/../../etc/verify", "{}");
    assert!(
        bad_key.contains("400") || bad_key.contains("404"),
        "{bad_key}"
    );

    // Corrupt the stored bytes: the next request must refetch upstream
    // and serve the correct bytes, never the corrupt ones.
    let objects_dir = root.join("cache/objects");
    let shard = fs::read_dir(&objects_dir).unwrap().next().unwrap().unwrap();
    let bin = fs::read_dir(shard.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .find(|e| e.path().extension().is_some_and(|x| x == "bin"))
        .unwrap()
        .path();
    fs::write(&bin, b"012345678X").unwrap();
    let refetched = get(proxy_address, "/driver.cab");
    assert!(refetched.contains("X-Cache: MISS"), "{refetched}");
    assert!(refetched.ends_with("0123456789"), "{refetched}");
    assert_eq!(upstream_requests.load(Ordering::Relaxed), 2);
    assert!(root.join("cache/quarantine").exists());
    assert!(get(proxy_address, "/driver.cab").contains("X-Cache: HIT"));

    // Pause bypasses the cache entirely; resume restores HITs.
    assert!(post("/api/cache/pause", "{}").contains("\"cache_paused\":true"));
    let paused = get(proxy_address, "/driver.cab");
    assert!(paused.contains("X-Cache: PASSTHROUGH"), "{paused}");
    assert_eq!(upstream_requests.load(Ordering::Relaxed), 3);
    assert!(post("/api/cache/resume", "{}").contains("\"cache_paused\":false"));
    assert!(get(proxy_address, "/driver.cab").contains("X-Cache: HIT"));

    // Clear requires explicit confirmation.
    let unconfirmed = post("/api/cache/clear", "{}");
    assert!(unconfirmed.contains("400"), "{unconfirmed}");
    let cleared = post("/api/cache/clear", "{\"confirm\":true}");
    assert!(cleared.contains("\"removed_objects\":1"), "{cleared}");
    let metrics = get(management_address, "/api/metrics");
    assert!(metrics.contains("\"cached_objects\":0"), "{metrics}");
    assert!(metrics.contains("\"cache_paused\":false"), "{metrics}");
    assert!(metrics.contains("\"corrupt_removed_total\":1"), "{metrics}");
    assert!(metrics.contains("\"cache_dir\""), "{metrics}");

    // Reset stats, then prune/verify-all on an empty cache are harmless.
    assert!(post("/api/metrics/reset", "{\"confirm\":true}").contains("\"ok\":true"));
    let metrics = get(management_address, "/api/metrics");
    assert!(metrics.contains("\"total_requests\":0"), "{metrics}");
    assert!(post("/api/cache/prune", "{}").contains("\"removed_objects\":0"));
    assert!(post("/api/cache/verify-all", "{}").contains("\"checked\":0"));

    let _ = fs::remove_dir_all(root);
}

#[test]
fn settings_wizard_service_and_nightly_controls_work() {
    let root: PathBuf =
        std::env::temp_dir().join(format!("cache-meshy-settings-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in upstream.incoming() {
            let mut stream = stream.unwrap();
            let mut buffer = [0_u8; 4096];
            let _ = stream.read(&mut buffer);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nETag: \"gen1\"\r\nLast-Modified: Wed, 01 Jan 2027 00:00:00 GMT\r\nContent-Length: 4\r\nConnection: close\r\n\r\npref",
                )
                .unwrap();
        }
    });

    let config_path = root.join("config.toml");
    let mut config = Config {
        cache_dir: root.join("cache"),
        software_dir: root.join("software"),
        catalog_path: root.join("software.toml"),
        observation_log: root.join("observations.jsonl"),
        metrics_path: root.join("metrics.json"),
        microsoft_hosts: vec!["127.0.0.1".to_owned()],
        unknown_host_policy: UnknownHostPolicy::Reject,
        upstream_port,
        setup_completed: false,
        ..Config::default()
    };
    config.nightly.prefetch_urls = vec!["http://127.0.0.1/prefetch.cab".to_owned()];
    config.save_atomic(&config_path).unwrap();
    let state = Arc::new(AppState::with_options(
        config,
        Some(config_path.clone()),
        false,
    ));
    let management = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = management.local_addr().unwrap();
    thread::spawn(move || accept_loop(management, state, ListenerKind::Management));

    let settings = request(
        address,
        "GET /api/settings HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(settings.contains("\"setup_completed\":false"), "{settings}");
    assert!(
        settings.contains("\"management_token_set\":false"),
        "{settings}"
    );

    let body = r#"{"setup_completed":true,"timezone":"Asia/Tehran","quotas":{"total_bytes":322122547200,"microsoft_bytes":214748364800,"software_bytes":64424509440},"nightly":{"enabled":true,"time":"04:15","prefetch_urls":["http://127.0.0.1/prefetch.cab"]}}"#;
    let applied = request(
        address,
        &format!(
            "POST /api/settings HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Cache-Meshy-Request: 1\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        ),
    );
    assert!(applied.contains("\"persisted\":true"), "{applied}");
    assert!(applied.contains("\"applied\":true"), "{applied}");
    let loaded = Config::load(&config_path).unwrap();
    assert!(loaded.setup_completed);
    assert_eq!(loaded.quotas.total_bytes, 322_122_547_200);
    assert_eq!(loaded.nightly.time, "04:15");
    assert_eq!(loaded.timezone.as_deref(), Some("Asia/Tehran"));
    assert!(
        applied.contains("\"timezone\":\"Asia/Tehran\""),
        "{applied}"
    );

    // An invalid timezone is rejected and the saved one survives.
    let bad_body = r#"{"timezone":"Asia/Tehrann"}"#;
    let rejected = request(
        address,
        &format!(
            "POST /api/settings HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Cache-Meshy-Request: 1\r\nContent-Length: {}\r\n\r\n{}",
            bad_body.len(),
            bad_body
        ),
    );
    assert!(rejected.contains("400"), "{rejected}");
    assert!(rejected.contains("invalid timezone"), "{rejected}");
    assert_eq!(
        Config::load(&config_path).unwrap().timezone.as_deref(),
        Some("Asia/Tehran")
    );

    // Stop persists across a fresh AppState (restart), Start clears it.
    let stopped = request(
        address,
        "POST /api/service/stop HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Cache-Meshy-Request: 1\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(stopped.contains("\"cache_stopped\":true"), "{stopped}");
    let restarted_state = AppState::new(Config::load(&config_path).unwrap());
    assert!(restarted_state.cache_paused());
    let started = request(
        address,
        "POST /api/service/start HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Cache-Meshy-Request: 1\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(started.contains("\"cache_stopped\":false"), "{started}");

    // Restart is recorded but does not exit the test process.
    let restart = request(
        address,
        "POST /api/service/restart HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Cache-Meshy-Request: 1\r\nContent-Length: 16\r\n\r\n{\"confirm\":true}",
    );
    assert!(restart.contains("\"restart_requested\":true"), "{restart}");
    assert!(restart.contains("\"process_will_exit\":false"), "{restart}");

    let run = request(
        address,
        "POST /api/nightly/run HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Cache-Meshy-Request: 1\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(run.contains("\"started\":true"), "{run}");
    let mut nightly = String::new();
    for _ in 0..50 {
        thread::sleep(Duration::from_millis(100));
        nightly = request(
            address,
            "GET /api/nightly HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        if nightly.contains("\"last_result\":\"ok\"") {
            break;
        }
    }
    assert!(nightly.contains("\"prefetch_stored\":1"), "{nightly}");
    assert!(nightly.contains("\"last_result\":\"ok\""), "{nightly}");
    // Panel self-update: status is local (no network), apply needs confirm.
    let update_status = request(
        address,
        "GET /api/update/status HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(
        update_status.contains(&format!(
            "\"current_version\":\"{}\"",
            env!("CARGO_PKG_VERSION")
        )),
        "{update_status}"
    );
    assert!(
        update_status.contains("\"check_on_panel_load\":true"),
        "{update_status}"
    );
    let apply_no_confirm = request(
        address,
        "POST /api/update/apply HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Cache-Meshy-Request: 1\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(apply_no_confirm.contains("400"), "{apply_no_confirm}");
    let panel = request(address, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(panel.contains("updateCheckBtn"), "panel has update section");
    assert!(panel.contains("updateApplyBtn"), "panel has update button");
    assert!(panel.contains("timezone"), "panel has timezone field");

    let inventory = request(
        address,
        "GET /api/cache HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(inventory.contains("prefetch.cab"), "{inventory}");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn delivery_optimization_range_chunks_hit_for_second_client() {
    use cache_meshy::cache_key::CacheKey;
    use cache_meshy::store::{ObjectMeta, Store};

    let root: PathBuf = std::env::temp_dir().join(format!("cache-meshy-do-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    // Deterministic 1000-byte payload.
    let payload: String = (0..1000)
        .map(|i| char::from(b'0' + (i % 10) as u8))
        .collect();

    // Seed a pre-0.4.1 complete object under the legacy key (host
    // variant + signed query) to prove the read fallback serves it.
    {
        let store = Store::new(root.join("cache"));
        let legacy = CacheKey::legacy_new(
            "microsoft",
            "tlu.dl.delivery.mp.microsoft.com",
            "/filestreamingservice/files/legacy?P1=old&P2=404&P3=2&P4=oldsign",
            None,
        );
        let temp = store.temp_path(&legacy).unwrap();
        fs::write(&temp, payload.as_bytes()).unwrap();
        store
            .commit_temp(
                &temp,
                ObjectMeta {
                    key: legacy.as_str().to_owned(),
                    service: "microsoft".to_owned(),
                    host: "tlu.dl.delivery.mp.microsoft.com".to_owned(),
                    path_and_query: "/filestreamingservice/files/legacy".to_owned(),
                    length: 1000,
                    etag: None,
                    last_modified: None,
                    content_type: None,
                    created_at: 0,
                    last_accessed_at: 0,
                    pinned: false,
                    sha256: None,
                    verified_at: None,
                    complete: true,
                    intervals: Vec::new(),
                    fresh_until: None,
                    revalidated_at: None,
                },
            )
            .unwrap();
    }

    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    let upstream_requests = Arc::new(AtomicUsize::new(0));
    let counter = upstream_requests.clone();
    let upstream_payload = payload.clone();
    thread::spawn(move || {
        for stream in upstream.incoming() {
            let mut stream = stream.unwrap();
            counter.fetch_add(1, Ordering::Relaxed);
            let payload = upstream_payload.clone();
            thread::spawn(move || {
                let mut buffer = [0_u8; 8192];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let text = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let range = text.lines().find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("range: bytes=")
                        .map(str::to_owned)
                });
                let response = match range {
                    Some(range) => {
                        let (start, end) = range.trim().split_once('-').unwrap();
                        let start: usize = start.parse().unwrap();
                        let end: usize = if end.is_empty() {
                            payload.len() - 1
                        } else {
                            end.parse().unwrap()
                        };
                        let body = &payload[start..=end];
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nETag: \"gen1\"\r\nLast-Modified: Wed, 01 Jan 2027 00:00:00 GMT\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            payload.len(),
                            body.len()
                        )
                    }
                    None => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nETag: \"gen1\"\r\nLast-Modified: Wed, 01 Jan 2027 00:00:00 GMT\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    ),
                };
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });

    let config = Config {
        cache_dir: root.join("cache"),
        software_dir: root.join("software"),
        catalog_path: root.join("software.toml"),
        observation_log: root.join("observations.jsonl"),
        metrics_path: root.join("metrics.json"),
        microsoft_hosts: vec![
            "*.dl.delivery.mp.microsoft.com".to_owned(),
            "dl.delivery.mp.microsoft.com".to_owned(),
        ],
        unknown_host_policy: UnknownHostPolicy::Reject,
        upstream_port,
        upstream_connect_host: Some("127.0.0.1".to_owned()),
        ..Config::default()
    };
    let state = Arc::new(AppState::new(config));
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_address = proxy.local_addr().unwrap();
    let proxy_state = state.clone();
    thread::spawn(move || accept_loop(proxy, proxy_state, ListenerKind::Proxy));
    let management = TcpListener::bind("127.0.0.1:0").unwrap();
    let management_address = management.local_addr().unwrap();
    thread::spawn(move || accept_loop(management, state, ListenerKind::Management));

    let body = |response: &str| response.split("\r\n\r\n").nth(1).unwrap_or("").to_owned();
    let get_range = |host: &str, path: &str, range: &str| {
        request(
            proxy_address,
            &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nRange: bytes={range}\r\n\r\n"),
        )
    };

    // Legacy complete object serves under a different host variant and
    // different signed query, with zero upstream traffic.
    let legacy_hit = get_range(
        "dl.delivery.mp.microsoft.com",
        "/filestreamingservice/files/legacy?P1=new&P2=404&P3=2&P4=newsign",
        "10-19",
    );
    assert!(legacy_hit.contains("X-Cache: HIT"), "{legacy_hit}");
    assert_eq!(body(&legacy_hit), payload[10..20]);
    assert_eq!(upstream_requests.load(Ordering::Relaxed), 0);

    // First client: DO-style 256-byte chunks, signed URL, tlu host.
    let first_path = "/filestreamingservice/files/abc?P1=111&P2=404&P3=2&P4=firstsign";
    for (start, end) in [(0, 255), (256, 511)] {
        let response = get_range(
            "tlu.dl.delivery.mp.microsoft.com",
            first_path,
            &format!("{start}-{end}"),
        );
        assert!(response.contains("206 Partial Content"), "{response}");
        assert!(response.contains("X-Cache: MISS"), "{response}");
        assert_eq!(body(&response), payload[start..=end]);
    }
    // Partial object is visible with coverage, counted by stored bytes.
    let inventory = request(
        management_address,
        "GET /api/cache HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(inventory.contains("\"complete\":false"), "{inventory}");
    assert!(inventory.contains("\"stored_bytes\":512"), "{inventory}");
    assert!(
        inventory.contains("\"integrity\":\"partial-hash-recorded\""),
        "{inventory}"
    );
    assert!(!inventory.contains("firstsign"), "{inventory}");

    for (start, end) in [(512, 767), (768, 999)] {
        let response = get_range(
            "tlu.dl.delivery.mp.microsoft.com",
            first_path,
            &format!("{start}-{end}"),
        );
        assert!(response.contains("X-Cache: MISS"), "{response}");
        assert_eq!(body(&response), payload[start..=end]);
    }
    assert_eq!(upstream_requests.load(Ordering::Relaxed), 4);
    let log = fs::read_to_string(root.join("observations.jsonl")).unwrap();
    assert!(log.contains("MISS-STORED"), "{log}");
    assert!(!log.contains("firstsign"), "{log}");
    assert!(log.contains("P4=REDACTED"), "{log}");

    // Second client: different host variant, different signed query,
    // different chunk boundaries — everything must HIT.
    let second_path = "/filestreamingservice/files/abc?P1=222&P2=404&P3=2&P4=secondsign";
    for (start, end) in [(0, 99), (100, 599), (600, 999)] {
        let response = get_range(
            "msedge.b.tlu.dl.delivery.mp.microsoft.com",
            second_path,
            &format!("{start}-{end}"),
        );
        assert!(response.contains("206 Partial Content"), "{response}");
        assert!(response.contains("X-Cache: HIT"), "{response}");
        assert_eq!(body(&response), payload[start..=end]);
    }
    // Suffix and open ranges hit too.
    let suffix = get_range("dl.delivery.mp.microsoft.com", second_path, "-100");
    assert!(suffix.contains("X-Cache: HIT"), "{suffix}");
    assert_eq!(body(&suffix), payload[900..]);
    let open = get_range("dl.delivery.mp.microsoft.com", second_path, "900-");
    assert!(open.contains("X-Cache: HIT"), "{open}");
    assert_eq!(body(&open), payload[900..]);
    assert_eq!(upstream_requests.load(Ordering::Relaxed), 4);

    // Corrupt chunk: stored partial, flip a byte, next request must
    // refetch that range upstream and serve correct bytes.
    let corrupt_path = "/filestreamingservice/files/corrupt?P4=sign";
    let stored = get_range("tlu.dl.delivery.mp.microsoft.com", corrupt_path, "0-99");
    assert!(stored.contains("X-Cache: MISS"), "{stored}");
    assert_eq!(upstream_requests.load(Ordering::Relaxed), 5);
    let objects_dir = root.join("cache/objects");
    let mut bins = Vec::new();
    for shard in fs::read_dir(&objects_dir).unwrap() {
        for entry in fs::read_dir(shard.unwrap().path()).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|x| x == "bin") {
                bins.push(path);
            }
        }
    }
    // The partial sparse file is the one whose bytes are payload then zeros.
    let partial_bin = bins
        .iter()
        .find(|path| {
            let bytes = fs::read(path).unwrap();
            bytes.len() == 1000 && bytes[100..].iter().all(|b| *b == 0)
        })
        .expect("partial sparse file")
        .clone();
    let mut bytes = fs::read(&partial_bin).unwrap();
    bytes[5] = b'X';
    fs::write(&partial_bin, bytes).unwrap();
    let refetched = get_range("dl.delivery.mp.microsoft.com", corrupt_path, "0-99");
    assert!(refetched.contains("X-Cache: MISS"), "{refetched}");
    assert_eq!(body(&refetched), payload[0..100]);
    assert_eq!(upstream_requests.load(Ordering::Relaxed), 6);
    let hit = get_range("dl.delivery.mp.microsoft.com", corrupt_path, "0-99");
    assert!(hit.contains("X-Cache: HIT"), "{hit}");
    assert_eq!(upstream_requests.load(Ordering::Relaxed), 6);

    let _ = fs::remove_dir_all(root);
}

/// Like `request`, but tolerates the server dropping the connection
/// (oversized headers) instead of answering.
fn request_lossy(address: std::net::SocketAddr, text: &str) -> String {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let _ = stream.write_all(text.as_bytes());
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response
}

#[test]
fn management_csrf_gate_blocks_cross_site_posts() {
    let root: PathBuf =
        std::env::temp_dir().join(format!("cache-meshy-csrf-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let config = Config {
        cache_dir: root.join("cache"),
        software_dir: root.join("software"),
        catalog_path: root.join("software.toml"),
        observation_log: root.join("observations.jsonl"),
        metrics_path: root.join("metrics.json"),
        ..Config::default()
    };
    let state = Arc::new(AppState::new(config));
    let management = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = management.local_addr().unwrap();
    thread::spawn(move || accept_loop(management, state, ListenerKind::Management));

    // A cross-site form post: no custom header, form content type.
    let form = request(
        address,
        "POST /api/cache/pause HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/x-www-form-urlencoded\r\nOrigin: http://evil.example\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(form.contains("403 Forbidden"), "{form}");
    // Custom header but wrong content type.
    let wrong_type = request(
        address,
        "POST /api/cache/pause HTTP/1.1\r\nHost: localhost\r\nContent-Type: text/plain\r\nX-Cache-Meshy-Request: 1\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(wrong_type.contains("403 Forbidden"), "{wrong_type}");
    // Right headers but a foreign Origin.
    let foreign = request(
        address,
        "POST /api/cache/pause HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Cache-Meshy-Request: 1\r\nOrigin: http://evil.example\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(foreign.contains("403 Forbidden"), "{foreign}");
    // The panel's own call shape, same-origin.
    let ok = request(
        address,
        &format!(
            "POST /api/cache/pause HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nX-Cache-Meshy-Request: 1\r\nOrigin: http://{address}\r\nContent-Length: 2\r\n\r\n{{}}"
        ),
    );
    assert!(ok.contains("\"cache_paused\":true"), "{ok}");
    // DELETE is state-changing too.
    let delete = request(
        address,
        "DELETE /api/cache/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(delete.contains("403 Forbidden"), "{delete}");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn proxy_loop_guard_port_framing_and_partial_errors() {
    let root: PathBuf =
        std::env::temp_dir().join(format!("cache-meshy-framing-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in upstream.incoming() {
            let mut stream = stream.unwrap();
            let mut buffer = [0_u8; 4096];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let text = String::from_utf8_lossy(&buffer[..read]).into_owned();
            let response: &[u8] = if text.contains("/encoded") {
                b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Encoding: gzip\r\nContent-Length: 8\r\nConnection: close\r\n\r\ngzipped!"
            } else if text.contains("/chunked") {
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nContent-Length: 999\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"
            } else if text.contains("/partial") {
                // Promises 10 bytes, sends 4, then closes.
                b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nETag: \"gen1\"\r\nLast-Modified: Wed, 01 Jan 2027 00:00:00 GMT\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabcd"
            } else if text.contains("/nobody") {
                b"HTTP/1.1 304 Not Modified\r\nContent-Length: 10\r\nConnection: close\r\n\r\n"
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nETag: \"gen1\"\r\nLast-Modified: Wed, 01 Jan 2027 00:00:00 GMT\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789"
            };
            let _ = stream.write_all(response);
        }
    });
    let config = Config {
        cache_dir: root.join("cache"),
        software_dir: root.join("software"),
        catalog_path: root.join("software.toml"),
        observation_log: root.join("observations.jsonl"),
        metrics_path: root.join("metrics.json"),
        microsoft_hosts: vec!["127.0.0.1".to_owned()],
        upstream_port,
        ..Config::default()
    };
    let state = Arc::new(AppState::new(config));
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_address = proxy.local_addr().unwrap();
    thread::spawn(move || accept_loop(proxy, state, ListenerKind::Proxy));

    // A request that already passed through this cache must not loop,
    // even for an unknown pass-through host.
    let looped = request(
        proxy_address,
        "GET http://example.com/file HTTP/1.1\r\nHost: example.com\r\nVia: 1.1 cache-meshy\r\n\r\n",
    );
    assert!(looped.contains("508 Loop Detected"), "{looped}");

    // Non-80 ports are rejected, never silently fetched on port 80.
    let port = request(
        proxy_address,
        "GET http://127.0.0.1:8080/file HTTP/1.1\r\nHost: 127.0.0.1:8080\r\n\r\n",
    );
    assert!(port.contains("400 Bad Request"), "{port}");
    let host_port = request(
        proxy_address,
        "GET /file HTTP/1.1\r\nHost: 127.0.0.1:8080\r\n\r\n",
    );
    assert!(host_port.contains("400 Bad Request"), "{host_port}");
    // Explicit :80 is fine.
    let explicit = request(
        proxy_address,
        "GET http://127.0.0.1:80/file HTTP/1.1\r\nHost: 127.0.0.1:80\r\n\r\n",
    );
    assert!(explicit.contains("X-Cache: MISS"), "{explicit}");
    assert!(explicit.ends_with("0123456789"), "{explicit}");

    // Multi-range: 200 with the full body, from cache and from upstream.
    let multi_hit = request(
        proxy_address,
        "GET /file HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=0-1,3-4\r\n\r\n",
    );
    assert!(multi_hit.contains("200 OK"), "{multi_hit}");
    assert!(multi_hit.contains("X-Cache: HIT"), "{multi_hit}");
    assert!(multi_hit.ends_with("0123456789"), "{multi_hit}");
    let multi_miss = request(
        proxy_address,
        "GET /file2 HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=0-1,3-4\r\n\r\n",
    );
    assert!(multi_miss.contains("200 OK"), "{multi_miss}");
    assert!(multi_miss.ends_with("0123456789"), "{multi_miss}");

    // Encoded bodies keep Content-Encoding and are never stored.
    let encoded = request(
        proxy_address,
        "GET /encoded HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    );
    assert!(encoded.contains("Content-Encoding: gzip"), "{encoded}");
    assert!(encoded.ends_with("gzipped!"), "{encoded}");
    let encoded_again = request(
        proxy_address,
        "GET /encoded HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    );
    assert!(encoded_again.contains("X-Cache: MISS"), "{encoded_again}");

    // Chunked + Content-Length: the conflicting length is dropped and
    // the dechunked body arrives intact, framed by close.
    let chunked = request(
        proxy_address,
        "GET /chunked HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    );
    assert!(!chunked.contains("Content-Length"), "{chunked}");
    assert!(chunked.ends_with("hello world"), "{chunked}");

    // 304 carries no body even with a Content-Length; do not wait for one.
    let nobody = request(
        proxy_address,
        "GET /nobody HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    );
    assert!(nobody.contains("304 Not Modified"), "{nobody}");
    assert!(!nobody.contains("Content-Length"), "{nobody}");

    // Mid-body upstream failure: headers + partial body only, no
    // second 502 appended, and the log records ERROR-PARTIAL with the
    // bytes actually sent.
    let partial = request(
        proxy_address,
        "GET /partial HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    );
    assert!(partial.contains("200 OK"), "{partial}");
    assert!(partial.ends_with("abcd"), "{partial}");
    assert!(!partial.contains("502"), "{partial}");
    let log = fs::read_to_string(root.join("observations.jsonl")).unwrap();
    assert!(log.contains("ERROR-PARTIAL"), "{log}");
    assert!(log.contains("\"bytes_sent\":4"), "{log}");
    assert!(log.contains("\"cache_result\":\"REJECTED\""), "{log}");

    // Oversized header line and oversized header block are dropped,
    // not buffered without bound.
    let huge_line = format!(
        "GET /file HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Pad: {}\r\n\r\n",
        "x".repeat(20_000)
    );
    let dropped = request_lossy(proxy_address, &huge_line);
    assert!(!dropped.contains("200 OK"), "oversized line answered");
    let mut many = String::from("GET /file HTTP/1.1\r\nHost: 127.0.0.1\r\n");
    for i in 0..100 {
        many.push_str(&format!("X-Pad-{i}: {}\r\n", "x".repeat(1000)));
    }
    many.push_str("\r\n");
    let dropped = request_lossy(proxy_address, &many);
    assert!(!dropped.contains("200 OK"), "oversized headers answered");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn temp_failure_streams_uncached_and_self_target_is_rejected() {
    let root: PathBuf =
        std::env::temp_dir().join(format!("cache-meshy-tempfail-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    // cache/tmp as a regular file: temp creation always fails, like a
    // full or broken cache disk.
    fs::create_dir_all(root.join("cache")).unwrap();
    fs::write(root.join("cache/tmp"), b"not a directory").unwrap();
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    let upstream_requests = Arc::new(AtomicUsize::new(0));
    let counter = upstream_requests.clone();
    thread::spawn(move || {
        for stream in upstream.incoming() {
            let mut stream = stream.unwrap();
            counter.fetch_add(1, Ordering::Relaxed);
            let mut buffer = [0_u8; 4096];
            let _ = stream.read(&mut buffer);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nETag: \"gen1\"\r\nLast-Modified: Wed, 01 Jan 2027 00:00:00 GMT\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789",
            );
        }
    });
    let config = Config {
        cache_dir: root.join("cache"),
        software_dir: root.join("software"),
        catalog_path: root.join("software.toml"),
        observation_log: root.join("observations.jsonl"),
        metrics_path: root.join("metrics.json"),
        microsoft_hosts: vec!["127.0.0.1".to_owned()],
        upstream_port,
        ..Config::default()
    };
    let state = Arc::new(AppState::new(config));
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_address = proxy.local_addr().unwrap();
    thread::spawn(move || accept_loop(proxy, state, ListenerKind::Proxy));

    // The client still gets the full body, just uncached, both times.
    for _ in 0..2 {
        let response = request(
            proxy_address,
            "GET /file HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        assert!(response.contains("200 OK"), "{response}");
        assert!(response.contains("X-Cache: MISS"), "{response}");
        assert!(response.ends_with("0123456789"), "{response}");
    }
    assert_eq!(upstream_requests.load(Ordering::Relaxed), 2);

    // Fetching our own listen address (upstream port == proxy port,
    // as in production on port 80) is rejected instead of recursing,
    // for allowlisted and unknown pass-through hosts alike.
    let self_proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let self_address = self_proxy.local_addr().unwrap();
    let config = Config {
        cache_dir: root.join("cache2"),
        software_dir: root.join("software"),
        catalog_path: root.join("software.toml"),
        observation_log: root.join("observations2.jsonl"),
        metrics_path: root.join("metrics2.json"),
        proxy_listen: self_address,
        microsoft_hosts: vec!["127.0.0.1".to_owned()],
        upstream_port: self_address.port(),
        ..Config::default()
    };
    let state = Arc::new(AppState::new(config));
    thread::spawn(move || accept_loop(self_proxy, state, ListenerKind::Proxy));
    let own = request(
        self_address,
        "GET http://127.0.0.1/file HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    );
    assert!(own.contains("508 Loop Detected"), "{own}");
    let localhost = request(
        self_address,
        "GET http://localhost/file HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(localhost.contains("508 Loop Detected"), "{localhost}");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn windows_update_shards_hit_and_stale_revalidates() {
    use cache_meshy::cache_key::CacheKey;
    use cache_meshy::store::{ObjectMeta, Store};

    let root: PathBuf =
        std::env::temp_dir().join(format!("cache-meshy-shards-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let payload: String = (0..200)
        .map(|i| char::from(b'0' + (i % 10) as u8))
        .collect();
    let defu = "/d/msdownload/update/software/defu/2026/12/am_delta.exe";

    // Seed: stale complete object (freshness long past) and two
    // legacy partial halves stored under different shard keys.
    {
        let store = Store::new(root.join("cache"));
        let template = |key: &CacheKey, host: &str, path: &str| ObjectMeta {
            key: key.as_str().to_owned(),
            service: "microsoft".to_owned(),
            host: host.to_owned(),
            path_and_query: path.to_owned(),
            length: 0,
            etag: Some("\"gen1\"".to_owned()),
            last_modified: Some("Wed, 01 Jan 2027 00:00:00 GMT".to_owned()),
            content_type: None,
            created_at: 0,
            last_accessed_at: 0,
            pinned: false,
            sha256: None,
            verified_at: None,
            complete: false,
            intervals: Vec::new(),
            fresh_until: None,
            revalidated_at: None,
        };
        let stale_path = "/d/msdownload/update/software/defu/2026/12/stale.exe";
        let stale_key = CacheKey::new("microsoft", "download.windowsupdate.com", stale_path, None);
        let temp = store.temp_path(&stale_key).unwrap();
        fs::write(&temp, payload.as_bytes()).unwrap();
        let mut meta = template(&stale_key, "download.windowsupdate.com", stale_path);
        meta.length = 200;
        meta.complete = true;
        meta.fresh_until = Some(1_000);
        store.commit_temp(&temp, meta).unwrap();

        let merge_path = "/d/msdownload/update/software/defu/2026/12/merge.exe";
        for (host, start) in [
            ("au.download.windowsupdate.com", 0_u64),
            ("2.au.download.windowsupdate.com", 100),
        ] {
            let legacy = CacheKey::legacy_new("microsoft", host, merge_path, None);
            let temp = store.temp_path(&legacy).unwrap();
            fs::write(&temp, &payload[start as usize..start as usize + 100]).unwrap();
            assert!(store
                .commit_chunk(&temp, template(&legacy, host, merge_path), 200, start)
                .unwrap());
        }
    }

    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    let gets = Arc::new(AtomicUsize::new(0));
    let heads = Arc::new(AtomicUsize::new(0));
    let (get_counter, head_counter) = (gets.clone(), heads.clone());
    let upstream_payload = payload.clone();
    thread::spawn(move || {
        for stream in upstream.incoming() {
            let mut stream = stream.unwrap();
            let payload = upstream_payload.clone();
            let (get_counter, head_counter) = (get_counter.clone(), head_counter.clone());
            thread::spawn(move || {
                let mut buffer = [0_u8; 8192];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let text = String::from_utf8_lossy(&buffer[..read]).into_owned();
                let host = text
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("host: ")
                            .map(str::to_owned)
                    })
                    .unwrap_or_default();
                // Shards disagree on validator format/presence.
                let etag = if host.starts_with("2.au.") {
                    String::new()
                } else if host.starts_with("3.au.") {
                    "ETag: W/\"gen1\"\r\n".to_owned()
                } else {
                    "ETag: \"gen1\"\r\n".to_owned()
                };
                let validators = format!(
                    "{etag}Last-Modified: Wed, 01 Jan 2027 00:00:00 GMT\r\nCache-Control: max-age=3600\r\n"
                );
                if text.starts_with("HEAD ") {
                    head_counter.fetch_add(1, Ordering::Relaxed);
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\n{validators}Content-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        )
                        .as_bytes(),
                    );
                    return;
                }
                get_counter.fetch_add(1, Ordering::Relaxed);
                let range = text.lines().find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("range: bytes=")
                        .map(str::to_owned)
                });
                let response = match range {
                    Some(range) => {
                        let (start, end) = range.trim().split_once('-').unwrap();
                        let start: usize = start.parse().unwrap();
                        let end: usize = if end.is_empty() {
                            payload.len() - 1
                        } else {
                            end.parse().unwrap()
                        };
                        let body = &payload[start..=end];
                        format!(
                            "HTTP/1.1 206 Partial Content\r\n{validators}Content-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            payload.len(),
                            body.len()
                        )
                    }
                    None => format!(
                        "HTTP/1.1 200 OK\r\n{validators}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    ),
                };
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });

    let config = Config {
        cache_dir: root.join("cache"),
        software_dir: root.join("software"),
        catalog_path: root.join("software.toml"),
        observation_log: root.join("observations.jsonl"),
        metrics_path: root.join("metrics.json"),
        microsoft_hosts: vec![
            "*.download.windowsupdate.com".to_owned(),
            "download.windowsupdate.com".to_owned(),
        ],
        unknown_host_policy: UnknownHostPolicy::Reject,
        upstream_port,
        upstream_connect_host: Some("127.0.0.1".to_owned()),
        ..Config::default()
    };
    let state = Arc::new(AppState::new(config));
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_address = proxy.local_addr().unwrap();
    let proxy_state = state.clone();
    thread::spawn(move || accept_loop(proxy, proxy_state, ListenerKind::Proxy));
    let management = TcpListener::bind("127.0.0.1:0").unwrap();
    let management_address = management.local_addr().unwrap();
    thread::spawn(move || accept_loop(management, state, ListenerKind::Management));

    let body = |response: &str| response.split("\r\n\r\n").nth(1).unwrap_or("").to_owned();
    let get_range = |host: &str, path: &str, range: &str| {
        request(
            proxy_address,
            &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nRange: bytes={range}\r\n\r\n"),
        )
    };

    // First shard fills half, second shard (no ETag upstream) fills
    // the rest of the same canonical object.
    let first = get_range("au.download.windowsupdate.com", defu, "0-99");
    assert!(first.contains("X-Cache: MISS"), "{first}");
    let second = get_range("2.au.download.windowsupdate.com", defu, "100-199");
    assert!(second.contains("X-Cache: MISS"), "{second}");
    assert_eq!(gets.load(Ordering::Relaxed), 2);
    // Third shard: full HIT, no redownload.
    let third = get_range("3.au.download.windowsupdate.com", defu, "0-199");
    assert!(third.contains("X-Cache: HIT"), "{third}");
    assert_eq!(body(&third), payload);
    assert_eq!(gets.load(Ordering::Relaxed), 2);

    // Stale complete object: one HEAD revalidation, then HITs resume
    // with no GET and no further HEAD.
    let stale_path = "/d/msdownload/update/software/defu/2026/12/stale.exe";
    let stale = get_range("2.au.download.windowsupdate.com", stale_path, "0-199");
    assert!(stale.contains("X-Cache: HIT"), "{stale}");
    assert_eq!(body(&stale), payload);
    assert_eq!(heads.load(Ordering::Relaxed), 1);
    assert_eq!(gets.load(Ordering::Relaxed), 2);
    let again = get_range("au.download.windowsupdate.com", stale_path, "0-99");
    assert!(again.contains("X-Cache: HIT"), "{again}");
    assert_eq!(heads.load(Ordering::Relaxed), 1);

    // Legacy partial halves under two shard keys merge into one
    // canonical object and serve without upstream traffic.
    let merge_path = "/d/msdownload/update/software/defu/2026/12/merge.exe";
    let merged = get_range("download.windowsupdate.com", merge_path, "0-199");
    assert!(merged.contains("X-Cache: HIT"), "{merged}");
    assert_eq!(body(&merged), payload);
    assert_eq!(gets.load(Ordering::Relaxed), 2);

    // Miss reasons are observable.
    let metrics = request(
        management_address,
        "GET /api/metrics HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(metrics.contains("\"miss_reasons\""), "{metrics}");
    assert!(metrics.contains("\"no-object\""), "{metrics}");
    let log = fs::read_to_string(root.join("observations.jsonl")).unwrap();
    assert!(log.contains("\"miss_reason\":\"no-object\""), "{log}");
    assert!(log.contains("\"coverage_percent\""), "{log}");

    let _ = fs::remove_dir_all(root);
}
