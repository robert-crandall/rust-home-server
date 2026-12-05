use std::fs::OpenOptions;
use std::io::{self, BufReader, BufWriter, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::multipart::{MultipartError, MultipartRejection};
use axum::extract::{FromRequest, Multipart, Path as AxumPath, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use chrono::{DateTime, Utc};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbImage};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::Semaphore;
use tokio_util::io::ReaderStream;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::AuthenticatedUser;
use crate::household::sniff_raster_image_mime;
use crate::routes::{ApiError, AppState, ErrorBody};

pub const DEFAULT_UPLOAD_MAX_BYTES: usize = 25 * 1024 * 1024;
pub const MULTIPART_OVERHEAD_BYTES: usize = 64 * 1024;
const SNIFF_PREFIX_BYTES: usize = 512;
const MAX_FILENAME_BYTES: usize = 255;
const THUMB_MAX_EDGE: u32 = 512;
const THUMB_JPEG_QUALITY: u8 = 80;
const MAX_THUMB_PIXELS: u64 = 50_000_000;
const MAX_THUMB_DIMENSION: u32 = 50_000;
const MAX_THUMB_ALLOC_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CONCURRENT_THUMBS: usize = 2;

pub fn default_upload_body_limit() -> usize {
    DEFAULT_UPLOAD_MAX_BYTES.saturating_add(MULTIPART_OVERHEAD_BYTES)
}

#[derive(Clone)]
pub struct UploadStore {
    inner: Arc<UploadStoreInner>,
}

struct UploadStoreInner {
    dir: PathBuf,
    max_bytes: usize,
    thumb_permits: Arc<Semaphore>,
}

impl UploadStore {
    /// Probes an optional upload directory without ever creating it or failing server startup.
    ///
    /// - `None` disables uploads quietly.
    /// - `Some(path)` verifies `path` already exists as a directory and supports exclusive file
    ///   creation, write, atomic rename, and deletion; on failure it logs a warning and returns
    ///   `None` so the server keeps booting cleanly with uploads disabled.
    pub fn open_optional(dir: Option<&Path>, max_bytes: usize) -> Option<Self> {
        let path = dir?;
        if max_bytes == 0 {
            tracing::warn!(
                upload_dir = %path.display(),
                "UPLOAD_MAX_BYTES is 0; file uploads disabled"
            );
            return None;
        }
        match probe_upload_dir(path) {
            Ok(()) => {
                tracing::info!(
                    upload_dir = %path.display(),
                    max_bytes,
                    "file uploads enabled"
                );
                Some(Self {
                    inner: Arc::new(UploadStoreInner {
                        dir: path.to_path_buf(),
                        max_bytes,
                        thumb_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_THUMBS)),
                    }),
                })
            }
            Err(err) => {
                tracing::warn!(
                    upload_dir = %path.display(),
                    %err,
                    "UPLOAD_DIR is missing or not writable; file uploads disabled"
                );
                None
            }
        }
    }

    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    pub fn max_bytes(&self) -> usize {
        self.inner.max_bytes
    }

    pub fn body_limit(&self) -> usize {
        self.inner
            .max_bytes
            .saturating_add(MULTIPART_OVERHEAD_BYTES)
    }

    fn original_path(&self, storage_key: &str) -> PathBuf {
        self.inner.dir.join(storage_key)
    }

    fn temp_path(&self, name: &str) -> PathBuf {
        self.inner.dir.join(format!(".tmp-{name}"))
    }

    fn thumbnail_path(&self, storage_key: &str) -> PathBuf {
        self.inner.dir.join(thumbnail_name(storage_key))
    }
}

fn thumbnail_name(storage_key: &str) -> String {
    format!("{storage_key}.thumb.jpg")
}

fn probe_upload_dir(dir: &Path) -> io::Result<()> {
    let meta = std::fs::metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            ErrorKind::NotADirectory,
            "path is not a directory",
        ));
    }

    let token = hex::encode(Uuid::new_v4().as_bytes());
    let src = dir.join(format!(".probe-{token}"));
    let dst = dir.join(format!(".probe-{token}.ok"));

    let mut src_guard = TempFileGuard::new(src.clone());
    let mut dst_guard = TempFileGuard::new(dst.clone());

    let mut file = create_private_sync(&src)?;
    file.write_all(b"ok")?;
    file.flush()?;
    drop(file);

    std::fs::rename(&src, &dst)?;
    src_guard.disarm();
    std::fs::remove_file(&dst)?;
    dst_guard.disarm();
    Ok(())
}

fn create_private_sync(path: &Path) -> io::Result<std::fs::File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    opts.open(path)
}

async fn create_private_async(path: &Path) -> io::Result<tokio::fs::File> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
    }
    opts.open(path).await
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, sqlx::FromRow, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UploadedFile {
    pub id: Uuid,
    pub filename: String,
    pub content_type: String,
    pub size: i64,
    pub has_thumbnail: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(ToSchema)]
#[allow(dead_code)]
pub struct FileUploadForm {
    /// File contents to upload.
    #[schema(format = Binary, value_type = String)]
    pub file: Vec<u8>,
}

#[derive(sqlx::FromRow)]
struct FileDownloadRow {
    storage_key: String,
    filename: String,
    content_type: String,
    has_thumbnail: bool,
}

#[derive(sqlx::FromRow)]
struct DeletedFileRow {
    storage_key: String,
    has_thumbnail: bool,
}

#[utoipa::path(
    post,
    path = "/api/files",
    tag = "files",
    security(
        ("sessionCookie" = []),
        ("bearerToken" = [])
    ),
    request_body(content = FileUploadForm, content_type = "multipart/form-data"),
    responses(
        (status = 201, description = "File uploaded", body = UploadedFile),
        (status = 400, description = "Invalid or missing multipart file field", body = ErrorBody),
        (status = 401, description = "Not signed in", body = ErrorBody),
        (status = 403, description = "Cross-origin browser request rejected", body = ErrorBody),
        (status = 413, description = "File exceeds UPLOAD_MAX_BYTES", body = ErrorBody),
        (status = 503, description = "File uploads are disabled", body = ErrorBody)
    )
)]
pub async fn upload_file(
    State(state): State<AppState>,
    AuthenticatedUser(user): AuthenticatedUser,
    req: Request,
) -> Result<(StatusCode, Json<UploadedFile>), ApiError> {
    let store = require_uploads(&state)?;
    let mut multipart = Multipart::from_request(req, &state)
        .await
        .map_err(multipart_rejection_to_api_error)?;

    struct StagedUpload {
        storage_key: String,
        filename: String,
        sniff_buf: Vec<u8>,
        size: usize,
        tmp_path: PathBuf,
        guard: TempFileGuard,
    }

    let mut staged: Option<StagedUpload> = None;

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(multipart_error_to_api_error)?
    {
        if field.name() != Some("file") {
            while field
                .chunk()
                .await
                .map_err(multipart_error_to_api_error)?
                .is_some()
            {}
            continue;
        }

        if staged.is_some() {
            return Err(ApiError::bad_request(
                "only one 'file' field may be uploaded per request",
            ));
        }

        let filename = sanitize_filename(field.file_name().unwrap_or("upload"));
        let storage_key = generate_storage_key(&filename);
        let tmp_path = store.temp_path(&storage_key);
        let guard = TempFileGuard::new(tmp_path.clone());

        let mut file = create_private_async(&tmp_path).await.map_err(|err| {
            tracing::error!(?err, "failed to create temporary upload file");
            ApiError::internal("failed to store uploaded file")
        })?;

        let mut sniff_buf = Vec::with_capacity(SNIFF_PREFIX_BYTES);
        let mut total_bytes: usize = 0;

        while let Some(chunk) = field.chunk().await.map_err(multipart_error_to_api_error)? {
            let next_total = total_bytes
                .checked_add(chunk.len())
                .ok_or_else(|| ApiError::payload_too_large("file exceeds maximum upload size"))?;
            if next_total > store.max_bytes() {
                drop(file);
                return Err(ApiError::payload_too_large(format!(
                    "file exceeds maximum upload size of {} bytes",
                    store.max_bytes()
                )));
            }
            if sniff_buf.len() < SNIFF_PREFIX_BYTES {
                let take = (SNIFF_PREFIX_BYTES - sniff_buf.len()).min(chunk.len());
                sniff_buf.extend_from_slice(&chunk[..take]);
            }
            file.write_all(&chunk).await.map_err(|err| {
                tracing::error!(?err, "failed writing uploaded file chunk");
                ApiError::internal("failed to store uploaded file")
            })?;
            total_bytes = next_total;
        }

        file.flush().await.map_err(|err| {
            tracing::error!(?err, "failed flushing uploaded file");
            ApiError::internal("failed to store uploaded file")
        })?;
        drop(file);

        if total_bytes == 0 {
            return Err(ApiError::bad_request("uploaded file must not be empty"));
        }

        staged = Some(StagedUpload {
            storage_key,
            filename,
            sniff_buf,
            size: total_bytes,
            tmp_path,
            guard,
        });
    }

    let mut staged =
        staged.ok_or_else(|| ApiError::bad_request("missing required multipart field 'file'"))?;

    let final_path = store.original_path(&staged.storage_key);
    tokio::fs::rename(&staged.tmp_path, &final_path)
        .await
        .map_err(|err| {
            tracing::error!(?err, "failed finalizing uploaded file");
            ApiError::internal("failed to store uploaded file")
        })?;
    staged.guard.disarm();

    let content_type = sniff_content_type(&staged.sniff_buf);
    let has_thumbnail = if let Some(format) = thumbnailable_format(content_type) {
        let permit = store.inner.thumb_permits.clone().acquire_owned().await.ok();
        match permit {
            Some(permit) => {
                let src = final_path.clone();
                let thumb_tmp = store.temp_path(&thumbnail_name(&staged.storage_key));
                let thumb_dst = store.thumbnail_path(&staged.storage_key);
                match tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    generate_thumbnail_file(&src, format, &thumb_tmp, &thumb_dst)
                })
                .await
                {
                    Ok(Ok(created)) => created,
                    Ok(Err(err)) => {
                        tracing::warn!(%err, content_type, "thumbnail generation failed; storing original without thumbnail");
                        false
                    }
                    Err(err) => {
                        tracing::warn!(
                            ?err,
                            "thumbnail worker task panicked; storing original without thumbnail"
                        );
                        false
                    }
                }
            }
            None => false,
        }
    } else {
        false
    };

    let size_i64 = i64::try_from(staged.size)
        .map_err(|_| ApiError::payload_too_large("file exceeds maximum upload size"))?;

    let inserted = sqlx::query_as::<_, UploadedFile>(
        "INSERT INTO files (user_id, storage_key, filename, content_type, size, has_thumbnail)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING id, filename, content_type, size, has_thumbnail, created_at",
    )
    .bind(user.id)
    .bind(&staged.storage_key)
    .bind(&staged.filename)
    .bind(content_type)
    .bind(size_i64)
    .bind(has_thumbnail)
    .fetch_one(&state.pool)
    .await;

    match inserted {
        Ok(file) => Ok((StatusCode::CREATED, Json(file))),
        Err(err) => {
            tracing::error!(?err, "failed inserting uploaded file metadata");
            remove_file_best_effort(&final_path).await;
            if has_thumbnail {
                remove_file_best_effort(&store.thumbnail_path(&staged.storage_key)).await;
            }
            Err(ApiError::internal("failed to store uploaded file"))
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/files/{id}",
    tag = "files",
    security(
        ("sessionCookie" = []),
        ("bearerToken" = [])
    ),
    params(
        ("id" = Uuid, Path, description = "File ID")
    ),
    responses(
        (status = 200, description = "Original file bytes", content_type = "application/octet-stream"),
        (status = 401, description = "Not signed in", body = ErrorBody),
        (status = 404, description = "File not found", body = ErrorBody),
        (status = 503, description = "File uploads are disabled", body = ErrorBody)
    )
)]
pub async fn download_file(
    State(state): State<AppState>,
    AuthenticatedUser(user): AuthenticatedUser,
    AxumPath(id): AxumPath<Uuid>,
) -> Result<Response, ApiError> {
    let store = require_uploads(&state)?;
    let row = fetch_owned_file(&state, id, user.id).await?;
    let path = store.original_path(&row.storage_key);
    let content_type = HeaderValue::from_str(&row.content_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let disposition = format_content_disposition(&row.content_type, &row.filename);
    stream_disk_file(&path, content_type, disposition).await
}

#[utoipa::path(
    get,
    path = "/api/files/{id}/thumbnail",
    tag = "files",
    security(
        ("sessionCookie" = []),
        ("bearerToken" = [])
    ),
    params(
        ("id" = Uuid, Path, description = "File ID")
    ),
    responses(
        (status = 200, description = "JPEG thumbnail bytes", content_type = "image/jpeg"),
        (status = 401, description = "Not signed in", body = ErrorBody),
        (status = 404, description = "File or thumbnail not found", body = ErrorBody),
        (status = 503, description = "File uploads are disabled", body = ErrorBody)
    )
)]
pub async fn download_thumbnail(
    State(state): State<AppState>,
    AuthenticatedUser(user): AuthenticatedUser,
    AxumPath(id): AxumPath<Uuid>,
) -> Result<Response, ApiError> {
    let store = require_uploads(&state)?;
    let row = fetch_owned_file(&state, id, user.id).await?;
    if !row.has_thumbnail {
        return Err(ApiError::not_found("thumbnail not found"));
    }
    let path = store.thumbnail_path(&row.storage_key);
    stream_disk_file(
        &path,
        HeaderValue::from_static("image/jpeg"),
        HeaderValue::from_static("inline"),
    )
    .await
}

#[utoipa::path(
    delete,
    path = "/api/files/{id}",
    tag = "files",
    security(
        ("sessionCookie" = []),
        ("bearerToken" = [])
    ),
    params(
        ("id" = Uuid, Path, description = "File ID")
    ),
    responses(
        (status = 204, description = "File deleted"),
        (status = 401, description = "Not signed in", body = ErrorBody),
        (status = 403, description = "Cross-origin browser request rejected", body = ErrorBody),
        (status = 404, description = "File not found", body = ErrorBody),
        (status = 503, description = "File uploads are disabled", body = ErrorBody)
    )
)]
pub async fn delete_file(
    State(state): State<AppState>,
    AuthenticatedUser(user): AuthenticatedUser,
    AxumPath(id): AxumPath<Uuid>,
) -> Result<StatusCode, ApiError> {
    let store = require_uploads(&state)?;
    let Some(deleted) = sqlx::query_as::<_, DeletedFileRow>(
        "DELETE FROM files
         WHERE id = $1 AND user_id = $2
         RETURNING storage_key, has_thumbnail",
    )
    .bind(id)
    .bind(user.id)
    .fetch_optional(&state.pool)
    .await
    .map_err(|err| {
        tracing::error!(?err, "failed deleting file metadata");
        ApiError::internal("failed to delete file")
    })?
    else {
        return Err(ApiError::not_found("file not found"));
    };

    remove_file_best_effort(&store.original_path(&deleted.storage_key)).await;
    if deleted.has_thumbnail {
        remove_file_best_effort(&store.thumbnail_path(&deleted.storage_key)).await;
    }

    Ok(StatusCode::NO_CONTENT)
}

fn require_uploads(state: &AppState) -> Result<&UploadStore, ApiError> {
    state
        .uploads
        .as_ref()
        .ok_or_else(|| ApiError::service_unavailable("file uploads are not configured"))
}

async fn fetch_owned_file(
    state: &AppState,
    id: Uuid,
    user_id: Uuid,
) -> Result<FileDownloadRow, ApiError> {
    sqlx::query_as::<_, FileDownloadRow>(
        "SELECT storage_key, filename, content_type, has_thumbnail
         FROM files
         WHERE id = $1 AND user_id = $2",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(|err| {
        tracing::error!(?err, "failed querying file metadata");
        ApiError::internal("failed to load file")
    })?
    .ok_or_else(|| ApiError::not_found("file not found"))
}

async fn stream_disk_file(
    path: &Path,
    content_type: HeaderValue,
    content_disposition: HeaderValue,
) -> Result<Response, ApiError> {
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            tracing::warn!(path = %path.display(), "file metadata exists but blob is missing on disk");
            return Err(ApiError::not_found("file not found"));
        }
        Err(err) => {
            tracing::error!(?err, path = %path.display(), "failed opening uploaded file");
            return Err(ApiError::internal("failed to load file"));
        }
    };

    let len = file
        .metadata()
        .await
        .map_err(|err| {
            tracing::error!(?err, path = %path.display(), "failed reading uploaded file metadata");
            ApiError::internal("failed to load file")
        })?
        .len();

    let body = Body::from_stream(ReaderStream::new(file));
    let mut resp = Response::new(body);
    let headers = resp.headers_mut();
    headers.insert(CONTENT_TYPE, content_type);
    if let Ok(len_val) = HeaderValue::from_str(&len.to_string()) {
        headers.insert(CONTENT_LENGTH, len_val);
    }
    headers.insert(CONTENT_DISPOSITION, content_disposition);
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    Ok(resp)
}

async fn remove_file_best_effort(path: &Path) {
    if let Err(err) = tokio::fs::remove_file(path).await
        && err.kind() != ErrorKind::NotFound
    {
        tracing::warn!(?err, path = %path.display(), "failed removing uploaded file from disk");
    }
}

fn multipart_rejection_to_api_error(err: MultipartRejection) -> ApiError {
    ApiError {
        status: err.status(),
        message: err.body_text(),
    }
}

fn multipart_error_to_api_error(err: MultipartError) -> ApiError {
    let status = err.status();
    let message = if status == StatusCode::PAYLOAD_TOO_LARGE {
        "file exceeds maximum upload size".to_string()
    } else {
        format!("invalid multipart upload: {}", err.body_text())
    };
    ApiError { status, message }
}

fn generate_storage_key(filename: &str) -> String {
    let token = hex::encode(Uuid::new_v4().as_bytes());
    let ext = filename
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .filter(|ext| {
            !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        });
    match ext {
        Some(ext) => format!("{token}.{ext}"),
        None => token,
    }
}

fn sanitize_filename(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or("");
    let cleaned: String = base.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "upload".to_string();
    }
    let truncated = if trimmed.len() > MAX_FILENAME_BYTES {
        &trimmed[..trimmed.floor_char_boundary(MAX_FILENAME_BYTES)]
    } else {
        trimmed
    };
    let final_name = truncated.trim();
    if final_name.is_empty() || final_name == "." || final_name == ".." {
        "upload".to_string()
    } else {
        final_name.to_string()
    }
}

fn sniff_content_type(prefix: &[u8]) -> &'static str {
    if let Some(mime) = sniff_raster_image_mime(prefix) {
        return mime;
    }
    if let Some(mime) = sniff_ftyp_mime(prefix) {
        return mime;
    }
    if prefix.starts_with(b"%PDF-") {
        return "application/pdf";
    }
    if let Some(text) = valid_utf8_prefix(prefix) {
        let is_plain_chars = text
            .bytes()
            .all(|b| b >= 0x20 || matches!(b, b'\t' | b'\n' | b'\r' | 0x0c));
        if is_plain_chars {
            let trimmed = text.trim_start_matches('\u{feff}').trim_start();
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("<svg") || (lower.starts_with("<?xml") && lower.contains("<svg")) {
                return "image/svg+xml";
            }
            if lower.starts_with("<!doctype html")
                || lower.starts_with("<html")
                || lower.starts_with("<head")
                || lower.starts_with("<body")
                || lower.starts_with("<script")
            {
                return "text/html; charset=utf-8";
            }
            return "text/plain; charset=utf-8";
        }
    }
    "application/octet-stream"
}

fn sniff_ftyp_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return None;
    }
    let major = &bytes[8..12];
    let box_size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let end = box_size.min(bytes.len()).min(256);
    let compat = bytes.get(16..end).unwrap_or(&[]);

    let has_brand = |targets: &[&[u8; 4]]| {
        targets.iter().any(|t| major == *t)
            || compat
                .chunks_exact(4)
                .any(|b| targets.iter().any(|t| b == *t))
    };

    if has_brand(&[
        b"heic", b"heix", b"hevc", b"hevx", b"heim", b"heis", b"hevm", b"hevs", b"mif1", b"msf1",
    ]) {
        return Some("image/heic");
    }
    if major == b"qt  " {
        return Some("video/quicktime");
    }
    if has_brand(&[b"isom", b"iso2", b"mp41", b"mp42", b"M4V ", b"M4A "]) {
        return Some("video/mp4");
    }
    None
}

fn valid_utf8_prefix(bytes: &[u8]) -> Option<&str> {
    if bytes.is_empty() {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => Some(s),
        Err(err) if err.error_len().is_none() && err.valid_up_to() > 0 => {
            std::str::from_utf8(&bytes[..err.valid_up_to()]).ok()
        }
        Err(_) => None,
    }
}

fn is_safe_inline(content_type: &str) -> bool {
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if media_type == "text/plain" || media_type == "application/pdf" {
        return true;
    }
    if media_type.starts_with("image/") {
        return media_type != "image/svg+xml" && !media_type.contains("xml");
    }
    media_type.starts_with("video/") || media_type.starts_with("audio/")
}

fn format_content_disposition(content_type: &str, filename: &str) -> HeaderValue {
    let disposition = if is_safe_inline(content_type) {
        "inline"
    } else {
        "attachment"
    };

    let ascii_fallback: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && !matches!(c, '"' | '\\' | ';') || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let ascii_fallback = if ascii_fallback.trim().is_empty() {
        "upload".to_string()
    } else {
        ascii_fallback
    };

    let mut encoded = String::with_capacity(filename.len());
    for &b in filename.as_bytes() {
        let is_attr_char = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
            );
        if is_attr_char {
            encoded.push(b as char);
        } else {
            encoded.push('%');
            encoded.push_str(&format!("{b:02X}"));
        }
    }

    let header =
        format!("{disposition}; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded}");
    HeaderValue::from_str(&header)
        .unwrap_or_else(|_| HeaderValue::from_static("attachment; filename=\"upload\""))
}

fn thumbnailable_format(content_type: &str) -> Option<ImageFormat> {
    match content_type {
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/png" => Some(ImageFormat::Png),
        "image/gif" => Some(ImageFormat::Gif),
        "image/webp" => Some(ImageFormat::WebP),
        _ => None,
    }
}

/// Generates a bounded JPEG thumbnail (max 512px edge, quality 80, white alpha background)
/// honoring EXIF orientation. Returns `Ok(false)` without failing the upload when declared
/// dimensions exceed the pixel safety cap (note: 16-bit PNGs above ~33 MP may also hit the
/// 256 MiB decoder allocation cap and safely fall back to `has_thumbnail = false`).
fn generate_thumbnail_file(
    src_path: &Path,
    format: ImageFormat,
    thumb_tmp_path: &Path,
    thumb_dst_path: &Path,
) -> Result<bool, String> {
    let file = std::fs::File::open(src_path).map_err(|err| format!("open original: {err}"))?;
    let mut reader = ImageReader::with_format(BufReader::new(file), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_THUMB_DIMENSION);
    limits.max_image_height = Some(MAX_THUMB_DIMENSION);
    limits.max_alloc = Some(MAX_THUMB_ALLOC_BYTES);
    reader.limits(limits);

    let mut decoder = reader
        .into_decoder()
        .map_err(|err| format!("init decoder: {err}"))?;
    let (width, height) = decoder.dimensions();
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    if pixels == 0 || pixels > MAX_THUMB_PIXELS {
        tracing::warn!(
            width,
            height,
            pixels,
            "skipping thumbnail for image exceeding pixel budget"
        );
        return Ok(false);
    }

    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let img = DynamicImage::from_decoder(decoder).map_err(|err| format!("decode image: {err}"))?;

    // Downscaling into a square bounding box before applying EXIF orientation preserves exact
    // output dimensions while avoiding rotating a full-resolution multi-megapixel buffer.
    let mut resized = if img.width() > THUMB_MAX_EDGE || img.height() > THUMB_MAX_EDGE {
        img.resize(THUMB_MAX_EDGE, THUMB_MAX_EDGE, FilterType::Triangle)
    } else {
        img
    };
    resized.apply_orientation(orientation);

    let rgb = flatten_to_white_rgb(&resized);

    let mut guard = TempFileGuard::new(thumb_tmp_path.to_path_buf());
    let tmp_file =
        create_private_sync(thumb_tmp_path).map_err(|err| format!("create thumb temp: {err}"))?;
    let mut writer = BufWriter::new(tmp_file);
    let encoder = JpegEncoder::new_with_quality(&mut writer, THUMB_JPEG_QUALITY);
    rgb.write_with_encoder(encoder)
        .map_err(|err| format!("encode jpeg thumb: {err}"))?;
    writer
        .flush()
        .map_err(|err| format!("flush jpeg thumb: {err}"))?;
    drop(writer);

    std::fs::rename(thumb_tmp_path, thumb_dst_path)
        .map_err(|err| format!("rename thumb: {err}"))?;
    guard.disarm();
    Ok(true)
}

fn flatten_to_white_rgb(img: &DynamicImage) -> RgbImage {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut rgb = RgbImage::new(w, h);
    for (dst, src) in rgb.pixels_mut().zip(rgba.pixels()) {
        let [r, g, b, a] = src.0;
        let alpha = u16::from(a);
        let inv = 255 - alpha;
        dst.0 = [
            ((u16::from(r) * alpha + 255 * inv + 127) / 255) as u8,
            ((u16::from(g) * alpha + 255 * inv + 127) / 255) as u8,
            ((u16::from(b) * alpha + 255 * inv + 127) / 255) as u8,
        ];
    }
    rgb
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba, RgbaImage};
    use std::io::Cursor;

    #[test]
    fn open_optional_handles_unset_writable_missing_and_file_paths() {
        assert!(UploadStore::open_optional(None, DEFAULT_UPLOAD_MAX_BYTES).is_none());

        let tmp = tempfile::tempdir().unwrap();
        let store = UploadStore::open_optional(Some(tmp.path()), 1024).unwrap();
        assert_eq!(store.max_bytes(), 1024);
        assert_eq!(store.dir(), tmp.path());
        // Probe must leave the directory empty.
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);

        // Missing directory must NOT be auto-created; uploads stay disabled.
        let missing = tmp.path().join("does-not-exist");
        assert!(UploadStore::open_optional(Some(&missing), 1024).is_none());
        assert!(
            !missing.exists(),
            "startup probe must not auto-create UPLOAD_DIR"
        );

        // Regular file instead of directory disables uploads cleanly.
        let file_path = tmp.path().join("not-a-dir");
        std::fs::write(&file_path, b"hello").unwrap();
        assert!(UploadStore::open_optional(Some(&file_path), 1024).is_none());

        // Read-only directory disables uploads cleanly (skipped if running as root).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let ro_dir = tmp.path().join("readonly");
            std::fs::create_dir(&ro_dir).unwrap();
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let opened = UploadStore::open_optional(Some(&ro_dir), 1024);
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            // Root ignores 0555 permissions on POSIX; only assert when non-root.
            if std::env::var("USER").as_deref() != Ok("root") {
                assert!(opened.is_none());
            }
        }
    }

    #[test]
    fn sanitizes_filenames_and_formats_safe_content_disposition() {
        assert_eq!(sanitize_filename(r"C:\fakepath\photo.jpg"), "photo.jpg");
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("hello\r\nworld.txt"), "helloworld.txt");
        assert_eq!(sanitize_filename(".."), "upload");
        assert_eq!(sanitize_filename("   "), "upload");

        let long_name = format!("{}.png", "é".repeat(200));
        let sanitized = sanitize_filename(&long_name);
        assert!(sanitized.len() <= MAX_FILENAME_BYTES);

        let img_disp = format_content_disposition("image/jpeg", "café \"1\".jpg");
        let img_disp_str = img_disp.to_str().unwrap();
        assert!(img_disp_str.starts_with("inline; "));
        assert!(img_disp_str.contains("filename*=UTF-8''caf%C3%A9%20%221%22.jpg"));

        let svg_disp = format_content_disposition("image/svg+xml", "xss.svg");
        assert!(svg_disp.to_str().unwrap().starts_with("attachment; "));

        let html_disp = format_content_disposition("text/html; charset=utf-8", "page.html");
        assert!(html_disp.to_str().unwrap().starts_with("attachment; "));
    }

    #[test]
    fn sniffs_common_formats_including_heic_svg_and_text() {
        assert_eq!(sniff_content_type(b"\x89PNG\r\n\x1a\nrest"), "image/png");
        assert_eq!(sniff_content_type(&[0xff, 0xd8, 0xff, 0xe0]), "image/jpeg");
        assert_eq!(sniff_content_type(b"GIF89a..."), "image/gif");
        assert_eq!(
            sniff_content_type(b"RIFF\x00\x00\x00\x00WEBP"),
            "image/webp"
        );
        assert_eq!(
            sniff_content_type(b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00mif1heic"),
            "image/heic"
        );
        assert_eq!(sniff_content_type(b"%PDF-1.7\n"), "application/pdf");
        assert_eq!(
            sniff_content_type(b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"),
            "image/svg+xml"
        );
        assert_eq!(
            sniff_content_type(b"<!DOCTYPE html><html></html>"),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            sniff_content_type(b"hello world\n"),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            sniff_content_type(&[0x00, 0x01, 0x02, 0xff]),
            "application/octet-stream"
        );
    }

    fn inject_jpeg_exif_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
        assert_eq!(&jpeg[0..2], &[0xff, 0xd8]);
        // Minimal big-endian TIFF EXIF APP1 segment with a single IFD0 Orientation tag (0x0112).
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"MM"); // big-endian
        tiff.extend_from_slice(&42u16.to_be_bytes());
        tiff.extend_from_slice(&8u32.to_be_bytes()); // IFD0 offset
        tiff.extend_from_slice(&1u16.to_be_bytes()); // 1 entry
        tiff.extend_from_slice(&0x0112u16.to_be_bytes()); // Orientation tag
        tiff.extend_from_slice(&3u16.to_be_bytes()); // SHORT
        tiff.extend_from_slice(&1u32.to_be_bytes()); // count = 1
        tiff.extend_from_slice(&orientation.to_be_bytes());
        tiff.extend_from_slice(&0u16.to_be_bytes()); // value padding
        tiff.extend_from_slice(&0u32.to_be_bytes()); // next IFD offset = 0

        let mut payload = b"Exif\0\0".to_vec();
        payload.extend_from_slice(&tiff);
        let seg_len = u16::try_from(payload.len() + 2).unwrap();

        let mut out = Vec::with_capacity(jpeg.len() + payload.len() + 4);
        out.extend_from_slice(&jpeg[0..2]); // SOI
        out.extend_from_slice(&[0xff, 0xe1]); // APP1
        out.extend_from_slice(&seg_len.to_be_bytes());
        out.extend_from_slice(&payload);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    #[test]
    fn generates_thumbnail_with_exif_orientation_alpha_flatten_and_resize() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Asymmetric JPEG (800x400) with EXIF Orientation 6 (90° CW) -> thumb should be 256x512
        //    with the red strip along the right edge after rotation.
        let mut img = RgbImage::new(800, 400);
        for (x, y, px) in img.enumerate_pixels_mut() {
            // Top half red, bottom half blue in raw unrotated coordinates.
            px.0 = if y < 200 {
                [220, 20, 20]
            } else {
                [20, 40, 220]
            };
            let _ = x;
        }
        let mut raw_jpeg = Vec::new();
        img.write_with_encoder(JpegEncoder::new_with_quality(&mut raw_jpeg, 95))
            .unwrap();
        let exif_jpeg = inject_jpeg_exif_orientation(&raw_jpeg, 6);

        let src = tmp.path().join("photo.jpg");
        let thumb_tmp = tmp.path().join(".tmp-photo.thumb.jpg");
        let thumb_dst = tmp.path().join("photo.thumb.jpg");
        std::fs::write(&src, &exif_jpeg).unwrap();

        let created =
            generate_thumbnail_file(&src, ImageFormat::Jpeg, &thumb_tmp, &thumb_dst).unwrap();
        assert!(created);
        assert!(!thumb_tmp.exists());

        let decoded = image::open(&thumb_dst).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (256, 512));
        // After 90° CW rotation, top (red) becomes right side and bottom (blue) becomes left side.
        let right_px = decoded.get_pixel(220, 256).0;
        let left_px = decoded.get_pixel(30, 256).0;
        assert!(
            right_px[0] > 180 && right_px[2] < 80,
            "expected red on right, got {right_px:?}"
        );
        assert!(
            left_px[2] > 180 && left_px[0] < 80,
            "expected blue on left, got {left_px:?}"
        );

        // 2. Transparent PNG (60x40, smaller than 512 so not upscaled) composites over white.
        let mut png_img: RgbaImage = ImageBuffer::from_pixel(60, 40, Rgba([0, 0, 0, 0]));
        png_img.put_pixel(30, 20, Rgba([200, 0, 0, 255]));
        let png_src = tmp.path().join("alpha.png");
        let png_thumb_tmp = tmp.path().join(".tmp-alpha.thumb.jpg");
        let png_thumb_dst = tmp.path().join("alpha.thumb.jpg");
        png_img.save(&png_src).unwrap();

        let created =
            generate_thumbnail_file(&png_src, ImageFormat::Png, &png_thumb_tmp, &png_thumb_dst)
                .unwrap();
        assert!(created);
        let decoded_png_thumb = image::open(&png_thumb_dst).unwrap().to_rgb8();
        assert_eq!(decoded_png_thumb.dimensions(), (60, 40));
        let corner = decoded_png_thumb.get_pixel(2, 2).0;
        assert!(
            corner[0] > 240 && corner[1] > 240 && corner[2] > 240,
            "expected white background on transparent corner, got {corner:?}"
        );

        // 3. GIF and WebP inputs also generate valid JPEG thumbnails.
        for (name, format) in [
            ("sample.gif", ImageFormat::Gif),
            ("sample.webp", ImageFormat::WebP),
        ] {
            let src_path = tmp.path().join(name);
            let tmp_path = tmp.path().join(format!(".tmp-{name}.thumb.jpg"));
            let dst_path = tmp.path().join(format!("{name}.thumb.jpg"));
            let sample = RgbImage::from_pixel(640, 320, image::Rgb([40, 160, 80]));
            let mut buf = Vec::new();
            sample.write_to(&mut Cursor::new(&mut buf), format).unwrap();
            std::fs::write(&src_path, &buf).unwrap();

            let ok = generate_thumbnail_file(&src_path, format, &tmp_path, &dst_path).unwrap();
            assert!(ok, "expected thumbnail for {name}");
            let thumb = image::open(&dst_path).unwrap().to_rgb8();
            assert_eq!(thumb.dimensions(), (512, 256));
        }
    }

    #[test]
    fn skips_thumbnail_for_oversized_pixel_header_and_corrupt_bytes() {
        let tmp = tempfile::tempdir().unwrap();

        // Craft a tiny PNG header declaring 10000x10000 = 100 MP (> 50 MP cap).
        let mut valid_png = Vec::new();
        RgbImage::new(1, 1)
            .write_to(&mut Cursor::new(&mut valid_png), ImageFormat::Png)
            .unwrap();
        // Patch IHDR width (bytes 16..20) and height (bytes 20..24) + recompute CRC (bytes 29..33).
        valid_png[16..20].copy_from_slice(&10_000u32.to_be_bytes());
        valid_png[20..24].copy_from_slice(&10_000u32.to_be_bytes());
        let crc = crc32_ieee(&valid_png[12..29]);
        valid_png[29..33].copy_from_slice(&crc.to_be_bytes());

        let bomb_src = tmp.path().join("bomb.png");
        let bomb_tmp = tmp.path().join(".tmp-bomb.thumb.jpg");
        let bomb_dst = tmp.path().join("bomb.thumb.jpg");
        std::fs::write(&bomb_src, &valid_png).unwrap();

        let res = generate_thumbnail_file(&bomb_src, ImageFormat::Png, &bomb_tmp, &bomb_dst);
        assert!(
            matches!(res, Ok(false) | Err(_)),
            "100 MP image must not produce a thumbnail"
        );
        assert!(!bomb_dst.exists());
        assert!(!bomb_tmp.exists());

        // Corrupt bytes return Err without leaving temp files.
        let bad_src = tmp.path().join("corrupt.jpg");
        let bad_tmp = tmp.path().join(".tmp-corrupt.thumb.jpg");
        let bad_dst = tmp.path().join("corrupt.thumb.jpg");
        std::fs::write(&bad_src, [0xff, 0xd8, 0xff, 0x00, 0x11, 0x22]).unwrap();
        assert!(generate_thumbnail_file(&bad_src, ImageFormat::Jpeg, &bad_tmp, &bad_dst).is_err());
        assert!(!bad_dst.exists());
        assert!(!bad_tmp.exists());
    }

    fn crc32_ieee(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }
}
