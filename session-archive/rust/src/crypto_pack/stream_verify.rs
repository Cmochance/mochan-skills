use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::config::PackagingConfig;
use crate::crypto_pack::{ArchiveManifest, PassphraseCredential};
use crate::fs_guard::{
    TempDirGuard, anchor_to_cwd, check_ancestors_no_symlink, create_exclusive_temp_dir,
    hash_file_sha256, is_non_symlink_dir, open_regular_nofollow, parent_dir_or_cwd,
    rename_dir_no_overwrite, resolve_canonical_with_tail, validate_tar_rel_path,
};
use crate::model::{ArchiveError, ExpectedArchive, SCHEMA_VERSION, VerifyReport, hex_encode};

#[derive(Clone, Copy)]
enum ExtractMode<'a> {
    VerifyOnly,
    FullExport(&'a Path),
    InPlaceFilesOnly(&'a Path),
}

fn process_archive_stream(
    archive_path: &Path,
    expected: ExpectedArchive<'_>,
    credential: &PassphraseCredential,
    limits: &PackagingConfig,
    mode: ExtractMode<'_>,
) -> Result<InPlaceExtractReport, ArchiveError> {
    if let ExtractMode::InPlaceFilesOnly(dir) = mode {
        if !is_non_symlink_dir(dir) {
            return Err(ArchiveError::SafetyRefused(format!(
                "in-place extract staging directory is missing or symlink: {}",
                dir.display()
            )));
        }
        if fs::read_dir(dir)?.next().is_some() {
            return Err(ArchiveError::SafetyRefused(format!(
                "in-place extract staging directory must be empty: {}",
                dir.display()
            )));
        }
    }
    let (outer_sha, outer_bytes) = hash_file_sha256(archive_path)?;
    if expected.expected_archive_bytes > 0 && outer_bytes != expected.expected_archive_bytes {
        return Err(ArchiveError::IntegrityViolation(format!(
            "archive byte size mismatch: got {outer_bytes}, expected {}",
            expected.expected_archive_bytes
        )));
    }
    if outer_sha != expected.expected_archive_sha256 {
        return Err(ArchiveError::IntegrityViolation(
            "archive outer sha256 mismatch".to_string(),
        ));
    }

    let (file, _) = open_regular_nofollow(archive_path)?;
    let decryptor = age::Decryptor::new(file)
        .map_err(|e| ArchiveError::IntegrityViolation(format!("age header parse failed: {e}")))?;
    let identity = credential.identity();
    let age_reader = decryptor
        .decrypt(std::iter::once(identity as &dyn age::Identity))
        .map_err(|e| ArchiveError::IntegrityViolation(format!("age decryption failed: {e}")))?;
    let zstd_decoder = zstd::stream::read::Decoder::new(age_reader)
        .map_err(|e| ArchiveError::IntegrityViolation(format!("zstd decoder init failed: {e}")))?;

    let max_bytes = limits.max_archive_unpacked_mib.saturating_mul(1024 * 1024);
    let max_entries = limits.max_archive_entries;

    let mut archive = tar::Archive::new(zstd_decoder);
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut entry_count = 0usize;
    let mut total_unpacked = 0u64;
    let mut manifest_opt: Option<ArchiveManifest> = None;
    let mut has_transcript = false;
    let mut observed_files: HashMap<String, (u64, String)> = HashMap::new();

    {
        let entries = archive.entries().map_err(|e| {
            ArchiveError::IntegrityViolation(format!("tar entries read failed: {e}"))
        })?;
        for entry_res in entries {
            let mut entry = entry_res.map_err(|e| {
                ArchiveError::IntegrityViolation(format!("tar entry decode failed: {e}"))
            })?;
            entry_count += 1;
            if entry_count > max_entries {
                return Err(ArchiveError::IntegrityViolation(format!(
                    "tar entry count exceeds max_archive_entries ({max_entries})"
                )));
            }
            let etype = entry.header().entry_type();
            if !(etype.is_file() || etype.is_dir()) {
                return Err(ArchiveError::IntegrityViolation(format!(
                    "forbidden tar entry type: {etype:?}"
                )));
            }
            let normalized = {
                let raw_path_bytes = entry.path_bytes();
                let raw_path = std::str::from_utf8(&raw_path_bytes).map_err(|_| {
                    ArchiveError::IntegrityViolation("non-UTF-8 tar entry path".to_string())
                })?;
                raw_path.trim_end_matches('/').to_string()
            };
            validate_tar_rel_path(&normalized)?;
            if etype.is_dir() {
                match mode {
                    ExtractMode::VerifyOnly => {}
                    ExtractMode::FullExport(root) => create_private_subdirs(root, &normalized)?,
                    ExtractMode::InPlaceFilesOnly(root) => {
                        if let Some(rel_dir) = normalized.strip_prefix("files/") {
                            if !rel_dir.is_empty() {
                                validate_tar_rel_path(rel_dir)?;
                                create_private_subdirs(root, rel_dir)?;
                            }
                        } else if normalized != "files" {
                            return Err(ArchiveError::IntegrityViolation(format!(
                                "unexpected directory entry outside files/: {normalized}"
                            )));
                        }
                    }
                }
                continue;
            }
            if !seen_paths.insert(normalized.clone()) {
                return Err(ArchiveError::IntegrityViolation(format!(
                    "duplicate tar entry path: {normalized}"
                )));
            }

            let entry_size = entry.size();
            total_unpacked = total_unpacked.saturating_add(entry_size);
            if total_unpacked > max_bytes {
                return Err(ArchiveError::IntegrityViolation(format!(
                    "unpacked archive size {total_unpacked} exceeds limit {max_bytes}"
                )));
            }

            if normalized == "manifest.json" {
                let mut buf = Vec::with_capacity((entry_size as usize).min(4 * 1024 * 1024));
                entry.read_to_end(&mut buf).map_err(|e| {
                    ArchiveError::IntegrityViolation(format!("failed reading manifest.json: {e}"))
                })?;
                let parsed: ArchiveManifest = serde_json::from_slice(&buf).map_err(|e| {
                    ArchiveError::IntegrityViolation(format!("invalid manifest.json: {e}"))
                })?;
                if let ExtractMode::FullExport(root) = mode {
                    write_extracted_file_exclusive(root, &normalized, &mut &buf[..])?;
                }
                manifest_opt = Some(parsed);
            } else if normalized == "transcript.ndjson" {
                has_transcript = true;
                if let ExtractMode::FullExport(root) = mode {
                    write_extracted_file_exclusive(root, &normalized, &mut entry)?;
                } else {
                    drain_and_hash(&mut entry)?;
                }
            } else if let Some(rel) = normalized.strip_prefix("files/").map(str::to_string) {
                validate_tar_rel_path(&rel)?;
                let (bytes_written, sha) = match mode {
                    ExtractMode::VerifyOnly => drain_and_hash(&mut entry)?,
                    ExtractMode::FullExport(root) => {
                        write_extracted_file_exclusive(root, &normalized, &mut entry)?
                    }
                    ExtractMode::InPlaceFilesOnly(root) => {
                        write_extracted_file_exclusive(root, &rel, &mut entry)?
                    }
                };
                if bytes_written != entry_size {
                    return Err(ArchiveError::IntegrityViolation(format!(
                        "size mismatch for tar entry {normalized}"
                    )));
                }
                observed_files.insert(rel, (bytes_written, sha));
            } else {
                return Err(ArchiveError::IntegrityViolation(format!(
                    "unexpected top-level tar entry outside manifest/transcript/files: {normalized}"
                )));
            }
        }
    }

    // Drain remaining zstd & age authenticated stream to EOF so Poly1305 final tag is verified!
    let mut zstd_decoder = archive.into_inner();
    let mut sink = [0u8; 8192];
    loop {
        let n = zstd_decoder.read(&mut sink).map_err(|e| {
            ArchiveError::IntegrityViolation(format!(
                "authenticated stream/zstd EOF verification failed: {e}"
            ))
        })?;
        if n == 0 {
            break;
        }
    }
    let mut age_reader = zstd_decoder.finish();
    loop {
        let n = age_reader.read(&mut sink).map_err(|e| {
            ArchiveError::IntegrityViolation(format!(
                "age authenticated stream EOF verification failed: {e}"
            ))
        })?;
        if n == 0 {
            break;
        }
    }

    let manifest = manifest_opt.ok_or_else(|| {
        ArchiveError::IntegrityViolation("archive missing manifest.json".to_string())
    })?;
    if !has_transcript {
        return Err(ArchiveError::IntegrityViolation(
            "archive missing transcript.ndjson".to_string(),
        ));
    }
    if manifest.schema_version != SCHEMA_VERSION {
        return Err(ArchiveError::IntegrityViolation(format!(
            "unsupported manifest schema_version {}",
            manifest.schema_version
        )));
    }
    if manifest.session_id != expected.session_id {
        return Err(ArchiveError::IntegrityViolation(format!(
            "manifest session_id '{}' does not match expected '{}'",
            manifest.session_id, expected.session_id
        )));
    }
    if manifest.content_fingerprint != expected.content_fingerprint {
        return Err(ArchiveError::IntegrityViolation(
            "manifest content_fingerprint mismatch".to_string(),
        ));
    }
    let mut manifest_seen = HashSet::with_capacity(manifest.included_files.len());
    for item in &manifest.included_files {
        if !manifest_seen.insert(item.rel_path.as_str()) {
            return Err(ArchiveError::IntegrityViolation(format!(
                "duplicate rel_path in manifest.included_files: {}",
                item.rel_path
            )));
        }
    }
    if observed_files.len() != manifest.included_files.len() {
        return Err(ArchiveError::IntegrityViolation(format!(
            "archive file count mismatch: observed {}, manifest lists {}",
            observed_files.len(),
            manifest.included_files.len()
        )));
    }
    let mut media_count = 0usize;
    for item in &manifest.included_files {
        let Some((obs_bytes, obs_sha)) = observed_files.get(&item.rel_path) else {
            return Err(ArchiveError::IntegrityViolation(format!(
                "manifest file missing from archive: {}",
                item.rel_path
            )));
        };
        if *obs_bytes != item.bytes || *obs_sha != item.sha256 {
            return Err(ArchiveError::IntegrityViolation(format!(
                "inner file integrity mismatch for {}",
                item.rel_path
            )));
        }
        if item.is_media {
            media_count += 1;
        }
    }

    let verify = VerifyReport {
        session_id: manifest.session_id.clone(),
        content_fingerprint: manifest.content_fingerprint.clone(),
        archive_sha256: outer_sha,
        unpacked_bytes: total_unpacked,
        file_count: manifest.included_files.len(),
        media_count,
    };

    Ok(InPlaceExtractReport { verify, manifest })
}

fn drain_and_hash<R: Read>(reader: &mut R) -> Result<(u64, String), ArchiveError> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 32 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(|e| {
            ArchiveError::IntegrityViolation(format!("stream read error during verify: {e}"))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hex_encode(&hasher.finalize())))
}

fn create_private_subdirs(root: &Path, rel_dir: &str) -> Result<(), ArchiveError> {
    let mut cur = root.to_path_buf();
    for seg in rel_dir.split('/') {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(m) if !m.file_type().is_symlink() && m.file_type().is_dir() => {}
            Ok(_) => {
                return Err(ArchiveError::IntegrityViolation(format!(
                    "non-directory collision at {}",
                    cur.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&cur)?;
                fs::set_permissions(&cur, fs::Permissions::from_mode(0o700))?;
            }
            Err(e) => return Err(ArchiveError::RuntimeIo(e.to_string())),
        }
    }
    Ok(())
}

fn write_extracted_file_exclusive<R: Read>(
    root: &Path,
    rel_path: &str,
    reader: &mut R,
) -> Result<(u64, String), ArchiveError> {
    if let Some((parent_rel, _)) = rel_path.rsplit_once('/') {
        create_private_subdirs(root, parent_rel)?;
    }
    let dst = root.join(rel_path);
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&dst)
        .map_err(|e| {
            ArchiveError::IntegrityViolation(format!(
                "exclusive file create failed for '{rel_path}': {e}"
            ))
        })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 32 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(|e| {
            ArchiveError::IntegrityViolation(format!("stream read failed for '{rel_path}': {e}"))
        })?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    f.sync_all()?;
    Ok((total, hex_encode(&hasher.finalize())))
}

pub struct InPlaceExtractReport {
    pub verify: VerifyReport,
    pub manifest: ArchiveManifest,
}

pub fn extract_archive_files_in_place(
    archive_path: &Path,
    expected: ExpectedArchive<'_>,
    credential: &PassphraseCredential,
    limits: &PackagingConfig,
    staging_extract_dir: &Path,
) -> Result<InPlaceExtractReport, ArchiveError> {
    process_archive_stream(
        archive_path,
        expected,
        credential,
        limits,
        ExtractMode::InPlaceFilesOnly(staging_extract_dir),
    )
}

pub fn verify_archive_and_manifest(
    archive_path: &Path,
    expected: ExpectedArchive<'_>,
    credential: &PassphraseCredential,
    limits: &PackagingConfig,
) -> Result<InPlaceExtractReport, ArchiveError> {
    process_archive_stream(
        archive_path,
        expected,
        credential,
        limits,
        ExtractMode::VerifyOnly,
    )
}

pub fn verify_archive_file(
    archive_path: &Path,
    expected: ExpectedArchive<'_>,
    credential: &PassphraseCredential,
    limits: &PackagingConfig,
) -> Result<VerifyReport, ArchiveError> {
    Ok(verify_archive_and_manifest(archive_path, expected, credential, limits)?.verify)
}

pub fn restore_archive_exclusive(
    archive_path: &Path,
    expected: ExpectedArchive<'_>,
    credential: &PassphraseCredential,
    limits: &PackagingConfig,
    out_dir: &Path,
    forbidden_archive_roots: &[PathBuf],
) -> Result<VerifyReport, ArchiveError> {
    let anchored_out = anchor_to_cwd(out_dir)?;
    check_ancestors_no_symlink(&anchored_out)?;
    let resolved_out = resolve_canonical_with_tail(&anchored_out)?;
    for forbidden_root in forbidden_archive_roots {
        let resolved_root = resolve_canonical_with_tail(forbidden_root)?;
        if resolved_out == resolved_root || resolved_out.starts_with(&resolved_root) {
            return Err(ArchiveError::SafetyRefused(
                "restore --out must not point inside archive_dir or local_archive_dir".to_string(),
            ));
        }
    }
    match fs::symlink_metadata(&anchored_out) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(ArchiveError::SafetyRefused(format!(
                "restore destination already exists (refusing overwrite): {}",
                anchored_out.display()
            )));
        }
        Err(e) => return Err(ArchiveError::RuntimeIo(e.to_string())),
    }

    let parent = parent_dir_or_cwd(&anchored_out)?;
    let tmp_dir = create_exclusive_temp_dir(&parent, ".sa-restore")?;
    let mut guard = TempDirGuard::new(tmp_dir.clone());

    let report = process_archive_stream(
        archive_path,
        expected,
        credential,
        limits,
        ExtractMode::FullExport(&tmp_dir),
    )?
    .verify;
    rename_dir_no_overwrite(&tmp_dir, &anchored_out)?;
    guard.disarm();
    Ok(report)
}
