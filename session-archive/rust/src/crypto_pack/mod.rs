mod stream_verify;

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::str::FromStr;

use age::secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::fs_guard::{
    TempFileGuard, create_exclusive_temp_file, ensure_dir_0700, open_regular_nofollow,
    validate_tar_rel_path, write_private_file_atomic,
};
use crate::model::{
    ArchiveError, Completeness, ExclusionSummary, PackArtifact, PackInput, PreparedContent,
    SCHEMA_VERSION, SourceKind, build_archive_rel_key, hex_encode, now_epoch_ms,
};

pub use stream_verify::{restore_archive_exclusive, verify_archive_file};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncludedFileManifest {
    pub rel_path: String,
    pub bytes: u64,
    pub sha256: String,
    pub redacted: bool,
    pub is_media: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveManifest {
    pub schema_version: u32,
    pub policy_version: u32,
    pub session_id: String,
    pub source: SourceKind,
    pub raw_id: String,
    pub provider: String,
    pub title: String,
    pub workspace: String,
    pub workspace_path_known: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub content_fingerprint: String,
    pub completeness: Completeness,
    pub redaction_count: usize,
    pub included_files: Vec<IncludedFileManifest>,
    pub excluded_reasons: Vec<ExclusionSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InitKeyReceipt {
    pub key_file: String,
    pub public_key: String,
    pub overwritten: bool,
}

struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    bytes: u64,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes: 0,
        }
    }

    fn finish(mut self) -> io::Result<(W, String, u64)> {
        self.inner.flush()?;
        let sha = hex_encode(&self.hasher.finalize());
        Ok((self.inner, sha, self.bytes))
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub fn init_key(key_file: &Path, force: bool) -> Result<InitKeyReceipt, ArchiveError> {
    let existed = fs::symlink_metadata(key_file).is_ok();
    if existed && !force {
        return Err(ArchiveError::SafetyRefused(format!(
            "identity key already exists at '{}'; pass --force to rotate",
            key_file.display()
        )));
    }
    let identity = age::x25519::Identity::generate();
    let pubkey = identity.to_public().to_string();
    let secret = identity.to_string();
    let created_ms = now_epoch_ms();
    let body = format!(
        "# created_ms: {created_ms}\n# public key: {pubkey}\n{}\n",
        secret.expose_secret()
    );
    write_private_file_atomic(key_file, body.as_bytes(), force)?;
    Ok(InitKeyReceipt {
        key_file: key_file.to_string_lossy().into_owned(),
        public_key: pubkey,
        overwritten: existed,
    })
}

pub fn load_identity(
    key_file: &Path,
) -> Result<(age::x25519::Identity, age::x25519::Recipient, String), ArchiveError> {
    if !key_file.exists() {
        return Err(ArchiveError::InvalidConfig(format!(
            "identity key not found at '{}'; run `session-archive init-key` first",
            key_file.display()
        )));
    }
    let (mut file, meta) = open_regular_nofollow(key_file)?;
    if meta.len() > 64 * 1024 {
        return Err(ArchiveError::InvalidConfig(
            "identity key file exceeds 64 KiB".to_string(),
        ));
    }
    let mut raw = String::new();
    file.read_to_string(&mut raw)?;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let identity = age::x25519::Identity::from_str(trimmed).map_err(|e| {
            ArchiveError::InvalidConfig(format!("invalid age x25519 identity key: {e}"))
        })?;
        let recipient = identity.to_public();
        let pubkey = recipient.to_string();
        return Ok((identity, recipient, pubkey));
    }
    Err(ArchiveError::InvalidConfig(
        "identity key file contains no x25519 secret key".to_string(),
    ))
}

pub fn pack_session(
    input: PackInput<'_>,
    recipient: &age::x25519::Recipient,
    staging_dir: &Path,
) -> Result<PackArtifact, ArchiveError> {
    let max_bytes = input
        .packaging
        .max_archive_unpacked_mib
        .saturating_mul(1024 * 1024);
    let max_entries = input.packaging.max_archive_entries;

    let mut manifest_files = Vec::with_capacity(input.prepared_files.len());
    let mut seen_paths = HashSet::new();
    for pf in input.prepared_files {
        validate_tar_rel_path(&pf.rel_path)?;
        if !seen_paths.insert(pf.rel_path.clone()) {
            return Err(ArchiveError::IntegrityViolation(format!(
                "duplicate file path during pack: {}",
                pf.rel_path
            )));
        }
        manifest_files.push(IncludedFileManifest {
            rel_path: pf.rel_path.clone(),
            bytes: pf.bytes,
            sha256: pf.sha256.clone(),
            redacted: pf.redacted,
            is_media: pf.is_media,
        });
    }

    let manifest = ArchiveManifest {
        schema_version: SCHEMA_VERSION,
        policy_version: input.policy_version,
        session_id: input.meta.session_id.clone(),
        source: input.meta.source,
        raw_id: input.meta.raw_id.clone(),
        provider: input.meta.provider.clone(),
        title: input.meta.title.clone(),
        workspace: input.meta.workspace.clone(),
        workspace_path_known: input.meta.workspace_path_known,
        created_at_ms: input.meta.created_at_ms,
        updated_at_ms: input.meta.updated_at_ms,
        content_fingerprint: input.meta.content_fingerprint.clone(),
        completeness: input.meta.completeness,
        redaction_count: input.meta.redaction_count,
        included_files: manifest_files,
        excluded_reasons: input.excluded_reasons.to_vec(),
    };
    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|e| ArchiveError::RuntimeIo(e.to_string()))?;

    let mut ndjson_bytes = Vec::new();
    for chunk in input.chunks {
        serde_json::to_writer(&mut ndjson_bytes, chunk)
            .map_err(|e| ArchiveError::RuntimeIo(e.to_string()))?;
        ndjson_bytes.push(b'\n');
    }

    let total_entries = 2usize.saturating_add(input.prepared_files.len());
    if total_entries > max_entries {
        return Err(ArchiveError::SafetyRefused(format!(
            "archive entry count {total_entries} exceeds max_archive_entries {max_entries}"
        )));
    }
    let mut total_unpacked = (manifest_bytes.len() + ndjson_bytes.len()) as u64;
    for pf in input.prepared_files {
        total_unpacked = total_unpacked.saturating_add(pf.bytes);
    }
    if total_unpacked > max_bytes {
        return Err(ArchiveError::SafetyRefused(format!(
            "archive unpacked bytes {total_unpacked} exceeds limit {max_bytes}"
        )));
    }

    ensure_dir_0700(staging_dir)?;
    let (staged_path, staged_file) = create_exclusive_temp_file(staging_dir, "pack")?;
    let mut guard = TempFileGuard::new(staged_path.clone());

    let hashing_writer = HashingWriter::new(staged_file);
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(recipient as &dyn age::Recipient))
            .map_err(|e| ArchiveError::RuntimeIo(format!("age encryptor init failed: {e}")))?;
    let age_writer = encryptor
        .wrap_output(hashing_writer)
        .map_err(|e| ArchiveError::RuntimeIo(format!("age wrap_output failed: {e}")))?;
    let zstd_encoder = zstd::stream::write::Encoder::new(age_writer, input.packaging.zstd_level)
        .map_err(|e| ArchiveError::RuntimeIo(format!("zstd encoder init failed: {e}")))?;
    let mut tar_builder = tar::Builder::new(zstd_encoder);

    append_bytes_to_tar(&mut tar_builder, "manifest.json", &manifest_bytes)?;
    append_bytes_to_tar(&mut tar_builder, "transcript.ndjson", &ndjson_bytes)?;

    for pf in input.prepared_files {
        let tar_path = format!("files/{}", pf.rel_path);
        match &pf.content {
            PreparedContent::Bytes(data) => {
                if data.len() as u64 != pf.bytes {
                    return Err(ArchiveError::IntegrityViolation(format!(
                        "prepared byte length mismatch for {}",
                        pf.rel_path
                    )));
                }
                append_bytes_to_tar(&mut tar_builder, &tar_path, data)?;
            }
            PreparedContent::MediaFile {
                path,
                size,
                dev,
                ino,
            } => {
                let (mut f, meta) = open_regular_nofollow(path)?;
                if meta.dev() != *dev || meta.ino() != *ino || meta.len() != *size {
                    return Err(ArchiveError::IntegrityViolation(format!(
                        "media file changed during packing: {}",
                        pf.rel_path
                    )));
                }
                let mut hdr = tar::Header::new_gnu();
                hdr.set_size(*size);
                hdr.set_mode(0o600);
                hdr.set_mtime(0);
                hdr.set_cksum();
                tar_builder.append_data(&mut hdr, &tar_path, &mut f)?;
            }
        }
    }

    let zstd_encoder = tar_builder.into_inner()?;
    let age_writer = zstd_encoder.finish()?;
    let hashing_writer = age_writer
        .finish()
        .map_err(|e| ArchiveError::RuntimeIo(format!("age finish failed: {e}")))?;
    let (file, archive_sha256, archive_bytes) = hashing_writer.finish()?;
    file.sync_all()?;
    drop(file);
    guard.disarm();

    let ts = if input.meta.created_at_ms > 0 {
        input.meta.created_at_ms
    } else {
        input.meta.updated_at_ms
    };
    let archive_rel_key =
        build_archive_rel_key(ts, input.meta.source, &input.meta.raw_id, &archive_sha256);

    Ok(PackArtifact {
        staged_path,
        archive_rel_key,
        archive_sha256,
        archive_bytes,
        recipient_pubkey: recipient.to_string(),
        policy_version: input.policy_version,
    })
}

fn append_bytes_to_tar<W: Write>(
    tar_builder: &mut tar::Builder<W>,
    path: &str,
    data: &[u8],
) -> Result<(), ArchiveError> {
    let mut hdr = tar::Header::new_gnu();
    hdr.set_size(data.len() as u64);
    hdr.set_mode(0o600);
    hdr.set_mtime(0);
    hdr.set_cksum();
    tar_builder.append_data(&mut hdr, path, data)?;
    Ok(())
}
