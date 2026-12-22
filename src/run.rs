//! Turn resolved config + host facts into a `RunSpec` (pure) and execute it.

use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::{CloudMode, Config, GitMode, MountMode, NetMode, Runtime, Secrets};
use crate::docker::{Docker, Mount, RunSpec, uses_host_network};
use crate::git::GitLayout;
use crate::image::{self, BuildPolicy, Builder, Identity, short_hash};
use crate::paths::{HostPaths, PathRewriter, project_dir};
use crate::session::{MountInfo, SessionInfo, new_session_id, printable_session_id, sanitize_name};
use crate::toolchain::{self, Toolchain};

/// Container-side path of the host net log directory.
pub const NET_OUT_DIR: &str = "/var/log/mistral_here_out";
/// Container-side path, relative to the container home, of the read-only view
/// of this project's network summaries. The captures themselves stay out: they
/// hold request headers and would leak credentials from earlier sessions.
pub const NET_VIEW_DIR: &str = ".mistral_here/net";
/// Container-side path of a forwarded ssh agent socket.
pub const SSH_AGENT_PATH: &str = "/run/mistral_here/ssh-agent";
/// Where `[tls] ca` is mounted: the directory `update-ca-certificates` scans
/// in the root phase (ADR 0009).
pub const CA_CRT: &str = "/usr/local/share/ca-certificates/mistral_here.crt";
/// The merged system bundle after `update-ca-certificates`: company CA plus
/// the public roots. Clients that ignore the bundle are pointed here.
pub const CA_BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";

/// The host's ssh agent, as `ssh-add -l` answers for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SshAgent {
    /// It holds at least one key.
    Keys,
    /// It answers but holds no key.
    NoKeys,
    /// Nothing answers on the socket.
    Unreachable,
    /// Not asked, or `ssh-add` is missing or gave no known answer.
    #[default]
    Unchecked,
}

impl SshAgent {
    /// Run `ssh-add -l` (or a stand-in) and read its exit code: 0 keys, 1 no
    /// keys, 2 no agent.
    fn ask(command: &mut std::process::Command) -> Self {
        match command
            .stdin(std::process::Stdio::null())
            .output()
            .ok()
            .and_then(|out| out.status.code())
        {
            Some(0) => Self::Keys,
            Some(1) => Self::NoKeys,
            Some(2) => Self::Unreachable,
            _ => Self::Unchecked,
        }
    }
}

/// Facts about the host gathered before assembly (kept separate for tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostFacts {
    pub cwd: PathBuf,
    pub uid: u32,
    pub gid: u32,
    pub tty: bool,
    pub gitconfig: Option<PathBuf>,
    /// The host's global git ignore file (`$XDG_CONFIG_HOME/git/ignore`).
    pub gitignore: Option<PathBuf>,
    pub ssh_auth_sock: Option<PathBuf>,
    /// `SSH_AUTH_SOCK` when it is set but names no file, so the `--ssh` note
    /// can say so instead of "not set".
    pub ssh_auth_sock_missing: Option<PathBuf>,
    /// What `ssh-add -l` on the host says about the agent behind
    /// `ssh_auth_sock`; only asked when `--ssh` is requested in `full` mode.
    pub ssh_agent: SshAgent,
    pub known_hosts: Option<PathBuf>,
    /// Token from `gh auth token` on the host (keyring-backed logins keep it
    /// out of `hosts.yml`); only gathered when `gh` is requested in `full` mode.
    pub gh_token: Option<String>,
    pub token_file: Option<PathBuf>,
    /// Absolute host path of an empty file used to mask excluded cache files.
    pub empty_file: PathBuf,
    /// Credential directories of the shipped cloud toolchains that exist on
    /// this host. Gathered here so `assemble` stays pure.
    pub cloud_dirs: Vec<PathBuf>,
    /// Whether earlier summaries of this project exist to show.
    pub net_view: bool,
    /// Whether Mistral has an earlier conversation of this project to resume.
    pub has_conversation: bool,
    /// What the host offers for `runtime = "kata"`; only gathered when asked for.
    pub kata: KataHost,
    /// This binary, when it can run in a Linux sidecar (`secrets = "proxy"`).
    pub exe: Option<PathBuf>,
}

/// What the host offers for the Kata Containers runtime.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KataHost {
    /// Linux on its own kernel: not macOS, not WSL.
    pub native_linux: bool,
    /// `/dev/kvm` exists.
    pub kvm: bool,
    /// The name `docker run --runtime` takes: a runtime registered in the
    /// daemon whose name contains `kata`, else the shim's full name when
    /// `containerd-shim-kata-v2` is on `PATH`.
    pub runtime: Option<String>,
}

/// The shim name docker accepts without any daemon configuration.
pub const KATA_SHIM_RUNTIME: &str = "io.containerd.kata.v2";

impl KataHost {
    fn gather() -> Self {
        let wsl = std::env::var_os("WSL_DISTRO_NAME").is_some()
            || fs::read_to_string("/proc/sys/kernel/osrelease")
                .is_ok_and(|r| r.to_lowercase().contains("microsoft"));
        Self {
            native_linux: cfg!(target_os = "linux") && !wsl,
            kvm: Path::new("/dev/kvm").exists(),
            runtime: registered_kata_runtime().or_else(|| {
                on_path("containerd-shim-kata-v2").then(|| KATA_SHIM_RUNTIME.to_string())
            }),
        }
    }
}

/// A runtime registered in the docker daemon whose name contains `kata`.
fn registered_kata_runtime() -> Option<String> {
    let json = Docker::default()
        .output(&["info", "--format", "{{json .Runtimes}}"])
        .ok()?;
    kata_runtime_in(&json)
}

/// The first key of `docker info`'s runtime map that names Kata.
pub fn kata_runtime_in(json: &str) -> Option<String> {
    let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(json).ok()?;
    map.keys().find(|k| k.contains("kata")).cloned()
}

/// Whether an executable named `name` is in a directory of `PATH`.
fn on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
}

/// `--runtime` for the session container, or why the requested runtime
/// cannot be used. A requested microVM is never silently replaced by runc.
fn session_runtime(cfg: &Config, kata: &KataHost) -> Result<Option<String>> {
    if cfg.runtime == Runtime::Runc {
        return Ok(None);
    }
    if !kata.native_linux {
        bail!(
            "runtime 'kata' needs native Linux; WSL and macOS are not supported. Use --runtime runc"
        );
    }
    if !kata.kvm {
        bail!("runtime 'kata' needs /dev/kvm: enable hardware virtualization (KVM) on this host");
    }
    let Some(name) = &kata.runtime else {
        bail!(
            "runtime 'kata' needs Kata Containers: install it so containerd-shim-kata-v2 is on PATH, or register it under \"runtimes\" in /etc/docker/daemon.json"
        );
    };
    Ok(Some(name.clone()))
}

impl HostFacts {
    pub fn gather(paths: &HostPaths, cfg: &Config) -> Result<Self> {
        let cwd = std::env::current_dir().context("reading current directory")?;
        let (uid, gid) = process_ids()?;
        let exists = |p: PathBuf| p.exists().then_some(p);
        let (ssh_auth_sock, ssh_auth_sock_missing) =
            match std::env::var_os("SSH_AUTH_SOCK").map(PathBuf::from) {
                Some(p) if p.exists() => (Some(p), None),
                other => (None, other),
            };
        let ssh_agent = match &ssh_auth_sock {
            Some(sock) if cfg.ssh && cfg.git_mode == GitMode::Full => SshAgent::ask(
                std::process::Command::new("ssh-add")
                    .arg("-l")
                    .env("SSH_AUTH_SOCK", sock),
            ),
            _ => SshAgent::Unchecked,
        };
        let empty_file = paths.config_dir.join("empty");
        let conversation = crate::state::has_project_conversation(
            paths,
            &PathRewriter::new(&paths.home, &cfg.user).rewrite(&cwd),
        );
        Ok(Self {
            cwd,
            uid,
            gid,
            tty: std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
            gitconfig: exists(paths.home.join(".gitconfig")),
            gitignore: exists(
                crate::init::xdg_config_home(paths)
                    .join("git")
                    .join("ignore"),
            ),
            ssh_auth_sock,
            ssh_agent,
            ssh_auth_sock_missing,
            known_hosts: exists(paths.home.join(".ssh").join("known_hosts")),
            gh_token: (cfg.gh && cfg.git_mode == GitMode::Full)
                .then(host_gh_token)
                .flatten(),
            token_file: exists(paths.token_file()),
            empty_file,
            net_view: true,
            has_conversation: conversation,
            kata: if cfg.runtime == Runtime::Kata {
                KataHost::gather()
            } else {
                KataHost::default()
            },
            exe: (cfg.secrets == Secrets::Proxy && cfg!(target_os = "linux"))
                .then(|| std::env::current_exe().ok())
                .flatten(),
            cloud_dirs: toolchain::TOOLCHAINS
                .iter()
                .flat_map(|t| t.credentials.iter())
                .map(|(host, _)| paths.expand_tilde(host))
                .filter(|p| p.exists())
                .collect(),
        })
    }
}

/// The directory name Mistral Vibe keeps a project's conversations under:
/// the absolute path with every character other than a letter or a digit
/// replaced by `-`.
pub fn vibe_project_dir_name(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Whether `vibe_home` (the container's `~/.vibe`) holds a saved session.
/// Vibe keeps sessions under `logs/session/unified/<id>/`; any of them means
/// `--continue` has something to resume.
pub fn has_conversation(vibe_home: &Path, _cwd: &Path) -> bool {
    let dir = vibe_home.join("logs").join("session").join("unified");
    fs::read_dir(dir).is_ok_and(|entries| entries.flatten().next().is_some())
}

/// Vibe's resume flags without anything to resume: `--continue`/`-c`, and
/// `--resume` without a session id, are dropped so a fresh session
/// starts. Returns the arguments and whether a flag was dropped.
pub fn drop_resume(args: &[String], has_conversation: bool) -> (Vec<String>, bool) {
    if has_conversation {
        return (args.to_vec(), false);
    }
    let mut kept = Vec::with_capacity(args.len());
    let mut dropped = false;
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--continue" | "-c" => dropped = true,
            "--resume" | "-r" => {
                // `--resume <id>` names a session: vibe decides about that one.
                match it.peek() {
                    Some(next) if !next.starts_with('-') => kept.push(a.clone()),
                    _ => dropped = true,
                }
            }
            _ => kept.push(a.clone()),
        }
    }
    (kept, dropped)
}

/// `req`'s vibe arguments, with resume flags dropped (and a note) when
/// there is nothing to resume.
fn resume_args(req: &RunRequest, facts: &HostFacts, warnings: &mut Vec<String>) -> Vec<String> {
    let (args, dropped) = drop_resume(&req.vibe_args, facts.has_conversation);
    if dropped {
        warnings.push(
            "no earlier conversation in this project to resume; starting a fresh session".into(),
        );
    }
    args
}

/// `gh auth token` on the host, if gh is installed and logged in.
fn host_gh_token() -> Option<String> {
    let out = std::process::Command::new("gh")
        .args(["auth", "token"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!t.is_empty()).then_some(t)
}

/// Per-run env-file carrying `GH_TOKEN`; written 0600 before and removed after the run.
pub fn gh_env_file(paths: &HostPaths, session_id: &str) -> PathBuf {
    paths.config_dir.join(format!("gh-{session_id}.env"))
}

/// Effective uid/gid of the calling process (`id -u` / `id -g`), so container
/// files are owned by whoever runs the tool — never derived from directory
/// ownership.
pub fn process_ids() -> Result<(u32, u32)> {
    let read = |flag: &str| -> Result<u32> {
        let out = std::process::Command::new("id")
            .arg(flag)
            .output()
            .with_context(|| format!("running id {flag}"))?;
        if !out.status.success() {
            bail!("id {flag} failed");
        }
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .with_context(|| format!("unexpected output from id {flag}"))
    };
    Ok((read("-u")?, read("-g")?))
}

/// What the caller wants beyond config.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunRequest {
    pub yolo: bool,
    pub i_know: bool,
    pub vibe_args: Vec<String>,
    pub image_tag: String,
    pub session_id: String,
    /// Enabled toolchains in build order, as resolved by `toolchain::resolve`.
    pub toolchains: Vec<&'static Toolchain>,
    /// MCP servers found in the host configuration and granted for this run.
    pub mcp: Vec<String>,
    /// The granted MCP server entries of the host's `~/.vibe/config.toml`, in
    /// Vibe's `mcp_servers` shape, to pass to the container as `VIBE_MCP_SERVERS`.
    pub mcp_servers: Vec<serde_json::Value>,
    /// This session's phone number (`phone::new_number`); empty for no line.
    pub phone: String,
    /// The name this session got on the phone dispatcher; empty when it is not
    /// listed (mmhere-1057).
    pub phone_name: String,
    /// The secrets sidecar of this session (`secrets = "proxy"`).
    pub proxy: Option<ProxyPlan>,
}

/// What a `secrets = "proxy"` session gets instead of its tokens (mmmhere-1039).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyPlan {
    /// Name of the sidecar container whose network namespace the session joins.
    pub sidecar: String,
    /// `(variable, placeholder)`: set in the session instead of the real value.
    pub placeholders: Vec<(String, String)>,
    /// Host file with the session CA, and the company CA after it.
    pub ca_file: PathBuf,
    /// Host file with the sidecar's configuration, real tokens included.
    pub config_file: PathBuf,
}

/// Hosts whose requests get the Mistral API key.
pub const MISTRAL_HOSTS: &[&str] = &["api.mistral.ai", "chat.mistral.ai", "auth.mistral.ai"];
/// Hosts whose requests get the GitHub token.
pub const GITHUB_HOSTS: &[&str] = &["api.github.com", "github.com", "uploads.github.com"];
/// Hosts whose requests get the twg token.
pub const TWG_HOSTS: &[&str] = &["api.atlassian.com", "teamwork-graph.atlassian.com"];
/// Where the sidecar finds this binary and its configuration.
const SIDECAR_EXE: &str = "/usr/local/lib/mistral_here/mistral_here-proxy";
const SIDECAR_CONFIG: &str = "/run/mistral_here/proxy.json";

/// A placeholder for `real`: its prefix up to the last `-` or `_` among the
/// first 20 characters (`mistral-test-`, `gho_`), so clients that look at the
/// shape accept it, then random hex.
pub fn placeholder_for(real: &str, random_hex: &str) -> String {
    let cut = real
        .char_indices()
        .take(20)
        .filter(|(_, c)| *c == '-' || *c == '_')
        .map(|(i, _)| i.saturating_add(1))
        .last()
        .unwrap_or(0);
    format!("{}{random_hex}", real.get(..cut).unwrap_or_default())
}

/// Random hex from the OS.
fn random_hex(bytes: usize) -> Result<String> {
    use std::io::Read;
    let mut buf = vec![0u8; bytes];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .context("reading /dev/urandom")?;
    Ok(hex::encode(buf))
}

/// Collect the session's tokens and give each a placeholder: Mistral's token
/// file, the gh token when gh is granted, and `TWG_TOKEN` from the host
/// environment when twg is enabled.
pub fn proxy_plan(
    paths: &HostPaths,
    cfg: &Config,
    facts: &HostFacts,
    req: &RunRequest,
) -> Result<(ProxyPlan, Vec<crate::proxy::SecretRule>)> {
    let mut found: Vec<(String, String, &[&str])> = Vec::new();
    if let Some(tf) = &facts.token_file {
        let text = fs::read_to_string(tf).with_context(|| format!("reading {}", tf.display()))?;
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=')
                && !k.trim().is_empty()
                && !v.trim().is_empty()
            {
                found.push((k.trim().to_string(), v.trim().to_string(), MISTRAL_HOSTS));
            }
        }
    }
    if cfg.gh
        && cfg.git_mode == GitMode::Full
        && let Some(t) = &facts.gh_token
    {
        found.push(("GH_TOKEN".into(), t.clone(), GITHUB_HOSTS));
    }
    if req.toolchains.iter().any(|t| t.name == "twg")
        && let Ok(t) = std::env::var("TWG_TOKEN")
        && !t.is_empty()
    {
        found.push(("TWG_TOKEN".into(), t, TWG_HOSTS));
    }
    let mut rules = Vec::new();
    for (name, secret, hosts) in found {
        rules.push(crate::proxy::SecretRule {
            placeholder: placeholder_for(&secret, &random_hex(20)?),
            name,
            secret,
            hosts: hosts.iter().map(|h| (*h).to_string()).collect(),
        });
    }
    let dir = paths.config_dir.join("secrets").join(&req.session_id);
    let plan = ProxyPlan {
        sidecar: format!("{}-secrets", container_name(&facts.cwd, &req.session_id)),
        placeholders: rules
            .iter()
            .map(|r| (r.name.clone(), r.placeholder.clone()))
            .collect(),
        ca_file: dir.join("ca.pem"),
        config_file: dir.join("proxy.json"),
    };
    Ok((plan, rules))
}

/// Turn the session into a proxy session: no token files, placeholders in
/// the environment, the session CA trusted, and the sidecar's network
/// namespace, whose outgoing TCP the root phase redirects to the proxy.
fn proxy_session(
    cfg: &Config,
    facts: &HostFacts,
    plan: &ProxyPlan,
    spec: &mut RunSpec,
) -> Result<()> {
    if facts.exe.is_none() {
        bail!("secrets 'proxy' needs mistral_here running on Linux: the sidecar runs this binary");
    }
    if uses_host_network(&cfg.docker_args)
        || cfg.docker_args.iter().any(|a| {
            a == "--network"
                || a == "--net"
                || a.starts_with("--network=")
                || a.starts_with("--net=")
        })
    {
        bail!("secrets 'proxy' sets the network itself; remove --network from docker_args");
    }
    spec.network = Some(format!("container:{}", plan.sidecar));
    spec.env_files.clear();
    spec.env
        .retain(|(k, _)| !plan.placeholders.iter().any(|(p, _)| p == k));
    spec.env.extend(plan.placeholders.iter().cloned());
    spec.mounts.retain(|m| m.container != Path::new(CA_CRT));
    spec.mounts.push(Mount::ro(&plan.ca_file, CA_CRT));
    for (k, v) in CA_ENV {
        if !spec.env.iter().any(|(e, _)| e == k) {
            spec.env.push(((*k).to_string(), (*v).to_string()));
        }
    }
    if !spec.extra_caps.iter().any(|c| c == "NET_ADMIN") {
        spec.extra_caps.push("NET_ADMIN".into());
    }
    spec.env.extend([
        ("MH_SECRETS_MODE".to_string(), "proxy".to_string()),
        ("MH_PROXY_PORT".to_string(), crate::proxy::PORT.to_string()),
        ("MH_PROXY_GID".to_string(), crate::proxy::GID.to_string()),
    ]);
    Ok(())
}

/// `docker run` arguments of the sidecar: this binary and its configuration
/// mounted read-only into the session's image, no capabilities, the proxy's
/// group, always the default runtime.
pub fn sidecar_args(facts: &HostFacts, req: &RunRequest, plan: &ProxyPlan) -> Vec<String> {
    let exe = facts
        .exe
        .as_ref()
        .map_or_else(String::new, |p| p.display().to_string());
    [
        "run",
        "-d",
        "--rm",
        "--name",
        &plan.sidecar,
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--user",
        &format!("{}:{}", facts.uid, crate::proxy::GID),
        "--read-only",
        "--pids-limit",
        "256",
        "--memory",
        "256m",
        "-e",
        "HOME=/tmp",
        "-v",
        &format!("{exe}:{SIDECAR_EXE}:ro"),
        "-v",
        &format!("{}:{SIDECAR_CONFIG}:ro", plan.config_file.display()),
        "--entrypoint",
        SIDECAR_EXE,
        &req.image_tag,
        "proxy",
        "--config",
        SIDECAR_CONFIG,
    ]
    .iter()
    .map(ToString::to_string)
    .collect()
}

/// A running sidecar; removed, with its files, when dropped.
struct Sidecar {
    docker: Docker,
    name: String,
    dir: PathBuf,
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        let _ = self.docker.output(&["rm", "-f", &self.name]);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Write the CA and the sidecar's configuration (0600, in a 0700 directory)
/// and start the sidecar. A sidecar that does not start stops the session:
/// it never falls back to tokens in the container.
fn start_sidecar(
    docker: &Docker,
    cfg: &Config,
    paths: &HostPaths,
    facts: &HostFacts,
    req: &RunRequest,
    plan: &ProxyPlan,
    rules: Vec<crate::proxy::SecretRule>,
) -> Result<Sidecar> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = plan
        .config_file
        .parent()
        .map_or_else(|| paths.config_dir.clone(), Path::to_path_buf);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    let guard = Sidecar {
        docker: docker.clone(),
        name: plan.sidecar.clone(),
        dir: dir.clone(),
    };
    let ca = crate::proxy::ca::new_ca(&req.session_id)?;
    let company = match &cfg.ca {
        Some(c) => Some(
            fs::read_to_string(paths.expand_tilde(c))
                .with_context(|| format!("reading the company CA {c}"))?,
        ),
        None => None,
    };
    let bundle = format!("{}{}", ca.cert_pem, company.clone().unwrap_or_default());
    fs::write(&plan.ca_file, bundle)
        .with_context(|| format!("writing {}", plan.ca_file.display()))?;
    let config = crate::proxy::ProxyConfig {
        ca_name: ca.name,
        ca_cert: ca.cert_pem,
        ca_key: ca.key_pem,
        secrets: rules,
        extra_roots: company,
    };
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&plan.config_file)
        .with_context(|| format!("creating {}", plan.config_file.display()))?;
    std::io::Write::write_all(
        &mut f,
        serde_json::to_string(&config)
            .context("serializing the proxy config")?
            .as_bytes(),
    )?;
    drop(f);
    let args = sidecar_args(facts, req, plan);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    docker
        .output(&refs)
        .context("starting the secrets sidecar; the session does not start without it")?;
    Ok(guard)
}

/// Assembly output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assembled {
    pub spec: RunSpec,
    pub info: SessionInfo,
    pub warnings: Vec<String>,
}

/// Pure assembly of the docker invocation.
pub fn assemble(
    cfg: &Config,
    paths: &HostPaths,
    facts: &HostFacts,
    git: &GitLayout,
    req: &RunRequest,
) -> Result<Assembled> {
    refuse_yolo_with_full_modes(cfg, req)?;
    let runtime = session_runtime(cfg, &facts.kata)?;
    let Some(token_file) = facts.token_file.clone() else {
        bail!(
            "no token at {}; run `mistral_here init` first",
            paths.token_file().display()
        );
    };
    let rw = PathRewriter::new(&paths.home, &cfg.user);
    let chome = rw.container_home().to_path_buf();
    let mut warnings = cfg.legacy_notes.clone();
    let mut mounts = Vec::new();
    let mut env: Vec<(String, String)> = Vec::new();

    let cwd_c = rw.rewrite(&facts.cwd);
    mounts.push(Mount::rw(&facts.cwd, &cwd_c));

    if cfg.git_mode == GitMode::Ro {
        for dir in &git.protected_dirs {
            mounts.push(Mount::ro(dir, rw.rewrite(dir)));
        }
    }
    warnings.extend(git.notes.iter().cloned());

    mounts.push(Mount::rw(paths.container_home(), chome.join(".vibe")));
    mounts.extend(crate::state::mounts(paths, &cwd_c, &chome.join(".vibe")));
    if let Some(gc) = &facts.gitconfig {
        mounts.push(Mount::ro(gc, chome.join(".gitconfig")));
    }
    if let Some(gi) = &facts.gitignore {
        mount_git_ignore(gi, &chome, &mut mounts, &mut env);
    }

    let net_capture = add_net_capture(cfg, paths, req, &mut mounts, &mut warnings);

    add_bundled_mounts(cfg, paths, facts, req, &chome, &mut mounts, &mut env);
    add_extra_mounts(cfg, paths, &rw, &mut mounts);
    add_cache_mounts(
        cfg,
        paths,
        facts,
        &rw,
        &req.toolchains,
        &mut mounts,
        &mut warnings,
    );
    add_truststore(cfg, paths, &chome, &mut mounts, &mut env);
    add_ca(cfg, paths, &mut mounts, &mut env);
    let (needs, seccomp, volumes) = run_shape(paths, facts, req, &chome);
    add_containers(facts, req, &mut env);

    let (ssh, gh) = add_ssh_gh(cfg, facts, &chome, &mut mounts, &mut env, &mut warnings);
    add_cloud_credentials(
        cfg,
        paths,
        facts,
        &chome,
        &req.toolchains,
        &mut mounts,
        &mut warnings,
    );

    add_net_allowlist(cfg, &req.toolchains, &mut env, &mut warnings);
    add_jdk_note(cfg, &req.toolchains, &mut warnings);
    let env_passthrough = add_env(cfg, facts, req, &chome, net_capture, &mut env);

    let info = session_info(cfg, facts, req, &cwd_c, &mounts, net_capture, ssh, gh);
    env.push((
        "MISTRAL_HERE_SESSION_INFO".into(),
        serde_json::to_string(&info).context("serializing session info")?,
    ));
    add_mcp_grants(req, &chome, &mut env);

    let vibe_args = resume_args(req, facts, &mut warnings);
    let command = vibe_command(req, &vibe_args, facts.tty);
    let mut spec = RunSpec {
        image: req.image_tag.clone(),
        container_name: container_name(&facts.cwd, &req.session_id),
        hostname: "mistral-here".into(),
        workdir: cwd_c,
        mounts,
        env,
        env_passthrough,
        env_files: env_files(token_file, gh.then(|| gh_env_file(paths, &req.session_id))),
        memory: cfg.memory.clone(),
        cpus: cfg.cpus.map(|c| c.to_string()),
        extra_caps: extra_caps(cfg),
        extra_args: cfg.docker_args.clone(),
        allow_new_privileges: needs.allow_new_privileges,
        apparmor_unconfined: needs.apparmor_unconfined,
        system_paths_unconfined: needs.system_paths_unconfined,
        devices: needs.devices.iter().map(ToString::to_string).collect(),
        seccomp,
        volumes,
        runtime,
        network: None,
        tty: facts.tty,
        command,
    };
    req.proxy
        .as_ref()
        .map(|plan| proxy_session(cfg, facts, plan, &mut spec))
        .transpose()?;
    Ok(Assembled {
        spec,
        info,
        warnings,
    })
}

/// Whether this session is recorded; mounts its output directory if so.
fn add_net_capture(
    cfg: &Config,
    paths: &HostPaths,
    req: &RunRequest,
    mounts: &mut Vec<Mount>,
    warnings: &mut Vec<String>,
) -> bool {
    let net_capture = cfg.net_capture && !uses_host_network(&cfg.docker_args);
    if cfg.net_capture && !net_capture {
        warnings.push("host networking requested via docker_args; network capture disabled".into());
    }
    if net_capture {
        // Only this session's output directory, never the log directory: the
        // captures of earlier sessions hold request headers (ADR 0008).
        mounts.push(Mount::rw(paths.net_out_dir(&req.session_id), NET_OUT_DIR));
    }
    net_capture
}

/// `mistral_yolo` together with a `full` git or cloud mode needs `--i-know`.
fn refuse_yolo_with_full_modes(cfg: &Config, req: &RunRequest) -> Result<()> {
    if req.yolo && cfg.git_mode == GitMode::Full && !req.i_know {
        bail!("mistral_yolo with git mode 'full' refused; pass --i-know to override");
    }
    if req.yolo && cfg.cloud_mode == CloudMode::Full && !req.i_know {
        bail!("mistral_yolo with cloud mode 'full' refused; pass --i-know to override");
    }
    Ok(())
}

/// `mistral_here-<project dir>-<session suffix>`.
fn container_name(cwd: &Path, session_id: &str) -> String {
    let base = cwd
        .file_name()
        .map_or_default(|s| s.to_string_lossy().to_string());
    let short = session_id.rsplit('-').next().unwrap_or("x");
    format!("mistral_here-{}-{short}", sanitize_name(&base))
}

/// The blob handed to Mistral: what was granted and where things are.
#[expect(
    clippy::too_many_arguments,
    reason = "every argument is a separate part of the session info"
)]
fn session_info(
    cfg: &Config,
    facts: &HostFacts,
    req: &RunRequest,
    cwd_c: &Path,
    mounts: &[Mount],
    net_capture: bool,
    ssh: bool,
    gh: bool,
) -> SessionInfo {
    SessionInfo {
        tool: "mistral_here".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        session_id: req.session_id.clone(),
        image: req.image_tag.clone(),
        toolchains: toolchain::names(&req.toolchains),
        mcp: req.mcp.clone(),
        git_mode: cfg.git_mode,
        cloud_mode: cfg.cloud_mode,
        net_mode: cfg.net_mode,
        yolo: req.yolo,
        user: cfg.user.clone(),
        cwd_host: facts.cwd.clone(),
        cwd: cwd_c.to_path_buf(),
        mounts: mounts
            .iter()
            .map(|m| MountInfo {
                host: m.host.clone(),
                container: m.container.clone(),
                mode: if m.read_only { "ro" } else { "rw" }.to_string(),
            })
            .collect(),
        net_capture,
        ssh,
        gh,
        phone: req.phone.clone(),
        phone_dispatcher: cfg.phone_dispatcher && !req.phone.is_empty(),
        secrets: cfg.secrets,
    }
}

/// Hand the allowlist to the entrypoint, which turns it into dnsmasq ipset
/// rules before anything else in the container runs.
fn add_net_allowlist(
    cfg: &Config,
    chain: &[&Toolchain],
    env: &mut Vec<(String, String)>,
    warnings: &mut Vec<String>,
) {
    if cfg.net_mode != NetMode::Allowlist {
        return;
    }
    let allow = allowed_domains(cfg, chain);
    env.push(("MH_NET_ALLOW".to_string(), allow.join(",")));
    warnings.push(format!(
        "egress allowlist active with {} domain(s); everything else is rejected. Run once with --net full and read `mistral_here net top` to see what a build needs",
        allow.len()
    ));
}

/// `jdk` only shapes the jvm layer; elsewhere, typically from the global
/// config, it is ignored, and the note says so.
fn add_jdk_note(cfg: &Config, chain: &[&Toolchain], warnings: &mut Vec<String>) {
    if let Some(jdk) = cfg.jdk
        && !chain.iter().any(|t| t.name == "jvm")
    {
        warnings.push(format!(
            "jdk = {jdk} is set, but the jvm toolchain is off; ignored"
        ));
    }
}

/// Hosts allowed in `allowlist` net mode: what every session needs, what the
/// enabled toolchains declare, and whatever the configuration adds.
fn allowed_domains(cfg: &Config, chain: &[&Toolchain]) -> Vec<String> {
    let mut v = toolchain::domains(chain);
    for d in &cfg.net_allow {
        let d = d.trim();
        if !d.is_empty() && !v.iter().any(|x| x == d) {
            v.push(d.to_string());
        }
    }
    v
}

/// The granted MCP servers as `VIBE_MCP_SERVERS`: the host's granted entries
/// plus, on a session with a phone line, the bundled phone server. Vibe reads
/// `VIBE_*` variables as config, so the grant is per session and nothing is
/// inherited from the host file (ADR 0007).
fn add_mcp_grants(req: &RunRequest, chome: &Path, env: &mut Vec<(String, String)>) {
    let mut servers = req.mcp_servers.clone();
    if !req.phone.is_empty() {
        let plugin = chome.join(crate::plugin::CONTAINER_DIR);
        servers.push(crate::plugin::phone_mcp_server(&plugin));
    }
    if servers.is_empty() {
        return;
    }
    env.push((
        "VIBE_MCP_SERVERS".to_string(),
        serde_json::to_string(&servers).unwrap_or_else(|_| "[]".to_string()),
    ));
}

/// `vibe` plus the forwarded arguments. Yolo mode passes `--auto-approve`.
/// The sandbox paragraph reaches the system prompt through
/// `VIBE_SYSTEM_PROMPT_ID`/`VIBE_SYSTEM_PROMPT_BEHAVIOR` (see `add_env`), and a
/// phone line through the `VIBE_MCP_SERVERS` grant — Vibe has no `--append-system-prompt`
/// or per-session `--mcp-config`, so both travel as environment.
fn vibe_command(req: &RunRequest, vibe_args: &[String], tty: bool) -> Vec<String> {
    let _ = tty;
    let mut command = vec!["vibe".to_string()];
    if req.yolo {
        command.push("--auto-approve".into());
    }
    command.extend(vibe_args.iter().cloned());
    command
}

fn env_files(token_file: PathBuf, gh_file: Option<PathBuf>) -> Vec<PathBuf> {
    let mut v = vec![token_file];
    v.extend(gh_file);
    v
}

/// The generated plugin (skills + language servers) and the read-only view of
/// this project's earlier network summaries.
fn add_bundled_mounts(
    cfg: &Config,
    paths: &HostPaths,
    facts: &HostFacts,
    req: &RunRequest,
    chome: &Path,
    mounts: &mut Vec<Mount>,
    env: &mut Vec<(String, String)>,
) {
    mounts.push(Mount::rw(session_tmp_dir(paths, &req.session_id), "/tmp"));
    if !req.phone.is_empty() {
        // Only this number's mailbox, never the directory of all numbers.
        let mailbox = crate::phone::mailbox(&paths.phone_root(), &req.phone);
        mounts.push(Mount::rw(mailbox.join("inbox"), crate::phone::INBOX));
        mounts.push(Mount::rw(mailbox.join("outbox"), crate::phone::OUTBOX));
        env.push(("MISTRAL_HERE_PHONE".to_string(), req.phone.clone()));
        if cfg.phone_dispatcher {
            env.push(("MISTRAL_HERE_PHONE_DIRECTORY".to_string(), "1".to_string()));
        }
    }
    let plugin = chome.join(crate::plugin::CONTAINER_DIR);
    mounts.push(Mount::ro(paths.plugin_dir(), &plugin));
    env.push(("MH_PLUGIN_DIR".to_string(), plugin.display().to_string()));
    if facts.net_view {
        mounts.push(Mount::ro(
            paths.net_view_dir(&req.session_id),
            chome.join(NET_VIEW_DIR),
        ));
    }
}

/// User-configured mounts (`[[mounts]]` / `--mount*`).
fn add_extra_mounts(cfg: &Config, paths: &HostPaths, rw: &PathRewriter, mounts: &mut Vec<Mount>) {
    for m in &cfg.mounts {
        let host = paths.expand_tilde(&m.path);
        let target = m
            .target
            .as_ref()
            .map_or_else(|| rw.rewrite(&host), PathBuf::from);
        mounts.push(match m.mode {
            MountMode::Ro => Mount::ro(host, target),
            MountMode::Rw => Mount::rw(host, target),
        });
    }
}

/// `[tls] truststore` → read-only mount + `JAVA_TOOL_OPTIONS`.
fn add_truststore(
    cfg: &Config,
    paths: &HostPaths,
    chome: &Path,
    mounts: &mut Vec<Mount>,
    env: &mut Vec<(String, String)>,
) {
    let Some(ts) = &cfg.truststore else { return };
    let host = paths.expand_tilde(ts);
    let target = chome.join(".mistral_here").join("cacerts");
    mounts.push(Mount::ro(host, &target));
    env.push((
        "JAVA_TOOL_OPTIONS".into(),
        format!(
            "-Djavax.net.ssl.trustStore={} -Djavax.net.ssl.trustStorePassword={}",
            target.display(),
            cfg.truststore_password
        ),
    ));
}

/// `[tls] ca` → read-only mount into the system CA directory, and the
/// variables of the clients that do not read the system bundle (ADR 0009).
/// OpenSSL, Go, Dart, cargo and podman need nothing. `SSL_CERT_FILE` is not
/// set: it would replace the bundle instead of extending it.
fn add_ca(
    cfg: &Config,
    paths: &HostPaths,
    mounts: &mut Vec<Mount>,
    env: &mut Vec<(String, String)>,
) {
    let Some(ca) = &cfg.ca else { return };
    mounts.push(Mount::ro(paths.expand_tilde(ca), CA_CRT));
    for (k, v) in CA_ENV {
        env.push(((*k).to_string(), (*v).to_string()));
    }
}

/// Clients with their own root store, and what points them at the company CA.
/// Node appends the PEM to its roots; the Python family, `aws` and `gcloud`
/// take a whole bundle; `uv` ships webpki roots and is told to use native TLS.
pub const CA_ENV: &[(&str, &str)] = &[
    ("NODE_EXTRA_CA_CERTS", CA_CRT),
    ("REQUESTS_CA_BUNDLE", CA_BUNDLE),
    ("PIP_CERT", CA_BUNDLE),
    ("UV_NATIVE_TLS", "1"),
    ("AWS_CA_BUNDLE", CA_BUNDLE),
    ("CLOUDSDK_CORE_CUSTOM_CA_CERTS_FILE", CA_BUNDLE),
];

/// Capabilities beyond `docker::CAPS`. `NET_ADMIN` is what the root phase
/// needs for ipset/iptables under the allowlist; the sandbox user is
/// unprivileged, so its reach is unchanged.
fn extra_caps(cfg: &Config) -> Vec<String> {
    if cfg.net_mode == NetMode::Allowlist {
        vec!["NET_ADMIN".to_string()]
    } else {
        Vec::new()
    }
}

/// What the enabled toolchains need from `docker run` beyond the image
/// (ADR 0010): the `no-new-privileges` and AppArmor switches, the seccomp
/// profile file and the per-project named volumes.
fn run_shape(
    paths: &HostPaths,
    facts: &HostFacts,
    req: &RunRequest,
    chome: &Path,
) -> (toolchain::ChainRun, Option<PathBuf>, Vec<(String, PathBuf)>) {
    let needs = toolchain::run_needs(&req.toolchains);
    let volumes = needs
        .volumes
        .iter()
        .map(|(key, path)| (volume_name(key, &facts.cwd), chome.join(path)))
        .collect();
    let seccomp = (!needs.syscalls.is_empty()).then(|| paths.seccomp_file());
    (needs, seccomp, volumes)
}

/// Name of a per-project named volume (ADR 0010).
pub fn volume_name(key: &str, project: &Path) -> String {
    format!(
        "mistral_here-{key}-{}",
        short_hash(&project.display().to_string())
    )
}

/// Prefix shared by every volume of `key`, for listing and cleanup.
pub fn volume_prefix(key: &str) -> String {
    format!("mistral_here-{key}-")
}

/// With the `docker` toolchain: tell the entrypoint to start the podman API
/// socket, and point API clients at it (ADR 0010). Testcontainers documents
/// rootless podman as "disable Ryuk"; it still removes its containers at JVM
/// shutdown, only a `kill -9` leaks them. The sandbox has `/.dockerenv`, so
/// testcontainers would take the default gateway as the host of its
/// containers; their ports are published inside the sandbox, on `localhost`.
fn add_containers(facts: &HostFacts, req: &RunRequest, env: &mut Vec<(String, String)>) {
    if !req
        .toolchains
        .iter()
        .any(|t| t.name == toolchain::CONTAINERS)
    {
        return;
    }
    let runtime_dir = format!("/run/user/{}", facts.uid);
    env.extend([
        ("MH_CONTAINERS".to_string(), "1".to_string()),
        ("XDG_RUNTIME_DIR".to_string(), runtime_dir.clone()),
        (
            "DOCKER_HOST".to_string(),
            format!("unix://{runtime_dir}/podman/podman.sock"),
        ),
        (
            "TESTCONTAINERS_RYUK_DISABLED".to_string(),
            "true".to_string(),
        ),
        (
            "TESTCONTAINERS_HOST_OVERRIDE".to_string(),
            "localhost".to_string(),
        ),
    ]);
}

/// Fixed session variables plus the configured `env` entries; returns the
/// names to pass through from the host.
fn add_env(
    cfg: &Config,
    facts: &HostFacts,
    req: &RunRequest,
    chome: &Path,
    net_capture: bool,
    env: &mut Vec<(String, String)>,
) -> Vec<String> {
    env.extend([
        ("MH_USER".to_string(), cfg.user.clone()),
        ("MH_UID".to_string(), facts.uid.to_string()),
        ("MH_GID".to_string(), facts.gid.to_string()),
        ("MH_SESSION_ID".to_string(), req.session_id.clone()),
        ("MH_GIT_MODE".to_string(), cfg.git_mode.to_string()),
        ("MH_CLOUD_MODE".to_string(), cfg.cloud_mode.to_string()),
        ("MH_NET_MODE".to_string(), cfg.net_mode.to_string()),
        (
            "MH_NET_CAPTURE".to_string(),
            if net_capture { "1" } else { "0" }.to_string(),
        ),
        (
            "VIBE_HOME".to_string(),
            chome.join(".vibe").display().to_string(),
        ),
        // The sandbox paragraph, appended to Vibe's system prompt from
        // ~/.vibe/prompts/mistral_here.md (written per project by `execute`).
        (
            "VIBE_SYSTEM_PROMPT_ID".to_string(),
            "mistral_here".to_string(),
        ),
        (
            "VIBE_SYSTEM_PROMPT_BEHAVIOR".to_string(),
            "append".to_string(),
        ),
    ]);

    let mut env_passthrough: Vec<String> = vec!["TERM".into(), "COLORTERM".into()];
    for e in &cfg.env {
        match e.split_once('=') {
            Some((k, v)) => env.push((k.to_string(), v.to_string())),
            None => env_passthrough.push(e.clone()),
        }
    }

    env_passthrough
}

/// ssh agent / gh config are mounted only in git mode `full`.
fn add_ssh_gh(
    cfg: &Config,
    facts: &HostFacts,
    chome: &Path,
    mounts: &mut Vec<Mount>,
    env: &mut Vec<(String, String)>,
    warnings: &mut Vec<String>,
) -> (bool, bool) {
    let mut ssh = false;
    let mut gh = false;
    if cfg.git_mode != GitMode::Full {
        if cfg.ssh || cfg.gh {
            warnings.push(format!(
                "ssh/gh are only mounted in git mode 'full' (current: {}); skipped",
                cfg.git_mode
            ));
        }
        return (ssh, gh);
    }
    if cfg.ssh {
        if let (Some(sock), SshAgent::Unreachable) = (&facts.ssh_auth_sock, facts.ssh_agent) {
            warnings.push(format!(
                "--ssh requested but no ssh agent answers on {}; skipped",
                sock.display()
            ));
        } else if let Some(sock) = &facts.ssh_auth_sock {
            if facts.ssh_agent == SshAgent::NoKeys {
                warnings.push(
                    "--ssh forwards an ssh agent that holds no key; add one with ssh-add on the host, or git over ssh will fail"
                        .into(),
                );
            }
            mounts.push(Mount::rw(sock, SSH_AGENT_PATH));
            env.push(("SSH_AUTH_SOCK".into(), SSH_AGENT_PATH.into()));
            if let Some(kh) = &facts.known_hosts {
                mounts.push(Mount::ro(kh, chome.join(".ssh").join("known_hosts")));
            }
            ssh = true;
        } else if let Some(missing) = &facts.ssh_auth_sock_missing {
            warnings.push(format!(
                "--ssh requested but SSH_AUTH_SOCK points to {}, which does not exist; skipped",
                missing.display()
            ));
        } else {
            warnings.push("--ssh requested but SSH_AUTH_SOCK is not set; skipped".into());
        }
    }
    if cfg.gh {
        // Only the token travels (per-run env-file). Mounting ~/.config/gh is
        // pointless: keyring-backed logins keep no token in hosts.yml and the
        // stale entry would make `gh auth status` report an invalid account.
        if facts.gh_token.is_some() {
            gh = true;
        } else {
            warnings.push(
                "--gh requested but `gh auth token` returned nothing on the host; gh inside will be unauthenticated"
                    .into(),
            );
        }
    }
    (ssh, gh)
}

/// Cloud credentials are mounted only when the mode allows it, and only for the
/// toolchains that are actually enabled. In `ro` the shims restrict the verbs;
/// real enforcement is the user's RBAC/IAM (ADR 0005).
fn add_cloud_credentials(
    cfg: &Config,
    paths: &HostPaths,
    facts: &HostFacts,
    chome: &Path,
    chain: &[&Toolchain],
    mounts: &mut Vec<Mount>,
    warnings: &mut Vec<String>,
) {
    let wanted = toolchain::credentials(chain);
    if cfg.cloud_mode == CloudMode::None {
        if !wanted.is_empty() {
            warnings.push(
                "cloud mode is 'none': no credentials mounted, so cloud tools can render and validate but not reach a live system"
                    .into(),
            );
        }
        return;
    }
    if wanted.is_empty() {
        warnings.push(format!(
            "cloud mode '{}' has no effect: no cloud toolchain is enabled",
            cfg.cloud_mode
        ));
        return;
    }
    for (host, container) in wanted {
        let host = paths.expand_tilde(host);
        if !facts.cloud_dirs.contains(&host) {
            warnings.push(format!("{} does not exist; skipped", host.display()));
            continue;
        }
        // Read-only: it protects the file, never the account. The mode does.
        mounts.push(Mount::ro(host, chome.join(container)));
    }
    if cfg.cloud_mode == CloudMode::Full {
        warnings.push(
            "cloud mode 'full': cloud CLIs are unrestricted and can change live infrastructure"
                .into(),
        );
    }
}

fn add_cache_mounts(
    cfg: &Config,
    paths: &HostPaths,
    facts: &HostFacts,
    rw: &PathRewriter,
    chain: &[&Toolchain],
    mounts: &mut Vec<Mount>,
    warnings: &mut Vec<String>,
) {
    let chome = rw.container_home();
    let credential_warning = |dir: &Path, file: &str, key: &str, warnings: &mut Vec<String>| {
        if dir.join(file).exists() {
            warnings.push(format!(
                "{} is mounted and may contain credentials; exclude it via caches.{key}_exclude",
                dir.join(file).display()
            ));
        }
    };
    for t in chain {
        for c in t.caches {
            let host = if cfg.caches_isolated {
                paths.cache_dir().join(c.key)
            } else {
                paths.expand_tilde(cfg.caches.override_for(c.key).unwrap_or(c.host))
            };
            let target = if c.container.starts_with('/') {
                PathBuf::from(c.container)
            } else {
                chome.join(c.container)
            };
            if c.subdirs.is_empty() {
                mounts.push(Mount::rw(&host, &target));
            } else {
                for sub in c.subdirs {
                    mounts.push(Mount::rw(host.join(sub), target.join(sub)));
                }
            }
            // Maven and Gradle keep credentials next to the cache; mask the
            // named files with an empty read-only file and warn otherwise.
            let excludes = match c.key {
                "m2" => Some((&cfg.m2_exclude, "settings.xml", "m2")),
                "gradle" => Some((&cfg.gradle_exclude, "gradle.properties", "gradle")),
                _ => None,
            };
            if let Some((list, secret, key)) = excludes {
                if !list.iter().any(|f| f == secret) {
                    credential_warning(&host, secret, key, warnings);
                }
                for f in list {
                    mounts.push(Mount::ro(&facts.empty_file, target.join(f)));
                }
            }
        }
    }
}

/// Ensure host-side directories exist before docker creates them as root.
pub fn prepare_host_dirs(
    paths: &HostPaths,
    cfg: &Config,
    spec: &RunSpec,
    chain: &[&Toolchain],
    session_id: &str,
    project: &Path,
) -> Result<Vec<(String, serde_json::Value)>> {
    fs::create_dir_all(paths.container_home())?;
    // MCP grants are read from the host's ~/.vibe/config.toml; the container's
    // own config.toml was stripped of mcp_servers at seed time, so nothing is
    // inherited (ADR 0007). Grants travel per session via VIBE_MCP_SERVERS.
    let granted = crate::init::granted_mcp_servers(
        paths,
        &PathRewriter::new(&paths.home, &cfg.user),
        &cfg.mcp,
    )?;
    fs::create_dir_all(paths.net_log_dir())?;
    if !paths.config_dir.join("empty").exists() {
        fs::write(paths.config_dir.join("empty"), "")?;
    }
    if cfg.caches_isolated {
        fs::create_dir_all(paths.cache_dir())?;
    }
    crate::plugin::generate(&paths.plugin_dir())?;
    if let Some(file) = &spec.seccomp {
        let syscalls = toolchain::run_needs(chain).syscalls;
        fs::write(file, crate::seccomp::profile(&syscalls)?)
            .with_context(|| format!("writing {}", file.display()))?;
    }
    stage_net_summaries(paths, session_id, project)?;
    for m in &spec.mounts {
        if !m.read_only && !m.host.exists() {
            fs::create_dir_all(&m.host)
                .with_context(|| format!("creating mount source {}", m.host.display()))?;
        }
    }
    Ok(granted)
}

/// The host directory mounted as the container's `/tmp`: below
/// [`HostPaths::session_tmp_root`], on disk, not in RAM like a tmpfs, and
/// outside the container's memory limit. Safe to print: the CodeQL model in
/// `.github/codeql/extensions` says so.
pub fn session_tmp_dir(paths: &HostPaths, session_id: &str) -> PathBuf {
    paths.session_tmp_root().join(session_id)
}

/// Create this session's `/tmp` directory, `0700` like its parent.
pub fn prepare_session_tmp(paths: &HostPaths, uid: u32, session_id: &str) -> Result<()> {
    create_session_tmp(&paths.session_tmp_root(), uid, session_id).map(|_| ())
}

/// The root must be a real directory, ours and private, or nothing is
/// written into it. Missing parents are created first.
fn create_session_tmp(root: &Path, uid: u32, session_id: &str) -> Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    if let Some(parent) = root.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    match fs::DirBuilder::new().mode(0o700).create(root) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("creating {}", root.display())),
    }
    let meta =
        fs::symlink_metadata(root).with_context(|| format!("checking {}", root.display()))?;
    if !meta.file_type().is_dir() || meta.uid() != uid || meta.mode() & 0o777 != 0o700 {
        bail!(
            "{} is not a directory owned by uid {uid} with mode 0700; remove it and start again",
            root.display()
        );
    }
    let dir = root.join(session_id);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// Delete this session's `/tmp` directory, as far as the host user can: a
/// file made by container root stays, and one warning names the directory.
pub fn remove_session_tmp(dir: &Path) {
    if remove_what_we_can(dir) {
        return;
    }
    eprintln!(
        "mistral_here: note: could not remove everything in {}",
        dir.display()
    );
}

/// Remove `path` and everything below it, carrying on past failures.
/// Directories are made writable first, so a read-only one written by a
/// tool does not keep its files. Returns whether everything is gone.
fn remove_what_we_can(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = fs::symlink_metadata(path) else {
        return !path.exists();
    };
    if !meta.file_type().is_dir() {
        return fs::remove_file(path).is_ok();
    }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    let mut all = true;
    match fs::read_dir(path) {
        Ok(entries) => {
            for entry in entries {
                match entry {
                    Ok(e) => all &= remove_what_we_can(&e.path()),
                    Err(_) => all = false,
                }
            }
        }
        Err(_) => all = false,
    }
    fs::remove_dir(path).is_ok() && all
}

/// Assemble the read-only view of earlier network activity: the `.summary.json`
/// files of *this* project and nothing else. The pcap files never travel — they
/// are captured with `-s 512` and therefore contain request headers, including
/// `Authorization` — and neither do other projects' sessions (ADR 0008).
fn stage_net_summaries(paths: &HostPaths, session_id: &str, project: &Path) -> Result<usize> {
    let view = paths.net_view_dir(session_id);
    if view.exists() {
        fs::remove_dir_all(&view).with_context(|| format!("clearing {}", view.display()))?;
    }
    fs::create_dir_all(&view).with_context(|| format!("creating {}", view.display()))?;
    let mut staged = 0usize;
    for files in crate::net::list_sessions(&paths.net_log_dir()) {
        let Some(info) = files.load_info() else {
            continue;
        };
        if info.cwd_host != project || !files.summary.exists() {
            continue;
        }
        let target = view.join(format!("{}.summary.json", files.session_id));
        fs::copy(&files.summary, &target)
            .with_context(|| format!("copying {}", files.summary.display()))?;
        staged = staged.saturating_add(1);
    }
    Ok(staged)
}

/// Hand the host's global git ignore to the container's git.
///
/// Not mounted at `~/.config/git/ignore`: docker would create `~/.config`
/// owned by root. Git is pointed at the file through its environment.
fn mount_git_ignore(
    host: &Path,
    chome: &Path,
    mounts: &mut Vec<Mount>,
    env: &mut Vec<(String, String)>,
) {
    let target = chome.join(".mistral_here").join("gitignore");
    env.push(("GIT_CONFIG_COUNT".to_string(), "1".to_string()));
    env.push((
        "GIT_CONFIG_KEY_0".to_string(),
        "core.excludesFile".to_string(),
    ));
    env.push((
        "GIT_CONFIG_VALUE_0".to_string(),
        target.to_string_lossy().into_owned(),
    ));
    mounts.push(Mount::ro(host, target));
}

/// The one line every session starts with.
fn print_banner(
    cfg: &Config,
    req: &RunRequest,
    assembled: &Assembled,
    git: &GitLayout,
    yolo: bool,
) {
    let protected = if cfg.git_mode == GitMode::Ro {
        format!(" ({} .git dir(s) read-only)", git.protected_dirs.len())
    } else {
        String::new()
    };
    let mcp = if req.mcp.is_empty() {
        String::new()
    } else {
        format!(" | mcp {}", req.mcp.join(","))
    };
    eprintln!(
        "mistral_here: session {} | image {} | git {}{} | cloud {}{mcp} | net {}{}{}{}",
        printable_session_id(&req.session_id),
        assembled.info.image,
        cfg.git_mode,
        protected,
        cfg.cloud_mode,
        match (cfg.net_mode, assembled.info.net_capture) {
            (NetMode::Allowlist, true) => "allowlist, recorded",
            (NetMode::Allowlist, false) => "allowlist",
            (NetMode::Full, true) => "recorded",
            (NetMode::Full, false) => "not recorded",
        },
        if cfg.secrets == Secrets::Proxy {
            " | secrets proxy"
        } else {
            ""
        },
        if yolo { " | YOLO" } else { "" },
        if req.phone.is_empty() {
            String::new()
        } else {
            format!(
                " | phone {}{}",
                req.phone,
                if req.phone_name.is_empty() {
                    String::new()
                } else {
                    format!(" as {}", req.phone_name)
                },
            )
        }
    );
}

/// Open the line of `number` and, on the dispatcher, claim its name: the one
/// asked for or the project folder's. Returns the name, empty off the
/// dispatcher. A failed claim closes the line again.
fn open_phone(cfg: &Config, root: &Path, cwd: &Path, number: &str) -> Result<String> {
    crate::phone::open_line(root, number)?;
    if !cfg.phone_dispatcher {
        return Ok(String::new());
    }
    let wanted = cfg.phone_name.clone().unwrap_or_else(|| {
        crate::phone::default_name(
            &cwd.file_name()
                .map_or_default(|n| n.to_string_lossy().into_owned()),
        )
    });
    crate::phone::claim_name(root, &wanted, number).inspect_err(|_| {
        crate::phone::close_line(root, number);
    })
}

/// The switchboard of a session with a line, on the dispatcher under its
/// name when it got one.
fn start_switchboard(root: &Path, req: &RunRequest) -> Option<crate::phone::Switchboard> {
    (!req.phone.is_empty()).then(|| {
        crate::phone::Switchboard::start(
            root.to_path_buf(),
            req.phone.clone(),
            (!req.phone_name.is_empty()).then(|| req.phone_name.clone()),
        )
    })
}

/// Write the sandbox paragraph of the system prompt as the per-project
/// prompt file Vibe appends (`VIBE_SYSTEM_PROMPT_ID`/`VIBE_SYSTEM_PROMPT_BEHAVIOR`
/// in `add_env`): `~/.vibe/prompts/mistral_here.md`, where `~/.vibe/prompts` is
/// this project's own state.
fn write_sandbox_prompt(
    paths: &HostPaths,
    cfg: &Config,
    facts: &HostFacts,
    assembled: &Assembled,
) -> Result<()> {
    let cwd_c = PathRewriter::new(&paths.home, &cfg.user).rewrite(&facts.cwd);
    let prompts = crate::state::dir(paths, &cwd_c).join("prompts");
    fs::create_dir_all(&prompts).with_context(|| format!("creating {}", prompts.display()))?;
    fs::write(
        prompts.join("mistral_here.md"),
        assembled.info.system_prompt(),
    )
    .context("writing the sandbox system prompt")
}

/// The per-run request: what the caller asked for beyond the resolved config.
fn new_request(
    cfg: &Config,
    yolo: bool,
    i_know: bool,
    vibe_args: Vec<String>,
    image_tag: String,
    chain: Vec<&'static Toolchain>,
) -> Result<RunRequest> {
    Ok(RunRequest {
        yolo,
        i_know,
        vibe_args,
        image_tag,
        session_id: new_session_id(),
        toolchains: chain,
        mcp: Vec::new(),
        mcp_servers: Vec::new(),
        phone: if cfg.phone {
            crate::phone::new_number()?
        } else {
            String::new()
        },
        phone_name: String::new(),
        proxy: None,
    })
}

/// Full run: build images, assemble, execute. Returns the container exit code.
pub fn execute(
    cfg: &Config,
    paths: &HostPaths,
    policy: BuildPolicy,
    yolo: bool,
    i_know: bool,
    vibe_args: Vec<String>,
) -> Result<i32> {
    let docker = Docker::default();
    docker.check()?;
    let facts = HostFacts::gather(paths, cfg)?;
    let git = crate::git::scan(&facts.cwd)?;
    let chain = toolchain::resolve(&cfg.toolchains)?;
    let builder = Builder {
        docker: &docker,
        paths,
        identity: Identity {
            user: cfg.user.clone(),
            uid: facts.uid,
            gid: facts.gid,
            vibe_version: vibe_version(cfg, paths),
        },
        toolchains: chain.clone(),
        jdk: cfg.jdk.unwrap_or_default(),
        policy,
        ca: cfg.ca.as_ref().map(|c| paths.expand_tilde(c)),
    };
    let image_tag = builder.ensure(cfg.image.as_deref(), &project_dir(&facts.cwd))?;
    let mut req = new_request(cfg, yolo, i_know, vibe_args, image_tag, chain)?;
    let proxy = if cfg.secrets == Secrets::Proxy {
        Some(proxy_plan(paths, cfg, &facts, &req)?)
    } else {
        None
    };
    req.proxy = proxy.as_ref().map(|(plan, _)| plan.clone());
    // Assemble once for the mount list, grant the MCP servers, then assemble
    // again so the session info reports what was actually granted.
    let probe = assemble(cfg, paths, &facts, &git, &req)?;
    // Before prepare_host_dirs, which would create a missing mount source
    // with the default mode.
    prepare_session_tmp(paths, facts.uid, &req.session_id)?;
    crate::state::prepare(
        paths,
        &PathRewriter::new(&paths.home, &cfg.user).rewrite(&facts.cwd),
    )?;
    let phone_root = paths.phone_root();
    if !req.phone.is_empty() {
        req.phone_name = open_phone(cfg, &phone_root, &facts.cwd, &req.phone)?;
    }
    let tmp_dir = session_tmp_dir(paths, &req.session_id);
    let granted = prepare_host_dirs(
        paths,
        cfg,
        &probe.spec,
        &req.toolchains,
        &req.session_id,
        &facts.cwd,
    )?;
    req.mcp = granted.iter().map(|(name, _)| name.clone()).collect();
    req.mcp_servers = granted.into_iter().map(|(_, def)| def).collect();
    let assembled = assemble(cfg, paths, &facts, &git, &req)?;
    write_sandbox_prompt(paths, cfg, &facts, &assembled)?;
    for w in &assembled.warnings {
        eprintln!("mistral_here: note: {w}");
    }
    print_banner(cfg, &req, &assembled, &git, yolo);
    let sidecar = match proxy {
        Some((plan, rules)) => Some(start_sidecar(
            &docker, cfg, paths, &facts, &req, &plan, rules,
        )?),
        None => None,
    };
    let gh_file = gh_env_file(paths, &req.session_id);
    if assembled.info.gh
        && req.proxy.is_none()
        && let Some(token) = &facts.gh_token
    {
        crate::init::write_env_file(&gh_file, "GH_TOKEN", token)?;
    }
    let switchboard = start_switchboard(&phone_root, &req);
    let code = docker.run_inherit(&assembled.spec.to_args());
    if let Some(switchboard) = switchboard {
        switchboard.stop();
    }
    drop(sidecar);
    crate::phone::close_line(&phone_root, &req.phone);
    let _ = fs::remove_file(&gh_file);
    let _ = fs::remove_dir_all(paths.net_view_dir(&req.session_id));
    remove_session_tmp(&tmp_dir);
    let code = code?;
    // After the session: the wait is never in front of the work.
    crate::update::refresh_if_stale(paths, cfg.update_check);
    crate::vibe_update::refresh_if_stale(paths, cfg);
    if assembled.info.net_capture {
        crate::net::collect_session_output(paths, &req.session_id)?;
        crate::net::print_exit_summary(paths, &req.session_id, &assembled.info);
        crate::net::prune(paths, cfg.net_retention_days).ok();
    }
    Ok(code)
}

/// Build (or refresh) the image chain without running.
pub fn build_only(cfg: &Config, paths: &HostPaths, policy: BuildPolicy) -> Result<String> {
    Ok(build_reporting(cfg, paths, policy)?.tag)
}

/// What `build_reporting` did.
pub struct Built {
    pub tag: String,
    /// Mistral Vibe version of the image before and after the build.
    pub vibe_before: Option<String>,
    pub vibe_after: Option<String>,
}

/// `build_only`, also reading the Mistral Vibe version the final image had
/// before and has after, from its label: `update` reports what is actually in
/// the image, not what was asked for.
pub fn build_reporting(cfg: &Config, paths: &HostPaths, policy: BuildPolicy) -> Result<Built> {
    let docker = Docker::default();
    docker.check()?;
    let facts = HostFacts::gather(paths, cfg)?;
    let builder = Builder {
        docker: &docker,
        paths,
        identity: Identity {
            user: cfg.user.clone(),
            uid: facts.uid,
            gid: facts.gid,
            vibe_version: vibe_version(cfg, paths),
        },
        toolchains: toolchain::resolve(&cfg.toolchains)?,
        jdk: cfg.jdk.unwrap_or_default(),
        policy,
        ca: cfg.ca.as_ref().map(|c| paths.expand_tilde(c)),
    };
    let dir = project_dir(&facts.cwd);
    let before = builder.final_tag(cfg.image.as_deref(), &dir)?;
    let vibe_before = docker.image_label(&before, image::MISTRAL_LABEL);
    let tag = builder.ensure(cfg.image.as_deref(), &dir)?;
    let vibe_after = docker.image_label(&tag, image::MISTRAL_LABEL);
    Ok(Built {
        tag,
        vibe_before,
        vibe_after,
    })
}

/// The tag a run would use, without building or touching docker or the
/// network (`--dry-run`).
pub fn planned_tag(cfg: &Config, paths: &HostPaths, facts: &HostFacts) -> Result<String> {
    let docker = Docker::default();
    let builder = Builder {
        docker: &docker,
        paths,
        identity: Identity {
            user: cfg.user.clone(),
            uid: facts.uid,
            gid: facts.gid,
            vibe_version: cfg.vibe_version.clone(),
        },
        toolchains: toolchain::resolve(&cfg.toolchains)?,
        jdk: cfg.jdk.unwrap_or_default(),
        policy: BuildPolicy::default(),
        ca: cfg.ca.as_ref().map(|c| paths.expand_tilde(c)),
    };
    builder.final_tag(cfg.image.as_deref(), &project_dir(&facts.cwd))
}

/// Mistral Vibe version for the Mistral layer. A custom image has none, so
/// nothing is resolved (or fetched) for it.
fn vibe_version(cfg: &Config, paths: &HostPaths) -> String {
    if cfg.image.is_some() {
        return cfg.vibe_version.clone();
    }
    crate::vibe_update::version_for_build(paths, cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ConfigFile, MountSpec};
    use std::collections::BTreeSet;

    fn paths() -> HostPaths {
        HostPaths::new(
            "/home/axel".into(),
            "/home/axel/.config/mistral_here".into(),
        )
    }

    fn facts() -> HostFacts {
        HostFacts {
            cwd: "/home/axel/data/development/foo".into(),
            uid: 1000,
            gid: 1000,
            tty: true,
            gitconfig: Some("/home/axel/.gitconfig".into()),
            gitignore: Some("/home/axel/.config/git/ignore".into()),
            ssh_auth_sock: Some("/run/user/1000/ssh".into()),
            ssh_auth_sock_missing: None,
            ssh_agent: SshAgent::Keys,
            known_hosts: Some("/home/axel/.ssh/known_hosts".into()),
            gh_token: Some("gho_test".into()),
            token_file: Some("/home/axel/.config/mistral_here/token".into()),
            empty_file: "/home/axel/.config/mistral_here/empty".into(),
            cloud_dirs: vec![],
            net_view: true,
            has_conversation: true,
            kata: KataHost::default(),
            exe: None,
        }
    }

    fn git() -> GitLayout {
        GitLayout {
            protected_dirs: BTreeSet::from(["/home/axel/data/development/foo/.git".into()]),
            notes: vec![],
        }
    }

    fn req() -> RunRequest {
        RunRequest {
            yolo: false,
            i_know: false,
            vibe_args: vec!["-p".into(), "hi".into()],
            image_tag: "mistral_here:base".into(),
            session_id: "20260919-120000-abcd".into(),
            toolchains: vec![],
            mcp: vec![],
            mcp_servers: vec![],
            phone: "987-223323-2323".into(),
            phone_name: String::new(),
            proxy: None,
        }
    }

    fn cfg(f: ConfigFile) -> Config {
        f.into()
    }

    fn kata_ready() -> KataHost {
        KataHost {
            native_linux: true,
            kvm: true,
            runtime: Some(KATA_SHIM_RUNTIME.into()),
        }
    }

    #[test]
    fn kata_runs_the_session_under_the_kata_runtime() -> Result<()> {
        let c = cfg(ConfigFile {
            runtime: Some(Runtime::Kata),
            ..Default::default()
        });
        let f = HostFacts {
            kata: kata_ready(),
            ..facts()
        };
        let a = assemble(&c, &paths(), &f, &git(), &req())?;
        assert!(
            a.spec
                .to_args()
                .join(" ")
                .contains("--runtime io.containerd.kata.v2")
        );
        // The seccomp profile is passed on as before (none without docker).
        assert_eq!(a.spec.seccomp, None);
        let plain = assemble(&cfg(ConfigFile::default()), &paths(), &f, &git(), &req())?;
        assert!(!plain.spec.to_args().contains(&"--runtime".to_string()));
        Ok(())
    }

    #[test]
    fn kata_refuses_instead_of_falling_back_to_runc() {
        let c = cfg(ConfigFile {
            runtime: Some(Runtime::Kata),
            ..Default::default()
        });
        let refused = |kata: KataHost| {
            let f = HostFacts { kata, ..facts() };
            assemble(&c, &paths(), &f, &git(), &req())
                .err()
                .map_or_else(String::new, |e| e.to_string())
        };
        assert!(
            refused(KataHost {
                native_linux: false,
                ..kata_ready()
            })
            .contains("native Linux")
        );
        assert!(
            refused(KataHost {
                kvm: false,
                ..kata_ready()
            })
            .contains("/dev/kvm")
        );
        assert!(
            refused(KataHost {
                runtime: None,
                ..kata_ready()
            })
            .contains("containerd-shim-kata-v2")
        );
    }

    #[test]
    fn kata_runtime_is_read_from_the_daemon_runtimes() {
        assert_eq!(
            kata_runtime_in(
                r#"{"io.containerd.runc.v2":{},"kata":{"path":"/opt/kata/bin/kata-runtime"},"runc":{}}"#
            ),
            Some("kata".into())
        );
        assert_eq!(kata_runtime_in(r#"{"runc":{}}"#), None);
        assert_eq!(kata_runtime_in("not json"), None);
    }

    /// `req()` with the given toolchains resolved, as `execute` would.
    fn req_with(names: &[&str]) -> RunRequest {
        let owned: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
        RunRequest {
            toolchains: toolchain::resolve(&owned).unwrap_or_default(),
            ..req()
        }
    }

    fn plan() -> ProxyPlan {
        ProxyPlan {
            sidecar: "mistral_here-foo-abcd-secrets".into(),
            placeholders: vec![
                ("MISTRAL_API_KEY".into(), "mistral-test-ph".into()),
                ("GH_TOKEN".into(), "gho_ph".into()),
            ],
            ca_file: "/home/axel/.config/mistral_here/secrets/s/ca.pem".into(),
            config_file: "/home/axel/.config/mistral_here/secrets/s/proxy.json".into(),
        }
    }

    /// In proxy mode no token file reaches the session: it gets placeholders,
    /// the session CA, the sidecar's network namespace and the redirect switch.
    #[test]
    fn a_proxy_session_holds_placeholders_and_no_token() -> Result<()> {
        let conf = cfg(ConfigFile {
            secrets: Some(Secrets::Proxy),
            git_mode: Some(GitMode::Full),
            gh: Some(true),
            ..Default::default()
        });
        let with_exe = HostFacts {
            exe: Some("/usr/local/bin/mistral_here".into()),
            ..facts()
        };
        let request = RunRequest {
            proxy: Some(plan()),
            ..req()
        };
        let a = assemble(&conf, &paths(), &with_exe, &git(), &request)?;
        assert!(a.spec.env_files.is_empty(), "{:?}", a.spec.env_files);
        let s = a.spec.to_args().join(" ");
        assert!(!s.contains("--env-file"));
        assert!(!s.contains("gho_test"), "the real gh token never travels");
        assert!(s.contains("--network container:mistral_here-foo-abcd-secrets"));
        assert!(!s.contains("--hostname"));
        assert!(s.contains("-e MISTRAL_API_KEY=mistral-test-ph"));
        assert!(s.contains("-e GH_TOKEN=gho_ph"));
        assert!(s.contains(
            "-v /home/axel/.config/mistral_here/secrets/s/ca.pem:/usr/local/share/ca-certificates/mistral_here.crt:ro"
        ));
        assert!(
            s.contains("-e NODE_EXTRA_CA_CERTS=/usr/local/share/ca-certificates/mistral_here.crt")
        );
        assert!(s.contains("--cap-add NET_ADMIN"));
        assert!(s.contains("-e MH_SECRETS_MODE=proxy"));
        assert!(s.contains("-e MH_PROXY_GID=65532"));
        assert_eq!(a.info.secrets, Secrets::Proxy);

        let args = sidecar_args(&with_exe, &request, &plan()).join(" ");
        assert!(
            args.starts_with("run -d --rm --name mistral_here-foo-abcd-secrets --cap-drop ALL")
        );
        assert!(args.contains("--user 1000:65532"));
        assert!(args.contains(
            "-v /usr/local/bin/mistral_here:/usr/local/lib/mistral_here/mistral_here-proxy:ro"
        ));
        assert!(args.ends_with("mistral_here:base proxy --config /run/mistral_here/proxy.json"));
        assert!(
            !args.contains("--runtime"),
            "the sidecar always runs on runc"
        );
        Ok(())
    }

    /// The sidecar gets its files (config 0600 with the real tokens, the CA
    /// with the company CA after it) and one `docker run -d`; dropping it
    /// removes the container and the files.
    #[test]
    fn start_sidecar_writes_its_files_and_cleans_up() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let fake = crate::docker::fake::FakeDocker::new()?;
        let tmp = tempfile::tempdir()?;
        let host = HostPaths::new(tmp.path().to_path_buf(), tmp.path().join("cfg"));
        let company = tmp.path().join("company.pem");
        fs::write(&company, "COMPANY CA\n")?;
        let conf = cfg(ConfigFile {
            secrets: Some(Secrets::Proxy),
            tls: crate::config::TlsFile {
                ca: Some(company.display().to_string()),
                ..Default::default()
            },
            ..Default::default()
        });
        let dir = host.config_dir.join("secrets").join("s");
        let p = ProxyPlan {
            ca_file: dir.join("ca.pem"),
            config_file: dir.join("proxy.json"),
            ..plan()
        };
        let rules = vec![crate::proxy::SecretRule {
            name: "MISTRAL_API_KEY".into(),
            placeholder: "mistral-test-ph".into(),
            secret: "mistral-test-real".into(),
            hosts: vec!["api.mistral.ai".into()],
        }];
        let with_exe = HostFacts {
            exe: Some("/usr/local/bin/mistral_here".into()),
            ..facts()
        };
        let sidecar = start_sidecar(&fake.docker, &conf, &host, &with_exe, &req(), &p, rules)?;
        let config = fs::read_to_string(&p.config_file)?;
        assert!(config.contains("mistral-test-real"));
        assert!(config.contains("COMPANY CA"));
        assert_eq!(
            fs::metadata(&p.config_file)?.permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::metadata(&dir)?.permissions().mode() & 0o777, 0o700);
        let bundle = fs::read_to_string(&p.ca_file)?;
        assert!(bundle.contains("BEGIN CERTIFICATE"));
        assert!(bundle.ends_with("COMPANY CA\n"));
        assert!(
            fake.calls()
                .iter()
                .any(|c| c.starts_with("run -d --rm --name mistral_here-foo-abcd-secrets"))
        );
        drop(sidecar);
        assert!(
            fake.calls()
                .iter()
                .any(|c| c == "rm -f mistral_here-foo-abcd-secrets")
        );
        assert!(!dir.exists());
        Ok(())
    }

    #[test]
    fn the_banner_names_every_axis() -> Result<()> {
        let conf = cfg(ConfigFile {
            secrets: Some(Secrets::Proxy),
            net_mode: Some(NetMode::Allowlist),
            ..Default::default()
        });
        let request = RunRequest {
            mcp: vec!["x".into()],
            ..req()
        };
        let a = assemble(&conf, &paths(), &facts(), &git(), &req())?;
        print_banner(&conf, &request, &a, &git(), true);
        print_banner(&cfg(ConfigFile::default()), &req(), &a, &git(), false);
        Ok(())
    }

    #[test]
    fn proxy_mode_refuses_what_it_cannot_honour() {
        let conf = cfg(ConfigFile {
            secrets: Some(Secrets::Proxy),
            ..Default::default()
        });
        let request = RunRequest {
            proxy: Some(plan()),
            ..req()
        };
        let err = assemble(&conf, &paths(), &facts(), &git(), &request)
            .err()
            .map_or_else(String::new, |e| e.to_string());
        assert!(err.contains("needs mistral_here running on Linux"), "{err}");
        let with_net = cfg(ConfigFile {
            secrets: Some(Secrets::Proxy),
            docker_args: vec!["--network".into(), "x".into()],
            ..Default::default()
        });
        let with_exe = HostFacts {
            exe: Some("/bin/mistral_here".into()),
            ..facts()
        };
        let err = assemble(&with_net, &paths(), &with_exe, &git(), &request)
            .err()
            .map_or_else(String::new, |e| e.to_string());
        assert!(err.contains("remove --network"), "{err}");
    }

    #[test]
    fn placeholders_keep_the_shape_of_the_token() {
        assert_eq!(
            placeholder_for("mistral-test-abcdefghijklmnop", "ff00"),
            "mistral-test-ff00"
        );
        assert_eq!(placeholder_for("gho_abcdef", "ff00"), "gho_ff00");
        assert_eq!(placeholder_for("plainsecret", "ff00"), "ff00");
    }

    #[test]
    fn proxy_plan_finds_the_tokens_and_gives_each_a_placeholder() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let token = tmp.path().join("token");
        fs::write(&token, "MISTRAL_API_KEY=mistral-test-real\n")?;
        let conf = cfg(ConfigFile {
            secrets: Some(Secrets::Proxy),
            git_mode: Some(GitMode::Full),
            gh: Some(true),
            ..Default::default()
        });
        let f = HostFacts {
            token_file: Some(token),
            ..facts()
        };
        let (p, rules) = proxy_plan(&paths(), &conf, &f, &req())?;
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].name, "MISTRAL_API_KEY");
        assert_eq!(rules[0].secret, "mistral-test-real");
        assert!(rules[0].placeholder.starts_with("mistral-test-"));
        assert_ne!(rules[0].placeholder, rules[0].secret);
        assert_eq!(
            rules[0].hosts,
            vec!["api.mistral.ai", "chat.mistral.ai", "auth.mistral.ai"]
        );
        assert_eq!(rules[1].name, "GH_TOKEN");
        assert_eq!(rules[1].secret, "gho_test");
        assert!(p.sidecar.ends_with("-secrets"));
        assert_eq!(p.placeholders.len(), 2);
        assert!(
            p.config_file
                .ends_with("secrets/20260919-120000-abcd/proxy.json")
        );
        Ok(())
    }

    /// A dispatcher session gets the directory tool and says so in its info;
    /// its name is claimed when the line opens, the folder's by default, and
    /// a bad name closes the line again.
    #[test]
    fn a_dispatcher_session_is_listed_under_its_name() -> Result<()> {
        let plain = assemble(
            &cfg(ConfigFile::default()),
            &paths(),
            &facts(),
            &git(),
            &req(),
        )?;
        assert!(
            !plain
                .spec
                .to_args()
                .join(" ")
                .contains("MISTRAL_HERE_PHONE_DIRECTORY")
        );
        assert!(!plain.info.phone_dispatcher);
        let on = cfg(ConfigFile {
            phone_dispatcher: Some(crate::config::PhoneDispatcher::On(true)),
            ..ConfigFile::default()
        });
        let a = assemble(&on, &paths(), &facts(), &git(), &req())?;
        assert!(
            a.spec
                .to_args()
                .join(" ")
                .contains("-e MISTRAL_HERE_PHONE_DIRECTORY=1")
        );
        assert!(a.info.phone_dispatcher);

        let dir = tempfile::tempdir()?;
        let root = dir.path().join("phone");
        let cwd = Path::new("/home/ni/my project");
        assert_eq!(
            open_phone(&on, &root, cwd, "111-111111-1111")?,
            "my-project"
        );
        assert_eq!(
            open_phone(&on, &root, cwd, "222-222222-2222")?,
            "my-project-2"
        );
        let off = cfg(ConfigFile::default());
        assert_eq!(open_phone(&off, &root, cwd, "333-333333-3333")?, "");
        let bad = cfg(ConfigFile {
            phone_dispatcher: Some(crate::config::PhoneDispatcher::Named("../x".into())),
            ..ConfigFile::default()
        });
        assert!(open_phone(&bad, &root, cwd, "444-444444-4444").is_err());
        assert!(!root.join("444-444444-4444").exists());
        Ok(())
    }

    /// Only this number's inbox and outbox reach the container, the number is
    /// in its environment and prompt, and the phone server is granted for this
    /// session only, through VIBE_MCP_SERVERS.
    #[test]
    fn the_phone_mounts_only_its_own_mailbox() -> Result<()> {
        let conf = cfg(ConfigFile::default());
        let a = assemble(&conf, &paths(), &facts(), &git(), &req())?;
        let args = a.spec.to_args();
        let s = args.join(" ");
        assert!(s.contains(
            "-v /home/axel/.cache/mistral_here/phone/987-223323-2323/inbox:/var/lib/mistral_here/phone/inbox "
        ));
        assert!(s.contains(
            "-v /home/axel/.cache/mistral_here/phone/987-223323-2323/outbox:/var/lib/mistral_here/phone/outbox "
        ));
        assert!(!s.contains("/home/axel/.cache/mistral_here/phone:"));
        assert!(s.contains("-e MISTRAL_HERE_PHONE=987-223323-2323"));
        assert_eq!(a.info.phone, "987-223323-2323");
        let grants = args
            .iter()
            .find_map(|a| a.strip_prefix("VIBE_MCP_SERVERS="))
            .ok_or_else(|| anyhow::anyhow!("no VIBE_MCP_SERVERS"))?;
        let servers: serde_json::Value = serde_json::from_str(grants)?;
        assert_eq!(servers[0]["name"], "phone");
        assert_eq!(servers[0]["transport"], "stdio");
        assert_eq!(
            servers[0]["args"][0],
            "/home/ni/.mistral_here/plugin/phone/server.py"
        );

        let none = RunRequest {
            phone: String::new(),
            ..req()
        };
        let no_line = assemble(&conf, &paths(), &facts(), &git(), &none)?;
        let no_line_args = no_line.spec.to_args().join(" ");
        assert!(!no_line_args.contains("/phone/"));
        assert!(!no_line_args.contains("MISTRAL_HERE_PHONE="));
        assert!(!no_line_args.contains("VIBE_MCP_SERVERS="));
        Ok(())
    }

    #[test]
    fn tmp_is_the_session_dir_under_the_cache_home_not_a_tmpfs() -> Result<()> {
        let c = cfg(ConfigFile::default());
        let a = assemble(&c, &paths(), &facts(), &git(), &req())?;
        let s = a.spec.to_args().join(" ");
        assert!(s.contains("-v /home/axel/.cache/mistral_here/tmp/20260919-120000-abcd:/tmp "));
        assert!(!s.contains("-v /tmp/"));
        assert!(!s.contains("--tmpfs"));
        Ok(())
    }

    fn uid_of(p: &Path) -> Result<u32> {
        use std::os::unix::fs::MetadataExt;
        Ok(fs::metadata(p)?.uid())
    }

    fn mode_of(p: &Path) -> Result<u32> {
        use std::os::unix::fs::MetadataExt;
        Ok(fs::symlink_metadata(p)?.mode() & 0o777)
    }

    #[test]
    fn session_tmp_is_created_private() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let uid = uid_of(tmp.path())?;
        let root = tmp.path().join("mistral_here-x");
        let dir = create_session_tmp(&root, uid, "s1")?;
        assert_eq!(dir, root.join("s1"));
        assert_eq!(mode_of(&root)?, 0o700);
        assert_eq!(mode_of(&dir)?, 0o700);
        // A second session reuses the root.
        create_session_tmp(&root, uid, "s2")?;
        assert!(root.join("s2").is_dir());
        Ok(())
    }

    #[test]
    fn session_tmp_creates_missing_parents_of_the_root() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let uid = uid_of(tmp.path())?;
        let root = tmp.path().join("cache").join("mistral_here").join("tmp");
        let dir = create_session_tmp(&root, uid, "s1")?;
        assert!(dir.is_dir());
        assert_eq!(mode_of(&root)?, 0o700);
        Ok(())
    }

    #[test]
    fn session_tmp_refuses_a_root_that_is_not_ours_and_private() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        let uid = uid_of(tmp.path())?;

        let open = tmp.path().join("open");
        fs::create_dir(&open)?;
        fs::set_permissions(&open, fs::Permissions::from_mode(0o755))?;
        assert!(create_session_tmp(&open, uid, "s").is_err());
        assert!(!open.join("s").exists());

        let target = tmp.path().join("target");
        fs::create_dir(&target)?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700))?;
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&target, &link)?;
        assert!(create_session_tmp(&link, uid, "s").is_err());
        assert!(!target.join("s").exists());

        let theirs = tmp.path().join("theirs");
        assert!(create_session_tmp(&theirs, uid.wrapping_add(1), "s").is_err());
        assert!(!theirs.join("s").exists());
        Ok(())
    }

    #[test]
    fn removing_session_tmp_gets_past_read_only_dirs() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("s");
        let locked = dir.join("a").join("locked");
        fs::create_dir_all(&locked)?;
        fs::write(locked.join("f"), "x")?;
        fs::write(dir.join("g"), "y")?;
        std::os::unix::fs::symlink(tmp.path(), dir.join("up"))?;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500))?;
        assert!(remove_what_we_can(&dir));
        assert!(!dir.exists());
        assert!(tmp.path().exists(), "a symlink is removed, not followed");
        remove_session_tmp(&tmp.path().join("gone"));
        Ok(())
    }

    #[test]
    fn global_git_ignore_is_mounted_and_git_is_pointed_at_it() -> Result<()> {
        let c = cfg(ConfigFile::default());
        let a = assemble(&c, &paths(), &facts(), &git(), &req())?;
        let s = a.spec.to_args().join(" ");
        assert!(s.contains("-v /home/axel/.config/git/ignore:/home/ni/.mistral_here/gitignore:ro"));
        assert!(s.contains("-e GIT_CONFIG_COUNT=1"));
        assert!(s.contains("-e GIT_CONFIG_KEY_0=core.excludesFile"));
        assert!(s.contains("-e GIT_CONFIG_VALUE_0=/home/ni/.mistral_here/gitignore"));

        let none = HostFacts {
            gitignore: None,
            ..facts()
        };
        let a = assemble(&c, &paths(), &none, &git(), &req())?;
        let s = a.spec.to_args().join(" ");
        assert!(!s.contains("gitignore"));
        assert!(!s.contains("GIT_CONFIG_"));
        Ok(())
    }

    #[test]
    fn ro_mode_mounts_git_read_only_and_no_ssh() -> Result<()> {
        let c = cfg(ConfigFile {
            ssh: Some(true),
            gh: Some(true),
            ..Default::default()
        });
        let a = assemble(&c, &paths(), &facts(), &git(), &req())?;
        let s = a.spec.to_args().join(" ");
        assert!(s.contains("-v /home/axel/data/development/foo:/home/ni/data/development/foo "));
        assert!(s.contains(
            "-v /home/axel/data/development/foo/.git:/home/ni/data/development/foo/.git:ro"
        ));
        assert!(s.contains("-v /home/axel/.config/mistral_here/home:/home/ni/.vibe "));
        assert!(s.contains("-e VIBE_HOME=/home/ni/.vibe"));
        assert!(s.contains("-e MH_GIT_MODE=ro"));
        assert!(s.contains("--env-file /home/axel/.config/mistral_here/token"));
        assert!(!s.contains("SSH_AUTH_SOCK"));
        assert!(!s.contains("/.config/gh"));
        assert!(
            a.warnings
                .iter()
                .any(|w| w.contains("only mounted in git mode 'full'"))
        );
        assert!(s.contains("-w /home/ni/data/development/foo"));
        assert!(s.ends_with("-p hi"));
        assert!(s.contains("mistral_here:base vibe "));
        assert!(s.contains("-e VIBE_SYSTEM_PROMPT_ID=mistral_here"));
        assert!(s.contains("-e VIBE_SYSTEM_PROMPT_BEHAVIOR=append"));
        assert!(a.spec.container_name.starts_with("mistral_here-foo-abcd"));
        Ok(())
    }

    #[test]
    fn full_mode_with_ssh_and_gh() -> Result<()> {
        let c = cfg(ConfigFile {
            git_mode: Some(GitMode::Full),
            ssh: Some(true),
            gh: Some(true),
            ..Default::default()
        });
        let a = assemble(&c, &paths(), &facts(), &git(), &req())?;
        let s = a.spec.to_args().join(" ");
        assert!(!s.contains(".git:ro"));
        assert!(s.contains("-v /run/user/1000/ssh:/run/mistral_here/ssh-agent "));
        assert!(s.contains("-e SSH_AUTH_SOCK=/run/mistral_here/ssh-agent"));
        assert!(!s.contains("/.config/gh"));
        assert!(
            s.contains("--env-file /home/axel/.config/mistral_here/gh-20260919-120000-abcd.env")
        );
        assert!(
            !s.contains("gho_test"),
            "token must never be on the command line"
        );
        assert!(a.info.ssh && a.info.gh);
        Ok(())
    }

    #[test]
    fn the_ssh_agent_is_read_from_the_exit_code_of_ssh_add() {
        use std::process::Command;
        let exit =
            |code: &str| SshAgent::ask(Command::new("sh").args(["-c", &format!("exit {code}")]));
        assert_eq!(exit("0"), SshAgent::Keys);
        assert_eq!(exit("1"), SshAgent::NoKeys);
        assert_eq!(exit("2"), SshAgent::Unreachable);
        assert_eq!(exit("3"), SshAgent::Unchecked);
        assert_eq!(
            SshAgent::ask(&mut Command::new("/nonexistent/ssh-add")),
            SshAgent::Unchecked
        );
    }

    #[test]
    fn an_agent_without_keys_is_forwarded_with_a_warning_and_a_dead_one_skipped() -> Result<()> {
        let c = cfg(ConfigFile {
            git_mode: Some(GitMode::Full),
            ssh: Some(true),
            ..Default::default()
        });
        let warned = |w: &[String]| w.iter().any(|w| w.contains("holds no key"));
        let a = assemble(&c, &paths(), &facts(), &git(), &req())?;
        assert!(a.info.ssh && !warned(&a.warnings), "{:?}", a.warnings);

        let unchecked = HostFacts {
            ssh_agent: SshAgent::Unchecked,
            ..facts()
        };
        let a = assemble(&c, &paths(), &unchecked, &git(), &req())?;
        assert!(a.info.ssh && !warned(&a.warnings), "{:?}", a.warnings);

        let empty = HostFacts {
            ssh_agent: SshAgent::NoKeys,
            ..facts()
        };
        let a = assemble(&c, &paths(), &empty, &git(), &req())?;
        assert!(a.info.ssh && warned(&a.warnings), "{:?}", a.warnings);

        let dead = HostFacts {
            ssh_agent: SshAgent::Unreachable,
            ..facts()
        };
        let a = assemble(&c, &paths(), &dead, &git(), &req())?;
        assert!(!a.info.ssh);
        assert!(
            a.warnings
                .iter()
                .any(|w| w
                    == "--ssh requested but no ssh agent answers on /run/user/1000/ssh; skipped"),
            "{:?}",
            a.warnings
        );
        Ok(())
    }

    #[test]
    fn a_skipped_ssh_says_whether_the_socket_is_unset_or_missing() -> Result<()> {
        let c = cfg(ConfigFile {
            git_mode: Some(GitMode::Full),
            ssh: Some(true),
            ..Default::default()
        });
        let unset = HostFacts {
            ssh_auth_sock: None,
            ..facts()
        };
        let a = assemble(&c, &paths(), &unset, &git(), &req())?;
        assert!(!a.info.ssh);
        assert!(
            a.warnings
                .iter()
                .any(|w| w == "--ssh requested but SSH_AUTH_SOCK is not set; skipped"),
            "{:?}",
            a.warnings
        );
        let missing = HostFacts {
            ssh_auth_sock: None,
            ssh_auth_sock_missing: Some("/tmp/gone/agent.1".into()),
            ..facts()
        };
        let a = assemble(&c, &paths(), &missing, &git(), &req())?;
        assert!(!a.info.ssh);
        assert!(
            a.warnings.iter().any(|w| w
                == "--ssh requested but SSH_AUTH_SOCK points to /tmp/gone/agent.1, which does not exist; skipped"),
            "{:?}",
            a.warnings
        );
        Ok(())
    }

    #[test]
    fn yolo_full_refused_without_i_know() {
        let c = cfg(ConfigFile {
            git_mode: Some(GitMode::Full),
            ..Default::default()
        });
        let mut r = req();
        r.yolo = true;
        assert!(assemble(&c, &paths(), &facts(), &git(), &r).is_err());
        r.i_know = true;
        let a = assemble(&c, &paths(), &facts(), &git(), &r);
        assert!(a.is_ok_and(|a| { a.spec.command.contains(&"--auto-approve".to_string()) }));
    }

    #[test]
    fn a_jdk_without_the_jvm_toolchain_is_ignored_with_a_note() -> Result<()> {
        let c = cfg(ConfigFile {
            jdk: Some(crate::config::Jdk::try_from(25).map_err(anyhow::Error::msg)?),
            ..Default::default()
        });
        let note = |r: &RunRequest| -> Result<bool> {
            let a = assemble(&c, &paths(), &facts(), &git(), r)?;
            Ok(a.warnings.iter().any(|w| w.contains("jdk = 25 is set")))
        };
        assert!(note(&req_with(&["node"]))?);
        assert!(!note(&req_with(&["jvm"]))?);
        assert!(!note(&req_with(&["android"]))?, "android brings jvm");
        let unset = cfg(ConfigFile::default());
        let a = assemble(&unset, &paths(), &facts(), &git(), &req_with(&["node"]))?;
        assert!(!a.warnings.iter().any(|w| w.contains("jdk")));
        Ok(())
    }

    #[test]
    fn missing_token_is_an_error() {
        let mut f = facts();
        f.token_file = None;
        let err = assemble(&cfg(ConfigFile::default()), &paths(), &f, &git(), &req());
        assert!(err.is_err());
    }

    #[test]
    fn env_and_mounts_and_caches() -> Result<()> {
        let c = cfg(ConfigFile {
            toolchains: vec!["jvm".into()],
            env: vec!["FOO=bar".into(), "HOSTVAR".into()],
            docker_args: vec!["--network".into(), "host".into()],
            mounts: vec![
                MountSpec {
                    path: "~/shared".into(),
                    mode: MountMode::Ro,
                    target: None,
                },
                MountSpec {
                    path: "/srv/data".into(),
                    mode: MountMode::Rw,
                    target: Some("/data".into()),
                },
            ],
            tls: crate::config::TlsFile {
                truststore: Some("~/certs/cacerts".into()),
                ..Default::default()
            },
            caches: crate::config::CachesFile {
                m2_exclude: Some(vec!["settings.xml".into()]),
                ..Default::default()
            },
            ..Default::default()
        });
        let a = assemble(&c, &paths(), &facts(), &git(), &req_with(&["jvm"]))?;
        let s = a.spec.to_args().join(" ");
        assert!(s.contains("-e FOO=bar"));
        assert!(s.contains("-e HOSTVAR "));
        assert!(s.contains("-v /home/axel/shared:/home/ni/shared:ro"));
        assert!(s.contains("-v /srv/data:/data "));
        assert!(s.contains("-v /home/axel/.m2:/home/ni/.m2 "));
        assert!(
            s.contains("-v /home/axel/.config/mistral_here/empty:/home/ni/.m2/settings.xml:ro")
        );
        assert!(s.contains("-v /home/axel/.gradle:/home/ni/.gradle "));
        assert!(s.contains("-v /home/axel/certs/cacerts:/home/ni/.mistral_here/cacerts:ro"));
        assert!(s.contains("-e JAVA_TOOL_OPTIONS=-Djavax.net.ssl.trustStore=/home/ni/.mistral_here/cacerts -Djavax.net.ssl.trustStorePassword=changeit"));
        assert!(!s.contains(CA_CRT));
        assert!(!s.contains("NODE_EXTRA_CA_CERTS"));
        assert!(!a.info.net_capture);
        assert!(s.contains("-e MH_NET_CAPTURE=0"));
        assert!(!s.contains(NET_OUT_DIR));
        assert!(s.contains("--network host mistral_here:base"));
        Ok(())
    }

    #[test]
    fn ca_is_mounted_and_every_non_bundle_client_is_pointed_at_it() -> Result<()> {
        let c = cfg(ConfigFile {
            tls: crate::config::TlsFile {
                ca: Some("~/company/ca.pem".into()),
                ..Default::default()
            },
            ..Default::default()
        });
        let a = assemble(&c, &paths(), &facts(), &git(), &req())?;
        let s = a.spec.to_args().join(" ");
        assert!(s.contains(
            "-v /home/axel/company/ca.pem:/usr/local/share/ca-certificates/mistral_here.crt:ro"
        ));
        assert!(
            s.contains("-e NODE_EXTRA_CA_CERTS=/usr/local/share/ca-certificates/mistral_here.crt")
        );
        assert!(s.contains("-e REQUESTS_CA_BUNDLE=/etc/ssl/certs/ca-certificates.crt"));
        assert!(s.contains("-e PIP_CERT=/etc/ssl/certs/ca-certificates.crt"));
        assert!(s.contains("-e UV_NATIVE_TLS=1"));
        assert!(s.contains("-e AWS_CA_BUNDLE=/etc/ssl/certs/ca-certificates.crt"));
        assert!(
            s.contains("-e CLOUDSDK_CORE_CUSTOM_CA_CERTS_FILE=/etc/ssl/certs/ca-certificates.crt")
        );
        // Never the PEM alone for a bundle reader: it would lose the public roots.
        for (k, v) in CA_ENV {
            if *k != "NODE_EXTRA_CA_CERTS" && *k != "UV_NATIVE_TLS" {
                assert_eq!(*v, CA_BUNDLE, "{k}");
            }
        }
        assert!(!s.contains("SSL_CERT_FILE"));
        Ok(())
    }

    /// The profile file `--security-opt seccomp=` points at is written by
    /// `prepare_host_dirs`, so a real run finds it; `--dry-run` writes nothing.
    #[test]
    fn prepare_host_dirs_writes_the_seccomp_profile() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().to_path_buf();
        let host = HostPaths::new(home.clone(), home.join("cfg"));
        let project = home.join("proj");
        fs::create_dir_all(&project)?;
        fs::create_dir_all(&host.config_dir)?;
        fs::write(host.config_dir.join("token"), "t")?;
        let hf = HostFacts {
            cwd: project.clone(),
            gitconfig: None,
            gitignore: None,
            ssh_auth_sock: None,
            known_hosts: None,
            gh_token: None,
            token_file: Some(host.config_dir.join("token")),
            empty_file: host.config_dir.join("empty"),
            ..facts()
        };
        let conf = cfg(ConfigFile {
            toolchains: vec!["docker".into()],
            ..Default::default()
        });
        let request = req_with(&["docker"]);
        let a = assemble(&conf, &host, &hf, &GitLayout::default(), &request)?;
        assert_eq!(
            a.spec.seccomp.as_deref(),
            Some(host.seccomp_file().as_path())
        );
        prepare_host_dirs(
            &host,
            &conf,
            &a.spec,
            &request.toolchains,
            &request.session_id,
            &project,
        )?;
        let text = fs::read_to_string(host.seccomp_file())?;
        let doc: serde_json::Value = serde_json::from_str(&text)?;
        assert_eq!(doc["defaultAction"], "SCMP_ACT_ERRNO");
        assert!(text.contains("\"unshare\""));
        Ok(())
    }

    #[test]
    fn docker_toolchain_relaxes_the_run_shape_and_wires_the_socket() -> Result<()> {
        let c = cfg(ConfigFile {
            toolchains: vec!["docker".into()],
            ..Default::default()
        });
        let a = assemble(&c, &paths(), &facts(), &git(), &req_with(&["docker"]))?;
        let s = a.spec.to_args().join(" ");
        assert!(!s.contains("--security-opt no-new-privileges"));
        assert!(s.contains("--security-opt apparmor=unconfined"));
        assert!(s.contains("--security-opt systempaths=unconfined"));
        assert!(s.contains("--device /dev/net/tun"));
        assert!(s.contains("--security-opt seccomp=/home/axel/.config/mistral_here/seccomp.json"));
        assert!(s.contains("--cap-drop ALL"));
        assert!(!s.contains("SYS_ADMIN"));
        let hash = short_hash("/home/axel/data/development/foo");
        assert!(s.contains(&format!(
            "-v mistral_here-containers-{hash}:/home/ni/.local/share/containers/storage "
        )));
        assert!(s.contains("-e MH_CONTAINERS=1"));
        assert!(s.contains("-e XDG_RUNTIME_DIR=/run/user/1000"));
        assert!(s.contains("-e DOCKER_HOST=unix:///run/user/1000/podman/podman.sock"));
        assert!(s.contains("-e TESTCONTAINERS_RYUK_DISABLED=true"));
        assert!(s.contains("-e TESTCONTAINERS_HOST_OVERRIDE=localhost"));
        assert!(!s.contains("RYUK_PRIVILEGED"));
        assert!(a.info.system_prompt().contains("no-new-privileges"));
        assert!(a.info.system_prompt().contains("AppArmor"));
        Ok(())
    }

    #[test]
    fn without_docker_the_run_shape_is_untouched() -> Result<()> {
        let c = cfg(ConfigFile {
            toolchains: vec!["rust".into()],
            ..Default::default()
        });
        let a = assemble(&c, &paths(), &facts(), &git(), &req_with(&["rust"]))?;
        let s = a.spec.to_args().join(" ");
        assert!(s.contains("--security-opt no-new-privileges"));
        assert!(!s.contains("apparmor"));
        assert!(!s.contains("systempaths"));
        assert!(!s.contains("--device"));
        assert!(!s.contains("seccomp="));
        assert!(!s.contains("mistral_here-containers-"));
        assert!(!s.contains("DOCKER_HOST"));
        assert!(!a.info.system_prompt().contains("no-new-privileges"));
        Ok(())
    }

    #[test]
    fn rust_caches_and_isolated() -> Result<()> {
        let c = cfg(ConfigFile {
            toolchains: vec!["rust".into()],
            caches: crate::config::CachesFile {
                isolated: Some(true),
                ..Default::default()
            },
            ..Default::default()
        });
        let a = assemble(&c, &paths(), &facts(), &git(), &req_with(&["rust"]))?;
        let s = a.spec.to_args().join(" ");
        assert!(s.contains(
            "-v /home/axel/.config/mistral_here/cache/cargo/registry:/home/ni/.cargo/registry "
        ));
        assert!(
            s.contains("-v /home/axel/.config/mistral_here/cache/cargo/git:/home/ni/.cargo/git ")
        );
        Ok(())
    }

    #[test]
    fn node_and_uv_caches() -> Result<()> {
        let c = cfg(ConfigFile {
            toolchains: vec!["node".into(), "uv".into()],
            ..Default::default()
        });
        let a = assemble(&c, &paths(), &facts(), &git(), &req_with(&["node", "uv"]))?;
        let s = a.spec.to_args().join(" ");
        assert!(s.contains("-v /home/axel/.npm:/home/ni/.npm "));
        assert!(s.contains("-v /home/axel/.cache/uv:/home/ni/.cache/uv "));
        Ok(())
    }

    #[test]
    fn cloud_none_mounts_no_credentials() -> Result<()> {
        let c = cfg(ConfigFile {
            toolchains: vec!["k8s".into()],
            ..Default::default()
        });
        let a = assemble(&c, &paths(), &facts(), &git(), &req_with(&["k8s"]))?;
        let s = a.spec.to_args().join(" ");
        assert!(!s.contains(".kube"));
        assert!(s.contains("-e MH_CLOUD_MODE=none"));
        assert!(a.warnings.iter().any(|w| w.contains("not reach a live")));
        Ok(())
    }

    #[test]
    fn cloud_ro_mounts_credentials_read_only() -> Result<()> {
        let c = cfg(ConfigFile {
            toolchains: vec!["k8s".into()],
            cloud_mode: Some(crate::config::CloudMode::Ro),
            ..Default::default()
        });
        let mut f = facts();
        f.cloud_dirs = vec!["/home/axel/.kube".into()];
        let a = assemble(&c, &paths(), &f, &git(), &req_with(&["k8s"]))?;
        let s = a.spec.to_args().join(" ");
        assert!(s.contains("-v /home/axel/.kube:/home/ni/.kube:ro"));
        assert!(s.contains("-e MH_CLOUD_MODE=ro"));
        Ok(())
    }

    #[test]
    fn cloud_mode_without_a_cloud_toolchain_warns() -> Result<()> {
        let c = cfg(ConfigFile {
            cloud_mode: Some(crate::config::CloudMode::Ro),
            ..Default::default()
        });
        let a = assemble(&c, &paths(), &facts(), &git(), &req())?;
        assert!(a.warnings.iter().any(|w| w.contains("no effect")));
        Ok(())
    }

    #[test]
    fn yolo_cloud_full_refused_without_i_know() {
        let c = cfg(ConfigFile {
            cloud_mode: Some(crate::config::CloudMode::Full),
            ..Default::default()
        });
        let mut r = req();
        r.yolo = true;
        assert!(assemble(&c, &paths(), &facts(), &git(), &r).is_err());
        r.i_know = true;
        assert!(assemble(&c, &paths(), &facts(), &git(), &r).is_ok());
    }

    #[test]
    fn allowlist_passes_domains_and_asks_for_net_admin() -> Result<()> {
        let c = cfg(ConfigFile {
            toolchains: vec!["rust".into()],
            net_mode: Some(NetMode::Allowlist),
            net_allow: vec!["example.com".into()],
            ..Default::default()
        });
        let a = assemble(&c, &paths(), &facts(), &git(), &req_with(&["rust"]))?;
        let s = a.spec.to_args().join(" ");
        assert!(s.contains("--cap-add NET_ADMIN"));
        assert!(s.contains("-e MH_NET_MODE=allowlist"));
        let allow = a
            .spec
            .env
            .iter()
            .find(|(k, _)| k == "MH_NET_ALLOW")
            .map_or_default(|(_, v)| v.clone());
        assert!(allow.contains("api.mistral.ai"));
        assert!(allow.contains("static.crates.io"));
        assert!(allow.contains("example.com"));
        Ok(())
    }

    #[test]
    fn full_net_mode_adds_no_capability() -> Result<()> {
        let a = assemble(
            &cfg(ConfigFile::default()),
            &paths(),
            &facts(),
            &git(),
            &req(),
        )?;
        let s = a.spec.to_args().join(" ");
        assert!(!s.contains("NET_ADMIN"));
        assert!(!s.contains("MH_NET_ALLOW"));
        assert!(s.contains("-e MH_NET_MODE=full"));
        Ok(())
    }

    #[test]
    fn bundled_plugin_and_net_view_are_mounted_read_only() -> Result<()> {
        let a = assemble(
            &cfg(ConfigFile::default()),
            &paths(),
            &facts(),
            &git(),
            &req(),
        )?;
        let s = a.spec.to_args().join(" ");
        assert!(s.contains(
            "-v /home/axel/.config/mistral_here/plugin:/home/ni/.mistral_here/plugin:ro"
        ));
        assert!(s.contains(
            "-v /home/axel/.config/mistral_here/logs/view/20260919-120000-abcd:/home/ni/.mistral_here/net:ro"
        ));
        assert!(s.contains("-e MH_PLUGIN_DIR=/home/ni/.mistral_here/plugin"));
        // The captures themselves must never be visible to the container.
        assert!(!s.contains("logs/net:"));
        Ok(())
    }

    #[test]
    fn same_user_name_keeps_paths() -> Result<()> {
        let c = cfg(ConfigFile {
            user: Some("axel".into()),
            ..Default::default()
        });
        let a = assemble(&c, &paths(), &facts(), &git(), &req())?;
        assert_eq!(
            a.spec.workdir,
            PathBuf::from("/home/axel/data/development/foo")
        );
        Ok(())
    }

    fn strings(s: &[&str]) -> Vec<String> {
        s.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn project_dir_name_is_the_sanitized_container_path() {
        assert_eq!(
            vibe_project_dir_name(Path::new("/home/ni/data/my.proj_x")),
            "-home-ni-data-my-proj-x"
        );
    }

    #[test]
    fn a_conversation_is_a_saved_session_under_logs() -> Result<()> {
        let home = tempfile::tempdir()?;
        let cwd = Path::new("/home/ni/p");
        assert!(!has_conversation(home.path(), cwd), "no logs dir");
        let dir = home.path().join("logs/session/unified");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("notes.txt"), "")?;
        assert!(has_conversation(home.path(), cwd), "any entry counts");
        Ok(())
    }

    #[test]
    fn resume_flags_are_dropped_only_without_a_conversation() {
        let args = strings(&["--resume", "--model", "opus", "-c", "--continue", "-r"]);
        assert_eq!(drop_resume(&args, true), (args.clone(), false));
        assert_eq!(
            drop_resume(&args, false),
            (strings(&["--model", "opus"]), true)
        );
        let with_id = strings(&["--resume", "0b1c", "-r", "abcd"]);
        assert_eq!(drop_resume(&with_id, false), (with_id.clone(), false));
        let plain = strings(&["-p", "hi"]);
        assert_eq!(drop_resume(&plain, false), (plain.clone(), false));
    }

    #[test]
    fn nothing_to_resume_starts_fresh_with_a_note() -> Result<()> {
        let mut f = facts();
        f.has_conversation = false;
        let mut r = req();
        r.vibe_args = strings(&["--resume"]);
        let a = assemble(&cfg(ConfigFile::default()), &paths(), &f, &git(), &r)?;
        assert!(!a.spec.command.contains(&"--resume".to_string()));
        assert!(
            a.warnings
                .iter()
                .any(|w| w.contains("no earlier conversation"))
        );
        let kept = assemble(&cfg(ConfigFile::default()), &paths(), &facts(), &git(), &r)?;
        assert!(kept.spec.command.contains(&"--resume".to_string()));
        Ok(())
    }

    #[test]
    fn host_dirs_are_prepared_for_an_assembled_run() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().join("home");
        let paths = HostPaths::new(home.clone(), home.join(".config/mistral_here"));
        fs::create_dir_all(&paths.config_dir)?;
        fs::write(paths.token_file(), "MISTRAL_API_KEY=x\n")?;
        let c = cfg(ConfigFile {
            net_capture: Some(true),
            ..Default::default()
        });
        let mut f = HostFacts::gather(&paths, &c)?;
        assert_eq!(f.token_file.as_deref(), Some(paths.token_file().as_path()));
        assert!(!f.has_conversation);
        let project = home.join("proj");
        f.cwd = project.clone();

        // An earlier session of this project and one of another project.
        let log = paths.net_log_dir();
        fs::create_dir_all(&log)?;
        for (id, cwd) in [
            ("20261101-000000-aaaa", &project),
            ("20261101-000000-bbbb", &home),
        ] {
            let mut info = session_info(&c, &f, &req(), cwd, &[], true, false, false);
            info.session_id = id.into();
            info.cwd_host = cwd.clone();
            let files = crate::net::SessionFiles::new(&log, id);
            fs::write(&files.info, serde_json::to_string(&info)?)?;
            fs::write(&files.summary, "{}")?;
        }

        let r = req();
        let a = assemble(&c, &paths, &f, &git(), &r)?;
        prepare_host_dirs(&paths, &c, &a.spec, &[], &r.session_id, &project)?;
        assert!(paths.plugin_dir().join("phone/server.py").exists());
        assert!(paths.config_dir.join("empty").exists());
        assert!(project.exists(), "rw mount source created");
        let staged: Vec<_> = fs::read_dir(paths.net_view_dir(&r.session_id))?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            staged,
            ["20261101-000000-aaaa.summary.json"],
            "only this project"
        );

        // Onboarding is not written twice; staging again starts from scratch.
        prepare_host_dirs(&paths, &c, &a.spec, &[], &r.session_id, &project)?;
        Ok(())
    }
}
