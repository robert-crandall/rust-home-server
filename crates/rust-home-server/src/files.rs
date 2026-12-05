use std::fs::OpenOptions;
use std::io::{self, BufReader, BufWriter, ErrorKind, Read as _, Seek as _, SeekFrom, Write as _};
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
const MAX_WEBP_CHUNKS: usize = 1024;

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

        // Pair blocking file creation with TempFileGuard inside one spawned task so a disconnect
        // while `open` is queued still unlinks the temp file once creation finishes.
        let create_path = tmp_path.clone();
        let (mut file, guard) = tokio::spawn(async move {
            let guard = TempFileGuard::new(create_path.clone());
            create_private_async(&create_path)
                .await
                .map(|file| (file, guard))
        })
        .await
        .map_err(|err| {
            tracing::error!(?err, "upload temp file creation task failed");
            ApiError::internal("failed to store uploaded file")
        })?
        .map_err(|err| {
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
        file.sync_all().await.map_err(|err| {
            tracing::error!(?err, "failed syncing uploaded file");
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

    let staged =
        staged.ok_or_else(|| ApiError::bad_request("missing required multipart field 'file'"))?;

    let content_type = sniff_content_type(&staged.sniff_buf);
    let thumb_tmp_path = store.temp_path(&thumbnail_name(&staged.storage_key));

    // Generate the thumbnail from the still-guarded temp file before renaming so a client
    // disconnect during semaphore wait or decoding cleans up both temp files automatically.
    let thumb_guard: Option<TempFileGuard> = if let Some(format) =
        thumbnailable_format(content_type)
    {
        let permit = store.inner.thumb_permits.clone().acquire_owned().await.ok();
        match permit {
            Some(permit) => {
                let src = staged.tmp_path.clone();
                let thumb_tmp = thumb_tmp_path.clone();
                match tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    generate_thumbnail_temp(&src, format, &thumb_tmp)
                })
                .await
                {
                    Ok(Ok(guard)) => guard,
                    Ok(Err(err)) => {
                        tracing::warn!(%err, content_type, "thumbnail generation failed; storing original without thumbnail");
                        None
                    }
                    Err(err) => {
                        tracing::warn!(
                            ?err,
                            "thumbnail worker task panicked; storing original without thumbnail"
                        );
                        None
                    }
                }
            }
            None => None,
        }
    } else {
        None
    };

    let size_i64 = i64::try_from(staged.size)
        .map_err(|_| ApiError::payload_too_large("file exceeds maximum upload size"))?;

    // Commit renames + DB insert in a detached task so a client disconnect mid-commit cannot
    // interrupt cleanup and leave an unowned file on disk.
    let commit_store = store.clone();
    let commit_pool = state.pool.clone();
    let user_id = user.id;
    let commit_handle = tokio::spawn(async move {
        let mut staged = staged;
        let final_path = commit_store.original_path(&staged.storage_key);
        tokio::fs::rename(&staged.tmp_path, &final_path)
            .await
            .map_err(|err| {
                tracing::error!(?err, "failed finalizing uploaded file");
                ApiError::internal("failed to store uploaded file")
            })?;
        staged.guard.disarm();

        let thumb_dst = commit_store.thumbnail_path(&staged.storage_key);
        let has_thumbnail = if let Some(mut tg) = thumb_guard {
            match tokio::fs::rename(&thumb_tmp_path, &thumb_dst).await {
                Ok(()) => {
                    tg.disarm();
                    true
                }
                Err(err) => {
                    tracing::warn!(
                        ?err,
                        "failed finalizing thumbnail; storing original without thumbnail"
                    );
                    false
                }
            }
        } else {
            false
        };

        sync_dir_best_effort(commit_store.dir()).await;

        let inserted = sqlx::query_as::<_, UploadedFile>(
            "INSERT INTO files (user_id, storage_key, filename, content_type, size, has_thumbnail)
             VALUES ($1, $2, $3, $4, $5, $6)
             RETURNING id, filename, content_type, size, has_thumbnail, created_at",
        )
        .bind(user_id)
        .bind(&staged.storage_key)
        .bind(&staged.filename)
        .bind(content_type)
        .bind(size_i64)
        .bind(has_thumbnail)
        .fetch_one(&commit_pool)
        .await;

        match inserted {
            Ok(file) => Ok(file),
            Err(err) => {
                tracing::error!(?err, "failed inserting uploaded file metadata");
                // Only unlink finalized blobs when Postgres rejected the INSERT or no connection
                // was acquired; transport errors may occur after autocommit succeeded.
                if matches!(
                    err,
                    sqlx::Error::Database(_) | sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed
                ) {
                    remove_file_best_effort(&final_path).await;
                    if has_thumbnail {
                        remove_file_best_effort(&thumb_dst).await;
                    }
                }
                Err(ApiError::internal("failed to store uploaded file"))
            }
        }
    });

    let uploaded = commit_handle.await.map_err(|err| {
        tracing::error!(?err, "upload commit task panicked");
        ApiError::internal("failed to store uploaded file")
    })??;

    Ok((StatusCode::CREATED, Json(uploaded)))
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
    let store = require_uploads(&state)?.clone();
    let pool = state.pool.clone();
    let user_id = user.id;

    // Detach metadata deletion + blob unlinks so a client disconnect mid-DELETE cannot skip
    // filesystem cleanup after Postgres commits the row deletion.
    tokio::spawn(async move {
        let Some(deleted) = sqlx::query_as::<_, DeletedFileRow>(
            "DELETE FROM files
             WHERE id = $1 AND user_id = $2
             RETURNING storage_key, has_thumbnail",
        )
        .bind(id)
        .bind(user_id)
        .fetch_optional(&pool)
        .await
        .map_err(|err| {
            tracing::error!(?err, "failed deleting file metadata");
            ApiError::internal("failed to delete file")
        })?
        else {
            return Err(ApiError::not_found("file not found"));
        };

        // Delete metadata first so crashes or unlink errors never leave a live DB row pointing at
        // missing files; best-effort unlink logs any filesystem failure for operator cleanup.
        remove_file_best_effort(&store.original_path(&deleted.storage_key)).await;
        if deleted.has_thumbnail {
            remove_file_best_effort(&store.thumbnail_path(&deleted.storage_key)).await;
        }

        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(|err| {
        tracing::error!(?err, "file delete task panicked");
        ApiError::internal("failed to delete file")
    })?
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

async fn sync_dir_best_effort(dir: &Path) {
    #[cfg(unix)]
    {
        let dir = dir.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || match std::fs::File::open(&dir) {
            Ok(handle) => {
                if let Err(err) = handle.sync_all() {
                    tracing::warn!(?err, path = %dir.display(), "failed syncing upload directory");
                }
            }
            Err(err) => {
                tracing::warn!(?err, path = %dir.display(), "failed opening upload directory for sync");
            }
        })
        .await;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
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
                .as_chunks::<4>()
                .0
                .iter()
                .any(|b| targets.contains(&b))
    };

    if has_brand(&[
        b"heic", b"heix", b"hevc", b"hevx", b"heim", b"heis", b"hevm", b"hevs", b"mif1", b"msf1",
    ]) {
        return Some("image/heic");
    }
    if major == b"qt  " {
        return Some("video/quicktime");
    }
    if has_brand(&[b"M4A "]) {
        return Some("audio/mp4");
    }
    if has_brand(&[b"isom", b"iso2", b"mp41", b"mp42", b"M4V "]) {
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
/// into `thumb_tmp_path`, returning an armed `TempFileGuard` on success.
///
/// Honors JPEG EXIF orientation (`1..=8`) and enforces pixel (`<= 50 MP`), dimension, and
/// decoded-buffer (`<= 256 MiB`) caps before allocating pixel buffers. Returns `Ok(None)`
/// without failing the upload when an image exceeds those safety caps.
fn generate_thumbnail_temp(
    src_path: &Path,
    format: ImageFormat,
    thumb_tmp_path: &Path,
) -> Result<Option<TempFileGuard>, String> {
    let mut file = std::fs::File::open(src_path).map_err(|err| format!("open original: {err}"))?;
    if format == ImageFormat::WebP {
        if !validate_webp_bounds(&mut file)? {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(0))
            .map_err(|err| format!("rewind webp: {err}"))?;
    }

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
        return Ok(None);
    }

    // `DynamicImage::from_decoder` allocates `decoder.total_bytes()` directly without checking
    // `Limits::max_alloc`, so enforce the output buffer cap explicitly before decoding.
    let decoded_bytes = decoder.total_bytes();
    if decoded_bytes == 0 || decoded_bytes > MAX_THUMB_ALLOC_BYTES {
        tracing::warn!(
            width,
            height,
            decoded_bytes,
            "skipping thumbnail for image exceeding decoded byte budget"
        );
        return Ok(None);
    }

    let orientation = if format == ImageFormat::Jpeg {
        decoder.orientation().unwrap_or(Orientation::NoTransforms)
    } else {
        Orientation::NoTransforms
    };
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

    let guard = TempFileGuard::new(thumb_tmp_path.to_path_buf());
    let tmp_file =
        create_private_sync(thumb_tmp_path).map_err(|err| format!("create thumb temp: {err}"))?;
    let mut writer = BufWriter::new(tmp_file);
    let encoder = JpegEncoder::new_with_quality(&mut writer, THUMB_JPEG_QUALITY);
    rgb.write_with_encoder(encoder)
        .map_err(|err| format!("encode jpeg thumb: {err}"))?;
    writer
        .flush()
        .map_err(|err| format!("flush jpeg thumb: {err}"))?;
    writer
        .get_ref()
        .sync_all()
        .map_err(|err| format!("sync jpeg thumb: {err}"))?;
    drop(writer);

    Ok(Some(guard))
}

/// Validates WebP RIFF chunk extents and inner VP8/VP8L/ANMF frame dimensions before handing
/// the file to `image-webp`, whose wrapper does not forward `Limits::max_alloc` and allocates
/// inner VP8 frame buffers before comparing them against the VP8X canvas size.
fn validate_webp_bounds(file: &mut std::fs::File) -> Result<bool, String> {
    let file_len = file
        .metadata()
        .map_err(|err| format!("stat webp: {err}"))?
        .len();
    if file_len < 12 {
        return Err("truncated webp header".to_string());
    }
    let mut header = [0u8; 12];
    file.read_exact(&mut header)
        .map_err(|err| format!("read webp header: {err}"))?;
    if &header[0..4] != b"RIFF" || &header[8..12] != b"WEBP" {
        return Err("invalid webp header".to_string());
    }
    let riff_end = 8u64.saturating_add(u64::from(u32::from_le_bytes([
        header[4], header[5], header[6], header[7],
    ])));
    if riff_end > file_len {
        return Err("webp RIFF size exceeds file length".to_string());
    }
    // Scan all the way to EOF (not just `riff_end`) because `image-webp` scans past a short RIFF
    // length header when locating VP8/VP8L chunks.
    let mut chunks_seen = 0usize;
    validate_webp_chunks(file, 12, file_len, 0, &mut chunks_seen)
}

fn validate_webp_chunks(
    file: &mut std::fs::File,
    mut pos: u64,
    end: u64,
    depth: u8,
    chunks_seen: &mut usize,
) -> Result<bool, String> {
    if depth > 1 {
        return Ok(true);
    }
    let mut expect_vp8 = false;
    while pos < end {
        *chunks_seen += 1;
        if *chunks_seen > MAX_WEBP_CHUNKS {
            return Ok(false);
        }
        if end - pos < 8 {
            return Err("truncated webp chunk header".to_string());
        }
        file.seek(SeekFrom::Start(pos))
            .map_err(|err| format!("seek webp chunk: {err}"))?;
        let mut hdr = [0u8; 8];
        file.read_exact(&mut hdr)
            .map_err(|err| format!("read webp chunk header: {err}"))?;
        let tag = &hdr[0..4];
        let chunk_len = u64::from(u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]));
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(chunk_len) else {
            return Err("webp chunk length overflow".to_string());
        };
        if data_end > end {
            return Err("webp chunk exceeds container length".to_string());
        }

        // Inside ANMF, `image-webp` passes whatever chunk follows `ALPH` straight to the VP8
        // decoder regardless of its FourCC, so require `VP8 ` immediately after `ALPH`.
        if expect_vp8 && tag != b"VP8 " {
            return Err("expected VP8 chunk after ALPH inside ANMF".to_string());
        }
        expect_vp8 = false;

        match tag {
            b"VP8 " => {
                if chunk_len < 10 {
                    return Err("truncated VP8 frame".to_string());
                }
                let mut vp8 = [0u8; 10];
                file.read_exact(&mut vp8)
                    .map_err(|err| format!("read VP8 header: {err}"))?;
                if (vp8[0] & 1) == 0 && vp8[3..6] == [0x9d, 0x01, 0x2a] {
                    let w = u32::from(u16::from_le_bytes([vp8[6], vp8[7]]) & 0x3fff);
                    let h = u32::from(u16::from_le_bytes([vp8[8], vp8[9]]) & 0x3fff);
                    if !dimensions_within_thumb_budget(w, h) {
                        return Ok(false);
                    }
                }
            }
            b"VP8L" => {
                if chunk_len < 5 {
                    return Err("truncated VP8L frame".to_string());
                }
                let mut vp8l = [0u8; 5];
                file.read_exact(&mut vp8l)
                    .map_err(|err| format!("read VP8L header: {err}"))?;
                if vp8l[0] == 0x2f {
                    let bits = u32::from_le_bytes([vp8l[1], vp8l[2], vp8l[3], vp8l[4]]);
                    let w = (bits & 0x3fff) + 1;
                    let h = ((bits >> 14) & 0x3fff) + 1;
                    if !dimensions_within_thumb_budget(w, h) {
                        return Ok(false);
                    }
                }
            }
            b"ANMF" if depth == 0 => {
                if chunk_len < 16 {
                    return Err("truncated ANMF chunk".to_string());
                }
                let mut anmf = [0u8; 16];
                file.read_exact(&mut anmf)
                    .map_err(|err| format!("read ANMF header: {err}"))?;
                let w = u32::from_le_bytes([anmf[6], anmf[7], anmf[8], 0]) + 1;
                let h = u32::from_le_bytes([anmf[9], anmf[10], anmf[11], 0]) + 1;
                if !dimensions_within_thumb_budget(w, h) {
                    return Ok(false);
                }
                if !validate_webp_chunks(file, data_start + 16, data_end, depth + 1, chunks_seen)? {
                    return Ok(false);
                }
            }
            b"ALPH" => expect_vp8 = depth > 0,
            _ if depth > 0 => {
                return Err("unexpected subchunk inside ANMF".to_string());
            }
            _ => {}
        }

        // RIFF chunks are padded to an even byte boundary.
        let padded_len = chunk_len.saturating_add(chunk_len & 1);
        pos = data_start.saturating_add(padded_len);
    }
    if expect_vp8 {
        return Err("missing VP8 chunk after ALPH inside ANMF".to_string());
    }
    Ok(true)
}

fn dimensions_within_thumb_budget(width: u32, height: u32) -> bool {
    if width == 0 || height == 0 || width > MAX_THUMB_DIMENSION || height > MAX_THUMB_DIMENSION {
        return false;
    }
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    pixels <= MAX_THUMB_PIXELS && pixels.saturating_mul(4) <= MAX_THUMB_ALLOC_BYTES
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
            use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
            let ro_dir = tmp.path().join("readonly");
            std::fs::create_dir(&ro_dir).unwrap();
            let creator_uid = std::fs::metadata(&ro_dir).unwrap().uid();
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let opened = UploadStore::open_optional(Some(&ro_dir), 1024);
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            // Root ignores 0555 permissions on POSIX; only assert when non-root.
            if creator_uid != 0 {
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
        assert_eq!(
            sniff_content_type(b"\x00\x00\x00\x18ftypM4A \x00\x00\x00\x00isommp42"),
            "audio/mp4"
        );
        assert_eq!(
            sniff_content_type(b"\x00\x00\x00\x18ftypisom\x00\x00\x00\x00isommp42"),
            "video/mp4"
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
        std::fs::write(&src, &exif_jpeg).unwrap();

        let guard = generate_thumbnail_temp(&src, ImageFormat::Jpeg, &thumb_tmp)
            .unwrap()
            .expect("expected JPEG thumbnail");

        let decoded = image::open(&thumb_tmp).unwrap().to_rgb8();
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
        drop(guard);
        assert!(
            !thumb_tmp.exists(),
            "dropping armed TempFileGuard must unlink temp thumb"
        );

        // 2. Transparent PNG (60x40, smaller than 512 so not upscaled) composites over white.
        let mut png_img: RgbaImage = ImageBuffer::from_pixel(60, 40, Rgba([0, 0, 0, 0]));
        png_img.put_pixel(30, 20, Rgba([200, 0, 0, 255]));
        let png_src = tmp.path().join("alpha.png");
        let png_thumb_tmp = tmp.path().join(".tmp-alpha.thumb.jpg");
        png_img.save(&png_src).unwrap();

        let _png_guard = generate_thumbnail_temp(&png_src, ImageFormat::Png, &png_thumb_tmp)
            .unwrap()
            .expect("expected PNG thumbnail");
        let decoded_png_thumb = image::open(&png_thumb_tmp).unwrap().to_rgb8();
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
            let sample = RgbImage::from_pixel(640, 320, image::Rgb([40, 160, 80]));
            let mut buf = Vec::new();
            sample.write_to(&mut Cursor::new(&mut buf), format).unwrap();
            std::fs::write(&src_path, &buf).unwrap();

            let _guard = generate_thumbnail_temp(&src_path, format, &tmp_path)
                .unwrap()
                .unwrap_or_else(|| panic!("expected thumbnail for {name}"));
            let thumb = image::open(&tmp_path).unwrap().to_rgb8();
            assert_eq!(thumb.dimensions(), (512, 256));
        }
    }

    #[test]
    fn skips_thumbnail_for_oversized_pixel_header_webp_bombs_and_corrupt_bytes() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Tiny PNG header declaring 10000x10000 = 100 MP (> 50 MP cap).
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
        std::fs::write(&bomb_src, &valid_png).unwrap();

        let res = generate_thumbnail_temp(&bomb_src, ImageFormat::Png, &bomb_tmp);
        assert!(
            matches!(res, Ok(None) | Err(_)),
            "100 MP image must not produce a thumbnail"
        );
        assert!(!bomb_tmp.exists());

        // 2. Tiny 16-bit RGBA PNG declaring 7000x7000 (49 MP <= 50 MP, but 392 MB > 256 MiB cap).
        let mut rgba16_png = Vec::new();
        image::ImageBuffer::<image::Rgba<u16>, Vec<u16>>::new(1, 1)
            .write_to(&mut Cursor::new(&mut rgba16_png), ImageFormat::Png)
            .unwrap();
        rgba16_png[16..20].copy_from_slice(&7_000u32.to_be_bytes());
        rgba16_png[20..24].copy_from_slice(&7_000u32.to_be_bytes());
        let crc = crc32_ieee(&rgba16_png[12..29]);
        rgba16_png[29..33].copy_from_slice(&crc.to_be_bytes());

        let rgba16_src = tmp.path().join("rgba16-bomb.png");
        let rgba16_tmp = tmp.path().join(".tmp-rgba16-bomb.thumb.jpg");
        std::fs::write(&rgba16_src, &rgba16_png).unwrap();
        assert!(
            matches!(
                generate_thumbnail_temp(&rgba16_src, ImageFormat::Png, &rgba16_tmp),
                Ok(None) | Err(_)
            ),
            "392 MB RGBA16 PNG must not bypass the 256 MiB decoded byte cap"
        );
        assert!(!rgba16_tmp.exists());

        // 3. Hostile WebP with 1x1 VP8X canvas + inner VP8 keyframe declaring 16383x16383 (268 MP).
        let mut webp_vp8_bomb = Vec::new();
        let mut payload = Vec::new();
        payload.extend_from_slice(b"WEBP");
        // VP8X chunk (10 bytes): flags=0, width-1=0 (1px), height-1=0 (1px).
        payload.extend_from_slice(b"VP8X");
        payload.extend_from_slice(&10u32.to_le_bytes());
        payload.extend_from_slice(&[0u8; 10]);
        // VP8 chunk (10 bytes): keyframe start code 9d 01 2a + 16383x16383.
        payload.extend_from_slice(b"VP8 ");
        payload.extend_from_slice(&10u32.to_le_bytes());
        payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x9d, 0x01, 0x2a]);
        payload.extend_from_slice(&16_383u16.to_le_bytes());
        payload.extend_from_slice(&16_383u16.to_le_bytes());
        webp_vp8_bomb.extend_from_slice(b"RIFF");
        webp_vp8_bomb.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
        webp_vp8_bomb.extend_from_slice(&payload);

        let webp_src = tmp.path().join("vp8-bomb.webp");
        let webp_tmp = tmp.path().join(".tmp-vp8-bomb.thumb.jpg");
        std::fs::write(&webp_src, &webp_vp8_bomb).unwrap();
        assert!(
            matches!(
                generate_thumbnail_temp(&webp_src, ImageFormat::WebP, &webp_tmp),
                Ok(None)
            ),
            "mismatched oversized inner VP8 frame must be skipped before decoding"
        );
        assert!(!webp_tmp.exists());

        // 3b. Same VP8 bomb with RIFF size artificially shortened to 22 (covering only VP8X) so
        //     the oversized VP8 chunk sits in trailing bytes that image-webp still scans.
        let mut short_riff_bomb = webp_vp8_bomb.clone();
        short_riff_bomb[4..8].copy_from_slice(&22u32.to_le_bytes());
        let short_riff_src = tmp.path().join("vp8-short-riff-bomb.webp");
        let short_riff_tmp = tmp.path().join(".tmp-vp8-short-riff-bomb.thumb.jpg");
        std::fs::write(&short_riff_src, &short_riff_bomb).unwrap();
        assert!(
            matches!(
                generate_thumbnail_temp(&short_riff_src, ImageFormat::WebP, &short_riff_tmp),
                Ok(None)
            ),
            "oversized VP8 chunk trailing a short RIFF header must be skipped before decoding"
        );
        assert!(!short_riff_tmp.exists());

        // 3c. Animated WebP with non-VP8 subchunk tag (unknown or spoofed recognized tag) or
        //     missing VP8 chunk following ALPH inside ANMF (image-webp passes any post-ALPH chunk
        //     to VP8 decoding without checking its FourCC).
        for spoofed_tag in [Some(b"JUNK"), Some(b"VP8L"), Some(b"ALPH"), None] {
            let mut anmf_payload = Vec::new();
            anmf_payload.extend_from_slice(&[0u8; 16]); // 1x1 frame at (0, 0)
            anmf_payload.extend_from_slice(b"ALPH");
            anmf_payload.extend_from_slice(&2u32.to_le_bytes());
            anmf_payload.extend_from_slice(&[0x00, 0xff]); // 1-pixel uncompressed alpha
            if let Some(tag) = spoofed_tag {
                anmf_payload.extend_from_slice(tag);
                anmf_payload.extend_from_slice(&10u32.to_le_bytes());
                anmf_payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x9d, 0x01, 0x2a]);
                anmf_payload.extend_from_slice(&16_383u16.to_le_bytes());
                anmf_payload.extend_from_slice(&16_383u16.to_le_bytes());
            }

            let mut anmf_body = Vec::new();
            anmf_body.extend_from_slice(b"WEBP");
            anmf_body.extend_from_slice(b"VP8X");
            anmf_body.extend_from_slice(&10u32.to_le_bytes());
            anmf_body.extend_from_slice(&[0x12, 0, 0, 0, 0, 0, 0, 0, 0, 0]); // alpha + animation, 1x1
            anmf_body.extend_from_slice(b"ANMF");
            anmf_body.extend_from_slice(&u32::try_from(anmf_payload.len()).unwrap().to_le_bytes());
            anmf_body.extend_from_slice(&anmf_payload);

            let mut anmf_bomb = Vec::new();
            anmf_bomb.extend_from_slice(b"RIFF");
            anmf_bomb.extend_from_slice(&u32::try_from(anmf_body.len()).unwrap().to_le_bytes());
            anmf_bomb.extend_from_slice(&anmf_body);

            let label = spoofed_tag.map_or("missing", |t| std::str::from_utf8(t).unwrap());
            let anmf_src = tmp.path().join(format!("anmf-alph-{label}.webp"));
            let anmf_tmp = tmp.path().join(format!(".tmp-anmf-alph-{label}.thumb.jpg"));
            std::fs::write(&anmf_src, &anmf_bomb).unwrap();
            assert!(
                generate_thumbnail_temp(&anmf_src, ImageFormat::WebP, &anmf_tmp).is_err(),
                "post-ALPH {label} inside ANMF must be rejected before decoding"
            );
            assert!(!anmf_tmp.exists());
        }

        // 4. Hostile WebP declaring an EXIF chunk extending past EOF must be rejected without allocating.
        let mut webp_exif_bomb = Vec::new();
        webp_exif_bomb.extend_from_slice(b"RIFF");
        webp_exif_bomb.extend_from_slice(&28u32.to_le_bytes());
        webp_exif_bomb.extend_from_slice(b"WEBP");
        webp_exif_bomb.extend_from_slice(b"VP8X");
        webp_exif_bomb.extend_from_slice(&10u32.to_le_bytes());
        webp_exif_bomb.extend_from_slice(&[0x08, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        webp_exif_bomb.extend_from_slice(b"EXIF");
        webp_exif_bomb.extend_from_slice(&(1024u32 * 1024 * 1024).to_le_bytes());

        let webp_exif_src = tmp.path().join("exif-bomb.webp");
        let webp_exif_tmp = tmp.path().join(".tmp-exif-bomb.thumb.jpg");
        std::fs::write(&webp_exif_src, &webp_exif_bomb).unwrap();
        assert!(
            generate_thumbnail_temp(&webp_exif_src, ImageFormat::WebP, &webp_exif_tmp).is_err()
        );
        assert!(!webp_exif_tmp.exists());

        // 5. Corrupt bytes return Err without leaving temp files.
        let bad_src = tmp.path().join("corrupt.jpg");
        let bad_tmp = tmp.path().join(".tmp-corrupt.thumb.jpg");
        std::fs::write(&bad_src, [0xff, 0xd8, 0xff, 0x00, 0x11, 0x22]).unwrap();
        assert!(generate_thumbnail_temp(&bad_src, ImageFormat::Jpeg, &bad_tmp).is_err());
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
