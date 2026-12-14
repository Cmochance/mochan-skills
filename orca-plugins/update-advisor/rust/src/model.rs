use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};
pub type Error = &'static str;
pub type Res<T> = Result<T, Error>;
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Options {
    pub state_dir: PathBuf,
    pub local_build_path: PathBuf,
    pub info_plist_path: PathBuf,
    pub pending_path: PathBuf,
    pub profiles_dir: PathBuf,
    pub profile_db_path: PathBuf,
    pub temp_dir: PathBuf,
    pub analysis_backend: String,
    pub custom_api_base_url: String,
    pub approved_api_origin: String,
    pub custom_model: String,
    pub advisor_key: Option<String>,
    pub decision_key: Option<String>,
    pub manual_retry: bool,
    pub sync_policy: bool,
    pub side: String,
    pub slug: String,
    pub label: String,
}
impl Options {
    pub fn backend(&self) -> &str {
        if self.analysis_backend.is_empty() {
            "auto"
        } else {
            &self.analysis_backend
        }
    }
    pub fn offline(&self) -> bool {
        self.backend() == "offline_only"
    }
    pub fn has_decision(&self) -> bool {
        !self.offline() && self.decision_key.as_deref().is_some_and(valid_key)
    }
}
pub fn valid_key(s: &str) -> bool {
    (1..=512).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_graphic() && !matches!(c, b'"' | b'\\'))
}
pub fn ver(v: &str) -> Option<[u32; 3]> {
    let v = v.trim().strip_prefix(['v', 'V']).unwrap_or(v.trim());
    let mut parts = v.split('.');
    let mut nums = [0; 3];
    for p in &mut nums {
        let x = parts.next()?;
        if !x.bytes().all(|b| b.is_ascii_digit()) || x.len() > 1 && x.starts_with('0') {
            return None;
        }
        *p = x.parse().ok()?;
    }
    parts.next().is_none().then_some(nums)
}
pub fn normalize(v: &str) -> Option<String> {
    let [a, b, c] = ver(v)?;
    Some(format!("{a}.{b}.{c}"))
}
pub fn newer(a: &str, b: &str) -> bool {
    ver(a) > ver(b)
}
pub fn hash(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100000001b3)
    })
}
pub fn clean(s: &str, max: usize) -> String {
    let s = s.trim();
    if [
        "/Users/",
        "/home/",
        "file://",
        "@",
        "\\Users\\",
        "AIza",
        "Bearer ",
        "sk-",
    ]
    .iter()
    .any(|p| s.contains(p))
    {
        return String::new();
    }
    s.chars()
        .filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .take(max)
        .collect()
}
pub fn slug_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        && !s.starts_with("sk-")
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SignalTuple {
    pub pending_version: Option<String>,
    pub pending_mtime_ms: Option<i64>,
    pub ui_update_check_at_ms: Option<i64>,
    pub ui_dismissed_version: Option<String>,
}
impl SignalTuple {
    pub fn normalize(&mut self, local: &str) {
        for v in [&mut self.pending_version, &mut self.ui_dismissed_version] {
            *v = v.as_deref().and_then(normalize).filter(|n| newer(n, local))
        }
        if self.pending_version.is_none() {
            self.pending_mtime_ms = None
        }
    }
    pub fn hint(&self) -> Option<&str> {
        [
            self.pending_version.as_deref(),
            self.ui_dismissed_version.as_deref(),
        ]
        .into_iter()
        .flatten()
        .max_by_key(|v| ver(v))
    }
    pub fn advanced(&self, old: &Self) -> bool {
        self.ui_update_check_at_ms > old.ui_update_check_at_ms
            || self.pending_mtime_ms > old.pending_mtime_ms
            || self.pending_version.as_deref().and_then(ver)
                > old.pending_version.as_deref().and_then(ver)
            || self.ui_dismissed_version.as_deref().and_then(ver)
                > old.ui_dismissed_version.as_deref().and_then(ver)
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Profile {
    pub uses_bots: bool,
    pub orchestration: bool,
    pub browser: bool,
    pub worktrees: bool,
    pub usage: bool,
    pub mcp: bool,
    pub terminal: bool,
}
#[derive(Default)]
pub struct Signals {
    pub sample: SignalTuple,
    pub profile: Profile,
}
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Rule {
    pub slug: String,
    pub label: String,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Preferences {
    pub effective_tags: Vec<Rule>,
    pub skip_tags: Vec<Rule>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Tag {
    pub slug: String,
    pub label: String,
    pub summary: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub versions: Vec<String>,
    pub prs: Vec<u64>,
    pub matched: String,
    pub match_source: String,
    pub probability: Option<f64>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SemanticMatchBundle {
    pub semantic_binding_key: u64,
    pub pref_generation: u64,
    pub matches: BTreeMap<String, (String, f64)>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Push {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub critical_versions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub release_digests: Vec<ReleaseDigest>,
    pub local_version: String,
    pub remote_version: String,
    pub coverage_status: String,
    pub source: String,
    pub signal: String,
    pub versions: Vec<String>,
    pub model_score: u8,
    pub has_critical_fix: bool,
    pub summary: String,
    pub suggested_tags: Vec<Tag>,
    pub effective_tag_bonus: u16,
    pub skip_tag_penalty: u16,
    pub final_score: u8,
    pub verdict: String,
    pub tag_match_engine: String,
    pub semantic_matches: Option<SemanticMatchBundle>,
}
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ReleaseDigest {
    pub version: String,
    pub model_score: u8,
    pub has_critical_fix: bool,
    pub summary: String,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Release {
    pub version: String,
    pub body: String,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Page {
    pub etag: Option<String>,
    pub releases: Vec<Release>,
    pub at_end: bool,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct GithubCache {
    pub pages: BTreeMap<String, Page>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PersistedStateV1 {
    pub schema_version: u8,
    pub local_version: String,
    pub active_push: Option<Push>,
    pub last_resolved_push: Option<Push>,
    pub processed_cursor: SignalTuple,
    pub last_attempted_sample: Option<SignalTuple>,
    pub retry_pending: bool,
    pub push_generation: u64,
    pub pref_generation: u64,
    pub push_count: u64,
    pub tag_preferences: Preferences,
    pub github_cache: GithubCache,
    pub backend: String,
    pub has_decision_api_key: bool,
    pub policy_generation: u64,
}
impl PersistedStateV1 {
    pub fn enabled(&self) -> bool {
        self.has_decision_api_key && self.backend != "offline_only"
    }
    pub fn resolve(&mut self, local: &str) {
        self.local_version = local.into();
        if self
            .active_push
            .as_ref()
            .is_some_and(|p| !newer(&p.remote_version, local))
        {
            self.last_resolved_push = self.active_push.take();
        }
    }
}
