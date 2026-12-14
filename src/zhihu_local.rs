use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use reqwest::redirect::Policy;
use reqwest::{Client, Response, StatusCode};
use serde_json::Value;

use crate::config::ZhihuLocalConfig;
use crate::router::canonical_zhihu_pdf_url;

const MAX_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 8 * 1024;
const MAX_TOKEN_BYTES: usize = 65;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);

pub(crate) async fn resolve_document(
    config: &ZhihuLocalConfig,
    source_url: &str,
) -> Result<Vec<u8>> {
    let canonical_url = canonical_zhihu_pdf_url(source_url)
        .ok_or_else(|| anyhow!("Zhihu local export requires a supported article or answer URL"))?;
    let token = read_token_file(&config.token_file)?;
    let endpoint = format!("http://127.0.0.1:{}/v1/resolve", config.port);
    let request_body = serde_json::json!({ "url": canonical_url });
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|_| anyhow!("could not create the local Zhihu client"))?;

    let operation = async {
        let response = client
            .post(endpoint)
            .header(ACCEPT, "application/json")
            .bearer_auth(token)
            .json(&request_body)
            .send()
            .await
            .map_err(|_| anyhow!("could not contact the local Zhihu app"))?;
        let status = response.status();
        if status != StatusCode::OK {
            let code = read_error_code(response).await;
            bail!("{}", fixed_status_error(status, code.as_deref()));
        }
        if let Some(length) = response.content_length()
            && length > MAX_DOCUMENT_BYTES as u64
        {
            bail!("The local Zhihu export exceeds 64 MiB.");
        }
        let media_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(str::trim);
        if media_type != Some("application/json") {
            bail!("The local Zhihu app returned an invalid document.");
        }
        let body = read_bounded_body(response, MAX_DOCUMENT_BYTES)
            .await
            .map_err(|error| match error {
                BodyReadError::TooLarge => anyhow!("The local Zhihu export exceeds 64 MiB."),
                BodyReadError::Read => {
                    anyhow!("The local Zhihu app disconnected while sending the document.")
                }
            })?;
        validate_document(&body, &canonical_url)?;
        Ok::<_, anyhow::Error>(body)
    };

    tokio::time::timeout(REQUEST_TIMEOUT, operation)
        .await
        .map_err(|_| anyhow!("The local Zhihu app did not respond in time."))?
}

fn read_token_file(path: &Path) -> Result<String> {
    crate::bilibili_auth::ensure_auth_state_path_has_no_symlink_components(path)
        .map_err(|_| anyhow!("The local Zhihu token file path must not use symbolic links."))?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|_| anyhow!("The local Zhihu token file is unavailable."))?;
    validate_token_file(&file)?;

    let mut bytes = Vec::with_capacity(MAX_TOKEN_BYTES + 1);
    file.take((MAX_TOKEN_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| anyhow!("The local Zhihu token file could not be read."))?;
    if bytes.len() == MAX_TOKEN_BYTES && bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    if bytes.len() != 64
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
    {
        bail!("The local Zhihu token file must contain 64 lowercase hexadecimal characters.");
    }
    String::from_utf8(bytes).map_err(|_| anyhow!("The local Zhihu token file is invalid."))
}

fn validate_token_file(file: &File) -> Result<()> {
    let metadata = file
        .metadata()
        .map_err(|_| anyhow!("The local Zhihu token file is unavailable."))?;
    if !metadata.is_file() {
        bail!("The local Zhihu token file must be a regular file.");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o7777 != 0o600 {
            bail!("The local Zhihu token file must be owned by this user with mode 0600.");
        }
    }
    #[cfg(not(unix))]
    bail!("The local Zhihu token file requires Unix owner and mode checks.");
    Ok(())
}

async fn read_error_code(response: Response) -> Option<String> {
    let body = read_bounded_body(response, MAX_ERROR_BYTES).await.ok()?;
    let value: Value = serde_json::from_slice(&body).ok()?;
    value
        .get("code")
        .and_then(Value::as_str)
        .or_else(|| value.get("error").and_then(Value::as_str))
        .or_else(|| {
            value
                .get("error")
                .and_then(|error| error.get("code"))?
                .as_str()
        })
        .map(str::to_owned)
}

enum BodyReadError {
    TooLarge,
    Read,
}

async fn read_bounded_body(
    mut response: Response,
    limit: usize,
) -> std::result::Result<Vec<u8>, BodyReadError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| BodyReadError::Read)? {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(BodyReadError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn validate_document(body: &[u8], expected_url: &str) -> Result<()> {
    let document: Value = serde_json::from_slice(body)
        .map_err(|_| anyhow!("The local Zhihu app returned an invalid document."))?;
    if document.get("version").and_then(Value::as_u64) != Some(1) {
        bail!("The local Zhihu app returned an unsupported document version.");
    }
    let response_url = document
        .get("source_url")
        .and_then(Value::as_str)
        .and_then(canonical_zhihu_pdf_url);
    if response_url.as_deref() != Some(expected_url) {
        bail!("The local Zhihu app returned a document for a different URL.");
    }
    Ok(())
}

fn fixed_status_error(status: StatusCode, code: Option<&str>) -> &'static str {
    match code {
        Some("login_required") => "Zhihu++ needs a signed-in session to export this content.",
        Some("restricted") => "Zhihu++ cannot access this content.",
        Some("not_found") => "Zhihu++ could not find this content.",
        Some("rate_limited") => "Zhihu++ is rate-limited. Try again later.",
        Some("unavailable") => "Zhihu++ is temporarily unavailable.",
        Some("timeout") => "Zhihu++ is temporarily unavailable.",
        _ => match status {
            StatusCode::BAD_REQUEST => "The local Zhihu app rejected the export request.",
            StatusCode::UNAUTHORIZED => "The local Zhihu app rejected its access token.",
            StatusCode::FORBIDDEN => "Zhihu++ cannot access this content.",
            StatusCode::NOT_FOUND => "Zhihu++ could not find this content.",
            StatusCode::TOO_MANY_REQUESTS => "Zhihu++ is rate-limited. Try again later.",
            StatusCode::BAD_GATEWAY => "The local Zhihu app could not resolve this content.",
            StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT => {
                "Zhihu++ is temporarily unavailable."
            }
            _ => "The local Zhihu app could not resolve this content.",
        },
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn temp_path(name: &str) -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after UNIX epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("zhihu-local-{name}-{nonce}"))
    }

    fn write_token(path: &Path, mode: u32) {
        fs::write(path, format!("{}\n", "a".repeat(64))).expect("token should write");
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .expect("token permissions should be set");
    }

    #[test]
    fn reads_only_owner_private_lowercase_hex_token_files() {
        let root = temp_path("token");
        fs::create_dir(&root).expect("test directory should create");
        let token_path = root.join("token");
        write_token(&token_path, 0o600);
        assert_eq!(read_token_file(&token_path).unwrap(), "a".repeat(64));

        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o640)).unwrap();
        assert!(read_token_file(&token_path).is_err());
        write_token(&token_path, 0o600);
        fs::write(&token_path, "A".repeat(64)).unwrap();
        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_token_file(&token_path).is_err());

        let alias = root.join("token-alias");
        symlink(&token_path, &alias);
        assert!(read_token_file(&alias).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    fn symlink(source: &Path, destination: &Path) {
        std::os::unix::fs::symlink(source, destination).expect("symlink should create");
    }

    async fn request_once(
        status: u16,
        response_headers: &str,
        response_body: &[u8],
    ) -> (String, Result<Vec<u8>, String>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener should bind");
        let port = listener.local_addr().unwrap().port();
        let body = response_body.to_vec();
        let headers = response_headers.to_owned();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 4096];
            loop {
                let count = stream.read(&mut chunk).await.unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..count]);
                if let Some(header_end) =
                    request.windows(4).position(|window| window == b"\r\n\r\n")
                {
                    let body_start = header_end + 4;
                    let header =
                        String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
                    let content_length = header
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .and_then(|length| length.parse::<usize>().ok())
                        .unwrap_or(0);
                    if request.len() >= body_start + content_length {
                        break;
                    }
                }
            }
            let response = format!(
                "HTTP/1.1 {status} Test\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
            let _ = stream.shutdown().await;
            request
        });
        let request_path = temp_path("request-token");
        write_token(&request_path, 0o600);
        let body = resolve_document(
            &ZhihuLocalConfig {
                port,
                token_file: request_path.clone(),
            },
            "https://www.zhihu.com/question/123/answer/456?share=1",
        )
        .await
        .map_err(|error| format!("{error:#}"));
        let request = server.await.expect("mock server should finish");
        let _ = fs::remove_file(request_path);
        (String::from_utf8_lossy(&request).to_string(), body)
    }

    #[tokio::test]
    async fn posts_canonical_url_with_token_and_returns_a_valid_v1_document() {
        let document = br#"{"version":1,"source_url":"https://www.zhihu.com/question/123/answer/456","title":"Title","body_html":"<p>Body</p>","images":{}}"#;
        let (request, returned) =
            request_once(200, "Content-Type: application/json\r\n", document).await;
        assert!(request.starts_with("POST /v1/resolve HTTP/1.1\r\n"));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer ")
        );
        assert!(request.contains("https://www.zhihu.com/question/123/answer/456"));
        assert_eq!(returned.unwrap(), document);
    }

    #[tokio::test]
    async fn maps_provider_errors_to_fixed_messages_without_response_body() {
        for (status, code, expected) in [
            (
                401,
                "login_required",
                "Zhihu++ needs a signed-in session to export this content.",
            ),
            (403, "restricted", "Zhihu++ cannot access this content."),
            (404, "not_found", "Zhihu++ could not find this content."),
            (
                429,
                "rate_limited",
                "Zhihu++ is rate-limited. Try again later.",
            ),
            (503, "unavailable", "Zhihu++ is temporarily unavailable."),
        ] {
            assert_eq!(
                fixed_status_error(StatusCode::from_u16(status).unwrap(), Some(code)),
                expected
            );
            let body = format!(r#"{{"error":"{code}","private":"must not leak"}}"#);
            let (_, result) = request_once(
                status,
                "Content-Type: application/json\r\n",
                body.as_bytes(),
            )
            .await;
            let error = result.expect_err("provider error should not return a document");
            assert_eq!(error, expected);
            assert!(!error.contains("must not leak"));
        }
    }

    #[test]
    fn rejects_mismatched_document_url_and_oversized_ids() {
        let mismatch = br#"{"version":1,"source_url":"https://zhuanlan.zhihu.com/p/99"}"#;
        assert!(
            validate_document(mismatch, "https://www.zhihu.com/question/123/answer/456").is_err()
        );
        let oversized = "https://zhuanlan.zhihu.com/p/9223372036854775808";
        assert!(canonical_zhihu_pdf_url(oversized).is_none());
    }
}
