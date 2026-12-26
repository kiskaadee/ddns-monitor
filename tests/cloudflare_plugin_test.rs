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
fn test_cloudflare_zone_lookup_null_result_preserves_errors() {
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

#[test]
fn test_cloudflare_record_lookup_null_result_preserves_errors() {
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
            .match_query(mockito::Matcher::Any)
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
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_body(r#"{"success":true,"result":[{"id":"z1"}],"errors":[]}"#)
            .expect(1)
            .create();
        let m_rec = server
            .mock("GET", "/zones/z1/dns_records")
            .match_query(mockito::Matcher::Any)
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
            .match_query(mockito::Matcher::Any)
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
