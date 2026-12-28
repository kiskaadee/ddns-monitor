use std::net::Ipv4Addr;
use std::time::Duration;
use ureq::Agent;

use crate::config::{CredentialSource, DEFAULT_CREDENTIAL_TIMEOUT};
use crate::domain::errors::UpdateError;
use crate::domain::traits::DdnsUpdater;

pub const DEFAULT_DYNU_ENDPOINT: &str = "https://api.dynu.com/nic/update";

/// DDNS Updater plugin for Dynu Systems.
///
/// Communicates directly with the Dynu IP update protocol, eliminating
/// the external `ddclient` daemon dependency. Credentials are resolved lazily
/// inside `update()`.
pub struct DynuUpdater {
    name: String,
    domain: String,
    credential_source: CredentialSource,
    endpoint: String,
    agent: Agent,
}

impl DynuUpdater {
    /// Creates an updater targeting [`DEFAULT_DYNU_ENDPOINT`].
    ///
    /// `timeout` governs HTTP requests; credential command resolution uses
    /// [`DEFAULT_CREDENTIAL_TIMEOUT`] (15s).
    pub fn new(domain: &str, credential_source: CredentialSource, timeout: Duration) -> Self {
        Self::with_endpoint(domain, credential_source, DEFAULT_DYNU_ENDPOINT, timeout)
    }

    /// Creates an updater targeting a custom API `endpoint`.
    ///
    /// `timeout` governs HTTP requests; credential command resolution uses
    /// [`DEFAULT_CREDENTIAL_TIMEOUT`] (15s).
    pub fn with_endpoint<S: Into<String>>(
        domain: &str,
        credential_source: CredentialSource,
        endpoint: S,
        timeout: Duration,
    ) -> Self {
        let config = ureq::config::Config::builder()
            .timeout_global(Some(timeout))
            .build();
        let agent = Agent::new_with_config(config);
        Self {
            name: format!("dynu:{}", domain),
            domain: domain.to_string(),
            credential_source,
            endpoint: endpoint.into(),
            agent,
        }
    }

    fn redact_secret(text: &str, secret: &str) -> String {
        if secret.is_empty() {
            text.to_string()
        } else {
            text.replace(secret, "[REDACTED]")
        }
    }

    fn map_ureq_error(&self, err: ureq::Error, secret: &str) -> UpdateError {
        // Why: Dynu sends the credential in the URL query string, so configuration-class
        // errors must use fixed messages that never echo raw URIs or query parameters,
        // and other errors redact the secret as defense-in-depth.
        match err {
            // Why: request-building, URI, proxy, and TLS-policy errors are deterministic
            // configuration bugs that must exit 1 instead of retryable EX_TEMPFAIL (75).
            ureq::Error::Http(_) => UpdateError::ConfigurationError {
                provider: self.name.clone(),
                details: "Invalid Dynu HTTP request configuration".to_string(),
            },
            ureq::Error::BadUri(_) => UpdateError::ConfigurationError {
                provider: self.name.clone(),
                details: "Invalid Dynu endpoint URI".to_string(),
            },
            ureq::Error::InvalidProxyUrl => UpdateError::ConfigurationError {
                provider: self.name.clone(),
                details: "Invalid proxy URL for Dynu request".to_string(),
            },
            ureq::Error::RequireHttpsOnly(_) => UpdateError::ConfigurationError {
                provider: self.name.clone(),
                details: "Dynu endpoint requires HTTPS".to_string(),
            },
            ureq::Error::TlsRequired => UpdateError::ConfigurationError {
                provider: self.name.clone(),
                details: "TLS is required for Dynu endpoint".to_string(),
            },
            other => UpdateError::NetworkError {
                provider: self.name.clone(),
                details: Self::redact_secret(&other.to_string(), secret),
            },
        }
    }
}

impl DdnsUpdater for DynuUpdater {
    /// Returns the provider-prefixed subscriber identifier (e.g. `"dynu:example.com"`).
    fn name(&self) -> &str {
        &self.name
    }

    fn update(&self, ip: Ipv4Addr) -> Result<(), UpdateError> {
        // Why: local subprocess credential resolution must not reuse the short HTTP
        // request timeout configured for Dynu API calls.
        let credential = self
            .credential_source
            .resolve(DEFAULT_CREDENTIAL_TIMEOUT)
            .map_err(|e| UpdateError::ConfigurationError {
                provider: self.name.clone(),
                details: e.to_string(),
            })?;

        log::info!(
            "Updating Dynu record for domain '{}' to {}",
            self.domain,
            ip
        );

        let resp = self
            .agent
            .get(&self.endpoint)
            .query("hostname", &self.domain)
            .query("myip", ip.to_string())
            .query("password", &credential)
            .header("User-Agent", "ddns-monitor/0.1.0")
            .call();

        let mut response = resp.map_err(|e| self.map_ureq_error(e, &credential))?;

        let status_code = response.status();
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|e| UpdateError::NetworkError {
                provider: self.name.clone(),
                details: format!("Failed reading response: {}", e),
            })?;

        let trimmed = body.trim();
        let safe_body = Self::redact_secret(trimmed, &credential);
        log::debug!("Dynu response (status {}): '{}'", status_code, safe_body);

        if !status_code.is_success() {
            return Err(UpdateError::NetworkError {
                provider: self.name.clone(),
                details: format!("HTTP {} from Dynu: {}", status_code, safe_body),
            });
        }

        if trimmed.starts_with("good") || trimmed.starts_with("nochg") {
            log::info!("Dynu update confirmed for '{}': {}", self.domain, trimmed);
            Ok(())
        } else if trimmed.starts_with("badauth") {
            Err(UpdateError::AuthError {
                provider: self.name.clone(),
                details: "Invalid Dynu credentials or password".to_string(),
            })
        } else {
            Err(UpdateError::ProviderRejected {
                provider: self.name.clone(),
                message: safe_body,
            })
        }
    }
}
