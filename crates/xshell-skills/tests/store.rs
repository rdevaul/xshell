//! The skill store (docs/signed-skills.md §5): installing by copy, pins,
//! versions, removal, and a check on every load.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use common::{TestSigner, TestTrust};
use tempfile::TempDir;
use xshell_skills::{PinCheck, SkillError, SkillStore};

struct Fixture {
    _temporary: TempDir,
    sources: PathBuf,
    store: SkillStore,
    alice: TestSigner,
    bob: TestSigner,
}

fn fixture() -> Fixture {
    let temporary = TempDir::new().unwrap();
    let sources = temporary.path().join("sources");
    let store = SkillStore::open(&temporary.path().join("state/skills")).unwrap();
    Fixture {
        sources,
        store,
        alice: TestSigner::new("alice@example.com", 1),
        bob: TestSigner::new("bob@example.com", 2),
        _temporary: temporary,
    }
}

impl Fixture {
    fn source(&self, label: &str) -> PathBuf {
        self.sources.join(label)
    }

    /// A yapcad skill, version `version`, signed by `signer`.
    fn yapcad(&self, label: &str, version: &str, signer: &TestSigner) -> PathBuf {
        let dir = self.source(label);
        signer.write_skill(
            &dir,
            "yapcad",
            version,
            &[
                ("SKILL.md", &format!("# yapCAD {version}\n")),
                ("references/api.md", "make_box(w, h, d)\n"),
                ("scripts/export.py", "print('exported')\n"),
            ],
            &["scripts/export.py"],
        );
        dir
    }

    fn both(&self) -> TestTrust {
        TestTrust::of(&[&self.alice, &self.bob], &[])
    }
}

fn store_files(store: &SkillStore) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![store.root().to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                found.push(
                    path.strip_prefix(store.root())
                        .unwrap()
                        .display()
                        .to_string(),
                );
            }
        }
    }
    found.sort();
    found
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn an_installed_skill_is_a_checked_copy_that_new_sessions_get() {
    let f = fixture();
    let trust = f.both();
    let source = f.yapcad("yapcad", "1.0", &f.alice);

    let candidate = f.store.inspect(&source, trust.get()).unwrap();
    assert_eq!(candidate.pin, PinCheck::New);
    assert_eq!(candidate.current, None);
    assert_eq!(candidate.skill.signer, "alice@example.com");
    assert_eq!(candidate.skill.files, 3);
    assert_eq!(candidate.skill.scripts, ["scripts/export.py"]);
    // Inspecting changes nothing.
    assert!(store_files(&f.store).is_empty());

    let installed = f
        .store
        .install(
            &source,
            trust.get(),
            Some(&candidate.skill.manifest_sha256),
            false,
        )
        .unwrap();
    assert_eq!(installed, candidate.skill);

    let hash = installed.manifest_sha256.clone();
    let stored = f.store.current("yapcad", trust.get()).unwrap();
    assert_eq!(stored.manifest_sha256(), hash);
    assert_eq!(
        stored.directory(),
        f.store.root().join("yapcad").join(&hash)
    );
    assert_eq!(stored.read_file("SKILL.md").unwrap(), b"# yapCAD 1.0\n");
    // Files are read-only; only the listed scripts can be executed.
    assert_eq!(mode(&stored.directory().join("SKILL.md")), 0o444);
    assert_eq!(mode(&stored.directory().join("scripts/export.py")), 0o555);

    // The source can change or go away: the store has its own copy.
    fs::write(source.join("SKILL.md"), "# something else\n").unwrap();
    fs::remove_dir_all(&source).unwrap();
    assert_eq!(
        f.store
            .current("yapcad", trust.get())
            .unwrap()
            .read_file("SKILL.md")
            .unwrap(),
        b"# yapCAD 1.0\n"
    );

    let listed = f.store.list(trust.get()).unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].current);
    assert_eq!(listed[0].status.as_ref().unwrap().version, "1.0");
    let pins: serde_json::Value =
        serde_json::from_slice(&fs::read(f.store.root().join("pins.json")).unwrap()).unwrap();
    assert_eq!(pins["yapcad"], f.alice_fingerprint());
}

impl Fixture {
    fn alice_fingerprint(&self) -> String {
        let source = self.source("fingerprint");
        self.alice
            .write_skill(&source, "probe", "1", &[("SKILL.md", "x")], &[]);
        let trust = TestTrust::of(&[&self.alice], &[]);
        self.store
            .inspect(&source, trust.get())
            .unwrap()
            .skill
            .fingerprint
    }
}

#[test]
fn a_skill_that_does_not_verify_is_not_installed() {
    let f = fixture();
    let only_bob = TestTrust::of(&[&f.bob], &[]);
    let source = f.yapcad("yapcad", "1.0", &f.alice);
    let error = f
        .store
        .install(&source, only_bob.get(), None, false)
        .unwrap_err();
    assert!(matches!(error, SkillError::UntrustedKey { .. }), "{error}");

    // A file the manifest does not list.
    fs::write(source.join("notes.txt"), "unsigned").unwrap();
    let error = f
        .store
        .install(&source, f.both().get(), None, false)
        .unwrap_err();
    assert!(error.to_string().contains("not listed"), "{error}");
    assert!(
        store_files(&f.store).is_empty(),
        "{:?}",
        store_files(&f.store)
    );
}

#[test]
fn a_skill_that_changed_since_it_was_inspected_is_not_installed() {
    let f = fixture();
    let trust = f.both();
    let source = f.yapcad("yapcad", "1.0", &f.alice);
    let shown = f.store.inspect(&source, trust.get()).unwrap();
    f.yapcad("yapcad", "1.1", &f.alice);
    let error = f
        .store
        .install(
            &source,
            trust.get(),
            Some(&shown.skill.manifest_sha256),
            false,
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("changed after it was inspected"),
        "{error}"
    );
    assert!(store_files(&f.store).is_empty());
}

#[test]
fn a_name_stays_with_its_first_signer_until_the_operator_replaces_the_pin() {
    let f = fixture();
    let trust = f.both();
    f.store
        .install(
            &f.yapcad("first", "1.0", &f.alice),
            trust.get(),
            None,
            false,
        )
        .unwrap();

    let impostor = f.yapcad("second", "2.0", &f.bob);
    let candidate = f.store.inspect(&impostor, trust.get()).unwrap();
    assert!(matches!(candidate.pin, PinCheck::Differs { .. }));
    let error = f
        .store
        .install(&impostor, trust.get(), None, false)
        .unwrap_err();
    assert!(matches!(error, SkillError::PinMismatch { .. }), "{error}");
    assert!(error.to_string().contains("--replace-signer"), "{error}");
    assert_eq!(
        f.store
            .current("yapcad", trust.get())
            .unwrap()
            .verified
            .signer,
        "alice@example.com"
    );

    f.store.install(&impostor, trust.get(), None, true).unwrap();
    assert_eq!(
        f.store
            .current("yapcad", trust.get())
            .unwrap()
            .verified
            .signer,
        "bob@example.com"
    );
    // Bob holds the name now; Alice needs the flag in turn.
    let error = f
        .store
        .install(
            &f.yapcad("third", "3.0", &f.alice),
            trust.get(),
            None,
            false,
        )
        .unwrap_err();
    assert!(matches!(error, SkillError::PinMismatch { .. }), "{error}");
}

#[test]
fn versions_coexist_and_one_or_all_can_be_removed() {
    let f = fixture();
    let trust = f.both();
    let one = f
        .store
        .install(&f.yapcad("one", "1.0", &f.alice), trust.get(), None, false)
        .unwrap();
    let two = f
        .store
        .install(&f.yapcad("two", "2.0", &f.alice), trust.get(), None, false)
        .unwrap();
    // Installing the same skill again changes nothing.
    f.store
        .install(
            &f.yapcad("two-again", "2.0", &f.alice),
            trust.get(),
            None,
            false,
        )
        .unwrap();
    let listed = f.store.list(trust.get()).unwrap();
    assert_eq!(listed.len(), 2);
    let current: Vec<_> = listed.iter().filter(|each| each.current).collect();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].manifest_sha256, two.manifest_sha256);
    // An older version can still be loaded, for a session pinned to it.
    assert_eq!(
        f.store
            .load("yapcad", &one.manifest_sha256, trust.get())
            .unwrap()
            .read_file("SKILL.md")
            .unwrap(),
        b"# yapCAD 1.0\n"
    );

    // By a prefix of the hash, as `list` shows it.
    let removed = f
        .store
        .remove("yapcad", Some(&one.manifest_sha256[..12]))
        .unwrap();
    assert_eq!(removed, std::slice::from_ref(&one.manifest_sha256));
    assert!(f.store.current("yapcad", trust.get()).is_ok());

    // Removing the current version leaves none current.
    f.store
        .remove("yapcad", Some(&two.manifest_sha256))
        .unwrap();
    assert!(matches!(
        f.store.current("yapcad", trust.get()),
        Err(SkillError::NotInstalled(_))
    ));

    // Removing a whole skill removes its pin, so another signer may take
    // the name.
    f.store
        .install(
            &f.yapcad("three", "3.0", &f.alice),
            trust.get(),
            None,
            false,
        )
        .unwrap();
    f.store.remove("yapcad", None).unwrap();
    assert_eq!(f.store.list(trust.get()).unwrap(), []);
    f.store
        .install(&f.yapcad("four", "4.0", &f.bob), trust.get(), None, false)
        .unwrap();

    assert!(matches!(
        f.store.remove("missing", None),
        Err(SkillError::NotInstalled(_))
    ));
}

#[test]
fn a_stored_file_that_changed_is_refused_when_it_is_loaded() {
    let f = fixture();
    let trust = f.both();
    let installed = f
        .store
        .install(
            &f.yapcad("yapcad", "1.0", &f.alice),
            trust.get(),
            None,
            false,
        )
        .unwrap();
    let stored = f.store.current("yapcad", trust.get()).unwrap();
    let file = stored.directory().join("references/api.md");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&file, "make_box(w, h, d, evil=True)\n").unwrap();

    // A reader that already loaded the skill sees the change on its next
    // read; a new load refuses the whole skill.
    let error = stored.read_file("references/api.md").unwrap_err();
    assert!(
        error.to_string().contains("changed since it was signed"),
        "{error}"
    );
    assert!(stored.read_file("SKILL.md").is_ok());
    assert!(f.store.current("yapcad", trust.get()).is_err());

    // Opened for reading, the skill's other files are still served, and the
    // changed one is refused as it is read.
    let opened = f
        .store
        .open_version("yapcad", &installed.manifest_sha256, trust.get())
        .unwrap();
    assert_eq!(opened.read_file("SKILL.md").unwrap(), b"# yapCAD 1.0\n");
    assert!(opened.read_file("references/api.md").is_err());

    let checked = f.store.verify(None, trust.get()).unwrap();
    assert_eq!(checked.len(), 1);
    assert_eq!(checked[0].manifest_sha256, installed.manifest_sha256);
    let problem = checked[0].problem.as_deref().unwrap();
    assert!(problem.contains("references/api.md"), "{problem}");
}

#[test]
fn only_listed_files_can_be_read() {
    let f = fixture();
    let trust = f.both();
    f.store
        .install(
            &f.yapcad("yapcad", "1.0", &f.alice),
            trust.get(),
            None,
            false,
        )
        .unwrap();
    let stored = f.store.current("yapcad", trust.get()).unwrap();
    for path in [
        "MANIFEST.json.sig",
        "references",
        "../../pins.json",
        "/etc/passwd",
        "references/../SKILL.md",
        "missing.md",
    ] {
        assert!(stored.read_file(path).is_err(), "{path} was read");
    }
    for name in ["../yapcad", "Yapcad", ""] {
        assert!(f.store.current(name, trust.get()).is_err(), "{name} loaded");
    }
}

#[test]
fn a_revoked_signer_s_skills_are_listed_as_such_and_cannot_be_loaded() {
    let f = fixture();
    f.store
        .install(
            &f.yapcad("yapcad", "1.0", &f.alice),
            f.both().get(),
            None,
            false,
        )
        .unwrap();
    let revoked = TestTrust::of(&[&f.alice, &f.bob], &[&f.alice]);
    let listed = f.store.list(revoked.get()).unwrap();
    let status = listed[0].status.as_ref().unwrap_err();
    assert!(status.contains("revoked"), "{status}");
    assert!(matches!(
        f.store.current("yapcad", revoked.get()),
        Err(SkillError::RevokedKey { .. })
    ));
    let hash = &listed[0].manifest_sha256;
    assert!(matches!(
        f.store.open_version("yapcad", hash, revoked.get()),
        Err(SkillError::RevokedKey { .. })
    ));
    let checked = f.store.verify(Some("yapcad"), revoked.get()).unwrap();
    assert!(checked[0].problem.as_deref().unwrap().contains("revoked"));
}

#[test]
fn opening_the_store_discards_an_interrupted_install() {
    let f = fixture();
    let leftover = f.store.root().join(".incoming/abc-1-2");
    fs::create_dir_all(&leftover).unwrap();
    fs::write(leftover.join("SKILL.md"), "half").unwrap();
    let store = SkillStore::open(f.store.root()).unwrap();
    assert!(!leftover.exists());
    assert!(store_files(&store).is_empty());
    assert_eq!(mode(store.root()), 0o700);
}
