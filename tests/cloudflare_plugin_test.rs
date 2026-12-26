use ddns_monitor::config::CredentialSource;
use ddns_monitor::domain::errors::UpdateError;
use ddns_monitor::domain::traits::DdnsUpdater;
use ddns_monitor::plugins::cloudflare::CloudflareUpdater;
use std::fs;
use std::net::Ipv4Addr;
use std::time::Duration;

fn env_token(val: &str) -> CredentialSource {
    let var = format!(
        "DDNS_CF_TEST_TOKEN_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    unsafe {
        std::env::set_var(&var, val);
    }
    CredentialSource::Env(var)
}

fn cmd_token(val: &str) -> CredentialSource {
    CredentialSource::Command(vec!["printf".into(), "%s".into(), val.into()])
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
        env_token("cf-secret-token"),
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
    let _m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"zone123"}],"errors":[]}"#)
        .create();

    let _m_rec = server
        .mock("GET", "/zones/zone123/dns_records")
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_body(
            r#"{"success":true,"result":[{"id":"rec456","content":"198.51.100.9"}],"errors":[]}"#,
        )
        .create();

    let m_patch = server
        .mock("PATCH", "/zones/zone123/dns_records/rec456")
        .expect(0)
        .create();

    let updater = CloudflareUpdater::with_base_url(
        "roadtotech.me",
        "roadtotech.me",
        env_token("cf-secret-token"),
        server.url(),
        Duration::from_secs(2),
    );

    updater
        .update(Ipv4Addr::new(198, 51, 100, 9))
        .expect("no-op succeeds");
    m_patch.assert();
}

#[test]
fn test_cloudflare_check_verifies_without_patching() {
    let mut server = mockito::Server::new();
    let m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"zone123"}],"errors":[]}"#)
        .expect(1)
        .create();

    let m_rec = server
        .mock("GET", "/zones/zone123/dns_records")
        .match_query(mockito::Matcher::Any)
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
        env_token("cf-secret-token"),
        server.url(),
        Duration::from_secs(2),
    );

    updater.check().expect("check succeeds");
    m_zone.assert();
    m_rec.assert();
    m_patch.assert();
}

#[test]
fn test_cloudflare_lazy_credential_command_only_runs_on_update_or_check() {
    let marker = std::env::temp_dir().join(format!(
        "ddns_cf_lazy_marker_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_file(&marker);

    let script = format!("touch '{}' && printf 'lazy-token'", marker.display());
    let src = CredentialSource::Command(vec!["sh".to_string(), "-c".to_string(), script]);

    let mut server = mockito::Server::new();
    let _m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::Any)
        .match_header("authorization", "Bearer lazy-token")
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"z1"}],"errors":[]}"#)
        .create();
    let _m_rec = server
        .mock("GET", "/zones/z1/dns_records")
        .match_query(mockito::Matcher::Any)
        .match_header("authorization", "Bearer lazy-token")
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"r1","content":"1.2.3.4"}],"errors":[]}"#)
        .create();

    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        src,
        server.url(),
        Duration::from_secs(2),
    );

    assert!(
        !marker.exists(),
        "credential command must not execute during construction"
    );

    updater.check().expect("check runs command lazily");
    assert!(
        marker.exists(),
        "credential command must execute when check() is called"
    );

    let _ = fs::remove_file(marker);
}

#[test]
fn test_cloudflare_error_mappings() {
    let mut server = mockito::Server::new();

    for status in [401u16, 403u16] {
        let _m = server
            .mock("GET", "/zones")
            .match_query(mockito::Matcher::Any)
            .with_status(status as usize)
            .with_body(r#"{"success":false,"result":[],"errors":[{"code":10000,"message":"Authentication error"}]}"#)
            .create();
        let updater = CloudflareUpdater::with_base_url(
            "example.com",
            "example.com",
            env_token("bad-token-never-print"),
            server.url(),
            Duration::from_secs(2),
        );
        let err = updater.update(Ipv4Addr::new(1, 2, 3, 4)).unwrap_err();
        assert!(
            matches!(err, UpdateError::AuthError { .. }),
            "got {:?}",
            err
        );
        assert!(!err.to_string().contains("bad-token-never-print"));
    }

    for status in [429u16, 500u16] {
        let _m = server
            .mock("GET", "/zones")
            .match_query(mockito::Matcher::Any)
            .with_status(status as usize)
            .with_body(r#"{"success":false,"result":[],"errors":[]}"#)
            .create();
        let updater = CloudflareUpdater::with_base_url(
            "example.com",
            "example.com",
            env_token("tok"),
            server.url(),
            Duration::from_secs(2),
        );
        let err = updater.update(Ipv4Addr::new(1, 2, 3, 4)).unwrap_err();
        assert!(
            matches!(err, UpdateError::NetworkError { .. }),
            "status {} got {:?}",
            status,
            err
        );
    }

    // success: false on HTTP 200 -> ProviderRejected
    let _m = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_body(r#"{"success":false,"result":[],"errors":[{"code":9999,"message":"denied"}]}"#)
        .create();
    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        env_token("tok"),
        server.url(),
        Duration::from_secs(2),
    );
    let err = updater.update(Ipv4Addr::new(1, 2, 3, 4)).unwrap_err();
    assert!(
        matches!(err, UpdateError::ProviderRejected { .. }),
        "got {:?}",
        err
    );
}

#[test]
fn test_cloudflare_zone_and_record_cardinality_errors() {
    let mut server = mockito::Server::new();

    // 0 zones
    let _m = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_body(r#"{"success":true,"result":[],"errors":[]}"#)
        .create();
    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        env_token("tok"),
        server.url(),
        Duration::from_secs(2),
    );
    assert!(matches!(
        updater.check().unwrap_err(),
        UpdateError::ConfigurationError { .. }
    ));

    // 2 zones
    let _m = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"a"},{"id":"b"}],"errors":[]}"#)
        .create();
    assert!(matches!(
        updater.check().unwrap_err(),
        UpdateError::ConfigurationError { .. }
    ));

    // 1 zone, 0 A records
    let _m_z = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"z1"}],"errors":[]}"#)
        .create();
    let _m_r0 = server
        .mock("GET", "/zones/z1/dns_records")
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_body(r#"{"success":true,"result":[],"errors":[]}"#)
        .create();
    assert!(matches!(
        updater.check().unwrap_err(),
        UpdateError::ConfigurationError { .. }
    ));

    // 1 zone, 2 A records
    let _m_r2 = server
        .mock("GET", "/zones/z1/dns_records")
        .match_query(mockito::Matcher::Any)
        .with_status(200)
        .with_body(
            r#"{"success":true,"result":[{"id":"r1","content":"1.1.1.1"},{"id":"r2","content":"2.2.2.2"}],"errors":[]}"#,
        )
        .create();
    assert!(matches!(
        updater.check().unwrap_err(),
        UpdateError::ConfigurationError { .. }
    ));
}

#[test]
fn test_cloudflare_null_result_preserves_errors_in_provider_rejected() {
    // Zone lookup returning "result": null with errors[]
    {
        let mut server = mockito::Server::new();
        let m_zone = server
            .mock("GET", "/zones")
            .match_query(mockito::Matcher::Any)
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

    // Record lookup returning "result": null with errors[]
    {
        let mut server = mockito::Server::new();
        let m_zone = server
            .mock("GET", "/zones")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(r#"{"success":true,"result":[{"id":"z1"}],"errors":[]}"#)
            .expect(1)
            .create();
        let m_rec = server
            .mock("GET", "/zones/z1/dns_records")
            .match_query(mockito::Matcher::Any)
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
}

#[test]
fn test_cloudflare_rejects_unsafe_zone_and_record_ids_before_url_interpolation() {
    // Why: IDs returned by the API are interpolated into subsequent request URL paths;
    // validating them first provides defense-in-depth against path traversal, query,
    // and fragment injection.
    let unsafe_zone_ids = [
        "",
        "   ",
        "z1/other",
        "../zones",
        "z1?foo=bar",
        "z1#frag",
        "z1 bad",
        "z1\\bad",
        "z1\nbad",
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
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(body)
            .expect(1)
            .create();
        let m_other = server
            .mock("GET", mockito::Matcher::Regex(r"^/zones/.+".to_string()))
            .expect(0)
            .create();

        let updater = CloudflareUpdater::with_base_url(
            "example.com",
            "example.com",
            cmd_token("tok"),
            server.url(),
            Duration::from_secs(2),
        );
        let res = updater.check();
        assert!(
            matches!(res, Err(UpdateError::ProviderRejected { .. })),
            "zone_id {zone_id:?} expected ProviderRejected, got: {res:?}"
        );
        m_zones.assert();
        m_other.assert();
    }

    let unsafe_record_ids = [
        "", "   ", "r1/extra", "../rec", "r1?x=1", "r1#h", "r1 x", "r1\\x",
    ];
    for record_id in unsafe_record_ids {
        let mut server = mockito::Server::new();
        let m_zones = server
            .mock("GET", "/zones")
            .match_query(mockito::Matcher::Any)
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
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(rec_body)
            .expect(1)
            .create();
        let m_patch = server
            .mock(
                "PATCH",
                mockito::Matcher::Regex(r"^/zones/z1/dns_records.*".to_string()),
            )
            .expect(0)
            .create();

        let updater = CloudflareUpdater::with_base_url(
            "example.com",
            "example.com",
            cmd_token("tok"),
            server.url(),
            Duration::from_secs(2),
        );
        let res = updater.update(Ipv4Addr::new(198, 51, 100, 9));
        assert!(
            matches!(res, Err(UpdateError::ProviderRejected { .. })),
            "record_id {record_id:?} expected ProviderRejected, got: {res:?}"
        );
        m_zones.assert();
        m_recs.assert();
        m_patch.assert();
    }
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
    // Why: the HTTP timeout (200ms) is intentionally shorter than the command sleep
    // (0.5s) to prove credential commands use DEFAULT_CREDENTIAL_TIMEOUT (15s).
    let mut server = mockito::Server::new();
    let m_zone = server
        .mock("GET", "/zones")
        .match_query(mockito::Matcher::Any)
        .match_header("authorization", "Bearer decoupled-tok")
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"z1"}],"errors":[]}"#)
        .expect(1)
        .create();
    let m_rec = server
        .mock("GET", "/zones/z1/dns_records")
        .match_query(mockito::Matcher::Any)
        .match_header("authorization", "Bearer decoupled-tok")
        .with_status(200)
        .with_body(r#"{"success":true,"result":[{"id":"r1","content":"1.2.3.4"}],"errors":[]}"#)
        .expect(1)
        .create();

    let updater = CloudflareUpdater::with_base_url(
        "example.com",
        "example.com",
        CredentialSource::Command(vec![
            "sh".into(),
            "-c".into(),
            "sleep 0.5 && printf 'decoupled-tok'".into(),
        ]),
        server.url(),
        Duration::from_millis(200),
    );
    updater
        .check()
        .expect("decoupled credential command timeout should succeed");
    m_zone.assert();
    m_rec.assert();
}
