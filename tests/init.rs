//! `mistral_here init` as a user runs it, in a home of its own. Needs no docker.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const KEY: &str = "abcdefghij0123456789KLMN";

/// Runs `init` with `home` as the home and as the only place on `PATH`, `key` in the
/// environment and `input` typed on the terminal.
fn init(home: &Path, key: Option<&str>, input: &str) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mistral_here"));
    cmd.args(["init", "--no-shell", "--yes"])
        .current_dir(home)
        .env("HOME", home)
        .env("PATH", home.join("bin"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env_remove("MISTRAL_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(key) = key {
        cmd.env("MISTRAL_API_KEY", key);
    }
    let mut child = cmd.spawn().unwrap_or_else(|e| panic!("spawn: {e}"));
    if let Some(mut stdin) = child.stdin.take() {
        // A run that never reads its input may have closed it already.
        stdin.write_all(input.as_bytes()).ok();
    }
    child
        .wait_with_output()
        .unwrap_or_else(|e| panic!("wait: {e}"))
}

fn token_file(home: &Path) -> String {
    fs::read_to_string(home.join(".config/mistral_here/token")).unwrap_or_default()
}

/// A `vibe` that ends with `code`, in place of the browser sign-in.
fn fake_vibe(home: &Path, code: u8) {
    let file = home.join("bin/vibe");
    fs::create_dir_all(home.join("bin")).unwrap_or_else(|e| panic!("{e}"));
    fs::write(&file, format!("#!/bin/sh\nexit {code}\n")).unwrap_or_else(|e| panic!("{e}"));
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn the_key_in_the_environment_is_taken_without_asking() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let out = init(home.path(), Some(KEY), "");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        token_file(home.path()).trim(),
        format!("MISTRAL_API_KEY={KEY}")
    );
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(!said.contains("vibe --setup"), "{said}");
}

#[test]
fn a_pasted_key_is_taken_even_when_the_sign_in_failed() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    fake_vibe(home.path(), 3);
    let out = init(home.path(), None, &format!("{KEY}\n"));
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        token_file(home.path()).trim(),
        format!("MISTRAL_API_KEY={KEY}")
    );
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("vibe --setup exited with"), "{said}");
}

#[test]
fn a_pasted_text_without_a_key_is_refused() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    fake_vibe(home.path(), 0);
    let out = init(home.path(), None, "no key here\n");
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(token_file(home.path()), "");
}
