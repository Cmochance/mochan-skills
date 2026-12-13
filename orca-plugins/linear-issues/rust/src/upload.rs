use crate::{
    auth::sha256_hex,
    graphql::post_graphql,
    model::ProbeErrorCode as Error,
    subprocess::{HttpClient, SubprocessRunner, escape_curl_quoted},
};
use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::PathBuf,
    time::Duration,
};
const BAD: Error = Error::UnsafeHeaderOrPayload;
const MAX_FILE: u64 = 20 * 1024 * 1024;
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileRef {
    pub staged_path: PathBuf,
    pub expected_size_bytes: u64,
    pub expected_sha256: String,
    pub name: String,
}
pub struct Upload<'a> {
    pub file: &'a FileRef,
    pub url: &'a str,
    pub headers: &'a Value,
    pub bytes: &'a [u8],
}
pub fn verified_bytes(file: &FileRef) -> Result<Vec<u8>, Error> {
    let p = &file.staged_path;
    if !(1..=MAX_FILE).contains(&file.expected_size_bytes)
        || file.name.is_empty()
        || file.name.len() > 255
        || file
            .name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
    {
        return Err(BAD);
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let parent = fs::symlink_metadata(p.parent().ok_or(BAD)?).map_err(|_| BAD)?;
        if !parent.is_dir()
            || parent.uid() != crate::cache::current_euid()
            || parent.mode() & 0o077 != 0
        {
            return Err(BAD);
        }
    }
    let f = opts.open(p).map_err(|_| BAD)?;
    let m = f.metadata().map_err(|_| BAD)?;
    #[cfg(unix)]
    if m.uid() != crate::cache::current_euid() || m.mode() & 0o077 != 0 || m.nlink() != 1 {
        return Err(BAD);
    }
    if !m.is_file() || m.len() != file.expected_size_bytes {
        return Err(BAD);
    }
    let mut data = vec![];
    f.take(MAX_FILE + 1)
        .read_to_end(&mut data)
        .map_err(|_| BAD)?;
    if data.len() as u64 != file.expected_size_bytes || sha256_hex(&data) != file.expected_sha256 {
        return Err(BAD);
    }
    Ok(data)
}
fn upload_host(url: &str) -> bool {
    if url.len() > 16384
        || url
            .bytes()
            .any(|b| !b.is_ascii_graphic() || matches!(b, b'@' | b'\\' | b'"' | b'#'))
    {
        return false;
    }
    let Some((authority, _)) = url.strip_prefix("https://").and_then(|s| s.split_once('/')) else {
        return false;
    };
    let h = authority.strip_suffix(":443").unwrap_or(authority);
    h.split('.')
        .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        && (matches!(h, "uploads.linear.app" | "storage.googleapis.com")
            || [
                ".storage.googleapis.com",
                ".r2.cloudflarestorage.com",
                ".amazonaws.com",
            ]
            .iter()
            .any(|suffix| h.ends_with(suffix)))
}
pub fn config(url: &str, headers: &Value) -> Result<String, Error> {
    if !upload_host(url) {
        return Err(BAD);
    }
    let mut config = format!("url = \"{}\"\n", escape_curl_quoted(url));
    let mut seen = std::collections::BTreeSet::new();
    for header in headers.as_array().ok_or(BAD)? {
        let key = header["key"].as_str().ok_or(BAD)?.to_ascii_lowercase();
        let val = header["value"].as_str().ok_or(BAD)?;
        if !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || !seen.insert(key.clone())
            || val.len() > 8192
            || val.chars().any(char::is_control)
            || !(matches!(
                key.as_str(),
                "content-type" | "content-disposition" | "cache-control"
            ) || ["x-goog-", "x-amz-", "x-ms-"]
                .iter()
                .any(|prefix| key.starts_with(prefix)))
        {
            return Err(BAD);
        }
        config.push_str(&format!(
            "header = \"{}: {}\"\n",
            key,
            escape_curl_quoted(val)
        ));
    }
    if !seen.contains("content-type") {
        config.push_str("header = \"Content-Type: application/octet-stream\"\n")
    }
    if !seen.contains("cache-control") {
        config.push_str("header = \"Cache-Control: public, max-age=31536000\"\n")
    }
    Ok(config)
}
// Never place the signed URL in argv or reopen the original user-selected path.
// The checked payload is streamed over stdin; curl gets a private, single-use config.
pub fn put(runner: &dyn SubprocessRunner, req: &Upload<'_>) -> Result<(), Error> {
    let cfg = config(req.url, req.headers)?;
    if req.bytes.len() as u64 != req.file.expected_size_bytes
        || sha256_hex(req.bytes) != req.file.expected_sha256
    {
        return Err(BAD);
    }
    let path = req.file.staged_path.with_extension("upload");
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    let mut f = opts.open(&path).map_err(|_| BAD)?;
    let result = (|| {
        f.write_all(cfg.as_bytes()).map_err(|_| BAD)?;
        drop(f);
        let out = runner.run(
            "curl",
            &[
                "-q",
                "--proto",
                "=https",
                "--globoff",
                "--silent",
                "--max-time",
                "18",
                "--max-redirs",
                "0",
                "--upload-file",
                "-",
                "--config",
                path.to_str().ok_or(BAD)?,
                "--output",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
                "--write-out",
                "%{http_code}",
            ],
            &[],
            Some(req.bytes),
            Duration::from_secs(19),
        )?;
        let code = std::str::from_utf8(&out.stdout)
            .ok()
            .and_then(|s| s.parse::<u16>().ok());
        match code {
            Some(200..=299) if out.status_code == Some(0) => Ok(()),
            Some(300..=399) => Err(Error::RedirectRefused),
            _ => Err(Error::HttpStatusFailure),
        }
    })();
    let _ = fs::remove_file(&path);
    result
}
pub fn create_file(
    http: &dyn HttpClient,
    key: &str,
    file: &FileRef,
    id: &str,
) -> Result<(), Error> {
    let bytes = verified_bytes(file)?;
    let data = post_graphql(
        http,
        key,
        "mutation Upload($size:Int!,$name:String!){fileUpload(size:$size,filename:$name,contentType:\"application/octet-stream\"){success uploadFile{uploadUrl assetUrl headers{key value}}}}",
        json!({"size":file.expected_size_bytes,"name":file.name}),
        Duration::from_secs(8),
    )?;
    let v = &data["fileUpload"]["uploadFile"];
    let url = v["uploadUrl"].as_str().ok_or(BAD)?;
    let asset = v["assetUrl"].as_str().ok_or(BAD)?;
    if data["fileUpload"]["success"] != true || !upload_host(asset) {
        return Err(BAD);
    }
    config(url, &v["headers"])?;
    http.put_upload_file(&Upload {
        file,
        url,
        headers: &v["headers"],
        bytes: &bytes,
    })?;
    let attached = post_graphql(
        http,
        key,
        "mutation AttachFile($input:AttachmentCreateInput!){attachmentCreate(input:$input){success}}",
        json!({"input":{"issueId":id,"url":asset,"title":file.name}}),
        Duration::from_secs(8),
    )?;
    if attached["attachmentCreate"]["success"] == true {
        Ok(())
    } else {
        Err(Error::WriteUnconfirmed)
    }
}
