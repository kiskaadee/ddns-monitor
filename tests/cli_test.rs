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
use std::process::Command;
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

fn write_config(dir: &Path, body: &str) -> PathBuf {
    let cfg_path = dir.join("config.toml");
    fs::write(&cfg_path, body).expect("write test config");
    cfg_path
}

fn mock_cf_zone(server: &mut mockito::Server, zone: &str, zone_id: &str) -> mockito::Mock {
    server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded("name".into(), zone.into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(format!(
            r#"{{"success":true,"result":[{{"id":"{zone_id}"}}],"errors":[]}}"#
        ))
        .create()
}

fn mock_cf_record(
    server: &mut mockito::Server,
    zone_id: &str,
    domain: &str,
    content: &str,
) -> mockito::Mock {
    server
        .mock("GET", format!("/zones/{zone_id}/dns_records").as_str())
        .match_query(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("type".into(), "A".into()),
            mockito::Matcher::UrlEncoded("name".into(), domain.into()),
        ]))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(format!(
            r#"{{"success":true,"result":[{{"id":"rec-1","content":"{content}"}}],"errors":[]}}"#
        ))
        .create()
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

    let temp_dir = TempDirGuard::new("e2e_wireup");
    let state_path = temp_dir.path().join("state.json");
    let history_path = temp_dir.path().join("history.jsonl");
    let cred_path = temp_dir.path().join("dynu_secret");
    // Why: use credentials_file instead of mutating process-wide env vars (avoids unsafe set_var).
    fs::write(&cred_path, "super_secret\n").expect("write cred file");

    let toml_content = format!(
        r#"
[ip_providers]
urls = ["{}/ip"]
timeout_secs = 2

[[subscribers]]
provider = "dynu"
domain = "mytest.dyndns.org"
credentials_file = "{}"
"#,
        ip_server.url(),
        cred_path.display()
    );

    let config = AppConfig::from_toml(&toml_content).unwrap();

    let resolver = HttpIpResolver::new(
        config.ip_providers.urls.clone(),
        Duration::from_secs(config.ip_providers.timeout_secs),
    );
    let state_repo = JsonStateRepository::new(&state_path);
    let history_repo = JsonlHistoryRepository::new(&history_path);

    let mut updaters: Vec<Box<dyn DdnsUpdater>> = Vec::new();
    for sub in &config.subscribers {
        let cred_source = sub.credential_source().unwrap();
        let dynu_endpoint = format!("{}/nic/update", dynu_server.url());
        let updater = DynuUpdater::with_endpoint(
            &sub.domain,
            cred_source,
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

    assert!(state_path.exists());
    assert!(history_path.exists());
    let state_content = fs::read_to_string(&state_path).expect("read state.json");
    let history_content = fs::read_to_string(&history_path).expect("read history.jsonl");
    assert!(
        state_content.contains("93.184.216.34"),
        "state.json missing expected IP:\n{state_content}"
    );
    assert!(
        history_content.contains("93.184.216.34"),
        "history.jsonl missing expected IP:\n{history_content}"
    );

    // Second run: IP hasn't changed -> NoChange outcome
    let second_outcome = service.run().expect("second run succeeds");
    match second_outcome {
        RunOutcome::NoChange { ip } => {
            assert_eq!(ip, Ipv4Addr::new(93, 184, 216, 34));
        }
        other => panic!("Expected NoChange, got {:?}", other),
    }
}

#[test]
fn test_cli_exits_75_when_all_ip_providers_fail() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("exit_75_ip_fail");
    let state_path = temp_dir.path().join("state.json");
    let history_path = temp_dir.path().join("history.jsonl");

    // Why: use a local mock returning HTTP 500 instead of binding/dropping an ephemeral port
    // so failure is 100% deterministic with no TOCTOU port-reuse race.
    let mut ip_server = mockito::Server::new();
    let m_ip = ip_server
        .mock("GET", "/ip")
        .with_status(500)
        .expect(1)
        .create();

    let cfg_path = write_config(
        temp_dir.path(),
        &format!(
            r#"
state_path = "{}"
history_path = "{}"

[ip_providers]
urls = ["{}/ip"]
timeout_secs = 1

[[subscribers]]
provider = "cloudflare"
domain = "example.com"
credentials_env = "UNUSED_CF_TOKEN"
"#,
            state_path.display(),
            history_path.display(),
            ip_server.url()
        ),
    );

    let output = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap()])
        .output()
        .expect("run ddns-monitor");

    assert_eq!(
        output.status.code(),
        Some(75),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    m_ip.assert();
}

#[test]
fn test_cli_help_prints_usage_and_exit_codes() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");

    for flag in ["--help", "-h"] {
        let help = Command::new(bin)
            .arg(flag)
            .output()
            .unwrap_or_else(|e| panic!("run {flag}: {e}"));
        assert_eq!(help.status.code(), Some(0), "flag {flag}");
        let stdout = String::from_utf8_lossy(&help.stdout);
        assert!(
            stdout.contains("Usage: ddns-monitor"),
            "flag {flag}: {stdout}"
        );
        assert!(stdout.contains("--check"), "flag {flag}: {stdout}");
        assert!(stdout.contains("75"), "flag {flag}: {stdout}");
    }
}

#[test]
fn test_cli_check_missing_credential_exits_1() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("check_missing_cred");
    let cfg_path = write_config(
        temp_dir.path(),
        r#"
[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 1

[[subscribers]]
provider = "cloudflare"
domain = "example.com"
credentials_env = "MISSING_CHECK_TOKEN_XYZ"
"#,
    );

    let output = Command::new(bin)
        .args(["--check", "--config", cfg_path.to_str().unwrap()])
        .env_remove("MISSING_CHECK_TOKEN_XYZ")
        .output()
        .expect("run --check");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "missing credential should fail with exit 1, not 75; stderr: {stderr}"
    );
    assert!(
        stderr.contains("Missing required environment variable 'MISSING_CHECK_TOKEN_XYZ'"),
        "expected stderr to mention missing credential, got:\n{stderr}"
    );
}

#[test]
fn test_cli_check_empty_subscribers_reports_explicit_message() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("check_empty_subscribers");

    // Why: keep `subscribers = []` before `[ip_providers]` so TOML binds it to the root table.
    let cfg_path = write_config(
        temp_dir.path(),
        r#"
subscribers = []

[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 1
"#,
    );

    let output = Command::new(bin)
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
        stderr.contains("No subscribers configured; nothing to check."),
        "expected explicit empty-subscriber message, got:\n{stderr}"
    );
}

#[test]
fn test_cli_check_dynu_logs_skipped_not_succeeded() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("check_dynu_skipped");
    let cfg_path = write_config(
        temp_dir.path(),
        r#"
[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 1

[[subscribers]]
provider = "dynu"
domain = "home.example.org"
credentials_env = "DYNU_CHECK_TEST_TOKEN"
"#,
    );

    // Why: pass the test secret via child `.env(...)` instead of mutating process-wide env.
    let output = Command::new(bin)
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
    assert!(
        stderr.contains("Check skipped for 'dynu:home.example.org' (no remote check supported)"),
        "expected CR-11 dynu updater name in skip log, got:\n{stderr}"
    );
    assert!(
        stderr.contains("Check complete: 0 passed, 1 skipped."),
        "expected 'Check complete: 0 passed, 1 skipped.', got:\n{stderr}"
    );
}

#[test]
fn test_cli_check_dynu_skips_without_running_credentials_command() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("check_dynu_lazy_cred_cmd");
    let marker_path = temp_dir.path().join("cred_cmd_ran");
    let cfg_path = write_config(
        temp_dir.path(),
        &format!(
            r#"
[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 1

[[subscribers]]
provider = "dynu"
domain = "home.example.org"
credentials_command = ["sh", "-c", 'touch "{}" && echo dummy-token']
"#,
            marker_path.display()
        ),
    );

    let output = Command::new(bin)
        .args(["--check", "--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .output()
        .expect("run --check with dynu credentials_command");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains("Check skipped for 'dynu:home.example.org' (no remote check supported)"),
        "expected skip log for dynu subscriber, got:\n{stderr}"
    );
    assert!(
        stderr.contains("Check complete: 0 passed, 1 skipped."),
        "expected 'Check complete: 0 passed, 1 skipped.', got:\n{stderr}"
    );
    assert!(
        !marker_path.exists(),
        "credentials_command must not run when --check skips dynu"
    );
}

#[test]
fn test_cli_check_dynu_invalid_credential_config_exits_1() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("check_dynu_invalid_cred_cfg");
    let cfg_path = write_config(
        temp_dir.path(),
        r#"
[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 1

[[subscribers]]
provider = "dynu"
domain = "home.example.org"
credentials_command = []
"#,
    );

    let output = Command::new(bin)
        .args(["--check", "--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .output()
        .expect("run --check with invalid dynu credential config");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("Subscriber for domain 'home.example.org' has empty credentials_command"),
        "expected empty credentials_command validation error in stderr, got:\n{stderr}"
    );
}

#[test]
fn test_cli_check_cloudflare_success_exits_0() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("check_cf_ok");
    let mut cf_server = mockito::Server::new();
    let m_zone = mock_cf_zone(&mut cf_server, "example.com", "zone-1");
    let m_rec = mock_cf_record(&mut cf_server, "zone-1", "home.example.com", "203.0.113.10");

    let cfg_path = write_config(
        temp_dir.path(),
        r#"
[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "home.example.com"
zone = "example.com"
credentials_env = "CF_CHECK_OK_TOKEN"
"#,
    );

    let output = Command::new(bin)
        .args(["--check", "--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("CF_CHECK_OK_TOKEN", "secret-cf-ok")
        .output()
        .expect("run --check cloudflare success");

    m_zone.assert();
    m_rec.assert();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains("All 1 subscriber check(s) passed."),
        "expected success summary, got:\n{stderr}"
    );
    assert!(
        !stderr.contains("secret-cf-ok"),
        "stderr leaked token:\n{stderr}"
    );
}

#[test]
fn test_cli_check_all_network_errors_exits_75() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("check_cf_net_err");
    let mut cf_server = mockito::Server::new();
    let m_z1 = cf_server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "one.example.com".into(),
        ))
        .with_status(500)
        .create();
    let m_z2 = cf_server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "two.example.com".into(),
        ))
        .with_status(429)
        .create();

    let cfg_path = write_config(
        temp_dir.path(),
        r#"
[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "one.example.com"
credentials_env = "CF_NET_ERR_TOKEN"

[[subscribers]]
provider = "cloudflare"
domain = "two.example.com"
credentials_env = "CF_NET_ERR_TOKEN"
"#,
    );

    let output = Command::new(bin)
        .args(["--check", "--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("CF_NET_ERR_TOKEN", "secret-cf-net")
        .output()
        .expect("run --check all network errors");

    m_z1.assert();
    m_z2.assert();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(75), "stderr: {stderr}");
    assert!(
        stderr.contains("Temporary failure"),
        "expected 'Temporary failure' in stderr, got:\n{stderr}"
    );
}

#[test]
fn test_cli_check_auth_error_exits_1() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("check_cf_auth_err");
    let mut cf_server = mockito::Server::new();
    let m_zone = cf_server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "example.com".into(),
        ))
        .with_status(401)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{"success":false,"errors":[{"code":10000,"message":"Authentication error"}]}"#,
        )
        .create();

    let cfg_path = write_config(
        temp_dir.path(),
        r#"
[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "home.example.com"
zone = "example.com"
credentials_env = "CF_AUTH_ERR_TOKEN"
"#,
    );

    let output = Command::new(bin)
        .args(["--check", "--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("CF_AUTH_ERR_TOKEN", "super-secret-do-not-leak")
        .output()
        .expect("run --check auth error");

    m_zone.assert();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("Check failed"),
        "expected 'Check failed' in stderr, got:\n{stderr}"
    );
    assert!(
        !stderr.contains("super-secret-do-not-leak"),
        "stderr leaked token:\n{stderr}"
    );
}

#[test]
fn test_cli_check_mixed_network_and_auth_failure_exits_1() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("check_cf_mixed_fail");
    let mut cf_server = mockito::Server::new();
    let m_net = cf_server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "net.example.com".into(),
        ))
        .with_status(500)
        .create();
    let m_auth = cf_server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "auth.example.com".into(),
        ))
        .with_status(401)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{"success":false,"errors":[{"code":10000,"message":"Authentication error"}]}"#,
        )
        .create();

    let cfg_path = write_config(
        temp_dir.path(),
        r#"
[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "net.example.com"
credentials_env = "CF_MIXED_FAIL_TOKEN"

[[subscribers]]
provider = "cloudflare"
domain = "auth.example.com"
credentials_env = "CF_MIXED_FAIL_TOKEN"
"#,
    );

    let output = Command::new(bin)
        .args(["--check", "--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("CF_MIXED_FAIL_TOKEN", "secret-mixed-fail")
        .output()
        .expect("run --check mixed failures");

    m_net.assert();
    m_auth.assert();
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Why: any permanent failure must dominate transient errors so exit code is 1, not 75.
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("Temporary failure") && stderr.contains("net.example.com"),
        "expected network failure for net.example.com, got:\n{stderr}"
    );
    assert!(
        stderr.contains("Check failed") && stderr.contains("auth.example.com"),
        "expected auth failure for auth.example.com, got:\n{stderr}"
    );
    assert!(
        !stderr.contains("secret-mixed-fail"),
        "stderr leaked token:\n{stderr}"
    );
}

#[test]
fn test_cli_check_mixed_cloudflare_and_dynu_reports_passed_and_skipped() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("check_mixed_cf_dynu");
    let mut cf_server = mockito::Server::new();
    let m_zone = mock_cf_zone(&mut cf_server, "example.com", "zone-mix");
    let m_rec = mock_cf_record(
        &mut cf_server,
        "zone-mix",
        "app.example.com",
        "198.51.100.5",
    );

    let cfg_path = write_config(
        temp_dir.path(),
        r#"
[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "app.example.com"
zone = "example.com"
credentials_env = "MIXED_CF_TOKEN"

[[subscribers]]
provider = "dynu"
domain = "home.example.org"
credentials_env = "MIXED_DYNU_TOKEN"
"#,
    );

    let output = Command::new(bin)
        .args(["--check", "--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("MIXED_CF_TOKEN", "secret-cf-mix")
        .env("MIXED_DYNU_TOKEN", "secret-dynu-mix")
        .output()
        .expect("run --check mixed cloudflare and dynu");

    m_zone.assert();
    m_rec.assert();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains("Check complete: 1 passed, 1 skipped."),
        "expected CR-15 mixed summary, got:\n{stderr}"
    );
}

#[test]
fn test_cli_check_default_zone_falls_back_to_domain() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("check_default_zone");
    let mut cf_server = mockito::Server::new();
    let m_zone = mock_cf_zone(&mut cf_server, "apex.example.com", "zone-apex");
    let m_rec = mock_cf_record(
        &mut cf_server,
        "zone-apex",
        "apex.example.com",
        "192.0.2.42",
    );

    let cfg_path = write_config(
        temp_dir.path(),
        r#"
[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "apex.example.com"
credentials_env = "CF_APEX_TOKEN"
"#,
    );

    let output = Command::new(bin)
        .args(["--check", "--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("CF_APEX_TOKEN", "secret-apex")
        .output()
        .expect("run --check default zone fallback");

    m_zone.assert();
    m_rec.assert();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains("All 1 subscriber check(s) passed."),
        "stderr: {stderr}"
    );
}

#[test]
fn test_cli_short_config_flag_works() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("short_config_flag");
    let cfg_path = write_config(
        temp_dir.path(),
        r#"
subscribers = []

[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 1
"#,
    );

    let output = Command::new(bin)
        .args(["--check", "-c", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .output()
        .expect("run with -c");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains("No subscribers configured; nothing to check."),
        "stderr: {stderr}"
    );
}

#[test]
fn test_cli_unknown_flag_exits_1() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let output = Command::new(bin)
        .arg("--bogus-flag")
        .output()
        .expect("run with unknown flag");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("Unknown argument"),
        "expected 'Unknown argument' in stderr, got:\n{stderr}"
    );
}

#[test]
fn test_cli_missing_config_value_exits_1() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let output = Command::new(bin)
        .arg("--config")
        .output()
        .expect("run with missing --config value");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("Missing value"),
        "expected 'Missing value' in stderr, got:\n{stderr}"
    );
}

#[test]
fn test_cli_ddns_config_path_env_var_works() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("env_config_path");
    let cfg_path = write_config(
        temp_dir.path(),
        r#"
subscribers = []

[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 1
"#,
    );

    let output = Command::new(bin)
        .arg("--check")
        .env("RUST_LOG", "info")
        .env("DDNS_CONFIG_PATH", &cfg_path)
        .output()
        .expect("run with DDNS_CONFIG_PATH");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains("No subscribers configured; nothing to check."),
        "stderr: {stderr}"
    );
}

#[test]
fn test_cli_unsupported_provider_exits_1() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("unsupported_provider");
    let cfg_path = write_config(
        temp_dir.path(),
        r#"
[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 1

[[subscribers]]
provider = "duckdns"
domain = "home.duckdns.org"
credentials_env = "UNUSED_TOKEN"
"#,
    );

    let output = Command::new(bin)
        .args(["--check", "--config", cfg_path.to_str().unwrap()])
        .output()
        .expect("run with unsupported provider");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("Unsupported provider"),
        "expected 'Unsupported provider' in stderr, got:\n{stderr}"
    );
}

#[test]
fn test_cli_missing_config_file_exits_1() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("missing_config_file");
    let missing_path = temp_dir.path().join("does-not-exist.toml");

    let output = Command::new(bin)
        .args(["--config", missing_path.to_str().unwrap()])
        .output()
        .expect("run with missing config file");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("Configuration error"),
        "expected 'Configuration error' in stderr, got:\n{stderr}"
    );
}

fn setup_cf_update_mocks(
    server: &mut mockito::Server,
    zone: &str,
    domain: &str,
    old_ip: &str,
) -> (mockito::Mock, mockito::Mock, mockito::Mock) {
    let m_zone = mock_cf_zone(server, zone, "z1");
    let m_rec = server
        .mock("GET", "/zones/z1/dns_records")
        .match_query(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("type".into(), "A".into()),
            mockito::Matcher::UrlEncoded("name".into(), domain.into()),
        ]))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(format!(
            r#"{{"success":true,"result":[{{"id":"r1","content":"{old_ip}"}}],"errors":[]}}"#
        ))
        .create();
    let m_patch = server
        .mock("PATCH", "/zones/z1/dns_records/r1")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"success":true,"errors":[]}"#)
        .create();
    (m_zone, m_rec, m_patch)
}

#[test]
fn test_cli_on_update_command_runs_on_updated_with_env_vars() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("hook_runs_updated");
    let state_path = temp_dir.path().join("state.json");
    let history_path = temp_dir.path().join("history.jsonl");
    let out_path = temp_dir.path().join("hook_out.txt");

    let mut ip_server = mockito::Server::new();
    let m_ip = ip_server
        .mock("GET", "/ip")
        .with_status(200)
        .with_body("203.0.113.10\n")
        .create();

    let mut cf_server = mockito::Server::new();
    let (m_zone, m_rec, m_patch) = setup_cf_update_mocks(
        &mut cf_server,
        "example.com",
        "home.example.com",
        "198.51.100.1",
    );

    // Why: keep top-level keys (on_update_command, state_path, history_path) before
    // [ip_providers] so TOML attaches them to AppConfig.
    let cfg_path = write_config(
        temp_dir.path(),
        &format!(
            r#"
state_path = "{}"
history_path = "{}"
on_update_command = ["sh", "-c", 'printf "%s\n%s\n" "$DDNS_NEW_IP" "$DDNS_SUBSCRIBER_COUNT" > "{}"']

[ip_providers]
urls = ["{}/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "home.example.com"
zone = "example.com"
credentials_env = "CF_HOOK_OK_TOKEN"
"#,
            state_path.display(),
            history_path.display(),
            out_path.display(),
            ip_server.url()
        ),
    );

    let output = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("CF_HOOK_OK_TOKEN", "secret-hook-ok")
        .output()
        .expect("run ddns-monitor with on_update_command");

    m_ip.assert();
    m_zone.assert();
    m_rec.assert();
    m_patch.assert();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");

    let state_content = fs::read_to_string(&state_path).expect("read state.json");
    assert!(
        state_content.contains("203.0.113.10"),
        "state.json missing updated IP:\n{state_content}"
    );

    assert!(
        out_path.exists(),
        "expected on_update_command to create {}\nstderr:\n{stderr}",
        out_path.display()
    );
    let hook_out = fs::read_to_string(&out_path).expect("read hook output");
    assert_eq!(hook_out, "203.0.113.10\n1\n");
}

#[test]
fn test_cli_on_update_command_skipped_on_no_change() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("hook_skipped_no_change");
    let state_path = temp_dir.path().join("state.json");
    let history_path = temp_dir.path().join("history.jsonl");
    let marker_path = temp_dir.path().join("hook_marker");

    fs::write(
        &state_path,
        r#"{"last_ip":"203.0.113.10","last_provider_index":0}"#,
    )
    .expect("seed state.json");

    let mut ip_server = mockito::Server::new();
    let m_ip = ip_server
        .mock("GET", "/ip")
        .with_status(200)
        .with_body("203.0.113.10\n")
        .create();

    let mut cf_server = mockito::Server::new();
    let m_cf_none = cf_server
        .mock("GET", mockito::Matcher::Any)
        .expect(0)
        .create();

    let cfg_path = write_config(
        temp_dir.path(),
        &format!(
            r#"
state_path = "{}"
history_path = "{}"
on_update_command = ["sh", "-c", 'touch "{}"']

[ip_providers]
urls = ["{}/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "home.example.com"
zone = "example.com"
credentials_env = "CF_HOOK_NOCHANGE_TOKEN"
"#,
            state_path.display(),
            history_path.display(),
            marker_path.display(),
            ip_server.url()
        ),
    );

    let output = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("CF_HOOK_NOCHANGE_TOKEN", "secret-hook-nochange")
        .output()
        .expect("run ddns-monitor on NoChange");

    m_ip.assert();
    m_cf_none.assert();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        !marker_path.exists(),
        "on_update_command must not run on NoChange"
    );
}

#[test]
fn test_cli_on_update_command_skipped_on_update_failure() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("hook_skipped_update_fail");
    let state_path = temp_dir.path().join("state.json");
    let history_path = temp_dir.path().join("history.jsonl");
    let marker_path = temp_dir.path().join("hook_marker");

    let mut ip_server = mockito::Server::new();
    let m_ip = ip_server
        .mock("GET", "/ip")
        .with_status(200)
        .with_body("203.0.113.10\n")
        .create();

    let mut cf_server = mockito::Server::new();
    let m_zone = cf_server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "example.com".into(),
        ))
        .with_status(500)
        .create();

    let cfg_path = write_config(
        temp_dir.path(),
        &format!(
            r#"
state_path = "{}"
history_path = "{}"
on_update_command = ["sh", "-c", 'touch "{}"']

[ip_providers]
urls = ["{}/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "home.example.com"
zone = "example.com"
credentials_env = "CF_HOOK_FAIL_TOKEN"
"#,
            state_path.display(),
            history_path.display(),
            marker_path.display(),
            ip_server.url()
        ),
    );

    let output = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("CF_HOOK_FAIL_TOKEN", "secret-hook-fail")
        .output()
        .expect("run ddns-monitor on update failure");

    m_ip.assert();
    m_zone.assert();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        !marker_path.exists(),
        "on_update_command must not run when update fails"
    );
}

#[test]
fn test_cli_on_update_command_skipped_on_check_mode() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("hook_skipped_check");
    let marker_path = temp_dir.path().join("hook_marker");

    let mut cf_server = mockito::Server::new();
    let m_zone = mock_cf_zone(&mut cf_server, "example.com", "zone-1");
    let m_rec = mock_cf_record(&mut cf_server, "zone-1", "home.example.com", "203.0.113.10");

    let cfg_path = write_config(
        temp_dir.path(),
        &format!(
            r#"
on_update_command = ["sh", "-c", 'touch "{}"']

[ip_providers]
urls = ["http://127.0.0.1:9/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "home.example.com"
zone = "example.com"
credentials_env = "CF_HOOK_CHECK_TOKEN"
"#,
            marker_path.display()
        ),
    );

    let output = Command::new(bin)
        .args(["--check", "--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("CF_HOOK_CHECK_TOKEN", "secret-hook-check")
        .output()
        .expect("run ddns-monitor --check with on_update_command");

    m_zone.assert();
    m_rec.assert();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        !marker_path.exists(),
        "on_update_command must not run in --check mode"
    );
}

#[test]
fn test_cli_on_update_command_nonzero_exit_does_not_fail_run() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("hook_nonzero_exit");
    let state_path = temp_dir.path().join("state.json");
    let history_path = temp_dir.path().join("history.jsonl");

    let mut ip_server = mockito::Server::new();
    let m_ip = ip_server
        .mock("GET", "/ip")
        .with_status(200)
        .with_body("203.0.113.10\n")
        .create();

    let mut cf_server = mockito::Server::new();
    let (m_zone, m_rec, m_patch) = setup_cf_update_mocks(
        &mut cf_server,
        "example.com",
        "home.example.com",
        "198.51.100.1",
    );

    // Why: a failing post-update hook must never roll back state or turn an already
    // committed DNS update into a non-zero exit that triggers systemd retries.
    let cfg_path = write_config(
        temp_dir.path(),
        &format!(
            r#"
state_path = "{}"
history_path = "{}"
on_update_command = ["sh", "-c", "printf 'hook-canary' >&2; exit 7"]

[ip_providers]
urls = ["{}/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "home.example.com"
zone = "example.com"
credentials_env = "CF_HOOK_NZ_TOKEN"
"#,
            state_path.display(),
            history_path.display(),
            ip_server.url()
        ),
    );

    let output = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("CF_HOOK_NZ_TOKEN", "secret-hook-nz")
        .output()
        .expect("run ddns-monitor with failing hook");

    m_ip.assert();
    m_zone.assert();
    m_rec.assert();
    m_patch.assert();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");

    let state_content = fs::read_to_string(&state_path).expect("read state.json");
    assert!(
        state_content.contains("203.0.113.10"),
        "state.json missing updated IP:\n{state_content}"
    );
    assert!(
        stderr.contains("hook-canary"),
        "expected hook stderr canary to be preserved, got:\n{stderr}"
    );
    assert!(
        stderr.contains("exited with non-zero status"),
        "expected stderr to log non-zero exit status, got:\n{stderr}"
    );
    assert!(
        stderr.contains("exit status: 7"),
        "expected stderr to include 'exit status: 7', got:\n{stderr}"
    );
}

#[test]
fn test_cli_on_update_command_missing_binary_does_not_fail_run() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("hook_missing_binary");
    let state_path = temp_dir.path().join("state.json");
    let history_path = temp_dir.path().join("history.jsonl");

    let mut ip_server = mockito::Server::new();
    let m_ip = ip_server
        .mock("GET", "/ip")
        .with_status(200)
        .with_body("203.0.113.10\n")
        .create();

    let mut cf_server = mockito::Server::new();
    let (m_zone, m_rec, m_patch) = setup_cf_update_mocks(
        &mut cf_server,
        "example.com",
        "home.example.com",
        "198.51.100.1",
    );

    let cfg_path = write_config(
        temp_dir.path(),
        &format!(
            r#"
state_path = "{}"
history_path = "{}"
on_update_command = ["/nonexistent/ddns-hook-xyz"]

[ip_providers]
urls = ["{}/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "home.example.com"
zone = "example.com"
credentials_env = "CF_HOOK_MISSING_TOKEN"
"#,
            state_path.display(),
            history_path.display(),
            ip_server.url()
        ),
    );

    let output = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("CF_HOOK_MISSING_TOKEN", "secret-hook-missing")
        .output()
        .expect("run ddns-monitor with missing hook binary");

    m_ip.assert();
    m_zone.assert();
    m_rec.assert();
    m_patch.assert();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");

    let state_content = fs::read_to_string(&state_path).expect("read state.json");
    assert!(
        state_content.contains("203.0.113.10"),
        "state.json missing updated IP:\n{state_content}"
    );
    assert!(
        stderr.contains("failed to spawn"),
        "expected stderr to log spawn failure, got:\n{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn test_cli_on_update_command_executes_without_shell() {
    use std::os::unix::fs::PermissionsExt;

    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("hook_no_shell");
    let state_path = temp_dir.path().join("state.json");
    let history_path = temp_dir.path().join("history.jsonl");
    let out_path = temp_dir.path().join("arg.txt");
    let script_path = temp_dir.path().join("record_arg.sh");

    fs::write(
        &script_path,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$1\" > \"{}\"\n",
            out_path.display()
        ),
    )
    .expect("write hook script");
    let mut perms = fs::metadata(&script_path)
        .expect("stat hook script")
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod hook script");

    let mut ip_server = mockito::Server::new();
    let m_ip = ip_server
        .mock("GET", "/ip")
        .with_status(200)
        .with_body("203.0.113.10\n")
        .create();

    let mut cf_server = mockito::Server::new();
    let (m_zone, m_rec, m_patch) = setup_cf_update_mocks(
        &mut cf_server,
        "example.com",
        "home.example.com",
        "198.51.100.1",
    );

    let cfg_path = write_config(
        temp_dir.path(),
        &format!(
            r#"
state_path = "{}"
history_path = "{}"
on_update_command = ["{}", "$DDNS_NEW_IP; echo injected"]

[ip_providers]
urls = ["{}/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "home.example.com"
zone = "example.com"
credentials_env = "CF_HOOK_NOSHELL_TOKEN"
"#,
            state_path.display(),
            history_path.display(),
            script_path.display(),
            ip_server.url()
        ),
    );

    let output = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("CF_HOOK_NOSHELL_TOKEN", "secret-hook-noshell")
        .output()
        .expect("run ddns-monitor with direct argv hook");

    m_ip.assert();
    m_zone.assert();
    m_rec.assert();
    m_patch.assert();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");

    let recorded = fs::read_to_string(&out_path).expect("read recorded arg");
    assert_eq!(recorded, "$DDNS_NEW_IP; echo injected\n");
}

#[test]
fn test_cli_on_update_command_skipped_on_partial_failure() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("hook_skipped_partial_fail");
    let state_path = temp_dir.path().join("state.json");
    let history_path = temp_dir.path().join("history.jsonl");
    let marker_path = temp_dir.path().join("hook_marker");

    let mut ip_server = mockito::Server::new();
    let m_ip = ip_server
        .mock("GET", "/ip")
        .with_status(200)
        .with_body("203.0.113.10\n")
        .create();

    let mut cf_server = mockito::Server::new();
    let (m_zone_ok, m_rec_ok, m_patch_ok) = setup_cf_update_mocks(
        &mut cf_server,
        "ok.example.com",
        "ok.example.com",
        "198.51.100.1",
    );
    let m_zone_fail = cf_server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "fail.example.com".into(),
        ))
        .with_status(500)
        .create();

    let cfg_path = write_config(
        temp_dir.path(),
        &format!(
            r#"
state_path = "{}"
history_path = "{}"
on_update_command = ["sh", "-c", 'touch "{}"']

[ip_providers]
urls = ["{}/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "ok.example.com"
zone = "ok.example.com"
credentials_env = "CF_HOOK_PARTIAL_TOKEN"

[[subscribers]]
provider = "cloudflare"
domain = "fail.example.com"
zone = "fail.example.com"
credentials_env = "CF_HOOK_PARTIAL_TOKEN"
"#,
            state_path.display(),
            history_path.display(),
            marker_path.display(),
            ip_server.url()
        ),
    );

    let output = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("CF_HOOK_PARTIAL_TOKEN", "secret-hook-partial")
        .output()
        .expect("run ddns-monitor on partial failure");

    m_ip.assert();
    m_zone_ok.assert();
    m_rec_ok.assert();
    m_patch_ok.assert();
    m_zone_fail.assert();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(
        !marker_path.exists(),
        "on_update_command must not run on PartialFailure"
    );
}

#[test]
fn test_cli_on_update_command_removes_configured_credentials_env() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("hook_strips_cred_env");
    let state_path = temp_dir.path().join("state.json");
    let history_path = temp_dir.path().join("history.jsonl");
    let out_path = temp_dir.path().join("hook_env.txt");

    let mut ip_server = mockito::Server::new();
    let m_ip = ip_server
        .mock("GET", "/ip")
        .with_status(200)
        .with_body("203.0.113.10\n")
        .create();

    let mut cf_server = mockito::Server::new();
    let (m_zone, m_rec, m_patch) = setup_cf_update_mocks(
        &mut cf_server,
        "example.com",
        "home.example.com",
        "198.51.100.1",
    );

    let cfg_path = write_config(
        temp_dir.path(),
        &format!(
            r#"
state_path = "{}"
history_path = "{}"
on_update_command = ["sh", "-c", 'printf "%s\n" "${{CF_API_TOKEN:-UNSET}}" > "{}"']

[ip_providers]
urls = ["{}/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "home.example.com"
zone = "example.com"
credentials_env = "CF_API_TOKEN"
"#,
            state_path.display(),
            history_path.display(),
            out_path.display(),
            ip_server.url()
        ),
    );

    let output = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("CF_API_TOKEN", "secret-canary")
        .output()
        .expect("run ddns-monitor checking env removal");

    m_ip.assert();
    m_zone.assert();
    m_rec.assert();
    m_patch.assert();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");

    let hook_env = fs::read_to_string(&out_path).expect("read hook env output");
    assert_eq!(hook_env, "UNSET\n");
}

#[test]
fn test_cli_on_update_command_reports_multiple_subscriber_count() {
    let bin = env!("CARGO_BIN_EXE_ddns-monitor");
    let temp_dir = TempDirGuard::new("hook_multi_subscribers");
    let state_path = temp_dir.path().join("state.json");
    let history_path = temp_dir.path().join("history.jsonl");
    let out_path = temp_dir.path().join("hook_multi.txt");

    let mut ip_server = mockito::Server::new();
    let m_ip = ip_server
        .mock("GET", "/ip")
        .with_status(200)
        .with_body("203.0.113.10\n")
        .create();

    let mut cf_server = mockito::Server::new();
    let m_z1 = mock_cf_zone(&mut cf_server, "one.example.com", "z1");
    let m_r1 = cf_server
        .mock("GET", "/zones/z1/dns_records")
        .match_query(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("type".into(), "A".into()),
            mockito::Matcher::UrlEncoded("name".into(), "one.example.com".into()),
        ]))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{"success":true,"result":[{"id":"r1","content":"198.51.100.1"}],"errors":[]}"#,
        )
        .create();
    let m_p1 = cf_server
        .mock("PATCH", "/zones/z1/dns_records/r1")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"success":true,"errors":[]}"#)
        .create();

    let m_z2 = mock_cf_zone(&mut cf_server, "two.example.com", "z2");
    let m_r2 = cf_server
        .mock("GET", "/zones/z2/dns_records")
        .match_query(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("type".into(), "A".into()),
            mockito::Matcher::UrlEncoded("name".into(), "two.example.com".into()),
        ]))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{"success":true,"result":[{"id":"r2","content":"198.51.100.2"}],"errors":[]}"#,
        )
        .create();
    let m_p2 = cf_server
        .mock("PATCH", "/zones/z2/dns_records/r2")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"success":true,"errors":[]}"#)
        .create();

    let cfg_path = write_config(
        temp_dir.path(),
        &format!(
            r#"
state_path = "{}"
history_path = "{}"
on_update_command = ["sh", "-c", 'printf "%s\n%s\n" "$DDNS_NEW_IP" "$DDNS_SUBSCRIBER_COUNT" > "{}"']

[ip_providers]
urls = ["{}/ip"]
timeout_secs = 2

[[subscribers]]
provider = "cloudflare"
domain = "one.example.com"
zone = "one.example.com"
credentials_env = "CF_HOOK_MULTI_TOKEN"

[[subscribers]]
provider = "cloudflare"
domain = "two.example.com"
zone = "two.example.com"
credentials_env = "CF_HOOK_MULTI_TOKEN"
"#,
            state_path.display(),
            history_path.display(),
            out_path.display(),
            ip_server.url()
        ),
    );

    let output = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap()])
        .env("RUST_LOG", "info")
        .env("DDNS_CLOUDFLARE_BASE_URL", cf_server.url())
        .env("CF_HOOK_MULTI_TOKEN", "secret-hook-multi")
        .output()
        .expect("run ddns-monitor with two subscribers");

    m_ip.assert();
    m_z1.assert();
    m_r1.assert();
    m_p1.assert();
    m_z2.assert();
    m_r2.assert();
    m_p2.assert();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");

    let hook_out = fs::read_to_string(&out_path).expect("read hook output");
    assert_eq!(hook_out, "203.0.113.10\n2\n");
}
