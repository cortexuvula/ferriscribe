//! Verified file downloads for runtime-fetched binaries and resources.
//!
//! Single home for the three download paths in the app (pdfium native
//! library, whisper-server binary, STT model files). Everything downloaded
//! here goes through a client with explicit timeouts — the default reqwest
//! client has none, so a stalled CDN otherwise hangs the caller forever.
//!
//! SHA-256 verification is optional at the API level (STT model URLs have no
//! published digest), but any download whose bytes are later executed or
//! dlopen'd (whisper binary, pdfium dylib) MUST pass a pinned hash — the
//! whisper supervisor refuses to download without one, and the pdfium path
//! pins digests per release asset.
//!
//! URLs may be logged; response bodies never are (they are binaries, and
//! the logging rule is lengths/IDs only anyway).

use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

/// Error from a verified download.
#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("HTTP {status} for {url}")]
    Status {
        status: reqwest::StatusCode,
        url: String,
    },
    #[error("network error fetching {url}: {source}")]
    Network { url: String, source: reqwest::Error },
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("sha256 mismatch: expected {expected}, got {got}")]
    HashMismatch { expected: String, got: String },
    #[error("truncated download from {url}: expected {expected} bytes, got {got}")]
    Truncated {
        url: String,
        expected: u64,
        got: u64,
    },
    #[error("unexpected content-type '{content_type}' fetching {url}")]
    UnexpectedContentType { url: String, content_type: String },
    #[error("download cancelled")]
    Cancelled,
}

/// RAII cleanup guard that deletes `path` on drop unless [`Self::defuse`] is
/// called after the download completes cleanly. Ensures aborted/cancelled
/// futures never leak partial files on disk.
struct PartialFileGuard {
    path: Option<PathBuf>,
}

impl PartialFileGuard {
    fn new(path: &Path) -> Self {
        Self {
            path: Some(path.to_path_buf()),
        }
    }

    fn defuse(&mut self) {
        self.path = None;
    }
}

impl Drop for PartialFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Connect timeout shared by both download flavors: fail fast when the host
/// is unreachable; the total timeout carries the actual transfer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Total timeout for in-memory downloads (small archives: pdfium ~3.5 MB,
/// whisper binaries ~tens of MB).
const BYTES_TOTAL_TIMEOUT: Duration = Duration::from_secs(300);

/// Total timeout for streamed file downloads (STT models reach multiple GB;
/// a 5-minute cap would abort legitimate slow clinic links).
const FILE_TOTAL_TIMEOUT: Duration = Duration::from_secs(3600);

fn download_client(total_timeout: Duration) -> Result<reqwest::Client, DownloadError> {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(total_timeout)
        .build()
        .map_err(|e| DownloadError::Network {
            url: String::new(),
            source: e,
        })
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn verify_hash(bytes: &[u8], expected: &str) -> Result<(), DownloadError> {
    let got = sha256_hex(bytes);
    if got != expected {
        return Err(DownloadError::HashMismatch {
            expected: expected.to_string(),
            got,
        });
    }
    Ok(())
}

/// Download `url` fully into memory, verifying its SHA-256 when
/// `expected_sha256` is provided. Intended for small-to-medium archives
/// (the pdfium tgz, the whisper-server binary) whose bytes are then verified
/// and extracted. Callers that later execute or dlopen the payload must pass
/// a pinned hash.
pub async fn download_bytes(
    url: &str,
    expected_sha256: Option<&str>,
) -> Result<Vec<u8>, DownloadError> {
    let client = download_client(BYTES_TOTAL_TIMEOUT)?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| DownloadError::Network {
            url: url.to_string(),
            source: e,
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(DownloadError::Status {
            status,
            url: url.to_string(),
        });
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|e| DownloadError::Network {
            url: url.to_string(),
            source: e,
        })?
        .to_vec();
    if let Some(expected) = expected_sha256 {
        verify_hash(&bytes, expected)?;
    }
    Ok(bytes)
}

/// Stream `url` to `dest`, computing the SHA-256 while writing and reporting
/// progress as `(downloaded_bytes, total_bytes)` after each chunk. `total` is
/// `0` when the server does not advertise a content length (model endpoints
/// often stream gzip-encoded without one). `dest` should be a staging path —
/// the atomic rename to the final name is the caller's concern.
///
/// On hash mismatch (or any error) the partially-written `dest` is removed.
pub async fn download_file<F>(
    url: &str,
    dest: &Path,
    expected_sha256: Option<&str>,
    on_progress: F,
) -> Result<(), DownloadError>
where
    F: Fn(u64, u64) + Send + 'static,
{
    download_file_cancellable(url, dest, expected_sha256, None, on_progress).await
}

/// Cancellable variant of [`download_file`].
///
/// If `cancel` is triggered before or during transfer, the partial file at
/// `dest` is removed immediately and [`DownloadError::Cancelled`] is returned.
/// An internal drop guard also removes `dest` if the future is dropped early.
pub async fn download_file_cancellable<F>(
    url: &str,
    dest: &Path,
    expected_sha256: Option<&str>,
    cancel: Option<tokio_util::sync::CancellationToken>,
    on_progress: F,
) -> Result<(), DownloadError>
where
    F: Fn(u64, u64) + Send + 'static,
{
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    if cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
        return Err(DownloadError::Cancelled);
    }

    let client = download_client(FILE_TOTAL_TIMEOUT)?;
    let send_fut = client.get(url).send();
    let response = match &cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => return Err(DownloadError::Cancelled),
            res = send_fut => res.map_err(|e| DownloadError::Network {
                url: url.to_string(),
                source: e,
            })?,
        },
        None => send_fut.await.map_err(|e| DownloadError::Network {
            url: url.to_string(),
            source: e,
        })?,
    };
    let status = response.status();
    if !status.is_success() {
        return Err(DownloadError::Status {
            status,
            url: url.to_string(),
        });
    }
    if let Some(ct) = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        let media_type = ct.split(';').next().unwrap_or("").trim();
        if media_type.eq_ignore_ascii_case("text/html")
            || media_type.eq_ignore_ascii_case("application/xhtml+xml")
        {
            return Err(DownloadError::UnexpectedContentType {
                url: url.to_string(),
                content_type: media_type.to_string(),
            });
        }
    }
    let total = response.content_length().unwrap_or(0);

    let mut guard = PartialFileGuard::new(dest);
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| DownloadError::Io {
            path: dest.to_path_buf(),
            source: e,
        })?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut stream = response.bytes_stream();
    let stream_err: Option<DownloadError> = loop {
        let next_chunk = match &cancel {
            Some(token) => tokio::select! {
                biased;
                _ = token.cancelled() => break Some(DownloadError::Cancelled),
                item = stream.next() => item,
            },
            None => stream.next().await,
        };
        let chunk = match next_chunk {
            Some(Ok(bytes)) => bytes,
            Some(Err(e)) => {
                break Some(DownloadError::Network {
                    url: url.to_string(),
                    source: e,
                });
            }
            None => break None,
        };
        hasher.update(&chunk);
        if let Err(e) = file.write_all(&chunk).await {
            break Some(DownloadError::Io {
                path: dest.to_path_buf(),
                source: e,
            });
        }
        downloaded += chunk.len() as u64;
        on_progress(downloaded, total);
    };
    if let Some(e) = stream_err {
        drop(file);
        drop(guard);
        return Err(e);
    }
    if let Err(e) = file.flush().await {
        drop(file);
        drop(guard);
        return Err(DownloadError::Io {
            path: dest.to_path_buf(),
            source: e,
        });
    }
    drop(file);
    if total > 0 && downloaded != total {
        drop(guard);
        return Err(DownloadError::Truncated {
            url: url.to_string(),
            expected: total,
            got: downloaded,
        });
    }
    if let Some(expected) = expected_sha256 {
        let got = hex::encode(hasher.finalize());
        if got != expected {
            drop(guard);
            return Err(DownloadError::HashMismatch {
                expected: expected.to_string(),
                got,
            });
        }
    }
    guard.defuse();
    Ok(())
}

/// Validate an existing downloaded file without loading multi-GB model weights
/// into memory. Symlinks and non-regular files are never accepted.
pub fn verified_file(path: &Path, size: u64, expected_sha256: &str) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    metadata.file_type().is_file()
        && metadata.len() == size
        && file_sha256(path).is_ok_and(|hash| hash == expected_sha256)
}

/// Stream a local file's SHA-256, used for receipts derived from verified archives.
pub fn file_sha256(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn download_bytes_verifies_hash() {
        let server = wiremock::MockServer::start().await;
        let body = b"hello pdfium".to_vec();
        let expected = sha256_hex(&body);
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(body.clone()))
            .mount(&server)
            .await;
        let bytes = download_bytes(&server.uri(), Some(&expected))
            .await
            .unwrap();
        assert_eq!(bytes, body);
    }

    #[tokio::test]
    async fn download_bytes_hash_mismatch() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes("tampered"))
            .mount(&server)
            .await;
        let err = download_bytes(&server.uri(), Some("deadbeef"))
            .await
            .unwrap_err();
        assert!(matches!(err, DownloadError::HashMismatch { .. }));
    }

    #[tokio::test]
    async fn download_bytes_http_error_is_status() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let err = download_bytes(&server.uri(), None).await.unwrap_err();
        assert!(matches!(err, DownloadError::Status { .. }), "got: {err:?}");
    }

    #[tokio::test]
    async fn download_file_streams_and_verifies() {
        let server = wiremock::MockServer::start().await;
        let body = b"model-bytes".to_vec();
        let expected = sha256_hex(&body);
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_bytes(body.clone())
                    .insert_header("content-length", "11"),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("downloaded.bin");
        let last = std::sync::Arc::new(std::sync::Mutex::new((0u64, 0u64)));
        let seen = std::sync::Arc::clone(&last);
        download_file(&server.uri(), &dest, Some(&expected), move |d, t| {
            *seen.lock().unwrap() = (d, t)
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert_eq!(*last.lock().unwrap(), (11, 11));
    }

    #[tokio::test]
    async fn download_file_removes_partial_on_mismatch() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes("evil"))
            .mount(&server)
            .await;
        let dest = std::env::temp_dir().join("ferriscribe-net-test-mismatch");
        let err = download_file(&server.uri(), &dest, Some("deadbeef"), |_, _| {}).await;
        assert!(err.is_err());
        assert!(!dest.exists(), "partial file must be removed on failure");
    }

    #[tokio::test]
    async fn download_file_rejects_truncated_content_length_and_cleans_up() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Raw HTTP server advertising Content-Length: 1000 but closing after 10 bytes.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let resp =
                b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n0123456789";
            let _ = sock.write_all(resp).await;
            let _ = sock.shutdown().await;
        });

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("truncated.bin");
        let err = download_file(&format!("http://{addr}/model.bin"), &dest, None, |_, _| {})
            .await
            .expect_err("truncated response must fail");
        assert!(
            matches!(
                err,
                DownloadError::Truncated { .. } | DownloadError::Network { .. }
            ),
            "expected Truncated or Network error, got: {err:?}"
        );
        assert!(
            !dest.exists(),
            "partial file must be deleted on truncated transfer"
        );
        let _ = server.await;
    }

    #[tokio::test]
    async fn download_file_rejects_html_content_type() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(
                b"<html><body>Captive Portal Login</body></html>".to_vec(),
                "text/html; charset=utf-8",
            ))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("portal.bin");
        let err = download_file(&server.uri(), &dest, None, |_, _| {})
            .await
            .expect_err("HTML captive portal response must be rejected");
        assert!(
            matches!(err, DownloadError::UnexpectedContentType { .. }),
            "expected UnexpectedContentType, got: {err:?}"
        );
        assert!(!dest.exists(), "HTML body must not be written to disk");
    }
}
