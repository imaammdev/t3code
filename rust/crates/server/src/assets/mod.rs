//! `assets.createUrl` and the route that serves what it signs.
//!
//! A signed URL lets an `<img>` load one file for a while without the client's
//! credentials. Only project icons are signed so far. Both servers use the same
//! key, claims and file names, so a URL from one works on the other.

mod icns;
mod icon;
mod icon_source;

use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

use axum::body::Body;
use axum::http::header::{
    ACCEPT_RANGES, ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_RANGE,
    CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG, IF_NONE_MATCH, IF_RANGE, LAST_MODIFIED, RANGE,
    VARY, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use regex::Regex;
use rusqlite::OptionalExtension;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use wire_rpc::{Failure, UnaryResult};

use crate::auth::http::DATABASE_FILE;
use crate::auth::secrets::SecretStore;
use crate::auth::signer::{Signer, decode_base64url, encode_base64url};
use crate::auth::{EpochMillis, now_millis};
use crate::contract_data::{CALLS, check_payload, trimmed};
use crate::paths::{self, is_server_internal, relative, resolve, within_root};
use crate::shell::open_to_read;

const SIGNING_KEY: &str = "asset-access-signing-key";
const SIGNING_KEY_BYTES: usize = 32;
/// An icon's URL is the same for half an hour, so a browser can cache it.
const TOKEN_BUCKET_MS: EpochMillis = 30 * 60 * 1000;
const LEAST_ICON_WIDTH: u32 = 96;

pub struct Assets {
    state_dir: PathBuf,
    signer: Signer,
}

/// The type an icon is served as, or nothing for a file that is not an icon.
fn icon_type(path: &str) -> Option<&'static str> {
    let name = path.to_lowercase();
    CALLS["favicon"]["mimeTypes"]
        .as_object()
        .expect("contract data")
        .iter()
        .find(|(extension, _)| name.ends_with(extension.as_str()))
        // Browsers cannot show an `.icns`, so a picture inside it is sent.
        .map(|(_, kind)| kind.as_str().unwrap_or("image/png"))
}

fn if_exists<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn open(path: &str) -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

/// `encodeURIComponent`.
fn percent_encoded(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

struct IconRequest<'a> {
    assets: &'a Assets,
    resource: Value,
    cwd: &'a str,
}

impl IconRequest<'_> {
    fn error(&self, tag: &str, cause: Option<Value>) -> Failure {
        let mut error = json!({ "_tag": tag, "resource": self.resource });
        if let Some(cause) = cause {
            error["cause"] = cause;
        }
        Failure::Fail(error)
    }

    fn disk_error(&self, tag: &str, error: &std::io::Error) -> Failure {
        let cause = json!({ "name": "PlatformError", "message": error.to_string() });
        self.error(tag, Some(cause))
    }

    /// The icon a person chose for the project at this folder.
    fn chosen_icon(&self) -> Result<Option<String>, Failure> {
        let sql = CALLS["projectAt"]["sql"].as_str().expect("contract data");
        let project = open_to_read(&self.assets.state_dir.join(DATABASE_FILE)).and_then(|db| {
            db.query_row(sql, [self.cwd], |row| {
                row.get::<_, Option<String>>("faviconPath")
            })
            .optional()
        });
        match project {
            Ok(Some(chosen)) => Ok(chosen.filter(|chosen| !chosen.is_empty())),
            Ok(None) => Err(self.error("AssetWorkspaceContextNotFoundError", None)),
            Err(error) => Err(self.error(
                "AssetWorkspaceContextResolutionError",
                Some(json!({ "name": "SqlError", "message": error.to_string() })),
            )),
        }
    }

    fn root(&self) -> Result<String, Failure> {
        let root = resolve(&paths::expand_home(self.cwd), "");
        let (name, message) = match if_exists(std::fs::metadata(&root)) {
            Ok(Some(metadata)) if metadata.is_dir() => return Ok(root),
            Ok(Some(_)) => (
                "WorkspaceRootNotDirectoryError",
                format!("Workspace root is not a directory: {root}"),
            ),
            Ok(None) => (
                "WorkspaceRootNotExistsError",
                format!("Workspace root does not exist: {root}"),
            ),
            Err(_) => (
                "WorkspaceRootStatFailedError",
                format!("Failed to stat workspace root '{root}' during 'validate-existing'."),
            ),
        };
        Err(self.error(
            "AssetWorkspaceRootNormalizationError",
            Some(json!({ "name": name, "message": message })),
        ))
    }

    fn sign(&self, now: EpochMillis) -> UnaryResult {
        let chosen = self.chosen_icon()?;
        let root = self.root()?;
        let icon = icon::find(&root, chosen.as_deref()).map_err(|error| {
            self.error("AssetProjectFaviconResolutionError", Some(error.cause()))
        })?;
        let external = icon.as_ref().filter(|icon| {
            chosen.as_ref().is_some_and(|chosen| {
                chosen.starts_with('/') && resolve(icon, "") == resolve(chosen, "")
            })
        });
        let source = match (external, &icon) {
            (Some(external), _) => Some(external.clone()),
            (None, Some(icon)) => Some(relative(&root, icon)),
            (None, None) => None,
        };
        let expires_at = (now.div_euclid(TOKEN_BUCKET_MS) + 2) * TOKEN_BUCKET_MS;

        let mut claims = json!({ "version": 1 });
        let mut name = CALLS["favicon"]["missing"]
            .as_str()
            .expect("contract data")
            .to_owned();
        let mut file = None;
        if let Some(source) = &source {
            let not_an_icon = || self.error("AssetPreviewTypeValidationError", None);
            icon_type(source).ok_or_else(not_an_icon)?;
            let found = match external {
                Some(external) => self.assets.real_file(external),
                None => self.assets.real_project_file(&root, source),
            }
            .map_err(|error| self.disk_error("AssetProjectFaviconInspectionError", &error))?
            .ok_or_else(|| self.error("AssetProjectFaviconNotFoundError", None))?;
            icon_type(&found).ok_or_else(not_an_icon)?;
            let version = hash_file(&found)
                .map_err(|error| self.disk_error("AssetProjectFaviconInspectionError", &error))?;
            let base = source.rsplit('/').next().unwrap_or(source);
            name = format!("v{version}-{base}");
            file = Some(found);
        }
        if external.is_some() {
            claims["kind"] = "project-favicon-external".into();
            claims["filePath"] = file.into();
        } else {
            claims["kind"] = "project-favicon".into();
            claims["workspaceRoot"] = paths::real(&root)
                .map_err(|error| self.disk_error("AssetWorkspaceResolutionError", &error))?
                .into();
            claims["relativePath"] = source.clone().into();
        }
        claims["expiresAt"] = expires_at.into();

        let payload = encode_base64url(claims.to_string().as_bytes());
        let signature = self.assets.signer.sign(&payload);
        let mut answer = json!({
            "relativeUrl":
                format!("/api/assets/{payload}.{signature}/{}", percent_encoded(&name)),
            "expiresAt": expires_at,
        });
        if let Some(source) = source {
            answer["sourcePath"] = source.into();
        }
        Ok(answer)
    }
}

fn hash_file(path: &str) -> std::io::Result<String> {
    let mut file = open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match file.read(&mut buffer)? {
            0 => return Ok(hex::encode(hash.finalize())),
            read => hash.update(&buffer[..read]),
        }
    }
}

impl Assets {
    pub fn open(state_dir: &Path) -> std::io::Result<Self> {
        let secrets = SecretStore::open(state_dir.join("secrets"))?;
        let key = secrets.get_or_create_random(SIGNING_KEY, SIGNING_KEY_BYTES)?;
        Ok(Self::new(state_dir, key))
    }

    pub fn new(state_dir: &Path, key: Vec<u8>) -> Self {
        Self {
            state_dir: state_dir.to_owned(),
            signer: Signer::new(key),
        }
    }

    pub fn create_url(&self, payload: &Value) -> UnaryResult {
        self.create_url_at(payload, now_millis())
    }

    fn create_url_at(&self, payload: &Value, now: EpochMillis) -> UnaryResult {
        check_payload("assets.createUrl", payload)?;
        let resource = &payload["resource"];
        let kind = resource["_tag"].as_str().unwrap_or_default();
        if kind != "project-favicon" {
            let reason =
                format!("assets.createUrl for {kind} is not ported to the Rust server yet.");
            return Err(Failure::Die(reason.into()));
        }
        let cwd = trimmed(payload, &["resource", "cwd"])?;
        let mut echoed = Map::new();
        echoed.insert("_tag".into(), kind.into());
        echoed.insert("cwd".into(), cwd.into());
        if let Some(path) = resource.get("path") {
            echoed.insert("path".into(), path.clone());
        }
        IconRequest {
            assets: self,
            resource: echoed.into(),
            cwd,
        }
        .sign(now)
    }

    /// Where a path really leads, if that is a file a client may have.
    fn real_file(&self, path: &str) -> std::io::Result<Option<String>> {
        let Some(real) = if_exists(paths::real(path))? else {
            return Ok(None);
        };
        let is_file = if_exists(std::fs::metadata(&real))?.is_some_and(|found| found.is_file());
        Ok(Some(real).filter(|real| is_file && !is_server_internal(&self.state_dir, real)))
    }

    /// The same for a path in a project, which no link may lead out of.
    fn real_project_file(&self, root: &str, path: &str) -> std::io::Result<Option<String>> {
        let Some(path) = within_root(root, path) else {
            return Ok(None);
        };
        let Some(real_root) = if_exists(paths::real(root))? else {
            return Ok(None);
        };
        let Some(real) = self.real_file(&path.absolute)? else {
            return Ok(None);
        };
        let inside = relative(&real_root, &real);
        Ok(Some(real).filter(|_| !inside.is_empty() && !inside.starts_with("..")))
    }

    /// The file a token was signed for, looked up again: a link can be
    /// repointed after its URL was issued.
    fn signed_file(&self, token: &str, now: EpochMillis) -> Option<String> {
        let mut parts = token.split('.');
        let (payload, signature) = (parts.next()?, parts.next()?);
        if payload.is_empty() || !self.signer.verify(payload, signature) {
            return None;
        }
        let claims: Value = serde_json::from_slice(&decode_base64url(payload)?).ok()?;
        if claims["version"] != 1 || claims["expiresAt"].as_i64()? <= now {
            return None;
        }
        let found = match claims["kind"].as_str()? {
            "project-favicon" => self.real_project_file(
                claims["workspaceRoot"].as_str()?,
                claims["relativePath"].as_str()?,
            ),
            "project-favicon-external" => {
                let signed = claims["filePath"].as_str()?;
                self.real_file(signed)
                    .map(|real| real.filter(|real| real == signed))
            }
            _ => return None,
        };
        found.unwrap_or_else(|error| {
            eprintln!("could not look up a signed file: {error}");
            None
        })
    }

    /// Answers `/api/assets/<rest>`. The name after the token is for people.
    pub fn serve(&self, rest: &str, method: &Method, headers: &HeaderMap) -> Response {
        self.serve_at(rest, method, headers, now_millis())
    }

    fn serve_at(
        &self,
        rest: &str,
        method: &Method,
        headers: &HeaderMap,
        now: EpochMillis,
    ) -> Response {
        let served = rest
            .split_once('/')
            .and_then(|(token, _)| self.signed_file(token, now))
            .and_then(|path| {
                let kind = icon_type(&path)?;
                if path.to_lowercase().ends_with(".icns") {
                    icns_response(&path, kind, headers)
                } else {
                    file_response(&path, kind, method, headers).ok()
                }
            });
        served.unwrap_or_else(|| {
            respond(
                StatusCode::NOT_FOUND,
                vec![
                    (CONTENT_TYPE, "text/plain".into()),
                    (VARY, "Accept-Encoding, Origin".into()),
                ],
                "Not Found".into(),
            )
        })
    }
}

fn respond(status: StatusCode, headers: Vec<(HeaderName, String)>, body: Body) -> Response {
    let mut response = (status, body).into_response();
    let own = [(ACCESS_CONTROL_ALLOW_ORIGIN, "*".to_owned())];
    for (name, value) in headers.into_iter().chain(own) {
        if let Ok(value) = HeaderValue::from_str(&value) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

fn is_unchanged(headers: &HeaderMap, etag: &str) -> bool {
    static TAGS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(?:^|,)[ \t]*(?:W/)?("[^"]*")[ \t]*"#).expect("a valid pattern")
    });
    let Some(known) = headers
        .get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    known.trim() == "*"
        || TAGS.captures_iter(known).any(|tag| {
            let after = &known[tag.get(0).map_or(0, |whole| whole.end())..];
            tag[1] == etag[2..] && (after.is_empty() || after.starts_with(','))
        })
}

fn icns_response(path: &str, kind: &str, headers: &HeaderMap) -> Option<Response> {
    let mut bytes = Vec::new();
    open(path)
        .and_then(|mut file| file.read_to_end(&mut bytes))
        .inspect_err(|error| eprintln!("could not read a project icon: {error}"))
        .ok()?;
    let png = icns::png(&bytes, LEAST_ICON_WIDTH)?;
    let etag = format!("W/\"b-{}\"", &hex::encode(Sha256::digest(png))[..32]);
    let unchanged = is_unchanged(headers, &etag);
    let mut fields = vec![
        (CACHE_CONTROL, "private, max-age=3600".into()),
        (X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
        (ETAG, etag),
    ];
    if unchanged {
        fields.push((VARY, "Accept-Encoding, Origin".into()));
        return Some(respond(StatusCode::NOT_MODIFIED, fields, Body::empty()));
    }
    fields.push((CONTENT_TYPE, kind.to_owned()));
    fields.push((VARY, "Origin".into()));
    Some(respond(StatusCode::OK, fields, png.to_vec().into()))
}

enum ByteRange {
    Whole,
    Part { first: u64, last: u64 },
    Unsatisfiable,
}

fn byte_range(header: &str, size: u64) -> ByteRange {
    static RANGE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^bytes=([0-9]*)-([0-9]*)$").expect("a valid pattern"));
    let Some(found) = RANGE.captures(header.trim()) else {
        return ByteRange::Whole;
    };
    // A number too large to hold is past the end of any file.
    let number = |text: &str| (!text.is_empty()).then(|| text.parse().unwrap_or(u64::MAX));
    match (number(&found[1]), number(&found[2])) {
        (None, None) => ByteRange::Whole,
        (Some(first), Some(last)) if last < first => ByteRange::Whole,
        _ if size == 0 => ByteRange::Unsatisfiable,
        (Some(first), _) if first >= size => ByteRange::Unsatisfiable,
        (None, Some(0)) => ByteRange::Unsatisfiable,
        (Some(first), last) => ByteRange::Part {
            first,
            last: last.unwrap_or(u64::MAX).min(size - 1),
        },
        (None, Some(length)) => ByteRange::Part {
            first: size.saturating_sub(length),
            last: size - 1,
        },
    }
}

fn http_date(seconds: i64) -> String {
    let format = time::macros::format_description!(
        "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT"
    );
    time::OffsetDateTime::from_unix_timestamp(seconds)
        .ok()
        .and_then(|at| at.format(format).ok())
        .unwrap_or_default()
}

fn file_response(
    path: &str,
    kind: &str,
    method: &Method,
    headers: &HeaderMap,
) -> std::io::Result<Response> {
    let mut file = open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(ErrorKind::NotFound.into());
    }
    let size = metadata.len();
    let modified = metadata
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let etag = format!("W/\"{size:x}-{modified:x}\"");
    let unchanged = is_unchanged(headers, &etag);
    let mut fields = vec![
        (CACHE_CONTROL, "private, max-age=3600".into()),
        (X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
        (CONTENT_TYPE, kind.to_owned()),
        (LAST_MODIFIED, http_date(metadata.mtime())),
        (ETAG, etag),
    ];
    let is_svg = kind == "image/svg+xml";
    if is_svg {
        // Opened on its own, an SVG is a document that could run scripts.
        fields.push((
            CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; sandbox".into(),
        ));
    }
    if unchanged {
        fields.push((VARY, "Accept-Encoding, Origin".into()));
        return Ok(respond(StatusCode::NOT_MODIFIED, fields, Body::empty()));
    }
    fields.push((ACCEPT_RANGES, "bytes".into()));
    let asked = headers
        .get(RANGE)
        .and_then(|value| value.to_str().ok())
        .filter(|_| *method == Method::GET && !headers.contains_key(IF_RANGE));
    let (status, first, length) = match asked.map(|range| byte_range(range, size)) {
        None | Some(ByteRange::Whole) => (StatusCode::OK, 0, size),
        Some(ByteRange::Unsatisfiable) => {
            fields.push((CONTENT_RANGE, format!("bytes */{size}")));
            fields.push((VARY, "Origin".into()));
            let status = StatusCode::RANGE_NOT_SATISFIABLE;
            return Ok(respond(status, fields, Body::empty()));
        }
        Some(ByteRange::Part { first, last }) => {
            fields.push((CONTENT_RANGE, format!("bytes {first}-{last}/{size}")));
            (StatusCode::PARTIAL_CONTENT, first, last - first + 1)
        }
    };
    let vary = if is_svg && status == StatusCode::OK {
        "Accept-Encoding, Origin"
    } else {
        "Origin"
    };
    fields.push((VARY, vary.into()));
    let mut body = Vec::new();
    file.seek(SeekFrom::Start(first))?;
    file.take(length).read_to_end(&mut body)?;
    Ok(respond(status, fields, body.into()))
}

#[cfg(test)]
mod tests;
