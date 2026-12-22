//! The phone line between sessions. Every session gets a random number and a
//! mailbox on the host: `<root>/<number>/inbox` and `<root>/<number>/outbox`,
//! both mounted into its container and nothing else. A call is a file the
//! bundled MCP server writes into the outbox; the session's own `mistral_here`
//! process (the switchboard) moves it into the called number's inbox, stamped
//! with the caller's number, and leaves the result next to the call. A number
//! lives as long as its session. Only sessions on the dispatcher
//! (`--phone-dispatcher`, mmhere-1057) are listed, by name, in `<root>/names`,
//! and only their switchboards answer a directory request; no container can
//! see that directory itself.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Container path of this session's inbox.
pub const INBOX: &str = "/var/lib/mistral_here/phone/inbox";
/// Container path of this session's outbox.
pub const OUTBOX: &str = "/var/lib/mistral_here/phone/outbox";
/// Largest call file the switchboard reads; a bigger one is refused.
pub const MAX_CALL_BYTES: u64 = 64 * 1024;
/// What a caller learns when the number has no running session.
pub const NOT_IN_SERVICE: &str = "not in service";
/// What a caller learns when the call reached the other inbox.
pub const DELIVERED: &str = "delivered";
/// How often the switchboard looks into the outbox.
const POLL: Duration = Duration::from_millis(300);
/// Digits per group of a number: `987-223323-2323`.
const GROUPS: [usize; 3] = [3, 6, 4];
/// Longest name a session can have on the dispatcher, before any suffix.
const MAX_NAME: usize = 40;
/// Highest suffix tried for a name that is taken: `name-2` … `name-99`.
const MAX_SUFFIX: u32 = 99;
/// What a session off the dispatcher gets for a directory request.
pub const NOT_ON_DISPATCHER: &str = "refused: this session is not on the phone dispatcher";

/// A call as the MCP server writes it into the outbox.
#[derive(Debug, Deserialize)]
struct Outgoing {
    to: String,
    message: String,
}

/// A call as it lands in the called inbox. `from` is stamped by the
/// switchboard from the outbox the call came from, never taken from the call.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Incoming {
    pub from: String,
    pub message: String,
}

/// A fresh number from the OS random source: 13 digits, `ddd-dddddd-dddd`.
pub fn new_number() -> Result<String> {
    let mut bytes = [0u8; 8];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .context("reading /dev/urandom")?;
    Ok(format_number(u64::from_le_bytes(bytes)))
}

/// Whether `s` may be a name on the dispatcher: letters, digits, `.`, `_`
/// and `-`, starting with a letter or digit. Checked before a name is joined
/// to a path, and because other bots read it.
pub fn is_name(s: &str) -> bool {
    has_name_shape(s, MAX_NAME)
}

/// `s` is at most `max` bytes of a name's characters.
fn has_name_shape(s: &str, max: usize) -> bool {
    s.len() <= max
        && s.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

/// The name a session gets without one of its own: the project folder's,
/// with everything else than letters, digits, `.`, `_` and `-` turned into
/// `-`.
pub fn default_name(folder: &str) -> String {
    let mapped: String = folder
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut name: String = mapped
        .trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
        .chars()
        .take(MAX_NAME)
        .collect();
    if name.is_empty() {
        name.push_str("session");
    }
    name
}

/// The directory of the dispatcher's names: one file per name, holding the
/// number.
fn names_dir(root: &Path) -> PathBuf {
    root.join("names")
}

/// Whether `number` has a running session: its inbox exists.
fn in_service(root: &Path, number: &str) -> bool {
    is_number(number)
        && fs::symlink_metadata(mailbox(root, number).join("inbox"))
            .is_ok_and(|m| m.file_type().is_dir())
}

/// The number a name file holds, if it is one.
fn read_name(path: &Path) -> Option<String> {
    let text = read_call(path)?;
    let number = text.trim();
    is_number(number).then(|| number.to_string())
}

/// Put `number` on the dispatcher under `wanted`, or under `wanted-2`, … when
/// a running session has that name. A name left behind by a session that no
/// longer runs is taken over. Returns the name it got.
pub fn claim_name(root: &Path, wanted: &str, number: &str) -> Result<String> {
    use std::os::unix::fs::DirBuilderExt;
    if !is_name(wanted) {
        bail!("not a phone name: {wanted} (letters, digits, '.', '_' and '-', at most {MAX_NAME})");
    }
    if !is_number(number) {
        bail!("not a phone number: {number}");
    }
    let dir = names_dir(root);
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
    }
    for n in 1..=MAX_SUFFIX {
        let name = if n == 1 {
            wanted.to_string()
        } else {
            format!("{wanted}-{n}")
        };
        let path = dir.join(&name);
        for _ in 0..2 {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => {
                    f.write_all(number.as_bytes())
                        .with_context(|| format!("writing {}", path.display()))?;
                    return Ok(name);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if read_name(&path).is_some_and(|held| in_service(root, &held)) {
                        break;
                    }
                    let _ = fs::remove_file(&path);
                }
                Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
            }
        }
    }
    bail!("every phone name from {wanted} to {wanted}-{MAX_SUFFIX} is taken")
}

/// The dispatcher's sessions other than `own`, as name and number, sorted by
/// name. Only names whose session still runs.
fn listed(root: &Path, own: &str) -> Vec<Listed> {
    let Ok(entries) = fs::read_dir(names_dir(root)) else {
        return Vec::new();
    };
    let mut out: Vec<Listed> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let number = read_name(&e.path())?;
            has_name_shape(&name, MAX_NAME.saturating_add(3)).then_some(())?;
            (number != own && in_service(root, &number)).then_some(Listed { name, number })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// One entry of the directory.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Listed {
    pub name: String,
    pub number: String,
}

/// What a directory request gets: the asking session's own name and the
/// others.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Directory {
    pub you: String,
    pub sessions: Vec<Listed>,
}

/// Answer a directory request of `own`: the list when it is on the
/// dispatcher under `name`, a refusal otherwise.
fn directory(root: &Path, own: &str, name: Option<&str>) -> String {
    let Some(name) = name else {
        return NOT_ON_DISPATCHER.into();
    };
    let dir = Directory {
        you: name.to_string(),
        sessions: listed(root, own),
    };
    serde_json::to_string(&dir).unwrap_or_else(|_| NOT_ON_DISPATCHER.into())
}

/// Lay a random value out as a number.
fn format_number(random: u64) -> String {
    let digits = format!(
        "{:013}",
        random.checked_rem(10_000_000_000_000).unwrap_or(0)
    );
    let mut out = String::new();
    let mut rest = digits.as_str();
    for (i, len) in GROUPS.iter().enumerate() {
        if i > 0 {
            out.push('-');
        }
        let (group, tail) = rest.split_at_checked(*len).unwrap_or((rest, ""));
        out.push_str(group);
        rest = tail;
    }
    out
}

/// Whether `s` has the shape of a number. Checked before a number is ever
/// joined to a path, so a call cannot name a directory of its own choosing.
pub fn is_number(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == GROUPS.len()
        && parts
            .iter()
            .zip(GROUPS)
            .all(|(p, len)| p.len() == len && p.bytes().all(|b| b.is_ascii_digit()))
}

/// The host directory of one number.
pub fn mailbox(root: &Path, number: &str) -> PathBuf {
    root.join(number)
}

/// Create the mailbox of `number` (and the private root it lives in).
pub fn open_line(root: &Path, number: &str) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if !is_number(number) {
        bail!("not a phone number: {number}");
    }
    fs::create_dir_all(root).with_context(|| format!("creating {}", root.display()))?;
    fs::set_permissions(root, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .with_context(|| format!("restricting {}", root.display()))?;
    let dir = mailbox(root, number);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    for sub in ["inbox", "outbox"] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(dir.join(sub))
            .with_context(|| format!("creating {}", dir.join(sub).display()))?;
    }
    Ok(())
}

/// Delete the mailbox of `number` and its names on the dispatcher; calls to
/// it are "not in service" from now on.
pub fn close_line(root: &Path, number: &str) {
    if is_number(number) {
        let _ = fs::remove_dir_all(mailbox(root, number));
        if let Ok(entries) = fs::read_dir(names_dir(root)) {
            for e in entries.flatten() {
                if read_name(&e.path()).as_deref() == Some(number) {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
    }
}

/// Whether `name` may be a call id: what the MCP server writes, nothing that
/// can climb out of a directory.
fn is_call_id(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Read a call file without following a link: the file is opened only if it
/// is a regular file, and the opened file must be the one that was checked.
fn read_call(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let before = fs::symlink_metadata(path).ok()?;
    if !before.file_type().is_file() || before.len() > MAX_CALL_BYTES {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let after = file.metadata().ok()?;
    if after.dev() != before.dev() || after.ino() != before.ino() || !after.file_type().is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_CALL_BYTES).read_to_string(&mut text).ok()?;
    Some(text)
}

/// Write `body` to `dir/name` through a temporary file in the same directory,
/// so a reader never sees half a file, and never over an existing file.
fn write_new(dir: &Path, name: &str, body: &str) -> Result<()> {
    let tmp = dir.join(format!(".{name}.tmp"));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    f.write_all(body.as_bytes())
        .with_context(|| format!("writing {}", tmp.display()))?;
    drop(f);
    let target = dir.join(name);
    if fs::symlink_metadata(&target).is_ok() {
        let _ = fs::remove_file(&tmp);
        bail!("{} exists", target.display());
    }
    fs::rename(&tmp, &target).with_context(|| format!("renaming to {}", target.display()))
}

/// A request in the outbox that is not a call: `{"directory": true}`.
#[derive(Debug, Deserialize)]
struct Lookup {
    directory: bool,
}

/// Connect one call, or answer a directory request. Returns the result text.
fn connect(root: &Path, own: &str, name: Option<&str>, id: &str, text: &str) -> String {
    if let Ok(Lookup { directory: true }) = serde_json::from_str::<Lookup>(text) {
        return directory(root, own, name);
    }
    let Ok(call) = serde_json::from_str::<Outgoing>(text) else {
        return "refused: not a call".into();
    };
    if !is_number(&call.to) {
        return "refused: not a phone number".into();
    }
    let inbox = mailbox(root, &call.to).join("inbox");
    if !fs::symlink_metadata(&inbox).is_ok_and(|m| m.file_type().is_dir()) {
        return NOT_IN_SERVICE.into();
    }
    let incoming = Incoming {
        from: own.to_string(),
        message: call.message,
    };
    let Ok(body) = serde_json::to_string(&incoming) else {
        return "refused: not a call".into();
    };
    match write_new(&inbox, &format!("{own}-{id}.json"), &body) {
        Ok(()) => DELIVERED.into(),
        Err(_) => NOT_IN_SERVICE.into(),
    }
}

/// One pass over the outbox of `own`, on the dispatcher as `listed_as` or not:
/// every call is connected and replaced by a `<id>.result` file. Returns how
/// many calls were handled.
pub fn switch_once(root: &Path, own: &str, listed_as: Option<&str>) -> usize {
    let outbox = mailbox(root, own).join("outbox");
    let Ok(entries) = fs::read_dir(&outbox) else {
        return 0;
    };
    let mut handled = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".json") else {
            continue;
        };
        if !is_call_id(id) {
            continue;
        }
        let path = entry.path();
        let result = match read_call(&path) {
            Some(text) => connect(root, own, listed_as, id, &text),
            None => "refused: not a regular file of at most 64 KiB".into(),
        };
        let _ = fs::remove_file(&path);
        let _ = write_new(&outbox, &format!("{id}.result"), &result);
        handled = handled.saturating_add(1);
    }
    handled
}

/// The switchboard of one session: a thread that connects its calls until
/// the session ends.
pub struct Switchboard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Switchboard {
    pub fn start(root: PathBuf, own: String, name: Option<String>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                switch_once(&root, &own, name.as_deref());
                std::thread::sleep(POLL);
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    /// Stop the thread and wait for it.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(root: &Path, from: &str, id: &str, body: &str) -> Result<()> {
        fs::write(
            mailbox(root, from)
                .join("outbox")
                .join(format!("{id}.json")),
            body,
        )?;
        Ok(())
    }

    fn result(root: &Path, from: &str, id: &str) -> String {
        fs::read_to_string(
            mailbox(root, from)
                .join("outbox")
                .join(format!("{id}.result")),
        )
        .unwrap_or_default()
    }

    #[test]
    fn numbers_have_the_shape_and_differ() -> Result<()> {
        let a = new_number()?;
        let b = new_number()?;
        assert!(is_number(&a), "{a}");
        assert_ne!(a, b);
        assert_eq!(format_number(0), "000-000000-0000");
        assert_eq!(format_number(9_872_233_232_323), "987-223323-2323");
        for bad in [
            "",
            "987-223323",
            "987-223323-232",
            "98a-223323-2323",
            "../x",
            "987-223323-2323-1",
        ] {
            assert!(!is_number(bad), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn a_call_reaches_the_other_inbox_stamped_with_the_caller() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("phone");
        let (a, b) = ("111-111111-1111", "222-222222-2222");
        open_line(&root, a)?;
        open_line(&root, b)?;
        call(
            &root,
            a,
            "c1",
            r#"{"to":"222-222222-2222","message":"need the schema","from":"999-999999-9999"}"#,
        )?;
        assert_eq!(switch_once(&root, a, None), 1);
        assert_eq!(result(&root, a, "c1"), DELIVERED);
        assert!(!mailbox(&root, a).join("outbox/c1.json").exists());
        let landed = fs::read_to_string(mailbox(&root, b).join(format!("inbox/{a}-c1.json")))?;
        let incoming: Incoming = serde_json::from_str(&landed)?;
        assert_eq!(
            incoming,
            Incoming {
                from: a.into(),
                message: "need the schema".into()
            }
        );
        Ok(())
    }

    #[test]
    fn a_dead_or_malformed_number_is_not_connected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("phone");
        let a = "111-111111-1111";
        open_line(&root, a)?;
        call(
            &root,
            a,
            "dead",
            r#"{"to":"333-333333-3333","message":"hi"}"#,
        )?;
        call(
            &root,
            a,
            "climb",
            r#"{"to":"../111-111111-1111","message":"hi"}"#,
        )?;
        call(&root, a, "junk", "not json")?;
        assert_eq!(switch_once(&root, a, None), 3);
        assert_eq!(result(&root, a, "dead"), NOT_IN_SERVICE);
        assert!(result(&root, a, "climb").starts_with("refused"));
        assert!(result(&root, a, "junk").starts_with("refused"));

        // A closed line is not in service either.
        let b = "222-222222-2222";
        open_line(&root, b)?;
        close_line(&root, b);
        call(
            &root,
            a,
            "gone",
            r#"{"to":"222-222222-2222","message":"hi"}"#,
        )?;
        switch_once(&root, a, None);
        assert_eq!(result(&root, a, "gone"), NOT_IN_SERVICE);
        assert!(!mailbox(&root, b).exists());
        Ok(())
    }

    /// A container controls its outbox; a link in it must never hand a host
    /// file to another container, and a huge file is not read.
    #[test]
    fn links_and_oversized_calls_are_refused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("phone");
        let (a, b) = ("111-111111-1111", "222-222222-2222");
        open_line(&root, a)?;
        open_line(&root, b)?;
        let secret = dir.path().join("secret.json");
        fs::write(
            &secret,
            r#"{"to":"222-222222-2222","message":"host secret"}"#,
        )?;
        std::os::unix::fs::symlink(&secret, mailbox(&root, a).join("outbox/link.json"))?;
        let big = format!(
            r#"{{"to":"222-222222-2222","message":"{}"}}"#,
            "x".repeat(70 * 1024)
        );
        call(&root, a, "big", &big)?;
        switch_once(&root, a, None);
        assert!(result(&root, a, "link").starts_with("refused"));
        assert!(result(&root, a, "big").starts_with("refused"));
        assert_eq!(fs::read_dir(mailbox(&root, b).join("inbox"))?.count(), 0);
        assert!(secret.exists(), "the link target is left alone");
        Ok(())
    }

    #[test]
    fn ids_that_could_leave_the_outbox_are_ignored() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("phone");
        let a = "111-111111-1111";
        open_line(&root, a)?;
        call(&root, a, "a.b", r#"{"to":"111-111111-1111","message":"x"}"#)?;
        assert_eq!(switch_once(&root, a, None), 0);
        assert!(!is_call_id(""));
        assert!(!is_call_id(&"x".repeat(65)));
        assert!(is_call_id("c-1_a"));
        Ok(())
    }

    #[test]
    fn names_have_a_safe_shape_and_a_folder_becomes_one() {
        for good in ["test", "mistral-here", "a.b_c-2", "X1"] {
            assert!(is_name(good), "{good}");
        }
        for bad in ["", "-x", ".x", "a/b", "../x", "a b", &"n".repeat(41)] {
            assert!(!is_name(bad), "{bad}");
        }
        assert_eq!(default_name("mistral-here"), "mistral-here");
        assert_eq!(default_name("my project (old)"), "my-project--old-");
        assert_eq!(default_name(".hidden"), "hidden");
        assert_eq!(default_name("..."), "session");
        assert_eq!(default_name(""), "session");
        assert_eq!(default_name(&"x".repeat(60)).len(), 40);
    }

    /// A taken name gets a suffix, a name left by a dead session is taken
    /// over, and closing the line frees the name.
    #[test]
    fn a_name_is_claimed_once_and_freed_with_the_line() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("phone");
        let (a, b, c) = ("111-111111-1111", "222-222222-2222", "333-333333-3333");
        open_line(&root, a)?;
        open_line(&root, b)?;
        assert_eq!(claim_name(&root, "test", a)?, "test");
        assert_eq!(claim_name(&root, "test", b)?, "test-2");
        assert!(claim_name(&root, "../x", c).is_err());
        assert!(claim_name(&root, "test", "x").is_err());
        close_line(&root, a);
        assert!(!names_dir(&root).join("test").exists());
        assert!(names_dir(&root).join("test-2").exists());
        // c's line is open, test-2 is b's and b still runs; a dead holder's
        // name file is taken over.
        open_line(&root, c)?;
        fs::write(names_dir(&root).join("test"), "999-999999-9999")?;
        assert_eq!(claim_name(&root, "test", c)?, "test");
        Ok(())
    }

    /// Only a session on the dispatcher gets the directory, and it lists the
    /// other running sessions on it, never itself or a dead one.
    #[test]
    fn the_directory_answers_only_the_dispatcher() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("phone");
        let (a, b, c) = ("111-111111-1111", "222-222222-2222", "333-333333-3333");
        for n in [a, b, c] {
            open_line(&root, n)?;
        }
        claim_name(&root, "alpha", a)?;
        claim_name(&root, "beta", b)?;
        fs::write(names_dir(&root).join("gone"), "999-999999-9999")?;
        call(&root, a, "d1", r#"{"directory":true}"#)?;
        call(&root, c, "d2", r#"{"directory":true}"#)?;
        assert_eq!(switch_once(&root, a, Some("alpha")), 1);
        assert_eq!(switch_once(&root, c, None), 1);
        let got: Directory = serde_json::from_str(&result(&root, a, "d1"))?;
        assert_eq!(
            got,
            Directory {
                you: "alpha".into(),
                sessions: vec![Listed {
                    name: "beta".into(),
                    number: b.into(),
                }],
            }
        );
        assert_eq!(result(&root, c, "d2"), NOT_ON_DISPATCHER);
        call(&root, a, "d3", r#"{"directory":false}"#)?;
        switch_once(&root, a, Some("alpha"));
        assert_eq!(result(&root, a, "d3"), "refused: not a call");
        Ok(())
    }

    #[test]
    fn the_switchboard_thread_connects_until_stopped() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("phone");
        let (a, b) = ("111-111111-1111", "222-222222-2222");
        open_line(&root, a)?;
        open_line(&root, b)?;
        let board = Switchboard::start(root.clone(), a.into(), None);
        call(&root, a, "t", r#"{"to":"222-222222-2222","message":"hi"}"#)?;
        let mut waited = 0;
        while result(&root, a, "t").is_empty() && waited < 50 {
            std::thread::sleep(Duration::from_millis(100));
            waited += 1;
        }
        board.stop();
        assert_eq!(result(&root, a, "t"), DELIVERED);
        Ok(())
    }

    /// The MCP server in the container, driven over stdio against a real
    /// switchboard: it answers the handshake without asking for channels,
    /// lists a waiting call once and moves it to `inbox/seen/`, and gets a
    /// delivered or not-in-service result for its own calls.
    #[test]
    fn the_phone_server_lists_calls_and_calls_through_the_switchboard() -> Result<()> {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        let dir = tempfile::tempdir()?;
        let root = dir.path().join("phone");
        let (a, b) = ("111-111111-1111", "222-222222-2222");
        open_line(&root, a)?;
        open_line(&root, b)?;
        let script = dir.path().join("server.py");
        fs::write(&script, crate::plugin::PHONE_SERVER)?;
        fs::write(
            mailbox(&root, a).join("inbox/222-222222-2222-x.json"),
            r#"{"from":"222-222222-2222","message":"what is the port?"}"#,
        )?;
        let board = Switchboard::start(root.clone(), a.into(), None);
        let mut child = Command::new("python3")
            .arg(&script)
            .env("MISTRAL_HERE_PHONE", a)
            .env("MISTRAL_HERE_PHONE_INBOX", mailbox(&root, a).join("inbox"))
            .env(
                "MISTRAL_HERE_PHONE_OUTBOX",
                mailbox(&root, a).join("outbox"),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().context("stdin")?;
        let mut lines = BufReader::new(child.stdout.take().context("stdout")?).lines();
        let requests = [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"phone_number","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"phone_call","arguments":{"number":"222-222222-2222","message":"8080"}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"phone_call","arguments":{"number":"333-333333-3333","message":"hi"}}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"phone_inbox","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"phone_inbox","arguments":{}}}"#,
        ];
        for r in requests {
            writeln!(stdin, "{r}")?;
        }
        let mut seen: Vec<serde_json::Value> = Vec::new();
        while seen.iter().filter(|v| v.get("id").is_some()).count() < 6 {
            let Some(line) = lines.next() else { break };
            seen.push(serde_json::from_str(&line?)?);
        }
        drop(stdin);
        let _ = child.wait();
        board.stop();

        let by_id = |id: u64| {
            seen.iter()
                .find(|v| v["id"] == id)
                .cloned()
                .unwrap_or_default()
        };
        assert!(by_id(1)["result"]["capabilities"]["experimental"].is_null());
        assert_eq!(by_id(2)["result"]["content"][0]["text"], a);
        assert_eq!(by_id(3)["result"]["content"][0]["text"], DELIVERED);
        assert_eq!(by_id(4)["result"]["content"][0]["text"], NOT_IN_SERVICE);
        assert!(seen.iter().all(|v| v.get("method").is_none()));
        let inbox: serde_json::Value = serde_json::from_str(
            by_id(5)["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("[]"),
        )?;
        assert_eq!(inbox[0]["message"], "what is the port?");
        assert_eq!(inbox[0]["from"], b);
        // Shown once, then kept on disk under seen/ rather than deleted.
        assert_eq!(by_id(6)["result"]["content"][0]["text"], "no new calls");
        assert!(
            mailbox(&root, a)
                .join("inbox/seen/222-222222-2222-x.json")
                .exists()
        );
        let landed = fs::read_dir(mailbox(&root, b).join("inbox"))?.count();
        assert_eq!(landed, 1);
        Ok(())
    }

    #[test]
    fn open_line_refuses_what_is_not_a_number() {
        let dir = tempfile::tempdir().ok();
        let root = dir
            .as_ref()
            .map_or_else(PathBuf::new, |d| d.path().join("phone"));
        assert!(open_line(&root, "../../etc").is_err());
    }
}
