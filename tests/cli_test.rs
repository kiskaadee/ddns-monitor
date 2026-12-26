use ddns_monitor::config::AppConfig;
use ddns_monitor::domain::traits::DdnsUpdater;
use ddns_monitor::infra::history_store::JsonlHistoryRepository;
use ddns_monitor::infra::http_resolver::HttpIpResolver;
use ddns_monitor::infra::state_store::JsonStateRepository;
use ddns_monitor::plugins::dynu::DynuUpdater;
use ddns_monitor::service::{IpMonitorService, RunOutcome};
use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static TEMP_DIR_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let id = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ddns_cli_test_{label}_{}_{id}_{nanos}",
            std::process::id()
        ));
        // Why: construct guard before create_dir_all so cleanup still runs on panic or error.
        let guard = Self { path };
        fs::create_dir_all(&guard.path).expect("create temp test dir");
        guard
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn test_end_to_end_wireup() {
    let mut ip_server = mockito::Server::new();
    let _m_ip = ip_server
        .mock("GET", "/ip")
        .with_status(200)
        .with_body("93.184.216.34\n")
        .create();

    let mut dynu_server = mockito::Server::new();
    let _m_dynu = dynu_server
        .mock("GET", "/nic/update")
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_body("good 93.184.216.34\n")
        .create();

    let temp_dir = std::env::temp_dir().join("ddns_e2e_test");
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).unwrap();

    let state_path = temp_dir.join("state.json");
    let history_path = temp_dir.join("history.jsonl");

    let toml_content = format!(
        r#"
[ip_providers]
urls = ["{}/ip"]
timeout_secs = 2

[[subscribers]]
provider = "dynu"
domain = "mytest.dyndns.org"
credentials_env = "E2E_DYNU_SECRET"
"#,
        ip_server.url()
    );

    unsafe {
        std::env::set_var("E2E_DYNU_SECRET", "super_secret");
    }

    let config = AppConfig::from_toml(&toml_content).unwrap();

    let resolver = HttpIpResolver::new(
        config.ip_providers.urls.clone(),
        Duration::from_secs(config.ip_providers.timeout_secs),
    );
    let state_repo = JsonStateRepository::new(&state_path);
    let history_repo = JsonlHistoryRepository::new(&history_path);

    let mut updaters: Vec<Box<dyn DdnsUpdater>> = Vec::new();
    for sub in &config.subscribers {
        let cred = sub.resolve_credential().unwrap();
        let dynu_endpoint = format!("{}/nic/update", dynu_server.url());
        let updater = DynuUpdater::with_endpoint(
            &sub.domain,
            &cred,
            dynu_endpoint,
            Duration::from_secs(config.ip_providers.timeout_secs),
        );
        updaters.push(Box::new(updater));
    }

    let service = IpMonitorService::new(
        Box::new(resolver),
        Box::new(state_repo),
        Box::new(history_repo),
        updaters,
    );

    // First run: detects IP, updates Dynu, saves state
    let outcome = service.run().expect("first run succeeds");
    match outcome {
        RunOutcome::Updated { ip, subscribers } => {
            assert_eq!(ip, Ipv4Addr::new(93, 184, 216, 34));
            assert_eq!(subscribers.len(), 1);
            assert!(subscribers[0].success);
        }
        other => panic!("Expected Updated, got {:?}", other),
    }

    // Verify files created on disk
    assert!(state_path.exists());
    assert!(history_path.exists());

    // Second run: IP hasn't changed -> NoChange outcome
    let second_outcome = service.run().expect("second run succeeds");
    match second_outcome {
        RunOutcome::NoChange { ip } => {
            assert_eq!(ip, Ipv4Addr::new(93, 184, 216, 34));
        }
        other => panic!("Expected NoChange, got {:?}", other),
    }

    unsafe {
        std::env::remove_var("E2E_DYNU_SECRET");
    }
    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_cli_exits_75_when_all_ip_providers_fail() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = std::env::temp_dir().join("ddns_cli_exit75_test");
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).unwrap();

    let cfg_path = temp_dir.join("config.toml");
    let state_path = temp_dir.join("state.json");
    let history_path = temp_dir.join("history.jsonl");

    // Pick a closed local port by binding and dropping a TcpListener
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };

    fs::write(
        &cfg_path,
        format!(
            r#"
state_path = "{}"
history_path = "{}"

[ip_providers]
urls = ["http://127.0.0.1:{}/ip"]
timeout_secs = 1

[[subscribers]]
provider = "cloudflare"
domain = "example.com"
credentials_env = "UNUSED_CF_TOKEN"
"#,
            state_path.display(),
            history_path.display(),
            port
        ),
    )
    .unwrap();

    let output = std::process::Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap()])
        .output()
        .expect("run ddns-monitor");

    assert_eq!(
        output.status.code(),
        Some(75),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_cli_help_and_check_flag_behavior() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");

    let help = std::process::Command::new(bin)
        .arg("--help")
        .output()
        .expect("run --help");
    assert_eq!(help.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("Usage: ddns-monitor"));
    assert!(stdout.contains("--check"));
    assert!(stdout.contains("75"));

    let temp_dir = std::env::temp_dir().join("ddns_cli_check_test");
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).unwrap();
    let cfg_path = temp_dir.join("config.toml");

    fs::write(
        &cfg_path,
        r#"
[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 1

[[subscribers]]
provider = "cloudflare"
domain = "example.com"
credentials_env = "MISSING_CHECK_TOKEN_XYZ"
"#,
    )
    .unwrap();

    let check = std::process::Command::new(bin)
        .args(["--check", "--config", cfg_path.to_str().unwrap()])
        .env_remove("MISSING_CHECK_TOKEN_XYZ")
        .output()
        .expect("run --check");
    assert_eq!(
        check.status.code(),
        Some(1),
        "missing credential should fail with exit 1, not 75"
    );

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn test_cli_check_empty_subscribers_reports_explicit_message() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("check_empty_subscribers");
    let cfg_path = temp_dir.path().join("config.toml");

    // Why: keep `subscribers = []` before `[ip_providers]` so TOML binds it to the root table.
    fs::write(
        &cfg_path,
        r#"
subscribers = []

[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 1
"#,
    )
    .expect("write empty-subscriber config");

    let output = std::process::Command::new(bin)
        .args(["--check", "--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .output()
        .expect("run --check with empty subscribers");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        !stderr.contains("All 0 subscriber check(s) passed"),
        "expected explicit empty-subscriber message instead of misleading summary, got:\n{stderr}"
    );
    assert!(
        stderr.to_lowercase().contains("no subscribers"),
        "expected stderr to mention 'no subscribers', got:\n{stderr}"
    );
}

#[test]
fn test_cli_check_dynu_logs_skipped_not_succeeded() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("check_dynu_skipped");
    let cfg_path = temp_dir.path().join("config.toml");

    fs::write(
        &cfg_path,
        r#"
[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 1

[[subscribers]]
provider = "dynu"
domain = "home.example.org"
credentials_env = "DYNU_CHECK_TEST_TOKEN"
"#,
    )
    .expect("write dynu subscriber config");

    // Why: pass the test secret via child `.env(...)` instead of mutating process-wide env.
    let output = std::process::Command::new(bin)
        .args(["--check", "--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DYNU_CHECK_TEST_TOKEN", "dummy-never-print")
        .output()
        .expect("run --check with dynu subscriber");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        !stderr.contains("dummy-never-print"),
        "stderr leaked credential value:\n{stderr}"
    );
    assert!(
        !stderr.contains("Check succeeded"),
        "dynu has no remote check and must not log 'Check succeeded', got:\n{stderr}"
    );
    assert!(
        !stderr.contains("All 1 subscriber check(s) passed"),
        "dynu check must not report misleading passed summary, got:\n{stderr}"
    );
    let lower = stderr.to_lowercase();
    assert!(
        lower.contains("skipped") && lower.contains("no remote check"),
        "expected stderr to contain 'skipped' and 'no remote check', got:\n{stderr}"
    );
}
