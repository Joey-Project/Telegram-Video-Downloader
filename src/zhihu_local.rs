#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix_impl {
    use anyhow::{Result, anyhow, bail};
    use std::fs::{File, OpenOptions};
    use std::io::Read;
    use std::path::Path;
    use std::time::Duration;

    use http_body_util::{BodyExt, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper::client::conn::http1;
    use hyper::header::{ACCEPT, AUTHORIZATION, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST};
    use hyper::{Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;
    use serde_json::Value;

    use crate::config::ZhihuLocalConfig;
    use crate::router::canonical_zhihu_pdf_url;

    use tokio::net::UnixStream;

    const MAX_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;
    const MAX_ERROR_BYTES: usize = 8 * 1024;
    const MAX_TOKEN_BYTES: usize = 65;
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
    const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);

    pub(crate) async fn resolve_document(
        config: &ZhihuLocalConfig,
        source_url: &str,
    ) -> Result<Vec<u8>> {
        let canonical_url = canonical_zhihu_pdf_url(source_url).ok_or_else(|| {
            anyhow!("Zhihu local export requires a supported article or answer URL")
        })?;
        let operation = async {
            let stream =
                tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(&config.socket_path))
                    .await
                    .map_err(|_| anyhow!("The local Zhihu app did not respond in time."))?
                    .map_err(|_| anyhow!("could not contact the local Zhihu app"))?;
            verify_peer_uid(&stream, effective_uid())?;

            // Authenticate the connected endpoint before reading the bearer secret.
            let token = read_token_file(&config.token_file)?;
            let request_body = serde_json::to_vec(&serde_json::json!({ "url": canonical_url }))
                .map_err(|_| anyhow!("could not encode the local Zhihu request"))?;
            request_document(stream, token, request_body, &canonical_url).await
        };
        tokio::time::timeout(REQUEST_TIMEOUT, operation)
            .await
            .map_err(|_| anyhow!("The local Zhihu app did not respond in time."))?
    }

    fn effective_uid() -> libc::uid_t {
        // SAFETY: geteuid has no preconditions and returns the effective user ID.
        unsafe { libc::geteuid() }
    }

    fn verify_peer_uid(stream: &UnixStream, expected_uid: libc::uid_t) -> Result<()> {
        let peer_uid = stream
            .peer_cred()
            .map_err(|_| anyhow!("The local Zhihu app identity could not be verified."))?
            .uid();
        if peer_uid != expected_uid {
            bail!("The local Zhihu app identity does not match this user.");
        }
        Ok(())
    }

    async fn request_document(
        stream: UnixStream,
        token: String,
        request_body: Vec<u8>,
        canonical_url: &str,
    ) -> Result<Vec<u8>> {
        let io = TokioIo::new(stream);
        let (mut sender, connection) = http1::handshake::<_, Full<Bytes>>(io)
            .await
            .map_err(|_| anyhow!("could not start the local Zhihu HTTP session"))?;
        let connection_task = tokio::spawn(async move {
            let _ = connection.await;
        });
        let _connection_guard = AbortOnDrop(connection_task);

        let mut authorization = hyper::header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| anyhow!("The local Zhihu token is invalid."))?;
        authorization.set_sensitive(true);
        let request = Request::builder()
            .method(hyper::Method::POST)
            .uri("/v1/resolve")
            .header(HOST, "localhost")
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/json")
            .header(CONNECTION, "close")
            .header(AUTHORIZATION, authorization)
            .body(Full::new(Bytes::from(request_body)))
            .map_err(|_| anyhow!("could not create the local Zhihu request"))?;
        let response = sender
            .send_request(request)
            .await
            .map_err(|_| anyhow!("could not contact the local Zhihu app"))?;
        let status = response.status();
        if status != StatusCode::OK {
            let code = read_error_code(response).await;
            bail!("{}", fixed_status_error(status, code.as_deref()));
        }
        if response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .is_some_and(|length| length > MAX_DOCUMENT_BYTES as u64)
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
        validate_document(&body, canonical_url)?;
        Ok(body)
    }

    struct AbortOnDrop(tokio::task::JoinHandle<()>);

    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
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

    async fn read_error_code(response: Response<Incoming>) -> Option<String> {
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
        mut response: Response<Incoming>,
        limit: usize,
    ) -> std::result::Result<Vec<u8>, BodyReadError> {
        let mut body = Vec::new();
        while let Some(frame) = response.body_mut().frame().await {
            let frame = frame.map_err(|_| BodyReadError::Read)?;
            if let Some(chunk) = frame.data_ref() {
                if body.len().saturating_add(chunk.len()) > limit {
                    return Err(BodyReadError::TooLarge);
                }
                body.extend_from_slice(chunk);
            }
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

    #[cfg(test)]
    mod tests {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::time::{SystemTime, UNIX_EPOCH};

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{UnixListener, UnixStream};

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
            let socket_dir = tempfile::tempdir().expect("test socket directory should create");
            fs::set_permissions(socket_dir.path(), fs::Permissions::from_mode(0o700))
                .expect("test socket directory should be private");
            let socket_path = socket_dir.path().join("bridge.sock");
            let listener =
                UnixListener::bind(&socket_path).expect("test Unix listener should bind");
            fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))
                .expect("test socket should be private");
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
            let request_path = socket_dir.path().join("request-token");
            write_token(&request_path, 0o600);
            let body = resolve_document(
                &ZhihuLocalConfig {
                    socket_path: socket_path.clone(),
                    token_file: request_path.clone(),
                },
                "https://www.zhihu.com/question/123/answer/456?share=1",
            )
            .await
            .map_err(|error| format!("{error:#}"));
            let request = server.await.expect("mock server should finish");
            (String::from_utf8_lossy(&request).to_string(), body)
        }

        #[tokio::test]
        async fn rejects_peer_uid_mismatch_before_writing_request_bytes() {
            let (client, mut peer) =
                UnixStream::pair().expect("test Unix socket pair should create");
            let expected_uid = effective_uid();
            verify_peer_uid(&client, expected_uid).expect("same-user peer should pass");
            let unexpected_uid = expected_uid ^ 1;
            let error = verify_peer_uid(&client, unexpected_uid)
                .expect_err("different-user peer should fail closed");
            assert!(error.to_string().contains("does not match this user"));

            drop(client);
            let mut request = Vec::new();
            peer.read_to_end(&mut request)
                .await
                .expect("peer should observe clean close");
            assert!(request.is_empty(), "credential check must precede writes");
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
                validate_document(mismatch, "https://www.zhihu.com/question/123/answer/456")
                    .is_err()
            );
            let oversized = "https://zhuanlan.zhihu.com/p/9223372036854775808";
            assert!(canonical_zhihu_pdf_url(oversized).is_none());
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use unix_impl::resolve_document;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) async fn resolve_document(
    _config: &crate::config::ZhihuLocalConfig,
    _source_url: &str,
) -> anyhow::Result<Vec<u8>> {
    anyhow::bail!("The local Zhihu app transport is unsupported on this platform.")
}
