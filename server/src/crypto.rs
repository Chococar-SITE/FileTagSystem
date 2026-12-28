//! AES-256-GCM for sensitive at-rest fields (§7.2) and master-key resolution.
//! Ciphertext is stored as `keyid:base64(nonce‖ct)` so keys can be rotated:
//! retired keys stay in the ring to decrypt legacy blobs.

use crate::error::{Error, Result};
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;

pub const KEY_SIZE: usize = 32;

/// Fills `buf` from the operating system's CSPRNG. Panics if the OS source is
/// unavailable: failing loudly beats issuing a weak key or token.
pub fn fill_random(buf: &mut [u8]) {
    use rand::TryRng;
    rand::rngs::SysRng
        .try_fill_bytes(buf)
        .expect("OS random number generator unavailable");
}
const NONCE_SIZE: usize = 12;

pub fn generate_key() -> [u8; KEY_SIZE] {
    let mut k = [0u8; KEY_SIZE];
    fill_random(&mut k);
    k
}

/// Decodes a base64 master key and validates its length.
pub fn parse_key(b64: &str) -> Result<Vec<u8>> {
    let raw = B64
        .decode(b64.trim())
        .map_err(|e| Error::internal(format!("crypto: decode key: {e}")))?;
    if raw.len() != KEY_SIZE {
        return Err(Error::internal(format!(
            "crypto: key must be {KEY_SIZE} bytes, got {}",
            raw.len()
        )));
    }
    Ok(raw)
}

/// Short, stable fingerprint of a key, used as the blob prefix.
fn key_id(key: &[u8]) -> String {
    hex::encode(&Sha256::digest(key)[..4])
}

/// The active key plus retired keys kept for decryption.
#[derive(Clone)]
pub struct KeyRing {
    keys: HashMap<String, Vec<u8>>,
    active_id: String,
}

impl KeyRing {
    pub fn new(active: &[u8], retired: &[Vec<u8>]) -> Result<Self> {
        if active.len() != KEY_SIZE {
            return Err(Error::internal("crypto: active key must be 32 bytes"));
        }
        let active_id = key_id(active);
        let mut keys = HashMap::new();
        keys.insert(active_id.clone(), active.to_vec());
        for k in retired.iter().filter(|k| k.len() == KEY_SIZE) {
            keys.insert(key_id(k), k.clone());
        }
        Ok(KeyRing { keys, active_id })
    }

    pub fn active_id(&self) -> &str {
        &self.active_id
    }

    fn cipher(&self, id: &str) -> Result<Aes256Gcm> {
        let key = self
            .keys
            .get(id)
            .ok_or_else(|| Error::internal("crypto: unknown key id"))?;
        Aes256Gcm::new_from_slice(key).map_err(|_| Error::internal("crypto: bad key length"))
    }

    /// Seals plaintext under the active key → `keyid:base64(nonce‖ct)`.
    pub fn encrypt(&self, plain: &[u8]) -> Result<String> {
        let cipher = self.cipher(&self.active_id)?;
        let mut nonce = [0u8; NONCE_SIZE];
        fill_random(&mut nonce);
        let ct = cipher
            .encrypt(&Nonce::from(nonce), plain)
            .map_err(|_| Error::internal("crypto: encrypt failed"))?;
        let mut sealed = nonce.to_vec();
        sealed.extend_from_slice(&ct);
        Ok(format!("{}:{}", self.active_id, B64.encode(sealed)))
    }

    pub fn encrypt_str(&self, s: &str) -> Result<String> {
        self.encrypt(s.as_bytes())
    }

    /// Opens a blob, selecting the key by its id prefix.
    pub fn decrypt(&self, blob: &str) -> Result<Vec<u8>> {
        let (id, b64) = blob
            .split_once(':')
            .ok_or_else(|| Error::internal("crypto: malformed ciphertext blob"))?;
        let cipher = self.cipher(id)?;
        let raw = B64
            .decode(b64)
            .map_err(|e| Error::internal(format!("crypto: {e}")))?;
        if raw.len() < NONCE_SIZE {
            return Err(Error::internal("crypto: malformed ciphertext blob"));
        }
        let (nonce, ct) = raw.split_at(NONCE_SIZE);
        cipher
            .decrypt(
                &Nonce::try_from(nonce)
                    .map_err(|_| Error::internal("crypto: malformed ciphertext blob"))?,
                ct,
            )
            .map_err(|_| Error::internal("crypto: decrypt failed"))
    }

    pub fn decrypt_str(&self, blob: &str) -> Result<String> {
        String::from_utf8(self.decrypt(blob)?).map_err(|_| Error::internal("crypto: not utf-8"))
    }

    /// Whether a blob was sealed under a non-active key.
    pub fn needs_reencrypt(&self, blob: &str) -> bool {
        blob.split_once(':')
            .map(|(id, _)| id != self.active_id)
            .unwrap_or(true)
    }
}

/// Resolves the master key: `APP_MASTER_KEY` → existing keyfile → generate and
/// persist (0600) at `keyfile`, which should live OUTSIDE the data dir (§7.2).
pub fn load_or_create_master_key(env_val: &str, keyfile: &Path) -> Result<Vec<u8>> {
    if !env_val.trim().is_empty() {
        return parse_key(env_val);
    }
    match std::fs::read_to_string(keyfile) {
        // Never replaced, even if damaged: a new key could not read what the
        // old one encrypted.
        Ok(data) => return parse_key(&data),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(Error::Io(e)),
        Err(_) => {}
    }
    let key = generate_key();
    write_secret_file(keyfile, B64.encode(key).as_bytes())?;
    Ok(key.to_vec())
}

/// Writes a secret file with owner-only permissions, creating parent dirs.
pub fn write_secret_file(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    // Written aside and moved into place, so that a full disk or a crash
    // cannot leave half a key behind.
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = Path::new(&tmp);
    let write = || {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(tmp, path)
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(tmp);
    })?;
    Ok(())
}

/// A new, empty file that only its owner can open (on Unix), from the moment
/// it is there; an error if there is one already.
pub fn new_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut new = std::fs::OpenOptions::new();
    new.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut new, 0o600);
    new.open(path)
}

/// Makes the folder at `path`, for its owner only (on Unix), and those above
/// it as any other. One that is there already stays as it is.
pub fn private_dir(path: &Path) -> std::io::Result<()> {
    if let Some(above) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(above)?;
    }
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut new = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut new, 0o700);
    match new.create(path) {
        // Whatever the error, as `create_dir_all` has it: for a folder that
        // is there, not every system says so (Windows of a drive: "denied").
        Err(_) if path.is_dir() => Ok(()),
        made => made,
    }
}

/// [`private_dir`], which also takes a folder that is there from the others.
pub fn owner_only_dir(path: &Path) -> std::io::Result<()> {
    private_dir(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Random lowercase hex string of `n` characters.
pub fn random_hex(n: usize) -> String {
    let mut b = vec![0u8; n.div_ceil(2)];
    fill_random(&mut b);
    let mut s = hex::encode(b);
    s.truncate(n);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_rotation() {
        let old = generate_key();
        let new = generate_key();
        let ring_old = KeyRing::new(&old, &[]).unwrap();
        let blob = ring_old.encrypt_str("secret").unwrap();
        assert_eq!(ring_old.decrypt_str(&blob).unwrap(), "secret");

        let ring_new = KeyRing::new(&new, &[old.to_vec()]).unwrap();
        assert_eq!(ring_new.decrypt_str(&blob).unwrap(), "secret");
        assert!(ring_new.needs_reencrypt(&blob));
        assert!(!ring_new.needs_reencrypt(&ring_new.encrypt_str("x").unwrap()));
    }

    /// NIST GCM test case 14 (AES-256, zero key/IV, 16 zero bytes): proves the
    /// on-disk format is standard AES-GCM, so blobs written by any earlier
    /// version (or library) keep decrypting across upgrades.
    #[test]
    fn nist_known_answer() {
        let key = [0u8; 32];
        let ring = KeyRing::new(&key, &[]).unwrap();
        let ct_tag =
            hex::decode("cea7403d4d606b6e074ec5d3baf39d18d0d1c8a799996bf0265b98b5d48ab919")
                .unwrap();
        let mut sealed = vec![0u8; 12];
        sealed.extend_from_slice(&ct_tag);
        let blob = format!("{}:{}", ring.active_id(), B64.encode(sealed));
        assert_eq!(ring.decrypt(&blob).unwrap(), vec![0u8; 16]);
    }

    #[test]
    fn tamper_and_unknown_key_fail() {
        let ring = KeyRing::new(&generate_key(), &[]).unwrap();
        let blob = ring.encrypt_str("secret").unwrap();
        let mut bad = blob.clone();
        bad.pop();
        bad.push(if blob.ends_with('A') { 'B' } else { 'A' });
        assert!(ring.decrypt(&bad).is_err());
        let other = KeyRing::new(&generate_key(), &[]).unwrap();
        assert!(other.decrypt(&blob).is_err());
        assert!(ring.decrypt("no-colon").is_err());
    }

    #[test]
    fn a_failed_write_leaves_the_old_key() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("k/x.key");
        write_secret_file(&f, b"one").unwrap();
        write_secret_file(&f, b"two").unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(d.path().join("k")).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&f).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Writing aside fails (a folder is in the way): the key is untouched.
        std::fs::create_dir(d.path().join("k/x.key.tmp")).unwrap();
        assert!(write_secret_file(&f, b"three").is_err());
        assert_eq!(std::fs::read(&f).unwrap(), b"two");
    }

    #[cfg(unix)]
    #[test]
    fn private_files_and_folders() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let mode = |p: &str| {
            let meta = std::fs::metadata(d.path().join(p)).unwrap();
            meta.permissions().mode() & 0o777
        };
        let open = std::fs::Permissions::from_mode(0o755);
        private_dir(&d.path().join("a/b")).unwrap();
        std::fs::set_permissions(d.path().join("a"), open.clone()).unwrap();
        assert_eq!(mode("a/b"), 0o700);
        new_private_file(&d.path().join("a/b/f")).unwrap();
        assert_eq!(mode("a/b/f"), 0o600);
        assert!(new_private_file(&d.path().join("a/b/f")).is_err());
        assert!(private_dir(&d.path().join("a/b/f")).is_err());
        // What is there stays as somebody made it, unless told otherwise.
        private_dir(&d.path().join("a")).unwrap();
        assert_eq!(mode("a"), 0o755);
        owner_only_dir(&d.path().join("a")).unwrap();
        owner_only_dir(&d.path().join("c")).unwrap();
        assert_eq!((mode("a"), mode("c")), (0o700, 0o700));
    }

    /// `DATA_DIR=D:\` is a folder like any other, though Windows will not
    /// say that it "exists" when asked to make it.
    #[test]
    fn a_folder_that_is_there_needs_no_making() {
        let d = tempfile::tempdir().unwrap();
        let top = d.path().ancestors().last().unwrap();
        private_dir(top).unwrap();
        owner_only_dir(d.path()).unwrap();
        private_dir(d.path()).unwrap();
        // A file is in the way, whatever it is called.
        std::fs::write(d.path().join("f"), b"").unwrap();
        assert!(private_dir(&d.path().join("f")).is_err());
        assert!(private_dir(&d.path().join("f/g")).is_err());
    }

    #[test]
    fn keyfile_created_then_reused() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("k/master.key");
        let a = load_or_create_master_key("", &p).unwrap();
        let b = load_or_create_master_key("", &p).unwrap();
        assert_eq!(a, b);
        assert!(parse_key("dG9vLXNob3J0").is_err());
    }
}
