//! Agy profiles: more than one account on one machine.
//!
//! Antigravity keeps everything it knows about the person using it — the
//! sign-in, the settings, every conversation — under `~/.gemini`, and finds that
//! through `HOME`. A profile is therefore a home directory of its own that an
//! Agy session is started in. `default` is the user's real home and always
//! exists; every other profile lives under the daemon's state directory, in
//! `profiles/<name>`, and is made by the person asking for it.
//!
//! A home that held nothing but `.gemini` would cost everything else the agent
//! reaches through `HOME` — git's config, ssh keys, toolchains, the user's own
//! `~/.local/bin`. So a profile home mirrors the real one: every entry of the
//! real home is a symbolic link back to it, except `.gemini`, which is a real
//! folder whose shared parts (`config`, holding the MCP registration and the
//! skills) are links again and whose `antigravity-cli` — the account and its
//! conversations — belongs to the profile alone. The mirror is refreshed on
//! every launch, so something added to the real home later appears in each
//! profile too.
//!
//! Moving a conversation between profiles copies what `agy --resume` needs and
//! nothing else: the conversation store, its brain folder, its annotation, and
//! its lines in `history.jsonl`. Whichever profile holds the most recently
//! written copy is the one a resume brings it from, so switching back and forth
//! never resumes a stale copy.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// What a daemon that keeps profiles says it can do.
pub const CAPABILITY: &str = "profiles-v1";

/// The name the user's own home goes by.
pub const DEFAULT_PROFILE: &str = "default";

/// Where Agy keeps an account and its conversations, under a home.
const AGY_DATA: &str = "antigravity-cli";
/// The legacy file a signed-in Agy keeps its credentials in; newer unified
/// logins write `antigravity-oauth-token-unified`.
#[cfg(test)]
const AGY_TOKEN: &str = "antigravity-oauth-token";
/// The file naming the profile new sessions start in.
const ACTIVE_FILE: &str = ".active";

/// Whether an Agy account is signed in under `home`.
///
/// Older Agy logins write `antigravity-oauth-token`, newer unified OAuth
/// logins write `antigravity-oauth-token-unified`, and standalone builds may
/// use `jetski-standalone-oauth-token*`. Companion empty marker files such as
/// `antigravity-oauth-token-unified-session` do not count as signed in.
fn is_signed_in(home: &Path) -> bool {
    let data = home.join(".gemini").join(AGY_DATA);
    let Ok(entries) = fs::read_dir(&data) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let Ok(name) = entry.file_name().into_string() else {
            return false;
        };
        if !name.contains("-oauth-token") || name.ends_with("-session") {
            return false;
        }
        entry
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
    })
}

/// One profile, as a machine reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileInfo {
    /// `default` for the user's own home.
    pub name: String,
    /// Whether new Agy sessions on this machine start in it.
    #[serde(default)]
    pub active: bool,
    /// Whether an Agy account is signed in there.
    #[serde(default)]
    pub signed_in: bool,
}

/// `None` for the user's own home, the profile's name otherwise. Blank and
/// `default` both mean the user's own home.
pub fn normalize(profile: Option<&str>) -> Option<String> {
    let profile = profile?.trim();
    (!profile.is_empty() && profile != DEFAULT_PROFILE).then(|| profile.to_string())
}

/// What a profile is shown as: its name, `default` for the user's own home.
pub fn display(profile: Option<&str>) -> &str {
    match profile {
        Some(name) if !name.trim().is_empty() => name,
        _ => DEFAULT_PROFILE,
    }
}

/// A name a profile may be created under: lowercase letters, digits, `-` and
/// `_`, starting with a letter or digit, at most 32 characters, and not the
/// name the user's own home already has.
pub fn validate_name(name: &str) -> Result<()> {
    if name == DEFAULT_PROFILE {
        bail!("`default` is the user's own home and cannot be created");
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        bail!("a profile needs a name");
    };
    if name.len() > 32 {
        bail!("profile name {name:?} is longer than 32 characters");
    }
    let allowed = |char: char| char.is_ascii_lowercase() || char.is_ascii_digit();
    if !allowed(first) || !chars.all(|char| allowed(char) || char == '-' || char == '_') {
        bail!(
            "profile name {name:?} may use only lowercase letters, digits, `-` and `_`, \
             starting with a letter or digit"
        );
    }
    Ok(())
}

/// A conversation id safe to use as a file name.
fn validate_conversation(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .chars()
            .all(|char| char.is_ascii_alphanumeric() || char == '-' || char == '_')
    {
        bail!("{id:?} is not a conversation id");
    }
    Ok(())
}

/// The profiles of one machine.
#[derive(Debug, Clone)]
pub struct ProfileStore {
    root: PathBuf,
    real_home: PathBuf,
}

/// Where the serving daemon keeps its profiles, once it has said so. Readers of
/// Agy's history that run outside a daemon — and every test that does not set
/// one up — see only the user's own home.
static INSTALLED: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Tell this process where the machine's profiles live. Called once by a daemon
/// as it starts serving its state directory.
pub fn install(root: PathBuf) {
    *INSTALLED
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(root);
}

impl ProfileStore {
    pub fn new(root: PathBuf, real_home: PathBuf) -> Self {
        Self { root, real_home }
    }

    /// The store this process was told about with [`install`], over the user's
    /// own home.
    pub fn installed() -> Option<Self> {
        let root = INSTALLED
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()?;
        Some(Self::new(root, crate::config::home_dir_option()?))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn real_home(&self) -> &Path {
        &self.real_home
    }

    /// The profiles made on this machine, by name, not counting `default`.
    pub fn names(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| validate_name(name).is_ok())
            .collect();
        names.sort();
        names
    }

    pub fn exists(&self, profile: Option<&str>) -> bool {
        match normalize(profile) {
            None => true,
            Some(name) => validate_name(&name).is_ok() && self.root.join(&name).is_dir(),
        }
    }

    /// Every profile, `default` first.
    pub fn list(&self) -> Vec<ProfileInfo> {
        let active = self.active();
        std::iter::once(None)
            .chain(self.names().into_iter().map(Some))
            .map(|name| {
                let home = self.home_path(name.as_deref());
                ProfileInfo {
                    signed_in: is_signed_in(&home),
                    active: active == name,
                    name: display(name.as_deref()).to_string(),
                }
            })
            .collect()
    }

    /// Where a profile's home is, whether or not it has been made.
    fn home_path(&self, profile: Option<&str>) -> PathBuf {
        match normalize(profile) {
            None => self.real_home.clone(),
            Some(name) => self.root.join(name),
        }
    }

    /// The home of a profile that exists.
    pub fn home(&self, profile: Option<&str>) -> Result<PathBuf> {
        let Some(name) = normalize(profile) else {
            return Ok(self.real_home.clone());
        };
        validate_name(&name)?;
        let home = self.root.join(&name);
        if !home.is_dir() {
            bail!("no profile named {name:?} on this machine");
        }
        Ok(home)
    }

    /// Every profile's home, `default` first.
    pub fn homes(&self) -> Vec<(Option<String>, PathBuf)> {
        std::iter::once((None, self.real_home.clone()))
            .chain(
                self.names()
                    .into_iter()
                    .map(|name| (Some(name.clone()), self.root.join(name))),
            )
            .collect()
    }

    /// Which profile a file under one of the homes belongs to. A path inside a
    /// profile is checked before the real home, which contains them all.
    pub fn profile_of(&self, path: &Path) -> Option<String> {
        let relative = path.strip_prefix(&self.root).ok()?;
        let name = relative.components().next()?.as_os_str().to_str()?;
        validate_name(name).ok()?;
        Some(name.to_string())
    }

    /// The profile new sessions start in; `None` for `default`.
    pub fn active(&self) -> Option<String> {
        let name = fs::read_to_string(self.root.join(ACTIVE_FILE)).ok()?;
        let name = normalize(Some(name.trim()))?;
        self.exists(Some(&name)).then_some(name)
    }

    pub fn set_active(&self, profile: Option<&str>) -> Result<()> {
        let profile = normalize(profile);
        if let Some(name) = &profile {
            self.home(Some(name))?;
        }
        let path = self.root.join(ACTIVE_FILE);
        match profile {
            None => match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
            },
            Some(name) => {
                fs::create_dir_all(&self.root)?;
                write_atomically(&path, name.as_bytes())
            }
        }
    }

    /// Make a profile and lay out its home.
    pub fn create(&self, name: &str) -> Result<PathBuf> {
        validate_name(name)?;
        let home = self.root.join(name);
        if home.exists() {
            bail!("profile {name:?} already exists");
        }
        fs::create_dir_all(&home).with_context(|| format!("create {}", home.display()))?;
        self.prepare(Some(name))
    }

    /// Remove a profile and everything only it held: its account and its
    /// conversations. The links back into the real home are removed as links;
    /// nothing they point at is touched.
    pub fn delete(&self, name: &str) -> Result<()> {
        validate_name(name)?;
        let home = self.home(Some(name))?;
        if self.active().as_deref() == Some(name) {
            self.set_active(None)?;
        }
        // `remove_dir_all` unlinks symbolic links rather than following them,
        // which is what keeps the real home out of reach here.
        fs::remove_dir_all(&home).with_context(|| format!("remove {}", home.display()))
    }

    /// Bring a profile's home up to date with the real one and return it. The
    /// user's own home needs nothing and is returned as it is.
    pub fn prepare(&self, profile: Option<&str>) -> Result<PathBuf> {
        let home = self.home(profile)?;
        if normalize(profile).is_none() {
            return Ok(home);
        }
        mirror(&self.real_home, &home, &[".gemini"])?;
        let real_gemini = self.real_home.join(".gemini");
        // The shared configuration has to exist to be shared: an MCP entry a
        // daemon writes there later must reach every profile, not only the
        // home it happened to be written in.
        fs::create_dir_all(real_gemini.join("config"))
            .with_context(|| format!("create {}", real_gemini.join("config").display()))?;
        let gemini = home.join(".gemini");
        ensure_real_dir(&gemini)?;
        mirror(&real_gemini, &gemini, &[AGY_DATA])?;
        let data = gemini.join(AGY_DATA);
        ensure_real_dir(&data)?;
        // A new account starts with the user's preferences — model, trusted
        // folders, permissions — but never with their credentials.
        let settings = data.join("settings.json");
        let real_settings = real_gemini.join(AGY_DATA).join("settings.json");
        if !settings.exists() && real_settings.is_file() {
            fs::copy(&real_settings, &settings)
                .with_context(|| format!("copy {}", real_settings.display()))?;
        }
        Ok(home)
    }

    /// Make sure the newest copy of conversation `id` is the one `to` holds,
    /// copying it there from whichever profile wrote to it last. Returns the
    /// profile it was copied from (`Some(None)` for `default`), or `None` when
    /// nothing had to move.
    pub fn bring_conversation(&self, id: &str, to: Option<&str>) -> Result<Option<Option<String>>> {
        validate_conversation(id)?;
        let target = self.home(to)?;
        let target_stamp = conversation_stamp(&target, id);
        let newest = self
            .homes()
            .into_iter()
            .filter(|(_, home)| *home != target)
            .filter_map(|(name, home)| Some((conversation_stamp(&home, id)?, name, home)))
            .max_by_key(|(stamp, _, _)| *stamp);
        let Some((stamp, name, source)) = newest else {
            return Ok(None);
        };
        if target_stamp.is_some_and(|held| held >= stamp) {
            return Ok(None);
        }
        copy_conversation(id, &source, &target)?;
        Ok(Some(name))
    }
}

/// When the copy of conversation `id` under `home` was last written, or `None`
/// when that home holds none.
pub fn conversation_stamp(home: &Path, id: &str) -> Option<SystemTime> {
    let data = home.join(".gemini").join(AGY_DATA);
    let store = data.join("conversations");
    let brain = data.join("brain").join(id);
    [
        store.join(format!("{id}.db")),
        store.join(format!("{id}.db-wal")),
        brain
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl"),
        brain,
    ]
    .iter()
    .filter_map(|path| fs::metadata(path).ok()?.modified().ok())
    .max()
}

/// Copy everything `agy --resume <id>` reads from one home into another,
/// replacing whatever older copy the other held. Only ever called with the
/// conversation closed: the store is a SQLite file with a write-ahead log, and
/// the three files are copied as one set.
pub fn copy_conversation(id: &str, from: &Path, to: &Path) -> Result<()> {
    validate_conversation(id)?;
    let source = from.join(".gemini").join(AGY_DATA);
    let target = to.join(".gemini").join(AGY_DATA);
    if !source.is_dir() {
        bail!("{} holds no Antigravity data", from.display());
    }
    fs::create_dir_all(&target).with_context(|| format!("create {}", target.display()))?;

    let store = target.join("conversations");
    fs::create_dir_all(&store)?;
    for suffix in ["", "-wal", "-shm"] {
        let name = format!("{id}.db{suffix}");
        let from = source.join("conversations").join(&name);
        let to = store.join(&name);
        if from.is_file() {
            copy_file(&from, &to)?;
        } else if to.exists() {
            // A log left over from an older copy would be replayed over the
            // new store and corrupt it.
            fs::remove_file(&to).with_context(|| format!("remove {}", to.display()))?;
        }
    }

    let brain = source.join("brain").join(id);
    if brain.is_dir() {
        let parent = target.join("brain");
        fs::create_dir_all(&parent)?;
        let staging = parent.join(format!(".{id}.muxloom-copy"));
        if staging.exists() {
            fs::remove_dir_all(&staging)?;
        }
        copy_tree(&brain, &staging)?;
        let destination = parent.join(id);
        if destination.exists() {
            fs::remove_dir_all(&destination)
                .with_context(|| format!("remove {}", destination.display()))?;
        }
        fs::rename(&staging, &destination)
            .with_context(|| format!("move {} into place", destination.display()))?;
    }

    let annotation = source.join("annotations").join(format!("{id}.pbtxt"));
    if annotation.is_file() {
        let parent = target.join("annotations");
        fs::create_dir_all(&parent)?;
        copy_file(&annotation, &parent.join(format!("{id}.pbtxt")))?;
    }

    merge_history(
        id,
        &source.join("history.jsonl"),
        &target.join("history.jsonl"),
    )
}

/// Append to `to` the lines of `from` that belong to conversation `id` and
/// that `to` does not already hold.
fn merge_history(id: &str, from: &Path, to: &Path) -> Result<()> {
    let Ok(text) = fs::read_to_string(from) else {
        return Ok(());
    };
    let held: HashSet<String> = fs::read_to_string(to)
        .map(|text| text.lines().map(str::to_string).collect())
        .unwrap_or_default();
    let mut missing = String::new();
    for line in text.lines() {
        let belongs = serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .and_then(|value| {
                value
                    .get("conversationId")
                    .and_then(serde_json::Value::as_str)
                    .map(|conversation| conversation == id)
            })
            .unwrap_or(false);
        if belongs && !held.contains(line) {
            missing.push_str(line);
            missing.push('\n');
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    // A file that does not end its last line would run the first appended
    // line into it.
    let needs_newline = fs::read(to)
        .map(|bytes| bytes.last().is_some_and(|last| *last != b'\n'))
        .unwrap_or(false);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(to)
        .with_context(|| format!("open {}", to.display()))?;
    if needs_newline {
        file.write_all(b"\n")?;
    }
    file.write_all(missing.as_bytes())?;
    Ok(())
}

fn copy_file(from: &Path, to: &Path) -> Result<()> {
    if fs::symlink_metadata(to).is_ok_and(|meta| meta.file_type().is_symlink()) {
        fs::remove_file(to)?;
    }
    fs::copy(from, to).with_context(|| format!("copy {} to {}", from.display(), to.display()))?;
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).with_context(|| format!("create {}", to.display()))?;
    for entry in fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_symlink() {
            link(&fs::read_link(entry.path())?, &target)?;
        } else {
            fs::copy(entry.path(), &target)
                .with_context(|| format!("copy {}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// Give `mirror` a link to every entry of `real` it does not have, except the
/// names in `own`; drop links into `real` whose target has gone.
fn mirror(real: &Path, mirror: &Path, own: &[&str]) -> Result<()> {
    if let Ok(entries) = fs::read_dir(real) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if own.iter().any(|own| name == **own) {
                continue;
            }
            let path = mirror.join(&name);
            if fs::symlink_metadata(&path).is_err() {
                link(&entry.path(), &path)?;
            }
        }
    }
    if let Ok(entries) = fs::read_dir(mirror) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink()
                && fs::read_link(&path).is_ok_and(|target| target.starts_with(real))
                && !path.exists()
            {
                let _ = fs::remove_file(&path);
            }
        }
    }
    Ok(())
}

/// Make `path` a real directory. A link there — the mirror made before this
/// folder was the profile's own — is replaced by one.
fn ensure_real_dir(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        fs::remove_file(path)?;
    }
    fs::create_dir_all(path).with_context(|| format!("create {}", path.display()))
}

#[cfg(unix)]
fn link(target: &Path, path: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, path)
        .with_context(|| format!("link {} to {}", path.display(), target.display()))
}

#[cfg(not(unix))]
fn link(_target: &Path, _path: &Path) -> Result<()> {
    bail!("profiles need symbolic links, which this platform does not offer")
}

fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let staging = path.with_extension("muxloom-tmp");
    fs::write(&staging, bytes).with_context(|| format!("write {}", staging.display()))?;
    fs::rename(&staging, path).with_context(|| format!("write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Profiles are made of symbolic links, which only unix offers here.
    #[cfg(unix)]
    fn scratch(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "muxloom-profiles-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    // Profiles are made of symbolic links, which only unix offers here.
    #[cfg(unix)]
    fn store(label: &str) -> (PathBuf, ProfileStore) {
        let base = scratch(label);
        let home = base.join("home");
        fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
        fs::create_dir_all(home.join(".gemini/config")).unwrap();
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".gitconfig"), "[user]\n").unwrap();
        fs::write(
            home.join(".gemini/antigravity-cli/settings.json"),
            "{\"model\":\"x\"}",
        )
        .unwrap();
        fs::write(
            home.join(".gemini/antigravity-cli/antigravity-oauth-token"),
            "secret",
        )
        .unwrap();
        let store = ProfileStore::new(base.join("state/profiles"), home);
        (base, store)
    }

    // Profiles are made of symbolic links, which only unix offers here.
    #[cfg(unix)]
    fn write_conversation(home: &Path, id: &str, body: &str) {
        let data = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(data.join("conversations")).unwrap();
        fs::create_dir_all(data.join(format!("brain/{id}/.system_generated/logs"))).unwrap();
        fs::create_dir_all(data.join("annotations")).unwrap();
        fs::write(data.join(format!("conversations/{id}.db")), body).unwrap();
        fs::write(
            data.join(format!(
                "brain/{id}/.system_generated/logs/transcript.jsonl"
            )),
            body,
        )
        .unwrap();
        fs::write(data.join(format!("annotations/{id}.pbtxt")), body).unwrap();
        let mut history = OpenOptions::new()
            .create(true)
            .append(true)
            .open(data.join("history.jsonl"))
            .unwrap();
        writeln!(
            history,
            "{{\"display\":\"{body}\",\"conversationId\":\"{id}\",\"workspace\":\"/work\"}}"
        )
        .unwrap();
    }

    #[test]
    fn names_are_validated() {
        assert!(validate_name("work").is_ok());
        assert!(validate_name("a-1_b").is_ok());
        assert!(validate_name("default").is_err());
        assert!(validate_name("").is_err());
        assert!(validate_name("Work").is_err());
        assert!(validate_name("../x").is_err());
        assert!(validate_name("-x").is_err());
        assert_eq!(normalize(Some("default")), None);
        assert_eq!(normalize(Some(" ")), None);
        assert_eq!(normalize(Some("work")).as_deref(), Some("work"));
    }

    #[test]
    fn signed_in_recognises_legacy_and_unified_tokens_and_ignores_session_markers() {
        let base = scratch("tokens");
        let data = base.join(".gemini/antigravity-cli");
        fs::create_dir_all(&data).unwrap();
        assert!(!is_signed_in(&base));

        // Empty session marker alone is not a sign-in.
        fs::write(data.join("antigravity-oauth-token-unified-session"), "").unwrap();
        assert!(!is_signed_in(&base));

        // Non-empty unified token counts as signed in.
        fs::write(data.join("antigravity-oauth-token-unified"), "token-bytes").unwrap();
        assert!(is_signed_in(&base));

        // Removing the unified token leaves only the session marker -> not signed in.
        fs::remove_file(data.join("antigravity-oauth-token-unified")).unwrap();
        assert!(!is_signed_in(&base));

        // Legacy token still counts, unless empty.
        fs::write(data.join(AGY_TOKEN), "").unwrap();
        assert!(!is_signed_in(&base));
        fs::write(data.join(AGY_TOKEN), "legacy-token").unwrap();
        assert!(is_signed_in(&base));

        fs::remove_dir_all(base).unwrap();
    }

    // Profiles are made of symbolic links, which only unix offers here.
    #[cfg(unix)]
    #[test]
    fn a_new_profile_mirrors_the_home_but_keeps_its_own_account() {
        let (base, store) = store("mirror");
        let home = store.create("work").unwrap();
        assert!(
            fs::symlink_metadata(home.join(".gitconfig"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::symlink_metadata(home.join(".ssh"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::symlink_metadata(home.join(".gemini/config"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let data = home.join(".gemini/antigravity-cli");
        assert!(
            !fs::symlink_metadata(&data)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(data.join("settings.json")).unwrap(),
            "{\"model\":\"x\"}"
        );
        assert!(!data.join(AGY_TOKEN).exists(), "credentials never copy");

        // Something added to the real home later shows up on the next launch.
        fs::write(store.real_home().join(".newrc"), "").unwrap();
        store.prepare(Some("work")).unwrap();
        assert!(home.join(".newrc").exists());

        let listed = store.list();
        assert_eq!(listed[0].name, "default");
        assert!(listed[0].signed_in);
        assert_eq!(listed[1].name, "work");
        assert!(!listed[1].signed_in);
        assert_eq!(store.profile_of(&data.join("x")).as_deref(), Some("work"));
        assert_eq!(store.profile_of(&store.real_home().join("x")), None);

        // Deleting a profile leaves everything its links pointed at alone.
        store.set_active(Some("work")).unwrap();
        assert_eq!(store.active().as_deref(), Some("work"));
        store.delete("work").unwrap();
        assert!(!home.exists());
        assert!(store.real_home().join(".gitconfig").is_file());
        assert!(store.real_home().join(".gemini/config").is_dir());
        assert_eq!(store.active(), None);
        fs::remove_dir_all(base).unwrap();
    }

    // Profiles are made of symbolic links, which only unix offers here.
    #[cfg(unix)]
    #[test]
    fn a_conversation_follows_its_newest_copy() {
        let (base, store) = store("bring");
        let work = store.create("work").unwrap();
        write_conversation(store.real_home(), "conv-1", "first");
        fs::write(
            store
                .real_home()
                .join(".gemini/antigravity-cli/conversations/conv-1.db-wal"),
            "log",
        )
        .unwrap();

        assert_eq!(
            store.bring_conversation("conv-1", Some("work")).unwrap(),
            Some(None)
        );
        let data = work.join(".gemini/antigravity-cli");
        assert_eq!(
            fs::read_to_string(data.join("conversations/conv-1.db")).unwrap(),
            "first"
        );
        assert!(data.join("conversations/conv-1.db-wal").is_file());
        assert!(data.join("annotations/conv-1.pbtxt").is_file());
        assert!(
            data.join("brain/conv-1/.system_generated/logs/transcript.jsonl")
                .is_file()
        );
        assert_eq!(
            fs::read_to_string(data.join("history.jsonl"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        // Already the newest copy: nothing moves.
        assert_eq!(
            store.bring_conversation("conv-1", Some("work")).unwrap(),
            None
        );

        // The conversation went on in `work`; going back brings that copy home,
        // and a store with no log any more drops the stale one.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::remove_file(data.join("conversations/conv-1.db-wal")).unwrap();
        write_conversation(&work, "conv-1", "second");
        assert_eq!(
            store.bring_conversation("conv-1", None).unwrap(),
            Some(Some("work".into()))
        );
        let home = store.real_home().join(".gemini/antigravity-cli");
        assert_eq!(
            fs::read_to_string(home.join("conversations/conv-1.db")).unwrap(),
            "second"
        );
        assert!(!home.join("conversations/conv-1.db-wal").exists());
        let history = fs::read_to_string(home.join("history.jsonl")).unwrap();
        assert_eq!(history.lines().count(), 2, "{history}");

        assert!(store.bring_conversation("../x", None).is_err());
        assert_eq!(store.bring_conversation("missing", None).unwrap(), None);
        fs::remove_dir_all(base).unwrap();
    }
}
