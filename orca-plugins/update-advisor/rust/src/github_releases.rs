use crate::{
    model::*,
    subprocess::{Request, Transport},
};
use serde_json::Value;
pub const MAX_RELEASES_IN_RANGE: usize = 25;
const LATEST: &str = "https://github.com/stablyai/orca/releases/latest/download/latest-mac.yml";
pub struct Range {
    pub remote: String,
    pub releases: Vec<Release>,
    pub partial: bool,
}
fn page(io: &dyn Transport, n: u8, prev: Option<&Page>) -> Res<Page> {
    let url = format!("https://api.github.com/repos/stablyai/orca/releases?per_page=20&page={n}");
    let mut res = io.request(&Request::get(
        &url,
        prev.and_then(|p| p.etag.clone()),
        false,
    ))?;
    if res.status == 304 {
        if let Some(p) = prev.filter(|p| !p.releases.is_empty()) {
            return Ok(p.clone());
        }
        res = io.request(&Request::get(&url, None, false))?;
    }
    if res.status != 200 {
        return Err("github_unavailable");
    }
    let raw: Vec<Value> = serde_json::from_str(&res.body).map_err(|_| "github_invalid")?;
    let releases = raw
        .iter()
        .take(20)
        .filter_map(|r| {
            if r["draft"] == true || r["prerelease"] == true {
                return None;
            }
            let version = normalize(r["tag_name"].as_str()?)?;
            let body = r["body"]
                .as_str()
                .unwrap_or("")
                .trim()
                .chars()
                .take(12000)
                .collect();
            Some(Release { version, body })
        })
        .collect();
    Ok(Page {
        etag: res.etag,
        releases,
        at_end: raw.len() < 20,
    })
}
pub fn fetch(
    io: &dyn Transport,
    local: &str,
    hint: Option<&str>,
    cache: &mut GithubCache,
    offline: bool,
) -> Res<Range> {
    let latest = if offline {
        None
    } else {
        io.request(&Request::get(LATEST, None, true))
            .ok()
            .filter(|r| r.status == 200)
            .and_then(|r| {
                r.body.lines().find_map(|line| {
                    normalize(
                        line.strip_prefix("version:")?
                            .trim()
                            .trim_matches(['"', '\'']),
                    )
                })
            })
    };
    let mut remote = latest
        .as_deref()
        .into_iter()
        .chain(hint)
        .max_by_key(|x| ver(x))
        .map(str::to_owned);
    let mut found = Vec::new();
    let mut partial = false;
    for n in 1..=2 {
        let k = n.to_string();
        let p = if offline {
            cache.pages.get(&k).cloned().ok_or("no_cache")
        } else {
            page(io, n, cache.pages.get(&k))
        };
        let p = match p {
            Ok(p) => p,
            Err(e) if n == 1 => {
                return Err(if matches!(e, "no_cache" | "github_invalid") {
                    e
                } else {
                    "releases_unavailable"
                });
            }
            Err(_) => {
                partial = true;
                break;
            }
        };
        cache.pages.insert(k, p.clone());
        if n == 1 && remote.is_none() {
            remote = p
                .releases
                .iter()
                .max_by_key(|r| ver(&r.version))
                .map(|r| r.version.clone())
        }
        let end = remote.as_deref().ok_or("releases_unavailable")?;
        let mut crossed = p.at_end;
        for r in p.releases {
            if !newer(&r.version, local) {
                crossed = true;
                continue;
            }
            if newer(&r.version, end) {
                continue;
            }
            if r.body.trim().is_empty() {
                partial = true;
                continue;
            }
            found.push(r)
        }
        if crossed {
            break;
        }
        if n == 2 {
            partial = true
        }
    }
    let remote = remote.ok_or("releases_unavailable")?;
    found.sort_by_key(|r| std::cmp::Reverse(ver(&r.version)));
    found.dedup_by(|a, b| a.version == b.version);
    if newer(&remote, local) && found.is_empty() {
        return Err("zero_release_body");
    }
    if found.len() > MAX_RELEASES_IN_RANGE || found.first().is_some_and(|r| r.version != remote) {
        partial = true
    }
    found.truncate(MAX_RELEASES_IN_RANGE);
    Ok(Range {
        remote,
        releases: found,
        partial,
    })
}
pub fn prs(body: &str) -> Vec<u64> {
    body.split('#')
        .skip(1)
        .filter_map(|s| {
            s.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse::<u64>()
                .ok()
        })
        .filter(|n| *n > 0)
        .take(128)
        .collect()
}
