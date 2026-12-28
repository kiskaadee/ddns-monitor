use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ddns_monitor::config::{AppConfig, DEFAULT_HOOK_TIMEOUT};
use ddns_monitor::domain::errors::{ResolveError, UpdateError};
use ddns_monitor::domain::traits::DdnsUpdater;
use ddns_monitor::infra::history_store::JsonlHistoryRepository;
use ddns_monitor::infra::http_resolver::HttpIpResolver;
use ddns_monitor::infra::state_store::JsonStateRepository;
use ddns_monitor::plugins::cloudflare::CloudflareUpdater;
use ddns_monitor::plugins::dynu::DynuUpdater;
use ddns_monitor::service::{IpMonitorService, RunOutcome, ServiceError};

/// BSD sysexits EX_TEMPFAIL — signals transient/offline failure so systemd
/// timers can treat it softly via `SuccessExitStatus = [ 75 ]`.
const EX_TEMPFAIL: i32 = 75;

struct CliArgs {
    config_path: Option<PathBuf>,
    check_mode: bool,
    show_help: bool,
}

fn parse_args() -> Result<CliArgs, String> {
    let args: Vec<String> = std::env::args().collect();
    let mut config_path = None;
    let mut check_mode = false;
    let mut show_help = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-c" | "--config" => {
                if i + 1 >= args.len() {
                    return Err(format!("Missing value for {}", args[i]));
                }
                config_path = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--check" => check_mode = true,
            "-h" | "--help" => show_help = true,
            other => return Err(format!("Unknown argument: {}", other)),
        }
        i += 1;
    }

    Ok(CliArgs {
        config_path,
        check_mode,
        show_help,
    })
}

fn print_help() {
    println!(
        "Usage: ddns-monitor [OPTIONS]\n\
         \n\
         Options:\n\
         \x20 -c, --config <PATH>  Path to TOML configuration file\n\
         \x20     --check          Verify credentials and DNS records without updating\n\
         \x20 -h, --help           Show this help message and exit\n\
         \n\
         Exit codes:\n\
         \x20 0   Success (updated, no change, or check passed)\n\
         \x20 1   Configuration, authentication, or update failure\n\
         \x20 75  Temporary/offline failure (EX_TEMPFAIL)"
    );
}

fn resolve_config_path(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return Ok(path);
    }

    if let Ok(env_path) = std::env::var("DDNS_CONFIG_PATH") {
        return Ok(PathBuf::from(env_path));
    }

    let candidate = Path::new("config.toml");
    if candidate.exists() {
        return Ok(candidate.to_path_buf());
    }

    if let Ok(home) = std::env::var("HOME") {
        let xdg = PathBuf::from(home)
            .join(".config")
            .join("ddns-monitor")
            .join("config.toml");
        if xdg.exists() {
            return Ok(xdg);
        }
    }

    let sys = Path::new("/etc/ddns-monitor/config.toml");
    if sys.exists() {
        return Ok(sys.to_path_buf());
    }

    Err("No configuration file found. Specify via --config, DDNS_CONFIG_PATH, or ~/.config/ddns-monitor/config.toml".to_string())
}

/// Returns whether a `DDNS_CLOUDFLARE_BASE_URL` override uses HTTPS or a loopback HTTP origin.
fn is_allowed_cf_base_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("https://") {
        return !rest.is_empty();
    }
    for prefix in ["http://127.0.0.1", "http://[::1]", "http://localhost"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return rest.is_empty() || rest.starts_with(':') || rest.starts_with('/');
        }
    }
    false
}

#[derive(Debug, PartialEq, Eq)]
enum HookOutcome {
    Succeeded,
    Empty,
    SpawnFailed,
    TimedOut,
    NonZeroExit,
    WaitFailed,
}

/// Executes the configured `on_update_command` hook directly (no shell) with a bounded timeout.
///
/// Hook failures are logged as errors and never panic, revert state, or alter the CLI exit code.
/// On timeout, `child.kill()` terminates the direct child PID only (systemd cgroups clean up any
/// remaining descendants on oneshot units).
fn run_on_update_command(
    argv: &[String],
    ip: Ipv4Addr,
    subscriber_count: usize,
    timeout: Duration,
    removed_env_vars: &[String],
) -> HookOutcome {
    let Some((program, args)) = argv.split_first() else {
        log::error!("on_update_command is empty; skipping hook execution");
        return HookOutcome::Empty;
    };

    let mut cmd = Command::new(program);
    cmd.args(args);
    for var in removed_env_vars {
        cmd.env_remove(var);
    }
    // Why: silence stdout to avoid pipe pollution or inherited FD holds while preserving stderr
    // so hook diagnostics still reach journald or the caller.
    let mut child = match cmd
        .env("DDNS_NEW_IP", ip.to_string())
        .env("DDNS_SUBSCRIBER_COUNT", subscriber_count.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            log::error!("on_update_command failed to spawn '{}': {}", program, e);
            return HookOutcome::SpawnFailed;
        }
    };

    // Why: poll with try_wait so a hung post-update hook cannot block systemd timers indefinitely.
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    log::error!(
                        "on_update_command '{}' exited with non-zero status: {}",
                        program,
                        status
                    );
                    return HookOutcome::NonZeroExit;
                }
                return HookOutcome::Succeeded;
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    log::error!(
                        "on_update_command '{}' timed out after {:?}",
                        program,
                        timeout
                    );
                    return HookOutcome::TimedOut;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                log::error!(
                    "on_update_command '{}' failed while waiting: {}",
                    program,
                    e
                );
                return HookOutcome::WaitFailed;
            }
        }
    }
}

fn main() {
    env_logger::init_from_env(env_logger::Env::default().default_filter_or("info"));

    let cli = match parse_args() {
        Ok(args) => args,
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    };

    if cli.show_help {
        print_help();
        std::process::exit(0);
    }

    log::info!("ddns-monitor starting");

    let config_path = match resolve_config_path(cli.config_path) {
        Ok(path) => path,
        Err(e) => {
            log::error!("{}", e);
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
    };

    log::info!("Loading configuration from '{}'", config_path.display());
    let config = match AppConfig::load_from_path(&config_path) {
        Ok(c) => c,
        Err(e) => {
            log::error!("Failed to load configuration: {}", e);
            eprintln!("Configuration error: {}", e);
            std::process::exit(1);
        }
    };

    // Why: DDNS_CLOUDFLARE_BASE_URL is an internal test seam so black-box CLI tests can
    // target a local mock server without altering CLI flags or the config schema.
    // Restricting overrides to HTTPS or loopback HTTP prevents accidentally redirecting
    // the Cloudflare Bearer token over plaintext to a non-loopback host.
    let cf_base_url = std::env::var("DDNS_CLOUDFLARE_BASE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(ref url) = cf_base_url
        && !is_allowed_cf_base_url(url)
    {
        log::error!(
            "Invalid DDNS_CLOUDFLARE_BASE_URL: must use https:// or loopback http:// origin"
        );
        eprintln!(
            "Configuration error: DDNS_CLOUDFLARE_BASE_URL must use https:// or loopback http:// origin"
        );
        std::process::exit(1);
    }

    let timeout = Duration::from_secs(config.ip_providers.timeout_secs);
    let mut updaters: Vec<Box<dyn DdnsUpdater>> = Vec::new();
    for sub in &config.subscribers {
        match sub.provider.as_str() {
            "dynu" => {
                let cred_source = match sub.credential_source() {
                    Ok(s) => s,
                    Err(e) => {
                        log::error!(
                            "Invalid credential configuration for '{}': {}",
                            sub.domain,
                            e
                        );
                        eprintln!("Credential config error for {}: {}", sub.domain, e);
                        std::process::exit(1);
                    }
                };
                updaters.push(Box::new(DynuUpdater::new(
                    &sub.domain,
                    cred_source,
                    timeout,
                )));
            }
            "cloudflare" => {
                let cred_source = match sub.credential_source() {
                    Ok(s) => s,
                    Err(e) => {
                        log::error!(
                            "Invalid credential configuration for '{}': {}",
                            sub.domain,
                            e
                        );
                        eprintln!("Credential config error for {}: {}", sub.domain, e);
                        std::process::exit(1);
                    }
                };
                let zone = sub.zone.as_deref().unwrap_or(&sub.domain).trim();
                let updater = match cf_base_url.as_deref() {
                    Some(url) => CloudflareUpdater::with_base_url(
                        &sub.domain,
                        zone,
                        cred_source,
                        url,
                        timeout,
                    ),
                    None => CloudflareUpdater::new(&sub.domain, zone, cred_source, timeout),
                };
                updaters.push(Box::new(updater));
            }
            unknown => {
                log::error!("Unsupported DDNS provider: '{}'", unknown);
                eprintln!("Unsupported provider: {}", unknown);
                std::process::exit(1);
            }
        }
    }

    if cli.check_mode {
        // Why: empty subscriber lists and providers without remote verification (e.g. dynu)
        // must report explicit empty/skip messages instead of misleading "passed" counts.
        if updaters.is_empty() {
            log::info!("No subscribers configured; nothing to check.");
            std::process::exit(0);
        }

        let mut passed = 0usize;
        let mut skipped = 0usize;
        let mut total_failures = 0usize;
        let mut network_failures = 0usize;

        for updater in &updaters {
            let name = updater.name().to_string();
            if !updater.supports_check() {
                log::info!("Check skipped for '{}' (no remote check supported)", name);
                skipped += 1;
                continue;
            }
            match updater.check() {
                Ok(()) => {
                    log::info!("Check succeeded for '{}'", name);
                    passed += 1;
                }
                Err(UpdateError::NetworkError { provider, details }) => {
                    log::error!(
                        "Check hit transient network error for '{}': {}",
                        provider,
                        details
                    );
                    eprintln!("Temporary failure checking {}: {}", provider, details);
                    total_failures += 1;
                    network_failures += 1;
                }
                Err(err) => {
                    log::error!("Check failed for '{}': {}", name, err);
                    eprintln!("Check failed for {}: {}", name, err);
                    total_failures += 1;
                }
            }
        }

        if total_failures == 0 {
            if skipped == 0 {
                log::info!("All {} subscriber check(s) passed.", passed);
            } else {
                log::info!("Check complete: {} passed, {} skipped.", passed, skipped);
            }
            std::process::exit(0);
        } else if network_failures == total_failures {
            std::process::exit(EX_TEMPFAIL);
        } else {
            std::process::exit(1);
        }
    }

    let resolver = HttpIpResolver::new(config.ip_providers.urls.clone(), timeout);
    let state_repo = JsonStateRepository::new(config.resolve_state_path());
    let history_repo = JsonlHistoryRepository::new(config.resolve_history_path());

    let service = IpMonitorService::new(
        Box::new(resolver),
        Box::new(state_repo),
        Box::new(history_repo),
        updaters,
    );

    match service.run() {
        Ok(RunOutcome::NoChange { ip }) => {
            log::info!(
                "Execution complete: No IP change detected (current: {}).",
                ip
            );
            std::process::exit(0);
        }
        Ok(RunOutcome::Updated { ip, subscribers }) => {
            log::info!(
                "Execution complete: Successfully updated {} subscriber(s) with IP {}.",
                subscribers.len(),
                ip
            );
            if let Some(ref argv) = config.on_update_command {
                let removed_env_vars = config
                    .subscribers
                    .iter()
                    .filter_map(|s| s.credentials_env.as_deref().map(str::to_owned))
                    .collect::<Vec<_>>();
                run_on_update_command(
                    argv,
                    ip,
                    subscribers.len(),
                    DEFAULT_HOOK_TIMEOUT,
                    &removed_env_vars,
                );
            }
            std::process::exit(0);
        }
        Ok(RunOutcome::PartialFailure { ip, subscribers }) => {
            log::error!(
                "Execution finished with partial failure: IP is {}, but not all subscribers succeeded: {:?}",
                ip,
                subscribers
            );
            std::process::exit(1);
        }
        Ok(RunOutcome::AllFailed { ip, subscribers }) => {
            log::error!(
                "Execution failed: IP is {}, but all subscribers failed: {:?}",
                ip,
                subscribers
            );
            std::process::exit(1);
        }
        Err(ServiceError::Resolve(ResolveError::AllProvidersFailed(msg))) => {
            log::error!("All IP providers failed (temporary): {}", msg);
            eprintln!(
                "Temporary failure: all IP discovery providers failed: {}",
                msg
            );
            std::process::exit(EX_TEMPFAIL);
        }
        Err(e) => {
            log::error!("Service error: {}", e);
            eprintln!("Service error: {}", e);
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_run_on_update_command_times_out_and_reaps_child() {
        let argv = vec!["sleep".to_string(), "10".to_string()];
        let start = Instant::now();
        let outcome = run_on_update_command(
            &argv,
            Ipv4Addr::new(203, 0, 113, 10),
            1,
            Duration::from_millis(100),
            &[],
        );
        let elapsed = start.elapsed();

        assert_eq!(outcome, HookOutcome::TimedOut);
        assert!(
            elapsed < Duration::from_secs(2),
            "hook timeout waited {elapsed:?} for sleeping child"
        );
    }
}
