use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
use std::time::Duration;
use ureq::Agent;

use crate::config::{CredentialSource, DEFAULT_CREDENTIAL_TIMEOUT};
use crate::domain::errors::UpdateError;
use crate::domain::traits::DdnsUpdater;

/// Default base URL for the Cloudflare v4 API.
pub const DEFAULT_CLOUDFLARE_BASE_URL: &str = "https://api.cloudflare.com/client/v4";

#[derive(Debug, Deserialize)]
struct CloudflareErrorItem {
    code: Option<i64>,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CloudflareErrorEnvelope {
    success: bool,
    #[serde(default)]
    errors: Vec<CloudflareErrorItem>,
}

#[derive(Debug, Deserialize)]
struct CloudflareListEnvelope<T> {
    success: bool,
    // Why: prevents serde's derive from imposing a T: Default bound on generic
    // CloudflareListEnvelope<T>.
    #[serde(default = "Option::default")]
    result: Option<Vec<T>>,
    #[serde(default)]
    errors: Vec<CloudflareErrorItem>,
}

#[derive(Debug, Deserialize)]
struct CloudflareZone {
    id: String,
}

#[derive(Debug, Deserialize)]
struct CloudflareDnsRecord {
    id: String,
    content: String,
}

#[derive(Debug, Serialize)]
struct PatchRecordRequest<'a> {
    content: &'a str,
}

struct LookupResult {
    token: String,
    zone_id: String,
    record_id: String,
    current_content: String,
}

/// DDNS Updater plugin for Cloudflare DNS v4 API.
///
/// Updates existing IPv4 (`A`) records via `PATCH`, natively preserving
/// per-record `proxied` and `ttl` settings. Credentials are resolved lazily
/// inside `check()` and `update()`.
pub struct CloudflareUpdater {
    name: String,
    domain: String,
    zone: String,
    credential_source: CredentialSource,
    base_url: String,
    agent: Agent,
}

impl CloudflareUpdater {
    /// Creates an updater targeting [`DEFAULT_CLOUDFLARE_BASE_URL`].
    ///
    /// `timeout` governs HTTP requests; credential command resolution uses
    /// [`DEFAULT_CREDENTIAL_TIMEOUT`] (15s).
    pub fn new(
        domain: &str,
        zone: &str,
        credential_source: CredentialSource,
        timeout: Duration,
    ) -> Self {
        Self::with_base_url(
            domain,
            zone,
            credential_source,
            DEFAULT_CLOUDFLARE_BASE_URL,
            timeout,
        )
    }

    /// Creates an updater targeting a custom API `base_url`.
    ///
    /// Trims leading/trailing whitespace from `domain` and `zone`, and strips
    /// trailing slashes from `base_url`. `timeout` governs HTTP requests;
    /// credential command resolution uses [`DEFAULT_CREDENTIAL_TIMEOUT`] (15s).
    pub fn with_base_url<S: Into<String>>(
        domain: &str,
        zone: &str,
        credential_source: CredentialSource,
        base_url: S,
        timeout: Duration,
    ) -> Self {
        let trimmed_domain = domain.trim().to_string();
        let trimmed_zone = zone.trim().to_string();
        let config = ureq::config::Config::builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .build();
        let agent = Agent::new_with_config(config);

        Self {
            name: format!("cloudflare:{}", trimmed_domain),
            domain: trimmed_domain,
            zone: trimmed_zone,
            credential_source,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            agent,
        }
    }

    fn format_errors(errors: &[CloudflareErrorItem]) -> String {
        if errors.is_empty() {
            return "unknown API error".to_string();
        }
        errors
            .iter()
            .map(|e| match (e.code, e.message.as_deref()) {
                (Some(c), Some(m)) => format!("{} ({})", m, c),
                (None, Some(m)) => m.to_string(),
                (Some(c), None) => format!("error code {}", c),
                (None, None) => "unknown error".to_string(),
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    fn check_status_and_read(
        &self,
        mut response: ureq::http::Response<ureq::Body>,
        operation: &str,
    ) -> Result<String, UpdateError> {
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|e| UpdateError::NetworkError {
                provider: self.name.clone(),
                details: format!("Failed reading {} response: {}", operation, e),
            })?;

        let err_env: Option<CloudflareErrorEnvelope> = serde_json::from_str(&body).ok();

        if status == 401 || status == 403 {
            let detail = err_env
                .as_ref()
                .map(|p| Self::format_errors(&p.errors))
                .unwrap_or_else(|| format!("HTTP {}", status));
            return Err(UpdateError::AuthError {
                provider: self.name.clone(),
                details: format!(
                    "Cloudflare {} rejected credentials (HTTP {}): {}",
                    operation, status, detail
                ),
            });
        }

        if status == 429 || (500..=599).contains(&status) {
            return Err(UpdateError::NetworkError {
                provider: self.name.clone(),
                details: format!("Cloudflare {} transient HTTP {}", operation, status),
            });
        }

        if !(200..=299).contains(&status) {
            let detail = err_env
                .as_ref()
                .map(|p| Self::format_errors(&p.errors))
                .unwrap_or_else(|| format!("HTTP {}", status));
            return Err(UpdateError::ProviderRejected {
                provider: self.name.clone(),
                message: format!(
                    "Cloudflare {} failed (HTTP {}): {}",
                    operation, status, detail
                ),
            });
        }

        Ok(body)
    }

    fn parse_list_response<T: for<'de> Deserialize<'de>>(
        &self,
        response: ureq::http::Response<ureq::Body>,
        operation: &str,
    ) -> Result<CloudflareListEnvelope<T>, UpdateError> {
        let body = self.check_status_and_read(response, operation)?;
        let envelope: CloudflareListEnvelope<T> =
            serde_json::from_str(&body).map_err(|_| UpdateError::ProviderRejected {
                provider: self.name.clone(),
                message: format!("Cloudflare {} returned invalid JSON", operation),
            })?;

        if !envelope.success {
            return Err(UpdateError::ProviderRejected {
                provider: self.name.clone(),
                message: format!(
                    "Cloudflare {} returned success=false: {}",
                    operation,
                    Self::format_errors(&envelope.errors)
                ),
            });
        }

        Ok(envelope)
    }

    fn parse_ack_response(
        &self,
        response: ureq::http::Response<ureq::Body>,
        operation: &str,
    ) -> Result<(), UpdateError> {
        let body = self.check_status_and_read(response, operation)?;
        let envelope: CloudflareErrorEnvelope =
            serde_json::from_str(&body).map_err(|_| UpdateError::ProviderRejected {
                provider: self.name.clone(),
                message: format!("Cloudflare {} returned invalid JSON", operation),
            })?;

        if !envelope.success {
            return Err(UpdateError::ProviderRejected {
                provider: self.name.clone(),
                message: format!(
                    "Cloudflare {} returned success=false: {}",
                    operation,
                    Self::format_errors(&envelope.errors)
                ),
            });
        }

        Ok(())
    }

    fn validate_api_id(&self, id: &str, kind: &str) -> Result<(), UpdateError> {
        // Why: API-returned IDs are interpolated directly into request URL paths;
        // a strict ASCII allowlist provides defense-in-depth against path traversal
        // and URL injection.
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(UpdateError::ProviderRejected {
                provider: self.name.clone(),
                message: format!("Cloudflare returned invalid {} ID", kind),
            });
        }
        Ok(())
    }

    fn map_ureq_error(&self, err: ureq::Error, operation: &str) -> UpdateError {
        match err {
            // Why: request-building, URI, proxy, and TLS-policy errors are deterministic
            // configuration bugs that must exit 1 instead of retryable EX_TEMPFAIL (75).
            ureq::Error::Http(_)
            | ureq::Error::BadUri(_)
            | ureq::Error::InvalidProxyUrl
            | ureq::Error::RequireHttpsOnly(_)
            | ureq::Error::TlsRequired => UpdateError::ConfigurationError {
                provider: self.name.clone(),
                details: format!("{} failed: {}", operation, err),
            },
            other => UpdateError::NetworkError {
                provider: self.name.clone(),
                details: format!("{} failed: {}", operation, other),
            },
        }
    }

    fn lookup(&self) -> Result<LookupResult, UpdateError> {
        // Why: local subprocess credential resolution must not reuse the short HTTP
        // request timeout configured for Cloudflare API calls.
        let token = self
            .credential_source
            .resolve(DEFAULT_CREDENTIAL_TIMEOUT)
            .map_err(|e| UpdateError::ConfigurationError {
                provider: self.name.clone(),
                details: e.to_string(),
            })?;

        // Why: ureq 3 rejects non-ASCII Authorization headers with Error::Protocol,
        // which would otherwise fall through to retryable NetworkError (EX_TEMPFAIL 75).
        if !token.is_ascii() {
            return Err(UpdateError::ConfigurationError {
                provider: self.name.clone(),
                details: "Cloudflare API token must contain only ASCII characters".to_string(),
            });
        }

        let auth_header = format!("Bearer {}", token);

        let zones_url = format!("{}/zones", self.base_url);
        let zones_resp = self
            .agent
            .get(&zones_url)
            .query("name", &self.zone)
            .header("Authorization", &auth_header)
            .header("User-Agent", "ddns-monitor/0.1.0")
            .call()
            .map_err(|e| self.map_ureq_error(e, "Zone lookup"))?;

        let zones_env: CloudflareListEnvelope<CloudflareZone> =
            self.parse_list_response(zones_resp, "zone lookup")?;
        let zones = zones_env
            .result
            .ok_or_else(|| UpdateError::ProviderRejected {
                provider: self.name.clone(),
                message: "Cloudflare zone lookup returned success=true with missing or null result"
                    .to_string(),
            })?;

        if zones.len() != 1 {
            return Err(UpdateError::ConfigurationError {
                provider: self.name.clone(),
                details: format!(
                    "Expected exactly 1 zone for '{}', found {}",
                    self.zone,
                    zones.len()
                ),
            });
        }
        let zone_id = zones[0].id.clone();
        self.validate_api_id(&zone_id, "zone")?;

        let records_url = format!("{}/zones/{}/dns_records", self.base_url, zone_id);
        let records_resp = self
            .agent
            .get(&records_url)
            .query("type", "A")
            .query("name", &self.domain)
            .header("Authorization", &auth_header)
            .header("User-Agent", "ddns-monitor/0.1.0")
            .call()
            .map_err(|e| self.map_ureq_error(e, "DNS record lookup"))?;

        let records_env: CloudflareListEnvelope<CloudflareDnsRecord> =
            self.parse_list_response(records_resp, "record lookup")?;
        let records = records_env
            .result
            .ok_or_else(|| UpdateError::ProviderRejected {
                provider: self.name.clone(),
                message:
                    "Cloudflare record lookup returned success=true with missing or null result"
                        .to_string(),
            })?;

        if records.len() != 1 {
            return Err(UpdateError::ConfigurationError {
                provider: self.name.clone(),
                details: format!(
                    "Expected exactly 1 A record for '{}' in zone '{}', found {}",
                    self.domain,
                    self.zone,
                    records.len()
                ),
            });
        }

        let record = &records[0];
        self.validate_api_id(&record.id, "DNS record")?;
        Ok(LookupResult {
            token,
            zone_id,
            record_id: record.id.clone(),
            current_content: record.content.clone(),
        })
    }
}

impl DdnsUpdater for CloudflareUpdater {
    fn name(&self) -> &str {
        &self.name
    }

    fn supports_check(&self) -> bool {
        true
    }

    fn check(&self) -> Result<(), UpdateError> {
        log::info!(
            "Checking Cloudflare A record '{}' in zone '{}'",
            self.domain,
            self.zone
        );
        let lookup = self.lookup()?;
        log::info!(
            "Cloudflare check passed for '{}' (current IP: {})",
            self.domain,
            lookup.current_content
        );
        Ok(())
    }

    fn update(&self, ip: Ipv4Addr) -> Result<(), UpdateError> {
        let target_ip = ip.to_string();
        let lookup = self.lookup()?;

        if lookup.current_content == target_ip {
            log::info!(
                "Cloudflare A record '{}' already points to {}; skipping PATCH",
                self.domain,
                target_ip
            );
            return Ok(());
        }

        log::info!(
            "Updating Cloudflare A record '{}' from {} to {}",
            self.domain,
            lookup.current_content,
            target_ip
        );

        let payload = serde_json::to_string(&PatchRecordRequest {
            content: &target_ip,
        })
        .map_err(|e| UpdateError::ConfigurationError {
            provider: self.name.clone(),
            details: format!("Failed to serialize PATCH body: {}", e),
        })?;

        let auth_header = format!("Bearer {}", lookup.token);
        let patch_url = format!(
            "{}/zones/{}/dns_records/{}",
            self.base_url, lookup.zone_id, lookup.record_id
        );

        let patch_resp = self
            .agent
            .patch(&patch_url)
            .header("Authorization", &auth_header)
            .header("Content-Type", "application/json")
            .header("User-Agent", "ddns-monitor/0.1.0")
            .send(payload.as_str())
            .map_err(|e| self.map_ureq_error(e, "PATCH request"))?;

        self.parse_ack_response(patch_resp, "record patch")?;

        log::info!(
            "Cloudflare A record '{}' updated to {}",
            self.domain,
            target_ip
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_updater() -> CloudflareUpdater {
        CloudflareUpdater::with_base_url(
            "example.com",
            "example.com",
            CredentialSource::Command(vec!["printf".into(), "%s".into(), "tok".into()]),
            "https://api.cloudflare.com/client/v4",
            Duration::from_secs(2),
        )
    }

    #[test]
    fn test_map_ureq_error_classifies_configuration_errors() {
        let updater = test_updater();
        let cases = [
            ("InvalidProxyUrl", ureq::Error::InvalidProxyUrl),
            (
                "RequireHttpsOnly",
                ureq::Error::RequireHttpsOnly("http://example.com".to_string()),
            ),
            ("TlsRequired", ureq::Error::TlsRequired),
        ];

        for (label, err) in cases {
            let mapped = updater.map_ureq_error(err, "test op");
            assert!(
                matches!(mapped, UpdateError::ConfigurationError { .. }),
                "expected ConfigurationError for {label}, got {mapped:?}"
            );
        }
    }

    #[test]
    fn test_map_ureq_error_classifies_transport_timeout_as_network_error() {
        let updater = test_updater();
        let mapped = updater.map_ureq_error(ureq::Error::Timeout(ureq::Timeout::Global), "test op");
        assert!(
            matches!(mapped, UpdateError::NetworkError { .. }),
            "expected NetworkError for Timeout::Global, got {mapped:?}"
        );
    }
}
