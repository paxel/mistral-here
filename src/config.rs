//! TOML configuration: global (`~/.config/mistral_here/config.toml`) is
//! overridden by project (`.mistral_here/config.toml`), which is overridden
//! by CLI flags. Lists (toolchains, mounts, env, docker_args) are concatenated
//! in that order.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Default container user name.
pub const DEFAULT_USER: &str = "ni";
/// Default network capture retention.
pub const DEFAULT_NET_RETENTION_DAYS: u32 = 90;
/// Default container memory limit; `none` removes it.
pub const DEFAULT_MEMORY: &str = "8g";

/// `None` in the config means the default limit, `none` means no limit.
fn memory_limit(memory: Option<String>) -> Option<String> {
    match memory.as_deref() {
        None => Some(DEFAULT_MEMORY.to_string()),
        Some("none") => None,
        Some(_) => memory,
    }
}

/// The JDK majors the jvm toolchain installs; the first is the default.
pub const JDKS: &[u32] = &[21, 25, 27];

/// The JDK major of the jvm toolchain, one of `JDKS`. Each major is an image
/// layer of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct Jdk(u32);

impl Jdk {
    pub fn major(self) -> u32 {
        self.0
    }

    /// The jvm layer's name in the image chain: `jvm` for the default major,
    /// so its tags stay as they were, `jvm25` and so on for the others.
    pub fn layer_name(self) -> String {
        if self == Self::default() {
            "jvm".to_string()
        } else {
            format!("jvm{}", self.0)
        }
    }
}

impl Default for Jdk {
    fn default() -> Self {
        Self(21)
    }
}

impl TryFrom<u32> for Jdk {
    type Error = String;

    fn try_from(major: u32) -> std::result::Result<Self, Self::Error> {
        if JDKS.contains(&major) {
            Ok(Self(major))
        } else {
            let allowed: Vec<String> = JDKS.iter().map(u32::to_string).collect();
            Err(format!(
                "jdk {major} is not offered; use one of {}",
                allowed.join(", ")
            ))
        }
    }
}

impl From<Jdk> for u32 {
    fn from(jdk: Jdk) -> Self {
        jdk.0
    }
}

impl fmt::Display for Jdk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for Jdk {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let major: u32 = s
            .trim()
            .parse()
            .with_context(|| format!("jdk '{s}' is not a number"))?;
        Self::try_from(major).map_err(anyhow::Error::msg)
    }
}

/// How much git is allowed to do inside the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum GitMode {
    /// `.git` is bind-mounted read-only. Kernel enforced. No ssh/gh.
    #[default]
    Ro,
    /// `.git` writable, but the `git` shim allows only local, non-history-rewriting commands.
    Commit,
    /// No restriction.
    Full,
}

impl GitMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ro => "ro",
            Self::Commit => "commit",
            Self::Full => "full",
        }
    }
}

impl fmt::Display for GitMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for GitMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "ro" => Ok(Self::Ro),
            "commit" => Ok(Self::Commit),
            "full" => Ok(Self::Full),
            other => bail!("unknown git mode '{other}' (expected ro, commit or full)"),
        }
    }
}

/// How much of a live cloud account the container may touch. Mirrors
/// `GitMode`: `none` mounts no credentials at all, `ro` mounts them behind
/// verb-allowlisting shims, `full` is unrestricted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CloudMode {
    /// No cloud credentials are mounted. Authoring and validating only.
    #[default]
    None,
    /// Credentials mounted; `kubectl`, `helm`, `terraform` and the vendor CLIs
    /// are shims that allow read verbs only.
    Ro,
    /// No restriction.
    Full,
}

impl CloudMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Ro => "ro",
            Self::Full => "full",
        }
    }
}

impl fmt::Display for CloudMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CloudMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "none" => Ok(Self::None),
            "ro" => Ok(Self::Ro),
            "full" => Ok(Self::Full),
            other => bail!("unknown cloud mode '{other}' (expected none, ro or full)"),
        }
    }
}

/// Whether egress is unrestricted or filtered by the in-container proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum NetMode {
    /// Unrestricted egress (still recorded).
    #[default]
    Full,
    /// Everything except DNS and the allowlisting proxy is dropped.
    Allowlist,
}

impl NetMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Allowlist => "allowlist",
        }
    }
}

impl fmt::Display for NetMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for NetMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "full" => Ok(Self::Full),
            "allowlist" => Ok(Self::Allowlist),
            other => bail!("unknown net mode '{other}' (expected full or allowlist)"),
        }
    }
}

/// Where the session's bearer tokens live (mmmhere-1039).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Secrets {
    /// In the container's environment, from per-run env-files.
    #[default]
    Env,
    /// In a sidecar only; the container holds placeholders.
    Proxy,
}

impl Secrets {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::Proxy => "proxy",
        }
    }
}

impl fmt::Display for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Secrets {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "env" => Ok(Self::Env),
            "proxy" => Ok(Self::Proxy),
            other => bail!("unknown secrets mode '{other}' (expected env or proxy)"),
        }
    }
}

/// The OCI runtime the session container runs under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    /// Docker's default: a container on the host kernel.
    #[default]
    Runc,
    /// Kata Containers: a microVM with its own guest kernel (native Linux only).
    Kata,
}

impl Runtime {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Runc => "runc",
            Self::Kata => "kata",
        }
    }
}

impl fmt::Display for Runtime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Runtime {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "runc" => Ok(Self::Runc),
            "kata" => Ok(Self::Kata),
            other => bail!("unknown runtime '{other}' (expected runc or kata)"),
        }
    }
}

/// Mount access mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MountMode {
    #[default]
    Ro,
    Rw,
}

/// An extra bind mount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountSpec {
    /// Host path (may start with `~`).
    pub path: String,
    #[serde(default)]
    pub mode: MountMode,
    /// Container path; defaults to the home-rewritten host path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// Host cache directories mounted into the container. Every key corresponds to
/// a `toolchain::Cache` key; unset keys use the toolchain's default path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct CachesFile {
    /// Use `~/.config/mistral_here/cache/*` instead of host caches.
    pub isolated: Option<bool>,
    pub m2: Option<String>,
    pub gradle: Option<String>,
    pub cargo: Option<String>,
    pub npm: Option<String>,
    pub uv: Option<String>,
    pub pip: Option<String>,
    pub go: Option<String>,
    #[serde(rename = "pub")]
    pub pub_cache: Option<String>,
    pub conan: Option<String>,
    pub android: Option<String>,
    /// File names inside `~/.m2` masked with an empty read-only file.
    pub m2_exclude: Option<Vec<String>>,
    /// File names inside `~/.gradle` masked with an empty read-only file.
    pub gradle_exclude: Option<Vec<String>>,
}

impl CachesFile {
    /// Configured host path for a `toolchain::Cache` key, if any.
    pub fn override_for(&self, key: &str) -> Option<&str> {
        match key {
            "m2" => self.m2.as_deref(),
            "gradle" => self.gradle.as_deref(),
            "cargo" => self.cargo.as_deref(),
            "npm" => self.npm.as_deref(),
            "uv" => self.uv.as_deref(),
            "pip" => self.pip.as_deref(),
            "go" => self.go.as_deref(),
            "pub" => self.pub_cache.as_deref(),
            "conan" => self.conan.as_deref(),
            "android" => self.android.as_deref(),
            _ => None,
        }
    }
}

/// TLS related settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TlsFile {
    /// JKS/PKCS12 trust store mounted read-only and wired via `JAVA_TOOL_OPTIONS`.
    pub truststore: Option<String>,
    pub truststore_password: Option<String>,
    /// PEM file (one certificate or a chain) added to the system bundle and
    /// handed to every client that ignores it (ADR 0009).
    pub ca: Option<String>,
}

/// `phone_dispatcher`: `true` lists the session under the project folder's
/// name, a string under that name, `false` not at all (mmhere-1057).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PhoneDispatcher {
    On(bool),
    Named(String),
}

/// On-disk representation. Every field optional so layers can be merged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ConfigFile {
    /// Custom local image, bypassing the toolchain chain entirely.
    pub image: Option<String>,
    pub user: Option<String>,
    /// Shipped toolchains to layer on the base image, in any order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub toolchains: Vec<String>,
    pub git_mode: Option<GitMode>,
    pub cloud_mode: Option<CloudMode>,
    pub net_mode: Option<NetMode>,
    /// `kata` runs the session in a Kata Containers microVM.
    pub runtime: Option<Runtime>,
    /// `proxy` keeps the bearer tokens in a sidecar, out of the container.
    pub secrets: Option<Secrets>,
    pub ssh: Option<bool>,
    pub gh: Option<bool>,
    /// Give the session a phone line to other sessions (off by default).
    pub phone: Option<bool>,
    /// List the session on the phone dispatcher and let it look up the
    /// others. Implies `phone`.
    pub phone_dispatcher: Option<PhoneDispatcher>,
    pub net_capture: Option<bool>,
    pub net_retention_days: Option<u32>,
    /// Check once a day whether a newer mistral_here or Mistral Vibe release
    /// exists, and offer it. `MISTRAL_HERE_NO_UPDATE_CHECK` overrides this.
    pub update_check: Option<bool>,
    /// `latest` or `stable` follows that channel; anything else is a pin.
    pub vibe_version: Option<String>,
    /// JDK major of the jvm toolchain, one of `JDKS`; ignored without jvm.
    pub jdk: Option<Jdk>,
    pub memory: Option<String>,
    pub cpus: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    /// Extra hosts allowed when `net_mode` is `allowlist`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub net_allow: Vec<String>,
    /// MCP servers from the host configuration that may be used here. Nothing
    /// is inherited: an MCP server is a granted capability (ADR 0007).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mcp: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub docker_args: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<MountSpec>,
    pub caches: CachesFile,
    pub tls: TlsFile,
    /// Superseded by `toolchains = ["node"]`. Kept so existing configs load.
    pub node: Option<bool>,
    /// Superseded by `toolchains = ["uv"]`. Kept so existing configs load.
    pub uv: Option<bool>,
}

/// Names of the toolchains that used to be image variants.
const LEGACY_VARIANTS: &[&str] = &["rust", "jvm"];

impl ConfigFile {
    /// Load a file; a missing file is an empty layer.
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("invalid config {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Serialize and write, creating parent directories.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        let text = toml::to_string_pretty(self).context("serializing config")?;
        fs::write(path, text).with_context(|| format!("writing {}", path.display()))
    }

    /// Overlay `other` on top of `self`: scalars from `other` win when set,
    /// lists are appended.
    #[must_use]
    pub fn merged_with(mut self, other: Self) -> Self {
        macro_rules! take {
            ($($field:ident),*) => { $( if other.$field.is_some() { self.$field = other.$field; } )* };
        }
        take!(
            image,
            user,
            git_mode,
            cloud_mode,
            net_mode,
            runtime,
            secrets,
            ssh,
            gh,
            phone,
            phone_dispatcher,
            net_capture,
            net_retention_days,
            update_check,
            vibe_version,
            jdk,
            memory,
            cpus,
            node,
            uv
        );
        self.toolchains.extend(other.toolchains);
        self.env.extend(other.env);
        self.net_allow.extend(other.net_allow);
        self.mcp.extend(other.mcp);
        self.docker_args.extend(other.docker_args);
        self.mounts.extend(other.mounts);
        macro_rules! take_sub {
            ($sub:ident: $($field:ident),*) => { $( if other.$sub.$field.is_some() { self.$sub.$field = other.$sub.$field; } )* };
        }
        take_sub!(
            caches: isolated,
            m2,
            gradle,
            cargo,
            npm,
            uv,
            pip,
            go,
            pub_cache,
            conan,
            android,
            m2_exclude,
            gradle_exclude
        );
        take_sub!(tls: truststore, truststore_password, ca);
        self
    }
}

/// Fully resolved configuration with defaults applied.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Custom image; `None` means build the toolchain chain.
    pub image: Option<String>,
    pub user: String,
    pub toolchains: Vec<String>,
    pub git_mode: GitMode,
    pub cloud_mode: CloudMode,
    pub net_mode: NetMode,
    pub runtime: Runtime,
    pub secrets: Secrets,
    pub ssh: bool,
    pub gh: bool,
    /// A phone line to other sessions.
    pub phone: bool,
    /// On the phone dispatcher (`phone_dispatcher`); implies `phone`.
    pub phone_dispatcher: bool,
    /// The name asked for on the dispatcher; `None` means the project folder's.
    pub phone_name: Option<String>,
    pub net_capture: bool,
    pub net_retention_days: u32,
    pub update_check: bool,
    pub vibe_version: String,
    /// `None` when no layer sets it: the jvm toolchain then gets the default.
    pub jdk: Option<Jdk>,
    pub memory: Option<String>,
    pub cpus: Option<f64>,
    pub env: Vec<String>,
    pub net_allow: Vec<String>,
    pub mcp: Vec<String>,
    pub docker_args: Vec<String>,
    pub mounts: Vec<MountSpec>,
    pub caches: CachesFile,
    pub caches_isolated: bool,
    pub m2_exclude: Vec<String>,
    pub gradle_exclude: Vec<String>,
    pub truststore: Option<String>,
    pub truststore_password: String,
    /// Company CA in PEM form (ADR 0009).
    pub ca: Option<String>,
    /// Notes about superseded configuration keys that were translated.
    pub legacy_notes: Vec<String>,
}

/// Translate the pre-0.1.0 keys: `image = "base"|"rust"|"jvm"` selected a
/// variant, `node`/`uv` were switches. All three are toolchains now.
fn migrate_legacy(f: &ConfigFile) -> (Option<String>, Vec<String>, Vec<String>) {
    let mut toolchains = f.toolchains.clone();
    let mut notes = Vec::new();
    let mut image = f.image.clone();
    if let Some(name) = f.image.as_deref() {
        if name == "base" {
            notes.push(
                "image = \"base\" is obsolete; the base image is the default. Remove the key"
                    .into(),
            );
            image = None;
        } else if LEGACY_VARIANTS.contains(&name) {
            notes.push(format!(
                "image = \"{name}\" is obsolete; using toolchains = [\"{name}\"] instead. Update the config or run `mistral_here --{name} --save-global`"
            ));
            toolchains.push(name.to_string());
            image = None;
        }
    }
    for (set, name) in [(f.node, "node"), (f.uv, "uv")] {
        if set == Some(true) {
            notes.push(format!(
                "{name} = true is obsolete; using toolchains = [\"{name}\"] instead"
            ));
            toolchains.push(name.to_string());
        }
    }
    (image, toolchains, notes)
}

impl From<ConfigFile> for Config {
    fn from(f: ConfigFile) -> Self {
        let (image, toolchains, legacy_notes) = migrate_legacy(&f);
        let (dispatcher, phone_name) = match &f.phone_dispatcher {
            Some(PhoneDispatcher::On(on)) => (*on, None),
            Some(PhoneDispatcher::Named(name)) => (true, Some(name.clone())),
            None => (false, None),
        };
        Self {
            image,
            user: f.user.unwrap_or_else(|| DEFAULT_USER.to_string()),
            toolchains,
            git_mode: f.git_mode.unwrap_or_default(),
            cloud_mode: f.cloud_mode.unwrap_or_default(),
            net_mode: f.net_mode.unwrap_or_default(),
            runtime: f.runtime.unwrap_or_default(),
            secrets: f.secrets.unwrap_or_default(),
            ssh: f.ssh.unwrap_or(false),
            gh: f.gh.unwrap_or(false),
            phone: f.phone.unwrap_or(false) || dispatcher,
            phone_dispatcher: dispatcher,
            phone_name,
            net_capture: f.net_capture.unwrap_or(false),
            net_retention_days: f.net_retention_days.unwrap_or(DEFAULT_NET_RETENTION_DAYS),
            update_check: f.update_check.unwrap_or(true),
            vibe_version: f.vibe_version.unwrap_or_else(|| "latest".to_string()),
            jdk: f.jdk,
            memory: memory_limit(f.memory),
            cpus: f.cpus,
            env: f.env,
            net_allow: f.net_allow,
            mcp: f.mcp,
            docker_args: f.docker_args,
            mounts: f.mounts,
            caches_isolated: f.caches.isolated.unwrap_or(false),
            m2_exclude: f.caches.m2_exclude.clone().unwrap_or_default(),
            gradle_exclude: f.caches.gradle_exclude.clone().unwrap_or_default(),
            caches: f.caches,
            truststore: f.tls.truststore,
            truststore_password: f
                .tls
                .truststore_password
                .unwrap_or_else(|| "changeit".to_string()),
            ca: f.tls.ca,
            legacy_notes,
        }
    }
}

/// The three configuration layers, kept separate so `--save` can target one.
#[derive(Debug, Clone)]
pub struct Layers {
    pub global_path: PathBuf,
    pub project_path: PathBuf,
    pub global: ConfigFile,
    pub project: ConfigFile,
}

impl Layers {
    pub fn load(global_path: PathBuf, project_path: PathBuf) -> Result<Self> {
        Ok(Self {
            global: ConfigFile::load(&global_path)?,
            project: ConfigFile::load(&project_path)?,
            global_path,
            project_path,
        })
    }

    /// Resolve global < project < `cli`.
    pub fn resolve(&self, cli: ConfigFile) -> Config {
        self.global
            .clone()
            .merged_with(self.project.clone())
            .merged_with(cli)
            .into()
    }
}

/// Set a dotted key (`caches.isolated`, `git_mode`) in a TOML file, creating
/// the file when missing. Values are parsed as TOML when possible, else
/// stored as strings.
pub fn set_key(path: &Path, key: &str, raw_value: &str) -> Result<()> {
    let mut table: toml::Table = match fs::read_to_string(path) {
        Ok(text) => text
            .parse()
            .with_context(|| format!("invalid config {}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let value = parse_value(raw_value);
    let mut parts = key.split('.').peekable();
    let mut current = &mut table;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            current.insert(part.to_string(), value);
            break;
        }
        let entry = current
            .entry(part.to_string())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        current = entry
            .as_table_mut()
            .with_context(|| format!("config key '{part}' is not a table"))?;
    }
    // Validate against the schema before writing.
    let text = toml::to_string_pretty(&table).context("serializing config")?;
    let _: ConfigFile = toml::from_str(&text).context("value rejected by config schema")?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

fn parse_value(raw: &str) -> toml::Value {
    if let Ok(b) = raw.parse::<bool>() {
        return toml::Value::Boolean(b);
    }
    if let Ok(i) = raw.parse::<i64>() {
        return toml::Value::Integer(i);
    }
    if let Ok(f) = raw.parse::<f64>() {
        return toml::Value::Float(f);
    }
    if raw.starts_with('[')
        && let Ok(v) = format!("v = {raw}").parse::<toml::Table>()
        && let Some(v) = v.get("v")
    {
        return v.clone();
    }
    toml::Value::String(raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_apply() {
        let c: Config = ConfigFile::default().into();
        assert_eq!(c.image, None);
        assert_eq!(c.toolchains, Vec::<String>::new());
        assert_eq!(c.user, "ni");
        assert_eq!(c.git_mode, GitMode::Ro);
        assert_eq!(c.cloud_mode, CloudMode::None);
        assert_eq!(c.net_mode, NetMode::Full);
        assert!(!c.net_capture, "capture is opt-in");
        assert!(c.update_check);
        assert_eq!(c.net_retention_days, 90);
        assert!(!c.ssh && !c.gh && !c.phone);
        assert_eq!(c.mcp, Vec::<String>::new());
        assert_eq!(c.truststore_password, "changeit");
        assert_eq!(c.ca, None);
        assert_eq!(c.memory.as_deref(), Some("8g"));
    }

    #[test]
    fn jdk_is_one_of_the_offered_majors_and_the_last_layer_wins() -> Result<()> {
        assert_eq!(Config::from(ConfigFile::default()).jdk, None);
        assert_eq!(Jdk::default().major(), 21);
        let global: ConfigFile = toml::from_str("jdk = 25")?;
        let project: ConfigFile = toml::from_str("jdk = 27")?;
        assert_eq!(global.jdk.map(Jdk::major), Some(25));
        let merged = global.clone().merged_with(project);
        assert_eq!(Config::from(merged).jdk.map(Jdk::major), Some(27));
        let kept = global.merged_with(ConfigFile::default());
        assert_eq!(kept.jdk.map(Jdk::major), Some(25));
        let err = toml::from_str::<ConfigFile>("jdk = 17")
            .err()
            .map_or_default(|e| e.to_string());
        assert!(
            err.contains("jdk 17 is not offered; use one of 21, 25, 27"),
            "{err}"
        );
        assert!("x".parse::<Jdk>().is_err());
        assert_eq!(" 27 ".parse::<Jdk>()?.to_string(), "27");
        assert_eq!(Jdk::default().layer_name(), "jvm");
        assert_eq!("25".parse::<Jdk>()?.layer_name(), "jvm25");
        let saved = toml::to_string(&ConfigFile {
            jdk: Some("25".parse()?),
            ..Default::default()
        })?;
        assert!(saved.contains("jdk = 25"), "{saved}");
        Ok(())
    }

    #[test]
    fn the_phone_dispatcher_is_a_phone_with_or_without_a_name() -> Result<()> {
        let on: ConfigFile = toml::from_str("phone_dispatcher = true")?;
        let c: Config = on.into();
        assert!(c.phone && c.phone_dispatcher && c.phone_name.is_none());
        let named: ConfigFile = toml::from_str("phone_dispatcher = \"test\"")?;
        let c: Config = named.clone().into();
        assert!(c.phone && c.phone_dispatcher);
        assert_eq!(c.phone_name.as_deref(), Some("test"));
        assert!(toml::to_string(&named)?.contains("phone_dispatcher = \"test\""));
        let off: Config = toml::from_str::<ConfigFile>("phone_dispatcher = false")?.into();
        assert!(!off.phone && !off.phone_dispatcher);
        Ok(())
    }

    #[test]
    fn memory_none_removes_the_limit_and_a_value_replaces_the_default() {
        let none: Config = ConfigFile {
            memory: Some("none".into()),
            ..Default::default()
        }
        .into();
        assert_eq!(none.memory, None);
        let set: Config = ConfigFile {
            memory: Some("12g".into()),
            ..Default::default()
        }
        .into();
        assert_eq!(set.memory.as_deref(), Some("12g"));
    }

    #[test]
    fn tls_ca_parses_and_project_overrides_global() {
        let global: ConfigFile = toml::from_str("[tls]\nca = \"~/g.pem\"\n").unwrap_or_default();
        let project: ConfigFile = toml::from_str("[tls]\nca = \"~/p.pem\"\n").unwrap_or_default();
        assert_eq!(global.tls.ca.as_deref(), Some("~/g.pem"));
        let layers = Layers {
            global_path: "/g".into(),
            project_path: "/p".into(),
            global,
            project,
        };
        let c = layers.resolve(ConfigFile::default());
        assert_eq!(c.ca.as_deref(), Some("~/p.pem"));
    }

    #[test]
    fn project_overrides_global_and_lists_append() {
        let global: ConfigFile = toml::from_str(
            r#"
toolchains = ["rust"]
git_mode = "commit"
env = ["A=1"]
[[mounts]]
path = "~/g"
"#,
        )
        .unwrap_or_default();
        let project: ConfigFile = toml::from_str(
            r#"
toolchains = ["jvm"]
cloud_mode = "ro"
env = ["B=2"]
mcp = ["github"]
[[mounts]]
path = "~/p"
mode = "rw"
[caches]
isolated = true
"#,
        )
        .unwrap_or_default();
        let layers = Layers {
            global_path: "/g".into(),
            project_path: "/p".into(),
            global,
            project,
        };
        let cli = ConfigFile {
            git_mode: Some(GitMode::Full),
            env: vec!["C=3".into()],
            toolchains: vec!["docs".into()],
            ..Default::default()
        };
        let c = layers.resolve(cli);
        assert_eq!(c.toolchains, vec!["rust", "jvm", "docs"]);
        assert_eq!(c.git_mode, GitMode::Full);
        assert_eq!(c.cloud_mode, CloudMode::Ro);
        assert_eq!(c.env, vec!["A=1", "B=2", "C=3"]);
        assert_eq!(c.mcp, vec!["github"]);
        assert_eq!(c.mounts.len(), 2);
        assert_eq!(c.mounts[1].mode, MountMode::Rw);
        assert!(c.caches_isolated);
    }

    #[test]
    fn legacy_keys_become_toolchains() {
        let f: ConfigFile =
            toml::from_str("node = true\nuv = true\nimage = \"rust\"\n").unwrap_or_default();
        let c: Config = f.into();
        assert_eq!(c.image, None);
        assert_eq!(c.toolchains, vec!["rust", "node", "uv"]);
        assert_eq!(c.legacy_notes.len(), 3);

        let c: Config = toml::from_str::<ConfigFile>("image = \"base\"\n")
            .unwrap_or_default()
            .into();
        assert_eq!(c.image, None);
        assert_eq!(c.toolchains, Vec::<String>::new());
        assert_eq!(c.legacy_notes.len(), 1);

        // A custom image keeps its meaning and produces no note.
        let c: Config = toml::from_str::<ConfigFile>("image = \"my/dev:latest\"\n")
            .unwrap_or_default()
            .into();
        assert_eq!(c.image.as_deref(), Some("my/dev:latest"));
        assert_eq!(c.legacy_notes, Vec::<String>::new());
    }

    #[test]
    fn shipped_examples_load_and_name_known_toolchains() -> Result<()> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
        let mut seen = 0;
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().is_none_or(|e| e != "toml") {
                continue;
            }
            let file = ConfigFile::load(&path)?;
            crate::toolchain::resolve(&file.toolchains)?;
            seen += 1;
        }
        assert_eq!(seen, 3, "examples/*.toml");
        Ok(())
    }

    #[test]
    fn unknown_keys_rejected() {
        let r: Result<ConfigFile, _> = toml::from_str("imgae = \"x\"");
        assert!(r.is_err());
        let r: Result<ConfigFile, _> = toml::from_str("[caches]\nnope = \"x\"");
        assert!(r.is_err());
    }

    #[test]
    fn modes_parse() {
        assert_eq!("ro".parse::<GitMode>().ok(), Some(GitMode::Ro));
        assert_eq!("commit".parse::<GitMode>().ok(), Some(GitMode::Commit));
        assert_eq!("full".parse::<GitMode>().ok(), Some(GitMode::Full));
        assert!("yolo".parse::<GitMode>().is_err());
        assert_eq!("none".parse::<CloudMode>().ok(), Some(CloudMode::None));
        assert_eq!("ro".parse::<CloudMode>().ok(), Some(CloudMode::Ro));
        assert!("commit".parse::<CloudMode>().is_err());
        assert_eq!("full".parse::<NetMode>().ok(), Some(NetMode::Full));
        assert_eq!(
            "allowlist".parse::<NetMode>().ok(),
            Some(NetMode::Allowlist)
        );
        assert!("none".parse::<NetMode>().is_err());
        assert_eq!("kata".parse::<Runtime>().ok(), Some(Runtime::Kata));
        assert_eq!("runc".parse::<Runtime>().ok(), Some(Runtime::Runc));
        assert!("gvisor".parse::<Runtime>().is_err());
        assert_eq!("proxy".parse::<Secrets>().ok(), Some(Secrets::Proxy));
        assert_eq!(Secrets::Proxy.to_string(), "proxy");
        assert!("vault".parse::<Secrets>().is_err());
        assert_eq!(Config::from(ConfigFile::default()).secrets, Secrets::Env);
        assert_eq!(Config::from(ConfigFile::default()).runtime, Runtime::Runc);
        let kata: ConfigFile = toml::from_str("runtime = \"kata\"").unwrap_or_default();
        assert_eq!(Config::from(kata).runtime, Runtime::Kata);
    }

    #[test]
    fn cache_overrides_are_looked_up_by_key() {
        let c = CachesFile {
            m2: Some("/opt/m2".into()),
            pub_cache: Some("/opt/pub".into()),
            ..Default::default()
        };
        assert_eq!(c.override_for("m2"), Some("/opt/m2"));
        assert_eq!(c.override_for("pub"), Some("/opt/pub"));
        assert_eq!(c.override_for("cargo"), None);
        assert_eq!(c.override_for("nope"), None);
    }

    #[test]
    fn set_key_creates_nested_and_validates() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        set_key(&path, "git_mode", "commit")?;
        set_key(&path, "caches.isolated", "true")?;
        set_key(&path, "env", r#"["A=1", "B"]"#)?;
        set_key(&path, "toolchains", r#"["rust", "docs"]"#)?;
        let f = ConfigFile::load(&path)?;
        assert_eq!(f.git_mode, Some(GitMode::Commit));
        assert_eq!(f.caches.isolated, Some(true));
        assert_eq!(f.env, vec!["A=1", "B"]);
        assert_eq!(f.toolchains, vec!["rust", "docs"]);
        assert!(set_key(&path, "git_mode", "bogus").is_err());
        assert!(set_key(&path, "nope", "1").is_err());
        Ok(())
    }

    #[test]
    fn save_round_trips() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sub").join("config.toml");
        let f = ConfigFile {
            toolchains: vec!["rust".into()],
            mounts: vec![MountSpec {
                path: "~/x".into(),
                mode: MountMode::Rw,
                target: Some("/opt/x".into()),
            }],
            ..Default::default()
        };
        f.save(&path)?;
        assert_eq!(ConfigFile::load(&path)?, f);
        Ok(())
    }
}
