use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::cloud_drive::build_archive_store;
use crate::config::Config;
use crate::crypto_pack::{
    PassphraseCredential, load_passphrase, restore_archive_exclusive, verify_archive_file,
};
use crate::fs_guard::TempFileGuard;
use crate::model::{
    ArchiveError, ArchiveStore, ExpectedArchive, SearchBackend, StoreHealth, TRUST_LABEL,
    now_epoch_ms,
};

#[derive(Debug, Clone)]
pub struct RestoreOptions {
    pub session_id: String,
    pub passphrase_file: Option<PathBuf>,
    pub out_dir: Option<PathBuf>,
    pub no_re_evict: bool,
    pub verify_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreReport {
    pub trust: String,
    pub session_id: String,
    pub verify_only: bool,
    #[serde(default)]
    pub in_place: bool,
    pub out_dir: Option<String>,
    pub archive_rel_key: String,
    pub archive_sha256: String,
    pub unpacked_bytes: u64,
    pub file_count: usize,
    pub media_count: usize,
    pub re_evicted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub store: Option<StoreHealth>,
    pub checks: Vec<DoctorCheck>,
}

pub fn run_restore_with_deps(
    cfg: &Config,
    opts: &RestoreOptions,
    backend: &dyn SearchBackend,
    store: &dyn ArchiveStore,
    credential: &PassphraseCredential,
) -> Result<RestoreReport, ArchiveError> {
    let detail = backend
        .get_session(&opts.session_id, None, 1)?
        .ok_or_else(|| {
            ArchiveError::SessionNotFound(format!(
                "session '{}' not found in index",
                opts.session_id
            ))
        })?;
    let rec = &detail.record;
    let staging_dir = cfg.staging_dir_path()?;
    let re_evict = cfg.archive_store.re_evict_after_restore
        && !opts.no_re_evict
        && rec.archive_store_kind == "google_drive_stream";

    let (temp_archive, actually_re_evicted) = store.fetch_to_temp(
        &rec.archive_rel_key,
        &rec.archive_sha256,
        &staging_dir,
        re_evict,
    )?;
    let _guard = TempFileGuard::new(temp_archive.clone());

    let expected = ExpectedArchive {
        session_id: &rec.session_id,
        content_fingerprint: &rec.content_fingerprint,
        expected_archive_sha256: &rec.archive_sha256,
        expected_archive_bytes: rec.archive_bytes,
    };

    if opts.verify_only {
        let vrep = verify_archive_file(&temp_archive, expected, credential, &cfg.packaging)?;
        return Ok(RestoreReport {
            trust: TRUST_LABEL.to_string(),
            session_id: rec.session_id.clone(),
            verify_only: true,
            in_place: false,
            out_dir: None,
            archive_rel_key: rec.archive_rel_key.clone(),
            archive_sha256: vrep.archive_sha256,
            unpacked_bytes: vrep.unpacked_bytes,
            file_count: vrep.file_count,
            media_count: vrep.media_count,
            re_evicted: actually_re_evicted,
        });
    }

    let out_dir = match &opts.out_dir {
        Some(p) => p.clone(),
        None => {
            let root = cfg.restore_root_path()?;
            let slug = rec
                .session_id
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect::<String>();
            root.join(format!("{slug}-{}", now_epoch_ms()))
        }
    };

    let forbidden_roots = vec![
        store.archive_dir().to_path_buf(),
        cfg.archive_dir_path()?,
        cfg.local_archive_dir_path()?,
    ];
    let vrep = restore_archive_exclusive(
        &temp_archive,
        expected,
        credential,
        &cfg.packaging,
        &out_dir,
        &forbidden_roots,
    )?;

    Ok(RestoreReport {
        trust: TRUST_LABEL.to_string(),
        session_id: rec.session_id.clone(),
        verify_only: false,
        in_place: false,
        out_dir: Some(out_dir.to_string_lossy().into_owned()),
        archive_rel_key: rec.archive_rel_key.clone(),
        archive_sha256: vrep.archive_sha256,
        unpacked_bytes: vrep.unpacked_bytes,
        file_count: vrep.file_count,
        media_count: vrep.media_count,
        re_evicted: actually_re_evicted,
    })
}

pub fn run_doctor(cfg: &Config) -> Result<DoctorReport, ArchiveError> {
    let mut checks = Vec::new();
    let mut all_ok = true;

    let passphrase_path = cfg.passphrase_file_path()?;
    match load_passphrase(&passphrase_path) {
        Ok(cred) => {
            let detail = if cred.mode_warn {
                format!(
                    "loaded passphrase (credential_id={}); warn: permissions wider than 0600, recommend chmod 600 {}",
                    cred.credential_id,
                    cred.path.display()
                )
            } else {
                format!("loaded passphrase (credential_id={})", cred.credential_id)
            };
            checks.push(DoctorCheck {
                name: "passphrase_file".to_string(),
                ok: true,
                detail,
            });
        }
        Err(e) => {
            all_ok = false;
            checks.push(DoctorCheck {
                name: "passphrase_file".to_string(),
                ok: false,
                detail: e.to_string(),
            });
        }
    }

    let store = build_archive_store(cfg, false, false, None)?;
    let store_health = store.health_check()?;
    checks.push(DoctorCheck {
        name: "archive_store".to_string(),
        ok: store_health.ok,
        detail: store_health.message.clone(),
    });

    match crate::index_sqlite::open_search_backend(cfg) {
        Ok(b) => match b.stats() {
            Ok(st) => checks.push(DoctorCheck {
                name: "search_backend".to_string(),
                ok: true,
                detail: format!(
                    "kind={} sessions={} chunks={}",
                    cfg.search_backend.kind, st.total_sessions, st.total_chunks
                ),
            }),
            Err(e) => {
                all_ok = false;
                checks.push(DoctorCheck {
                    name: "search_backend".to_string(),
                    ok: false,
                    detail: e.to_string(),
                });
            }
        },
        Err(e) => {
            all_ok = false;
            checks.push(DoctorCheck {
                name: "search_backend".to_string(),
                ok: false,
                detail: e.to_string(),
            });
        }
    }

    let orca_db = cfg.orca_db_path()?;
    checks.push(DoctorCheck {
        name: "source_orca_db".to_string(),
        ok: orca_db.is_file(),
        detail: format!("path={} exists={}", orca_db.display(), orca_db.is_file()),
    });

    Ok(DoctorReport {
        ok: all_ok && store_health.ok,
        store: Some(store_health),
        checks,
    })
}
