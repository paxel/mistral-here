//! mistral_here: run Mistral Vibe inside a project-scoped Docker sandbox.

pub mod cli;
pub mod config;
pub mod docker;
pub mod git;
pub mod image;
pub mod init;
pub mod net;
pub mod paths;
pub mod phone;
pub mod plugin;
pub mod proxy;
pub mod run;
pub mod seccomp;
pub mod session;
pub mod state;
pub mod toolchain;
pub mod update;
pub mod vibe_update;

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser};

use cli::{Cli, Command, ConfigAction, NetAction, RunFlags, SUBCOMMANDS, split_args};
use config::{ConfigFile, Layers};
use image::BuildPolicy;
use paths::{HostPaths, project_dir};

/// Entry point shared by both binaries.
pub fn main_entry(yolo_binary: bool) -> ExitCode {
    match dispatch(yolo_binary) {
        Ok(code) => ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1)),
        Err(e) => {
            eprintln!("mistral_here: error: {e:#}");
            ExitCode::from(1)
        }
    }
}

fn dispatch(yolo_binary: bool) -> Result<i32> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let paths = HostPaths::from_env()?;
    if argv
        .first()
        .is_some_and(|a| SUBCOMMANDS.contains(&a.as_str()))
    {
        let mut full = vec!["mistral_here".to_string()];
        full.extend(argv);
        let cli = Cli::parse_from(full);
        return run_subcommand(&paths, cli.command).map(|()| 0);
    }
    let split = split_args(argv);
    if split.wants_help {
        RunFlags::command().print_long_help()?;
        println!();
        return Ok(0);
    }
    if split.wants_version {
        println!("mistral_here {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    let mut tool = vec!["mistral_here".to_string()];
    tool.extend(split.tool);
    let flags = RunFlags::parse_from(tool);
    let yolo = yolo_binary || flags.yolo;

    let cwd = std::env::current_dir().context("reading current directory")?;
    let layers = Layers::load(paths.global_config(), project_dir(&cwd).join("config.toml"))?;
    let cli_layer = flags.as_config_layer();
    if flags.save || flags.save_global {
        save_layer(&layers, &cli_layer, flags.save_global)?;
    }
    let cfg = layers.resolve(cli_layer);
    // Decided from the cache, so nothing is fetched before a session starts.
    // A successful update replaces this binary, so re-exec with the same
    // arguments instead of running the session with the old one.
    if !flags.dry_run
        && update::prompt_and_update(&paths, update::on_a_terminal(), cfg.update_check)
    {
        update::reexec();
    }
    // Asked after the tool's own update, which re-execs. A custom image has no
    // Mistral layer, and --no-build could not act on a "y".
    if !flags.dry_run && !flags.no_build && cfg.image.is_none() {
        vibe_update::prompt(&paths, &cfg, update::on_a_terminal());
    }
    let policy = BuildPolicy {
        force: flags.rebuild,
        no_build: flags.no_build,
        refresh_base: false,
    };
    if flags.dry_run {
        return dry_run(&cfg, &paths, yolo, flags.i_know, split.vibe);
    }
    run::execute(&cfg, &paths, policy, yolo, flags.i_know, split.vibe)
}

fn save_layer(layers: &Layers, cli_layer: &ConfigFile, global: bool) -> Result<()> {
    let (path, existing) = if global {
        (&layers.global_path, layers.global.clone())
    } else {
        (&layers.project_path, layers.project.clone())
    };
    let mut merged = existing.merged_with(cli_layer.clone());
    // Saving `--rust` twice must not list it twice.
    let mut seen = std::collections::HashSet::new();
    merged.toolchains.retain(|t| seen.insert(t.clone()));
    merged.save(path)?;
    eprintln!("mistral_here: saved to {}", path.display());
    Ok(())
}

fn dry_run(
    cfg: &config::Config,
    paths: &HostPaths,
    yolo: bool,
    i_know: bool,
    vibe_args: Vec<String>,
) -> Result<i32> {
    let facts = run::HostFacts::gather(paths, cfg)?;
    let git = git::scan(&facts.cwd)?;
    let chain = toolchain::resolve(&cfg.toolchains)?;
    let mut req = run::RunRequest {
        yolo,
        i_know,
        vibe_args,
        image_tag: run::planned_tag(cfg, paths, &facts)?,
        session_id: session::new_session_id(),
        toolchains: chain,
        mcp: cfg.mcp.clone(),
        mcp_servers: Vec::new(),
        phone: if cfg.phone {
            phone::new_number()?
        } else {
            String::new()
        },
        phone_name: String::new(),
        proxy: None,
    };
    if cfg.secrets == config::Secrets::Proxy {
        req.proxy = Some(run::proxy_plan(paths, cfg, &facts, &req)?.0);
    }
    let a = run::assemble(cfg, paths, &facts, &git, &req)?;
    for w in &a.warnings {
        eprintln!("note: {w}");
    }
    let mut out = std::io::stdout().lock();
    if let Some(plan) = &req.proxy {
        writeln!(
            out,
            "docker {}",
            run::sidecar_args(&facts, &req, plan).join(" ")
        )?;
    }
    write!(out, "docker")?;
    for arg in a.spec.to_args() {
        if arg.contains(' ') || arg.contains('"') {
            write!(out, " '{}'", arg.replace('\'', "'\\''"))?;
        } else {
            write!(out, " {arg}")?;
        }
    }
    writeln!(out)?;
    Ok(0)
}

fn run_subcommand(paths: &HostPaths, command: Command) -> Result<()> {
    match command {
        Command::Init(args) => init::run(paths, &args),
        Command::Build {
            image,
            toolchain,
            jdk,
            rebuild,
        } => {
            let cfg = load_config(
                paths,
                ConfigFile {
                    image,
                    toolchains: toolchain,
                    jdk,
                    ..Default::default()
                },
            )?;
            let tag = run::build_only(
                &cfg,
                paths,
                BuildPolicy {
                    force: rebuild,
                    ..Default::default()
                },
            )?;
            println!("{tag}");
            Ok(())
        }
        Command::Update { tc, base } => {
            let cfg = load_config(
                paths,
                ConfigFile {
                    toolchains: tc.names(),
                    jdk: tc.jdk,
                    ..Default::default()
                },
            )?;
            let version = vibe_update::update_now(paths, &cfg)?;
            if vibe_update::channel(&cfg.vibe_version).is_some() {
                println!("vibe: {version} accepted");
            } else {
                println!("vibe: pinned to {version} (vibe_version)");
            }
            let built = run::build_reporting(
                &cfg,
                paths,
                BuildPolicy {
                    force: false,
                    no_build: false,
                    refresh_base: base,
                },
            )?;
            println!(
                "vibe: {} -> {}  ({})",
                built.vibe_before.as_deref().unwrap_or("(none)"),
                built.vibe_after.as_deref().unwrap_or("(unknown)"),
                built.tag
            );
            // `update` is when someone is thinking about versions anyway.
            update::refresh_if_stale(paths, cfg.update_check);
            if let Some(latest) = update::pending(paths) {
                let exe = std::env::current_exe().unwrap_or_default();
                println!(
                    "mistral_here: {} -> {latest} available  ({})",
                    update::current(),
                    update::install_method(&exe).hint()
                );
            }
            Ok(())
        }
        Command::Config(args) => config_command(paths, args.action),
        Command::Toolchains => {
            print_toolchains();
            Ok(())
        }
        Command::Net(args) => net_command(paths, args.action),
        Command::Volumes { rm, all } => volumes_command(rm, all),
        Command::Proxy { config, port } => proxy::run(&config, port),
        Command::Completions { shell, bin } => {
            print!("{}", completions_text(shell, &bin));
            Ok(())
        }
        Command::Uninstall { purge, yes } => uninstall(paths, purge, yes),
    }
}

fn load_config(paths: &HostPaths, cli_layer: ConfigFile) -> Result<config::Config> {
    let cwd = std::env::current_dir().context("reading current directory")?;
    let layers = Layers::load(paths.global_config(), project_dir(&cwd).join("config.toml"))?;
    Ok(layers.resolve(cli_layer))
}

fn config_command(paths: &HostPaths, action: ConfigAction) -> Result<()> {
    let cwd = std::env::current_dir().context("reading current directory")?;
    let project_path = project_dir(&cwd).join("config.toml");
    match action {
        ConfigAction::Show => {
            let layers = Layers::load(paths.global_config(), project_path)?;
            println!("# global:  {}", layers.global_path.display());
            println!("# project: {}", layers.project_path.display());
            let merged = layers.global.clone().merged_with(layers.project.clone());
            print!("{}", toml::to_string_pretty(&merged)?);
            let effective = layers.resolve(ConfigFile::default());
            for note in &effective.legacy_notes {
                println!("# obsolete: {note}");
            }
            let chain = toolchain::resolve(&effective.toolchains)?;
            println!(
                "# effective: image={} toolchains={} user={} git_mode={} cloud_mode={} net_mode={} net_capture={}",
                effective.image.as_deref().unwrap_or("(chain)"),
                if chain.is_empty() {
                    "(none)".to_string()
                } else {
                    toolchain::names(&chain).join(",")
                },
                effective.user,
                effective.git_mode,
                effective.cloud_mode,
                effective.net_mode,
                effective.net_capture
            );
            Ok(())
        }
        ConfigAction::Set { key, value, global } => {
            let path = if global {
                paths.global_config()
            } else {
                project_path
            };
            config::set_key(&path, &key, &value)?;
            println!("{}: {key} = {value}", path.display());
            Ok(())
        }
        ConfigAction::Path => {
            println!("{}", paths.global_config().display());
            println!("{}", project_path.display());
            Ok(())
        }
    }
}

fn net_command(paths: &HostPaths, action: NetAction) -> Result<()> {
    let cfg = load_config(paths, ConfigFile::default())?;
    let dir = paths.net_log_dir();
    match action {
        NetAction::Last { all } => {
            let Some(files) = net::list_sessions(&dir).into_iter().next() else {
                bail!("no recorded sessions");
            };
            ensure_summaries([&files]);
            net::report::print_session(&files, all)
        }
        NetAction::Show { session_id, all } => {
            let files = net::SessionFiles::new(&dir, &session_id);
            ensure_summaries([&files]);
            net::report::print_session(&files, all)
        }
        NetAction::Top {
            days,
            project,
            limit,
        } => {
            let cwd = std::env::current_dir()?;
            let cutoff = session::now_secs().saturating_sub(i64::from(days).saturating_mul(86_400));
            let recent: Vec<net::SessionFiles> = net::list_sessions(&dir)
                .into_iter()
                .filter(|f| session::session_start_secs(&f.session_id).is_some_and(|s| s >= cutoff))
                .collect();
            ensure_summaries(&recent);
            net::report::print_top(&dir, days, project.then_some(cwd.as_path()), limit)
        }
        NetAction::Grep { host } => {
            ensure_summaries(&net::list_sessions(&dir));
            net::report::print_grep(&dir, &host)
        }
        NetAction::Shark { session_id } => {
            let id = match session_id {
                Some(id) => id,
                None => net::list_sessions(&dir)
                    .into_iter()
                    .next()
                    .map(|f| f.session_id)
                    .context("no recorded sessions")?,
            };
            net::report::shark(paths, &cfg, &id)
        }
        NetAction::Prune { days } => {
            let n = net::prune(paths, days.unwrap_or(cfg.net_retention_days))?;
            println!("removed {n} session(s)");
            Ok(())
        }
        NetAction::List { limit } => net::report::print_list(&dir, limit),
    }
}

/// Build the missing summaries of `sessions` from their captures, in the base
/// image. A failure is a warning: the views still show what they have.
fn ensure_summaries<'a>(sessions: impl IntoIterator<Item = &'a net::SessionFiles>) {
    let Ok((uid, gid)) = run::process_ids() else {
        return;
    };
    let docker = docker::Docker::default();
    let builder = net::build::Builder {
        docker: &docker,
        image: image::base_tag(&uid),
        user: format!("{uid}:{gid}"),
    };
    for files in sessions {
        if let Err(e) = builder.ensure_summary(files) {
            eprintln!("mistral_here: warning: {e:#}");
        }
    }
}

/// One line per shipped toolchain, for `mistral_here toolchains`.
fn print_toolchains() {
    // Chain order, so the listing matches how the image is layered: expensive
    // toolchains first, at the bottom, where nothing is inserted below them.
    let mut all: Vec<&toolchain::Toolchain> = toolchain::TOOLCHAINS.iter().collect();
    all.sort_by_key(|t| t.order);
    for t in all {
        let mut flags = format!("--{}", t.name);
        for a in t.aliases {
            flags.push_str(", --");
            flags.push_str(a);
        }
        let implies = if t.implies.is_empty() {
            String::new()
        } else {
            format!("  (implies {})", t.implies.join(", "))
        };
        println!("{flags:<28} {}{implies}", t.description);
    }
}

/// The named volumes of the docker toolchain on this daemon (ADR 0010).
fn mistral_here_volumes(docker: &docker::Docker) -> Vec<String> {
    docker
        .output(&["volume", "ls", "--format", "{{.Name}}"])
        .unwrap_or_default()
        .lines()
        .filter(|l| l.starts_with(&run::volume_prefix("containers")))
        .map(str::to_string)
        .collect()
}

/// `names` narrowed to one project's volumes, or all of them.
fn select_volumes(names: &[String], project: Option<&Path>) -> Vec<String> {
    let wanted: Option<String> = project.map(|p| run::volume_name("containers", p));
    names
        .iter()
        .filter(|n| wanted.as_ref().is_none_or(|w| *n == w))
        .cloned()
        .collect()
}

fn volumes_command(rm: bool, all: bool) -> Result<()> {
    let docker = docker::Docker::default();
    docker.check()?;
    let cwd = std::env::current_dir().context("reading current directory")?;
    let project = (!all).then_some(cwd.as_path());
    let names = select_volumes(&mistral_here_volumes(&docker), project);
    if names.is_empty() {
        println!(
            "no container storage volume{}",
            if all { "s" } else { " for this project" }
        );
        return Ok(());
    }
    for n in &names {
        if rm {
            docker.output(&["volume", "rm", n])?;
            println!("removed {n}");
        } else {
            println!("{n}");
        }
    }
    Ok(())
}

/// Shell completion script for one of the binaries.
pub fn completions_text(shell: clap_complete::Shell, bin: &str) -> String {
    let mut cmd = RunFlags::command()
        .name(bin.to_string())
        .subcommands(Cli::command().get_subcommands().cloned());
    let mut buf = Vec::new();
    clap_complete::generate(shell, &mut cmd, bin, &mut buf);
    String::from_utf8_lossy(&buf).to_string()
}

fn uninstall(paths: &HostPaths, purge: bool, yes: bool) -> Result<()> {
    let docker = docker::Docker::default();
    let images = docker
        .output(&[
            "images",
            "--format",
            "{{.Repository}}:{{.Tag}}",
            image::REPO,
        ])
        .unwrap_or_default();
    // Only this host user's chain; other users on the same daemon keep theirs.
    let (uid, _) = run::process_ids()?;
    let marker = format!("-u{uid}");
    let tags: Vec<&str> = images
        .lines()
        .filter(|l| !l.is_empty() && (l.contains(&format!("{marker}-")) || l.ends_with(&marker)))
        .collect();
    if !yes {
        println!(
            "will remove {} image(s){}",
            tags.len(),
            if purge {
                format!(" and {}", paths.config_dir.display())
            } else {
                String::new()
            }
        );
        print!("continue? [y/N] ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if !matches!(line.trim(), "y" | "Y" | "yes") {
            bail!("aborted");
        }
    }
    for t in &tags {
        if let Err(e) = docker.output(&["rmi", "-f", t]) {
            eprintln!("mistral_here: {e:#}");
        }
    }
    let volumes = mistral_here_volumes(&docker);
    for v in &volumes {
        if let Err(e) = docker.output(&["volume", "rm", v]) {
            eprintln!("mistral_here: {e:#}");
        }
    }
    if purge && paths.config_dir.exists() {
        std::fs::remove_dir_all(&paths.config_dir)
            .with_context(|| format!("removing {}", paths.config_dir.display()))?;
    }
    println!(
        "removed {} image(s), {} volume(s){}",
        tags.len(),
        volumes.len(),
        if purge { ", config purged" } else { "" }
    );
    println!("binary: remove with `cargo uninstall mistral-here` or delete it from your PATH");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volumes_are_selected_by_project_or_all() {
        let mine = run::volume_name("containers", Path::new("/home/axel/foo"));
        let other = run::volume_name("containers", Path::new("/home/axel/bar"));
        let names = vec![mine.clone(), other.clone()];
        assert_eq!(
            select_volumes(&names, Some(Path::new("/home/axel/foo"))),
            vec![mine]
        );
        assert_eq!(select_volumes(&names, None), names);
        assert_eq!(
            select_volumes(&names, Some(Path::new("/home/axel/baz"))),
            Vec::<String>::new()
        );
    }

    #[test]
    fn saving_does_not_repeat_toolchains() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = dir.path().join("config.toml");
        std::fs::write(&project, "toolchains = [\"dart\", \"rust\", \"rust\"]\n")?;
        let layers = Layers::load(dir.path().join("global.toml"), project.clone())?;
        let cli = ConfigFile {
            toolchains: vec!["dart".into(), "node".into()],
            ..Default::default()
        };
        save_layer(&layers, &cli, false)?;
        assert_eq!(
            ConfigFile::load(&project)?.toolchains,
            vec!["dart".to_string(), "rust".into(), "node".into()]
        );
        Ok(())
    }

    fn temp_paths() -> Result<(tempfile::TempDir, HostPaths)> {
        let dir = tempfile::tempdir()?;
        let paths = HostPaths::new(dir.path().join("home"), dir.path().join("cfg"));
        std::fs::create_dir_all(&paths.config_dir)?;
        Ok((dir, paths))
    }

    #[test]
    fn config_commands_show_set_and_locate_the_global_config() -> Result<()> {
        let (_dir, paths) = temp_paths()?;
        let config = |action| run_subcommand(&paths, Command::Config(cli::ConfigArgs { action }));
        config(ConfigAction::Path)?;
        config(ConfigAction::Set {
            key: "net_capture".into(),
            value: "true".into(),
            global: true,
        })?;
        let text = std::fs::read_to_string(paths.global_config())?;
        assert!(text.contains("net_capture = true"), "{text}");
        config(ConfigAction::Show)?;
        let bad = config(ConfigAction::Set {
            key: "no_such_key".into(),
            value: "1".into(),
            global: true,
        });
        assert!(bad.is_err());
        Ok(())
    }

    #[test]
    fn listing_commands_print_without_docker() -> Result<()> {
        let (_dir, paths) = temp_paths()?;
        run_subcommand(&paths, Command::Toolchains)?;
        run_subcommand(
            &paths,
            Command::Completions {
                shell: clap_complete::Shell::Fish,
                bin: "mistral_here".into(),
            },
        )?;
        assert!(
            completions_text(clap_complete::Shell::Bash, "mistral_yolo").contains("mistral_yolo")
        );
        Ok(())
    }

    #[test]
    fn net_commands_read_the_session_log() -> Result<()> {
        let (_dir, paths) = temp_paths()?;
        let net = |action| run_subcommand(&paths, Command::Net(cli::NetArgs { action }));
        let none = net(NetAction::Last { all: false })
            .err()
            .map_or_default(|e| e.to_string());
        assert_eq!(none, "no recorded sessions");

        let id = session::new_session_id();
        let log = paths.net_log_dir();
        std::fs::create_dir_all(&log)?;
        let files = net::SessionFiles::new(&log, &id);
        std::fs::write(&files.pcap, "")?;
        let summary = net::Summary {
            session_id: id.clone(),
            hosts: vec![net::HostEntry {
                host: "api.example".into(),
                ip: "10.0.0.1".into(),
                port: 443,
                connections: 1,
                bytes_out: 1,
                bytes_in: 1,
            }],
            ..Default::default()
        };
        std::fs::write(&files.summary, serde_json::to_string(&summary)?)?;

        net(NetAction::Last { all: true })?;
        net(NetAction::Show {
            session_id: id.clone(),
            all: false,
        })?;
        net(NetAction::Top {
            days: 7,
            project: false,
            limit: 5,
        })?;
        net(NetAction::Grep { host: "api".into() })?;
        net(NetAction::List { limit: 5 })?;
        net(NetAction::Prune { days: Some(30) })?;
        assert!(files.pcap.exists(), "a fresh session survives pruning");
        Ok(())
    }

    #[test]
    fn dry_run_prints_the_docker_command_without_running_it() -> Result<()> {
        let (_dir, paths) = temp_paths()?;
        std::fs::write(paths.token_file(), "MISTRAL_API_KEY=x\n")?;
        let cfg = load_config(&paths, ConfigFile::default())?;
        assert_eq!(
            dry_run(
                &cfg,
                &paths,
                false,
                false,
                vec!["-p".into(), "hi there".into()]
            )?,
            0
        );
        let mut yolo = cfg.clone();
        yolo.git_mode = config::GitMode::Full;
        assert!(
            dry_run(&yolo, &paths, true, false, vec![]).is_err(),
            "yolo + full needs --i-know"
        );
        Ok(())
    }
}
