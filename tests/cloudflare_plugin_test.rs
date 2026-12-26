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
