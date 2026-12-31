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
    let allowed = request(
        address,
        "GET /api/metrics HTTP/1.1\r\nHost: localhost\r\nX-Cache-Meshy-Token: test-token\r\n\r\n",
    );
    assert!(allowed.contains("200 OK"), "{allowed}");
    assert!(allowed.contains("\"service\":\"cache-meshy\""), "{allowed}");
    let _ = fs::remove_dir_all(root);
}
