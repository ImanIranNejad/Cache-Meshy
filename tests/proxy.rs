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
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 10\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n0123456789",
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
fn management_token_protects_panel_and_metrics_but_not_health() {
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
    let denied = request(address, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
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
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789",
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
                "POST {target} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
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
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 4\r\nConnection: close\r\n\r\npref",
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

    let body = r#"{"setup_completed":true,"quotas":{"total_bytes":322122547200,"microsoft_bytes":214748364800,"software_bytes":64424509440},"nightly":{"enabled":true,"time":"04:15","prefetch_urls":["http://127.0.0.1/prefetch.cab"]}}"#;
    let applied = request(
        address,
        &format!(
            "POST /api/settings HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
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

    // Stop persists across a fresh AppState (restart), Start clears it.
    let stopped = request(
        address,
        "POST /api/service/stop HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
    );
    assert!(stopped.contains("\"cache_stopped\":true"), "{stopped}");
    let restarted_state = AppState::new(Config::load(&config_path).unwrap());
    assert!(restarted_state.cache_paused());
    let started = request(
        address,
        "POST /api/service/start HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
    );
    assert!(started.contains("\"cache_stopped\":false"), "{started}");

    // Restart is recorded but does not exit the test process.
    let restart = request(
        address,
        "POST /api/service/restart HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 16\r\n\r\n{\"confirm\":true}",
    );
    assert!(restart.contains("\"restart_requested\":true"), "{restart}");
    assert!(restart.contains("\"process_will_exit\":false"), "{restart}");

    let run = request(
        address,
        "POST /api/nightly/run HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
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
        "POST /api/update/apply HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(apply_no_confirm.contains("400"), "{apply_no_confirm}");
    let panel = request(address, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(panel.contains("updateCheckBtn"), "panel has update section");
    assert!(panel.contains("updateApplyBtn"), "panel has update button");

    let inventory = request(
        address,
        "GET /api/cache HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(inventory.contains("prefetch.cab"), "{inventory}");

    let _ = fs::remove_dir_all(root);
}
