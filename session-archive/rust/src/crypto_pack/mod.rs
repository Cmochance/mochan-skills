mod stream_verify;

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use age::secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::fs_guard::{
    TempFileGuard, create_exclusive_temp_file, ensure_dir_0700, open_regular_nofollow,
    validate_tar_rel_path, write_private_file_atomic,
};
use crate::model::{
    ArchiveError, Completeness, ExclusionSummary, PackArtifact, PackInput, PreparedContent,
    PreparedFile, SCHEMA_VERSION, SessionMeta, SourceKind, build_archive_rel_key, hex_encode,
    is_orca_conversation_db_rel_path,
};

pub use stream_verify::{
    InPlaceExtractReport, extract_archive_files_in_place, restore_archive_exclusive,
    verify_archive_and_manifest, verify_archive_file,
};

pub const PASSPHRASE_PLACEHOLDER: &str = "REPLACE_WITH_YOUR_PASSPHRASE";
pub const DEFAULT_SCRYPT_LOG_N: u8 = 15;
pub const PASSPHRASE_TEMPLATE: &str = "\
# session-archive passphrase file (age scrypt)
# Copy this file to ~/.config/session-archive/passphrase.local.txt
# (or session-archive/passphrase.local.txt, ignored by git and npm-pack).
# Replace the placeholder line below with any non-empty custom passphrase.
# Blank lines and '#' comments are ignored; exactly one non-comment line is allowed.
# No minimum length or complexity restriction is enforced.
REPLACE_WITH_YOUR_PASSPHRASE
";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncludedFileManifest {
    pub rel_path: String,
    pub bytes: u64,
    pub sha256: String,
    pub redacted: bool,
    pub is_media: bool,
    #[serde(default)]
    pub is_resume_state: bool,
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
    #[serde(default)]
    pub has_orca_resume_state: bool,
    pub included_files: Vec<IncludedFileManifest>,
    pub excluded_reasons: Vec<ExclusionSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InitPassphraseReceipt {
    pub passphrase_file: String,
    pub credential_id: Option<String>,
    pub is_template: bool,
    pub overwritten: bool,
}

pub struct PassphraseCredential {
    secret: SecretString,
    pub credential_id: String,
    pub path: PathBuf,
    pub mode_warn: bool,
    recipient: OnceLock<age::scrypt::Recipient>,
    identity: OnceLock<age::scrypt::Identity>,
}

impl fmt::Debug for PassphraseCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PassphraseCredential")
            .field("credential_id", &self.credential_id)
            .field("path", &self.path)
            .field("mode_warn", &self.mode_warn)
            .finish_non_exhaustive()
    }
}

impl PassphraseCredential {
    pub fn recipient(&self) -> &age::scrypt::Recipient {
        self.recipient.get_or_init(|| {
            let mut r = age::scrypt::Recipient::new(SecretString::from(
                self.secret.expose_secret().to_owned(),
            ));
            r.set_work_factor(DEFAULT_SCRYPT_LOG_N);
            r
        })
    }

    pub fn identity(&self) -> &age::scrypt::Identity {
        self.identity.get_or_init(|| {
            age::scrypt::Identity::new(SecretString::from(self.secret.expose_secret().to_owned()))
        })
    }
}

pub fn compute_credential_id(secret: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"session-archive:passphrase-v1:");
    hasher.update(secret.as_bytes());
    let hex = hex_encode(&hasher.finalize());
    format!("pp_v1:{}", &hex[..32])
}

fn parse_passphrase_content(raw: &str) -> Result<String, ArchiveError> {
    let raw = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    if raw.starts_with('\u{FEFF}') {
        return Err(ArchiveError::InvalidConfig(
            "passphrase file contains duplicate leading UTF-8 BOM".to_string(),
        ));
    }
    let mut found: Option<String> = None;
    for seg in raw.split_inclusive('\n') {
        let line = if let Some(no_lf) = seg.strip_suffix('\n') {
            no_lf.strip_suffix('\r').unwrap_or(no_lf)
        } else {
            seg
        };
        if line.contains('\r') {
            return Err(ArchiveError::InvalidConfig(
                "passphrase file must not contain bare CR".to_string(),
            ));
        }
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if found.is_some() {
            return Err(ArchiveError::InvalidConfig(
                "passphrase file must contain exactly one non-comment line".to_string(),
            ));
        }
        found = Some(line.to_string());
    }
    let Some(pass) = found else {
        return Err(ArchiveError::InvalidConfig(
            "passphrase file is empty; set a non-empty custom passphrase".to_string(),
        ));
    };
    if pass.trim() == PASSPHRASE_PLACEHOLDER {
        return Err(ArchiveError::InvalidConfig(format!(
            "passphrase file still contains placeholder {PASSPHRASE_PLACEHOLDER}; replace it with your own passphrase"
        )));
    }
    Ok(pass)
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

struct HashingReader<R: Read> {
    inner: R,
    hasher: Sha256,
    bytes: u64,
}

impl<R: Read> HashingReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes: 0,
        }
    }

    fn finish(self) -> (String, u64) {
        (hex_encode(&self.hasher.finalize()), self.bytes)
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes = self.bytes.saturating_add(n as u64);
        Ok(n)
    }
}

pub fn init_passphrase(
    passphrase_file: &Path,
    passphrase: Option<&str>,
    force: bool,
) -> Result<InitPassphraseReceipt, ArchiveError> {
    let existed = fs::symlink_metadata(passphrase_file).is_ok();
    if existed && !force {
        return Err(ArchiveError::SafetyRefused(format!(
            "passphrase file already exists at '{}'; pass --force to overwrite",
            passphrase_file.display()
        )));
    }
    match passphrase {
        Some(raw) => {
            let single = raw
                .strip_suffix("\r\n")
                .or_else(|| raw.strip_suffix('\n'))
                .unwrap_or(raw);
            if single.contains(['\r', '\n']) {
                return Err(ArchiveError::InvalidConfig(
                    "passphrase must be a single line without bare CR".to_string(),
                ));
            }
            let valid = parse_passphrase_content(single)?;
            let body = format!("{valid}\n");
            if body.len() > 64 * 1024 {
                return Err(ArchiveError::InvalidConfig(
                    "passphrase file exceeds 64 KiB limit".to_string(),
                ));
            }
            let cid = compute_credential_id(&valid);
            write_private_file_atomic(passphrase_file, body.as_bytes(), force)?;
            Ok(InitPassphraseReceipt {
                passphrase_file: passphrase_file.to_string_lossy().into_owned(),
                credential_id: Some(cid),
                is_template: false,
                overwritten: existed,
            })
        }
        None => {
            write_private_file_atomic(passphrase_file, PASSPHRASE_TEMPLATE.as_bytes(), force)?;
            Ok(InitPassphraseReceipt {
                passphrase_file: passphrase_file.to_string_lossy().into_owned(),
                credential_id: None,
                is_template: true,
                overwritten: existed,
            })
        }
    }
}

pub fn load_passphrase(passphrase_file: &Path) -> Result<PassphraseCredential, ArchiveError> {
    match fs::symlink_metadata(passphrase_file) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(ArchiveError::InvalidConfig(format!(
                "passphrase file not found at '{}'; run `session-archive init-passphrase` or copy passphrase.example.txt",
                passphrase_file.display()
            )));
        }
        Err(e) => {
            return Err(ArchiveError::RuntimeIo(format!(
                "cannot inspect passphrase file '{}': {e}",
                passphrase_file.display()
            )));
        }
        Ok(_) => {}
    }
    let (mut file, meta) = open_regular_nofollow(passphrase_file)?;
    // SAFETY: `geteuid()` is a standard POSIX query with no preconditions.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(ArchiveError::SafetyRefused(format!(
            "passphrase file '{}' is owned by uid {}, expected current uid {euid}",
            passphrase_file.display(),
            meta.uid()
        )));
    }
    if meta.len() > 64 * 1024 {
        return Err(ArchiveError::InvalidConfig(
            "passphrase file exceeds 64 KiB".to_string(),
        ));
    }
    let mut raw = String::new();
    file.read_to_string(&mut raw)?;
    let pass = parse_passphrase_content(&raw)?;
    let credential_id = compute_credential_id(&pass);
    let mode_warn = (meta.mode() & 0o077) != 0;
    Ok(PassphraseCredential {
        secret: SecretString::from(pass),
        credential_id,
        path: passphrase_file.to_path_buf(),
        mode_warn,
        recipient: OnceLock::new(),
        identity: OnceLock::new(),
    })
}

pub(crate) fn build_archive_manifest(
    meta: &SessionMeta,
    prepared_files: &[PreparedFile],
    excluded_reasons: &[ExclusionSummary],
    policy_version: u32,
) -> ArchiveManifest {
    let included_files: Vec<IncludedFileManifest> = prepared_files
        .iter()
        .map(|pf| IncludedFileManifest {
            rel_path: pf.rel_path.clone(),
            bytes: pf.bytes,
            sha256: pf.sha256.clone(),
            redacted: pf.redacted,
            is_media: pf.is_media,
            is_resume_state: pf.is_resume_state,
        })
        .collect();
    let has_orca_resume_state = meta.source == SourceKind::Orca
        && prepared_files
            .iter()
            .any(|pf| pf.is_resume_state && is_orca_conversation_db_rel_path(&pf.rel_path));
    ArchiveManifest {
        schema_version: SCHEMA_VERSION,
        policy_version,
        session_id: meta.session_id.clone(),
        source: meta.source,
        raw_id: meta.raw_id.clone(),
        provider: meta.provider.clone(),
        title: meta.title.clone(),
        workspace: meta.workspace.clone(),
        workspace_path_known: meta.workspace_path_known,
        created_at_ms: meta.created_at_ms,
        updated_at_ms: meta.updated_at_ms,
        content_fingerprint: meta.content_fingerprint.clone(),
        completeness: meta.completeness,
        redaction_count: meta.redaction_count,
        has_orca_resume_state,
        included_files,
        excluded_reasons: excluded_reasons.to_vec(),
    }
}

pub fn pack_session(
    input: PackInput<'_>,
    credential: &PassphraseCredential,
    staging_dir: &Path,
) -> Result<PackArtifact, ArchiveError> {
    let max_bytes = input
        .packaging
        .max_archive_unpacked_mib
        .saturating_mul(1024 * 1024);
    let max_entries = input.packaging.max_archive_entries;

    let mut seen_paths = HashSet::new();
    for pf in input.prepared_files {
        validate_tar_rel_path(&pf.rel_path)?;
        if !seen_paths.insert(pf.rel_path.clone()) {
            return Err(ArchiveError::IntegrityViolation(format!(
                "duplicate file path during pack: {}",
                pf.rel_path
            )));
        }
    }

    let manifest = build_archive_manifest(
        input.meta,
        input.prepared_files,
        input.excluded_reasons,
        input.policy_version,
    );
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
    let recipient = credential.recipient();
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
            }
            | PreparedContent::TempBinaryFile {
                path,
                size,
                dev,
                ino,
                ..
            } => {
                let (f, meta) = open_regular_nofollow(path)?;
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
                let mut reader = HashingReader::new(f);
                tar_builder.append_data(&mut hdr, &tar_path, &mut reader)?;
                let (actual_sha, actual_bytes) = reader.finish();
                if actual_bytes != *size || actual_bytes != pf.bytes || actual_sha != pf.sha256 {
                    return Err(ArchiveError::IntegrityViolation(format!(
                        "media file content changed during packing: {}",
                        pf.rel_path
                    )));
                }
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
        credential_id: credential.credential_id.clone(),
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
