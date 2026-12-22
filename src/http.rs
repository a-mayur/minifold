use std::path::Path as FsPath;

use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::AppState;
use crate::admin;
use crate::auth;
use crate::error::{AppError, ErrorCode, human_bytes};
use crate::jobs::JobState;
use crate::level::Level;
use crate::storage::{FREE_SPACE_FACTOR, remove_if_exists};

const INDEX_HTML: &str = include_str!("../web/index.html");
const ADMIN_HTML: &str = include_str!("../web/admin.html");
const APP_JS: &str = include_str!("../web/app.js");
const ADMIN_JS: &str = include_str!("../web/admin.js");
const APP_CSS: &str = include_str!("../web/app.css");
const THEME_JS: &str = include_str!("../web/theme.js");
const ICONS_JS: &str = include_str!("../web/icons.js");
const ROBOTO_400: &[u8] = include_bytes!("../web/fonts/roboto-400.woff2");
const ROBOTO_500: &[u8] = include_bytes!("../web/fonts/roboto-500.woff2");
const ICON_PNG: &[u8] = include_bytes!("../unraid/icon.png");

pub fn router(app: AppState) -> Router {
    let user_api = Router::new()
        .route("/config", get(config))
        .route("/jobs", post(create_job).layer(DefaultBodyLimit::disable()))
        .route("/jobs/{id}", get(job_status).delete(abort_job))
        .route("/jobs/{id}/download", get(download))
        .route_layer(middleware::from_fn_with_state(app.clone(), auth::require_user));

    let admin_api = Router::new()
        .route("/settings", get(admin::get_settings).put(admin::put_settings))
        .route("/restart", post(admin::restart))
        .route_layer(middleware::from_fn_with_state(app.clone(), auth::require_admin));

    const HTML: &str = "text/html; charset=utf-8";
    const JS: &str = "text/javascript; charset=utf-8";
    Router::new()
        .route("/", get(|| async { static_file(INDEX_HTML, HTML) }))
        .route("/admin", get(|| async { static_file(ADMIN_HTML, HTML) }))
        .route("/app.js", get(|| async { static_file(APP_JS, JS) }))
        .route("/admin.js", get(|| async { static_file(ADMIN_JS, JS) }))
        .route("/app.css", get(|| async { static_file(APP_CSS, "text/css; charset=utf-8") }))
        .route("/theme.js", get(|| async { static_file(THEME_JS, JS) }))
        .route("/icons.js", get(|| async { static_file(ICONS_JS, JS) }))
        .route("/palettes.css", get(|| async { static_file(crate::theme::palettes_css(), "text/css; charset=utf-8") }))
        .route("/theme.css", get(theme_css))
        .route("/fonts/roboto-400.woff2", get(|| async { static_bytes(ROBOTO_400, "font/woff2") }))
        .route("/fonts/roboto-500.woff2", get(|| async { static_bytes(ROBOTO_500, "font/woff2") }))
        .route("/icon.png", get(|| async { static_bytes(ICON_PNG, "image/png") }))
        .route("/healthz", get(|| async { "ok" }))
        .route("/api/login", post(user_login))
        .route("/api/logout", post(|| async { logout(auth::USER_COOKIE) }))
        .route("/api/admin/login", post(admin_login))
        .route("/api/admin/logout", post(|| async { logout(auth::ADMIN_COOKIE) }))
        .nest("/api/admin", admin_api)
        .nest("/api", user_api)
        .fallback(|| async { AppError::new(ErrorCode::NotFound, "Not found.") })
        .layer(middleware::from_fn(same_site_only))
        .layer(middleware::from_fn(security_headers))
        .with_state(app)
}

/// Public, so the sign-in page is themed too. Read from the saved settings: theme changes apply at once.
async fn theme_css(State(app): State<AppState>) -> Response {
    let css = crate::theme::theme_css(&app.saved_settings.lock().expect("settings lock poisoned"));
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")], css).into_response()
}

fn static_bytes(body: &'static [u8], content_type: &'static str) -> Response {
    ([(header::CONTENT_TYPE, content_type), (header::CACHE_CONTROL, "max-age=86400")], body).into_response()
}

fn static_file(body: &'static str, content_type: &'static str) -> Response {
    ([(header::CONTENT_TYPE, content_type), (header::CACHE_CONTROL, "no-cache")], body).into_response()
}

/// Refuses changes a browser sends on behalf of another site (CSRF). With sign-in off there is
/// no cookie to stop a form on any web page from posting here. API clients send no such header.
async fn same_site_only(req: Request, next: Next) -> Response {
    let cross = req.headers().get("sec-fetch-site").is_some_and(|v| v != "same-origin" && v != "none");
    if cross && !matches!(*req.method(), axum::http::Method::GET | axum::http::Method::HEAD) {
        return AppError::new(ErrorCode::Forbidden, "Requests from other websites aren't allowed.").into_response();
    }
    next.run(req).await
}

/// The browser may only load resources from this server: nothing reaches third parties.
async fn security_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; form-action 'self'; base-uri 'none'",
        ),
    );
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    res
}

#[derive(Deserialize)]
struct LoginBody {
    token: String,
}

async fn user_login(State(app): State<AppState>, body: Bytes) -> Result<Response, AppError> {
    login(&body, app.config.auth_token.as_deref(), auth::USER_COOKIE, "That access token is wrong.").await
}

async fn admin_login(State(app): State<AppState>, body: Bytes) -> Result<Response, AppError> {
    login(&body, app.config.admin_token.as_deref(), auth::ADMIN_COOKIE, "That admin token is wrong.").await
}

/// `expected` is `None` when sign-in is off: then there is nothing to check.
async fn login(body: &[u8], expected: Option<&str>, cookie: &str, wrong: &str) -> Result<Response, AppError> {
    let Some(expected) = expected else { return Ok(StatusCode::NO_CONTENT.into_response()) };
    let body: LoginBody = serde_json::from_slice(body)
        .map_err(|_| AppError::new(ErrorCode::InvalidRequest, "Expected JSON like {\"token\": \"...\"}."))?;
    if !auth::tokens_match(body.token.as_bytes(), expected.as_bytes()) {
        // Tokens may be short; slow down guessing (parallel requests still get through faster).
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        return Err(AppError::new(ErrorCode::Unauthorized, wrong));
    }
    let mut res = StatusCode::NO_CONTENT.into_response();
    res.headers_mut().insert(header::SET_COOKIE, auth::session_cookie(cookie, expected));
    Ok(res)
}

fn logout(cookie: &str) -> Response {
    let mut res = StatusCode::NO_CONTENT.into_response();
    res.headers_mut().insert(header::SET_COOKIE, auth::clear_cookie(cookie));
    res
}

async fn config(State(app): State<AppState>) -> Json<serde_json::Value> {
    let s = &app.settings;
    Json(json!({
        "sign_in": app.config.auth_token.is_some(),
        "max_upload_bytes": s.max_upload_bytes(),
        "delete_originals_after_job": s.delete_originals_after_job,
        "original_retention_minutes": s.original_retention_minutes,
        "output_retention_minutes": s.output_retention_minutes,
        "delete_after_download": s.delete_after_download,
        "strip_metadata": s.strip_metadata,
    }))
}

#[derive(Deserialize)]
struct UploadParams {
    name: Option<String>,
    level: Option<String>,
    method: Option<String>,
}

/// Upload one file as the raw request body: `POST /api/jobs?name=<file name>&level=<level>[&method=fast]`.
async fn create_job(
    State(app): State<AppState>,
    Query(params): Query<UploadParams>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<crate::jobs::Job>), AppError> {
    let file_name = clean_file_name(params.name.as_deref().unwrap_or(""))?;
    let level: Level = params
        .level
        .as_deref()
        .ok_or_else(|| AppError::new(ErrorCode::InvalidLevel, "Choose a compression level."))?
        .parse()?;
    let fast = match params.method.as_deref() {
        None | Some("standard") => false,
        Some("fast") => true,
        Some(other) => {
            return Err(AppError::new(ErrorCode::InvalidRequest, format!("Unknown method {other:?}. Use \"standard\" or \"fast\".")));
        }
    };

    let max = app.settings.max_upload_bytes();
    if let Some(len) = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse::<u64>().ok()) {
        if len > max {
            return Err(too_large(Some(len), max));
        }
        check_free_space(&app, len)?;
    }

    let id = Uuid::new_v4();
    let path = app.storage.upload_path(id);
    let size = match save_body(body, &path, max).await {
        Ok(size) => size,
        Err(e) => {
            discard(&path).await;
            return Err(e);
        }
    };
    if size == 0 {
        discard(&path).await;
        return Err(AppError::new(ErrorCode::EmptyFile, "This file is empty, so there's nothing to compress."));
    }

    tracing::info!(job = %id, size, "upload received");
    let job = app.jobs.submit(id, file_name, level, fast, size);
    Ok((StatusCode::ACCEPTED, Json(job)))
}

async fn job_status(State(app): State<AppState>, Path(id): Path<Uuid>) -> Result<Json<crate::jobs::Job>, AppError> {
    app.jobs.get(id).map(Json).ok_or_else(gone)
}

/// Aborts a queued or running job (or removes a finished one) and deletes its files now.
async fn abort_job(State(app): State<AppState>, Path(id): Path<Uuid>) -> Result<StatusCode, AppError> {
    if !app.jobs.forget(id) {
        return Err(gone());
    }
    tracing::info!(job = %id, "deleted by the user");
    Ok(StatusCode::NO_CONTENT)
}

async fn download(State(app): State<AppState>, Path(id): Path<Uuid>) -> Result<Response, AppError> {
    let job = app.jobs.get(id).ok_or_else(gone)?;
    match job.state {
        JobState::Done { .. } => {}
        JobState::Queued | JobState::Running { .. } => {
            return Err(AppError::new(ErrorCode::NotReady, "Still compressing. Try again when it's done."));
        }
        JobState::Failed { .. } => {
            return Err(AppError::new(ErrorCode::NotReady, "This file failed to compress, so there's nothing to download."));
        }
    }
    let file = tokio::fs::File::open(app.storage.output_path(id)).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound { gone() } else { AppError::io(&e) }
    })?;
    let len = file.metadata().await.map_err(|e| AppError::io(&e))?.len();
    let name = job.download_name.expect("finished job always has a download name");

    let stream = ReaderStream::new(file);
    let body = if app.settings.delete_after_download {
        // Delete once the last byte has been read for sending. hyper stops polling the body
        // after Content-Length bytes, so an end-of-stream hook would never run.
        // An aborted download never reaches `len`, so the file is kept.
        let jobs = std::sync::Arc::clone(&app.jobs);
        let mut sent = 0u64;
        Body::from_stream(stream.map(move |chunk| {
            if let Ok(bytes) = &chunk {
                sent += bytes.len() as u64;
                if sent == len {
                    tracing::info!(job = %id, "downloaded; deleting (delete after download is on)");
                    jobs.forget(id);
                }
            }
            chunk
        }))
    } else {
        Body::from_stream(stream)
    };

    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream")),
            (header::CONTENT_LENGTH, HeaderValue::from(len)),
            (header::CONTENT_DISPOSITION, content_disposition(&name)),
        ],
        body,
    )
        .into_response())
}

/// Streams the request body to disk, enforcing the size limit while reading.
async fn save_body(body: Body, path: &FsPath, max: u64) -> Result<u64, AppError> {
    let mut file = tokio::fs::File::create(path).await.map_err(|e| AppError::io(&e))?;
    let mut stream = body.into_data_stream();
    let mut size: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| {
            AppError::new(ErrorCode::UploadInterrupted, "The upload was interrupted. Check your connection and try again.")
        })?;
        size += chunk.len() as u64;
        if size > max {
            return Err(too_large(None, max));
        }
        file.write_all(&chunk).await.map_err(|e| AppError::io(&e))?;
    }
    file.flush().await.map_err(|e| AppError::io(&e))?;
    Ok(size)
}

async fn discard(path: &FsPath) {
    let path = path.to_owned();
    if let Ok(Err(e)) = tokio::task::spawn_blocking(move || remove_if_exists(&path)).await {
        tracing::error!("cannot delete rejected upload: {e}");
    }
}

/// The data folder is often shared with other apps (Unraid's cache pool): don't fill it.
/// shortcut: checked when each upload starts, so uploads running at the same time aren't reserved; add a reservation counter if many people upload at once.
fn check_free_space(app: &AppState, len: u64) -> Result<(), AppError> {
    let free = app.storage.free_space().map_err(|e| AppError::io(&e))?;
    let needed = (len as f64 * FREE_SPACE_FACTOR) as u64;
    if free < needed {
        return Err(AppError::new(
            ErrorCode::DiskFull,
            format!("The server doesn't have room for this file right now: {} free, {} needed.", human_bytes(free), human_bytes(needed)),
        ));
    }
    Ok(())
}

fn too_large(size: Option<u64>, max: u64) -> AppError {
    let message = match size {
        Some(size) => format!("This file is {} and the limit on this server is {}.", human_bytes(size), human_bytes(max)),
        None => format!("This file is larger than the {} limit on this server.", human_bytes(max)),
    };
    AppError::new(ErrorCode::FileTooLarge, message)
}

fn gone() -> AppError {
    AppError::new(ErrorCode::NotFound, "This file was deleted by the server's retention policy, or never existed.")
}

/// Keeps only the base name and rejects names that can't be shown or saved safely.
fn clean_file_name(raw: &str) -> Result<String, AppError> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if base.is_empty() || base == "." || base == ".." {
        return Err(AppError::new(ErrorCode::MissingFilename, "The upload is missing a file name."));
    }
    if base.chars().any(char::is_control) || base.len() > 255 {
        return Err(AppError::new(
            ErrorCode::MissingFilename,
            "The file name is too long or contains invalid characters. Rename the file and try again.",
        ));
    }
    Ok(base.to_string())
}

/// `attachment` header with an ASCII fallback and the exact UTF-8 name (RFC 6266 / 5987).
fn content_disposition(name: &str) -> HeaderValue {
    let ascii: String = name
        .chars()
        .map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' { c } else { '_' })
        .collect();
    let encoded: String = name
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }
        })
        .collect();
    HeaderValue::from_str(&format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}"))
        .expect("header value contains only visible ASCII")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;
    use tower::ServiceExt;

    fn app(name: &str, token: Option<&str>, settings: crate::settings::Settings) -> Router {
        let dir = std::env::temp_dir().join(format!("minifold-http-{}-{name}", std::process::id()));
        let storage = crate::storage::Storage::prepare(&dir.join("data"), 1).unwrap();
        let policy = crate::jobs::Policy {
            delete_originals_after_job: true,
            original_retention: std::time::Duration::from_secs(3600),
            output_retention: std::time::Duration::from_secs(3600),
        };
        let jobs = crate::jobs::Jobs::new(1, storage.clone(), policy, true, crate::engines::Hw::Off);
        router(std::sync::Arc::new(crate::App {
            config: crate::config::Config {
                auth_token: token.map(str::to_string),
                admin_token: token.map(str::to_string),
                data_dir: dir.join("data"),
                config_dir: dir.join("config"),
                bind: "127.0.0.1:0".parse().unwrap(),
            },
            saved_settings: std::sync::Mutex::new(settings.clone()),
            settings,
            storage,
            jobs: std::sync::Arc::new(jobs),
            hw_detected: vec![],
            shutdown: std::sync::Arc::new(tokio::sync::Notify::new()),
        }))
    }

    async fn status(app: &Router, method: Method, uri: &str, headers: &[(&str, &str)]) -> StatusCode {
        let mut req = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        app.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap().status()
    }

    #[tokio::test]
    async fn every_api_route_needs_the_token() {
        let app = app("auth", Some("secret"), crate::settings::Settings::defaults());
        let id = Uuid::new_v4();
        for (method, uri) in [
            (Method::GET, "/api/config".to_string()),
            (Method::POST, "/api/jobs?name=a.txt&level=low".to_string()),
            (Method::GET, format!("/api/jobs/{id}")),
            (Method::DELETE, format!("/api/jobs/{id}")),
            (Method::GET, format!("/api/jobs/{id}/download")),
            (Method::GET, "/api/admin/settings".to_string()),
            (Method::PUT, "/api/admin/settings".to_string()),
            (Method::POST, "/api/admin/restart".to_string()),
        ] {
            assert_eq!(status(&app, method.clone(), &uri, &[]).await, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
        let ok = status(&app, Method::GET, "/api/config", &[("authorization", "Bearer secret")]).await;
        assert_eq!(ok, StatusCode::OK);
    }

    #[tokio::test]
    async fn uploads_larger_than_the_free_space_are_refused() {
        let settings = crate::settings::Settings { max_upload_gb: 1024, ..crate::settings::Settings::defaults() };
        let app = app("space", None, settings);
        // 1000 GB is within the limit but far more than any test machine has free.
        let len = (1000u64 << 30).to_string();
        let got = status(&app, Method::POST, "/api/jobs?name=a.txt&level=low", &[("content-length", len.as_str())]).await;
        assert_eq!(got, StatusCode::INSUFFICIENT_STORAGE);
    }

    #[tokio::test]
    async fn a_wrong_token_is_answered_slowly() {
        let app = app("slow", Some("secret"), crate::settings::Settings::defaults());
        let req = || {
            Request::post("/api/login").body(Body::from(r#"{"token":"guess"}"#)).unwrap()
        };
        let start = std::time::Instant::now();
        let res = app.clone().oneshot(req()).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert!(start.elapsed() >= std::time::Duration::from_millis(900), "took {:?}", start.elapsed());
    }

    #[tokio::test]
    async fn other_sites_cannot_send_changes_when_sign_in_is_off() {
        let app = app("csrf", None, crate::settings::Settings::defaults());
        let cross = [("sec-fetch-site", "cross-site")];
        assert_eq!(status(&app, Method::POST, "/api/admin/restart", &cross).await, StatusCode::FORBIDDEN);
        assert_eq!(status(&app, Method::POST, "/api/jobs?name=a.txt&level=low", &cross).await, StatusCode::FORBIDDEN);
        // The page itself, API clients without the header, and plain page loads still work.
        let gone = format!("/api/jobs/{}", Uuid::new_v4());
        assert_eq!(status(&app, Method::DELETE, &gone, &[("sec-fetch-site", "same-origin")]).await, StatusCode::NOT_FOUND);
        assert_eq!(status(&app, Method::DELETE, &gone, &[]).await, StatusCode::NOT_FOUND);
        assert_eq!(status(&app, Method::GET, "/api/config", &cross).await, StatusCode::OK);
    }

    #[test]
    fn strips_paths_from_file_names() {
        assert_eq!(clean_file_name("../../etc/passwd").unwrap(), "passwd");
        assert_eq!(clean_file_name("C:\\Users\\me\\report.txt").unwrap(), "report.txt");
        assert!(clean_file_name("..").is_err());
        assert!(clean_file_name("").is_err());
        assert!(clean_file_name("bad\nname.txt").is_err());
    }

    #[test]
    fn encodes_download_names() {
        let value = content_disposition("résumé \"v2\".txt.zst");
        assert_eq!(
            value.to_str().unwrap(),
            "attachment; filename=\"r_sum_ _v2_.txt.zst\"; filename*=UTF-8''r%C3%A9sum%C3%A9%20%22v2%22.txt.zst"
        );
    }
}
