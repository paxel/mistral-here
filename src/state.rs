//! Each project's own part of the container's `~/.vibe` (session logs and the
//! sandbox prompt).
//!
//! The container home (`HostPaths::container_home`) is shared by every
//! session: config, skills, agents and prompts seeded at init. What a session
//! leaves behind about its work, the session logs, lives per project under
//! `HostPaths::project_state` and is mounted over the shared paths, so a
//! session sees its own project's history and nothing of another's.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::docker::Mount;
use crate::paths::HostPaths;
use crate::run::{has_conversation, vibe_project_dir_name};

/// Directories of `~/.vibe` that are kept per project.
pub const DIRS: &[&str] = &["logs/session", "prompts"];

/// Files of `~/.vibe` that are kept per project.
pub const FILES: &[&str] = &[];

/// The host directory holding the state of the project at container path `cwd`.
pub fn dir(paths: &HostPaths, cwd: &Path) -> PathBuf {
    paths.project_state(&vibe_project_dir_name(cwd))
}

/// The mounts that lay the project's state over the shared `~/.vibe` at
/// `vibe_dir` (the container path). Pure: [`prepare`] creates the sources.
pub fn mounts(paths: &HostPaths, cwd: &Path, vibe_dir: &Path) -> Vec<Mount> {
    let state = dir(paths, cwd);
    DIRS.iter()
        .chain(FILES)
        .map(|name| Mount::rw(state.join(name), vibe_dir.join(name)))
        .collect()
}

/// Whether the project at container path `cwd` has a conversation to resume,
/// in its own state or, before its first run with per-project state, in the
/// shared home.
pub fn has_project_conversation(paths: &HostPaths, cwd: &Path) -> bool {
    has_conversation(&dir(paths, cwd), cwd) || has_conversation(&paths.container_home(), cwd)
}

/// Create the project's state. Nothing is migrated from the shared home:
/// session logs are per project from the first run on.
pub fn prepare(paths: &HostPaths, cwd: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let state = dir(paths, cwd);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&state)
        .with_context(|| format!("creating {}", state.display()))?;
    for name in DIRS {
        fs::create_dir_all(state.join(name))
            .with_context(|| format!("creating {}", state.join(name).display()))?;
    }
    let home = paths.container_home();
    fs::create_dir_all(&home).with_context(|| format!("creating {}", home.display()))?;
    for name in FILES {
        // A bind-mounted file needs a file as its source and its target.
        for file in [state.join(name), home.join(name)] {
            if !file.exists() {
                fs::write(&file, "").with_context(|| format!("creating {}", file.display()))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(home: &Path) -> HostPaths {
        HostPaths::new(home.to_path_buf(), home.join("cfg"))
    }

    #[test]
    fn the_state_is_laid_over_the_shared_paths() {
        let p = HostPaths::new(
            "/home/axel".into(),
            "/home/axel/.config/mistral_here".into(),
        );
        let m = mounts(
            &p,
            Path::new("/home/ni/src/foo"),
            Path::new("/home/ni/.vibe"),
        );
        let pairs: Vec<(String, String)> = m
            .iter()
            .map(|m| {
                (
                    m.host.display().to_string(),
                    m.container.display().to_string(),
                )
            })
            .collect();
        let state = "/home/axel/.config/mistral_here/state/-home-ni-src-foo";
        for name in ["logs/session", "prompts"] {
            assert!(
                pairs.contains(&(format!("{state}/{name}"), format!("/home/ni/.vibe/{name}"))),
                "{name} not mounted"
            );
        }
        assert!(m.iter().all(|m| !m.read_only));
    }

    #[test]
    fn a_new_project_gets_empty_state_and_dirs_to_mount() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        let p = paths(tmp.path());
        let cwd = Path::new("/home/ni/new");
        assert!(!has_project_conversation(&p, cwd));
        prepare(&p, cwd)?;
        let state = dir(&p, cwd);
        for name in DIRS {
            assert!(state.join(name).is_dir());
        }
        assert_eq!(fs::metadata(&state)?.permissions().mode() & 0o777, 0o700);
        // Once the project has a saved session, it counts as resumable.
        let session = state.join("logs/session/unified/69fcdffa/journal");
        fs::create_dir_all(&session)?;
        assert!(has_project_conversation(&p, cwd));
        Ok(())
    }
}
