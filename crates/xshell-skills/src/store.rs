//! The skill store (docs/signed-skills.md §5): where a daemon keeps the
//! skills its operator installed.
//!
//! ```text
//! ROOT/
//!   pins.json        name -> fingerprint of the key that may sign it
//!   current.json     name -> manifest SHA-256 of the version new sessions get
//!   NAME/HASH/       one installed version: its manifest, signature and files
//!   .incoming/       copies being checked before they are published
//! ```
//!
//! Installing copies the listed files out of the source directory, checks
//! the copy, and only then renames it into place, so nothing is ever loaded
//! from where the operator pointed. Every load checks again: integrity rests
//! on verification, not on the store's permissions.
//!
//! The store takes no lock of its own. Its owner (the daemon) serializes
//! changes to it, and holds the state directory's lock, so only one process
//! changes a store at a time.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::manifest::{MANIFEST_NAME, SIGNATURE_NAME, check_name, check_path};
use crate::{Requires, SkillError, Trust, VerifiedManifest, verify_manifest, verify_skill};

const PINS: &str = "pins.json";
const CURRENT: &str = "current.json";
const INCOMING: &str = ".incoming";

fn store(message: impl Into<String>) -> SkillError {
    SkillError::Store(message.into())
}

fn io(what: &str, path: &Path, error: std::io::Error) -> SkillError {
    store(format!("cannot {what} {}: {error}", path.display()))
}

/// What an operator is shown about a skill before and after installing it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSummary {
    pub name: String,
    pub version: String,
    pub description: String,
    /// The SHA-256 of `MANIFEST.json`: the skill's identity.
    pub manifest_sha256: String,
    /// The trusted signer whose key signed it.
    pub signer: String,
    /// `SHA256:…` of that key.
    pub fingerprint: String,
    pub files: usize,
    pub bytes: u64,
    /// The files the skill may ask an agent to run; empty for an
    /// instruction-only skill.
    pub scripts: Vec<String>,
    pub requires: Requires,
}

impl SkillSummary {
    pub fn of(verified: &VerifiedManifest) -> Self {
        let manifest = &verified.manifest;
        Self {
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            description: manifest.description.clone(),
            manifest_sha256: verified.manifest_sha256.clone(),
            signer: verified.signer.clone(),
            fingerprint: verified.key.fingerprint(),
            files: manifest.files.len(),
            bytes: manifest.files.values().map(|entry| entry.size).sum(),
            scripts: manifest.scripts.clone(),
            requires: manifest.requires.clone(),
        }
    }

    pub fn is_instruction_only(&self) -> bool {
        self.scripts.is_empty()
    }
}

/// How a candidate's signer compares with the name's pin (§4.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "pin", rename_all = "snake_case")]
pub enum PinCheck {
    /// No skill of this name was installed before; installing pins it.
    New,
    /// Signed by the key the name is pinned to.
    Matches,
    /// Signed by another key. Installing needs `replace_signer`.
    Differs { pinned: String },
}

/// What installing a directory would do, found without changing anything.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub skill: SkillSummary,
    pub pin: PinCheck,
    /// The version that is current for this name now, if any.
    pub current: Option<String>,
}

/// One installed version, as `list` reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listed {
    pub name: String,
    pub manifest_sha256: String,
    pub current: bool,
    /// The skill, if its manifest still verifies; otherwise why not.
    pub status: Result<SkillSummary, String>,
}

/// One installed version, as `verify` reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checked {
    pub name: String,
    pub manifest_sha256: String,
    pub current: bool,
    /// `None` if every file matches its signed manifest.
    pub problem: Option<String>,
}

/// A stored version that has just been checked in full.
#[derive(Clone, Debug)]
pub struct StoredSkill {
    pub verified: VerifiedManifest,
    dir: PathBuf,
}

impl StoredSkill {
    pub fn name(&self) -> &str {
        &self.verified.manifest.name
    }

    pub fn manifest_sha256(&self) -> &str {
        &self.verified.manifest_sha256
    }

    /// Where the version's files are. Only for granting a contained shell
    /// read access; read files with [`read_file`](Self::read_file).
    pub fn directory(&self) -> &Path {
        &self.dir
    }

    /// A listed file, checked against the manifest as it is read: a file
    /// that is not listed, has changed, or is a link is refused.
    pub fn read_file(&self, path: &str) -> Result<Vec<u8>, SkillError> {
        check_path(path)?;
        let entry = self
            .verified
            .manifest
            .files
            .get(path)
            .ok_or_else(|| store(format!("{path:?} is not a file of skill {}", self.name())))?;
        let file = open_regular(&self.dir.join(path))?;
        let mut bytes = Vec::new();
        file.take(entry.size + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| io("read", &self.dir.join(path), error))?;
        if bytes.len() as u64 != entry.size || hex::encode(Sha256::digest(&bytes)) != entry.sha256 {
            return Err(store(format!(
                "{path:?} of skill {} has changed since it was signed",
                self.name()
            )));
        }
        Ok(bytes)
    }
}

/// An installed skill store.
#[derive(Clone, Debug)]
pub struct SkillStore {
    root: PathBuf,
}

impl SkillStore {
    /// Open the store at `root`, creating it (mode 0700) if it does not
    /// exist, and discard copies an interrupted install left behind.
    pub fn open(root: &Path) -> Result<Self, SkillError> {
        if !root.exists() {
            fs::create_dir_all(root).map_err(|error| io("create", root, error))?;
            fs::set_permissions(root, fs::Permissions::from_mode(0o700))
                .map_err(|error| io("set permissions on", root, error))?;
        }
        let metadata = fs::symlink_metadata(root).map_err(|error| io("read", root, error))?;
        if !metadata.is_dir() {
            return Err(store(format!("{} is not a directory", root.display())));
        }
        let incoming = root.join(INCOMING);
        if incoming.exists() {
            remove_tree(&incoming)?;
        }
        let store = Self {
            root: root.to_path_buf(),
        };
        // Versions installed before directories were sealed. Best effort:
        // integrity rests on verification, and every load is checked.
        for (name, hash) in store.versions().unwrap_or_default() {
            let _ = set_directory_modes(&store.version_dir(&name, &hash), SEALED);
        }
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Check `source` as a skill and say what installing it would do.
    pub fn inspect(&self, source: &Path, trust: Trust<'_>) -> Result<Candidate, SkillError> {
        let verified = verify_skill(source, trust)?;
        let skill = SkillSummary::of(&verified);
        let pin = match self.read_map(PINS)?.get(&skill.name) {
            None => PinCheck::New,
            Some(pinned) if *pinned == skill.fingerprint => PinCheck::Matches,
            Some(pinned) => PinCheck::Differs {
                pinned: pinned.clone(),
            },
        };
        let current = self.read_map(CURRENT)?.remove(&skill.name);
        Ok(Candidate {
            skill,
            pin,
            current,
        })
    }

    /// Install the skill in `source` and make it current for its name.
    ///
    /// `expected` is the manifest hash the operator was shown: if the
    /// directory now holds another skill, nothing is installed. A skill
    /// signed by a key other than the one its name is pinned to is refused
    /// unless `replace_signer` is set, which re-pins the name.
    pub fn install(
        &self,
        source: &Path,
        trust: Trust<'_>,
        expected: Option<&str>,
        replace_signer: bool,
    ) -> Result<SkillSummary, SkillError> {
        let candidate = self.inspect(source, trust)?;
        let skill = candidate.skill;
        if let Some(expected) = expected
            && expected != skill.manifest_sha256
        {
            return Err(store(format!(
                "{} changed after it was inspected: it now holds {} {} ({})",
                source.display(),
                skill.name,
                skill.version,
                &skill.manifest_sha256[..12]
            )));
        }
        if let PinCheck::Differs { pinned } = &candidate.pin
            && !replace_signer
        {
            return Err(SkillError::PinMismatch {
                name: skill.name.clone(),
                pinned: pinned.clone(),
                signer: skill.signer.clone(),
                fingerprint: skill.fingerprint.clone(),
            });
        }

        self.publish(source, &skill, trust)?;

        let mut pins = self.read_map(PINS)?;
        if pins.get(&skill.name) != Some(&skill.fingerprint) {
            pins.insert(skill.name.clone(), skill.fingerprint.clone());
            self.write_map(PINS, &pins)?;
        }
        let mut current = self.read_map(CURRENT)?;
        current.insert(skill.name.clone(), skill.manifest_sha256.clone());
        self.write_map(CURRENT, &current)?;
        Ok(skill)
    }

    /// Copy an inspected skill into the store under its hash, unless that
    /// version is already there. The copy is checked again, so a source
    /// that changed after `skill` was read from it is not published.
    fn publish(
        &self,
        source: &Path,
        skill: &SkillSummary,
        trust: Trust<'_>,
    ) -> Result<(), SkillError> {
        let target = self.version_dir(&skill.name, &skill.manifest_sha256);
        if !target.exists() {
            let copy = self.copy_in(source, skill)?;
            // The copy is what will be used, so it is the copy that has to
            // verify, and as the same manifest the operator was shown.
            let checked = verify_skill(&copy, trust).inspect_err(|_| {
                let _ = remove_tree(&copy);
            })?;
            if checked.manifest_sha256 != skill.manifest_sha256 {
                let _ = remove_tree(&copy);
                return Err(store(format!(
                    "{} changed while it was being copied",
                    source.display()
                )));
            }
            let parent = self.root.join(&skill.name);
            fs::create_dir_all(&parent).map_err(|error| io("create", &parent, error))?;
            fs::rename(&copy, &target).map_err(|error| io("publish", &target, error))?;
            // Sealed after the rename, which needs to write the directory.
            set_directory_modes(&target, SEALED)?;
        }

        Ok(())
    }

    /// Every installed version, with its manifest's signature checked again
    /// (but not its files: see [`verify`](Self::verify)).
    pub fn list(&self, trust: Trust<'_>) -> Result<Vec<Listed>, SkillError> {
        let current = self.read_map(CURRENT)?;
        let mut listed = Vec::new();
        for (name, hash) in self.versions()? {
            let dir = self.version_dir(&name, &hash);
            let status = read_manifest_files(&dir)
                .and_then(|(manifest, signature)| verify_manifest(&manifest, &signature, trust))
                .and_then(|verified| check_identity(&verified, &name, &hash).map(|()| verified))
                .map(|verified| SkillSummary::of(&verified))
                .map_err(|error| error.to_string());
            listed.push(Listed {
                current: current.get(&name) == Some(&hash),
                name,
                manifest_sha256: hash,
                status,
            });
        }
        Ok(listed)
    }

    /// Check installed versions in full: signature, manifest and every file.
    /// `name` limits the check to one skill.
    pub fn verify(&self, name: Option<&str>, trust: Trust<'_>) -> Result<Vec<Checked>, SkillError> {
        if let Some(name) = name {
            self.require_installed(name)?;
        }
        let current = self.read_map(CURRENT)?;
        Ok(self
            .versions()?
            .into_iter()
            .filter(|(each, _)| name.is_none_or(|name| name == each))
            .map(|(name, hash)| Checked {
                problem: self.load(&name, &hash, trust).err().map(|e| e.to_string()),
                current: current.get(&name) == Some(&hash),
                name,
                manifest_sha256: hash,
            })
            .collect())
    }

    /// The current version of `name`, checked in full.
    pub fn current(&self, name: &str, trust: Trust<'_>) -> Result<StoredSkill, SkillError> {
        check_name(name)?;
        let hash = self
            .read_map(CURRENT)?
            .remove(name)
            .ok_or_else(|| SkillError::NotInstalled(name.to_owned()))?;
        self.load(name, &hash, trust)
    }

    /// One installed version, checked in full.
    pub fn load(
        &self,
        name: &str,
        hash: &str,
        trust: Trust<'_>,
    ) -> Result<StoredSkill, SkillError> {
        check_name(name)?;
        check_hash(hash)?;
        let dir = self.version_dir(name, hash);
        if !dir.exists() {
            return Err(store(format!(
                "version {} of skill {name} is not installed",
                &hash[..12]
            )));
        }
        let verified = verify_skill(&dir, trust)?;
        check_identity(&verified, name, hash)?;
        Ok(StoredSkill { verified, dir })
    }

    /// One installed version, its signature and identity checked but not
    /// its files: each is checked as [`StoredSkill::read_file`] reads it.
    /// For reading a few files of a skill that may be large.
    pub fn open_version(
        &self,
        name: &str,
        hash: &str,
        trust: Trust<'_>,
    ) -> Result<StoredSkill, SkillError> {
        check_name(name)?;
        check_hash(hash)?;
        let dir = self.version_dir(name, hash);
        if !dir.exists() {
            return Err(store(format!(
                "version {} of skill {name} is no longer installed",
                &hash[..12]
            )));
        }
        let (manifest, signature) = read_manifest_files(&dir)?;
        let verified = verify_manifest(&manifest, &signature, trust)?;
        check_identity(&verified, name, hash)?;
        Ok(StoredSkill { verified, dir })
    }

    /// Remove one version of `name`, or with no `hash` every version and
    /// the name's pin. Returns the versions removed. Removing the current
    /// version leaves the name with none until another is installed.
    pub fn remove(&self, name: &str, hash: Option<&str>) -> Result<Vec<String>, SkillError> {
        check_name(name)?;
        self.require_installed(name)?;
        let versions: Vec<String> = self
            .versions()?
            .into_iter()
            .filter(|(each, _)| each == name)
            .map(|(_, hash)| hash)
            .collect();
        let removed: Vec<String> = match hash {
            Some(hash) => {
                let found = versions
                    .iter()
                    .filter(|each| each.starts_with(hash))
                    .cloned()
                    .collect::<Vec<_>>();
                match found.as_slice() {
                    [one] => vec![one.clone()],
                    [] => {
                        return Err(store(format!(
                            "skill {name} has no installed version {hash}"
                        )));
                    }
                    _ => {
                        return Err(store(format!(
                            "{hash} names more than one version of skill {name}"
                        )));
                    }
                }
            }
            None => versions.clone(),
        };

        let mut current = self.read_map(CURRENT)?;
        if current.get(name).is_some_and(|hash| removed.contains(hash)) {
            current.remove(name);
            self.write_map(CURRENT, &current)?;
        }
        for hash in &removed {
            remove_tree(&self.version_dir(name, hash))?;
        }
        if removed.len() == versions.len() {
            let parent = self.root.join(name);
            let _ = fs::remove_dir(&parent);
            if hash.is_none() {
                let mut pins = self.read_map(PINS)?;
                pins.remove(name);
                self.write_map(PINS, &pins)?;
            }
        }
        Ok(removed)
    }

    fn require_installed(&self, name: &str) -> Result<(), SkillError> {
        check_name(name)?;
        if self.versions()?.iter().any(|(each, _)| each == name) {
            Ok(())
        } else {
            Err(SkillError::NotInstalled(name.to_owned()))
        }
    }

    /// Where a version's files are, whether or not it is installed. Nothing
    /// is checked: load the version before using anything in it.
    pub fn version_dir(&self, name: &str, hash: &str) -> PathBuf {
        self.root.join(name).join(hash)
    }

    /// Every `(name, hash)` directory in the store, sorted. Entries that
    /// are not a skill name holding version directories are ignored.
    fn versions(&self) -> Result<Vec<(String, String)>, SkillError> {
        let mut versions = Vec::new();
        for entry in read_dir(&self.root)? {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if check_name(&name).is_err() || !entry.path().is_dir() {
                continue;
            }
            for version in read_dir(&entry.path())? {
                if let Some(hash) = version.file_name().to_str()
                    && check_hash(hash).is_ok()
                {
                    versions.push((name.clone(), hash.to_owned()));
                }
            }
        }
        versions.sort();
        Ok(versions)
    }

    /// Copy the manifest, its signature and every listed file into a new
    /// directory under `.incoming`.
    fn copy_in(&self, source: &Path, skill: &SkillSummary) -> Result<PathBuf, SkillError> {
        let incoming = self.root.join(INCOMING);
        fs::create_dir_all(&incoming).map_err(|error| io("create", &incoming, error))?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let copy = incoming.join(format!(
            "{}-{}-{nanos}",
            &skill.manifest_sha256[..12],
            std::process::id()
        ));
        fs::create_dir(&copy).map_err(|error| io("create", &copy, error))?;
        let (manifest, _) = read_manifest_files(source)?;
        // Each file is copied up to its listed size and one byte more, so a
        // file that grew cannot fill the disk; the check of the copy then
        // refuses it.
        let listed = crate::Manifest::parse(&manifest)?
            .files
            .into_iter()
            .map(|(path, entry)| (path, entry.size));
        let result = (|| {
            for (path, limit) in [
                (MANIFEST_NAME.to_owned(), crate::MAX_MANIFEST_BYTES),
                (SIGNATURE_NAME.to_owned(), crate::MAX_SIGNATURE_BYTES),
            ]
            .into_iter()
            .chain(listed)
            {
                let executable = skill.scripts.contains(&path);
                copy_file(&source.join(&path), &copy.join(&path), limit, executable)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = remove_tree(&copy);
            return Err(error);
        }
        Ok(copy)
    }

    fn read_map(&self, file: &str) -> Result<BTreeMap<String, String>, SkillError> {
        let path = self.root.join(file);
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| store(format!("{} is not valid: {error}", path.display()))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(io("read", &path, error)),
        }
    }

    /// Replace `file` atomically: write a temporary file, then rename it.
    fn write_map(&self, file: &str, map: &BTreeMap<String, String>) -> Result<(), SkillError> {
        let path = self.root.join(file);
        let temporary = self.root.join(format!(".{file}.tmp"));
        let mut bytes = serde_json::to_vec_pretty(map).expect("a map of strings serializes");
        bytes.push(b'\n');
        let mut out = File::create(&temporary).map_err(|error| io("write", &temporary, error))?;
        out.write_all(&bytes)
            .and_then(|()| out.sync_all())
            .map_err(|error| io("write", &temporary, error))?;
        fs::rename(&temporary, &path).map_err(|error| io("replace", &path, error))
    }
}

fn read_manifest_files(dir: &Path) -> Result<(Vec<u8>, Vec<u8>), SkillError> {
    Ok((
        crate::directory::read_top_file(dir, MANIFEST_NAME, crate::MAX_MANIFEST_BYTES)?,
        crate::directory::read_top_file(dir, SIGNATURE_NAME, crate::MAX_SIGNATURE_BYTES)?,
    ))
}

/// A stored version must be the skill its place in the store says it is.
fn check_identity(verified: &VerifiedManifest, name: &str, hash: &str) -> Result<(), SkillError> {
    if verified.manifest.name != name || verified.manifest_sha256 != hash {
        return Err(store(format!(
            "the skill stored as {name}/{} is {} ({})",
            &hash[..12],
            verified.manifest.name,
            &verified.manifest_sha256[..12]
        )));
    }
    Ok(())
}

fn check_hash(hash: &str) -> Result<(), SkillError> {
    if hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(store(format!("{hash:?} is not a manifest hash")))
    }
}

fn read_dir(dir: &Path) -> Result<Vec<fs::DirEntry>, SkillError> {
    fs::read_dir(dir)
        .map_err(|error| io("list", dir, error))?
        .map(|entry| entry.map_err(|error| io("list", dir, error)))
        .collect()
}

fn open_regular(path: &Path) -> Result<File, SkillError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| io("open", path, error))?;
    let metadata = file.metadata().map_err(|error| io("read", path, error))?;
    if !metadata.is_file() {
        return Err(store(format!("{} is not a regular file", path.display())));
    }
    Ok(file)
}

fn copy_file(from: &Path, to: &Path, limit: u64, executable: bool) -> Result<(), SkillError> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|error| io("create", parent, error))?;
    }
    let mut source = open_regular(from)?.take(limit + 1);
    let mut target = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(if executable { 0o555 } else { 0o444 })
        .open(to)
        .map_err(|error| io("create", to, error))?;
    std::io::copy(&mut source, &mut target).map_err(|error| io("copy", from, error))?;
    target.sync_all().map_err(|error| io("write", to, error))
}

/// The mode of an installed version's directories. Nothing may be added to
/// a skill once it is installed: a file the manifest does not list makes the
/// version fail its next check, and running a script can leave one behind
/// (Python's `__pycache__`, for example). This stops accidents, not an
/// uncontained command, which runs as the store's owner and can change the
/// mode back; that is what the check before every use is for.
const SEALED: u32 = 0o555;
const UNSEALED: u32 = 0o700;

/// Set the mode of `dir` and every directory under it. Links are not
/// followed.
fn set_directory_modes(dir: &Path, mode: u32) -> Result<(), SkillError> {
    let metadata = fs::symlink_metadata(dir).map_err(|error| io("read", dir, error))?;
    if !metadata.is_dir() {
        return Ok(());
    }
    // Writable first, so a sealed directory can be listed and its children
    // reached whatever mode it had; the final mode is set on the way out.
    fs::set_permissions(dir, fs::Permissions::from_mode(UNSEALED))
        .map_err(|error| io("set permissions on", dir, error))?;
    for entry in fs::read_dir(dir).map_err(|error| io("list", dir, error))? {
        let entry = entry.map_err(|error| io("list", dir, error))?;
        set_directory_modes(&entry.path(), mode)?;
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(mode))
        .map_err(|error| io("set permissions on", dir, error))
}

/// Remove a directory tree the store wrote. Its files are read-only, which
/// does not stop their removal, but its directories are sealed, which does.
fn remove_tree(dir: &Path) -> Result<(), SkillError> {
    if dir.exists() {
        set_directory_modes(dir, UNSEALED)?;
    }
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io("remove", dir, error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RevokedKeys, TrustedSigners};

    /// An installed version's directories take no new files, and can
    /// still be removed.
    #[test]
    fn installed_directories_are_sealed_and_removable() {
        let temporary = tempfile::TempDir::new().unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let signers =
            TrustedSigners::parse(&fs::read_to_string(fixtures.join("allowed_signers")).unwrap())
                .unwrap();
        let revoked = RevokedKeys::default();
        let trust = Trust {
            signers: &signers,
            revoked: &revoked,
            now: SystemTime::now(),
        };
        let root = temporary.path().join("store");
        let store = SkillStore::open(&root).unwrap();
        store
            .install(&fixtures.join("signed-by-skill-signer"), trust, None, false)
            .unwrap();
        let stored = store.current("fixture-skill", trust).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(stored.directory()), 0o555);
        assert_eq!(mode(&stored.directory().join("scripts")), 0o555);
        assert_eq!(mode(&stored.directory().join("scripts/hello.sh")), 0o555);
        assert_eq!(mode(&stored.directory().join("SKILL.md")), 0o444);

        // A version installed before sealing is sealed when the store opens.
        fs::set_permissions(stored.directory(), fs::Permissions::from_mode(0o755)).unwrap();
        let store = SkillStore::open(&root).unwrap();
        assert_eq!(mode(stored.directory()), 0o555);

        store.remove("fixture-skill", None).unwrap();
        assert!(!stored.directory().exists());
    }

    /// A source that changes between the check and the copy: what was
    /// copied is checked again, and not published.
    #[test]
    fn a_source_that_changes_after_its_check_is_not_published() {
        let temporary = tempfile::TempDir::new().unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let source = temporary.path().join("source");
        fs::create_dir(&source).unwrap();
        for entry in fs::read_dir(fixtures.join("signed-by-ssh-keygen")).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), source.join(entry.file_name())).unwrap();
        }
        let signers =
            TrustedSigners::parse(&fs::read_to_string(fixtures.join("allowed_signers")).unwrap())
                .unwrap();
        let revoked = RevokedKeys::default();
        let trust = Trust {
            signers: &signers,
            revoked: &revoked,
            now: UNIX_EPOCH + std::time::Duration::from_secs(1_795_737_600),
        };
        let store = SkillStore::open(&temporary.path().join("store")).unwrap();
        let skill = store.inspect(&source, trust).unwrap().skill;

        let listed = fs::read_dir(&source)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| !path.ends_with(MANIFEST_NAME) && !path.ends_with(SIGNATURE_NAME))
            .unwrap();
        let mut bytes = fs::read(&listed).unwrap();
        bytes[0] ^= 1;
        fs::write(&listed, bytes).unwrap();

        let error = store.publish(&source, &skill, trust).unwrap_err();
        assert!(error.to_string().contains("does not match"), "{error}");
        assert!(
            !store
                .version_dir(&skill.name, &skill.manifest_sha256)
                .exists()
        );
        assert_eq!(
            fs::read_dir(store.root().join(INCOMING)).unwrap().count(),
            0
        );
    }
}
