use ddns_monitor::config::CredentialSource;
use ddns_monitor::domain::errors::{HistoryError, ResolveError, StateError, UpdateError};
use ddns_monitor::domain::models::{HistoryEntry, IpDiscoveryResult, MonitorState};
use ddns_monitor::domain::traits::{DdnsUpdater, HistoryRepository, IpResolver, StateRepository};
use ddns_monitor::plugins::cloudflare::CloudflareUpdater;
use ddns_monitor::service::{IpMonitorService, RunOutcome};
use std::fs;
use std::net::{Ipv4Addr, TcpListener};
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

fn cmd_token(val: &str) -> CredentialSource {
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

fn assert_token_redacted(err: &UpdateError, token: &str) {
    let rendered = err.to_string();
    assert!(
        !rendered.contains(token),
        "token leaked in error output: {rendered}"
    );
}

fn setup_lookup_ok_mocks(
    server: &mut mockito::ServerGuard,
    token: &str,
    current_ip: &str,
) -> (mockito::Mock, mockito::Mock) {
    let auth = format!("Bearer {token}");
    let m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "example.com".into(),
        ))
        .match_header("authorization", auth.as_str())
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"z1"}],"errors":[]}"#)
        .expect(1)
        .create();
    let m_rec = server
        .mock("GET", "/zones/z1/dns_records")
        .match_query(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("type".into(), "A".into()),
            mockito::Matcher::UrlEncoded("name".into(), "example.com".into()),
        ]))
        .match_header("authorization", auth.as_str())
        .with_status(200)
        .with_body(format!(
            r#"{{"success":true,"result":[{{"id":"r1","content":"{current_ip}"}}],"errors":[]}}"#
        ))
        .expect(1)
        .create();
    (m_zone, m_rec)
}

#[test]
fn test_cloudflare_updater_name_and_happy_path_patch() {
    let mut server = mockito::Server::new();
    let m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "roadtotech.me".into(),
        ))
        .match_header("authorization", "Bearer cf-secret-token")
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"zone123"}],"errors":[]}"#)
        .expect(1)
        .create();

    let m_rec = server
        .mock("GET", "/zones/zone123/dns_records")
        .match_query(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("type".into(), "A".into()),
            mockito::Matcher::UrlEncoded("name".into(), "ssh.roadtotech.me".into()),
        ]))
        .match_header("authorization", "Bearer cf-secret-token")
        .with_status(200)
        .with_body(
            r#"{"success":true,"result":[{"id":"rec456","content":"198.51.100.1","proxied":false,"ttl":300}],"errors":[]}"#,
        )
        .expect(1)
        .create();

    let m_patch = server
        .mock("PATCH", "/zones/zone123/dns_records/rec456")
        .match_header("authorization", "Bearer cf-secret-token")
        .match_header("content-type", "application/json")
        .match_body(r#"{"content":"198.51.100.9"}"#)
        .with_status(200)
        .with_body(
            r#"{"success":true,"result":{"id":"rec456","content":"198.51.100.9"},"errors":[]}"#,
        )
        .expect(1)
        .create();

    let updater = CloudflareUpdater::with_base_url(
        "ssh.roadtotech.me",
        " roadtotech.me ",
        cmd_token("cf-secret-token"),
        server.url(),
        Duration::from_secs(2),
    );

    assert_eq!(updater.name(), "cloudflare:ssh.roadtotech.me");
    updater
        .update(Ipv4Addr::new(198, 51, 100, 9))
        .expect("PATCH succeeds");

    m_zone.assert();
    m_rec.assert();
    m_patch.assert();
}

#[test]
fn test_cloudflare_updater_noop_skips_patch() {
    let mut server = mockito::Server::new();
    let m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "roadtotech.me".into(),
        ))
        .match_header("authorization", "Bearer cf-secret-token")
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"zone123"}],"errors":[]}"#)
        .expect(1)
        .create();

    let m_rec = server
        .mock("GET", "/zones/zone123/dns_records")
        .match_query(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("type".into(), "A".into()),
            mockito::Matcher::UrlEncoded("name".into(), "roadtotech.me".into()),
        ]))
        .match_header("authorization", "Bearer cf-secret-token")
        .with_status(200)
        .with_body(
            r#"{"success":true,"result":[{"id":"rec456","content":"198.51.100.9"}],"errors":[]}"#,
        )
        .expect(1)
        .create();

    let m_patch = server
        .mock("PATCH", "/zones/zone123/dns_records/rec456")
        .expect(0)
        .create();

    let updater = CloudflareUpdater::with_base_url(
        "roadtotech.me",
        "roadtotech.me",
        cmd_token("cf-secret-token"),
        server.url(),
        Duration::from_secs(2),
    );

    updater
        .update(Ipv4Addr::new(198, 51, 100, 9))
        .expect("no-op succeeds");
    m_zone.assert();
    m_rec.assert();
    m_patch.assert();
}

#[test]
fn test_cloudflare_check_verifies_without_patching() {
    let mut server = mockito::Server::new();
    let m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "roadtotech.me".into(),
        ))
        .match_header("authorization", "Bearer cf-secret-token")
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"zone123"}],"errors":[]}"#)
        .expect(1)
        .create();

    let m_rec = server
        .mock("GET", "/zones/zone123/dns_records")
        .match_query(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("type".into(), "A".into()),
            mockito::Matcher::UrlEncoded("name".into(), "roadtotech.me".into()),
        ]))
        .match_header("authorization", "Bearer cf-secret-token")
        .with_status(200)
        .with_body(
            r#"{"success":true,"result":[{"id":"rec456","content":"198.51.100.9"}],"errors":[]}"#,
        )
        .expect(1)
        .create();

    let m_patch = server
        .mock("PATCH", "/zones/zone123/dns_records/rec456")
        .expect(0)
        .create();

    let updater = CloudflareUpdater::with_base_url(
        "roadtotech.me",
        "roadtotech.me",
        cmd_token("cf-secret-token"),
        server.url(),
        Duration::from_secs(2),
    );

    updater.check().expect("check succeeds");
    m_zone.assert();
    m_rec.assert();
    m_patch.assert();
}

#[test]
fn test_cloudflare_lazy_credential_command_only_runs_on_check() {
    let marker = TempFileGuard::new("ddns_cf_lazy_check_marker");
    let script = format!("touch '{}' && printf 'lazy-token'", marker.path().display());
    let src = CredentialSource::Command(vec!["sh".to_string(), "-c".to_string(), script]);

    let mut server = mockito::Server::new();
    let (m_zone, m_rec) = setup_lookup_ok_mocks(&mut server, "lazy-token", "1.2.3.4");

    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        src,
        server.url(),
        Duration::from_secs(2),
    );

    assert!(
        !marker.path().exists(),
        "credential command must not execute during construction"
    );

    updater.check().expect("check runs command lazily");
    assert!(
        marker.path().exists(),
        "credential command must execute when check() is called"
    );
    m_zone.assert();
    m_rec.assert();
}

#[test]
fn test_cloudflare_lazy_credential_command_only_runs_on_update() {
    let marker = TempFileGuard::new("ddns_cf_lazy_update_marker");
    let script = format!("touch '{}' && printf 'lazy-token'", marker.path().display());
    let src = CredentialSource::Command(vec!["sh".to_string(), "-c".to_string(), script]);

    let mut server = mockito::Server::new();
    let (m_zone, m_rec) = setup_lookup_ok_mocks(&mut server, "lazy-token", "198.51.100.1");
    let m_patch = server
        .mock("PATCH", "/zones/z1/dns_records/r1")
        .match_header("authorization", "Bearer lazy-token")
        .match_header("content-type", "application/json")
        .match_body(r#"{"content":"198.51.100.9"}"#)
        .with_status(200)
        .with_body(r#"{"success":true,"result":{"id":"r1","content":"198.51.100.9"},"errors":[]}"#)
        .expect(1)
        .create();

    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        src,
        server.url(),
        Duration::from_secs(2),
    );

    assert!(
        !marker.path().exists(),
        "credential command must not execute during construction"
    );

    updater
        .update(Ipv4Addr::new(198, 51, 100, 9))
        .expect("update runs command lazily");
    assert!(
        marker.path().exists(),
        "credential command must execute when update() is called"
    );
    m_zone.assert();
    m_rec.assert();
    m_patch.assert();
}

#[test]
fn test_cloudflare_nochange_service_cycle_skips_credentials_and_http() {
    // Why: on a NoChange cycle, IpMonitorService must short-circuit before calling
    // DdnsUpdater::update(), keeping credential commands and HTTP APIs untouched.
    let marker = TempFileGuard::new("ddns_cf_nochange_marker");
    let script = format!("touch '{}' && printf 'lazy-token'", marker.path().display());
    let src = CredentialSource::Command(vec!["sh".to_string(), "-c".to_string(), script]);

    let mut server = mockito::Server::new();
    let m_get = server.mock("GET", mockito::Matcher::Any).expect(0).create();
    let m_patch = server
        .mock("PATCH", mockito::Matcher::Any)
        .expect(0)
        .create();

    let ip = Ipv4Addr::new(198, 51, 100, 9);
    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        src,
        server.url(),
        Duration::from_secs(2),
    );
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
    m_patch.assert();
}

#[test]
fn test_cloudflare_zone_lookup_auth_errors_redact_token() {
    let token = "cf-auth-secret-never-print";
    for status in [401u16, 403u16] {
        let mut server = mockito::Server::new();
        let m_zone = server
            .mock("GET", "/zones")
            .match_query(mockito::Matcher::UrlEncoded(
                "name".into(),
                "example.com".into(),
            ))
            .match_header("authorization", format!("Bearer {token}").as_str())
            .with_status(status as usize)
            .with_body(r#"{"success":false,"result":[],"errors":[{"code":10000,"message":"Authentication error"}]}"#)
            .expect(1)
            .create();
        let updater = CloudflareUpdater::with_base_url(
            "example.com",
            "example.com",
            cmd_token(token),
            server.url(),
            Duration::from_secs(2),
        );
        let err = updater.update(Ipv4Addr::new(1, 2, 3, 4)).unwrap_err();
        assert!(
            matches!(err, UpdateError::AuthError { .. }),
            "status {status} expected AuthError, got {err:?}"
        );
        assert_token_redacted(&err, token);
        m_zone.assert();
    }
}

#[test]
fn test_cloudflare_zone_lookup_transient_errors_redact_token() {
    let token = "cf-transient-secret-never-print";
    for status in [429u16, 500u16, 503u16] {
        let mut server = mockito::Server::new();
        let m_zone = server
            .mock("GET", "/zones")
            .match_query(mockito::Matcher::UrlEncoded(
                "name".into(),
                "example.com".into(),
            ))
            .match_header("authorization", format!("Bearer {token}").as_str())
            .with_status(status as usize)
            .with_body(r#"{"success":false,"result":[],"errors":[]}"#)
            .expect(1)
            .create();
        let updater = CloudflareUpdater::with_base_url(
            "example.com",
            "example.com",
            cmd_token(token),
            server.url(),
            Duration::from_secs(2),
        );
        let err = updater.update(Ipv4Addr::new(1, 2, 3, 4)).unwrap_err();
        assert!(
            matches!(err, UpdateError::NetworkError { .. }),
            "status {status} expected NetworkError, got {err:?}"
        );
        assert_token_redacted(&err, token);
        m_zone.assert();
    }
}

#[test]
fn test_cloudflare_zone_lookup_client_errors_redact_token() {
    let token = "cf-client-err-secret-never-print";
    for status in [400u16, 404u16] {
        let mut server = mockito::Server::new();
        let m_zone = server
            .mock("GET", "/zones")
            .match_query(mockito::Matcher::UrlEncoded(
                "name".into(),
                "example.com".into(),
            ))
            .match_header("authorization", format!("Bearer {token}").as_str())
            .with_status(status as usize)
            .with_body(
                r#"{"success":false,"result":[],"errors":[{"code":7000,"message":"Bad request"}]}"#,
            )
            .expect(1)
            .create();
        let updater = CloudflareUpdater::with_base_url(
            "example.com",
            "example.com",
            cmd_token(token),
            server.url(),
            Duration::from_secs(2),
        );
        let err = updater.update(Ipv4Addr::new(1, 2, 3, 4)).unwrap_err();
        assert!(
            matches!(err, UpdateError::ProviderRejected { .. }),
            "status {status} expected ProviderRejected, got {err:?}"
        );
        assert_token_redacted(&err, token);
        m_zone.assert();
    }
}

#[test]
fn test_cloudflare_zone_lookup_success_false_rejected_and_redacted() {
    let token = "cf-success-false-secret-never-print";
    let mut server = mockito::Server::new();
    let m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "example.com".into(),
        ))
        .match_header("authorization", format!("Bearer {token}").as_str())
        .with_status(200)
        .with_body(r#"{"success":false,"result":[],"errors":[{"code":9999,"message":"denied"}]}"#)
        .expect(1)
        .create();
    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token(token),
        server.url(),
        Duration::from_secs(2),
    );
    let err = updater.update(Ipv4Addr::new(1, 2, 3, 4)).unwrap_err();
    assert!(
        matches!(err, UpdateError::ProviderRejected { .. }),
        "expected ProviderRejected, got {err:?}"
    );
    assert_token_redacted(&err, token);
    m_zone.assert();
}

#[test]
fn test_cloudflare_zone_lookup_malformed_json_rejected_and_redacted() {
    let token = "cf-malformed-json-secret-never-print";
    let mut server = mockito::Server::new();
    let m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "example.com".into(),
        ))
        .match_header("authorization", format!("Bearer {token}").as_str())
        .with_status(200)
        .with_body(r#"{not valid json"#)
        .expect(1)
        .create();
    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token(token),
        server.url(),
        Duration::from_secs(2),
    );
    let err = updater.update(Ipv4Addr::new(1, 2, 3, 4)).unwrap_err();
    assert!(
        matches!(err, UpdateError::ProviderRejected { .. }),
        "expected ProviderRejected for malformed JSON, got {err:?}"
    );
    assert_token_redacted(&err, token);
    m_zone.assert();
}

#[test]
fn test_cloudflare_transport_error_maps_to_network_error_and_redacts_token() {
    let token = "cf-transport-secret-never-print";
    // Bind and immediately drop a loopback socket so connection attempts fail deterministically
    // without touching external hosts.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let closed_addr = listener.local_addr().expect("read local addr");
    drop(listener);

    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token(token),
        format!("http://{closed_addr}"),
        Duration::from_secs(2),
    );
    let err = updater.check().unwrap_err();
    assert!(
        matches!(err, UpdateError::NetworkError { .. }),
        "expected NetworkError for closed port, got {err:?}"
    );
    assert_token_redacted(&err, token);
}

#[test]
fn test_cloudflare_credential_resolution_failure_maps_to_configuration_error() {
    let token = "cf-cred-fail-secret-never-print";
    let mut server = mockito::Server::new();
    let m_get = server.mock("GET", mockito::Matcher::Any).expect(0).create();
    let m_patch = server
        .mock("PATCH", mockito::Matcher::Any)
        .expect(0)
        .create();

    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        CredentialSource::Command(vec!["sh".into(), "-c".into(), "exit 1".into()]),
        server.url(),
        Duration::from_secs(2),
    );
    let err = updater.check().unwrap_err();
    assert!(
        matches!(err, UpdateError::ConfigurationError { .. }),
        "expected ConfigurationError for failing credential command, got {err:?}"
    );
    assert_token_redacted(&err, token);
    m_get.assert();
    m_patch.assert();
}

#[test]
fn test_cloudflare_patch_auth_error_redacts_token() {
    let token = "cf-patch-auth-secret-never-print";
    let mut server = mockito::Server::new();
    let (m_zone, m_rec) = setup_lookup_ok_mocks(&mut server, token, "198.51.100.1");
    let m_patch = server
        .mock("PATCH", "/zones/z1/dns_records/r1")
        .match_header("authorization", format!("Bearer {token}").as_str())
        .with_status(401)
        .with_body(r#"{"success":false,"result":null,"errors":[{"code":10000,"message":"Authentication error"}]}"#)
        .expect(1)
        .create();

    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token(token),
        server.url(),
        Duration::from_secs(2),
    );
    let err = updater.update(Ipv4Addr::new(198, 51, 100, 9)).unwrap_err();
    assert!(
        matches!(err, UpdateError::AuthError { .. }),
        "expected AuthError for PATCH 401, got {err:?}"
    );
    assert_token_redacted(&err, token);
    m_zone.assert();
    m_rec.assert();
    m_patch.assert();
}

#[test]
fn test_cloudflare_patch_server_error_redacts_token() {
    let token = "cf-patch-500-secret-never-print";
    let mut server = mockito::Server::new();
    let (m_zone, m_rec) = setup_lookup_ok_mocks(&mut server, token, "198.51.100.1");
    let m_patch = server
        .mock("PATCH", "/zones/z1/dns_records/r1")
        .match_header("authorization", format!("Bearer {token}").as_str())
        .with_status(500)
        .with_body(r#"{"success":false,"errors":[]}"#)
        .expect(1)
        .create();

    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token(token),
        server.url(),
        Duration::from_secs(2),
    );
    let err = updater.update(Ipv4Addr::new(198, 51, 100, 9)).unwrap_err();
    assert!(
        matches!(err, UpdateError::NetworkError { .. }),
        "expected NetworkError for PATCH 500, got {err:?}"
    );
    assert_token_redacted(&err, token);
    m_zone.assert();
    m_rec.assert();
    m_patch.assert();
}

#[test]
fn test_cloudflare_patch_client_error_redacts_token() {
    let token = "cf-patch-400-secret-never-print";
    let mut server = mockito::Server::new();
    let (m_zone, m_rec) = setup_lookup_ok_mocks(&mut server, token, "198.51.100.1");
    let m_patch = server
        .mock("PATCH", "/zones/z1/dns_records/r1")
        .match_header("authorization", format!("Bearer {token}").as_str())
        .with_status(400)
        .with_body(
            r#"{"success":false,"errors":[{"code":9000,"message":"Invalid record content"}]}"#,
        )
        .expect(1)
        .create();

    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token(token),
        server.url(),
        Duration::from_secs(2),
    );
    let err = updater.update(Ipv4Addr::new(198, 51, 100, 9)).unwrap_err();
    assert!(
        matches!(err, UpdateError::ProviderRejected { .. }),
        "expected ProviderRejected for PATCH 400, got {err:?}"
    );
    assert_token_redacted(&err, token);
    m_zone.assert();
    m_rec.assert();
    m_patch.assert();
}

#[test]
fn test_cloudflare_patch_success_false_rejected_and_redacted() {
    let token = "cf-patch-success-false-secret-never-print";
    let mut server = mockito::Server::new();
    let (m_zone, m_rec) = setup_lookup_ok_mocks(&mut server, token, "198.51.100.1");
    let m_patch = server
        .mock("PATCH", "/zones/z1/dns_records/r1")
        .match_header("authorization", format!("Bearer {token}").as_str())
        .with_status(200)
        .with_body(r#"{"success":false,"errors":[{"code":81058,"message":"Identical record"}]}"#)
        .expect(1)
        .create();

    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token(token),
        server.url(),
        Duration::from_secs(2),
    );
    let err = updater.update(Ipv4Addr::new(198, 51, 100, 9)).unwrap_err();
    assert!(
        matches!(err, UpdateError::ProviderRejected { .. }),
        "expected ProviderRejected for PATCH success=false, got {err:?}"
    );
    assert_token_redacted(&err, token);
    m_zone.assert();
    m_rec.assert();
    m_patch.assert();
}

#[test]
fn test_cloudflare_patch_malformed_json_rejected_and_redacted() {
    let token = "cf-patch-bad-json-secret-never-print";
    let mut server = mockito::Server::new();
    let (m_zone, m_rec) = setup_lookup_ok_mocks(&mut server, token, "198.51.100.1");
    let m_patch = server
        .mock("PATCH", "/zones/z1/dns_records/r1")
        .match_header("authorization", format!("Bearer {token}").as_str())
        .with_status(200)
        .with_body(r#"{invalid json"#)
        .expect(1)
        .create();

    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token(token),
        server.url(),
        Duration::from_secs(2),
    );
    let err = updater.update(Ipv4Addr::new(198, 51, 100, 9)).unwrap_err();
    assert!(
        matches!(err, UpdateError::ProviderRejected { .. }),
        "expected ProviderRejected for PATCH invalid JSON, got {err:?}"
    );
    assert_token_redacted(&err, token);
    m_zone.assert();
    m_rec.assert();
    m_patch.assert();
}

#[test]
fn test_cloudflare_zone_cardinality_zero_returns_configuration_error() {
    let mut server = mockito::Server::new();
    let m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "example.com".into(),
        ))
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_body(r#"{"success":true,"result":[],"errors":[]}"#)
        .expect(1)
        .create();
    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token("tok"),
        server.url(),
        Duration::from_secs(2),
    );
    match updater.check().unwrap_err() {
        UpdateError::ConfigurationError { details, .. } => {
            assert!(
                details.contains("found 0"),
                "expected 'found 0' in details, got: {details}"
            );
        }
        other => panic!("expected ConfigurationError for 0 zones, got: {other:?}"),
    }
    m_zone.assert();
}

#[test]
fn test_cloudflare_zone_cardinality_multiple_returns_configuration_error() {
    let mut server = mockito::Server::new();
    let m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "example.com".into(),
        ))
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"a"},{"id":"b"}],"errors":[]}"#)
        .expect(1)
        .create();
    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token("tok"),
        server.url(),
        Duration::from_secs(2),
    );
    match updater.check().unwrap_err() {
        UpdateError::ConfigurationError { details, .. } => {
            assert!(
                details.contains("found 2"),
                "expected 'found 2' in details, got: {details}"
            );
        }
        other => panic!("expected ConfigurationError for 2 zones, got: {other:?}"),
    }
    m_zone.assert();
}

#[test]
fn test_cloudflare_record_cardinality_zero_returns_configuration_error() {
    let mut server = mockito::Server::new();
    let m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "example.com".into(),
        ))
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"z1"}],"errors":[]}"#)
        .expect(1)
        .create();
    let m_rec = server
        .mock("GET", "/zones/z1/dns_records")
        .match_query(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("type".into(), "A".into()),
            mockito::Matcher::UrlEncoded("name".into(), "example.com".into()),
        ]))
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_body(r#"{"success":true,"result":[],"errors":[]}"#)
        .expect(1)
        .create();
    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token("tok"),
        server.url(),
        Duration::from_secs(2),
    );
    match updater.check().unwrap_err() {
        UpdateError::ConfigurationError { details, .. } => {
            assert!(
                details.contains("found 0"),
                "expected 'found 0' in details, got: {details}"
            );
        }
        other => panic!("expected ConfigurationError for 0 A records, got: {other:?}"),
    }
    m_zone.assert();
    m_rec.assert();
}

#[test]
fn test_cloudflare_record_cardinality_multiple_returns_configuration_error() {
    let mut server = mockito::Server::new();
    let m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "example.com".into(),
        ))
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"z1"}],"errors":[]}"#)
        .expect(1)
        .create();
    let m_rec = server
        .mock("GET", "/zones/z1/dns_records")
        .match_query(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("type".into(), "A".into()),
            mockito::Matcher::UrlEncoded("name".into(), "example.com".into()),
        ]))
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_body(
            r#"{"success":true,"result":[{"id":"r1","content":"1.1.1.1"},{"id":"r2","content":"2.2.2.2"}],"errors":[]}"#,
        )
        .expect(1)
        .create();
    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token("tok"),
        server.url(),
        Duration::from_secs(2),
    );
    match updater.check().unwrap_err() {
        UpdateError::ConfigurationError { details, .. } => {
            assert!(
                details.contains("found 2"),
                "expected 'found 2' in details, got: {details}"
            );
        }
        other => panic!("expected ConfigurationError for 2 A records, got: {other:?}"),
    }
    m_zone.assert();
    m_rec.assert();
}

#[test]
fn test_cloudflare_zone_lookup_null_result_preserves_errors() {
    let mut server = mockito::Server::new();
    let m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "example.com".into(),
        ))
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_body(
            r#"{"success":false,"result":null,"errors":[{"code":7003,"message":"Could not route to zone"}]}"#,
        )
        .expect(1)
        .create();
    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token("tok"),
        server.url(),
        Duration::from_secs(2),
    );
    match updater.check().unwrap_err() {
        UpdateError::ProviderRejected { message, .. } => {
            assert!(
                message.contains("Could not route to zone") && message.contains("7003"),
                "expected error message and code 7003, got: {message}"
            );
        }
        other => panic!("Expected ProviderRejected for null zone result, got: {other:?}"),
    }
    m_zone.assert();
}

#[test]
fn test_cloudflare_record_lookup_null_result_preserves_errors() {
    let mut server = mockito::Server::new();
    let m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::UrlEncoded(
            "name".into(),
            "example.com".into(),
        ))
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"z1"}],"errors":[]}"#)
        .expect(1)
        .create();
    let m_rec = server
        .mock("GET", "/zones/z1/dns_records")
        .match_query(mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("type".into(), "A".into()),
            mockito::Matcher::UrlEncoded("name".into(), "example.com".into()),
        ]))
        .match_header("authorization", "Bearer tok")
        .with_status(200)
        .with_body(
            r#"{"success":false,"result":null,"errors":[{"code":81044,"message":"Record lookup failed"}]}"#,
        )
        .expect(1)
        .create();
    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token("tok"),
        server.url(),
        Duration::from_secs(2),
    );
    match updater.check().unwrap_err() {
        UpdateError::ProviderRejected { message, .. } => {
            assert!(
                message.contains("Record lookup failed") && message.contains("81044"),
                "expected error message and code 81044, got: {message}"
            );
        }
        other => panic!("Expected ProviderRejected for null record result, got: {other:?}"),
    }
    m_zone.assert();
    m_rec.assert();
}

#[test]
fn test_cloudflare_zone_lookup_success_true_null_or_omitted_result_rejected() {
    // Why: a malformed 200 envelope with success=true but null/missing `result` is a
    // provider protocol violation (ProviderRejected), not a "0 zones found" config error.
    let cases = [
        (
            "null_result",
            r#"{"success":true,"result":null,"errors":[]}"#,
        ),
        ("omitted_result", r#"{"success":true,"errors":[]}"#),
    ];

    for (label, body) in cases {
        let mut server = mockito::Server::new();
        let m_zone = server
            .mock("GET", "/zones")
            .match_query(mockito::Matcher::UrlEncoded(
                "name".into(),
                "example.com".into(),
            ))
            .match_header("authorization", "Bearer tok")
            .with_status(200)
            .with_body(body)
            .expect(1)
            .create();
        let updater = CloudflareUpdater::with_base_url(
            "example.com",
            "example.com",
            cmd_token("tok"),
            server.url(),
            Duration::from_secs(2),
        );
        match updater.check() {
            Err(UpdateError::ProviderRejected { message, .. }) => {
                assert!(
                    message.contains("missing or null") && !message.contains("invalid JSON"),
                    "zone lookup {label} expected missing/null result rejection, got: {message}"
                );
            }
            other => panic!("zone lookup {label} expected ProviderRejected, got: {other:?}"),
        }
        m_zone.assert();
    }
}

#[test]
fn test_cloudflare_record_lookup_success_true_null_or_omitted_result_rejected() {
    // Why: a malformed 200 envelope with success=true but null/missing `result` is a
    // provider protocol violation (ProviderRejected), not a "0 records found" config error.
    let cases = [
        (
            "null_result",
            r#"{"success":true,"result":null,"errors":[]}"#,
        ),
        ("omitted_result", r#"{"success":true,"errors":[]}"#),
    ];

    for (label, body) in cases {
        let mut server = mockito::Server::new();
        let m_zone = server
            .mock("GET", "/zones")
            .match_query(mockito::Matcher::UrlEncoded(
                "name".into(),
                "example.com".into(),
            ))
            .match_header("authorization", "Bearer tok")
            .with_status(200)
            .with_body(r#"{"success":true,"result":[{"id":"z1"}],"errors":[]}"#)
            .expect(1)
            .create();
        let m_rec = server
            .mock("GET", "/zones/z1/dns_records")
            .match_query(mockito::Matcher::AllOf(vec![
                mockito::Matcher::UrlEncoded("type".into(), "A".into()),
                mockito::Matcher::UrlEncoded("name".into(), "example.com".into()),
            ]))
            .match_header("authorization", "Bearer tok")
            .with_status(200)
            .with_body(body)
            .expect(1)
            .create();
        let updater = CloudflareUpdater::with_base_url(
            "example.com",
            "example.com",
            cmd_token("tok"),
            server.url(),
            Duration::from_secs(2),
        );
        match updater.check() {
            Err(UpdateError::ProviderRejected { message, .. }) => {
                assert!(
                    message.contains("missing or null") && !message.contains("invalid JSON"),
                    "record lookup {label} expected missing/null result rejection, got: {message}"
                );
            }
            other => panic!("record lookup {label} expected ProviderRejected, got: {other:?}"),
        }
        m_zone.assert();
        m_rec.assert();
    }
}

#[test]
fn test_cloudflare_rejects_unsafe_zone_ids_before_record_lookup() {
    // Why: zone IDs returned by the API are interpolated directly into subsequent URL
    // paths; enforce an allowlist before issuing the record lookup request.
    let unsafe_zone_ids = [
        "",
        "   ",
        ".",
        "z1/other",
        "../zones",
        "z1?foo=bar",
        "z1#frag",
        "z1 bad",
        "z1\\bad",
        "z1\nbad",
        "z1%2fx",
        "z1;x",
    ];
    for zone_id in unsafe_zone_ids {
        let mut server = mockito::Server::new();
        let body = serde_json::json!({
            "success": true,
            "result": [{ "id": zone_id }],
            "errors": []
        })
        .to_string();
        let m_zones = server
            .mock("GET", "/zones")
            .match_query(mockito::Matcher::UrlEncoded(
                "name".into(),
                "example.com".into(),
            ))
            .match_header("authorization", "Bearer tok")
            .with_status(200)
            .with_body(body)
            .expect(1)
            .create();
        let m_other = server
            .mock("GET", mockito::Matcher::Regex(r"^/zones/".to_string()))
            .expect(0)
            .create();

        let updater = CloudflareUpdater::with_base_url(
            "example.com",
            "example.com",
            cmd_token("tok"),
            server.url(),
            Duration::from_secs(2),
        );
        match updater.check() {
            Err(UpdateError::ProviderRejected { message, .. }) => {
                let lower = message.to_lowercase();
                let has_id_word = lower
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|w| w == "id");
                // Why: check whole word `id` because `"invalid"` itself contains substring `"id"`.
                assert!(
                    lower.contains("invalid") && has_id_word,
                    "zone_id {zone_id:?} expected message containing 'invalid' and word 'id', got: {message}"
                );
            }
            other => panic!("zone_id {zone_id:?} expected ProviderRejected, got: {other:?}"),
        }
        m_zones.assert();
        m_other.assert();
    }
}

#[test]
fn test_cloudflare_rejects_unsafe_record_ids_before_patch() {
    // Why: record IDs returned by the API are interpolated directly into PATCH URL paths;
    // enforce an allowlist before issuing any PATCH request (Matcher::Any catches traversal
    // like `../rec` that would escape `/zones/z1/dns_records`).
    let unsafe_record_ids = [
        "", "   ", ".", "r1/extra", "../rec", "r1?x=1", "r1#h", "r1 x", "r1\\x", "r1\nbad",
        "r1%2fx", "r1;x",
    ];
    for record_id in unsafe_record_ids {
        let mut server = mockito::Server::new();
        let m_zones = server
            .mock("GET", "/zones")
            .match_query(mockito::Matcher::UrlEncoded(
                "name".into(),
                "example.com".into(),
            ))
            .match_header("authorization", "Bearer tok")
            .with_status(200)
            .with_body(r#"{"success":true,"result":[{"id":"z1"}],"errors":[]}"#)
            .expect(1)
            .create();
        let rec_body = serde_json::json!({
            "success": true,
            "result": [{ "id": record_id, "content": "198.51.100.1" }],
            "errors": []
        })
        .to_string();
        let m_recs = server
            .mock("GET", "/zones/z1/dns_records")
            .match_query(mockito::Matcher::AllOf(vec![
                mockito::Matcher::UrlEncoded("type".into(), "A".into()),
                mockito::Matcher::UrlEncoded("name".into(), "example.com".into()),
            ]))
            .match_header("authorization", "Bearer tok")
            .with_status(200)
            .with_body(rec_body)
            .expect(1)
            .create();
        let m_patch = server
            .mock("PATCH", mockito::Matcher::Any)
            .expect(0)
            .create();

        let updater = CloudflareUpdater::with_base_url(
            "example.com",
            "example.com",
            cmd_token("tok"),
            server.url(),
            Duration::from_secs(2),
        );
        match updater.update(Ipv4Addr::new(198, 51, 100, 9)) {
            Err(UpdateError::ProviderRejected { message, .. }) => {
                let lower = message.to_lowercase();
                let has_id_word = lower
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|w| w == "id");
                // Why: check whole word `id` because `"invalid"` itself contains substring `"id"`.
                assert!(
                    lower.contains("invalid") && has_id_word,
                    "record_id {record_id:?} expected message containing 'invalid' and word 'id', got: {message}"
                );
            }
            other => panic!("record_id {record_id:?} expected ProviderRejected, got: {other:?}"),
        }
        m_zones.assert();
        m_recs.assert();
        m_patch.assert();
    }
}

#[test]
fn test_cloudflare_non_ascii_token_returns_configuration_error_without_leak() {
    // Why: CloudflareUpdater::lookup() rejects non-ASCII tokens with ConfigurationError
    // before calling ureq, preventing ureq 3's Error::Protocol("authorization header is
    // not a string") from falling through to retryable NetworkError (exit 75), without
    // leaking the token.
    let mut server = mockito::Server::new();
    let m_zones = server.mock("GET", "/zones").expect(0).create();

    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token("secret-\u{00e9}-never-leak"),
        server.url(),
        Duration::from_secs(2),
    );
    match updater.check() {
        Err(UpdateError::ConfigurationError { details, .. }) => {
            assert!(
                details.contains("ASCII") && !details.contains("never-leak"),
                "expected ASCII error without leaking token, got: {details}"
            );
        }
        other => panic!("expected ConfigurationError for non-ASCII token, got: {other:?}"),
    }
    m_zones.assert();
}

#[test]
fn test_cloudflare_non_transport_ureq_error_maps_to_configuration_error() {
    // Why: invalid URI / request-building errors are non-retryable configuration bugs
    // (exit 1), not transient network failures (exit 75).
    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        cmd_token("tok"),
        "http://[::1",
        Duration::from_secs(2),
    );
    let err = updater.check().unwrap_err();
    assert!(
        matches!(err, UpdateError::ConfigurationError { .. }),
        "expected ConfigurationError for malformed base URL, got: {err:?}"
    );
}

#[test]
fn test_cloudflare_decoupled_credential_command_timeout() {
    // Why: the command sleep (1s) exceeds the HTTP request timeout (400ms), proving
    // credential command resolution does not reuse the HTTP timeout (it does not assert
    // the exact 15s default).
    let mut server = mockito::Server::new();
    let (m_zone, m_rec) = setup_lookup_ok_mocks(&mut server, "decoupled-tok", "1.2.3.4");

    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        CredentialSource::Command(vec![
            "sh".into(),
            "-c".into(),
            "sleep 1 && printf 'decoupled-tok'".into(),
        ]),
        server.url(),
        Duration::from_millis(400),
    );
    updater
        .check()
        .expect("decoupled credential command timeout should succeed");
    m_zone.assert();
    m_rec.assert();
}
