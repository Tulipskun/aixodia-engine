//! The same six operations, spoken to S3-compatible storage.
//!
//! A bucket here is a plain object store: put an object at a key, ask whether a
//! key exists, list a prefix, read an object back, delete it. Nothing about the
//! layout changes — [`Config::object_key`] and friends still decide where an
//! object lives — so a tree written to a Hugging Face bucket and a tree written
//! to R2 have the same shape, differ only in bytes, and both restore through
//! the same [`crate::ops`] code.
//!
//! The protocol is AWS SigV4 with a header signature. It is written here rather
//! than pulled from an SDK because it is two hundred lines of HMAC over strings
//! that this file already has to build, and because the whole crate's dependency
//! list is three crates deep for the same reason. `hmac`, `sha2` and `hex` were
//! already in the workspace.
//!
//! What is deliberately not implemented: multipart upload, virtual-host
//! addressing, and presigned URLs. An object here is one `PUT` (S3 allows 5 GiB
//! in a single request), path-style requests are what MinIO, R2 and B2 all
//! accept, and nothing is handed to a third party to fetch.

use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use hmac::{Hmac, Mac};
use http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST, RANGE};
use sha2::{Digest, Sha256};

use crate::hub::FileItem;
use crate::{
    Config, Downloader, Error, Result, CONNECT_TIMEOUT_SECS, DOWNLOAD_TIMEOUT_MAX,
    DOWNLOAD_TIMEOUT_SECS,
};

/// What an object is stored as when nothing better is known. MinIO, R2 and B2
/// all serve `binary/octet-stream` and none of them care.
const DEFAULT_TYPE: &str = "binary/octet-stream";

/// Keys per `HEAD` before the answer is returned. Each one is its own request —
/// S3 has no batch existence call — so the batch exists to bound memory and to
/// keep one refusal from failing a whole run, not to save round trips.
const HEAD_BATCH: usize = 64;

/// The S3 API, bound to one bucket, one prefix and one key pair.
pub struct S3 {
    bucket: String,
    prefix: String,
    endpoint: String,
    region: String,
    access: String,
    secret: String,
    client: reqwest::blocking::Client,
    window: u64,
}

impl S3 {
    pub fn new(cfg: &Config) -> Result<Self> {
        cfg.validate()?;
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
            .timeout(Duration::from_secs(
                cfg.timeout_secs.max(DOWNLOAD_TIMEOUT_SECS),
            ))
            .build()?;
        Ok(Self {
            bucket: cfg.bucket.clone(),
            prefix: cfg.prefix.clone(),
            endpoint: cfg.endpoint.trim_end_matches('/').to_string(),
            region: if cfg.region.trim().is_empty() {
                "auto".to_string()
            } else {
                cfg.region.trim().to_string()
            },
            access: cfg.access_key.trim().to_string(),
            secret: cfg.secret_key.trim().to_string(),
            client,
            window: cfg
                .timeout_secs
                .clamp(DOWNLOAD_TIMEOUT_SECS, DOWNLOAD_TIMEOUT_MAX),
        })
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    pub fn manifests_prefix(&self) -> String {
        format!("{}/manifests/", self.prefix)
    }

    pub fn manifest_key(&self, name: &str) -> String {
        format!("{}/manifests/{}.json", self.prefix, name)
    }

    pub fn latest_key(&self) -> String {
        format!("{}/latest.json", self.prefix)
    }

    /// One object, or `None` when the bucket says it is not there.
    pub fn get_bytes(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let response = self.send(Method::Get, key, &[], Vec::new())?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let status = response.status();
        if !status.is_success() {
            let body: String = response
                .text()
                .unwrap_or_default()
                .chars()
                .take(300)
                .collect();
            return Err(Error::Hub {
                operation: "read".into(),
                key: key.to_string(),
                status: status.as_u16(),
                body,
            });
        }
        self.read_body(response, key, "read")
    }

    /// Which of `keys` the bucket already holds: a `HEAD` each, answered yes or
    /// no. A refusal that is not "missing" fails the run, because a key that
    /// could not be checked is a key that would be uploaded twice or, worse,
    /// assumed present when it is not.
    pub fn existing_keys(&self, keys: &[String]) -> Result<Vec<String>> {
        let mut held = Vec::new();
        for batch in keys.chunks(HEAD_BATCH) {
            for key in batch {
                let response = self.send(Method::Head, key, &[], Vec::new())?;
                let status = response.status();
                if status == reqwest::StatusCode::NOT_FOUND {
                    continue;
                }
                if !status.is_success() {
                    return Err(Error::Hub {
                        operation: "head".into(),
                        key: key.clone(),
                        status: status.as_u16(),
                        body: String::new(),
                    });
                }
                held.push(key.clone());
            }
        }
        Ok(held)
    }

    /// Every object under `prefix`, across pages.
    pub fn list_files(&self, prefix: &str) -> Result<Vec<FileItem>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut query: Vec<(String, String)> = vec![
                ("list-type".into(), "2".into()),
                ("prefix".into(), prefix.to_string()),
                ("max-keys".into(), "1000".into()),
            ];
            if let Some(token) = &token {
                query.push(("continuation-token".into(), token.clone()));
            }
            let response = self.send(Method::Get, "", &query, Vec::new())?;
            let status = response.status();
            if !status.is_success() {
                let body: String = response
                    .text()
                    .unwrap_or_default()
                    .chars()
                    .take(300)
                    .collect();
                return Err(Error::Hub {
                    operation: "list".into(),
                    key: prefix.to_string(),
                    status: status.as_u16(),
                    body,
                });
            }
            let body = response.text().map_err(Error::Http)?;
            out.extend(parse_listing(&body));
            match xml_text(&body, "NextContinuationToken") {
                Some(next) => token = Some(next),
                None => break,
            }
        }
        Ok(out)
    }

    /// Deletes without asking whether the key was there: a delete of a missing
    /// object is a success in S3, and a 404 on the way out is the same answer.
    pub fn delete_keys(&self, keys: &[String]) -> Result<()> {
        for key in keys {
            let response = self.send(Method::Delete, key, &[], Vec::new())?;
            let status = response.status();
            if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
                continue;
            }
            return Err(Error::Hub {
                operation: "delete".into(),
                key: key.clone(),
                status: status.as_u16(),
                body: response
                    .text()
                    .unwrap_or_default()
                    .chars()
                    .take(300)
                    .collect(),
            });
        }
        Ok(())
    }

    /// Uploads one file to one key. The payload hash is the job's own sha256
    /// when the scan already computed it, so a large object is read once.
    pub fn put_file(
        &self,
        key: &str,
        path: &Path,
        sha256: &str,
        content_type: &str,
    ) -> Result<u64> {
        let file = std::fs::File::open(path).map_err(|source| Error::Io {
            path: path.display().to_string(),
            source,
        })?;
        let size = file
            .metadata()
            .map_err(|source| Error::Io {
                path: path.display().to_string(),
                source,
            })?
            .len();
        let call = Call {
            method: Method::Put,
            key,
            query: &[],
            payload_sha256: sha256,
            content_type,
            length: size,
        };
        let response = self.send_with(&call, |request| {
            request.body(reqwest::blocking::Body::new(file))
        })?;
        let status = response.status();
        self.check(status, response, "upload", key)?;
        Ok(size)
    }

    /// A worker's own connection pool for ranged reads, like [`crate::Resolver`]
    /// is for the hub.
    pub fn downloader(&self) -> Result<Box<dyn Downloader>> {
        Ok(Box::new(S3Downloader {
            bucket: self.bucket.clone(),
            endpoint: self.endpoint.clone(),
            region: self.region.clone(),
            access: self.access.clone(),
            secret: self.secret.clone(),
            window: self.window,
            client: reqwest::blocking::Client::builder()
                .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
                .build()?,
        }))
    }

    // --- the wire ---------------------------------------------------------

    fn send(
        &self,
        method: Method,
        key: &str,
        query: &[(String, String)],
        body: Vec<u8>,
    ) -> Result<reqwest::blocking::Response> {
        let digest = hex::encode(Sha256::digest(&body));
        let call = Call {
            method,
            key,
            query,
            payload_sha256: &digest,
            content_type: DEFAULT_TYPE,
            length: body.len() as u64,
        };
        self.send_with(&call, |request| request.body(body))
    }

    fn send_with<F>(&self, call: &Call<'_>, body: F) -> Result<reqwest::blocking::Response>
    where
        F: FnOnce(reqwest::blocking::RequestBuilder) -> reqwest::blocking::RequestBuilder,
    {
        let Call {
            method,
            key,
            query,
            payload_sha256,
            content_type,
            length,
        } = *call;
        let path = if key.is_empty() {
            format!("/{}", path_encode(&self.bucket))
        } else {
            format!("/{}/{}", path_encode(&self.bucket), path_encode(key))
        };
        let url = format!(
            "{}{}{}",
            self.endpoint,
            path,
            canonical_query(query)
                .map(|q| format!("?{q}"))
                .unwrap_or_default()
        );
        let host = url::host(&self.endpoint);
        let now = httpdate_now();
        let signed = sign(&Signing {
            method: method.as_str(),
            path: &path,
            query: &canonical_query(query).unwrap_or_default(),
            host: &host,
            payload: payload_sha256,
            at: &now,
            region: &self.region,
            access: &self.access,
            secret: &self.secret,
            extra: &[],
        });
        let request = self
            .client
            .request(method.reqwest(), &url)
            .header(HOST, &host)
            .header("x-amz-date", &signed.date)
            .header("x-amz-content-sha256", payload_sha256)
            .header(AUTHORIZATION, &signed.authorization)
            .header(CONTENT_TYPE, content_type)
            .header(CONTENT_LENGTH, length.to_string())
            .timeout(Duration::from_secs(crate::hub::object_timeout_secs(
                length,
                self.window,
            )));
        body(request).send().map_err(Error::Http)
    }

    fn check(
        &self,
        status: reqwest::StatusCode,
        response: reqwest::blocking::Response,
        operation: &str,
        key: &str,
    ) -> Result<()> {
        if status.is_success() {
            return Ok(());
        }
        let body: String = response
            .text()
            .unwrap_or_default()
            .chars()
            .take(300)
            .collect();
        Err(Error::Hub {
            operation: operation.into(),
            key: key.to_string(),
            status: status.as_u16(),
            body,
        })
    }

    fn read_body(
        &self,
        response: reqwest::blocking::Response,
        key: &str,
        operation: &str,
    ) -> Result<Option<Vec<u8>>> {
        match response.bytes() {
            Ok(bytes) => Ok(Some(bytes.to_vec())),
            Err(err) => Err(Error::Api {
                operation: operation.into(),
                message: format!("{key}: {err}"),
            }),
        }
    }
}

/// A ranged reader: one per restore worker, its own connection pool.
pub struct S3Downloader {
    bucket: String,
    endpoint: String,
    region: String,
    access: String,
    secret: String,
    window: u64,
    client: reqwest::blocking::Client,
}

impl Downloader for S3Downloader {
    fn download_piece(
        &self,
        key: &str,
        range: Option<(u64, u64)>,
        want_bytes: u64,
        path: &Path,
    ) -> Result<u64> {
        let mut response = self.signed_get(key, range, want_bytes)?;
        let offset = range.map_or(0, |(first, _)| first);
        write_body(&mut response, key, path, offset)
    }
}

impl S3Downloader {
    /// Signs and sends the GET, and turns a refusal into the error the restore
    /// reports. A range the bucket ignored is refused here rather than written
    /// over the wrong bytes.
    fn signed_get(
        &self,
        key: &str,
        range: Option<(u64, u64)>,
        want_bytes: u64,
    ) -> Result<reqwest::blocking::Response> {
        let object = format!("/{}/{}", path_encode(&self.bucket), path_encode(key));
        let host = url::host(&self.endpoint);
        let now = httpdate_now();
        let range_header = range
            .map(|(first, last)| format!("bytes={first}-{last}"))
            .unwrap_or_default();
        let extra: Vec<(&str, &str)> = if range.is_some() {
            vec![("range", range_header.as_str())]
        } else {
            Vec::new()
        };
        let empty = hex::encode(Sha256::digest([]));
        let signed = sign(&Signing {
            method: "GET",
            path: &object,
            query: "",
            host: &host,
            payload: &empty,
            at: &now,
            region: &self.region,
            access: &self.access,
            secret: &self.secret,
            extra: &extra,
        });
        let url = format!("{}{}", self.endpoint, object);
        let mut request = self
            .client
            .get(&url)
            .header(HOST, &host)
            .header("x-amz-date", &signed.date)
            .header("x-amz-content-sha256", &empty)
            .header(AUTHORIZATION, &signed.authorization)
            .header("accept-encoding", "identity")
            .timeout(Duration::from_secs(crate::hub::object_timeout_secs(
                want_bytes,
                self.window,
            )));
        if let Some((first, last)) = range {
            request = request.header(RANGE, format!("bytes={first}-{last}"));
        }
        let response = request.send()?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(Error::Hub {
                operation: "download".into(),
                key: key.to_string(),
                status: 404,
                body: "the object is not in the bucket".into(),
            });
        }
        if !status.is_success() {
            let body: String = response
                .text()
                .unwrap_or_default()
                .chars()
                .take(300)
                .collect();
            return Err(Error::Hub {
                operation: "download".into(),
                key: key.to_string(),
                status: status.as_u16(),
                body,
            });
        }
        let offset = range.map_or(0, |(first, _)| first);
        if offset > 0 && status != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(Error::Api {
                operation: "download".into(),
                message: format!("{key}: the bucket ignored a range request at byte {offset}"),
            });
        }
        Ok(response)
    }
}

/// Copies the response body into `path` at `offset`, and reports how many bytes
/// arrived.
///
/// The file is opened without `truncate`: a range lands at its own offset in a
/// sibling that several workers are filling at once.
fn write_body(
    response: &mut reqwest::blocking::Response,
    key: &str,
    path: &Path,
    offset: u64,
) -> Result<u64> {
    let io_error = |source: std::io::Error| Error::Io {
        path: path.display().to_string(),
        source,
    };
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(io_error)?;
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(offset))
        .map_err(io_error)?;
    let mut written = 0u64;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = match response.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) => return Err(io_error(err)),
        };
        file.write_all(&buffer[..read]).map_err(io_error)?;
        written += read as u64;
    }
    let _ = key;
    Ok(written)
}

#[derive(Clone, Copy)]
enum Method {
    Get,
    Head,
    Put,
    Delete,
}

impl Method {
    fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Head => "HEAD",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
        }
    }

    fn reqwest(self) -> reqwest::Method {
        match self {
            Method::Get => reqwest::Method::GET,
            Method::Head => reqwest::Method::HEAD,
            Method::Put => reqwest::Method::PUT,
            Method::Delete => reqwest::Method::DELETE,
        }
    }
}

/// Everything SigV4 needs about one request.
/// One request to the bucket: what it is, where it goes and what it carries.
struct Call<'a> {
    method: Method,
    key: &'a str,
    query: &'a [(String, String)],
    payload_sha256: &'a str,
    content_type: &'a str,
    length: u64,
}

struct Signing<'a> {
    method: &'a str,
    path: &'a str,
    query: &'a str,
    host: &'a str,
    payload: &'a str,
    at: &'a str,
    region: &'a str,
    access: &'a str,
    secret: &'a str,
    /// Headers beyond `host`, `x-amz-content-sha256` and `x-amz-date`, already
    /// lowercased. Sorted here, because the canonical request is.
    extra: &'a [(&'a str, &'a str)],
}

struct Signed {
    date: String,
    authorization: String,
}

/// The header signature. The canonical request is built exactly as S3 reads it
/// back — method, the encoded path, the sorted query, four headers and the
/// payload hash — and the string that is signed names the date and the scope so
/// a key pair can be revoked per region if it has to be.
fn sign(s: &Signing<'_>) -> Signed {
    let short = &s.at[..8];
    let scope = format!("{short}/{}/s3/aws4_request", s.region);
    let mut named: Vec<(String, String)> = vec![
        ("host".into(), s.host.to_string()),
        ("x-amz-content-sha256".into(), s.payload.to_string()),
        ("x-amz-date".into(), s.at.to_string()),
    ];
    named.extend(
        s.extra
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
    );
    named.sort();
    let headers = named
        .iter()
        .map(|(name, value)| format!("{name}:{value}\n"))
        .collect::<String>();
    let signed_headers = named
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        s.method, s.path, s.query, headers, signed_headers, s.payload
    );
    let request_hash = hex::encode(Sha256::digest(canonical.as_bytes()));
    let to_sign = format!("AWS4-HMAC-SHA256\n{}\n{}\n{}", s.at, scope, request_hash);
    let key = signing_key(s.secret, short, s.region);
    let signature = hex::encode(hmac(&key, to_sign.as_bytes()));
    Signed {
        date: s.at.to_string(),
        authorization: format!(
            "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}",
            s.access, scope, signed_headers, signature
        ),
    }
}

fn signing_key(secret: &str, date: &str, region: &str) -> Vec<u8> {
    let date = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let region = hmac(&date, region.as_bytes());
    let service = hmac(&region, b"s3");
    hmac(&service, b"aws4_request")
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("hmac accepts any key");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// `20130524T000000Z`, the form SigV4 names a moment in.
fn httpdate_now() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

/// The query string in the one order S3 will sign it: sorted by name, and
/// encoded the same way both times.
fn canonical_query(query: &[(String, String)]) -> Option<String> {
    if query.is_empty() {
        return None;
    }
    let mut pairs: Vec<(String, String)> = query
        .iter()
        .map(|(key, value)| (uri_encode(key), uri_encode(value)))
        .collect();
    pairs.sort();
    Some(
        pairs
            .into_iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("&"),
    )
}

/// Percent-encodes everything but the unreserved set, keeping `/` because a key
/// is a path.
fn path_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn uri_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The host a signed request names: the endpoint without its scheme.
mod url {
    pub fn host(endpoint: &str) -> String {
        let rest = endpoint
            .strip_prefix("https://")
            .or_else(|| endpoint.strip_prefix("http://"))
            .unwrap_or(endpoint);
        rest.split('/').next().unwrap_or(rest).to_string()
    }
}

/// `<Key>` and `<Size>` from a `ListObjectsV2` page.
///
/// The body is the only XML this crate reads, and it is a shape S3 fixes: every
/// object is one `<Contents>` block with at most those two elements in it. A
/// full parser would be a dependency for four tags.
fn parse_listing(body: &str) -> Vec<FileItem> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find("<Contents>") {
        let after = &rest[start + "<Contents>".len()..];
        let Some(end) = after.find("</Contents>") else {
            break;
        };
        let block = &after[..end];
        if let Some(key) = xml_text(block, "Key") {
            let size = xml_text(block, "Size")
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
            out.push(FileItem {
                path: key,
                size,
                // S3 stores bytes, not Merkle hashes; nothing reads this field
                // outside the hub's own registration step.
                xet_hash: None,
            });
        }
        rest = &after[end + "</Contents>".len()..];
    }
    out
}

fn xml_text(body: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = body.find(&open)? + open.len();
    let end = body[start..].find(&close)? + start;
    Some(unescape(&body[start..end]))
}

fn unescape(value: &str) -> String {
    value
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

impl crate::Bucket for S3 {
    fn bucket(&self) -> &str {
        S3::bucket(self)
    }

    fn manifests_prefix(&self) -> String {
        S3::manifests_prefix(self)
    }

    fn manifest_key(&self, name: &str) -> String {
        S3::manifest_key(self, name)
    }

    fn latest_key(&self) -> String {
        S3::latest_key(self)
    }

    fn list_files(&self, prefix: &str) -> Result<Vec<FileItem>> {
        S3::list_files(self, prefix)
    }

    fn existing_keys(&self, keys: &[String]) -> Result<Vec<String>> {
        S3::existing_keys(self, keys)
    }

    fn get_bytes(&self, key: &str) -> Result<Option<Vec<u8>>> {
        S3::get_bytes(self, key)
    }

    fn delete_keys(&self, keys: &[String]) -> Result<()> {
        S3::delete_keys(self, keys)
    }

    fn downloader(&self) -> Result<Box<dyn Downloader>> {
        S3::downloader(self)
    }

    /// One `PUT` per object, at the key the manifest will name.
    ///
    /// The upload runs on the caller's thread: this crate is blocking by
    /// design, and a restore or backup already lives on a worker of its own.
    /// Progress is reported per object, because a shard is the unit that can
    /// fail and the unit whose bytes are counted.
    fn upload(
        &self,
        cfg: &Config,
        jobs: Vec<crate::xet::Job>,
        reporter: &crate::Reporter,
    ) -> Result<u64> {
        let mut moved = 0u64;
        let total = jobs.len();
        for (index, job) in jobs.iter().enumerate() {
            let (path, temp) = match &job.source {
                crate::xet::Source::File(path) => (path.clone(), None),
                crate::xet::Source::Bytes(bytes) => {
                    let path = std::env::temp_dir()
                        .join(format!("aixodia-s3-{}-{index}", std::process::id()));
                    std::fs::write(&path, bytes).map_err(|source| Error::Io {
                        path: path.display().to_string(),
                        source,
                    })?;
                    let owned = path.clone();
                    (path, Some(owned))
                }
            };
            let sha = match &job.sha256 {
                Some(sha) => sha.clone(),
                None => {
                    let bytes = std::fs::read(&path).map_err(|source| Error::Io {
                        path: path.display().to_string(),
                        source,
                    })?;
                    hex::encode(Sha256::digest(&bytes))
                }
            };
            let written = S3::put_file(self, &job.key, &path, &sha, DEFAULT_TYPE)?;
            if let Some(temp) = temp {
                let _ = std::fs::remove_file(temp);
            }
            moved += written;
            reporter.advance(1, written);
            reporter.tick();
        }
        if total > 0 {
            reporter.set_totals(total, moved);
        }
        let _ = cfg;
        Ok(moved)
    }

    fn put_bytes(&self, _cfg: &Config, key: &str, bytes: &[u8], content_type: &str) -> Result<()> {
        let digest = hex::encode(Sha256::digest(bytes));
        let length = bytes.len() as u64;
        let call = Call {
            method: Method::Put,
            key,
            query: &[],
            payload_sha256: &digest,
            content_type,
            length,
        };
        let response = self.send_with(&call, |request| request.body(bytes.to_vec()))?;
        let status = response.status();
        self.check(status, response, "upload", key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// The example from AWS's own SigV4 documentation: a `GET` of `test.txt` in
    /// `examplebucket`, 24 May 2013, `us-east-1`. If the canonical request were
    /// built even slightly differently — a header order swapped, a path encoded
    /// twice — this signature would not come out.
    #[test]
    fn the_signature_matches_the_published_example() {
        let signed = sign(&Signing {
            method: "GET",
            path: "/test.txt",
            query: "",
            host: "examplebucket.s3.amazonaws.com",
            payload: &hex::encode(Sha256::digest([])),
            at: "20130524T000000Z",
            region: "us-east-1",
            access: "AKIAIOSFODNN7EXAMPLE",
            secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            extra: &[("range", "bytes=0-9")],
        });
        assert!(
            signed.authorization.ends_with(
                "Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
            ),
            "{}",
            signed.authorization
        );
    }

    #[test]
    fn a_key_is_a_path_and_nothing_else_is() {
        assert_eq!(
            path_encode("aixodia/root/objects/ab/deadbeef"),
            "aixodia/root/objects/ab/deadbeef"
        );
        assert_eq!(path_encode("a key+with spaces"), "a%20key%2Bwith%20spaces");
        assert_eq!(uri_encode("pre fix/one"), "pre%20fix%2Fone");
    }

    #[test]
    fn a_query_is_sorted_and_encoded_once() {
        let query = vec![
            ("prefix".to_string(), "aixodia/root".to_string()),
            ("list-type".to_string(), "2".to_string()),
            ("continuation-token".to_string(), "b+x".to_string()),
        ];
        assert_eq!(
            canonical_query(&query).unwrap(),
            "continuation-token=b%2Bx&list-type=2&prefix=aixodia%2Froot"
        );
        assert!(canonical_query(&[]).is_none());
    }

    #[test]
    fn a_page_of_objects_is_read_out_of_the_xml() {
        let body = r#"<?xml version="1.0"?><ListBucketResult>
            <Contents><Key>aixodia/root/objects/ab/aa</Key><Size>12</Size></Contents>
            <Contents><Key>aixodia/root/latest.json</Key><Size>340</Size></Contents>
            <NextContinuationToken>tok&amp;en</NextContinuationToken>
        </ListBucketResult>"#;
        let items = parse_listing(body);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].path, "aixodia/root/objects/ab/aa");
        assert_eq!(items[0].size, 12);
        assert!(items[0].xet_hash.is_none());
        assert_eq!(
            xml_text(body, "NextContinuationToken").as_deref(),
            Some("tok&en")
        );
        assert!(xml_text(body, "Nothing").is_none());
    }

    /// The four calls a backup actually makes, against a server that records
    /// what it was asked for.
    #[test]
    fn put_head_list_and_delete_reach_the_store() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        let addr = listener.local_addr().expect("an address");
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorder = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().expect("a clone"));
                let mut head = String::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if let Some(rest) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = rest.trim().parse().unwrap_or(0);
                    }
                    head.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0u8; length];
                let _ = reader.read_exact(&mut body);
                let first = head.lines().next().unwrap_or_default().to_string();
                recorder.lock().unwrap().push(format!("{first}\n{}", head));
                let reply = if first.starts_with("GET ") && first.contains("list-type=2") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 96\r\nConnection: close\r\n\r\n<ListBucketResult><Contents><Key>aixodia/root/latest.json</Key><Size>340</Size></Contents></ListBucketResult>"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let mut stream = stream;
                let _ = stream.write_all(reply.as_bytes());
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("object.bin");
        std::fs::write(&file, b"hello object").unwrap();
        let sha = hex::encode(Sha256::digest(b"hello object"));

        let cfg = Config {
            store: crate::Store::S3,
            token: String::new(),
            bucket: "aixodia".into(),
            endpoint: format!("http://{addr}"),
            region: "auto".into(),
            access_key: "key".into(),
            secret_key: "secret".into(),
            ..Config::default()
        };
        let s3 = S3::new(&cfg).expect("a client");

        s3.put_file("aixodia/root/objects/ab/x", &file, &sha, DEFAULT_TYPE)
            .expect("a put");
        let held = s3
            .existing_keys(&["aixodia/root/objects/ab/x".to_string()])
            .expect("a head");
        assert_eq!(held.len(), 1);
        let items = s3.list_files("aixodia/root/").expect("a list");
        assert_eq!(items.len(), 1);
        s3.delete_keys(&["aixodia/root/objects/ab/x".to_string()])
            .expect("a delete");

        let seen = seen.lock().unwrap();
        let puts: Vec<&String> = seen
            .iter()
            .filter(|line| line.starts_with("PUT "))
            .collect();
        assert_eq!(puts.len(), 1, "one object, one PUT");
        let put = puts[0];
        assert!(put.contains("PUT /aixodia/aixodia/root/objects/ab/x "));
        assert!(put.contains("authorization: AWS4-HMAC-SHA256 Credential=key/"));
        assert!(put.contains("x-amz-content-sha256: "));
        assert!(
            put.contains(&format!("x-amz-content-sha256: {sha}")),
            "the payload hash is the file's own sha256"
        );
        assert!(seen.iter().any(|line| line.starts_with("HEAD ")));
        assert!(seen.iter().any(|line| line.starts_with("DELETE ")));
        assert!(
            seen.iter()
                .any(|line| line.starts_with("GET /aixodia?list-type=2")),
            "a listing asks the bucket root with a prefix filter"
        );
    }

    /// A bucket that answers 200 to every name claims to hold everything; the
    /// client must still report only what it asked about.
    #[test]
    fn a_head_that_is_missing_is_not_held() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
        let addr = listener.local_addr().expect("an address");
        let counter = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&counter);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut buffer = [0u8; 2048];
                let _ = stream.read(&mut buffer);
                let attempt = seen.fetch_add(1, Ordering::SeqCst);
                let reply = if attempt == 0 {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = stream.write_all(reply.as_bytes());
            }
        });

        let cfg = Config {
            store: crate::Store::S3,
            bucket: "aixodia".into(),
            endpoint: format!("http://{addr}"),
            access_key: "key".into(),
            secret_key: "secret".into(),
            ..Config::default()
        };
        let s3 = S3::new(&cfg).expect("a client");
        let held = s3
            .existing_keys(&[
                "aixodia/root/objects/ab/x".to_string(),
                "aixodia/root/objects/ab/y".to_string(),
            ])
            .expect("heads");
        assert_eq!(held, vec!["aixodia/root/objects/ab/y".to_string()]);
    }
}
