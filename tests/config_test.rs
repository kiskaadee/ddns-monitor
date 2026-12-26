use ddns_monitor::config::{AppConfig, CredentialSource, SubscriberConfig, resolve_data_file};
use ddns_monitor::domain::errors::ConfigError;
use std::fs;
use std::path::Path;
use std::time::Duration;

#[test]
fn test_parse_valid_toml_config() {
    let toml_data = r#"
[ip_providers]
urls = [
    "https://api.ipify.org",
    "https://ifconfig.me/ip"
]
timeout_secs = 5

[[subscribers]]
provider = "dynu"
domain = "example.dyndns.org"
credentials_env = "TEST_DYNU_SECRET"

[[subscribers]]
provider = "dynu"
domain = "backup.dyndns.org"
credentials_file = "/tmp/fake_secret"

[[subscribers]]
provider = "cloudflare"
domain = "ssh.roadtotech.me"
zone = " roadtotech.me "
credentials_command = ["echo", "tok"]
"#;

    let config = AppConfig::from_toml(toml_data).expect("valid config");
    assert_eq!(config.ip_providers.urls.len(), 2);
    assert_eq!(config.ip_providers.timeout_secs, 5);
    assert_eq!(config.subscribers.len(), 3);
    assert_eq!(config.subscribers[0].provider, "dynu");
    assert_eq!(config.subscribers[0].domain, "example.dyndns.org");
    assert_eq!(
        config.subscribers[0].credentials_env.as_deref(),
        Some("TEST_DYNU_SECRET")
    );
    assert_eq!(
        config.subscribers[2].zone.as_deref(),
        Some(" roadtotech.me ")
    );
    assert_eq!(
        config.subscribers[2].credentials_command.as_deref(),
        Some(&["echo".to_string(), "tok".to_string()][..])
    );
}

#[test]
fn test_resolve_credential_from_env() {
    let sub = SubscriberConfig {
        provider: "dynu".to_string(),
        domain: "test.org".to_string(),
        zone: None,
        credentials_env: Some("DDNS_TEST_ENV_VAR_123".to_string()),
        credentials_file: None,
        credentials_command: None,
    };

    // Before setting env var
    unsafe {
        std::env::remove_var("DDNS_TEST_ENV_VAR_123");
    }
    assert!(sub.resolve_credential().is_err());

    // After setting env var
    unsafe {
        std::env::set_var("DDNS_TEST_ENV_VAR_123", "secret123");
    }
    let secret = sub.resolve_credential().expect("resolved from env");
    assert_eq!(secret, "secret123");
    unsafe {
        std::env::remove_var("DDNS_TEST_ENV_VAR_123");
    }
}

#[test]
fn test_resolve_credential_from_file() {
    let temp_path = std::env::temp_dir().join("ddns_monitor_test_secret.txt");
    fs::write(&temp_path, "  my-file-secret \n").unwrap();

    let sub = SubscriberConfig {
        provider: "dynu".to_string(),
        domain: "test.org".to_string(),
        zone: None,
        credentials_env: None,
        credentials_file: Some(temp_path.clone()),
        credentials_command: None,
    };

    let secret = sub.resolve_credential().expect("resolved from file");
    assert_eq!(secret, "my-file-secret");
    let _ = fs::remove_file(temp_path);
}

#[test]
fn test_resolve_credential_from_command_success_and_trim() {
    let src =
        CredentialSource::Command(vec!["printf".to_string(), "  cf-token-xyz \n".to_string()]);
    let secret = src
        .resolve(Duration::from_secs(2))
        .expect("command succeeds");
    assert_eq!(secret, "cf-token-xyz");
}

#[test]
fn test_resolve_credential_from_command_rejects_empty_and_null() {
    let empty_src = CredentialSource::Command(vec!["printf".to_string(), "   \n".to_string()]);
    assert!(empty_src.resolve(Duration::from_secs(2)).is_err());

    let null_src = CredentialSource::Command(vec!["printf".to_string(), "null\n".to_string()]);
    assert!(null_src.resolve(Duration::from_secs(2)).is_err());
}

#[test]
fn test_resolve_credential_from_command_nonzero_and_timeout() {
    let fail_src = CredentialSource::Command(vec!["false".to_string()]);
    assert!(fail_src.resolve(Duration::from_secs(2)).is_err());

    let slow_src = CredentialSource::Command(vec!["sleep".to_string(), "5".to_string()]);
    let err = slow_src.resolve(Duration::from_millis(100)).unwrap_err();
    assert!(err.to_string().contains("timed out"));
}

#[test]
fn test_validation_rejects_empty_zone_and_empty_command() {
    let bad_zone = r#"
[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
zone = "   "
credentials_env = "CF_API_TOKEN"
"#;
    match AppConfig::from_toml(bad_zone).unwrap_err() {
        ConfigError::Validation(msg) => assert!(msg.contains("zone")),
        other => panic!("Unexpected error: {:?}", other),
    }

    let bad_cmd = r#"
[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
credentials_command = []
"#;
    match AppConfig::from_toml(bad_cmd).unwrap_err() {
        ConfigError::Validation(msg) => assert!(msg.contains("credentials_command")),
        other => panic!("Unexpected error: {:?}", other),
    }
}

#[test]
fn test_resolve_data_file_precedence() {
    // 1. Explicit path wins
    assert_eq!(
        resolve_data_file(
            Some(Path::new("/custom/state.json")),
            Some("/svc/state"),
            Some("/xdg/state"),
            Some("/home/u"),
            "state.json"
        ),
        Path::new("/custom/state.json")
    );
    // 2. STATE_DIRECTORY wins over XDG_STATE_HOME and HOME
    assert_eq!(
        resolve_data_file(
            None,
            Some("/svc/state"),
            Some("/xdg/state"),
            Some("/home/u"),
            "state.json"
        ),
        Path::new("/svc/state/state.json")
    );
    // 3. XDG_STATE_HOME wins over HOME
    assert_eq!(
        resolve_data_file(
            None,
            None,
            Some("/xdg/state"),
            Some("/home/u"),
            "history.jsonl"
        ),
        Path::new("/xdg/state/ddns-monitor/history.jsonl")
    );
    // 4. HOME defaults to ~/.local/state/ddns-monitor/
    assert_eq!(
        resolve_data_file(None, Some(""), Some(""), Some("/home/u"), "state.json"),
        Path::new("/home/u/.local/state/ddns-monitor/state.json")
    );
    // 5. Fallback /var/lib/ddns-monitor/
    assert_eq!(
        resolve_data_file(None, None, None, None, "state.json"),
        Path::new("/var/lib/ddns-monitor/state.json")
    );
}

#[test]
fn test_empty_urls_validation_error() {
    let toml_data = r#"
[ip_providers]
urls = []
timeout_secs = 5

[[subscribers]]
provider = "dynu"
domain = "example.com"
credentials_env = "FOO"
"#;

    let res = AppConfig::from_toml(toml_data);
    assert!(res.is_err());
    match res.unwrap_err() {
        ConfigError::Validation(msg) => {
            assert!(msg.contains("At least one IP provider URL"));
        }
        err => panic!("Unexpected error type: {:?}", err),
    }
}
