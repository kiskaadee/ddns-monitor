use ddns_monitor::config::{
    AppConfig, CredentialSource, DEFAULT_CREDENTIAL_TIMEOUT, SubscriberConfig, resolve_data_file,
};
use ddns_monitor::domain::errors::ConfigError;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

static TEMP_FILE_COUNTER: AtomicUsize = AtomicUsize::new(0);
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvVarGuard {
    name: String,
    previous: Option<std::ffi::OsString>,
    // Why: keep the process-wide lock held until Drop completes so the prior env
    // var value is restored/removed before another test can observe or mutate it.
    _lock: MutexGuard<'static, ()>,
}

impl EnvVarGuard {
    fn set(name: String, value: &str) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var_os(&name);
        unsafe {
            std::env::set_var(&name, value);
        }
        Self {
            name,
            previous,
            _lock: lock,
        }
    }

    fn remove(name: String) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var_os(&name);
        unsafe {
            std::env::remove_var(&name);
        }
        Self {
            name,
            previous,
            _lock: lock,
        }
    }

    fn set_value(&self, value: &str) {
        // Why: caller already owns `self._lock` for the lifetime of the guard.
        unsafe {
            std::env::set_var(&self.name, value);
        }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(val) => unsafe {
                std::env::set_var(&self.name, val);
            },
            None => unsafe {
                std::env::remove_var(&self.name);
            },
        }
    }
}

struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    fn write(label: &str, contents: &str) -> Self {
        let id = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ddns_monitor_test_{label}_{}_{id}.txt",
            std::process::id()
        ));
        // Why: construct the guard before writing so a write error/panic still cleans up
        // any partially created file.
        let guard = Self { path };
        fs::write(&guard.path, contents).expect("write temp credential file");
        guard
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

struct PidFileGuard {
    path: PathBuf,
}

impl PidFileGuard {
    fn new(label: &str) -> Self {
        let id = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ddns_monitor_test_{label}_{}_{id}.pid",
            std::process::id()
        ));
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PidFileGuard {
    fn drop(&mut self) {
        let mut tmp_path = self.path.as_os_str().to_owned();
        tmp_path.push(".tmp");
        if let Ok(raw) = fs::read_to_string(&self.path) {
            let pid = raw.trim();
            if !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) {
                // Why: terminate any background grandchild still holding stdout open even on
                // panic so tests do not leak orphaned sleep processes; poll for exit instead
                // of sleeping unconditionally, escalating to SIGKILL only if still alive.
                let _ = std::process::Command::new("sh")
                    .args(["-c", r#"kill -TERM "$1" 2>/dev/null || true"#, "sh", pid])
                    .status();
                let deadline = Instant::now() + Duration::from_millis(500);
                let mut alive = true;
                loop {
                    let status = std::process::Command::new("sh")
                        .args(["-c", r#"kill -0 "$1" 2>/dev/null"#, "sh", pid])
                        .status();
                    if !matches!(status, Ok(s) if s.success()) {
                        alive = false;
                        break;
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if alive {
                    let _ = std::process::Command::new("sh")
                        .args(["-c", r#"kill -KILL "$1" 2>/dev/null || true"#, "sh", pid])
                        .status();
                }
            }
        }
        let _ = fs::remove_file(tmp_path);
        let _ = fs::remove_file(&self.path);
    }
}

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
    let var_name = "DDNS_TEST_ENV_VAR_123".to_string();
    let sub = SubscriberConfig {
        provider: "dynu".to_string(),
        domain: "test.org".to_string(),
        zone: None,
        credentials_env: Some(var_name.clone()),
        credentials_file: None,
        credentials_command: None,
    };

    // Before setting env var
    let guard = EnvVarGuard::remove(var_name);
    assert!(matches!(
        sub.credential_source()
            .unwrap()
            .resolve(DEFAULT_CREDENTIAL_TIMEOUT),
        Err(ConfigError::MissingEnvVar { .. })
    ));

    // After setting env var
    guard.set_value("secret123");
    let secret = sub
        .credential_source()
        .unwrap()
        .resolve(DEFAULT_CREDENTIAL_TIMEOUT)
        .expect("resolved from env");
    assert_eq!(secret, "secret123");
}

#[test]
fn test_resolve_credential_from_file() {
    let guard = TempFileGuard::write("secret", "  my-file-secret \n");

    let sub = SubscriberConfig {
        provider: "dynu".to_string(),
        domain: "test.org".to_string(),
        zone: None,
        credentials_env: None,
        credentials_file: Some(guard.path().to_path_buf()),
        credentials_command: None,
    };

    let secret = sub
        .credential_source()
        .unwrap()
        .resolve(DEFAULT_CREDENTIAL_TIMEOUT)
        .expect("resolved from file");
    assert_eq!(secret, "my-file-secret");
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
fn test_resolve_credential_from_command_nonzero_exit_redacts_stdout() {
    // Why: a failing credential command may have already printed partial secret bytes
    // before exiting non-zero; the error must report failure without leaking stdout.
    let src = CredentialSource::Command(vec![
        "sh".to_string(),
        "-c".to_string(),
        "printf 'secret-exit-canary'; exit 1".to_string(),
    ]);
    match src.resolve(Duration::from_secs(2)) {
        Err(ConfigError::Validation(msg)) => {
            assert!(
                !msg.contains("secret-exit-canary"),
                "error leaked command stdout: {msg}"
            );
            assert!(
                msg.contains("exited with status"),
                "expected exit-status message, got: {msg}"
            );
        }
        other => panic!("Expected Validation error for non-zero exit, got: {other:?}"),
    }
}

#[test]
fn test_resolve_credential_from_command_timeout_returns_promptly() {
    let slow_src = CredentialSource::Command(vec!["sleep".to_string(), "5".to_string()]);
    let start = Instant::now();
    let res = slow_src.resolve(Duration::from_millis(100));
    let elapsed = start.elapsed();

    match res {
        Err(ConfigError::Validation(msg)) => {
            assert!(msg.contains("timed out"), "unexpected error message: {msg}");
        }
        other => panic!("Expected timeout Validation error, got: {other:?}"),
    }
    assert!(
        elapsed < Duration::from_secs(2),
        "timeout waited {elapsed:?} for slow command"
    );
}

#[test]
fn test_resolve_credential_from_command_rejects_non_utf8_stdout() {
    // Why: invalid UTF-8 bytes from a credential helper must fail validation explicitly
    // rather than silently lossy-decoding into a corrupted secret.
    let src = CredentialSource::Command(vec![
        "sh".to_string(),
        "-c".to_string(),
        r"printf '\377\376'".to_string(),
    ]);
    match src.resolve(Duration::from_secs(2)) {
        Err(ConfigError::Validation(msg)) => {
            assert!(
                msg.contains("UTF-8"),
                "expected UTF-8 rejection message, got: {msg}"
            );
        }
        other => panic!("Expected Validation error for non-UTF-8 stdout, got: {other:?}"),
    }
}

#[test]
fn test_resolve_credential_from_command_missing_binary_returns_io_error() {
    let src = CredentialSource::Command(vec!["/nonexistent/ddns-test-binary-xyz".to_string()]);
    match src.resolve(Duration::from_secs(2)) {
        Err(ConfigError::Io { path, .. }) => {
            assert_eq!(path, "/nonexistent/ddns-test-binary-xyz");
        }
        other => panic!("Expected Io error for missing binary, got: {other:?}"),
    }
}

#[test]
fn test_resolve_credential_from_command_allows_exact_64kib_stdout() {
    // Why: stdout at the exact 64 KiB boundary (65_536 bytes) must succeed without
    // triggering the oversized-output limit.
    let chunk = "A".repeat(1024);
    assert_eq!(chunk.len() * 64, 65_536);
    let src = CredentialSource::Command(vec![
        "sh".to_string(),
        "-c".to_string(),
        r#"i=0; while [ "$i" -lt 64 ]; do printf '%s' "$1"; i=$((i + 1)); done"#.to_string(),
        "sh".to_string(),
        chunk,
    ]);

    let val = src
        .resolve(Duration::from_secs(2))
        .expect("exact 65_536 byte stdout should succeed");
    assert_eq!(val.len(), 65_536);
}

#[test]
fn test_resolve_credential_from_command_rejects_oversized_stdout() {
    // Why: stdout at 64 KiB + 1 (65_537 bytes) must be rejected without echoing any part
    // of the secret payload or buffering unbounded output in memory.
    let prefix = "secret-canary-";
    let chunk = "A".repeat(1024);
    let tail = "A".repeat(65_537 - prefix.len() - 63 * chunk.len());
    assert_eq!(prefix.len() + 63 * chunk.len() + tail.len(), 65_537);
    let src = CredentialSource::Command(vec![
        "sh".to_string(),
        "-c".to_string(),
        r#"printf '%s' "$1"; i=0; while [ "$i" -lt 63 ]; do printf '%s' "$2"; i=$((i + 1)); done; printf '%s' "$3""#
            .to_string(),
        "sh".to_string(),
        prefix.to_string(),
        chunk,
        tail,
    ]);

    match src.resolve(Duration::from_secs(2)) {
        Err(ConfigError::Validation(msg)) => {
            assert!(
                !msg.contains("secret-canary-"),
                "error leaked canary: {msg}"
            );
            assert!(!msg.contains("AAAA"), "error leaked stdout payload: {msg}");
            let lower = msg.to_lowercase();
            assert!(
                lower.contains("limit") || lower.contains("exceed") || lower.contains("too large"),
                "expected size-limit message, got: {msg}"
            );
        }
        Ok(val) => panic!(
            "Expected Validation error for oversized stdout, got Ok (len={})",
            val.len()
        ),
        other => panic!("Expected Validation error for oversized stdout, got: {other:?}"),
    }
}

#[test]
fn test_resolve_credential_from_command_oversized_stdout_precedes_nonzero_exit() {
    // Why: once stdout exceeds 64 KiB, the size-limit error must take precedence over a
    // non-zero exit status (e.g. SIGPIPE or exit 1).
    let prefix = "secret-canary-";
    let chunk = "A".repeat(1024);
    let tail = "A".repeat(65_537 - prefix.len() - 63 * chunk.len());
    assert_eq!(prefix.len() + 63 * chunk.len() + tail.len(), 65_537);
    let src = CredentialSource::Command(vec![
        "sh".to_string(),
        "-c".to_string(),
        r#"printf '%s' "$1"; i=0; while [ "$i" -lt 63 ]; do printf '%s' "$2"; i=$((i + 1)); done; printf '%s' "$3"; exit 1"#
            .to_string(),
        "sh".to_string(),
        prefix.to_string(),
        chunk,
        tail,
    ]);

    match src.resolve(Duration::from_secs(2)) {
        Err(ConfigError::Validation(msg)) => {
            assert!(
                !msg.contains("secret-canary-"),
                "error leaked canary: {msg}"
            );
            assert!(!msg.contains("AAAA"), "error leaked stdout payload: {msg}");
            let lower = msg.to_lowercase();
            assert!(
                lower.contains("limit") || lower.contains("exceed") || lower.contains("too large"),
                "expected size-limit message, got: {msg}"
            );
        }
        Ok(val) => panic!(
            "Expected Validation error for oversized stdout with exit 1, got Ok (len={})",
            val.len()
        ),
        other => {
            panic!("Expected Validation error for oversized stdout with exit 1, got: {other:?}")
        }
    }
}

#[test]
fn test_resolve_credential_from_command_timeout_with_grandchild_holding_stdout() {
    // Why: killing only the direct child leaves the background `sleep 5` grandchild
    // holding fd 1 open, so a blocking `reader.join()` after `child.kill()` hangs for
    // the full 5s instead of returning promptly on timeout.
    let pid_guard = PidFileGuard::new("grandchild_timeout");
    // Why: write the grandchild PID to a temp file and atomically rename into place so
    // PidFileGuard::drop never observes a partially written PID.
    let src = CredentialSource::Command(vec![
        "sh".to_string(),
        "-c".to_string(),
        r#"sleep 5 & pid=$!; printf "%s" "$pid" > "$1.tmp" && mv "$1.tmp" "$1"; sleep 5"#
            .to_string(),
        "sh".to_string(),
        pid_guard.path().to_string_lossy().into_owned(),
    ]);

    let start = Instant::now();
    let res = src.resolve(Duration::from_millis(150));
    let elapsed = start.elapsed();

    match res {
        Err(ConfigError::Validation(msg)) => {
            assert!(msg.contains("timed out"), "unexpected error message: {msg}");
        }
        other => panic!("Expected timeout Validation error, got: {other:?}"),
    }
    assert!(
        elapsed < Duration::from_secs(2),
        "timeout waited {elapsed:?} for grandchild holding stdout"
    );
}

#[test]
fn test_resolve_credential_from_command_normal_exit_with_grandchild_holding_stdout_times_out() {
    // Why: if the direct child exits 0 while a background grandchild still holds fd 1
    // open, a blocking `reader.join()` ignores the timeout and hangs until the grandchild
    // exits (5s here).
    let pid_guard = PidFileGuard::new("grandchild_normal_exit");
    // Why: write the grandchild PID to a temp file and atomically rename into place so
    // PidFileGuard::drop never observes a partially written PID.
    let src = CredentialSource::Command(vec![
        "sh".to_string(),
        "-c".to_string(),
        r#"sleep 5 & pid=$!; printf "%s" "$pid" > "$1.tmp" && mv "$1.tmp" "$1"; printf 'partial'; exit 0"#
            .to_string(),
        "sh".to_string(),
        pid_guard.path().to_string_lossy().into_owned(),
    ]);

    let start = Instant::now();
    let res = src.resolve(Duration::from_millis(150));
    let elapsed = start.elapsed();

    match res {
        Err(ConfigError::Validation(msg)) => {
            assert!(msg.contains("timed out"), "unexpected error message: {msg}");
        }
        other => panic!("Expected timeout Validation error, got: {other:?}"),
    }
    assert!(
        elapsed < Duration::from_secs(2),
        "timeout waited {elapsed:?} for grandchild holding stdout after exit 0"
    );
}

#[test]
fn test_resolve_credential_from_env_rejects_control_chars_without_leak() {
    // Why: leading/trailing whitespace and a single trailing newline are accepted
    // (covered by existing tests), whereas embedded newlines, CR, or control chars
    // risk header injection / malformed secrets and must fail without leaking values.
    let pid = std::process::id();
    let cases = [
        ("newline", "secret-canary-env-nl-1\nsecret-canary-env-nl-2"),
        ("cr", "secret-canary-env-cr-1\rsecret-canary-env-cr-2"),
        (
            "bel",
            "secret-canary-env-bel-1\u{0007}secret-canary-env-bel-2",
        ),
    ];

    for (label, value) in cases {
        let var_name = format!("DDNS_TEST_CTRL_ENV_{label}_{pid}");
        let _guard = EnvVarGuard::set(var_name.clone(), value);
        let src = CredentialSource::Env(var_name);

        match src.resolve(Duration::from_secs(2)) {
            Err(ConfigError::Validation(msg)) => {
                assert!(
                    !msg.contains("secret-canary"),
                    "env {label} error leaked secret: {msg}"
                );
                assert!(
                    msg.to_lowercase().contains("control"),
                    "expected control-char rejection reason for env {label}, got: {msg}"
                );
            }
            Ok(val) => panic!(
                "Expected Validation error for env {label}, got Ok (len={})",
                val.len()
            ),
            other => panic!("Expected Validation error for env {label}, got: {other:?}"),
        }
    }
}

#[test]
fn test_resolve_credential_from_file_rejects_control_chars_without_leak() {
    // Why: embedded CR/LF or control characters in secret files must be rejected
    // without echoing file contents, while surrounding whitespace remains valid.
    let cases = [
        (
            "newline",
            "secret-canary-file-nl-1\nsecret-canary-file-nl-2\n",
        ),
        ("cr", "secret-canary-file-cr-1\rsecret-canary-file-cr-2\n"),
        (
            "bel",
            "secret-canary-file-bel-1\u{0007}secret-canary-file-bel-2\n",
        ),
    ];

    for (label, contents) in cases {
        let guard = TempFileGuard::write(&format!("ctrl_file_{label}"), contents);
        let src = CredentialSource::File(guard.path().to_path_buf());

        match src.resolve(Duration::from_secs(2)) {
            Err(ConfigError::Validation(msg)) => {
                assert!(
                    !msg.contains("secret-canary"),
                    "file {label} error leaked secret: {msg}"
                );
                assert!(
                    msg.to_lowercase().contains("control"),
                    "expected control-char rejection reason for file {label}, got: {msg}"
                );
            }
            Ok(val) => panic!(
                "Expected Validation error for file {label}, got Ok (len={})",
                val.len()
            ),
            other => panic!("Expected Validation error for file {label}, got: {other:?}"),
        }
    }
}

#[test]
fn test_resolve_credential_from_command_rejects_control_chars_without_leak() {
    // Why: embedded CR/LF or control characters in command stdout must be rejected
    // without echoing stdout contents, while surrounding whitespace remains valid.
    let cases = [
        ("newline", "printf 'secret-canary-1\\nsecret-canary-2\\n'"),
        ("cr", "printf 'secret-canary-1\\rsecret-canary-2\\n'"),
        ("bel", "printf 'secret-canary-1\\007secret-canary-2\\n'"),
    ];

    for (label, script) in cases {
        let src =
            CredentialSource::Command(vec!["sh".to_string(), "-c".to_string(), script.to_string()]);

        match src.resolve(Duration::from_secs(2)) {
            Err(ConfigError::Validation(msg)) => {
                assert!(
                    !msg.contains("secret-canary"),
                    "command {label} error leaked secret: {msg}"
                );
                assert!(
                    msg.to_lowercase().contains("control"),
                    "expected control-char rejection reason for command {label}, got: {msg}"
                );
            }
            Ok(val) => panic!(
                "Expected Validation error for command {label}, got Ok (len={})",
                val.len()
            ),
            other => panic!("Expected Validation error for command {label}, got: {other:?}"),
        }
    }
}

#[test]
fn test_validation_rejects_empty_zone() {
    let bad_zone = r#"
[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
zone = "   "
credentials_env = "CF_API_TOKEN"
"#;
    match AppConfig::from_toml(bad_zone) {
        Err(ConfigError::Validation(msg)) => assert!(msg.contains("zone")),
        other => panic!("Expected Validation error for empty zone, got: {other:?}"),
    }
}

#[test]
fn test_validation_rejects_empty_command() {
    let bad_cmd = r#"
[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
credentials_command = []
"#;
    match AppConfig::from_toml(bad_cmd) {
        Err(ConfigError::Validation(msg)) => assert!(msg.contains("credentials_command")),
        other => panic!("Expected Validation error for empty command, got: {other:?}"),
    }
}

#[test]
fn test_timeout_secs_rejects_zero() {
    let zero_toml = r#"
[ip_providers]
urls = ["https://api.ipify.org"]
timeout_secs = 0

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
credentials_env = "CF_API_TOKEN"
"#;
    match AppConfig::from_toml(zero_toml) {
        Err(ConfigError::Validation(msg)) => assert!(
            msg.to_lowercase().contains("timeout"),
            "expected timeout message, got: {msg}"
        ),
        other => panic!("Expected Validation error for timeout_secs = 0, got: {other:?}"),
    }
}

#[test]
fn test_timeout_secs_accepts_one() {
    let one_toml = r#"
[ip_providers]
urls = ["https://api.ipify.org"]
timeout_secs = 1

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
credentials_env = "CF_API_TOKEN"
"#;
    let one_cfg = AppConfig::from_toml(one_toml).expect("timeout_secs = 1 should be accepted");
    assert_eq!(one_cfg.ip_providers.timeout_secs, 1);
}

#[test]
fn test_timeout_secs_defaults_to_five() {
    let omitted_toml = r#"
[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
credentials_env = "CF_API_TOKEN"
"#;
    let default_cfg = AppConfig::from_toml(omitted_toml).expect("omitted timeout_secs should work");
    assert_eq!(default_cfg.ip_providers.timeout_secs, 5);
}

#[test]
fn test_validation_rejects_blank_domain() {
    for domain in ["", "   "] {
        let toml_data = format!(
            r#"
[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "{domain}"
credentials_env = "CF_API_TOKEN"
"#
        );

        match AppConfig::from_toml(&toml_data) {
            Err(ConfigError::Validation(msg)) => {
                assert!(
                    msg.contains("domain"),
                    "expected 'domain' in error for {domain:?}, got: {msg}"
                );
            }
            other => panic!("Expected Validation error for domain {domain:?}, got: {other:?}"),
        }
    }
}

#[test]
fn test_validation_rejects_missing_all_credentials() {
    let toml_data = r#"
[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
"#;
    match AppConfig::from_toml(toml_data) {
        Err(ConfigError::Validation(msg)) => {
            assert!(
                msg.contains("credentials_env")
                    && msg.contains("credentials_file")
                    && msg.contains("credentials_command"),
                "expected missing-credentials message, got: {msg}"
            );
        }
        other => panic!("Expected Validation error for missing credentials, got: {other:?}"),
    }
}

#[test]
fn test_credential_source_precedence() {
    let env_wins = SubscriberConfig {
        provider: "cloudflare".to_string(),
        domain: "ssh.example.com".to_string(),
        zone: None,
        credentials_env: Some("CF_API_TOKEN".to_string()),
        credentials_file: Some(PathBuf::from("/run/secrets/cf")),
        credentials_command: Some(vec!["echo".to_string(), "tok".to_string()]),
    };
    assert_eq!(
        env_wins.credential_source().expect("env should win"),
        CredentialSource::Env("CF_API_TOKEN".to_string())
    );

    let file_wins = SubscriberConfig {
        provider: "cloudflare".to_string(),
        domain: "ssh.example.com".to_string(),
        zone: None,
        credentials_env: None,
        credentials_file: Some(PathBuf::from("/run/secrets/cf")),
        credentials_command: Some(vec!["echo".to_string(), "tok".to_string()]),
    };
    assert_eq!(
        file_wins.credential_source().expect("file should win"),
        CredentialSource::File(PathBuf::from("/run/secrets/cf"))
    );
}

#[test]
fn test_validation_rejects_blank_provider() {
    for provider in ["", "   "] {
        let toml_data = format!(
            r#"
[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "{provider}"
domain = "ssh.example.com"
credentials_env = "CF_API_TOKEN"
"#
        );

        match AppConfig::from_toml(&toml_data) {
            Err(ConfigError::Validation(msg)) => {
                assert!(
                    msg.contains("provider"),
                    "expected 'provider' in error for {provider:?}, got: {msg}"
                );
            }
            other => panic!("Expected Validation error for provider {provider:?}, got: {other:?}"),
        }
    }
}

#[test]
fn test_validation_rejects_blank_credentials_env_without_shadowing() {
    // Why: blank credentials_env is a misconfiguration and must fail loudly rather than
    // silently falling through to or shadowing a fallback credential source.
    let fallbacks = [
        ("alone", ""),
        ("with_file", r#"credentials_file = "/run/secrets/cf""#),
        ("with_command", r#"credentials_command = ["echo", "tok"]"#),
    ];

    for env_val in ["", "   "] {
        for (label, fallback_line) in fallbacks {
            let toml_data = format!(
                r#"
[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
credentials_env = "{env_val}"
{fallback_line}
"#
            );

            match AppConfig::from_toml(&toml_data) {
                Err(ConfigError::Validation(msg)) => {
                    assert!(
                        msg.contains("credentials_env"),
                        "expected 'credentials_env' for {env_val:?}/{label}, got: {msg}"
                    );
                }
                other => panic!(
                    "Expected Validation error for credentials_env {env_val:?}/{label}, got: {other:?}"
                ),
            }
        }

        let sub = SubscriberConfig {
            provider: "cloudflare".to_string(),
            domain: "ssh.example.com".to_string(),
            zone: None,
            credentials_env: Some(env_val.to_string()),
            credentials_file: Some(PathBuf::from("/run/secrets/cf")),
            credentials_command: None,
        };
        match sub.credential_source() {
            Err(ConfigError::Validation(msg)) => {
                assert!(
                    msg.contains("credentials_env"),
                    "expected 'credentials_env' from credential_source for {env_val:?}, got: {msg}"
                );
            }
            other => panic!(
                "Expected Validation error from credential_source for {env_val:?}, got: {other:?}"
            ),
        }
    }
}

#[test]
fn test_validation_rejects_blank_credentials_file_without_shadowing() {
    // Why: blank credentials_file is a misconfiguration and must fail loudly rather than
    // silently falling through to or shadowing credentials_command.
    let fallbacks = [
        ("alone", ""),
        ("with_command", r#"credentials_command = ["echo", "tok"]"#),
    ];

    for file_val in ["", "   "] {
        for (label, fallback_line) in fallbacks {
            let toml_data = format!(
                r#"
[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
credentials_file = "{file_val}"
{fallback_line}
"#
            );

            match AppConfig::from_toml(&toml_data) {
                Err(ConfigError::Validation(msg)) => {
                    assert!(
                        msg.contains("credentials_file"),
                        "expected 'credentials_file' for {file_val:?}/{label}, got: {msg}"
                    );
                }
                other => panic!(
                    "Expected Validation error for credentials_file {file_val:?}/{label}, got: {other:?}"
                ),
            }
        }

        let sub = SubscriberConfig {
            provider: "cloudflare".to_string(),
            domain: "ssh.example.com".to_string(),
            zone: None,
            credentials_env: None,
            credentials_file: Some(PathBuf::from(file_val)),
            credentials_command: Some(vec!["echo".to_string(), "tok".to_string()]),
        };
        match sub.credential_source() {
            Err(ConfigError::Validation(msg)) => {
                assert!(
                    msg.contains("credentials_file"),
                    "expected 'credentials_file' from credential_source for {file_val:?}, got: {msg}"
                );
            }
            other => panic!(
                "Expected Validation error from credential_source for {file_val:?}, got: {other:?}"
            ),
        }
    }
}

#[test]
fn test_validation_rejects_blank_credentials_file_with_valid_env() {
    // Why: every configured credential field must be validated even when a higher-precedence
    // source (credentials_env) is valid, in both AppConfig::from_toml and
    // SubscriberConfig::credential_source().
    for file_val in ["", "   "] {
        let toml_data = format!(
            r#"
[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
credentials_env = "CF_API_TOKEN"
credentials_file = "{file_val}"
"#
        );
        match AppConfig::from_toml(&toml_data) {
            Err(ConfigError::Validation(msg)) => {
                assert!(
                    msg.contains("credentials_file"),
                    "expected 'credentials_file' for valid env + blank file {file_val:?}, got: {msg}"
                );
            }
            other => panic!(
                "Expected Validation error for valid env + blank file {file_val:?}, got: {other:?}"
            ),
        }

        let sub = SubscriberConfig {
            provider: "cloudflare".to_string(),
            domain: "ssh.example.com".to_string(),
            zone: None,
            credentials_env: Some("CF_API_TOKEN".to_string()),
            credentials_file: Some(PathBuf::from(file_val)),
            credentials_command: None,
        };
        match sub.credential_source() {
            Err(ConfigError::Validation(msg)) => {
                assert!(
                    msg.contains("credentials_file"),
                    "expected 'credentials_file' from credential_source for valid env + blank file {file_val:?}, got: {msg}"
                );
            }
            other => panic!(
                "Expected Validation error from credential_source for valid env + blank file {file_val:?}, got: {other:?}"
            ),
        }
    }
}

#[test]
fn test_validation_rejects_blank_or_whitespace_credentials_command() {
    // Why: empty or whitespace-only command argv[0] entries must be rejected whether alone
    // or paired with a higher-precedence credential source, in both AppConfig::from_toml
    // and SubscriberConfig::credential_source().
    let blank_commands: &[(&str, &str, &[&str])] = &[
        ("empty_vec", "[]", &[]),
        ("empty_elem", r#"[""]"#, &[""]),
        ("whitespace_elem", r#"["   "]"#, &["   "]),
    ];
    let higher_precedence = [
        (
            "with_env",
            r#"credentials_env = "CF_API_TOKEN""#,
            Some("CF_API_TOKEN"),
            None,
        ),
        (
            "with_file",
            r#"credentials_file = "/run/secrets/cf""#,
            None,
            Some("/run/secrets/cf"),
        ),
        ("alone", "", None, None),
    ];

    for (cmd_label, cmd_toml, cmd_argv) in blank_commands {
        for (hp_label, hp_toml, env_opt, file_opt) in higher_precedence {
            let toml_data = format!(
                r#"
[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
{hp_toml}
credentials_command = {cmd_toml}
"#
            );
            match AppConfig::from_toml(&toml_data) {
                Err(ConfigError::Validation(msg)) => {
                    assert!(
                        msg.contains("credentials_command"),
                        "expected 'credentials_command' for {hp_label}/{cmd_label}, got: {msg}"
                    );
                }
                other => {
                    panic!("Expected Validation error for {hp_label}/{cmd_label}, got: {other:?}")
                }
            }

            let sub = SubscriberConfig {
                provider: "cloudflare".to_string(),
                domain: "ssh.example.com".to_string(),
                zone: None,
                credentials_env: env_opt.map(str::to_string),
                credentials_file: file_opt.map(PathBuf::from),
                credentials_command: Some(cmd_argv.iter().map(|s| (*s).to_string()).collect()),
            };
            match sub.credential_source() {
                Err(ConfigError::Validation(msg)) => {
                    assert!(
                        msg.contains("credentials_command"),
                        "expected 'credentials_command' from credential_source for {hp_label}/{cmd_label}, got: {msg}"
                    );
                }
                other => panic!(
                    "Expected Validation error from credential_source for {hp_label}/{cmd_label}, got: {other:?}"
                ),
            }
        }
    }
}

#[test]
fn test_resolve_data_file_ignores_relative_xdg_state_home() {
    // Why: per the XDG Base Directory Specification, all paths set in environment
    // variables like XDG_STATE_HOME must be absolute; relative paths must be ignored.
    assert_eq!(
        resolve_data_file(
            None,
            None,
            Some("relative/state"),
            Some("/home/u"),
            "state.json"
        ),
        Path::new("/home/u/.local/state/ddns-monitor/state.json")
    );
    assert_eq!(
        resolve_data_file(None, None, Some("./state"), None, "history.jsonl"),
        Path::new("/var/lib/ddns-monitor/history.jsonl")
    );
}

#[test]
fn test_resolve_data_file_ignores_blank_explicit_path() {
    // Why: an empty or whitespace-only explicit path override should fall through to
    // the next configured runtime directory instead of producing a bogus path.
    assert_eq!(
        resolve_data_file(
            Some(Path::new("")),
            Some("/svc/state"),
            Some("/xdg/state"),
            Some("/home/u"),
            "state.json"
        ),
        Path::new("/svc/state/state.json")
    );
    assert_eq!(
        resolve_data_file(
            Some(Path::new("   ")),
            None,
            Some("/xdg/state"),
            Some("/home/u"),
            "history.jsonl"
        ),
        Path::new("/xdg/state/ddns-monitor/history.jsonl")
    );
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

#[test]
fn test_parse_nixos_generated_toml_shape() {
    // Why: mirror the exact TOML shape emitted by pkgs.formats.toml in nixos/module.nix
    // and verified by flake.nix's checks.<system>.nixos-module (all three credential modes
    // and provider-scoped LoadCredential filenames sharing "example.com").
    let toml_data = r#"[ip_providers]
timeout_secs = 5
urls = ["https://api.ipify.org", "https://ifconfig.me/ip", "https://icanhazip.com"]

[[subscribers]]
credentials_command = ["/run/current-system/sw/bin/sops", "-d", "--extract", '["cloudflare"]["api_token"]', "/run/secrets/cf.yaml"]
domain = "ssh.example.com"
provider = "cloudflare"
zone = "example.com"

[[subscribers]]
credentials_file = "/run/credentials/ddns-monitor.service/dynu-example.com.secret"
domain = "example.com"
provider = "dynu"

[[subscribers]]
credentials_file = "/run/credentials/ddns-monitor.service/cloudflare-example.com.secret"
domain = "example.com"
provider = "cloudflare"

[[subscribers]]
credentials_env = "CF_API_TOKEN"
domain = "env.example.com"
provider = "cloudflare"
"#;

    let config = AppConfig::from_toml(toml_data).expect("nixos-generated TOML shape should parse");
    assert_eq!(
        config.ip_providers.urls,
        vec![
            "https://api.ipify.org",
            "https://ifconfig.me/ip",
            "https://icanhazip.com",
        ]
    );
    assert_eq!(config.ip_providers.timeout_secs, 5);
    assert_eq!(config.subscribers.len(), 4);

    let sub0 = &config.subscribers[0];
    assert_eq!(sub0.provider, "cloudflare");
    assert_eq!(sub0.domain, "ssh.example.com");
    assert_eq!(sub0.zone.as_deref(), Some("example.com"));
    assert_eq!(sub0.credentials_env, None);
    assert_eq!(sub0.credentials_file, None);
    assert_eq!(
        sub0.credentials_command.as_deref(),
        Some(
            &[
                "/run/current-system/sw/bin/sops".to_string(),
                "-d".to_string(),
                "--extract".to_string(),
                r#"["cloudflare"]["api_token"]"#.to_string(),
                "/run/secrets/cf.yaml".to_string(),
            ][..]
        )
    );

    let sub1 = &config.subscribers[1];
    assert_eq!(sub1.provider, "dynu");
    assert_eq!(sub1.domain, "example.com");
    assert_eq!(sub1.zone, None);
    assert_eq!(sub1.credentials_env, None);
    assert_eq!(
        sub1.credentials_file.as_deref(),
        Some(Path::new(
            "/run/credentials/ddns-monitor.service/dynu-example.com.secret"
        ))
    );
    assert_eq!(sub1.credentials_command, None);

    let sub2 = &config.subscribers[2];
    assert_eq!(sub2.provider, "cloudflare");
    assert_eq!(sub2.domain, "example.com");
    assert_eq!(sub2.zone, None);
    assert_eq!(sub2.credentials_env, None);
    assert_eq!(
        sub2.credentials_file.as_deref(),
        Some(Path::new(
            "/run/credentials/ddns-monitor.service/cloudflare-example.com.secret"
        ))
    );
    assert_eq!(sub2.credentials_command, None);

    let sub3 = &config.subscribers[3];
    assert_eq!(sub3.provider, "cloudflare");
    assert_eq!(sub3.domain, "env.example.com");
    assert_eq!(sub3.zone, None);
    assert_eq!(sub3.credentials_env.as_deref(), Some("CF_API_TOKEN"));
    assert_eq!(sub3.credentials_file, None);
    assert_eq!(sub3.credentials_command, None);
}

#[test]
fn test_on_update_command_omitted_defaults_to_none() {
    let toml_data = r#"
[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
credentials_env = "CF_API_TOKEN"
"#;

    let config = AppConfig::from_toml(toml_data).expect("valid config without on_update_command");
    assert_eq!(config.on_update_command, None);
}

#[test]
fn test_on_update_command_valid_argv_parses() {
    // Why: TOML top-level keys must precede table headers like [ip_providers] so they
    // deserialize onto AppConfig rather than being scoped inside a subtable.
    let toml_data = r#"
on_update_command = ["/usr/bin/notify-send", "DDNS updated"]

[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
credentials_env = "CF_API_TOKEN"
"#;

    let config = AppConfig::from_toml(toml_data).expect("valid config with on_update_command");
    assert_eq!(
        config.on_update_command,
        Some(vec![
            "/usr/bin/notify-send".to_string(),
            "DDNS updated".to_string(),
        ])
    );
}

#[test]
fn test_validation_rejects_empty_on_update_command_list() {
    let toml_data = r#"
on_update_command = []

[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
credentials_env = "CF_API_TOKEN"
"#;

    match AppConfig::from_toml(toml_data) {
        Err(ConfigError::Validation(msg)) => {
            assert!(
                msg.contains("on_update_command"),
                "expected 'on_update_command' in error, got: {msg}"
            );
        }
        other => {
            panic!("Expected Validation error for empty on_update_command list, got: {other:?}")
        }
    }
}

#[test]
fn test_validation_rejects_empty_on_update_command_program() {
    let toml_data = r#"
on_update_command = [""]

[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
credentials_env = "CF_API_TOKEN"
"#;

    match AppConfig::from_toml(toml_data) {
        Err(ConfigError::Validation(msg)) => {
            assert!(
                msg.contains("on_update_command"),
                "expected 'on_update_command' in error, got: {msg}"
            );
        }
        other => {
            panic!("Expected Validation error for empty on_update_command program, got: {other:?}")
        }
    }
}

#[test]
fn test_validation_rejects_whitespace_on_update_command_program() {
    for raw_argv in [r#"["   "]"#, r#"["\t\n"]"#] {
        let toml_data = format!(
            r#"
on_update_command = {raw_argv}

[ip_providers]
urls = ["https://api.ipify.org"]

[[subscribers]]
provider = "cloudflare"
domain = "ssh.example.com"
credentials_env = "CF_API_TOKEN"
"#
        );

        match AppConfig::from_toml(&toml_data) {
            Err(ConfigError::Validation(msg)) => {
                assert!(
                    msg.contains("on_update_command"),
                    "expected 'on_update_command' in error for {raw_argv}, got: {msg}"
                );
            }
            other => panic!(
                "Expected Validation error for whitespace on_update_command program ({raw_argv}), got: {other:?}"
            ),
        }
    }
}
