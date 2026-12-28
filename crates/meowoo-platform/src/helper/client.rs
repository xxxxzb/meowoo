//! Async Unix domain socket IPC client for the privileged `meowoo-helper` daemon.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use HelperClientError::{Connect, SocketMissing, Timeout, UntrustedPeer, VersionMismatch};
use meowoo_helper_proto::{
    HelperRequest, HelperResponse, HelperStatus, PROTOCOL_VERSION, ProtoError, decode_response,
    encode_request_with_version,
};
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::helper::install::{HelperEndpointPolicy, current_effective_uid};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
const APPLY_CORE_TIMEOUT: Duration = Duration::from_secs(35);
const MAX_RESPONSE_LINE_BYTES: usize = 1024 * 1024;

type ClientResult<T> = Result<T, HelperClientError>;

#[derive(Debug, Error)]
pub enum HelperClientError {
    #[error("特权助手未运行或套接字不存在: {}", .0.display())]
    SocketMissing(PathBuf),
    #[error("连接特权助手失败: {0}")]
    Connect(String),
    #[error("特权助手对端身份不受信任（实际 UID={actual_uid:?}，期望 UID={expected_uid}）")]
    UntrustedPeer {
        actual_uid: Option<u32>,
        expected_uid: u32,
    },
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
        match *self {
            VersionMismatch {
                installed,
                expected,
            } => Some((installed, expected)),
            _ => None,
        }
    }
}

/// Client talking newline-delimited JSON IPC to `meowoo-helper` over a Unix domain socket.
#[derive(Clone, Debug)]
pub struct HelperClient {
    socket_path: PathBuf,
    custom_timeout: Option<Duration>,
    expected_peer_uid: u32,
}

impl HelperClient {
    /// Creates a client that verifies the helper Unix socket peer runs as `root` (UID `0`) before
    /// sending any request payload.
    #[must_use]
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            custom_timeout: None,
            expected_peer_uid: 0,
        }
    }

    /// Creates a client for a resolved [`HelperEndpointPolicy`].
    ///
    /// Production endpoints always require peer UID `0` (`root`). Isolated overrides only relax the
    /// expected peer UID to the current user in debug/test builds (`cfg!(debug_assertions)`).
    #[must_use]
    pub fn for_policy(policy: &HelperEndpointPolicy) -> Option<Self> {
        let mut client = Self::new(policy.socket_path()?.to_owned());
        if cfg!(debug_assertions)
            && matches!(policy, HelperEndpointPolicy::IsolatedOverride(_))
            && let Ok(uid) = current_effective_uid()
        {
            client.expected_peer_uid = uid;
        }
        Some(client)
    }

    /// Overrides the required Unix peer UID (defaults to `0` / `root`).
    ///
    /// Intended for isolated tests where `meowoo-helper` runs under the current non-root user.
    #[must_use]
    pub fn with_expected_peer_uid(mut self, uid: u32) -> Self {
        self.expected_peer_uid = uid;
        self
    }

    #[must_use]
    pub fn expected_peer_uid(&self) -> u32 {
        self.expected_peer_uid
    }

    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.custom_timeout = Some(timeout);
        self
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Sends a single protocol request and returns the raw [`HelperResponse`].
    ///
    /// # Errors
    /// Returns [`HelperClientError`] on socket absence, connect failure, timeout, I/O, or decode errors.
    pub async fn send(&self, request: HelperRequest) -> ClientResult<HelperResponse> {
        self.send_with_version(PROTOCOL_VERSION, request).await
    }

    /// Sends a request with an explicit `protocol_version` header (useful for version-mismatch tests).
    ///
    /// # Errors
    /// Returns [`HelperClientError`] on transport, timeout, or codec failures.
    pub async fn send_with_version(
        &self,
        protocol_version: u32,
        request: HelperRequest,
    ) -> ClientResult<HelperResponse> {
        self.exchange(protocol_version, request, DEFAULT_TIMEOUT)
            .await
    }

    async fn exchange(
        &self,
        version: u32,
        request: HelperRequest,
        timeout: Duration,
    ) -> ClientResult<HelperResponse> {
        let payload = encode_request_with_version(version, request)?;
        let timeout = self.custom_timeout.unwrap_or(timeout);
        let path = &self.socket_path;
        if !path.exists() {
            return Err(SocketMissing(path.clone()));
        }
        let exchange = async move {
            let mut stream = UnixStream::connect(path)
                .await
                .map_err(|e| match e.kind() {
                    io::ErrorKind::NotFound => SocketMissing(path.clone()),
                    _ => Connect(e.to_string()),
                })?;
            let expected_uid = self.expected_peer_uid;
            let actual_uid = stream.peer_cred().ok().map(|cred| cred.uid());
            if actual_uid != Some(expected_uid) {
                return Err(UntrustedPeer {
                    actual_uid,
                    expected_uid,
                });
            }
            stream.write_all(&payload).await?;
            drop(payload);
            stream.flush().await?;
            let _ = stream.shutdown().await;
            let mut line = Vec::new();
            let overflow = "helper response exceeded maximum frame size";
            let mut reader = BufReader::new(stream);
            read_bounded_line(&mut reader, &mut line, MAX_RESPONSE_LINE_BYTES, overflow).await?;
            if line.is_empty() {
                return Err(Connect("helper closed connection without response".into()));
            }
            Ok(decode_response(&line)?)
        };
        tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| Timeout(timeout))?
    }

    /// Sends `Ping` and verifies protocol version compatibility.
    ///
    /// # Errors
    /// Returns [`HelperClientError`] if unreachable, mismatched, or rejected.
    pub async fn ping(&self) -> ClientResult<HelperStatus> {
        self.call_status(HelperRequest::Ping).await
    }

    pub async fn wait_for_ready(&self, timeout: Duration) -> ClientResult<HelperStatus> {
        let deadline = Instant::now() + timeout;
        let mut last_error = Timeout(timeout);
        let mut retry = Duration::from_millis(10);
        while Instant::now() < deadline {
            match timeout_at(deadline, self.ping()).await {
                Ok(result @ (Ok(_) | Err(VersionMismatch { .. }))) => return result,
                Ok(Err(err)) => last_error = err,
                Err(_) => break,
            }
            sleep_until((Instant::now() + retry).min(deadline)).await;
            retry = (retry * 2).min(Duration::from_millis(120));
        }
        Err(last_error)
    }

    /// Queries the helper's current supervised core & TUN status.
    ///
    /// # Errors
    /// Returns [`HelperClientError`] if unreachable, mismatched, or rejected.
    pub async fn status(&self) -> ClientResult<HelperStatus> {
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
    ) -> ClientResult<HelperStatus> {
        self.call_status(HelperRequest::ApplyCore {
            config_yaml,
            tun_enabled,
        })
        .await
    }

    /// Rolls back the helper's committed core pointer to the previous known-good version.
    ///
    /// # Errors
    /// Returns [`HelperClientError`] if rollback fails or IPC is unreachable.
    pub async fn rollback_core(&self) -> ClientResult<HelperStatus> {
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
    ) -> ClientResult<HelperStatus> {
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
    pub async fn stop_core(&self) -> ClientResult<HelperStatus> {
        self.call_status(HelperRequest::StopCore).await
    }

    async fn call_status(&self, request: HelperRequest) -> ClientResult<HelperStatus> {
        let timeout = match request {
            HelperRequest::ApplyCore { .. } => APPLY_CORE_TIMEOUT,
            _ => DEFAULT_TIMEOUT,
        };
        use HelperResponse as Reply;
        let mismatch = |installed, expected| VersionMismatch {
            installed,
            expected,
        };
        match self.exchange(PROTOCOL_VERSION, request, timeout).await? {
            Reply::Ok { status } if status.protocol_version == PROTOCOL_VERSION => Ok(status),
            Reply::Ok { status } => Err(mismatch(status.protocol_version, PROTOCOL_VERSION)),
            Reply::VersionMismatch {
                installed,
                expected,
            } => Err(mismatch(installed, expected)),
            Reply::Error { code, message } => Err(HelperClientError::Remote { code, message }),
        }
    }
}

/// Reads one newline-delimited helper frame, counting the delimiter against the byte limit.
/// The same limit applies when the peer closes without sending a final newline.
pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
    too_large: &'static str,
) -> io::Result<usize> {
    read_frame(reader, out, max_bytes, Overflow::RetryChunk(too_large)).await
}

pub const MAX_REQUEST_LINE_BYTES: usize = 8 * 1024 * 1024;

pub async fn read_request_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
) -> io::Result<usize> {
    read_frame(reader, out, MAX_REQUEST_LINE_BYTES, Overflow::Close).await
}

enum Overflow {
    RetryChunk(&'static str),
    Close,
}

async fn read_frame(
    reader: &mut (impl AsyncBufRead + Unpin),
    out: &mut Vec<u8>,
    max_bytes: usize,
    overflow: Overflow,
) -> io::Result<usize> {
    out.clear();
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok(out.len());
        }
        let available = max_bytes - out.len();
        let mut prefix = &buf[..buf.len().min(available)];
        let take = std::io::BufRead::skip_until(&mut prefix, b'\n')?;
        let done = take > 0 && buf[take - 1] == b'\n';
        let too_long = !done && buf.len() > available;
        if too_long && let Overflow::RetryChunk(message) = overflow {
            return Err(io::Error::new(io::ErrorKind::InvalidData, message));
        }
        out.extend_from_slice(&buf[..take]);
        reader.consume(take);
        if too_long {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request line exceeded maximum frame size",
            ));
        }
        if done {
            return Ok(out.len());
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use meowoo_helper_proto::encode_response;
    use tokio::io::AsyncReadExt as _;
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn client_rejects_wrong_version_even_in_success_and_preserves_remote_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session");
        let listener = UnixListener::bind(&path).unwrap();
        let client =
            HelperClient::new(path).with_expected_peer_uid(current_effective_uid().unwrap());
        let peer = async {
            for reply in [
                HelperResponse::Ok {
                    status: HelperStatus {
                        protocol_version: 0,
                        core_running: false,
                        core_version: None,
                        core_pid: None,
                        tun_enabled: false,
                        restart_count: 0,
                        gave_up: false,
                        control_socket_path: None,
                    },
                },
                HelperResponse::Error {
                    code: "denied".into(),
                    message: "policy".into(),
                },
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut body = Vec::new();
                stream.read_to_end(&mut body).await.unwrap();
                assert_eq!(
                    meowoo_helper_proto::decode_request(&body).unwrap(),
                    HelperRequest::Status
                );
                stream
                    .write_all(&encode_response(&reply).unwrap())
                    .await
                    .unwrap();
            }
        };
        let calls = async {
            assert_eq!(
                client.status().await.unwrap_err().version_mismatch(),
                Some((0, PROTOCOL_VERSION))
            );
            assert!(
                matches!(client.status().await,Err(HelperClientError::Remote{code,message}) if code=="denied" && message=="policy")
            );
        };
        tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(peer, calls) })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn exact_limit_requires_eof_or_an_included_newline_even_at_zero() {
        for capacity in 1..=5 {
            for data in [b"abc".as_slice(), b"ab\nnext", b"abc\nnext", b"", b"\n"] {
                let limit = if data.len() < 2 { 0 } else { 3 };
                let mut reader = BufReader::with_capacity(capacity, data);
                let mut out = vec![42];
                let result = read_frame(&mut reader, &mut out, limit, Overflow::Close).await;
                let (expected, rest) = data.split_at(limit);
                assert_eq!(out, expected);
                if rest.is_empty() || expected.ends_with(b"\n") {
                    assert_eq!(result.unwrap(), limit);
                } else {
                    let error = result.unwrap_err();
                    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                    assert_eq!(
                        error.to_string(),
                        "request line exceeded maximum frame size"
                    );
                }
                let mut remaining = Vec::new();
                reader.read_to_end(&mut remaining).await.unwrap();
                assert_eq!(remaining, rest);
            }
        }
    }

    #[tokio::test]
    async fn overflow_policy_only_consumes_the_bounded_request_prefix() {
        for policy in [Overflow::RetryChunk("over"), Overflow::Close] {
            let keep = matches!(policy, Overflow::Close);
            let mut reader = BufReader::with_capacity(3, &b"12345\nnext\n"[..]);
            let mut out = Vec::new();
            let err = read_frame(&mut reader, &mut out, 4, policy)
                .await
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(out, if keep { &b"1234"[..] } else { b"123" });
            assert_eq!(
                reader.fill_buf().await.unwrap(),
                if keep { &b"5\n"[..] } else { b"45\n" }
            );
        }
    }

    #[tokio::test]
    async fn full_size_frame_keeps_the_following_frame_intact() {
        let mut bytes = vec![b'x'; MAX_RESPONSE_LINE_BYTES - 1];
        bytes.extend_from_slice(b"\nnext\n");
        let mut out = Vec::new();
        for capacity in [8192, 65536] {
            let mut reader = BufReader::with_capacity(capacity, bytes.as_slice());
            assert_eq!(
                read_bounded_line(&mut reader, &mut out, MAX_RESPONSE_LINE_BYTES, "too long")
                    .await
                    .unwrap(),
                MAX_RESPONSE_LINE_BYTES
            );
            assert_eq!(out, &bytes[..MAX_RESPONSE_LINE_BYTES]);
            assert_eq!(
                read_bounded_line(&mut reader, &mut out, 5, "too long")
                    .await
                    .unwrap(),
                5
            );
            assert_eq!(out, b"next\n");
        }
    }

    #[tokio::test]
    async fn overflowing_chunk_can_be_retried_without_losing_its_delimiter() {
        let mut reader = BufReader::new(&b"large\nnext\n"[..]);
        let mut out = vec![0; 16];
        assert_eq!(
            read_bounded_line(&mut reader, &mut out, 5, "large")
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(out.is_empty());
        for frame in [&b"large\n"[..], b"next\n"] {
            read_bounded_line(&mut reader, &mut out, frame.len(), "large")
                .await
                .unwrap();
            assert_eq!(out, frame);
        }
    }

    #[tokio::test]
    async fn bounded_frames_preserve_next_line_and_count_newline_even_across_reads() {
        let mut reader = BufReader::with_capacity(2, &b"123\n4\n5678"[..]);
        let mut out = vec![0; 8];
        for expected in [&b"123\n"[..], b"4\n", b"5678", b""] {
            let n = read_bounded_line(&mut reader, &mut out, 4, "too long")
                .await
                .unwrap();
            assert_eq!(n, expected.len());
            assert_eq!(out, expected);
        }
        for input in [b"1234\n", b"12345"] {
            let mut reader = BufReader::with_capacity(2, input.as_slice());
            let err = read_bounded_line(&mut reader, &mut out, 4, "too long")
                .await
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(err.to_string(), "too long");
            assert_eq!(out, b"1234");
            assert_eq!(reader.fill_buf().await.unwrap(), &input[4..]);
        }
    }

    #[tokio::test]
    async fn client_verifies_peer_uid_before_writing_config_payload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("fake-helper.sock");
        let listener = UnixListener::bind(&sock).expect("bind unix sock");

        let my_uid = current_effective_uid().expect("current uid");
        let wrong_uid = if my_uid == 0 { 1 } else { 0 };

        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut received = Vec::new();
            let _ = stream.read_to_end(&mut received).await;
            received
        });

        let client = if wrong_uid == 0 {
            HelperClient::new(sock.clone())
        } else {
            HelperClient::new(sock.clone()).with_expected_peer_uid(wrong_uid)
        };
        assert_eq!(client.expected_peer_uid(), wrong_uid);

        let secret_yaml = "proxies:\n  - name: secret\n    password: super-secret-password\n";
        let err = client
            .apply_core(secret_yaml.into(), false)
            .await
            .expect_err("untrusted peer UID must be rejected");
        assert!(matches!(
            err,
            HelperClientError::UntrustedPeer {
                actual_uid: Some(uid),
                expected_uid,
            } if uid == my_uid && expected_uid == wrong_uid
        ));
        assert!(!err.is_unavailable());

        let received = srv.await.expect("server join");
        assert!(
            received.is_empty(),
            "client must NOT transmit any YAML/credentials before peer UID verification passes"
        );
    }

    #[tokio::test]
    async fn readiness_requires_a_reply_from_the_expected_protocol_before_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("wait.sock");
        let client = HelperClient::new(sock.clone())
            .with_expected_peer_uid(current_effective_uid().unwrap());
        let listener = UnixListener::bind(&sock).unwrap();
        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.read_to_end(&mut Vec::new()).await.unwrap();
            drop(stream);
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.read_to_end(&mut Vec::new()).await.unwrap();
            let response = HelperResponse::VersionMismatch {
                installed: 0,
                expected: PROTOCOL_VERSION,
            };
            stream
                .write_all(&encode_response(&response).unwrap())
                .await
                .unwrap();
        });
        assert!(matches!(
            client.wait_for_ready(Duration::from_secs(2)).await,
            Err(HelperClientError::VersionMismatch { installed: 0, .. })
        ));
        srv.await.unwrap();
        let _ = std::fs::remove_file(&sock);
        let _silent = UnixListener::bind(&sock).unwrap();
        assert!(matches!(
            client.wait_for_ready(Duration::from_millis(100)).await,
            Err(HelperClientError::Timeout(_))
        ));
    }

    #[tokio::test]
    async fn client_succeeds_when_peer_uid_matches_and_production_policy_pins_root() {
        let prod_policy = HelperEndpointPolicy::Production {
            socket_path: PathBuf::from("/var/run/meowoo-helper.sock"),
            plist_path: PathBuf::from("/Library/LaunchDaemons/app.meowoo.helper.plist"),
        };
        let prod_client = HelperClient::for_policy(&prod_policy).expect("prod client");
        assert_eq!(prod_client.expected_peer_uid(), 0);

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("ok-helper.sock");
        let listener = UnixListener::bind(&sock).expect("bind unix sock");
        let my_uid = current_effective_uid().expect("current uid");

        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = vec![0u8; 4096];
            let n = stream.read(&mut buf).await.expect("read req");
            assert!(n > 0);
            let resp = HelperResponse::Ok {
                status: HelperStatus {
                    protocol_version: PROTOCOL_VERSION,
                    core_running: false,
                    core_version: None,
                    core_pid: None,
                    tun_enabled: false,
                    restart_count: 0,
                    gave_up: false,
                    control_socket_path: None,
                },
            };
            let encoded = encode_response(&resp).unwrap();
            stream.write_all(&encoded).await.unwrap();
            stream.flush().await.unwrap();
        });

        let client = HelperClient::new(sock).with_expected_peer_uid(my_uid);
        let status = client.ping().await.expect("ping succeeds on matching UID");
        assert_eq!(status.protocol_version, PROTOCOL_VERSION);
        srv.await.expect("server join");
    }
}
