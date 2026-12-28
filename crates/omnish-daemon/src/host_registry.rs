//! Registry of headless client agents registered via `HostHello`.
//!
//! A host agent is not a shell session: it is a per-user background process
//! that connects to the daemon and reports host presence. Agents are keyed
//! by `(user, normalized hostname)` so multiple users on one machine can each
//! run an agent without colliding.

use omnish_protocol::message::HostHello;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

pub type HostRegistry = Arc<Mutex<HostRegistryState>>;

#[derive(Debug, Clone)]
pub struct HostAgent {
    pub conn_id: u64,
    pub user: String,
    /// Hostname as reported by the agent.
    pub hostname: String,
    pub client_addr: Option<String>,
    pub platform: String,
    pub os_version: String,
    pub version: String,
    pub capabilities: Vec<String>,
    pub last_seen_ms: u64,
}

#[derive(Debug, Default)]
pub struct HostRegistryState {
    agents: HashMap<(String, String), HostAgent>,
}

impl HostRegistryState {
    pub fn new() -> Self {
        Self::default()
    }

    fn key(user: &str, hostname: &str) -> (String, String) {
        (
            user.trim().to_ascii_lowercase(),
            omnish_common::host::normalize_host(hostname).to_ascii_lowercase(),
        )
    }

    /// Insert or refresh an agent. Removes any stale entries bound to the same
    /// connection id (e.g. hostname changed without disconnecting first).
    pub fn register(&mut self, conn_id: u64, hello: HostHello) -> HostAgent {
        let key = Self::key(&hello.user, &hello.hostname);
        self.agents.retain(|k, v| !(v.conn_id == conn_id && *k != key));
        let agent = HostAgent {
            conn_id,
            user: hello.user,
            hostname: hello.hostname,
            client_addr: hello.client_addr,
            platform: hello.platform,
            os_version: hello.os_version,
            version: hello.version,
            capabilities: hello.capabilities,
            last_seen_ms: now_ms(),
        };
        self.agents.insert(key, agent.clone());
        agent
    }

    /// Remove every agent bound to `conn_id`. Returns the removed entries.
    pub fn remove_conn(&mut self, conn_id: u64) -> Vec<HostAgent> {
        let removed: Vec<HostAgent> = self
            .agents
            .iter()
            .filter(|(_, v)| v.conn_id == conn_id)
            .map(|(_, v)| v.clone())
            .collect();
        self.agents.retain(|_, v| v.conn_id != conn_id);
        removed
    }

    pub fn get(&self, user: &str, hostname: &str) -> Option<&HostAgent> {
        self.agents.get(&Self::key(user, hostname))
    }

    /// All agents whose hostname matches (ignoring `.local` and ASCII case).
    pub fn find_by_hostname(&self, hostname: &str) -> Vec<&HostAgent> {
        let mut found: Vec<&HostAgent> = self
            .agents
            .values()
            .filter(|a| omnish_common::host::hosts_match(&a.hostname, hostname))
            .collect();
        found.sort_by(|a, b| (a.user.as_str(), a.hostname.as_str()).cmp(&(b.user.as_str(), b.hostname.as_str())));
        found
    }

    /// All registered agents, sorted by (user, hostname) for stable output.
    pub fn list(&self) -> Vec<&HostAgent> {
        let mut all: Vec<&HostAgent> = self.agents.values().collect();
        all.sort_by(|a, b| (a.user.as_str(), a.hostname.as_str()).cmp(&(b.user.as_str(), b.hostname.as_str())));
        all
    }

    pub fn len(&self) -> usize {
        self.agents.len()
    }

    pub fn is_empty(&self) -> bool {
        self.agents.is_empty()
    }
}

pub fn new_host_registry() -> HostRegistry {
    Arc::new(Mutex::new(HostRegistryState::new()))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(user: &str, host: &str) -> HostHello {
        HostHello {
            user: user.to_string(),
            hostname: host.to_string(),
            client_addr: None,
            platform: "linux".to_string(),
            os_version: "test".to_string(),
            version: "0.9.5".to_string(),
            capabilities: Vec::new(),
        }
    }

    #[test]
    fn register_and_match_normalized_hostname() {
        let mut reg = HostRegistryState::new();
        let agent = reg.register(7, hello("huan", "MBProM4HF-3.local"));
        assert_eq!(agent.conn_id, 7);
        assert!(reg.get("huan", "mbprom4hf-3").is_some());
        assert!(reg.get("HUAN", "MBPROM4HF-3.LOCAL").is_some());
        assert_eq!(reg.find_by_hostname("mbprom4hf-3").len(), 1);
    }

    #[test]
    fn same_host_different_users_are_distinct() {
        let mut reg = HostRegistryState::new();
        reg.register(1, hello("alice", "box"));
        reg.register(2, hello("bob", "box.local"));
        assert_eq!(reg.len(), 2);
        assert_eq!(reg.get("alice", "box").unwrap().conn_id, 1);
        assert_eq!(reg.get("bob", "box").unwrap().conn_id, 2);
        assert_eq!(reg.find_by_hostname("box").len(), 2);
    }

    #[test]
    fn re_register_updates_conn_and_removes_stale_entry_for_conn() {
        let mut reg = HostRegistryState::new();
        reg.register(1, hello("huan", "box"));
        reg.register(1, hello("huan", "box2"));
        assert_eq!(reg.len(), 1);
        assert!(reg.get("huan", "box").is_none());
        assert_eq!(reg.get("huan", "box2").unwrap().conn_id, 1);

        // Heartbeat/refresh keeps a single entry.
        reg.register(2, hello("huan", "box2"));
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.get("huan", "box2").unwrap().conn_id, 2);
    }

    #[test]
    fn remove_conn_clears_only_that_connection() {
        let mut reg = HostRegistryState::new();
        reg.register(1, hello("huan", "box"));
        reg.register(2, hello("huan", "box2"));
        let removed = reg.remove_conn(1);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].hostname, "box");
        assert_eq!(reg.len(), 1);
        assert!(reg.get("huan", "box2").is_some());
    }

    #[tokio::test]
    async fn shared_registry_registers_and_clears_on_disconnect() {
        let hosts = new_host_registry();
        hosts.lock().await.register(42, hello("huan", "MBProM4HF-3.local"));
        assert_eq!(hosts.lock().await.len(), 1);
        hosts.lock().await.remove_conn(42);
        assert!(hosts.lock().await.is_empty());
    }
}
