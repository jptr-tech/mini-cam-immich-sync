use std::fmt;
use std::path::Path;
use std::time::Duration;

use reqwest::multipart::{Form, Part};
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    Password,
    ApiKey,
}

#[derive(Clone)]
enum Auth {
    Bearer(String),
    ApiKey(String),
}

#[derive(Clone)]
pub struct Session {
    pub server_url: String,
    pub email: String,
    pub name: String,
    pub auth_mode: AuthMode,
    auth: Auth,
    client: Client,
}

impl fmt::Debug for Session {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Session")
            .field("server_url", &self.server_url)
            .field("email", &self.email)
            .field("name", &self.name)
            .field("auth_mode", &self.auth_mode)
            .finish_non_exhaustive()
    }
}

impl Session {
    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let url = format!("{}{}", self.server_url, path);
        let builder = self.client.request(method, url);
        match &self.auth {
            Auth::Bearer(token) => builder.bearer_auth(token),
            Auth::ApiKey(key) => builder.header("x-api-key", key),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub message: String,
    pub unauthorized: bool,
}

impl ApiError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            unauthorized: false,
        }
    }

    fn unauthorized(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            unauthorized: true,
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

fn build_client() -> Client {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(900))
        .user_agent(concat!("mini-cam-immich/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_else(|_| Client::new())
}

pub fn normalize_server_url(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Enter your Immich server URL.".into());
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let mut url =
        Url::parse(&with_scheme).map_err(|error| format!("Invalid server URL: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Server URL must start with http:// or https://.".into());
    }
    if url.host_str().is_none() {
        return Err("Enter a server hostname or IP address.".into());
    }
    url.set_query(None);
    url.set_fragment(None);
    let mut path = url.path().trim_end_matches('/').to_string();
    if path.to_ascii_lowercase().ends_with("/api") {
        path.truncate(path.len() - 4);
    }
    if path == "/" {
        path.clear();
    }
    url.set_path(&path);
    let mut normalized = url.to_string();
    while normalized.ends_with('/') {
        normalized.pop();
    }
    Ok(normalized)
}

async fn response_error(response: reqwest::Response, fallback: &str) -> ApiError {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    let message = extract_error_message(&body).unwrap_or_else(|| match status {
        StatusCode::UNAUTHORIZED => fallback.to_string(),
        _ => format!(
            "Immich returned {} ({})",
            status.as_u16(),
            status.canonical_reason().unwrap_or(fallback)
        ),
    });
    let unauthorized = status == StatusCode::UNAUTHORIZED;
    if unauthorized {
        ApiError::unauthorized(message)
    } else {
        ApiError::new(message)
    }
}

fn extract_error_message(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let message = value.get("message").or_else(|| value.get("error"))?;
    let text = match message {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect::<Vec<_>>()
            .join("; "),
        other => other.to_string(),
    };
    let text = text.trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn transport_error(server_url: &str, error: reqwest::Error) -> ApiError {
    let reason = if error.is_timeout() {
        "the request timed out".to_string()
    } else if error.is_connect() {
        "could not connect".to_string()
    } else {
        error.to_string()
    };
    ApiError::new(format!("Could not reach Immich at {server_url}: {reason}"))
}

pub async fn sign_in_with_password(
    server_url: &str,
    email: &str,
    password: &str,
) -> Result<Session, ApiError> {
    let server_url = normalize_server_url(server_url).map_err(ApiError::new)?;
    let email = email.trim();
    if email.is_empty() {
        return Err(ApiError::new("Enter your Immich email address."));
    }
    if password.is_empty() {
        return Err(ApiError::new("Enter your Immich password."));
    }

    let client = build_client();
    let url = format!("{server_url}/api/auth/login");
    let response = client
        .post(&url)
        .json(&json!({ "email": email, "password": password }))
        .send()
        .await
        .map_err(|error| transport_error(&server_url, error))?;

    if !response.status().is_success() {
        let mut error = response_error(response, "Incorrect email or password.").await;
        if error.unauthorized && error.message.eq_ignore_ascii_case("Unauthorized") {
            error.message = "Incorrect email or password.".into();
        }
        return Err(error);
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct LoginResponse {
        access_token: String,
        user_email: String,
        #[serde(default)]
        name: Option<String>,
    }

    let body: LoginResponse = response.json().await.map_err(|error| {
        ApiError::new(format!("Unexpected login response from Immich: {error}"))
    })?;
    let name = body
        .name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| body.user_email.clone());

    Ok(Session {
        server_url,
        email: body.user_email,
        name,
        auth_mode: AuthMode::Password,
        auth: Auth::Bearer(body.access_token),
        client,
    })
}

pub async fn sign_in_with_api_key(server_url: &str, api_key: &str) -> Result<Session, ApiError> {
    let server_url = normalize_server_url(server_url).map_err(ApiError::new)?;
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(ApiError::new("Enter an Immich API key."));
    }

    let client = build_client();
    let response = client
        .get(format!("{server_url}/api/users/me"))
        .header("x-api-key", api_key)
        .send()
        .await
        .map_err(|error| transport_error(&server_url, error))?;

    if !response.status().is_success() {
        let mut error = response_error(response, "Invalid API key.").await;
        if error.unauthorized {
            error.message = "Invalid API key.".into();
        }
        return Err(error);
    }

    #[derive(Deserialize)]
    struct UserResponse {
        email: String,
        #[serde(default)]
        name: Option<String>,
    }

    let user: UserResponse = response
        .json()
        .await
        .map_err(|error| ApiError::new(format!("Unexpected user response from Immich: {error}")))?;
    let name = user
        .name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| user.email.clone());

    Ok(Session {
        server_url,
        email: user.email,
        name,
        auth_mode: AuthMode::ApiKey,
        auth: Auth::ApiKey(api_key.to_string()),
        client,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckResult {
    Accept,
    Duplicate,
    Unsupported,
    Rejected(String),
}

pub async fn check_checksum(
    session: &Session,
    checksum_base64: &str,
    id: &str,
) -> Result<CheckResult, ApiError> {
    let response = session
        .request(Method::POST, "/api/assets/bulk-upload-check")
        .json(&json!({
            "assets": [{ "id": id, "checksum": checksum_base64 }]
        }))
        .send()
        .await
        .map_err(|error| transport_error(&session.server_url, error))?;

    if !response.status().is_success() {
        return Err(response_error(response, "Upload check failed.").await);
    }

    #[derive(Deserialize)]
    struct BulkCheckResponse {
        results: Vec<BulkCheckResult>,
    }
    #[derive(Deserialize)]
    struct BulkCheckResult {
        #[serde(default)]
        id: String,
        action: String,
        #[serde(default)]
        reason: Option<String>,
    }

    let body: BulkCheckResponse = response
        .json()
        .await
        .map_err(|error| ApiError::new(format!("Unexpected upload check response: {error}")))?;
    let Some(result) = body.results.into_iter().find(|result| result.id == id) else {
        return Err(ApiError::new("Immich returned no upload check result."));
    };

    match result.action.as_str() {
        "accept" => Ok(CheckResult::Accept),
        "reject" => match result.reason.as_deref() {
            Some("duplicate") => Ok(CheckResult::Duplicate),
            Some("unsupported-format") => Ok(CheckResult::Unsupported),
            Some(other) => Ok(CheckResult::Rejected(other.to_string())),
            None => Ok(CheckResult::Rejected("rejected".into())),
        },
        other => Ok(CheckResult::Rejected(format!("unknown action: {other}"))),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadResult {
    Created,
    Duplicate,
}

pub async fn upload_asset(
    session: &Session,
    path: &Path,
    filename: &str,
    created_at: &str,
    modified_at: &str,
) -> Result<UploadResult, ApiError> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|error| ApiError::new(format!("Could not open {filename}: {error}")))?;
    let size = file
        .metadata()
        .await
        .map_err(|error| ApiError::new(format!("Could not stat {filename}: {error}")))?
        .len();
    let mime = mime_guess::from_path(filename).first_or_octet_stream();
    let part = Part::stream_with_length(reqwest::Body::from(file), size)
        .file_name(filename.to_string())
        .mime_str(mime.as_ref())
        .map_err(|error| ApiError::new(format!("Invalid MIME type for {filename}: {error}")))?;

    let form = Form::new()
        .text("fileCreatedAt", created_at.to_string())
        .text("fileModifiedAt", modified_at.to_string())
        .text("filename", filename.to_string())
        .part("assetData", part);

    let response = session
        .request(Method::POST, "/api/assets")
        .multipart(form)
        .send()
        .await
        .map_err(|error| transport_error(&session.server_url, error))?;

    if !response.status().is_success() {
        return Err(response_error(response, "Upload failed.").await);
    }

    #[derive(Deserialize)]
    struct UploadResponse {
        #[serde(default)]
        status: Option<String>,
    }
    let body: UploadResponse = response
        .json()
        .await
        .unwrap_or(UploadResponse { status: None });
    if body.status.as_deref() == Some("duplicate") {
        Ok(UploadResult::Duplicate)
    } else {
        Ok(UploadResult::Created)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_urls() {
        assert_eq!(
            normalize_server_url(" http://immich.local:2283/ ").unwrap(),
            "http://immich.local:2283"
        );
        assert_eq!(
            normalize_server_url("immich.example.com").unwrap(),
            "http://immich.example.com"
        );
        assert_eq!(
            normalize_server_url("https://photos.example.com/immich/api/").unwrap(),
            "https://photos.example.com/immich"
        );
        assert!(normalize_server_url("").is_err());
        assert!(normalize_server_url("ftp://example.com").is_err());
    }

    #[test]
    fn extracts_error_messages() {
        assert_eq!(
            extract_error_message(r#"{"message":"Invalid key"}"#).as_deref(),
            Some("Invalid key")
        );
        assert_eq!(
            extract_error_message(r#"{"message":["a","b"]}"#).as_deref(),
            Some("a; b")
        );
        assert_eq!(extract_error_message("not json"), None);
    }
}
