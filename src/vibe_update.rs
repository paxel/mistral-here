//! Mistral Vibe release detection.
//!
//! Same rules as the tool's own update check (`update`): a session never waits
//! for the network. The start decides from a cached release version, and the
//! cache is refreshed after the container exits, at most once a day. A new
//! release is offered with a prompt; once accepted, the version is recorded and
//! every image chain rebuilds its Mistral layer on its next start, without
//! asking again.
//!
//! `vibe_version = "latest"` (or the legacy alias `"stable"`) follows PyPI's
//! newest `mistral-vibe` release. Any other value is a pin: no check, no
//! prompt, that exact version.

use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::paths::HostPaths;
use crate::session::now_secs;
use crate::update::{MAX_AGE_SECS, is_newer, suppressed_by_env};

/// Where the newest mistral-vibe release is published (PyPI's JSON API).
/// PyPI has no channels; `latest` and `stable` both mean its newest release.
pub const RELEASES: &str = "https://pypi.org/pypi/mistral-vibe/json";
/// Seconds the check may take before it is abandoned.
const TIMEOUT_SECS: u64 = 5;

/// What `~/.config/mistral_here/vibe-version.json` holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Cache {
    /// Unix seconds of the last successful check.
    pub checked_at: i64,
    /// Channel `latest` was read from.
    pub channel: String,
    /// Newest release of `channel` at `checked_at`.
    pub latest: String,
    /// Version the user agreed to; what every Mistral layer is built with.
    #[serde(default)]
    pub accepted: Option<String>,
}

fn cache_path(paths: &HostPaths) -> PathBuf {
    paths.config_dir.join("vibe-version.json")
}

pub fn read_cache(paths: &HostPaths) -> Option<Cache> {
    let text = std::fs::read_to_string(cache_path(paths)).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_cache(paths: &HostPaths, cache: &Cache) -> Result<()> {
    let path = cache_path(paths);
    let text = serde_json::to_string(cache).context("serializing Mistral version cache")?;
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))
}

/// The channel `vibe_version` follows, or `None` when it is a pin. PyPI has
/// no channels, so both `latest` and `stable` follow its newest release.
pub fn channel(vibe_version: &str) -> Option<&str> {
    matches!(vibe_version, "latest" | "stable").then_some("latest")
}

/// `1.2.3` or `1.2.3-suffix`, the shape `install.sh` accepts. Anything else
/// (a captive portal's HTML, an error page) is not a version.
pub fn is_version(s: &str) -> bool {
    let (core, suffix) = match s.split_once('-') {
        Some((c, rest)) => (c, Some(rest)),
        None => (s, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        && suffix.is_none_or(|x| !x.is_empty() && !x.contains(char::is_whitespace))
}

/// Ask PyPI for the newest release of `channel` (the channel only picks the
/// cache slot; PyPI serves one newest version).
fn fetch(_channel: &str) -> Option<String> {
    let out = Command::new("curl")
        .args(["-fsS", "--max-time", &TIMEOUT_SECS.to_string(), RELEASES])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let v = doc.get("info")?.get("version")?.as_str()?.to_string();
    is_version(&v).then_some(v)
}

/// Fetch and store the newest release of `channel`, keeping the accepted
/// version. Every failure is silent and leaves the cache untouched.
pub fn refresh(paths: &HostPaths, channel: &str) -> Option<String> {
    record_latest(paths, channel, fetch(channel)?)
}

/// Store `latest` as the newest release of `channel`, keeping what was accepted.
fn record_latest(paths: &HostPaths, channel: &str, latest: String) -> Option<String> {
    let accepted = read_cache(paths).and_then(|c| c.accepted);
    write_cache(
        paths,
        &Cache {
            checked_at: now_secs(),
            channel: channel.to_string(),
            latest: latest.clone(),
            accepted,
        },
    )
    .ok()?;
    Some(latest)
}

/// Whether the cached answer is missing, old, or about another channel.
pub fn is_stale(cache: Option<&Cache>, channel: &str, now: i64) -> bool {
    cache.is_none_or(|c| c.channel != channel || now.saturating_sub(c.checked_at) >= MAX_AGE_SECS)
}

/// Refresh when the cache is stale. Called after a session.
pub fn refresh_if_stale(paths: &HostPaths, cfg: &Config) {
    let Some(ch) = channel(&cfg.vibe_version) else {
        return;
    };
    if !cfg.update_check || suppressed_by_env() {
        return;
    }
    if is_stale(read_cache(paths).as_ref(), ch, now_secs()) {
        refresh(paths, ch);
    }
}

/// Record `version` as accepted.
fn accept(paths: &HostPaths, channel: &str, version: &str) -> Result<()> {
    let mut cache = read_cache(paths).unwrap_or_else(|| Cache {
        checked_at: now_secs(),
        channel: channel.to_string(),
        latest: version.to_string(),
        accepted: None,
    });
    cache.accepted = Some(version.to_string());
    write_cache(paths, &cache)
}

/// What a session start does about Mistral Vibe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Nothing,
    /// No terminal: one line, no question.
    Hint {
        from: String,
        to: String,
    },
    Ask {
        from: String,
        to: String,
    },
}

/// Pure decision behind the start prompt. Nothing is offered while nothing is
/// accepted yet: the first build takes the newest version by itself.
pub fn decide(channel: Option<&str>, enabled: bool, tty: bool, cache: Option<&Cache>) -> Decision {
    let (Some(ch), true, Some(cache)) = (channel, enabled, cache) else {
        return Decision::Nothing;
    };
    let Some(accepted) = &cache.accepted else {
        return Decision::Nothing;
    };
    if cache.channel != ch || !is_newer(&cache.latest, accepted) {
        return Decision::Nothing;
    }
    let (from, to) = (accepted.clone(), cache.latest.clone());
    if tty {
        Decision::Ask { from, to }
    } else {
        Decision::Hint { from, to }
    }
}

/// Offer a newer Mistral Vibe at the start of a session. A "y" accepts the
/// version; images pick it up when they are built next, this one right away.
pub fn prompt(paths: &HostPaths, cfg: &Config, tty: bool) {
    let ch = channel(&cfg.vibe_version);
    let enabled = cfg.update_check && !suppressed_by_env();
    match decide(ch, enabled, tty, read_cache(paths).as_ref()) {
        Decision::Nothing => {}
        Decision::Hint { from, to } => {
            eprintln!("mistral_here: Mistral Vibe {from} -> {to} available  (mistral_here update)");
        }
        Decision::Ask { from, to } => {
            eprint!("mistral_here: Mistral Vibe {from} -> {to} available. Update now? [y/N] ");
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line).is_err() {
                return;
            }
            if !matches!(line.trim(), "y" | "Y" | "yes") {
                eprintln!("mistral_here: skipped; update later with: mistral_here update");
                return;
            }
            let Some(ch) = ch else { return };
            if let Err(e) = accept(paths, ch, &to) {
                eprintln!("mistral_here: could not record Mistral Vibe {to}: {e:#}");
            }
        }
    }
}

/// The version the Mistral layer is built with: the pin, else the accepted
/// version. With nothing accepted yet (first start) the newest release is
/// taken and recorded; it is fetched right away when the cache has none,
/// unless update checks are off. Without any answer the channel name goes to
/// the Mistral layer, which resolves it during the build.
pub fn version_for_build(paths: &HostPaths, cfg: &Config) -> String {
    let Some(ch) = channel(&cfg.vibe_version) else {
        return cfg.vibe_version.clone();
    };
    let cache = read_cache(paths);
    if let Some(accepted) = cache.as_ref().and_then(|c| c.accepted.clone()) {
        return accepted;
    }
    let known = cache.filter(|c| c.channel == ch).map(|c| c.latest);
    let latest = known.or_else(|| {
        (cfg.update_check && !suppressed_by_env())
            .then(|| refresh(paths, ch))
            .flatten()
    });
    match latest {
        Some(v) => {
            let _ = accept(paths, ch, &v);
            v
        }
        None => ch.to_string(),
    }
}

/// `mistral_here update`: fetch now and accept the result, no question asked.
/// An explicit request, so it runs even with update checks switched off.
pub fn update_now(paths: &HostPaths, cfg: &Config) -> Result<String> {
    let Some(ch) = channel(&cfg.vibe_version) else {
        return Ok(cfg.vibe_version.clone());
    };
    let Some(latest) = refresh(paths, ch) else {
        bail!("could not read the current Mistral Vibe release from {RELEASES}");
    };
    accept(paths, ch, &latest)?;
    Ok(latest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(channel: &str, latest: &str, accepted: Option<&str>) -> Cache {
        Cache {
            checked_at: 1_000_000,
            channel: channel.into(),
            latest: latest.into(),
            accepted: accepted.map(Into::into),
        }
    }

    #[test]
    fn only_channels_are_followed() {
        assert_eq!(channel("latest"), Some("latest"));
        assert_eq!(channel("stable"), Some("latest"));
        assert_eq!(channel("3.2.7"), None);
    }

    #[test]
    fn versions_have_the_install_sh_shape() {
        assert!(is_version("3.2.8"));
        assert!(is_version("2.1.282-beta.1"));
        assert!(!is_version("2.1"));
        assert!(!is_version("2.1.x"));
        assert!(!is_version("<!doctype html>"));
        assert!(!is_version(""));
        assert!(!is_version("2.1.282-"));
        assert!(!is_version("2.1.282-a b"));
    }

    #[test]
    fn a_newer_release_is_offered_with_a_terminal_and_hinted_without() {
        let c = cache("latest", "3.2.8", Some("3.2.7"));
        let (from, to) = ("3.2.7".to_string(), "3.2.8".to_string());
        assert_eq!(
            decide(Some("latest"), true, true, Some(&c)),
            Decision::Ask {
                from: from.clone(),
                to: to.clone()
            }
        );
        assert_eq!(
            decide(Some("latest"), true, false, Some(&c)),
            Decision::Hint { from, to }
        );
    }

    #[test]
    fn nothing_is_offered_when_there_is_nothing_to_decide() {
        let newer = cache("latest", "3.2.8", Some("3.2.7"));
        // Pinned, or checks switched off.
        assert_eq!(decide(None, true, true, Some(&newer)), Decision::Nothing);
        assert_eq!(
            decide(Some("latest"), false, true, Some(&newer)),
            Decision::Nothing
        );
        // No cache, nothing accepted yet, already current, or another channel.
        assert_eq!(decide(Some("latest"), true, true, None), Decision::Nothing);
        let fresh = cache("latest", "3.2.8", None);
        assert_eq!(
            decide(Some("latest"), true, true, Some(&fresh)),
            Decision::Nothing
        );
        let current = cache("latest", "3.2.8", Some("3.2.8"));
        assert_eq!(
            decide(Some("latest"), true, true, Some(&current)),
            Decision::Nothing
        );
        assert_eq!(
            decide(Some("stable"), true, true, Some(&newer)),
            Decision::Nothing
        );
    }

    #[test]
    fn staleness_follows_clock_and_channel() {
        let c = cache("latest", "3.2.8", None);
        assert!(!is_stale(Some(&c), "latest", 1_000_000 + MAX_AGE_SECS - 1));
        assert!(is_stale(Some(&c), "latest", 1_000_000 + MAX_AGE_SECS));
        assert!(is_stale(Some(&c), "stable", 1_000_000));
        assert!(is_stale(None, "latest", 0));
    }

    fn paths() -> Result<(tempfile::TempDir, HostPaths)> {
        let dir = tempfile::tempdir()?;
        let paths = HostPaths::new(dir.path().join("home"), dir.path().join("cfg"));
        std::fs::create_dir_all(&paths.config_dir)?;
        Ok((dir, paths))
    }

    fn config(vibe_version: &str, update_check: bool) -> Config {
        let mut cfg = Config::from(crate::config::ConfigFile::default());
        cfg.vibe_version = vibe_version.into();
        cfg.update_check = update_check;
        cfg
    }

    #[test]
    fn builds_use_the_pin_or_the_accepted_version() -> Result<()> {
        let (_dir, paths) = paths()?;
        assert_eq!(version_for_build(&paths, &config("2.1.1", true)), "2.1.1");
        write_cache(&paths, &cache("latest", "3.2.8", Some("3.2.7")))?;
        // Newer is known but not accepted: builds stay on the accepted one.
        assert_eq!(version_for_build(&paths, &config("latest", true)), "3.2.7");
        Ok(())
    }

    #[test]
    fn the_first_build_takes_and_records_the_newest_known() -> Result<()> {
        let (_dir, paths) = paths()?;
        write_cache(&paths, &cache("latest", "3.2.8", None))?;
        assert_eq!(version_for_build(&paths, &config("latest", false)), "3.2.8");
        assert_eq!(
            read_cache(&paths).and_then(|c| c.accepted).as_deref(),
            Some("3.2.8")
        );
        Ok(())
    }

    #[test]
    fn without_an_answer_the_channel_goes_to_install_sh() -> Result<()> {
        let (_dir, paths) = paths()?;
        // Checks off: no fetch, nothing recorded.
        assert_eq!(
            version_for_build(&paths, &config("latest", false)),
            "latest"
        );
        assert!(read_cache(&paths).is_none());
        Ok(())
    }

    #[test]
    fn accepting_keeps_what_the_check_found() -> Result<()> {
        let (_dir, paths) = paths()?;
        write_cache(&paths, &cache("latest", "3.2.8", Some("3.2.7")))?;
        accept(&paths, "latest", "3.2.8")?;
        assert_eq!(
            read_cache(&paths),
            Some(cache("latest", "3.2.8", Some("3.2.8")))
        );
        Ok(())
    }

    fn paths_and_cfg(update_check: bool) -> Result<(tempfile::TempDir, HostPaths, Config)> {
        let tmp = tempfile::tempdir()?;
        let paths = HostPaths::new(tmp.path().join("h"), tmp.path().join("cfg"));
        std::fs::create_dir_all(&paths.config_dir)?;
        let layers = crate::config::Layers::load(tmp.path().join("g"), tmp.path().join("p"))?;
        let cfg = layers.resolve(crate::config::ConfigFile {
            update_check: Some(update_check),
            ..Default::default()
        });
        Ok((tmp, paths, cfg))
    }

    #[test]
    fn the_build_takes_the_pin_the_accepted_or_the_known_version() -> Result<()> {
        let (_tmp, paths, mut cfg) = paths_and_cfg(false)?;
        let ch = channel(&cfg.vibe_version).map(str::to_string);
        let Some(ch) = ch else {
            return Ok(());
        };
        // Nothing known and checks off: the channel name, resolved by the build.
        assert_eq!(version_for_build(&paths, &cfg), ch);

        // A known newest release is taken and recorded as accepted.
        record_latest(&paths, &ch, "2.1.300".into());
        assert_eq!(version_for_build(&paths, &cfg), "2.1.300");
        assert_eq!(
            read_cache(&paths).and_then(|c| c.accepted).as_deref(),
            Some("2.1.300")
        );

        // A newer release later does not move the accepted version.
        record_latest(&paths, &ch, "2.1.311".into());
        assert_eq!(version_for_build(&paths, &cfg), "2.1.300");
        accept(&paths, &ch, "2.1.311")?;
        assert_eq!(version_for_build(&paths, &cfg), "2.1.311");

        cfg.vibe_version = "2.0.0".into();
        assert_eq!(version_for_build(&paths, &cfg), "2.0.0", "a pin wins");
        assert_eq!(update_now(&paths, &cfg)?, "2.0.0");
        // With a pin there is nothing to offer.
        prompt(&paths, &cfg, false);
        Ok(())
    }
}
