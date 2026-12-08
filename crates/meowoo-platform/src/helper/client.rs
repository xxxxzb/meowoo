//! Async Unix domain socket IPC client for the privileged `meowoo-helper` daemon.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use meowoo_helper_proto::{
    HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, ProtoError, decode_response,
    encode_request, encode_request_with_version,
};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
const APPLY_CORE_TIMEOUT: Duration = Duration::from_secs(35);
const MAX_RESPONSE_LINE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum HelperClientError {
    #[error("特权助手未运行或套接字不存在: {}", .0.display())]
    SocketMissing(PathBuf),
    #[error("连接特权助手失败: {0}")]
    Connect(String),
    #[error("特权助手请求超时 ({0:?})")]
    Timeout(Duration),
    #[error("特权助手协议版本不匹配（已安装 v{installed}，需要 v{expected}）")]
    VersionMismatch { installed: u32, expected: u32 },
    #[error("特权助手拒绝请求 [{code}]: {message}")]
    Remote { code: String, message: String },
    #[error("特权助手通信 I/O 错误: {0}")]
    Io(#[from] io::Error),
    #[error("特权助手协议解析失败: {0}")]
    Proto(#[from] ProtoError),
}

impl HelperClientError {
    #[must_use]
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::SocketMissing(_) | Self::Connect(_))
    }

    #[must_use]
    pub fn version_mismatch(&self) -> Option<(u32, u32)> {
        match self {
            Self::VersionMismatch {
                installed,
                expected,
            } => Some((*installed, *expected)),
            _ => None,
        }
    }
}

/// Client talking newline-delimited JSON IPC to `meowoo-helper` over a Unix domain socket.
#[derive(Clone, Debug)]
pub struct HelperClient {
    socket_path: PathBuf,
    custom_timeout: Option<Duration>,
}

impl HelperClient {
    #[must_use]
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            custom_timeout: None,
        }
    }

    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.custom_timeout = Some(timeout);
        self
    }

    fn effective_timeout(&self, default_timeout: Duration) -> Duration {
        self.custom_timeout.unwrap_or(default_timeout)
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Sends a single protocol request and returns the raw [`HelperResponse`].
    ///
    /// # Errors
    /// Returns [`HelperClientError`] on socket absence, connect failure, timeout, I/O, or decode errors.
    pub async fn send(&self, request: HelperRequest) -> Result<HelperResponse, HelperClientError> {
        let bytes = encode_request(request)?;
        self.send_encoded(bytes, self.effective_timeout(DEFAULT_TIMEOUT))
            .await
    }

    /// Sends a request with an explicit `protocol_version` header (useful for version-mismatch tests).
    ///
    /// # Errors
    /// Returns [`HelperClientError`] on transport, timeout, or codec failures.
    pub async fn send_with_version(
        &self,
        protocol_version: u32,
        request: HelperRequest,
    ) -> Result<HelperResponse, HelperClientError> {
        let bytes = encode_request_with_version(protocol_version, request)?;
        self.send_encoded(bytes, self.effective_timeout(DEFAULT_TIMEOUT))
            .await
    }

    async fn send_encoded(
        &self,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> Result<HelperResponse, HelperClientError> {
        if !self.socket_path.exists() {
            return Err(HelperClientError::SocketMissing(self.socket_path.clone()));
        }
        let socket_path = self.socket_path.clone();
        tokio::time::timeout(timeout, async move {
            let stream = UnixStream::connect(&socket_path).await.map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    HelperClientError::SocketMissing(socket_path.clone())
                } else {
                    HelperClientError::Connect(e.to_string())
                }
            })?;
            let (read_half, mut write_half) = stream.into_split();
            write_half.write_all(&payload).await?;
            write_half.flush().await?;
            let _ = write_half.shutdown().await;

            let mut reader = BufReader::new(read_half);
            let mut line = Vec::new();
            let n = read_bounded_line(&mut reader, &mut line, MAX_RESPONSE_LINE_BYTES).await?;
            if n == 0 {
                return Err(HelperClientError::Connect(
                    "helper closed connection without response".into(),
                ));
            }
            Ok(decode_response(&line)?)
        })
        .await
        .map_err(|_| HelperClientError::Timeout(timeout))?
    }

    /// Sends `Ping` and verifies protocol version compatibility.
    ///
    /// # Errors
    /// Returns [`HelperClientError`] if unreachable, mismatched, or rejected.
    pub async fn ping(&self) -> Result<HelperStatus, HelperClientError> {
        self.call_status(HelperRequest::Ping).await
    }

    /// Queries the helper's current supervised core & TUN status.
    ///
    /// # Errors
    /// Returns [`HelperClientError`] if unreachable, mismatched, or rejected.
    pub async fn status(&self) -> Result<HelperStatus, HelperClientError> {
        self.call_status(HelperRequest::Status).await
    }

    /// Starts or hot-reloads the supervised `meow` core under `meowoo-helper` using the helper's
    /// own root-owned runtime directory, control socket, and bearer secret.
    ///
    /// # Errors
    /// Returns [`HelperClientError`] if validation, spawn, or hot-reload fails.
    pub async fn apply_core(
        &self,
        config_yaml: String,
        tun_enabled: bool,
    ) -> Result<HelperStatus, HelperClientError> {
        self.call_status_with_timeout(
            HelperRequest::ApplyCore {
                config_yaml,
                tun_enabled,
            },
            self.effective_timeout(APPLY_CORE_TIMEOUT),
        )
        .await
    }

    /// Rolls back the helper's committed core pointer to the previous known-good version.
    ///
    /// # Errors
    /// Returns [`HelperClientError`] if rollback fails or IPC is unreachable.
    pub async fn rollback_core(&self) -> Result<HelperStatus, HelperClientError> {
        self.call_status(HelperRequest::RollbackCore).await
    }

    /// Transfers a verified `.tar.gz` core release archive to the helper for installation.
    ///
    /// # Errors
    /// Returns [`HelperClientError`] if archive validation or installation fails.
    pub async fn install_core_archive(
        &self,
        version: String,
        archive_path: &Path,
        expected_sha256: String,
        proxy_port: Option<u16>,
    ) -> Result<HelperStatus, HelperClientError> {
        self.call_status(HelperRequest::InstallCoreArchive {
            version,
            archive_path: archive_path.to_string_lossy().into_owned(),
            expected_sha256,
            proxy_port,
        })
        .await
    }

    /// Gracefully stops the core supervised by `meowoo-helper` (`SIGTERM` -> wait).
    ///
    /// # Errors
    /// Returns [`HelperClientError`] on IPC failure.
    pub async fn stop_core(&self) -> Result<HelperStatus, HelperClientError> {
        self.call_status(HelperRequest::StopCore).await
    }

    async fn call_status(&self, request: HelperRequest) -> Result<HelperStatus, HelperClientError> {
        self.call_status_with_timeout(request, self.effective_timeout(DEFAULT_TIMEOUT))
            .await
    }

    async fn call_status_with_timeout(
        &self,
        request: HelperRequest,
        timeout: Duration,
    ) -> Result<HelperStatus, HelperClientError> {
        let bytes = encode_request(request)?;
        match self.send_encoded(bytes, timeout).await? {
            HelperResponse::Ok { status } => {
                if status.protocol_version != PROTOCOL_VERSION {
                    return Err(HelperClientError::VersionMismatch {
                        installed: status.protocol_version,
                        expected: PROTOCOL_VERSION,
                    });
                }
                Ok(status)
            }
            HelperResponse::VersionMismatch {
                installed,
                expected,
            } => Err(HelperClientError::VersionMismatch {
                installed,
                expected,
            }),
            HelperResponse::Error { code, message } => {
                Err(HelperClientError::Remote { code, message })
            }
        }
    }
}

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<usize> {
    let mut total = 0;
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok(total);
        }
        let (take, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(idx) => (idx + 1, true),
            None => (buf.len(), false),
        };
        if total + take > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "helper response exceeded maximum frame size",
            ));
        }
        out.extend_from_slice(&buf[..take]);
        reader.consume(take);
        total += take;
        if done {
            return Ok(total);
        }
    }
}
