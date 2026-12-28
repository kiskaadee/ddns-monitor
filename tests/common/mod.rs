use ddns_monitor::config::CredentialSource;
use ddns_monitor::domain::errors::{HistoryError, ResolveError, StateError};
use ddns_monitor::domain::models::{HistoryEntry, IpDiscoveryResult, MonitorState};
use ddns_monitor::domain::traits::{HistoryRepository, IpResolver, StateRepository};
use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

// Why: guarantees marker files created by lazy-credential shell commands are cleaned up
// even when assertions panic mid-test, and avoids collisions across parallel test threads.
pub struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    pub fn new(prefix: &str) -> Self {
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

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn cmd_credential(val: &str) -> CredentialSource {
    CredentialSource::Command(vec!["printf".into(), "%s".into(), val.into()])
}

pub struct FakeResolver {
    pub ip: Ipv4Addr,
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

pub struct FakeStateRepo {
    state: Mutex<MonitorState>,
}

impl FakeStateRepo {
    pub fn with_last_ip(ip: Ipv4Addr) -> Self {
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

pub struct FakeHistoryRepo;

impl HistoryRepository for FakeHistoryRepo {
    fn append(&self, _entry: &HistoryEntry) -> Result<(), HistoryError> {
        Ok(())
    }
}
