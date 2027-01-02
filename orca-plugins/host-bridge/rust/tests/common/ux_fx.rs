//! Shared fixtures for `workflow_relay_ux_*` integration tests.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use host_bridge_probe::relay_topology::SnapshotOptions;
use rusqlite::Connection;
use serde_json::{Value, json};

use super::{TempDir, write_0600};

pub const ROOT_UUID: &str = "d55dceb1-b2e8-4292-bb5c-445814036014";
pub const ARCH_UUID: &str = "a5b5865a-afdc-435f-a457-672927eabdab";
pub const PV_UUID: &str = "a0d39365-08be-4b1d-8a8d-efd760d9e11c";
pub const ALYSE_UUID: &str = "d85ae7c4-1f3e-4cce-b22e-f8f84955d146";
pub const DEV_UUID: &str = "11111111-1111-4111-8111-111111111111";
pub const REV_UUID: &str = "22222222-2222-4222-8222-222222222222";
pub const SHIP_UUID: &str = "33333333-3333-4333-8333-333333333333";
pub const INST_1: &str = "54e0055cfc301d58";
pub const T0: u64 = 1_798_800_000_000;

pub struct Fx {
    pub _tmp: TempDir,
    pub orca_data: PathBuf,
    pub orca_bots: PathBuf,
    pub relay_state: PathBuf,
    pub watchdog_state: PathBuf,
    pub staging: PathBuf,
    pub cloud: PathBuf,
}

impl Fx {
    pub fn new(tag: &str) -> Self {
        let tmp = TempDir::new(tag);
        let r = tmp.path();
        let fx = Self {
            orca_data: r.join("orca"),
            orca_bots: r.join("bots"),
            relay_state: r.join("relay-state"),
            watchdog_state: r.join("watchdog-state"),
            staging: r.join("staging"),
            cloud: r.join("cloud"),
            _tmp: tmp,
        };
        for d in [
            &fx.orca_data,
            &fx.orca_bots,
            &fx.relay_state,
            &fx.relay_state.join("relays"),
            &fx.relay_state.join("history"),
            &fx.watchdog_state,
            &fx.staging,
            &fx.cloud,
        ] {
            fs::create_dir_all(d).unwrap();
            fs::set_permissions(d, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fx
    }

    pub fn snap_opts(&self, now_ms: u64, key: &str) -> SnapshotOptions {
        SnapshotOptions {
            selected_key: Some(key.to_string()),
            last_auto_key: None,
            orca_data_dir: self.orca_data.clone(),
            orca_bots_dir: self.orca_bots.clone(),
            relay_state_dir: self.relay_state.clone(),
            watchdog_state_dir: self.watchdog_state.clone(),
            staging_root: self.staging.clone(),
            cloud_root: self.cloud.clone(),
            now_ms,
        }
    }
}

pub fn write_seg(relay_state: &Path, relay_id: &str, inst: &str, val: &Value) {
    write_0600(
        &relay_state
            .join("history")
            .join(format!("{relay_id}__{inst}__0001.json")),
        &serde_json::to_vec(val).unwrap(),
    );
}

pub fn write_relay(relay_state: &Path, relay_id: &str, val: &Value) {
    write_0600(
        &relay_state.join("relays").join(format!("{relay_id}.json")),
        &serde_json::to_vec_pretty(val).unwrap(),
    );
}

pub fn create_journal_db(orca_data: &Path) -> Connection {
    let db = orca_data.join("agent-session-domain.db");
    let _ = fs::remove_file(&db);
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE journal_chat_state (session_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL DEFAULT 'w', epoch TEXT, last_sequence INTEGER NOT NULL DEFAULT 0, derived_turn_item_id TEXT);
         CREATE TABLE journal_items (session_id TEXT NOT NULL, epoch TEXT NOT NULL, item_id TEXT NOT NULL, ordinal INTEGER NOT NULL, revision INTEGER NOT NULL, sequence INTEGER NOT NULL, sequence_index INTEGER NOT NULL, hidden INTEGER NOT NULL DEFAULT 0, subagent_row INTEGER NOT NULL DEFAULT 0, turn_item_id TEXT, kind TEXT, message_role TEXT, lifecycle_state TEXT, turn_id TEXT, payload_json TEXT NOT NULL, output_blob BLOB, PRIMARY KEY(session_id, epoch, item_id));
         CREATE INDEX journal_items_visible_position ON journal_items(session_id, epoch, sequence, sequence_index, ordinal) WHERE hidden = 0;
         CREATE TABLE journal_text_tail (session_id TEXT NOT NULL, epoch TEXT NOT NULL, item_id TEXT NOT NULL, seq INTEGER NOT NULL, text TEXT NOT NULL, PRIMARY KEY(session_id, epoch, item_id, seq)) WITHOUT ROWID;",
    )
    .unwrap();
    conn
}

#[allow(clippy::too_many_arguments)]
pub fn ins_item(
    conn: &Connection,
    sid: &str,
    id: &str,
    seq: i64,
    hidden: i64,
    sub: i64,
    tid: Option<&str>,
    kind: &str,
    role: Option<&str>,
    payload: &Value,
    blob: Option<&[u8]>,
) {
    conn.execute(
        "INSERT INTO journal_items VALUES (?1,'ep1',?2,?3,1,?3,0,?4,?5,?6,?7,?8,'completed',?6,?9,?10)",
        rusqlite::params![
            sid,
            id,
            seq,
            hidden,
            sub,
            tid,
            kind,
            role,
            payload.to_string(),
            blob
        ],
    )
    .unwrap();
}

pub fn zstd_json_diff_blob(diff_text: &str) -> Vec<u8> {
    let json_str = serde_json::to_string(diff_text).unwrap();
    let compressed = zstd::stream::encode_all(json_str.as_bytes(), 3).unwrap();
    let mut out = Vec::with_capacity(1 + compressed.len());
    out.push(0x01);
    out.extend_from_slice(&compressed);
    out
}

#[allow(clippy::too_many_arguments)]
pub fn hist_ev(
    issue: &str,
    inst: &str,
    hop: u32,
    etype: &str,
    role: &str,
    sid: &str,
    ts: u64,
    end: u64,
    reason: Option<&str>,
    subj: &str,
    summary: Vec<&str>,
) -> Value {
    json!({
        "eventKey": format!("{inst}:{hop}:{etype}"),
        "eventType": etype,
        "project": "mochan-skills",
        "issue": issue,
        "relayId": format!("mochan-skills-{issue}"),
        "inst": inst,
        "hop": hop,
        "role": role,
        "sessionId": sid,
        "startedAtMs": ts,
        "endedAtMs": end,
        "sendStartedAtMs": ts,
        "reason": reason,
        "rawReason": reason,
        "outcome": "completed",
        "subject": subj,
        "summary": summary
    })
}
