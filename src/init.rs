//! `mistral_here init`: config skeleton, token, seeded container home, shell integration.

use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::cli::InitArgs;
use crate::config::{ConfigFile, DEFAULT_USER};
use crate::image::USER_DOCKERFILE_TEMPLATE;
use crate::paths::{HostPaths, PathRewriter};

/// Commented starter written when no global config exists.
pub const CONFIG_TEMPLATE: &str = "\
# mistral_here global configuration. Project files (.mistral_here/config.toml)
# override these values; lists (toolchains, env, mounts, docker_args) are appended.
#
# toolchains = [\"rust\"]        # see `mistral_here toolchains`; any combination
# (`node = true`, `uv = true` and `image = \"rust\"|\"jvm\"|\"base\"` still load and
#  are translated into toolchains, with a note at start)
# jdk = 21                      # JDK of the jvm toolchain: 21, 25 or 27
# image = \"my/dev:latest\"     # custom local image instead of the toolchain chain
# user = \"ni\"                 # container user name; set to your host user for identical paths
# git_mode = \"ro\"             # ro | commit | full
# ssh = false                   # forward ssh agent (git mode full only)
# gh = false                    # mount gh config read-only (git mode full only)
# net_capture = false          # record network traffic (pcap) for `net show/top/grep`
# net_retention_days = 90
# update_check = true           # once a day, offer a newer mistral_here and Mistral Vibe
#                               # (MISTRAL_HERE_NO_UPDATE_CHECK=1 turns it off too)
# vibe_version = \"latest\"   # \"latest\" follows PyPI (checked daily, offered at start);
#                               # \"3.2.7\" pins and stops the check
# memory = \"8g\"               # the default; \"none\" removes the limit
# cpus = 4
# env = [\"EDITOR=nano\", \"MY_HOST_VAR\"]
# docker_args = []
#
# [[mounts]]
# path = \"~/shared\"
# mode = \"ro\"                 # ro | rw
# target = \"/shared\"          # optional, defaults to the home-rewritten host path
#
# [caches]
# isolated = false              # true: use ~/.config/mistral_here/cache instead of host caches
# m2 = \"~/.m2\"
# gradle = \"~/.gradle\"
# cargo = \"~/.cargo\"
# npm = \"~/.npm\"
# uv = \"~/.cache/uv\"
# pip = \"~/.cache/pip\"
# go = \"~/go/pkg/mod\"
# pub = \"~/.pub-cache\"
# conan = \"~/.conan2\"
# android = \"~/Android/Sdk\"
# m2_exclude = [\"settings.xml\"]
# gradle_exclude = [\"gradle.properties\"]
#
# [tls]
# ca = \"~/company/ca.pem\"          # company CA, trusted by every client in the container
# truststore = \"~/certs/cacerts\"   # pre-built JKS/PKCS12 for the JVM instead
# truststore_password = \"changeit\"
";

/// Marker written after the first successful seed.
const SEED_MARKER: &str = ".mistral_here_seeded";
/// Files larger than this are copied verbatim without path rewriting.
const REWRITE_LIMIT: u64 = 2 * 1024 * 1024;

pub fn run(paths: &HostPaths, args: &InitArgs) -> Result<()> {
    fs::create_dir_all(&paths.config_dir)
        .with_context(|| format!("creating {}", paths.config_dir.display()))?;
    ensure_file(&paths.global_config(), CONFIG_TEMPLATE)?;
    ensure_file(&paths.user_dockerfile(), USER_DOCKERFILE_TEMPLATE)?;
    fs::create_dir_all(paths.net_log_dir())?;
    fs::create_dir_all(paths.container_home())?;
    println!("config:     {}", paths.global_config().display());
    println!("dockerfile: {}", paths.user_dockerfile().display());

    if !args.no_token {
        setup_token(paths, args)?;
    }

    let user = ConfigFile::load(&paths.global_config())?
        .user
        .unwrap_or_else(|| DEFAULT_USER.to_string());
    seed_home(paths, &user, &args.seed, args.reseed)?;

    let config_home = xdg_config_home(paths);
    if !args.no_shell {
        install_fish_completions(&config_home)?;
    }
    offer_global_gitignore(&config_home, args.yes)?;
    println!("done. Try: cd <project> && mistral_here");
    Ok(())
}

fn ensure_file(path: &Path, content: &str) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    fs::write(path, content).with_context(|| format!("writing {}", path.display()))
}

fn setup_token(paths: &HostPaths, args: &InitArgs) -> Result<()> {
    let token_file = paths.token_file();
    if args.token.is_none() && !args.token_stdin && token_file_valid(&token_file) {
        println!("token:      {} (exists, keeping)", token_file.display());
        return Ok(());
    }
    let token = if let Some(t) = &args.token {
        t.trim().to_string()
    } else if args.token_stdin {
        let mut s = String::new();
        io::stdin().read_to_string(&mut s)?;
        s.trim().to_string()
    } else if let Some(t) = env_api_key() {
        t
    } else {
        obtain_token_interactively()?
    };
    if token.is_empty() {
        bail!("empty token");
    }
    write_token(&token_file, &token)?;
    println!("token:      {} (written, mode 600)", token_file.display());
    Ok(())
}

/// An existing token file counts only when it holds a real-looking token.
fn token_file_valid(path: &Path) -> bool {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| extract_token(&t))
        .is_some()
}

/// A `MISTRAL_API_KEY` already in the environment counts as the token and
/// skips the browser flow entirely.
fn env_api_key() -> Option<String> {
    std::env::var("MISTRAL_API_KEY")
        .ok()
        .and_then(|t| extract_token(&t))
}

/// Runs `vibe --setup` with the terminal attached, then asks for an API key.
/// The browser sign-in does not print a key (it is stored locally, not
/// shown), so the user pastes one from the Mistral console instead.
fn obtain_token_interactively() -> Result<String> {
    println!("running `vibe --setup` (browser sign-in)...");
    let status = Command::new("vibe")
        .arg("--setup")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .context("running `vibe --setup` (is vibe installed on the host?)")?;
    if !status.success() {
        eprintln!("vibe --setup exited with {status}; you can still paste an API key");
    }
    print!("paste a MISTRAL_API_KEY from https://console.mistral.ai/api-keys: ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    match extract_token(&line) {
        Some(t) => Ok(t),
        None => bail!("no API key found in input (expected a long token)"),
    }
}

/// Find an API key in arbitrary text: a word of at least 20 token characters.
pub fn extract_token(text: &str) -> Option<String> {
    text.split(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == '=')
        .find(|w| {
            w.len() >= 20
                && w.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
        .map(str::to_string)
}

/// Write the docker `--env-file` formatted token with mode 0600.
pub fn write_token(path: &Path, token: &str) -> Result<()> {
    write_env_file(path, "MISTRAL_API_KEY", token)
}

/// Write a one-variable docker `--env-file` with mode 0600.
pub fn write_env_file(path: &Path, key: &str, value: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, format!("{key}={value}\n"))
        .with_context(|| format!("writing {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// Host `~/.vibe` (or `$VIBE_HOME`).
fn host_vibe_dir(paths: &HostPaths) -> PathBuf {
    std::env::var_os("VIBE_HOME").map_or_else(|| paths.home.join(".vibe"), PathBuf::from)
}

fn seed_home(paths: &HostPaths, user: &str, items: &[String], reseed: bool) -> Result<()> {
    let dest = paths.container_home();
    let marker = dest.join(SEED_MARKER);
    if marker.exists() && !reseed {
        println!(
            "home:       {} (already seeded; --reseed to redo)",
            dest.display()
        );
        return Ok(());
    }
    let src_root = host_vibe_dir(paths);
    let rw = PathRewriter::new(&paths.home, user);
    let mut copied = Vec::new();
    for item in items.iter().filter(|i| !i.trim().is_empty()) {
        let src = src_root.join(item);
        if !src.exists() {
            continue;
        }
        copy_tree(&src, &dest.join(item), &rw)?;
        copied.push(item.clone());
    }
    // Nothing is inherited from the host's MCP servers: each one is granted
    // by name per session (ADR 0007), so the seeded config carries none.
    strip_mcp_servers(&dest.join("config.toml"))?;
    fs::write(&marker, format!("{}\n", copied.join(",")))?;
    println!(
        "home:       {} (seeded: {})",
        dest.display(),
        if copied.is_empty() {
            "nothing found".to_string()
        } else {
            copied.join(", ")
        }
    );
    Ok(())
}

/// Path of the host `~/.vibe/config.toml`, honouring `VIBE_HOME`.
fn host_vibe_config(paths: &HostPaths) -> PathBuf {
    host_vibe_dir(paths).join("config.toml")
}

/// The `mcp_servers` of the host `~/.vibe/config.toml`, with host paths
/// rewritten to container ones. Missing file or key yields an empty list.
fn host_mcp_servers(paths: &HostPaths, rw: &PathRewriter) -> Vec<(String, serde_json::Value)> {
    let Ok(text) = fs::read_to_string(host_vibe_config(paths)) else {
        return Vec::new();
    };
    let Ok(doc) = toml::from_str::<toml::Value>(&rw.rewrite_text(&text)) else {
        return Vec::new();
    };
    let Some(servers) = doc.get("mcp_servers").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    servers
        .iter()
        .filter_map(|s| {
            let name = s.get("name")?.as_str()?.to_string();
            let json = serde_json::to_value(s).ok()?;
            Some((name, json))
        })
        .collect()
}

/// The host MCP servers that were granted for this run, as `(name, entry)` in
/// Vibe's `mcp_servers` shape. Nothing is inherited: an MCP server can reach
/// past every shim in this tool, so it is a granted capability, not a default
/// (ADR 0007). The entries travel to the container per session through the
/// `VIBE_MCP_SERVERS` variable.
pub fn granted_mcp_servers(
    paths: &HostPaths,
    rw: &PathRewriter,
    allowed: &[String],
) -> Result<Vec<(String, serde_json::Value)>> {
    if allowed.is_empty() {
        return Ok(Vec::new());
    }
    let available = host_mcp_servers(paths, rw);
    let mut granted = Vec::new();
    let mut missing = Vec::new();
    for name in allowed {
        match available.iter().find(|(n, _)| n == name) {
            Some((_, def)) => granted.push((name.clone(), def.clone())),
            None => missing.push(name.clone()),
        }
    }
    if !missing.is_empty() {
        eprintln!(
            "mistral_here: note: mcp server(s) not found in the host configuration: {}",
            missing.join(", ")
        );
    }
    Ok(granted)
}

/// Remove `mcp_servers` from a TOML config file, so a seeded host config does
/// not leak its servers into every session. A missing file is fine.
fn strip_mcp_servers(path: &Path) -> Result<()> {
    let Ok(text) = fs::read_to_string(path) else {
        return Ok(());
    };
    let Ok(mut doc) = toml::from_str::<toml::Table>(&text) else {
        return Ok(());
    };
    if doc.remove("mcp_servers").is_none() {
        return Ok(());
    }
    let out = toml::to_string_pretty(&doc).context("serializing config")?;
    fs::write(path, out).with_context(|| format!("writing {}", path.display()))
}

/// Recursive copy; small UTF-8 files get host-home paths rewritten.
pub fn copy_tree(src: &Path, dest: &Path, rw: &PathRewriter) -> Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        // Copy the symlink target's content when it resolves; skip dangling links.
        if let Ok(resolved) = fs::canonicalize(src)
            && (resolved.is_dir() || resolved.is_file())
        {
            return copy_tree(&resolved, dest, rw);
        }
        return Ok(());
    }
    if meta.is_dir() {
        fs::create_dir_all(dest)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_tree(&entry.path(), &dest.join(entry.file_name()), rw)?;
        }
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    // Reseeding overwrites; read-only files (git pack files) must go first.
    if dest.exists() {
        fs::remove_file(dest).with_context(|| format!("replacing {}", dest.display()))?;
    }
    if meta.len() <= REWRITE_LIMIT {
        let bytes = fs::read(src)?;
        if let Ok(text) = std::str::from_utf8(&bytes) {
            fs::write(dest, rw.rewrite_text(text))?;
            fs::set_permissions(dest, meta.permissions())?;
            return Ok(());
        }
    }
    fs::copy(src, dest)?;
    Ok(())
}

/// `$XDG_CONFIG_HOME`, or `~/.config`.
pub(crate) fn xdg_config_home(paths: &HostPaths) -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| paths.home.join(".config"), PathBuf::from)
}

fn install_fish_completions(config_home: &Path) -> Result<()> {
    let fish_dir = config_home.join("fish").join("completions");
    if !fish_dir.parent().is_some_and(Path::exists) {
        return Ok(());
    }
    fs::create_dir_all(&fish_dir)?;
    for bin in ["mistral_here", "mistral_yolo"] {
        let text = crate::completions_text(clap_complete::Shell::Fish, bin);
        fs::write(fish_dir.join(format!("{bin}.fish")), text)?;
    }
    println!(
        "fish:       completions installed in {}",
        fish_dir.display()
    );
    Ok(())
}

fn offer_global_gitignore(config_home: &Path, yes: bool) -> Result<()> {
    let ignore = config_home.join("git").join("ignore");
    let existing = fs::read_to_string(&ignore).unwrap_or_default();
    if existing
        .lines()
        .any(|l| l.trim() == ".mistral_here/" || l.trim() == ".mistral_here")
    {
        return Ok(());
    }
    if !yes {
        print!(
            "add `.mistral_here/` to your global git ignore ({})? [y/N] ",
            ignore.display()
        );
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        if !matches!(line.trim(), "y" | "Y" | "yes") {
            return Ok(());
        }
    }
    if let Some(parent) = ignore.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut text = existing;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(".mistral_here/\n");
    fs::write(&ignore, text)?;
    println!("gitignore:  added .mistral_here/ to {}", ignore.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_token_from_noise() {
        let text = "Your API key:\n\n  mistral-test-abcdefghijklmnopqrstuvwxyz0123456789  \n\nStore it safely.";
        assert_eq!(
            extract_token(text).as_deref(),
            Some("mistral-test-abcdefghijklmnopqrstuvwxyz0123456789")
        );
        assert_eq!(extract_token("nothing here"), None);
        // the env-file format written by write_token must be recognised again
        assert_eq!(
            extract_token("MISTRAL_API_KEY=mistral-test-abcdefghijklmnopqrstuvwxyz\n").as_deref(),
            Some("mistral-test-abcdefghijklmnopqrstuvwxyz")
        );
    }

    #[test]
    fn existing_token_file_is_kept() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p = dir.path().join("token");
        write_token(&p, "mistral-test-abcdefghijklmnopqrstuvwxyz")?;
        assert!(token_file_valid(&p));
        fs::write(&p, "MISTRAL_API_KEY=dummy\n")?;
        assert!(!token_file_valid(&p));
        Ok(())
    }

    #[test]
    fn token_file_is_env_file_with_0600() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p = dir.path().join("token");
        write_token(&p, "mistral-test-key-abcdefghijklmnopqrstuv")?;
        assert_eq!(
            fs::read_to_string(&p)?,
            "MISTRAL_API_KEY=mistral-test-key-abcdefghijklmnopqrstuv\n"
        );
        assert_eq!(fs::metadata(&p)?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }

    #[test]
    fn the_seeded_config_loses_its_mcp_servers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        fs::create_dir_all(home.join(".vibe"))?;
        fs::write(
            home.join(".vibe/config.toml"),
            format!(
                "theme = \"dark\"\n\n[[mcp_servers]]\nname = \"x\"\ntransport = \"stdio\"\ncommand = \"{}/bin/x\"\n",
                home.display()
            ),
        )?;
        let paths = HostPaths::new(home.clone(), dir.path().join("cfg"));
        let dest = paths.container_home();
        fs::create_dir_all(&dest)?;
        copy_tree(
            &home.join(".vibe/config.toml"),
            &dest.join("config.toml"),
            &PathRewriter::new(&home, "ni"),
        )?;
        strip_mcp_servers(&dest.join("config.toml"))?;
        let text = fs::read_to_string(dest.join("config.toml"))?;
        assert!(text.contains("theme"), "{text}");
        assert!(!text.contains("mcp_servers"), "{text}");
        Ok(())
    }

    #[test]
    fn mcp_servers_are_granted_by_name_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        fs::create_dir_all(home.join(".vibe"))?;
        fs::write(
            home.join(".vibe/config.toml"),
            format!(
                "[[mcp_servers]]\nname = \"x\"\ntransport = \"stdio\"\ncommand = \"{}/bin/x\"\n\n[[mcp_servers]]\nname = \"y\"\ntransport = \"stdio\"\ncommand = \"/bin/y\"\n",
                home.display()
            ),
        )?;
        let paths = HostPaths::new(home.clone(), dir.path().join("cfg"));
        let rw = PathRewriter::new(&home, "ni");

        let granted = granted_mcp_servers(&paths, &rw, &[])?;
        assert_eq!(granted, Vec::new());

        let granted = granted_mcp_servers(&paths, &rw, &["x".into(), "nope".into()])?;
        assert_eq!(granted.len(), 1);
        assert_eq!(granted[0].0, "x");
        assert_eq!(granted[0].1["command"], "/home/ni/bin/x");
        assert_eq!(granted[0].1["transport"], "stdio");

        let granted = granted_mcp_servers(&paths, &rw, &["y".into()])?;
        assert_eq!(granted.len(), 1);
        assert_eq!(granted[0].0, "y");
        Ok(())
    }

    #[test]
    fn copy_tree_rewrites_text_and_keeps_binary() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("sub"))?;
        fs::write(src.join("config.toml"), r#"hook = "/home/axel/.vibe/x.sh""#)?;
        fs::write(src.join("sub").join("bin"), [0u8, 159, 146, 150])?;
        let dest = dir.path().join("dest");
        copy_tree(&src, &dest, &PathRewriter::new("/home/axel", "ni"))?;
        assert_eq!(
            fs::read_to_string(dest.join("config.toml"))?,
            r#"hook = "/home/ni/.vibe/x.sh""#
        );
        assert_eq!(
            fs::read(dest.join("sub").join("bin"))?,
            vec![0u8, 159, 146, 150]
        );
        // reseed over a read-only copy must succeed
        fs::set_permissions(dest.join("config.toml"), fs::Permissions::from_mode(0o444))?;
        copy_tree(&src, &dest, &PathRewriter::new("/home/axel", "ni"))?;
        Ok(())
    }

    fn init_args(token: Option<&str>) -> InitArgs {
        InitArgs {
            token: token.map(str::to_string),
            token_stdin: false,
            no_token: false,
            seed: vec!["config.toml".into(), "skills".into(), "missing".into()],
            reseed: false,
            no_shell: true,
            yes: true,
        }
    }

    #[test]
    fn the_token_is_written_and_then_kept() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = HostPaths::new(tmp.path().join("home"), tmp.path().join("cfg"));
        fs::create_dir_all(&paths.config_dir)?;
        let token = "mistral-test-abcdefghijklmnopqrstuvwxyz0123456789";
        setup_token(&paths, &init_args(Some(token)))?;
        let written = fs::read_to_string(paths.token_file())?;
        assert!(written.contains(token));
        assert!(token_file_valid(&paths.token_file()));
        // A valid file is kept when no new token is given.
        setup_token(&paths, &init_args(None))?;
        assert_eq!(fs::read_to_string(paths.token_file())?, written);
        let empty = setup_token(&paths, &init_args(Some("  ")))
            .err()
            .map_or_default(|e| e.to_string());
        assert_eq!(empty, "empty token");
        Ok(())
    }

    #[test]
    fn the_home_is_seeded_once_from_the_host_vibe_dir() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().join("home");
        let paths = HostPaths::new(home.clone(), tmp.path().join("cfg"));
        fs::create_dir_all(home.join(".vibe/skills/a"))?;
        fs::write(home.join(".vibe/config.toml"), "theme = \"dark\"\n")?;
        fs::write(home.join(".vibe/skills/a/SKILL.md"), "skill")?;
        fs::create_dir_all(paths.container_home())?;
        let items = init_args(None).seed;
        seed_home(&paths, "ni", &items, false)?;
        let dest = paths.container_home();
        assert!(dest.join("config.toml").exists());
        assert!(dest.join("skills/a/SKILL.md").exists());
        assert_eq!(
            fs::read_to_string(dest.join(SEED_MARKER))?,
            "config.toml,skills\n"
        );

        // Seeded once; a second run keeps the container's own changes.
        fs::write(dest.join("config.toml"), "theme = \"light\"\n")?;
        seed_home(&paths, "ni", &items, false)?;
        assert_eq!(
            fs::read_to_string(dest.join("config.toml"))?,
            "theme = \"light\"\n"
        );
        seed_home(&paths, "ni", &items, true)?;
        assert_eq!(
            fs::read_to_string(dest.join("config.toml"))?,
            "theme = \"dark\"\n"
        );
        Ok(())
    }

    #[test]
    fn completions_and_gitignore_go_into_the_config_home() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let config_home = tmp.path().join(".config");
        install_fish_completions(&config_home)?;
        assert!(
            !config_home.join("fish").exists(),
            "no fish, nothing written"
        );
        fs::create_dir_all(config_home.join("fish"))?;
        install_fish_completions(&config_home)?;
        assert!(
            config_home
                .join("fish/completions/mistral_yolo.fish")
                .exists()
        );

        let ignore = config_home.join("git/ignore");
        fs::create_dir_all(config_home.join("git"))?;
        fs::write(&ignore, "target")?;
        offer_global_gitignore(&config_home, true)?;
        offer_global_gitignore(&config_home, true)?;
        assert_eq!(fs::read_to_string(&ignore)?, "target\n.mistral_here/\n");
        Ok(())
    }
}
