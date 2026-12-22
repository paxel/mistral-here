//! Host-side directory layout and host→container path rewriting.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Directory name used below `~/.config` and inside projects.
pub const TOOL_DIR_NAME: &str = "mistral_here";
/// Per-project configuration directory name.
pub const PROJECT_DIR_NAME: &str = ".mistral_here";

/// Resolved host-side locations used by the tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPaths {
    /// The user's home directory on the host.
    pub home: PathBuf,
    /// `~/.config/mistral_here`.
    pub config_dir: PathBuf,
    /// `$XDG_CACHE_HOME`, default `~/.cache`.
    pub cache_home: PathBuf,
}

impl HostPaths {
    /// Resolve from environment (`HOME`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`).
    pub fn from_env() -> Result<Self> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .context("HOME is not set or not absolute")?;
        let config_base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        let cache_home = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute());
        let mut paths = Self::new(home, config_base.join(TOOL_DIR_NAME));
        if let Some(cache_home) = cache_home {
            paths.cache_home = cache_home;
        }
        Ok(paths)
    }

    /// Build from explicit values (tests); the cache home is `~/.cache`.
    pub fn new(home: PathBuf, config_dir: PathBuf) -> Self {
        let cache_home = home.join(".cache");
        Self {
            home,
            config_dir,
            cache_home,
        }
    }

    /// The host directory holding every session's `/tmp`. On disk below the
    /// cache home, never in the host's `/tmp`, which is a RAM-backed tmpfs on
    /// many systems.
    pub fn session_tmp_root(&self) -> PathBuf {
        self.cache_home.join(TOOL_DIR_NAME).join("tmp")
    }

    /// The host directory holding every running session's phone mailbox.
    pub fn phone_root(&self) -> PathBuf {
        self.cache_home.join(TOOL_DIR_NAME).join("phone")
    }

    /// Global `config.toml`.
    pub fn global_config(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// Persistent container-side `~/.vibe` directory.
    pub fn container_home(&self) -> PathBuf {
        self.config_dir.join("home")
    }

    /// One project's own part of `~/.vibe` (transcripts, prompt history and
    /// the like), keyed by the container path of the project.
    pub fn project_state(&self, key: &str) -> PathBuf {
        self.config_dir.join("state").join(key)
    }

    /// File holding `MISTRAL_API_KEY=...` in docker `--env-file` format.
    pub fn token_file(&self) -> PathBuf {
        self.config_dir.join("token")
    }

    /// Global user Dockerfile layer.
    pub fn user_dockerfile(&self) -> PathBuf {
        self.config_dir.join("Dockerfile")
    }

    /// Where network captures and summaries land.
    pub fn net_log_dir(&self) -> PathBuf {
        self.config_dir.join("logs").join("net")
    }

    /// Isolated cache root used when `caches.isolated = true`.
    /// Generated plugin directory (skills + language server declarations).
    pub fn plugin_dir(&self) -> PathBuf {
        self.config_dir.join("plugin")
    }

    /// Per-session directory the container writes its capture into. Only this
    /// directory is mounted, so a session can never read another session's
    /// capture (ADR 0008).
    pub fn net_out_dir(&self, session_id: &str) -> PathBuf {
        self.config_dir.join("logs").join("out").join(session_id)
    }

    /// Per-session directory holding the network summaries this project may
    /// read. Per session, so two concurrent runs cannot clear each other's
    /// mount source.
    pub fn net_view_dir(&self, session_id: &str) -> PathBuf {
        self.config_dir.join("logs").join("view").join(session_id)
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.config_dir.join("cache")
    }

    /// The seccomp profile written before a run that needs one (ADR 0010).
    /// Not per session: its content depends on the binary only.
    pub fn seccomp_file(&self) -> PathBuf {
        self.config_dir.join("seccomp.json")
    }

    /// Expand a leading `~` or `~/` to the host home directory.
    pub fn expand_tilde(&self, raw: &str) -> PathBuf {
        if raw == "~" {
            return self.home.clone();
        }
        if let Some(rest) = raw.strip_prefix("~/") {
            return self.home.join(rest);
        }
        PathBuf::from(raw)
    }
}

/// Rewrites host paths under the host home to the container home.
///
/// `/home/axel/data/x` becomes `/home/ni/data/x`; paths outside the host home
/// are returned unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathRewriter {
    host_home: PathBuf,
    container_home: PathBuf,
}

impl PathRewriter {
    pub fn new(host_home: impl Into<PathBuf>, container_user: &str) -> Self {
        Self {
            host_home: host_home.into(),
            container_home: PathBuf::from("/home").join(container_user),
        }
    }

    /// Container home directory (`/home/<user>`).
    pub fn container_home(&self) -> &Path {
        &self.container_home
    }

    /// Rewrite a single absolute host path.
    pub fn rewrite(&self, host_path: &Path) -> PathBuf {
        match host_path.strip_prefix(&self.host_home) {
            Ok(rel) => self.container_home.join(rel),
            Err(_) => host_path.to_path_buf(),
        }
    }

    /// Rewrite every occurrence of the host home prefix inside text content
    /// (used for seeded config files that embed absolute paths).
    pub fn rewrite_text(&self, text: &str) -> String {
        let host = self.host_home.to_string_lossy();
        let container = self.container_home.to_string_lossy();
        if host == container {
            return text.to_string();
        }
        text.replace(host.as_ref(), container.as_ref())
    }
}

/// Locate the project directory (`.mistral_here`) for a working directory.
pub fn project_dir(cwd: &Path) -> PathBuf {
    cwd.join(PROJECT_DIR_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewriter() -> PathRewriter {
        PathRewriter::new("/home/axel", "ni")
    }

    #[test]
    fn rewrites_paths_under_home() {
        let out = rewriter().rewrite(Path::new("/home/axel/data/development/foo"));
        assert_eq!(out, PathBuf::from("/home/ni/data/development/foo"));
    }

    #[test]
    fn keeps_paths_outside_home() {
        let out = rewriter().rewrite(Path::new("/srv/repo"));
        assert_eq!(out, PathBuf::from("/srv/repo"));
    }

    #[test]
    fn does_not_rewrite_sibling_prefix() {
        // `/home/axel2` must not be treated as inside `/home/axel`.
        let out = rewriter().rewrite(Path::new("/home/axel2/x"));
        assert_eq!(out, PathBuf::from("/home/axel2/x"));
    }

    #[test]
    fn home_itself_maps_to_container_home() {
        assert_eq!(
            rewriter().rewrite(Path::new("/home/axel")),
            PathBuf::from("/home/ni")
        );
    }

    #[test]
    fn rewrites_text_occurrences() {
        let text = r#"{"cmd":"/home/axel/.vibe/plugins/x","other":"/opt/y"}"#;
        assert_eq!(
            rewriter().rewrite_text(text),
            r#"{"cmd":"/home/ni/.vibe/plugins/x","other":"/opt/y"}"#
        );
    }

    #[test]
    fn same_user_text_is_untouched() {
        let r = PathRewriter::new("/home/axel", "axel");
        assert_eq!(r.rewrite_text("/home/axel/x"), "/home/axel/x");
    }

    #[test]
    fn expands_tilde() {
        let hp = HostPaths::new(
            "/home/axel".into(),
            "/home/axel/.config/mistral_here".into(),
        );
        assert_eq!(hp.expand_tilde("~/.m2"), PathBuf::from("/home/axel/.m2"));
        assert_eq!(hp.expand_tilde("~"), PathBuf::from("/home/axel"));
        assert_eq!(hp.expand_tilde("/abs"), PathBuf::from("/abs"));
        assert_eq!(hp.expand_tilde("~x"), PathBuf::from("~x"));
    }

    #[test]
    fn every_file_lives_in_the_config_dir() {
        let p = HostPaths::new("/h".into(), "/h/.config/mistral_here".into());
        assert_eq!(
            p.global_config(),
            PathBuf::from("/h/.config/mistral_here/config.toml")
        );
        assert_eq!(
            p.token_file(),
            PathBuf::from("/h/.config/mistral_here/token")
        );
        assert_eq!(
            p.user_dockerfile(),
            PathBuf::from("/h/.config/mistral_here/Dockerfile")
        );
        assert_eq!(
            project_dir(Path::new("/w")),
            PathBuf::from("/w/.mistral_here")
        );
    }
}
