pub mod container;
pub mod temp;

use std::path::{Path, PathBuf};

use timenc::DecryptOptions;

use crate::error::{JournalError, Result};
use crate::journal::JournalData;
use temp::{SecurePassword, SecureTempDir};

/// Name of the in-temp copy of the encrypted journal used during decryption.
const ENC_COPY_NAME: &str = "journal.enc";

/// Decrypt a journal file into a [`JournalData`], detecting the format.
///
/// Two formats coexist on disk:
/// * **v2 `LBOOK2` container** — the current format written by [`save_journal`].
/// * **legacy TimENC file** — how v1.3.0 (still public!) wrote journals; a single
///   JSON document encrypted as one TimENC blob.
///
/// We branch on the first bytes of the file: a container starts with `LBOOK2`,
/// everything else is handed to the TimENC path. Opening is read-only either way,
/// so a v1 file stays v1 on disk until the user saves (which writes v2).
pub fn load_journal(
    journal_path: &str,
    password: &str,
    keyfile: Option<&str>,
) -> Result<JournalData> {
    let _pw = SecurePassword::new(password.to_string());

    let path = Path::new(journal_path);
    if !path.exists() {
        return Err(JournalError::FileNotFound(journal_path.to_string()));
    }

    // Peek the magic bytes to pick the format. A container starts with "LBOOK2".
    let mut magic = [0u8; 6];
    if let Ok(mut f) = std::fs::File::open(path) {
        use std::io::Read as _;
        let _ = f.read(&mut magic);
    }
    if container::is_container(&magic) {
        return container::read_container(path, password, keyfile);
    }

    load_timenc_journal(journal_path, password, keyfile)
}

/// Decrypt a legacy TimENC journal file (v1.3.0 format).
///
/// TimENC's `decrypt` securely deletes its input file on success, so we never
/// hand it the user's real journal: we decrypt a throwaway copy inside a temp
/// directory and leave the original untouched.
fn load_timenc_journal(
    journal_path: &str,
    password: &str,
    keyfile: Option<&str>,
) -> Result<JournalData> {
    let tmp = SecureTempDir::new()?;
    let enc_copy = tmp.path().join(ENC_COPY_NAME);
    std::fs::copy(journal_path, &enc_copy)?;

    let out_dir = tmp.path().join("out");

    timenc::decrypt(
        &enc_copy,
        DecryptOptions {
            password: password.to_string(),
            keyfile_path: keyfile.map(PathBuf::from),
            output_dir: out_dir.clone(),
            // The input is our private temp copy; the user's file is never touched.
            delete_source: false,
        },
    )
    .map_err(|e| JournalError::DecryptionFailed(e.to_string()))?;

    // TimENC restores the original file name inside out_dir. Our convention is
    // "journal.json", but we scan for the first JSON file to be robust.
    let json_path = find_json_in_dir(&out_dir)?;
    let raw = std::fs::read(&json_path)?;

    let data = JournalData::from_json(&raw)?;

    // Securely overwrite the plaintext JSON before the temp dir is dropped.
    secure_delete_file(&json_path);

    Ok(data)
}

/// Serialize `JournalData`, write it to `journal_path` as a v2 `LBOOK2`
/// container (see [`container`]), and verify it round-trips before committing.
///
/// The write is **crash-safe**: the container is assembled entirely in memory,
/// written to a sibling staging file and flushed to the disk (`fsync`), and
/// only then atomically `rename`d over the target. `rename` on the same
/// filesystem is atomic, so the journal on disk is always either the complete
/// old version or the complete new one — never a partial. No backup copy is
/// needed for that, so none is left lying around.
///
/// Only where the rename is refused (e.g. a Flatpak document portal that
/// exposes nothing but the file itself) is the target overwritten in place;
/// then a temporary `.bak` of the previous version is kept until the new bytes
/// are safely on disk, and removed afterwards.
/// (This also means no plaintext is ever written to disk, unlike the legacy
/// TimENC path which staged a plaintext JSON copy.)
///
/// **Round-trip safety net:** the freshly-built container bytes are decrypted
/// again *in memory* and compared byte-for-byte against the input **before**
/// anything is written. If they differ, the save aborts and the original file is
/// left untouched — so a bug in the container format can at worst *refuse* to
/// save, never corrupt or lose data. Verifying the in-memory buffer (rather than
/// re-opening the staging file) also means the save cannot be blocked by a
/// location that allows writing a file but not immediately re-opening it by path,
/// such as a Flatpak document portal or some network/FUSE mounts.
pub fn save_journal(
    journal_path: &str,
    password: &str,
    keyfile: Option<&str>,
    data: &JournalData,
    kdf: timenc::KdfParams,
) -> Result<container::ContainerSession> {
    let _pw = SecurePassword::new(password.to_string());

    let target = PathBuf::from(journal_path);
    // Stage the encrypted output next to the target so the final rename stays on
    // the same filesystem (a cross-device rename is not atomic and would fall
    // back to a copy).
    let staging = staging_path_for(&target);

    // Build and verify the container entirely in memory *before* writing anything.
    // The round-trip decrypt runs against the freshly-built byte buffer, not a
    // re-opened staging file — so a save can never be blocked by a location that
    // permits writing but not immediately re-opening by path (Flatpak document
    // portals, some network/FUSE mounts). A corruption bug can therefore at worst
    // refuse to save, never write bad bytes or corrupt the existing file.
    let (bytes, mut session) = container::build_container(password, keyfile, data, kdf)?;

    match container::verify_built_container(&bytes, &session) {
        Ok(reloaded) => {
            let want = data.to_json()?;
            let got = reloaded.to_json()?;
            if want != got {
                return Err(JournalError::EncryptionFailed(
                    "container round-trip verification failed; save aborted, original file kept"
                        .to_string(),
                ));
            }
        }
        Err(e) => {
            return Err(JournalError::EncryptionFailed(format!(
                "container round-trip verification failed ({e}); save aborted, original file kept"
            )));
        }
    }

    // Preferred path: staging file → fsync → atomic rename → fsync directory.
    let atomic = write_synced(&staging, &bytes).and_then(|()| {
        std::fs::rename(&staging, &target)?;
        sync_parent_dir(&target);
        Ok(())
    });
    if let Err(atomic_err) = atomic {
        let _ = std::fs::remove_file(&staging);
        // In-place fallback. The write is not atomic, so keep the previous
        // version until the new bytes are synced — then drop it again.
        let backup = hidden_backup_path_for(&target);
        let have_backup = target.exists()
            && std::fs::copy(&target, &backup)
                .and_then(|_| std::fs::File::open(&backup)?.sync_all())
                .is_ok();
        if let Err(direct_err) = write_synced(&target, &bytes) {
            return Err(JournalError::EncryptionFailed(format!(
                "could not write journal to {} (atomic: {atomic_err}; direct: {direct_err}); \
                 save aborted{}",
                target.display(),
                if have_backup {
                    format!(", previous version kept at {}", backup.display())
                } else {
                    String::new()
                }
            )));
        }
    }

    // Saved and synced: clear leftovers from earlier interrupted saves and the
    // rolling `.bak` older versions kept. Best-effort.
    remove_stale_siblings(&target);

    // The bytes are unchanged by the rename; repoint the session at the final
    // path so later on-demand blob reads hit the journal, not the gone staging file.
    session.set_path(target);
    Ok(session)
}

/// Build the staging path used while encrypting: a hidden sibling of `target`
/// with a `.tmp` suffix, unique enough to avoid clashing with a concurrent save.
fn staging_path_for(target: &Path) -> PathBuf {
    let file_name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "journal".to_string());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_name = format!(".{file_name}.{nanos}.tmp");
    match target.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

/// Write `bytes` to `path` and flush them to the storage device before
/// returning, so a crash or power cut right after cannot leave an empty file.
fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut f = std::fs::File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// Persist the rename itself (the directory entry). Best-effort; a no-op on
/// platforms where directories cannot be opened for syncing.
fn sync_parent_dir(target: &Path) {
    #[cfg(unix)]
    if let Some(dir) = target.parent().filter(|d| !d.as_os_str().is_empty()) {
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = target;
}

/// Remove this journal's staging files (`.<name>.<nanos>.tmp`) left by saves
/// that were interrupted, and its `.<name>.bak`. Only ever called after the
/// journal itself was written and synced, so neither holds anything newer.
fn remove_stale_siblings(target: &Path) {
    let Some(file_name) = target.file_name().map(|n| n.to_string_lossy().to_string()) else {
        return;
    };
    let dir = match target.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    let prefix = format!(".{file_name}.");
    let backup = format!(".{file_name}.bak");
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let is_tmp = name.starts_with(&prefix)
            && name.ends_with(".tmp")
            && name[prefix.len()..name.len() - 4].chars().all(|c| c.is_ascii_digit());
        if is_tmp || name == backup {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Hidden sibling backup path for `target`
/// (e.g. `diary.lbook` -> `.diary.lbook.bak`). Dot-prefixed so it stays out of
/// the user's way: only the journal file itself is visible in the folder.
fn hidden_backup_path_for(target: &Path) -> PathBuf {
    let file_name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "journal".to_string());
    let backup_name = format!(".{file_name}.bak");
    match target.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(backup_name),
        _ => PathBuf::from(backup_name),
    }
}

/// Create a brand-new journal file (must not already exist), returning the empty
/// journal and a session for the newly-written container.
pub fn create_journal(
    journal_path: &str,
    password: &str,
    keyfile: Option<&str>,
    kdf: timenc::KdfParams,
) -> Result<(JournalData, container::ContainerSession)> {
    let data = JournalData::default();
    let session = save_journal(journal_path, password, keyfile, &data, kdf)?;
    Ok((data, session))
}

/// Open a journal for lazy access, detecting the format.
///
/// * **v2 `LBOOK2` container** → returns the journal with attachment bytes
///   stripped (every `data` empty) plus a [`container::ContainerSession`] to
///   decrypt blobs on demand.
/// * **legacy TimENC file** → returns the fully-populated journal and `None`;
///   there is no container to lazily read from, so its bytes stay in memory until
///   the first save migrates it to v2.
pub fn open_journal_session(
    journal_path: &str,
    password: &str,
    keyfile: Option<&str>,
) -> Result<(JournalData, Option<container::ContainerSession>)> {
    let _pw = SecurePassword::new(password.to_string());

    let path = Path::new(journal_path);
    if !path.exists() {
        return Err(JournalError::FileNotFound(journal_path.to_string()));
    }

    let mut magic = [0u8; 6];
    if let Ok(mut f) = std::fs::File::open(path) {
        use std::io::Read as _;
        let _ = f.read(&mut magic);
    }

    if container::is_container(&magic) {
        let (data, session) = container::open_session(path, password, keyfile)?;
        Ok((data, Some(session)))
    } else {
        let data = load_timenc_journal(journal_path, password, keyfile)?;
        Ok((data, None))
    }
}

// ─── Internal helpers ─────────────────────────────────────────────────────────

/// Find the first `.json` file inside `dir`.
fn find_json_in_dir(dir: &Path) -> Result<PathBuf> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().map(|e| e == "json").unwrap_or(false) {
            return Ok(path);
        }
    }
    Err(JournalError::InvalidFormat(
        "Decrypted archive does not contain a JSON file".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::entry::{Attachment, AttachmentPlacement, JournalEntry, Mood};
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};

    fn journal_with_attachment(data_b64: String) -> JournalData {
        let mut data = JournalData::default();
        let mut entry = JournalEntry::new("Test");
        entry.mood = Mood::Neutral;
        entry.attachments.push(Attachment {
            id: uuid::Uuid::new_v4().to_string(),
            name: "img.png".to_string(),
            mime_type: "image/png".to_string(),
            size: 3,
            data: data_b64,
            width: Some(1),
            height: Some(1),
            placement: AttachmentPlacement::Inline,
        });
        data.entries.push(entry);
        data
    }

    /// Encrypt `journal_json` as a legacy v1.3.0-style TimENC file at
    /// `<dir>/diary.lockbook` and return its path. `dir` must outlive the file.
    fn write_legacy_journal(dir: &Path, journal_json: &str, keyfile: Option<&Path>) -> PathBuf {
        let src_dir = dir.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let json_path = src_dir.join("journal.json");
        std::fs::write(&json_path, journal_json.as_bytes()).unwrap();

        let legacy_path = dir.join("diary.lockbook");
        timenc::encrypt(
            &json_path,
            timenc::EncryptOptions {
                password: "pw".to_string(),
                keyfile_path: keyfile.map(|p| p.to_path_buf()),
                output_path: legacy_path.clone(),
                compress: false,
                kdf_profile: timenc::KdfProfile::Balanced,
                pad: false,
                delete_source: false,
            },
        )
        .expect("legacy encrypt");
        legacy_path
    }

    #[test]
    fn save_journal_with_attachment_roundtrips() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("diary.lbook");
        let data = journal_with_attachment(BASE64.encode([1u8, 2, 3]));
        let res = save_journal(path.to_str().unwrap(), "pw", None, &data, container::DEFAULT_KDF);
        assert!(res.is_ok(), "save failed: {:?}", res.err());
    }

    #[test]
    fn container_info_reads_header_without_password() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("diary.lbook");
        let data = journal_with_attachment(BASE64.encode([1u8, 2, 3]));
        save_journal(path.to_str().unwrap(), "pw", None, &data, container::DEFAULT_KDF).unwrap();
        let info = container::read_container_info(&path).unwrap();
        assert_eq!(info.format_version, 1);
        assert_eq!(info.kdf_memory_kib, timenc::KdfParams::BALANCED.memory_kib);
        assert_eq!(info.kdf_time_cost, timenc::KdfParams::BALANCED.time_cost);
        assert_eq!(info.file_size, std::fs::metadata(&path).unwrap().len());
    }

    #[test]
    fn rekey_with_new_keyfile_then_remove_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("diary.lbook");
        let p = path.to_str().unwrap();
        let kf = dir.path().join("new.key");
        timenc::generate_keyfile(&kf).unwrap();
        let kf = kf.to_str().unwrap();
        let data = journal_with_attachment(BASE64.encode([9u8; 16]));

        save_journal(p, "pw", None, &data, container::DEFAULT_KDF).unwrap();
        // Add a keyfile: the password alone must no longer open it.
        save_journal(p, "pw2", Some(kf), &data, container::DEFAULT_KDF).unwrap();
        assert!(load_journal(p, "pw2", None).is_err());
        assert!(load_journal(p, "pw2", Some(kf)).is_ok());
        // Remove it again.
        save_journal(p, "pw2", None, &data, container::DEFAULT_KDF).unwrap();
        assert!(load_journal(p, "pw2", None).is_ok());
    }

    #[test]
    fn save_leaves_no_backup_or_staging_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("diary.lbook");
        let p = path.to_str().unwrap();
        // Leftovers of an interrupted save and an old rolling backup.
        std::fs::write(dir.path().join(".diary.lbook.123456789.tmp"), b"x").unwrap();
        std::fs::write(dir.path().join(".diary.lbook.bak"), b"old").unwrap();
        // Files of other journals / the user must not be touched.
        std::fs::write(dir.path().join(".other.lbook.123.tmp"), b"x").unwrap();
        std::fs::write(dir.path().join(".diary.lbook.notes.tmp"), b"x").unwrap();

        let data = journal_with_attachment(BASE64.encode([1u8, 2, 3]));
        save_journal(p, "pw", None, &data, container::DEFAULT_KDF).unwrap();
        save_journal(p, "pw", None, &data, container::DEFAULT_KDF).unwrap();

        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec![".diary.lbook.notes.tmp", ".other.lbook.123.tmp", "diary.lbook"]);
        assert!(load_journal(p, "pw", None).is_ok());
    }

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
    }

    /// Open a journal written by an older release, check its content, then
    /// save it with this version and open the result again.
    fn assert_old_journal_opens(name: &str, keyfile: Option<&str>) {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(name);
        std::fs::copy(fixture(name), &path).unwrap();
        let p = path.to_str().unwrap();

        assert!(open_journal_session(p, "wrong", keyfile).is_err(), "{name}: wrong password accepted");
        let full = load_journal(p, "pw", keyfile).unwrap();
        assert_eq!(full.entries.len(), 1, "{name}");
        let att = &full.entries[0].attachments[0];
        assert_eq!(BASE64.decode(&att.data).unwrap(), b"hello attachment", "{name}");

        let (lazy, session) = open_journal_session(p, "pw", keyfile).unwrap();
        assert_eq!(lazy.entries.len(), 1);
        if let Some(session) = session {
            assert_eq!(session.decrypt_blob(&att.id).unwrap(), b"hello attachment");
        }

        // Re-save with the current code (migrates legacy files to LBOOK2).
        save_journal(p, "pw", keyfile, &full, container::DEFAULT_KDF).unwrap();
        let again = load_journal(p, "pw", keyfile).unwrap();
        assert_eq!(again.to_json().unwrap(), full.to_json().unwrap(), "{name}: changed after re-save");
    }

    #[test]
    fn opens_files_from_lockbook_2_1_container() {
        assert_old_journal_opens("old.lbook", None);
    }

    #[test]
    fn opens_files_from_lockbook_2_1_container_with_keyfile() {
        let kf = fixture("old.key");
        let kf = kf.to_str().unwrap();
        assert_old_journal_opens("old-kf.lbook", Some(kf));
        // Without the keyfile it must not open.
        assert!(load_journal(fixture("old-kf.lbook").to_str().unwrap(), "pw", None).is_err());
    }

    #[test]
    fn opens_files_from_pre_2_0_timenc_journal() {
        assert_old_journal_opens("legacy.timenc-journal", None);
    }

    #[test]
    fn save_journal_with_empty_attachment_data() {
        // A migrated v1 attachment whose bytes were stripped and never refilled.
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("diary.lbook");
        let data = journal_with_attachment(String::new());
        let res = save_journal(path.to_str().unwrap(), "pw", None, &data, container::DEFAULT_KDF);
        assert!(res.is_ok(), "save failed: {:?}", res.err());
    }

    #[test]
    fn save_twice_same_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("diary.lbook");
        let data = journal_with_attachment(BASE64.encode([9u8, 9, 9]));
        let p = path.to_str().unwrap();
        save_journal(p, "pw", None, &data, container::DEFAULT_KDF).expect("first save");
        let res = save_journal(p, "pw", None, &data, container::DEFAULT_KDF);
        assert!(res.is_ok(), "second save failed: {:?}", res.err());
    }

    /// The end-to-end v1.3.0 → v2 migration a user hits on close: open a legacy
    /// TimENC journal, then save it, which rewrites it as an `LBOOK2` container.
    #[test]
    fn migrate_v1_then_save() {
        let dir = tempfile::TempDir::new().unwrap();
        // v1.3.0 stored images inline in `content` as data: URIs and left
        // `entries[].attachments` empty (in v1 it was a `Vec<String>`).
        let v1_json = r#"{"version":"1.0","entries":[{"id":"e1","timestamp":"2023-01-01T00:00:00Z","title":"Old","content":"<img src=\"data:image/png;base64,iVBORw0KGgo=\">","tags":[],"mood":"happy","attachments":[]}],"metadata":{"created":"2023-01-01T00:00:00Z","modified":"2023-01-01T00:00:00Z","app":"TimENC-Journal","version":"1.3.0"}}"#;
        let legacy = write_legacy_journal(dir.path(), v1_json, None);

        let loaded = load_journal(legacy.to_str().unwrap(), "pw", None).expect("migrate load");
        let res = save_journal(legacy.to_str().unwrap(), "pw", None, &loaded, container::DEFAULT_KDF);
        assert!(res.is_ok(), "migrated save failed: {:?}", res.err());
    }

    /// Same migration but the legacy journal was protected with a keyfile.
    #[test]
    fn migrate_v1_with_keyfile_then_save() {
        let dir = tempfile::TempDir::new().unwrap();
        let keyfile = dir.path().join("secret.key");
        timenc::generate_keyfile(&keyfile).expect("gen keyfile");
        let kf = keyfile.to_str().unwrap();

        let v1_json = r#"{"version":"1.0","entries":[{"id":"e1","timestamp":"2023-01-01T00:00:00Z","title":"t","content":"c","tags":[],"mood":"neutral","attachments":[]}],"metadata":{"created":"2023-01-01T00:00:00Z","modified":"2023-01-01T00:00:00Z","app":"TimENC-Journal","version":"1.3.0"}}"#;
        let legacy = write_legacy_journal(dir.path(), v1_json, Some(&keyfile));

        let loaded = load_journal(legacy.to_str().unwrap(), "pw", Some(kf)).expect("migrate load");
        let res = save_journal(legacy.to_str().unwrap(), "pw", Some(kf), &loaded, container::DEFAULT_KDF);
        assert!(res.is_ok(), "keyfile migrated save failed: {:?}", res.err());
    }

    /// The in-memory round-trip verifier must genuinely decrypt: a tampered
    /// buffer must fail authentication rather than pass verification.
    #[test]
    fn in_memory_verify_detects_corruption() {
        let data = journal_with_attachment(BASE64.encode([7u8, 7, 7]));
        let (mut bytes, s) =
            container::build_container("pw", None, &data, container::DEFAULT_KDF).expect("build");
        assert!(container::verify_built_container(&bytes, &s).is_ok());
        assert!(container::read_container_from_bytes(&bytes, "pw", None).is_ok());
        let i = bytes.len() - 1;
        bytes[i] ^= 0xFF;
        assert!(container::verify_built_container(&bytes, &s).is_err(), "tampered blob must not verify");
        assert!(container::read_container_from_bytes(&bytes, "pw", None).is_err());
    }

    /// A header that differs from the one the key was built for (e.g. a salt or
    /// cost parameter written wrongly) must fail the cheap verifier too.
    #[test]
    fn in_memory_verify_detects_header_change() {
        let data = journal_with_attachment(BASE64.encode([1u8]));
        let (mut bytes, s) =
            container::build_container("pw", None, &data, container::DEFAULT_KDF).expect("build");
        bytes[10] ^= 0x01; // inside the salt
        assert!(container::verify_built_container(&bytes, &s).is_err());
    }

    /// Re-saving keeps the journal's own KDF profile (here: a cheap custom one).
    #[test]
    fn save_keeps_requested_kdf_params() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("diary.lbook");
        let p = path.to_str().unwrap();
        let kdf = timenc::KdfParams::new(1, 16 * 1024, 1);
        let data = journal_with_attachment(BASE64.encode([5u8; 4]));
        let session = save_journal(p, "pw", None, &data, kdf).unwrap();
        assert_eq!(session.kdf(), kdf);
        let info = container::read_container_info(&path).unwrap();
        assert_eq!((info.kdf_time_cost, info.kdf_memory_kib, info.kdf_parallelism), (1, 16 * 1024, 1));
        let (_, reopened) = open_journal_session(p, "pw", None).unwrap();
        assert_eq!(reopened.unwrap().kdf(), kdf);
    }
}

/// Best-effort secure delete of a plaintext file (overwrite with zeros, remove).
fn secure_delete_file(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        let len = meta.len() as usize;
        let zeros = vec![0u8; len.min(64 * 1024)];
        if let Ok(mut file) = std::fs::OpenOptions::new().write(true).open(path) {
            use std::io::Write;
            let mut written = 0usize;
            while written < len {
                let chunk = zeros.len().min(len - written);
                if file.write_all(&zeros[..chunk]).is_err() {
                    break;
                }
                written += chunk;
            }
            let _ = file.flush();
        }
    }
    let _ = std::fs::remove_file(path);
}
