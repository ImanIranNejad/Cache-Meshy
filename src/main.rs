use cache_meshy::config::Config;
use cache_meshy::server;
use cache_meshy::software::{apply_retention, verify_version, Catalog};
use cache_meshy::store::Store;
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("cache-meshy: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let command = args.first().map(String::as_str).unwrap_or("help");
    let config_path = option_value(&args, "--config")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/cache-meshy/config.toml"));

    match command {
        "serve" => {
            let config = Config::load(&config_path)?;
            server::serve_with_config_path(config, Some(config_path)).map_err(|e| e.to_string())
        }
        "check-config" => {
            let config = Config::load(&config_path)?;
            let catalog = Catalog::load(&config.catalog_path)?;
            println!(
                "config ok: proxy={}, management={}, microsoft_hosts={}, software_apps={}",
                config.proxy_listen,
                config.management_listen,
                config.microsoft_hosts.len(),
                catalog.apps.len()
            );
            Ok(())
        }
        "status" => {
            let config = Config::load(&config_path)?;
            let store = Store::new(config.cache_dir.clone());
            let catalog = Catalog::load(&config.catalog_path)?;
            println!("proxy_listen={}", config.proxy_listen);
            println!("management_listen={}", config.management_listen);
            println!("cache_dir={}", config.cache_dir.display());
            println!(
                "cached_objects={}",
                store.list().map_err(|e| e.to_string())?.len()
            );
            println!(
                "cached_bytes={}",
                store.usage_bytes().map_err(|e| e.to_string())?
            );
            println!("software_apps={}", catalog.apps.len());
            println!("observation_log={}", config.observation_log.display());
            Ok(())
        }
        "verify-catalog" => {
            let config = Config::load(&config_path)?;
            let catalog = Catalog::load(&config.catalog_path)?;
            let mut failures = 0;
            for app in &catalog.apps {
                for version in &app.versions {
                    let ok = verify_version(&config.software_dir, app, version)
                        .map_err(|e| e.to_string())?;
                    println!(
                        "{} {} {}",
                        if ok { "ok" } else { "missing-or-invalid" },
                        app.id,
                        version.version
                    );
                    if !ok {
                        failures += 1;
                    }
                }
            }
            if failures > 0 {
                Err(format!("{failures} catalog file(s) missing or invalid"))
            } else {
                Ok(())
            }
        }
        "prune-software" => {
            let config = Config::load(&config_path)?;
            let catalog = Catalog::load(&config.catalog_path)?;
            let dry_run = !args.iter().any(|arg| arg == "--apply");
            let removed = apply_retention(&config.software_dir, &catalog, dry_run)
                .map_err(|e| e.to_string())?;
            for path in &removed {
                println!(
                    "{} {}",
                    if dry_run { "would-remove" } else { "removed" },
                    path.display()
                );
            }
            println!("{} file(s)", removed.len());
            Ok(())
        }
        "help" | "--help" | "-h" => {
            print_help();
            Ok(())
        }
        "--version" | "-V" => {
            println!("cache-meshy {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        other => Err(format!("unknown command: {other}; run cache-meshy help")),
    }
}

fn option_value(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].clone())
}

fn print_help() {
    println!(
        "Cache-Meshy\n\nUsage:\n  cache-meshy serve [--config PATH]\n  cache-meshy check-config [--config PATH]\n  cache-meshy status [--config PATH]\n  cache-meshy verify-catalog [--config PATH]\n  cache-meshy prune-software [--apply] [--config PATH]\n  cache-meshy --version"
    );
}
