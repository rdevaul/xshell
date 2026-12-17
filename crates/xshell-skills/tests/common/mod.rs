//! A signer for tests that need skills signed by keys they control. It
//! writes the same format as `ssh-keygen -Y sign -n skill-manifest`.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha256, Sha512};
use xshell_skills::{RevokedKeys, Trust, TrustedSigners};

/// 2026-11-27T00:00:00Z.
pub fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_795_737_600)
}

pub struct TestSigner {
    pub principal: &'static str,
    key: SigningKey,
}

fn put(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

impl TestSigner {
    pub fn new(principal: &'static str, seed: u8) -> Self {
        Self {
            principal,
            key: SigningKey::from_bytes(&[seed; 32]),
        }
    }

    fn key_blob(&self) -> Vec<u8> {
        let mut blob = Vec::new();
        put(&mut blob, b"ssh-ed25519");
        put(&mut blob, self.key.verifying_key().as_bytes());
        blob
    }

    /// `ssh-ed25519 AAAA…`
    pub fn public_key(&self) -> String {
        format!("ssh-ed25519 {}", STANDARD.encode(self.key_blob()))
    }

    /// The signer's line in a trusted-signers file.
    pub fn signers_line(&self) -> String {
        format!(
            "{} namespaces=\"skill-manifest\" {}\n",
            self.principal,
            self.public_key()
        )
    }

    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        let mut signed = b"SSHSIG".to_vec();
        put(&mut signed, b"skill-manifest");
        put(&mut signed, b"");
        put(&mut signed, b"sha512");
        put(&mut signed, &Sha512::digest(message));
        let mut signature = Vec::new();
        put(&mut signature, b"ssh-ed25519");
        put(&mut signature, &self.key.sign(&signed).to_bytes());

        let mut blob = b"SSHSIG".to_vec();
        blob.extend_from_slice(&1u32.to_be_bytes());
        put(&mut blob, &self.key_blob());
        put(&mut blob, b"skill-manifest");
        put(&mut blob, b"");
        put(&mut blob, b"sha512");
        put(&mut blob, &signature);

        let encoded = STANDARD.encode(blob);
        let mut text = String::from("-----BEGIN SSH SIGNATURE-----\n");
        for line in encoded.as_bytes().chunks(70) {
            text.push_str(std::str::from_utf8(line).unwrap());
            text.push('\n');
        }
        text.push_str("-----END SSH SIGNATURE-----\n");
        text.into_bytes()
    }

    /// Write a skill called `name` into `dir`: `files`, a manifest listing
    /// them (with `scripts`), and this signer's signature over it.
    pub fn write_skill(
        &self,
        dir: &Path,
        name: &str,
        version: &str,
        files: &[(&str, &str)],
        scripts: &[&str],
    ) {
        fs::create_dir_all(dir).unwrap();
        let mut listed = BTreeMap::new();
        for (path, content) in files {
            let path_on_disk = dir.join(path);
            fs::create_dir_all(path_on_disk.parent().unwrap()).unwrap();
            fs::write(&path_on_disk, content).unwrap();
            listed.insert(
                (*path).to_owned(),
                serde_json::json!({
                    "sha256": hex::encode(Sha256::digest(content.as_bytes())),
                    "size": content.len(),
                }),
            );
        }
        let manifest = serde_json::to_vec_pretty(&serde_json::json!({
            "manifest_version": 2,
            "name": name,
            "version": version,
            "description": format!("The {name} skill, for tests."),
            "files": listed,
            "scripts": scripts,
        }))
        .unwrap();
        fs::write(dir.join("MANIFEST.json"), &manifest).unwrap();
        fs::write(dir.join("MANIFEST.json.sig"), self.sign(&manifest)).unwrap();
    }
}

/// Trusted signers and revoked keys for a test.
pub struct TestTrust {
    pub signers: TrustedSigners,
    pub revoked: RevokedKeys,
}

impl TestTrust {
    pub fn of(signers: &[&TestSigner], revoked: &[&TestSigner]) -> Self {
        let lines: String = signers.iter().map(|signer| signer.signers_line()).collect();
        let revoked: String = revoked
            .iter()
            .map(|signer| format!("{}\n", signer.public_key()))
            .collect();
        Self {
            signers: TrustedSigners::parse(&lines).unwrap(),
            revoked: RevokedKeys::parse(&revoked).unwrap(),
        }
    }

    pub fn get(&self) -> Trust<'_> {
        Trust {
            signers: &self.signers,
            revoked: &self.revoked,
            now: now(),
        }
    }
}
