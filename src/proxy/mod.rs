//! The secrets sidecar (mhere-1039). The session's real bearer tokens live
//! only here; the session holds placeholders. The session's root phase
//! redirects every outgoing TCP connection to this proxy, which sits in the
//! same network namespace. Connections to a host that gets a key are opened
//! with a per-session CA and their request headers get the real token; all
//! others are passed on to their original destination untouched.

pub mod ca;
pub mod http;
mod serve;
pub mod sni;

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Port the proxy listens on, on loopback of the shared network namespace.
pub const PORT: u16 = 15001;
/// Group the proxy runs as; the session's redirect skips this group's
/// connections, so the proxy's own upstream connections leave directly.
pub const GID: u32 = 65532;

/// One secret: the placeholder the session sees, the real value, and the
/// hosts (exact names) whose requests get the real value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretRule {
    pub name: String,
    pub placeholder: String,
    pub secret: String,
    pub hosts: Vec<String>,
}

/// What the host hands the sidecar, as JSON in a file only it mounts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyConfig {
    pub ca_name: String,
    pub ca_cert: String,
    pub ca_key: String,
    pub secrets: Vec<SecretRule>,
    /// The company CA (`[tls] ca`), trusted for upstream connections too.
    #[serde(default)]
    pub extra_roots: Option<String>,
}

impl ProxyConfig {
    /// The swaps for a connection to `host`; empty when the host gets no key,
    /// which means the connection is not opened up.
    pub fn swaps_for(&self, host: &str) -> Vec<http::Swap> {
        self.secrets
            .iter()
            .filter(|s| s.hosts.iter().any(|h| h.eq_ignore_ascii_case(host)))
            .map(|s| http::Swap {
                placeholder: s.placeholder.clone(),
                secret: s.secret.clone(),
            })
            .collect()
    }
}

/// `mistral_here proxy`: run the sidecar until it is stopped.
pub fn run(config: &Path, port: u16) -> Result<()> {
    let text =
        fs::read_to_string(config).with_context(|| format!("reading {}", config.display()))?;
    let cfg: ProxyConfig = serde_json::from_str(&text).context("parsing the proxy config")?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the proxy runtime")?;
    runtime.block_on(serve::serve(cfg, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_needs_a_readable_config() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let missing = run(&dir.path().join("none.json"), 0)
            .err()
            .map_or_else(String::new, |e| e.to_string());
        assert!(missing.contains("reading"), "{missing}");
        let bad = dir.path().join("bad.json");
        fs::write(&bad, "{")?;
        let broken = run(&bad, 0)
            .err()
            .map_or_else(String::new, |e| e.to_string());
        assert!(broken.contains("parsing the proxy config"), "{broken}");
        Ok(())
    }

    #[test]
    fn only_listed_hosts_get_swaps() {
        let cfg = ProxyConfig {
            ca_name: String::new(),
            ca_cert: String::new(),
            ca_key: String::new(),
            secrets: vec![SecretRule {
                name: "vibe".into(),
                placeholder: "p".into(),
                secret: "s".into(),
                hosts: vec!["api.mistral.ai".into()],
            }],
            extra_roots: None,
        };
        assert_eq!(cfg.swaps_for("API.Mistral.ai").len(), 1);
        assert_eq!(cfg.swaps_for("evil.example"), vec![]);
        assert_eq!(cfg.swaps_for("mistral.ai"), vec![]);
    }
}
