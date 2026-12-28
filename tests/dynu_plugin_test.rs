use ddns_monitor::config::CredentialSource;
use ddns_monitor::domain::errors::{HistoryError, ResolveError, StateError, UpdateError};
use ddns_monitor::domain::models::{HistoryEntry, IpDiscoveryResult, MonitorState};
use ddns_monitor::domain::traits::{DdnsUpdater, HistoryRepository, IpResolver, StateRepository};
use ddns_monitor::plugins::dynu::DynuUpdater;
use ddns_monitor::service::{IpMonitorService, RunOutcome};
use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

// Why: guarantees marker files created by lazy-credential shell commands are cleaned up
// even when assertions panic mid-test, and avoids collisions across parallel test threads.
struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "{}_{}_{}_{}",
            prefix,
            std::process::id(),
            seq,
            nanos
        ));
        let _ = fs::remove_file(&path);
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn cmd_password(val: &str) -> CredentialSource {
    CredentialSource::Command(vec!["printf".into(), "%s".into(), val.into()])
}

struct FakeResolver {
    ip: Ipv4Addr,
}

impl IpResolver for FakeResolver {
    fn resolve(&self, _last_index: Option<usize>) -> Result<IpDiscoveryResult, ResolveError> {
        Ok(IpDiscoveryResult {
            ip: self.ip,
            provider: "fake-resolver".to_string(),
            provider_index: 0,
        })
    }
}

struct FakeStateRepo {
    state: Mutex<MonitorState>,
}

impl FakeStateRepo {
    fn with_last_ip(ip: Ipv4Addr) -> Self {
        Self {
            state: Mutex::new(MonitorState {
                last_provider_index: Some(0),
                last_ip: Some(ip),
            }),
        }
    }
}

impl StateRepository for FakeStateRepo {
    fn load(&self) -> Result<MonitorState, StateError> {
        Ok(self.state.lock().unwrap().clone())
    }

    fn save(&self, state: &MonitorState) -> Result<(), StateError> {
        *self.state.lock().unwrap() = state.clone();
        Ok(())
    }
}

struct FakeHistoryRepo;

impl HistoryRepository for FakeHistoryRepo {
    fn append(&self, _entry: &HistoryEntry) -> Result<(), HistoryError> {
        Ok(())
    }
}

#[test]
fn test_dynu_updater_good_response() {
    let mut server = mockito::Server::new();
    let _m = server
        .mock("GET", "/nic/update")
        .match_query(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("hostname".into(), "test.example.com".into()),
            mockito::Matcher::UrlEncoded("myip".into(), "198.51.100.5".into()),
            mockito::Matcher::UrlEncoded("password".into(), "secret_pass".into()),
        ]))
        .with_status(200)
        .with_body("good 198.51.100.5\n")
        .create();

    let endpoint = format!("{}/nic/update", server.url());
    let updater = DynuUpdater::with_endpoint(
        "test.example.com",
        cmd_password("secret_pass"),
        endpoint,
        Duration::from_secs(2),
    );

    let res = updater.update(Ipv4Addr::new(198, 51, 100, 5));
    assert!(res.is_ok());
}

#[test]
fn test_dynu_updater_nochg_response() {
    let mut server = mockito::Server::new();
    let _m = server
        .mock("GET", "/nic/update")
        .match_query(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("hostname".into(), "test.example.com".into()),
            mockito::Matcher::UrlEncoded("myip".into(), "198.51.100.5".into()),
            mockito::Matcher::UrlEncoded("password".into(), "secret_pass".into()),
        ]))
        .with_status(200)
        .with_body("nochg 198.51.100.5\n")
        .create();

    let endpoint = format!("{}/nic/update", server.url());
    let updater = DynuUpdater::with_endpoint(
        "test.example.com",
        cmd_password("secret_pass"),
        endpoint,
        Duration::from_secs(2),
    );

    let res = updater.update(Ipv4Addr::new(198, 51, 100, 5));
    assert!(res.is_ok());
}

#[test]
fn test_dynu_updater_badauth_response() {
    let mut server = mockito::Server::new();
    let _m = server
        .mock("GET", "/nic/update")
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_body("badauth\n")
        .create();

    let endpoint = format!("{}/nic/update", server.url());
    let updater = DynuUpdater::with_endpoint(
        "test.example.com",
        cmd_password("wrong_pass"),
        endpoint,
        Duration::from_secs(2),
    );

    let res = updater.update(Ipv4Addr::new(198, 51, 100, 5));
    assert!(res.is_err());
    let err = res.unwrap_err();
    assert!(err.to_string().contains("Authentication failed"));
}

#[test]
fn test_dynu_updater_server_error() {
    let mut server = mockito::Server::new();
    let _m = server
        .mock("GET", "/nic/update")
        .match_query(mockito::Matcher::Any)
        .with_status(500)
        .with_body("Internal Server Error")
        .create();

    let endpoint = format!("{}/nic/update", server.url());
    let updater = DynuUpdater::with_endpoint(
        "test.example.com",
        cmd_password("pass"),
        endpoint,
        Duration::from_secs(2),
    );

    let res = updater.update(Ipv4Addr::new(198, 51, 100, 5));
    assert!(res.is_err());
}

#[test]
fn test_dynu_lazy_credential_command_only_runs_on_update() {
    // Why: credential commands may be slow or touch external secret stores, so
    // constructing DynuUpdater must defer resolution until update() is called.
    let marker = TempFileGuard::new("ddns_dynu_lazy_update_marker");
    let script = format!("touch '{}' && printf 'lazy-pass'", marker.path().display());
    let src = CredentialSource::Command(vec!["sh".to_string(), "-c".to_string(), script]);

    let mut server = mockito::Server::new();
    let m = server
        .mock("GET", "/nic/update")
        .match_query(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("hostname".into(), "test.example.com".into()),
            mockito::Matcher::UrlEncoded("myip".into(), "198.51.100.5".into()),
            mockito::Matcher::UrlEncoded("password".into(), "lazy-pass".into()),
        ]))
        .with_status(200)
        .with_body("good 198.51.100.5\n")
        .expect(1)
        .create();

    let endpoint = format!("{}/nic/update", server.url());
    let updater =
        DynuUpdater::with_endpoint("test.example.com", src, endpoint, Duration::from_secs(2));

    assert!(
        !marker.path().exists(),
        "credential command must not execute during construction"
    );

    updater
        .update(Ipv4Addr::new(198, 51, 100, 5))
        .expect("update runs command lazily");
    assert!(
        marker.path().exists(),
        "credential command must execute when update() is called"
    );
    m.assert();
}

#[test]
fn test_dynu_nochange_service_cycle_skips_credentials_and_http() {
    // Why: on a NoChange cycle, IpMonitorService must short-circuit before calling
    // DdnsUpdater::update(), keeping credential commands and HTTP APIs untouched.
    let marker = TempFileGuard::new("ddns_dynu_nochange_marker");
    let script = format!("touch '{}' && printf 'lazy-pass'", marker.path().display());
    let src = CredentialSource::Command(vec!["sh".to_string(), "-c".to_string(), script]);

    let mut server = mockito::Server::new();
    let m_get = server.mock("GET", mockito::Matcher::Any).expect(0).create();

    let ip = Ipv4Addr::new(198, 51, 100, 5);
    let endpoint = format!("{}/nic/update", server.url());
    let updater =
        DynuUpdater::with_endpoint("test.example.com", src, endpoint, Duration::from_secs(2));
    let service = IpMonitorService::new(
        Box::new(FakeResolver { ip }),
        Box::new(FakeStateRepo::with_last_ip(ip)),
        Box::new(FakeHistoryRepo),
        vec![Box::new(updater)],
    );

    let outcome = service.run().expect("NoChange cycle succeeds");
    assert_eq!(outcome, RunOutcome::NoChange { ip });
    assert!(
        !marker.path().exists(),
        "credential command must not execute during NoChange cycle"
    );
    m_get.assert();
}

#[test]
fn test_dynu_credential_resolution_failure_maps_to_configuration_error_without_leak() {
    let canary = "dynu-cred-fail-secret-never-print";
    let mut server = mockito::Server::new();
    let m_get = server.mock("GET", mockito::Matcher::Any).expect(0).create();

    let endpoint = format!("{}/nic/update", server.url());
    let updater = DynuUpdater::with_endpoint(
        "test.example.com",
        CredentialSource::Command(vec![
            "sh".into(),
            "-c".into(),
            format!("printf '%s' '{canary}'; exit 1"),
        ]),
        endpoint,
        Duration::from_secs(2),
    );

    let err = updater.update(Ipv4Addr::new(198, 51, 100, 5)).unwrap_err();
    assert!(
        matches!(
            &err,
            UpdateError::ConfigurationError { provider, .. } if provider == "dynu:test.example.com"
        ),
        "expected ConfigurationError for provider 'dynu:test.example.com', got {err:?}"
    );
    let rendered = err.to_string();
    assert!(
        !rendered.contains(canary),
        "credential canary leaked in error output: {rendered}"
    );
    let debug = format!("{err:?}");
    assert!(
        !debug.contains(canary),
        "credential canary leaked in debug output: {debug}"
    );
    m_get.assert();
}

#[test]
fn test_dynu_bad_uri_maps_to_configuration_error_without_secret_leak() {
    let canary = "dynu-bad-uri-secret-canary";
    let updater = DynuUpdater::with_endpoint(
        "test.example.com",
        cmd_password(canary),
        "not-a-valid-uri",
        Duration::from_secs(2),
    );

    let err = updater.update(Ipv4Addr::new(198, 51, 100, 5)).unwrap_err();
    assert!(
        matches!(
            &err,
            UpdateError::ConfigurationError { provider, .. } if provider == "dynu:test.example.com"
        ),
        "expected ConfigurationError for provider 'dynu:test.example.com', got {err:?}"
    );
    let rendered = err.to_string();
    assert!(
        !rendered.contains(canary),
        "credential canary leaked in error output: {rendered}"
    );
    let debug = format!("{err:?}");
    assert!(
        !debug.contains(canary),
        "credential canary leaked in debug output: {debug}"
    );
}
