use serde::Deserialize;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::domain::errors::ConfigError;

/// Default timeout for credential resolution commands across all DDNS providers.
pub const DEFAULT_CREDENTIAL_TIMEOUT: Duration = Duration::from_secs(15);

/// Default timeout for `on_update_command` hook execution after a successful IP update.
pub const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum stdout size accepted from `credentials_command` (64 KiB).
const MAX_CREDENTIAL_STDOUT_BYTES: usize = 64 * 1024;

/// Validates a resolved credential string without leaking its contents in errors.
fn validate_credential(raw: &str, context: &str, reject_null: bool) -> Result<String, ConfigError> {
    // Why: trim surrounding whitespace first so trailing newlines from secret files
    // and commands stay valid while embedded control characters / multiline output
    // are rejected.
    let trimmed = raw.trim();
    if trimmed.is_empty() || (reject_null && trimmed == "null") {
        return Err(ConfigError::Validation(if reject_null {
            format!("{context} returned an empty or null value")
        } else {
            format!("{context} is empty")
        }));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ConfigError::Validation(format!(
            "{context} contains invalid control characters"
        )));
    }
    Ok(trimmed.to_string())
}

/// Source from which a subscriber credential is lazily resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    /// Read the credential from an environment variable.
    Env(String),
    /// Read the credential from a file on disk.
    File(PathBuf),
    /// Execute a command directly (argv, no shell) and read its stdout.
    Command(Vec<String>),
}

impl CredentialSource {
    /// Resolves the credential value, trimming surrounding whitespace and
    /// rejecting empty strings and embedded control characters (including newlines
    /// and carriage returns). For `Command`, enforces `timeout`, bounds stdout to
    /// 64 KiB, inherits `stderr`, rejects literal `"null"`, and never includes
    /// secret or stdout bytes in errors.
    pub fn resolve(&self, timeout: Duration) -> Result<String, ConfigError> {
        match self {
            CredentialSource::Env(var) => {
                let val = std::env::var(var).map_err(|source| ConfigError::MissingEnvVar {
                    var: var.clone(),
                    source,
                })?;
                validate_credential(&val, &format!("Environment variable '{var}'"), false)
            }
            CredentialSource::File(path) => {
                let content = fs::read_to_string(path).map_err(|source| ConfigError::Io {
                    path: path.to_string_lossy().to_string(),
                    source,
                })?;
                validate_credential(
                    &content,
                    &format!("Credential file '{}'", path.display()),
                    false,
                )
            }
            CredentialSource::Command(argv) => {
                if argv.is_empty() || argv[0].trim().is_empty() {
                    return Err(ConfigError::Validation(
                        "credentials_command cannot be empty".to_string(),
                    ));
                }

                let program = &argv[0];
                let mut child = Command::new(program)
                    .args(&argv[1..])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .map_err(|source| ConfigError::Io {
                        path: program.clone(),
                        source,
                    })?;

                let stdout_pipe = child.stdout.take().ok_or_else(|| {
                    ConfigError::Validation(format!(
                        "Failed to capture stdout for credential command '{}'",
                        program
                    ))
                })?;

                let (tx, rx) = mpsc::channel();
                thread::spawn(move || {
                    let mut buf = Vec::new();
                    let res = stdout_pipe
                        .take((MAX_CREDENTIAL_STDOUT_BYTES + 1) as u64)
                        .read_to_end(&mut buf);
                    // Why: ignore send errors when the parent already timed out and dropped rx.
                    let _ = tx.send((buf, res));
                });

                let start = Instant::now();
                let poll_interval = Duration::from_millis(25);
                let status = loop {
                    match child.try_wait() {
                        Ok(Some(status)) => break status,
                        Ok(None) => {
                            if start.elapsed() >= timeout {
                                let _ = child.kill();
                                let _ = child.wait();
                                // Why: a grandchild process may still inherit fd 1 after the
                                // parent is killed, so waiting on the reader thread would block
                                // indefinitely past the timeout.
                                drop(rx);
                                return Err(ConfigError::Validation(format!(
                                    "Credential command '{}' timed out after {:?}",
                                    program, timeout
                                )));
                            }
                            thread::sleep(poll_interval);
                        }
                        Err(source) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            // Why: a grandchild process may still inherit fd 1 after the
                            // parent is killed, so waiting on the reader thread would block
                            // indefinitely during error cleanup.
                            drop(rx);
                            return Err(ConfigError::Io {
                                path: program.clone(),
                                source,
                            });
                        }
                    }
                };

                // Why: a direct child can exit cleanly before a grandchild closes inherited
                // fd 1, so waiting on stdout EOF must also respect the deadline.
                let (raw_bytes, read_res) =
                    match rx.recv_timeout(timeout.saturating_sub(start.elapsed())) {
                        Ok(pair) => pair,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            drop(rx);
                            return Err(ConfigError::Validation(format!(
                                "Credential command '{}' timed out after {:?}",
                                program, timeout
                            )));
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            return Err(ConfigError::Validation(format!(
                                "Failed reading stdout from credential command '{}'",
                                program
                            )));
                        }
                    };

                if let Err(source) = read_res {
                    return Err(ConfigError::Io {
                        path: program.clone(),
                        source,
                    });
                }

                // Why: once the reader thread hits MAX + 1 bytes and drops the pipe read
                // end, a noisy child may exit with SIGPIPE (EPIPE), so checking the byte
                // limit first reports the clear size-limit error instead of a confusing
                // non-zero exit status.
                if raw_bytes.len() > MAX_CREDENTIAL_STDOUT_BYTES {
                    return Err(ConfigError::Validation(format!(
                        "Credential command '{}' stdout exceeded the {} byte limit",
                        program, MAX_CREDENTIAL_STDOUT_BYTES
                    )));
                }

                if !status.success() {
                    return Err(ConfigError::Validation(format!(
                        "Credential command '{}' exited with status {}",
                        program, status
                    )));
                }

                let raw = String::from_utf8(raw_bytes).map_err(|_| {
                    ConfigError::Validation(format!(
                        "Credential command '{}' produced invalid UTF-8 output",
                        program
                    ))
                })?;

                validate_credential(&raw, &format!("Credential command '{program}'"), true)
            }
        }
    }
}

/// Configuration for the public IP discovery checkers.
#[derive(Debug, Clone, Deserialize)]
pub struct IpProvidersConfig {
    /// List of external IP-echo URLs (e.g. "https://api.ipify.org").
    pub urls: Vec<String>,

    /// Timeout in seconds per HTTP check attempt.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_timeout_secs() -> u64 {
    5
}

/// Configuration for an individual DDNS subscriber.
#[derive(Debug, Clone, Deserialize)]
pub struct SubscriberConfig {
    /// Provider type ("dynu", "cloudflare", etc.).
    pub provider: String,

    /// Domain name to update.
    pub domain: String,

    /// Optional root zone name (e.g. "roadtotech.me" for "ssh.roadtotech.me").
    #[serde(default)]
    pub zone: Option<String>,

    /// Environment variable name holding the credential or API key.
    #[serde(default)]
    pub credentials_env: Option<String>,

    /// Path to a secret file containing the credential.
    #[serde(default)]
    pub credentials_file: Option<PathBuf>,

    /// Command argv (executed directly, no shell) whose stdout yields the credential.
    #[serde(default)]
    pub credentials_command: Option<Vec<String>>,
}

impl SubscriberConfig {
    /// Validates all configured credential fields and returns the active source in
    /// priority order: `credentials_env` -> `credentials_file` -> `credentials_command`.
    pub fn credential_source(&self) -> Result<CredentialSource, ConfigError> {
        // Why: validate every configured field up front so a blank entry cannot silently
        // shadow or fall through to a lower-precedence source, and so AppConfig::validate()
        // and credential_source() stay in lockstep.
        if let Some(ref env_var) = self.credentials_env
            && env_var.trim().is_empty()
        {
            return Err(ConfigError::Validation(format!(
                "Subscriber for domain '{}' has empty credentials_env",
                self.domain
            )));
        }

        if let Some(ref file_path) = self.credentials_file
            && file_path.to_string_lossy().trim().is_empty()
        {
            return Err(ConfigError::Validation(format!(
                "Subscriber for domain '{}' has empty credentials_file",
                self.domain
            )));
        }

        if let Some(ref argv) = self.credentials_command
            && (argv.is_empty() || argv[0].trim().is_empty())
        {
            return Err(ConfigError::Validation(format!(
                "Subscriber for domain '{}' has empty credentials_command",
                self.domain
            )));
        }

        if let Some(ref env_var) = self.credentials_env {
            return Ok(CredentialSource::Env(env_var.clone()));
        }

        if let Some(ref file_path) = self.credentials_file {
            return Ok(CredentialSource::File(file_path.clone()));
        }

        if let Some(ref argv) = self.credentials_command {
            return Ok(CredentialSource::Command(argv.clone()));
        }

        Err(ConfigError::Validation(format!(
            "Subscriber for domain '{}' must specify credentials_env, credentials_file, or credentials_command",
            self.domain
        )))
    }

    /// Resolves the credential eagerly using the default timeout.
    pub fn resolve_credential(&self) -> Result<String, ConfigError> {
        self.credential_source()?
            .resolve(DEFAULT_CREDENTIAL_TIMEOUT)
    }
}

/// Root application configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    /// IP provider settings.
    pub ip_providers: IpProvidersConfig,

    /// List of configured DDNS subscribers.
    #[serde(default)]
    pub subscribers: Vec<SubscriberConfig>,

    /// Optional explicit path to the state file.
    pub state_path: Option<PathBuf>,

    /// Optional explicit path to the JSONL history audit log.
    pub history_path: Option<PathBuf>,

    /// Optional command argv (executed directly, no shell) invoked after a successful IP update.
    #[serde(default)]
    pub on_update_command: Option<Vec<String>>,
}

/// Resolves a runtime data file path using precedence:
/// explicit non-blank override -> `STATE_DIRECTORY` -> absolute `XDG_STATE_HOME` -> `$HOME/.local/state` -> `/var/lib/ddns-monitor`.
pub fn resolve_data_file(
    explicit: Option<&Path>,
    state_dir: Option<&str>,
    xdg_state_home: Option<&str>,
    home: Option<&str>,
    filename: &str,
) -> PathBuf {
    // Why: ignore blank explicit overrides so empty/whitespace strings fall through
    // to the next runtime directory instead of producing a bogus path.
    if let Some(path) = explicit.filter(|p| !p.to_string_lossy().trim().is_empty()) {
        return path.to_path_buf();
    }

    if let Some(dir) = state_dir.filter(|s| !s.is_empty()) {
        return PathBuf::from(dir).join(filename);
    }

    // Why: per the XDG Base Directory Specification, paths in XDG_STATE_HOME must
    // be absolute; relative values must be ignored.
    if let Some(xdg) = xdg_state_home.filter(|s| !s.is_empty() && Path::new(s).is_absolute()) {
        return PathBuf::from(xdg).join("ddns-monitor").join(filename);
    }

    if let Some(home_dir) = home.filter(|s| !s.is_empty()) {
        return PathBuf::from(home_dir)
            .join(".local")
            .join("state")
            .join("ddns-monitor")
            .join(filename);
    }

    PathBuf::from("/var/lib/ddns-monitor").join(filename)
}

impl AppConfig {
    /// Deserializes and validates configuration from a TOML string.
    pub fn from_toml(content: &str) -> Result<Self, ConfigError> {
        let config: AppConfig = toml::from_str(content)?;
        config.validate()?;
        Ok(config)
    }

    /// Loads and validates configuration from a file on disk.
    pub fn load_from_path<P: AsRef<Path>>(path: P) -> Result<Self, ConfigError> {
        let path_ref = path.as_ref();
        let content = fs::read_to_string(path_ref).map_err(|source| ConfigError::Io {
            path: path_ref.to_string_lossy().to_string(),
            source,
        })?;
        Self::from_toml(&content)
    }

    /// Validates the configuration semantics.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.ip_providers.urls.is_empty() {
            return Err(ConfigError::Validation(
                "At least one IP provider URL must be configured".to_string(),
            ));
        }

        if self.ip_providers.timeout_secs == 0 {
            return Err(ConfigError::Validation(
                "IP provider timeout must be greater than 0 seconds".to_string(),
            ));
        }

        for sub in &self.subscribers {
            if sub.provider.trim().is_empty() {
                return Err(ConfigError::Validation(format!(
                    "Subscriber provider for domain '{}' cannot be empty",
                    sub.domain
                )));
            }
            if sub.domain.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "Subscriber domain cannot be empty".to_string(),
                ));
            }
            if let Some(ref zone) = sub.zone
                && zone.trim().is_empty()
            {
                return Err(ConfigError::Validation(format!(
                    "Subscriber zone for domain '{}' cannot be empty",
                    sub.domain
                )));
            }
            sub.credential_source()?;
        }

        if let Some(ref argv) = self.on_update_command
            && (argv.is_empty() || argv[0].trim().is_empty())
        {
            return Err(ConfigError::Validation(
                "on_update_command cannot be empty".to_string(),
            ));
        }

        Ok(())
    }

    /// Returns the resolved state file path (config override -> systemd StateDirectory -> XDG_STATE_HOME -> $HOME/.local/state).
    pub fn resolve_state_path(&self) -> PathBuf {
        resolve_data_file(
            self.state_path.as_deref(),
            std::env::var("STATE_DIRECTORY").ok().as_deref(),
            std::env::var("XDG_STATE_HOME").ok().as_deref(),
            std::env::var("HOME").ok().as_deref(),
            "state.json",
        )
    }

    /// Returns the resolved history file path (config override -> systemd StateDirectory -> XDG_STATE_HOME -> $HOME/.local/state).
    pub fn resolve_history_path(&self) -> PathBuf {
        resolve_data_file(
            self.history_path.as_deref(),
            std::env::var("STATE_DIRECTORY").ok().as_deref(),
            std::env::var("XDG_STATE_HOME").ok().as_deref(),
            std::env::var("HOME").ok().as_deref(),
            "history.jsonl",
        )
    }
}
