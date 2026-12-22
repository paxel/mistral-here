//! The bundled mistral_here payload: the skills that are specific to running in
//! this sandbox, plus the phone server. Generated on the host, mounted
//! read-only into the container, and wired up inside by the entrypoint (skills)
//! and by `VIBE_MCP_SERVERS` (the phone server) — so nothing has to be fetched
//! over the network (ADR 0008).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::image::hash_inputs;

/// Plugin payload name inside the sandbox.
pub const PLUGIN: &str = "mistral-here";
/// Container path the generated directory is mounted at, relative to the
/// container home.
pub const CONTAINER_DIR: &str = ".mistral_here/plugin";

/// One bundled skill: directory name and `SKILL.md` body.
const SKILLS: &[(&str, &str)] = &[
    ("ro-handoff", include_str!("../images/skills/ro-handoff.md")),
    (
        "diagram-loop",
        include_str!("../images/skills/diagram-loop.md"),
    ),
    ("net-triage", include_str!("../images/skills/net-triage.md")),
];

/// The phone line's MCP server (mhere-1041), run by the container's python3.
pub(crate) const PHONE_SERVER: &str = include_str!("../images/phone-server.py");

/// The phone line's MCP server as a Vibe `mcp_servers` entry: a stdio server
/// started from the plugin directory `plugin` (as the container sees it) with the
/// session's environment, so it finds its number and mailbox. The plugin
/// directory is shared by every session, so the entry is granted per session
/// through `VIBE_MCP_SERVERS`, never written into the shared config: a session
/// without a line runs no phone server.
pub fn phone_mcp_server(plugin: &Path) -> Value {
    json!({
        "name": "phone",
        "transport": "stdio",
        "command": "python3",
        "args": [plugin.join("phone").join("server.py").display().to_string()],
    })
}

/// Everything that goes into the directory, as `(relative path, contents)`.
fn files() -> Vec<(PathBuf, String)> {
    let mut out = vec![(
        PathBuf::from("phone").join("server.py"),
        PHONE_SERVER.to_string(),
    )];
    for (name, body) in SKILLS {
        out.push((
            PathBuf::from("skills").join(name).join("SKILL.md"),
            (*body).to_string(),
        ));
    }
    out
}

/// Write the directory if its contents changed and return its hash. The hash is
/// also written to `.hash`, which the entrypoint uses to decide whether the
/// skills have to be copied again.
pub fn generate(dir: &Path) -> Result<String> {
    let files = files();
    let parts: Vec<&str> = files.iter().map(|(_, body)| body.as_str()).collect();
    let hash = hash_inputs(&parts);
    let marker = dir.join(".hash");
    if fs::read_to_string(&marker).is_ok_and(|h| h.trim() == hash) {
        return Ok(hash);
    }
    for (rel, body) in &files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        fs::write(&path, body).with_context(|| format!("writing {}", path.display()))?;
    }
    fs::write(&marker, format!("{hash}\n"))
        .with_context(|| format!("writing {}", marker.display()))?;
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_is_idempotent_and_carries_skills_and_the_phone_server() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let a = generate(dir.path())?;
        let b = generate(dir.path())?;
        assert_eq!(a, b);
        assert!(dir.path().join("skills/ro-handoff/SKILL.md").exists());
        assert!(dir.path().join("skills/diagram-loop/SKILL.md").exists());
        assert!(dir.path().join("skills/net-triage/SKILL.md").exists());
        let server = fs::read_to_string(dir.path().join("phone/server.py"))?;
        assert!(server.contains("phone_inbox"));
        Ok(())
    }

    #[test]
    fn the_phone_server_is_a_vibe_stdio_entry() {
        let mcp = phone_mcp_server(Path::new("/home/ni/.mistral_here/plugin"));
        assert_eq!(mcp["name"], "phone");
        assert_eq!(mcp["transport"], "stdio");
        assert_eq!(mcp["command"], "python3");
        assert_eq!(
            mcp["args"][0],
            "/home/ni/.mistral_here/plugin/phone/server.py"
        );
    }

    #[test]
    fn every_skill_has_frontmatter_with_a_description() {
        for (name, body) in SKILLS {
            assert!(body.starts_with("---\n"), "{name} has no frontmatter");
            assert!(
                body.contains("\ndescription: "),
                "{name} has no description"
            );
        }
    }
}
