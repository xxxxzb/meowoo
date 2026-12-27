//! Pure versioned IPC protocol between the resident Meowoo backend process and UI window clients.
//!
//! This crate has zero `rune`, UI, or async-runtime dependencies. It defines:
//! - [`IpcMessage`] wire messages with explicit [`PROTOCOL_VERSION`] handshake negotiation;
//! - Length-prefixed JSON framing ([`framing`]) supporting incremental partial-read and coalesced
//!   multi-frame decoding with strict frame-size bounds;
//! - Unix domain socket path resolution ([`socket_path`]) defaulting to `<data_dir>/ui.sock` with a
//!   deterministic short-hash fallback that stays under macOS's 104-byte `sockaddr_un.sun_path` limit.

pub mod client;
pub mod delivery;
pub mod framing;
pub mod socket_path;

use meowoo_model::{AppState, BackendEvent, Page, UiCommand};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use client::{
    IpcClientError, IpcClientHandle, IpcSessionThreads, IpcUiSession, QuitFlushCallback,
    WakeCallback, WakerRegistrar, WindowControlMessage, connect_ui_session,
    connect_ui_session_with_timeout, send_open_main_window,
};
pub use framing::{
    DEFAULT_MAX_FRAME_BYTES, FRAME_HEADER_LEN, FrameDecoder, decode_frame, decode_frame_with_limit,
    encode_frame, encode_frame_with_limit, read_frame, read_frame_with_limit, write_frame,
    write_frame_with_limit,
};
pub use socket_path::{
    MACOS_SUN_PATH_LIMIT, MAX_UNIX_SOCKET_PATH_BYTES, UI_SOCKET_FILENAME, encoded_path_len,
    resolve_ui_socket_path, resolve_ui_socket_path_with_fallback_dir,
};

/// Bump whenever IPC message schemas, framing, or handshake semantics change incompatibly.
pub const PROTOCOL_VERSION: u32 = 4;

/// Role of a peer connecting to the resident backend `ui.sock` endpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientRole {
    /// Interactive Rune UI window process rendering the main window and/or menubar popover.
    #[default]
    UiWindow,
    /// Ephemeral second-instance launcher forwarding an activation request before exiting.
    Launcher,
}

/// Target window surface for an [`IpcMessage::ActivateWindow`] request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowTarget {
    Main,
    Popover,
}

/// Versioned wire messages exchanged over the Meowoo UI IPC socket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcMessage {
    /// Client-initiated handshake advertising its supported protocol version and peer role.
    Hello {
        protocol_version: u32,
        #[serde(default)]
        role: ClientRole,
    },
    /// Server handshake reply confirming protocol compatibility and carrying the initial [`AppState`].
    Welcome {
        protocol_version: u32,
        state: Box<AppState>,
    },
    /// Command forwarded from a UI window client to the resident backend actor.
    Command { command: Box<UiCommand> },
    /// Coalesced backend event pushed from the resident backend to connected UI clients.
    Event { event: Box<BackendEvent> },
    /// Requests showing or focusing a UI window surface.
    ActivateWindow {
        #[serde(default)]
        target: Option<WindowTarget>,
    },
    /// Requests opening and bringing the main desktop window to the foreground, optionally on `page`.
    OpenMainWindow {
        #[serde(default)]
        page: Option<Page>,
    },
    /// Requests a graceful coordinated shutdown of the peer process.
    Shutdown {
        #[serde(default)]
        reason: Option<String>,
    },
}

impl IpcMessage {
    /// Constructs a [`Self::Hello`] handshake message stamped with [`PROTOCOL_VERSION`].
    #[must_use]
    pub const fn hello(role: ClientRole) -> Self {
        Self::Hello {
            protocol_version: PROTOCOL_VERSION,
            role,
        }
    }

    /// Constructs a [`Self::Welcome`] handshake response stamped with [`PROTOCOL_VERSION`].
    #[must_use]
    pub fn welcome(state: AppState) -> Self {
        Self::Welcome {
            protocol_version: PROTOCOL_VERSION,
            state: Box::new(state),
        }
    }

    /// Constructs a [`Self::Command`] message.
    #[must_use]
    pub fn command(command: UiCommand) -> Self {
        Self::Command {
            command: Box::new(command),
        }
    }

    /// Constructs a [`Self::Event`] message.
    #[must_use]
    pub fn event(event: BackendEvent) -> Self {
        Self::Event {
            event: Box::new(event),
        }
    }

    /// Returns a stable diagnostic tag name for this message variant.
    #[must_use]
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "hello",
            Self::Welcome { .. } => "welcome",
            Self::Command { .. } => "command",
            Self::Event { .. } => "event",
            Self::ActivateWindow { .. } => "activate_window",
            Self::OpenMainWindow { .. } => "open_main_window",
            Self::Shutdown { .. } => "shutdown",
        }
    }
}

/// Errors produced during IPC framing, JSON serialization, or versioned handshake validation.
#[derive(Debug, Error)]
pub enum IpcError {
    #[error("ipc protocol version mismatch: received v{received}, expected v{expected}")]
    VersionMismatch { received: u32, expected: u32 },
    #[error("unexpected ipc handshake message: expected {expected}, got {actual}")]
    UnexpectedHandshake {
        expected: &'static str,
        actual: &'static str,
    },
    #[error("ipc frame length {len} bytes exceeds limit of {max} bytes")]
    FrameTooLarge { len: usize, max: usize },
    #[error("ipc frame length must be greater than zero")]
    EmptyFrame,
    #[error("truncated ipc frame: expected {expected} bytes, got {actual}")]
    TruncatedFrame { expected: usize, actual: usize },
    #[error("unexpected trailing {extra} bytes after single ipc frame")]
    TrailingBytes { extra: usize },
    #[error("unexpected end of stream while reading ipc frame")]
    UnexpectedEof,
    #[error("ipc json codec error: {0}")]
    Codec(#[from] serde_json::Error),
    #[error("ipc io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Validates a client [`IpcMessage::Hello`] handshake against [`PROTOCOL_VERSION`].
///
/// # Errors
/// Returns [`IpcError::UnexpectedHandshake`] if `msg` is not `Hello`, or
/// [`IpcError::VersionMismatch`] if `protocol_version != PROTOCOL_VERSION`.
pub fn validate_hello(msg: &IpcMessage) -> Result<ClientRole, IpcError> {
    match msg {
        IpcMessage::Hello {
            protocol_version,
            role,
        } => {
            if *protocol_version != PROTOCOL_VERSION {
                return Err(IpcError::VersionMismatch {
                    received: *protocol_version,
                    expected: PROTOCOL_VERSION,
                });
            }
            Ok(*role)
        }
        other => Err(IpcError::UnexpectedHandshake {
            expected: "hello",
            actual: other.kind_name(),
        }),
    }
}

/// Validates a server [`IpcMessage::Welcome`] handshake against [`PROTOCOL_VERSION`].
///
/// # Errors
/// Returns [`IpcError::UnexpectedHandshake`] if `msg` is not `Welcome`, or
/// [`IpcError::VersionMismatch`] if `protocol_version != PROTOCOL_VERSION`.
pub fn validate_welcome(msg: &IpcMessage) -> Result<&AppState, IpcError> {
    match msg {
        IpcMessage::Welcome {
            protocol_version,
            state,
        } => {
            if *protocol_version != PROTOCOL_VERSION {
                return Err(IpcError::VersionMismatch {
                    received: *protocol_version,
                    expected: PROTOCOL_VERSION,
                });
            }
            Ok(state.as_ref())
        }
        other => Err(IpcError::UnexpectedHandshake {
            expected: "welcome",
            actual: other.kind_name(),
        }),
    }
}

/// Consumes and validates a server [`IpcMessage::Welcome`] handshake, returning the owned [`AppState`].
///
/// # Errors
/// Returns [`IpcError::UnexpectedHandshake`] if `msg` is not `Welcome`, or
/// [`IpcError::VersionMismatch`] if `protocol_version != PROTOCOL_VERSION`.
pub fn into_welcome_state(msg: IpcMessage) -> Result<AppState, IpcError> {
    match msg {
        IpcMessage::Welcome {
            protocol_version,
            state,
        } => {
            if protocol_version != PROTOCOL_VERSION {
                return Err(IpcError::VersionMismatch {
                    received: protocol_version,
                    expected: PROTOCOL_VERSION,
                });
            }
            Ok(*state)
        }
        other => Err(IpcError::UnexpectedHandshake {
            expected: "welcome",
            actual: other.kind_name(),
        }),
    }
}
