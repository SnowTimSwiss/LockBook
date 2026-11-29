//! Lockbook v2 container format (`LBOOK2`).
//!
//! # Why a custom container
//!
//! v1.3.0 journals are a single JSON document (attachments base64-embedded)
//! encrypted as one TimENC file. That works, but every open must decrypt *and*
//! hold every image in memory just to read the text, and re-encrypting the whole
//! blob on each save scales poorly with attachment count.
//!
//! The v2 container splits the journal into independently-encrypted sections that
//! all share **one** Argon2 key derivation:
//!
//! * a small, zstd-compressed **index** (all entry HTML/metadata plus a table of
//!   where each attachment blob lives), and
//! * one **blob** per attachment (the raw file bytes — *not* base64, *not*
//!   re-compressed, since images are already compressed).
//!
//! This is what makes **lazy image decryption** possible: [`open_session`]
//! derives the master key once (the expensive step) and decrypts only the small
//! index; individual blobs are then decrypted cheaply and on demand through
//! [`ContainerSession::decrypt_blob`], without re-running Argon2 and without ever
//! reading the whole file into memory.
//!
//! # Cryptography
//!
//! Built directly on TimENC's public primitives (`timenc::crypto`), the exact
//! same ChaCha20-Poly1305 + Argon2id used by TimENC's own file format:
//!
//! * One random 16-byte salt → one Argon2id master key (params stored in the
//!   header so future tuning stays self-describing).
//! * Every section (index and each blob) gets its own random 96-bit nonce.
//! * Each section is bound with AAD to the file header prefix (salt + KDF params
//!   + index nonce) and, for blobs, to their ordinal position. The blob table is
//!   itself inside the authenticated index, so offsets/nonces cannot be tampered
//!   with, and a blob cannot be swapped between files or reordered without failing
//!   authentication.
//!
//! No plaintext is ever written to disk on save (the whole container is assembled
//! in memory and only the ciphertext is written), and load never spills plaintext
//! to a temp file — an improvement over the legacy TimENC path.
//!
//! # On-disk layout
//!
//! ```text
//! ┌─ header (fixed, 55 bytes) ─────────────────────────────────────────────┐
//! │ magic "LBOOK2" (6) | version u8 (1) | salt (16)                         │
//! │ time_cost u32 | memory_kib u32 | parallelism u32   (KDF params, LE)     │
//! │ index_nonce (12) | index_len u64 (LE)                                   │
//! ├─ index ciphertext (index_len bytes) ───────────────────────────────────┤
//! │ ChaCha20-Poly1305( zstd( index_json ) )                                 │
//! ├─ blob region (rest of file) ───────────────────────────────────────────┤
//! │ concatenated blob ciphertexts; offsets/lengths recorded in the index    │
//! └────────────────────────────────────────────────────────────────────────┘
//! ```

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::{Deserialize, Serialize};
use timenc::crypto::{
    decrypt_chunk, derive_key, encrypt_chunk, generate_nonce, generate_salt, KEY_LEN, NONCE_SIZE,
    SALT_SIZE,
};
use timenc::KdfParams;
use zeroize::{Zeroize, Zeroizing};

use crate::error::{JournalError, Result};
use crate::journal::JournalData;

/// Magic bytes that mark a Lockbook v2 container. Chosen so the very first byte
/// differs from a TimENC file (`TIMENC`), letting the loader branch on format.
const MAGIC: &[u8; 6] = b"LBOOK2";

/// Current container format version. Bumped only on a real on-disk layout change.
const FORMAT_VERSION: u8 = 1;

/// Argon2id parameters for new journals: TimENC's "balanced" profile (256 MiB,
/// 3 passes, 4 lanes). Every file records its own parameters in the header, and
/// re-saves keep them, so a journal created with the "paranoid" profile stays so.
pub const DEFAULT_KDF: KdfParams = KdfParams::BALANCED;

/// Length of the fixed header up to (but excluding) `index_len`. This prefix is
/// what every section is authenticated against.
const HEADER_PREFIX_LEN: usize = 6 + 1 + SALT_SIZE + 4 + 4 + 4 + NONCE_SIZE; // 47
/// Total fixed header length, including the 8-byte `index_len`.
const HEADER_LEN: usize = HEADER_PREFIX_LEN + 8; // 55

/// Where one attachment's raw bytes live inside the blob region, plus the nonce
/// used to seal them. Stored inside the (authenticated) index.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BlobRef {
    /// The owning attachment's id — verified on eager load, and the lookup key
    /// for on-demand decryption.
    id: String,
    /// Byte offset of the blob's ciphertext, relative to the blob region start.
    offset: u64,
    /// Length of the blob's ciphertext, including the 16-byte auth tag.
    enc_len: u64,
    /// Per-blob random nonce.
    nonce: [u8; NONCE_SIZE],
}

/// The plaintext index: the journal with attachment bytes stripped out, plus the
/// table describing where each stripped blob now lives.
#[derive(Debug, Serialize, Deserialize)]
struct ContainerIndex {
    /// Full journal data, but every `Attachment.data` emptied (blobs live in the
    /// blob region instead). Attachment order defines blob order.
    journal: JournalData,
    /// Blob table, aligned 1:1 with the flattened attachment iteration order
    /// (entries in order, each entry's attachments in order).
    blobs: Vec<BlobRef>,
}

/// Location of one blob's ciphertext within the file (kept in a decrypted
/// session for fast on-demand access).
#[derive(Debug, Clone)]
struct BlobLoc {
    offset: u64,
    enc_len: u64,
    nonce: [u8; NONCE_SIZE],
}

/// Public, unencrypted facts about a container, read from its header alone
/// (no password needed). Shown in the settings dialog.
#[derive(Debug, Clone, Serialize)]
pub struct ContainerInfo {
    pub format_version: u8,
    pub kdf_time_cost: u32,
    pub kdf_memory_kib: u32,
    pub kdf_parallelism: u32,
    pub file_size: u64,
}

/// Read [`ContainerInfo`] from the header of the `LBOOK2` file at `path`.
pub fn read_container_info(path: &Path) -> Result<ContainerInfo> {
    let mut f = File::open(path)?;
    let file_size = f.metadata()?.len();
    let mut header = [0u8; HEADER_PREFIX_LEN];
    f.read_exact(&mut header)
        .map_err(|_| JournalError::InvalidFormat("file smaller than container header".to_string()))?;
    if !is_container(&header) {
        return Err(JournalError::InvalidFormat("not a Lockbook container".to_string()));
    }
    let u32_at = |p: usize| u32::from_le_bytes(header[p..p + 4].try_into().unwrap());
    let p = 7 + SALT_SIZE;
    Ok(ContainerInfo {
        format_version: header[6],
        kdf_time_cost: u32_at(p),
        kdf_memory_kib: u32_at(p + 4),
        kdf_parallelism: u32_at(p + 8),
        file_size,
    })
}

/// A decrypted, in-memory handle to an open container: the master key plus the
/// blob table, so individual attachment blobs can be decrypted on demand without
/// re-deriving the key or reading the whole file. Dropping it zeroizes the key.
pub struct ContainerSession {
    path: PathBuf,
    key: Zeroizing<[u8; KEY_LEN]>,
    kdf: KdfParams,
    header_prefix: Vec<u8>,
    blob_region_start: u64,
    blobs: Vec<BlobLoc>,
    by_id: HashMap<String, usize>,
}

impl ContainerSession {
    /// The Argon2id parameters this container was written with.
    pub fn kdf(&self) -> KdfParams {
        self.kdf
    }

    /// True if a blob for `id` exists in this container.
    pub fn has_blob(&self, id: &str) -> bool {
        self.by_id.contains_key(id)
    }

    /// Decrypt and return the raw bytes of the attachment blob for `id`, reading
    /// only that blob's slice from the file. No Argon2 is involved.
    pub fn decrypt_blob(&self, id: &str) -> Result<Vec<u8>> {
        let ord = *self
            .by_id
            .get(id)
            .ok_or_else(|| JournalError::InvalidFormat(format!("unknown attachment id: {id}")))?;
        let loc = &self.blobs[ord];

        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(self.blob_region_start + loc.offset))?;
        let mut ct = vec![0u8; loc.enc_len as usize];
        f.read_exact(&mut ct)?;

        let aad = blob_aad(&self.header_prefix, ord as u64);
        decrypt_chunk(&self.key, &loc.nonce, &ct, &aad)
            .map_err(|_| JournalError::DecryptionFailed("blob authentication failed".to_string()))
    }

    /// Point the session at a different file (used after a save renames the
    /// finished staging container over the target — the bytes are identical, so
    /// only the path changes).
    pub fn set_path(&mut self, path: PathBuf) {
        self.path = path;
    }
}

/// True if `bytes` begins with the container magic.
pub fn is_container(bytes: &[u8]) -> bool {
    bytes.len() >= MAGIC.len() && &bytes[..MAGIC.len()] == MAGIC
}

/// AAD binding the index to the header prefix (salt + KDF params + index nonce).
fn index_aad(header_prefix: &[u8]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(b"LBOOK2-index".len() + header_prefix.len());
    aad.extend_from_slice(b"LBOOK2-index");
    aad.extend_from_slice(header_prefix);
    aad
}

/// AAD binding a blob to the header prefix and its ordinal position, so blobs
/// can be neither transplanted to another file nor reordered within this one.
fn blob_aad(header_prefix: &[u8], ordinal: u64) -> Vec<u8> {
    let mut aad = Vec::with_capacity(b"LBOOK2-blob".len() + header_prefix.len() + 8);
    aad.extend_from_slice(b"LBOOK2-blob");
    aad.extend_from_slice(header_prefix);
    aad.extend_from_slice(&ordinal.to_le_bytes());
    aad
}

/// Read optional keyfile bytes.
fn read_keyfile(keyfile: Option<&str>) -> Result<Option<Vec<u8>>> {
    match keyfile {
        Some(path) => Ok(Some(std::fs::read(PathBuf::from(path))?)),
        None => Ok(None),
    }
}

/// Serialize, compress, and encrypt `data` into `LBOOK2` container bytes,
/// returning the finished ciphertext **and** a [`ContainerSession`] for it. The
/// session starts with an empty path; the caller assigns it via
/// [`ContainerSession::set_path`] once the bytes are on disk.
///
/// This does **not** touch the filesystem — assembling the container and writing
/// it are deliberately separate so the save path can round-trip-verify the bytes
/// entirely in memory (see [`verify_built_container`]) before anything is
/// written, without re-opening a file that may live behind a sandbox/portal path
/// that allows writing but not re-opening by path.
pub fn build_container(
    password: &str,
    keyfile: Option<&str>,
    data: &JournalData,
    kdf: KdfParams,
) -> Result<(Vec<u8>, ContainerSession)> {
    let keyfile_bytes = read_keyfile(keyfile)?;

    let salt = generate_salt();
    let index_nonce = generate_nonce();
    let KdfParams { time_cost, memory_kib, parallelism } = kdf;

    let key = derive_key(
        password.as_bytes(),
        &salt,
        time_cost,
        memory_kib,
        parallelism,
        keyfile_bytes.as_deref(),
    )
    .map_err(|e| JournalError::EncryptionFailed(format!("key derivation failed: {e}")))?;
    let key_ref: &[u8; KEY_LEN] = &key;

    // Header prefix: everything the sections are authenticated against.
    let mut header_prefix = Vec::with_capacity(HEADER_PREFIX_LEN);
    header_prefix.extend_from_slice(MAGIC);
    header_prefix.push(FORMAT_VERSION);
    header_prefix.extend_from_slice(&salt);
    header_prefix.extend_from_slice(&time_cost.to_le_bytes());
    header_prefix.extend_from_slice(&memory_kib.to_le_bytes());
    header_prefix.extend_from_slice(&parallelism.to_le_bytes());
    header_prefix.extend_from_slice(&index_nonce);
    debug_assert_eq!(header_prefix.len(), HEADER_PREFIX_LEN);

    // Build a stripped copy of the journal and pull every attachment's raw bytes
    // out into the blob region.
    let mut index_journal = data.clone();
    let mut blob_region: Vec<u8> = Vec::new();
    let mut blob_refs: Vec<BlobRef> = Vec::new();
    let mut blob_locs: Vec<BlobLoc> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut ordinal: u64 = 0;

    for entry in &mut index_journal.entries {
        for att in &mut entry.attachments {
            let mut raw = BASE64
                .decode(att.data.as_bytes())
                .map_err(|e| JournalError::InvalidFormat(format!("bad attachment base64: {e}")))?;
            let nonce = generate_nonce();
            let aad = blob_aad(&header_prefix, ordinal);
            let ct = encrypt_chunk(key_ref, &nonce, &raw, &aad)
                .map_err(|_| JournalError::EncryptionFailed("blob encryption failed".to_string()))?;
            raw.zeroize();

            let offset = blob_region.len() as u64;
            let enc_len = ct.len() as u64;
            blob_refs.push(BlobRef {
                id: att.id.clone(),
                offset,
                enc_len,
                nonce,
            });
            blob_locs.push(BlobLoc { offset, enc_len, nonce });
            by_id.insert(att.id.clone(), ordinal as usize);
            blob_region.extend_from_slice(&ct);

            // Strip the blob from the index copy; readers re-inflate from the blob
            // region (eagerly for verification, lazily at runtime).
            att.data = String::new();
            ordinal += 1;
        }
    }

    // Serialize + compress + encrypt the index.
    let index = ContainerIndex {
        journal: index_journal,
        blobs: blob_refs,
    };
    let mut index_json = serde_json::to_vec(&index).map_err(JournalError::Json)?;
    let index_compressed = zstd::encode_all(&index_json[..], 0)
        .map_err(|e| JournalError::EncryptionFailed(format!("index compression failed: {e}")))?;
    index_json.zeroize();

    let index_ct = encrypt_chunk(key_ref, &index_nonce, &index_compressed, &index_aad(&header_prefix))
        .map_err(|_| JournalError::EncryptionFailed("index encryption failed".to_string()))?;

    let blob_region_start = (HEADER_LEN + index_ct.len()) as u64;

    // Assemble the whole container in memory (ciphertext only, no plaintext).
    let mut out = Vec::with_capacity(HEADER_LEN + index_ct.len() + blob_region.len());
    out.extend_from_slice(&header_prefix);
    out.extend_from_slice(&(index_ct.len() as u64).to_le_bytes());
    out.extend_from_slice(&index_ct);
    out.extend_from_slice(&blob_region);

    let session = ContainerSession {
        // Assigned by the caller once `out` is written to its final location.
        path: PathBuf::new(),
        key,
        kdf,
        header_prefix,
        blob_region_start,
        blobs: blob_locs,
        by_id,
    };
    Ok((out, session))
}

/// Open a container: derive the key once, decrypt only the (small) index, and
/// return the journal **with attachment bytes stripped** (every `data` empty)
/// plus a [`ContainerSession`] for decrypting blobs on demand. The blob region
/// is never read here.
pub fn open_session(
    path: &Path,
    password: &str,
    keyfile: Option<&str>,
) -> Result<(JournalData, ContainerSession)> {
    let mut f = File::open(path)?;

    let mut header = [0u8; HEADER_LEN];
    f.read_exact(&mut header)
        .map_err(|_| JournalError::InvalidFormat("file smaller than container header".to_string()))?;
    if !is_container(&header) {
        return Err(JournalError::InvalidFormat("not a Lockbook container".to_string()));
    }
    let version = header[6];
    if version != FORMAT_VERSION {
        return Err(JournalError::InvalidFormat(format!(
            "unsupported container version {version}"
        )));
    }

    let salt: [u8; SALT_SIZE] = header[7..7 + SALT_SIZE].try_into().unwrap();
    let mut p = 7 + SALT_SIZE;
    let time_cost = u32::from_le_bytes(header[p..p + 4].try_into().unwrap());
    p += 4;
    let memory_kib = u32::from_le_bytes(header[p..p + 4].try_into().unwrap());
    p += 4;
    let parallelism = u32::from_le_bytes(header[p..p + 4].try_into().unwrap());
    p += 4;
    let index_nonce: [u8; NONCE_SIZE] = header[p..p + NONCE_SIZE].try_into().unwrap();
    p += NONCE_SIZE;
    debug_assert_eq!(p, HEADER_PREFIX_LEN);
    let index_len = u64::from_le_bytes(header[p..p + 8].try_into().unwrap()) as usize;

    let header_prefix = header[..HEADER_PREFIX_LEN].to_vec();

    let mut index_ct = vec![0u8; index_len];
    f.read_exact(&mut index_ct)
        .map_err(|_| JournalError::InvalidFormat("index extends past end of file".to_string()))?;

    let keyfile_bytes = read_keyfile(keyfile)?;
    let key = derive_key(
        password.as_bytes(),
        &salt,
        time_cost,
        memory_kib,
        parallelism,
        keyfile_bytes.as_deref(),
    )
    // TimENC validates the Argon2 cost parameters before deriving, so a crafted
    // header cannot request gigabytes of memory or a deliberately weak KDF.
    .map_err(|e| JournalError::InvalidFormat(format!("unusable key derivation parameters: {e}")))?;

    let index_compressed = decrypt_chunk(&key, &index_nonce, &index_ct, &index_aad(&header_prefix))
        .map_err(|_| JournalError::DecryptionFailed("wrong password or keyfile".to_string()))?;
    let mut index_json = zstd::decode_all(&index_compressed[..])
        .map_err(|e| JournalError::InvalidFormat(format!("index decompression failed: {e}")))?;
    let index: ContainerIndex =
        serde_json::from_slice(&index_json).map_err(JournalError::Json)?;
    index_json.zeroize();

    let blob_region_start = (HEADER_LEN + index_len) as u64;
    let mut blobs: Vec<BlobLoc> = Vec::with_capacity(index.blobs.len());
    let mut by_id: HashMap<String, usize> = HashMap::with_capacity(index.blobs.len());
    for (i, b) in index.blobs.iter().enumerate() {
        blobs.push(BlobLoc {
            offset: b.offset,
            enc_len: b.enc_len,
            nonce: b.nonce,
        });
        by_id.insert(b.id.clone(), i);
    }

    let session = ContainerSession {
        path: path.to_path_buf(),
        key,
        kdf: KdfParams::new(time_cost, memory_kib, parallelism),
        header_prefix,
        blob_region_start,
        blobs,
        by_id,
    };

    // `index.journal` already has every attachment `data` empty.
    Ok((index.journal, session))
}

/// Read an `LBOOK2` container and return a **fully-populated** [`JournalData`]
/// (attachment bytes re-inflated to base64). Used by the save path's round-trip
/// verification; the runtime open path uses [`open_session`] instead.
pub fn read_container(
    path: &Path,
    password: &str,
    keyfile: Option<&str>,
) -> Result<JournalData> {
    let (mut journal, session) = open_session(path, password, keyfile)?;

    // Re-inflate every blob, verifying the table lines up with the attachments.
    let mut ordinal: usize = 0;
    for entry in &mut journal.entries {
        for att in &mut entry.attachments {
            if !session.has_blob(&att.id) {
                return Err(JournalError::InvalidFormat(
                    "attachment has no blob in the container".to_string(),
                ));
            }
            let mut raw = session.decrypt_blob(&att.id)?;
            att.data = BASE64.encode(&raw);
            raw.zeroize();
            ordinal += 1;
        }
    }
    if ordinal != session.blobs.len() {
        return Err(JournalError::InvalidFormat(
            "blob table does not match attachment count".to_string(),
        ));
    }

    Ok(journal)
}

/// Decrypt a whole `LBOOK2` container held **in memory** and return a fully
/// populated [`JournalData`] (attachment bytes re-inflated to base64).
///
/// This is the in-memory twin of [`read_container`], used by the save path to
/// round-trip-verify freshly-built container bytes *before* they are written to
/// disk. Verifying from the buffer we just built — rather than re-opening the
/// staging file — means a save can never be blocked by a filesystem that lets us
/// write a file but not immediately re-open it by path (e.g. a Flatpak document
/// portal, some network mounts), which is a property of the *location*, not the
/// bytes. Nothing here touches the filesystem except an optional keyfile read.
pub fn read_container_from_bytes(
    bytes: &[u8],
    password: &str,
    keyfile: Option<&str>,
) -> Result<JournalData> {
    if bytes.len() < HEADER_LEN {
        return Err(JournalError::InvalidFormat(
            "buffer smaller than container header".to_string(),
        ));
    }
    let header = &bytes[..HEADER_LEN];
    if !is_container(header) {
        return Err(JournalError::InvalidFormat("not a Lockbook container".to_string()));
    }
    let version = header[6];
    if version != FORMAT_VERSION {
        return Err(JournalError::InvalidFormat(format!(
            "unsupported container version {version}"
        )));
    }

    let salt: [u8; SALT_SIZE] = header[7..7 + SALT_SIZE].try_into().unwrap();
    let mut p = 7 + SALT_SIZE;
    let time_cost = u32::from_le_bytes(header[p..p + 4].try_into().unwrap());
    p += 4;
    let memory_kib = u32::from_le_bytes(header[p..p + 4].try_into().unwrap());
    p += 4;
    let parallelism = u32::from_le_bytes(header[p..p + 4].try_into().unwrap());
    p += 4;
    let index_nonce: [u8; NONCE_SIZE] = header[p..p + NONCE_SIZE].try_into().unwrap();
    p += NONCE_SIZE;
    debug_assert_eq!(p, HEADER_PREFIX_LEN);
    let index_len = u64::from_le_bytes(header[p..p + 8].try_into().unwrap()) as usize;

    let header_prefix = header[..HEADER_PREFIX_LEN].to_vec();

    let index_end = HEADER_LEN
        .checked_add(index_len)
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| JournalError::InvalidFormat("index extends past end of buffer".to_string()))?;
    let index_ct = &bytes[HEADER_LEN..index_end];
    let blob_region = &bytes[index_end..];

    let keyfile_bytes = read_keyfile(keyfile)?;
    let key = derive_key(
        password.as_bytes(),
        &salt,
        time_cost,
        memory_kib,
        parallelism,
        keyfile_bytes.as_deref(),
    )
    // TimENC validates the Argon2 cost parameters before deriving, so a crafted
    // header cannot request gigabytes of memory or a deliberately weak KDF.
    .map_err(|e| JournalError::InvalidFormat(format!("unusable key derivation parameters: {e}")))?;

    decrypt_container_bytes(&key, &header_prefix, &index_nonce, index_ct, blob_region)
}

/// Round-trip check for a container that was just built in memory, using the
/// key it was built with (`session`) instead of running Argon2 a second time.
///
/// Argon2 is deterministic, so re-deriving only re-checks what the header says
/// about salt and cost parameters. That is covered here by requiring the
/// header bytes to equal exactly the ones the session authenticated against;
/// everything after the header is fully decrypted and returned for comparison.
/// This halves the cost of every save (one KDF run instead of two).
pub fn verify_built_container(bytes: &[u8], session: &ContainerSession) -> Result<JournalData> {
    if bytes.len() < HEADER_LEN || bytes[..HEADER_PREFIX_LEN] != session.header_prefix[..] {
        return Err(JournalError::InvalidFormat(
            "container header does not match the key it was built with".to_string(),
        ));
    }
    let header_prefix = &bytes[..HEADER_PREFIX_LEN];
    let p = HEADER_PREFIX_LEN - NONCE_SIZE;
    let index_nonce: [u8; NONCE_SIZE] = header_prefix[p..].try_into().unwrap();
    let index_len =
        u64::from_le_bytes(bytes[HEADER_PREFIX_LEN..HEADER_LEN].try_into().unwrap()) as usize;
    let index_end = HEADER_LEN
        .checked_add(index_len)
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| JournalError::InvalidFormat("index extends past end of buffer".to_string()))?;
    if session.blob_region_start != index_end as u64 {
        return Err(JournalError::InvalidFormat("blob region offset mismatch".to_string()));
    }
    decrypt_container_bytes(
        &session.key,
        header_prefix,
        &index_nonce,
        &bytes[HEADER_LEN..index_end],
        &bytes[index_end..],
    )
}

/// Decrypt the index and every blob of an in-memory container with `key`.
fn decrypt_container_bytes(
    key: &[u8; KEY_LEN],
    header_prefix: &[u8],
    index_nonce: &[u8; NONCE_SIZE],
    index_ct: &[u8],
    blob_region: &[u8],
) -> Result<JournalData> {
    let index_compressed = decrypt_chunk(key, index_nonce, index_ct, &index_aad(header_prefix))
        .map_err(|_| JournalError::DecryptionFailed("wrong password or keyfile".to_string()))?;
    let mut index_json = zstd::decode_all(&index_compressed[..])
        .map_err(|e| JournalError::InvalidFormat(format!("index decompression failed: {e}")))?;
    let index: ContainerIndex =
        serde_json::from_slice(&index_json).map_err(JournalError::Json)?;
    index_json.zeroize();

    let mut journal = index.journal;
    let by_id: HashMap<&str, usize> = index
        .blobs
        .iter()
        .enumerate()
        .map(|(i, b)| (b.id.as_str(), i))
        .collect();

    let mut ordinal: usize = 0;
    for entry in &mut journal.entries {
        for att in &mut entry.attachments {
            let idx = *by_id.get(att.id.as_str()).ok_or_else(|| {
                JournalError::InvalidFormat("attachment has no blob in the container".to_string())
            })?;
            let b = &index.blobs[idx];
            let start = b.offset as usize;
            let end = start
                .checked_add(b.enc_len as usize)
                .filter(|&end| end <= blob_region.len())
                .ok_or_else(|| {
                    JournalError::InvalidFormat("blob extends past end of buffer".to_string())
                })?;
            let aad = blob_aad(header_prefix, idx as u64);
            let mut raw = decrypt_chunk(key, &b.nonce, &blob_region[start..end], &aad)
                .map_err(|_| JournalError::DecryptionFailed("blob authentication failed".to_string()))?;
            att.data = BASE64.encode(&raw);
            raw.zeroize();
            ordinal += 1;
        }
    }
    if ordinal != index.blobs.len() {
        return Err(JournalError::InvalidFormat(
            "blob table does not match attachment count".to_string(),
        ));
    }

    Ok(journal)
}
