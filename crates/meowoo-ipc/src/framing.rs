//! Length-prefixed (`u32` big-endian) UTF-8 JSON framing for [`IpcMessage`].

use std::io::{self, Read, Write};

use crate::{IpcError, IpcMessage};

/// Fixed 4-byte big-endian payload length prefix preceding every JSON frame.
pub const FRAME_HEADER_LEN: usize = 4;

/// Default maximum payload size (16 MiB), large enough for full [`meowoo_model::AppState`]
/// snapshots while preventing unbounded memory allocation on malformed headers.
pub const DEFAULT_MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

const BUFFER_SHRINK_THRESHOLD: usize = 64 * 1024;

/// Encodes `msg` into a length-prefixed JSON frame using [`DEFAULT_MAX_FRAME_BYTES`].
///
/// # Errors
/// Returns [`IpcError::Codec`] if serialization fails, or [`IpcError::FrameTooLarge`] if the
/// encoded JSON payload exceeds [`DEFAULT_MAX_FRAME_BYTES`].
pub fn encode_frame(msg: &IpcMessage) -> Result<Vec<u8>, IpcError> {
    encode_frame_with_limit(msg, DEFAULT_MAX_FRAME_BYTES)
}

/// Encodes `msg` into a length-prefixed JSON frame enforcing `max_frame_bytes`.
///
/// # Errors
/// Returns [`IpcError::Codec`] if serialization fails, or [`IpcError::FrameTooLarge`] if the
/// encoded JSON payload exceeds `max_frame_bytes` or `u32::MAX`.
pub fn encode_frame_with_limit(
    msg: &IpcMessage,
    max_frame_bytes: usize,
) -> Result<Vec<u8>, IpcError> {
    let mut frame = Vec::with_capacity(256);
    frame.resize(FRAME_HEADER_LEN, 0);
    serde_json::to_writer(&mut frame, msg)?;
    let len = frame.len().saturating_sub(FRAME_HEADER_LEN);
    if len == 0 {
        return Err(IpcError::EmptyFrame);
    }
    if len > max_frame_bytes {
        return Err(IpcError::FrameTooLarge {
            len,
            max: max_frame_bytes,
        });
    }
    let len_u32 = u32::try_from(len).map_err(|_| IpcError::FrameTooLarge {
        len,
        max: max_frame_bytes,
    })?;
    frame[..FRAME_HEADER_LEN].copy_from_slice(&len_u32.to_be_bytes());
    Ok(frame)
}

/// Decodes a single complete length-prefixed JSON frame using [`DEFAULT_MAX_FRAME_BYTES`].
///
/// # Errors
/// Returns [`IpcError::TruncatedFrame`], [`IpcError::EmptyFrame`], [`IpcError::FrameTooLarge`],
/// [`IpcError::TrailingBytes`], or [`IpcError::Codec`].
pub fn decode_frame(bytes: &[u8]) -> Result<IpcMessage, IpcError> {
    decode_frame_with_limit(bytes, DEFAULT_MAX_FRAME_BYTES)
}

/// Decodes a single complete length-prefixed JSON frame enforcing `max_frame_bytes`.
///
/// # Errors
/// Returns [`IpcError::TruncatedFrame`], [`IpcError::EmptyFrame`], [`IpcError::FrameTooLarge`],
/// [`IpcError::TrailingBytes`], or [`IpcError::Codec`].
pub fn decode_frame_with_limit(
    bytes: &[u8],
    max_frame_bytes: usize,
) -> Result<IpcMessage, IpcError> {
    if bytes.len() < FRAME_HEADER_LEN {
        return Err(IpcError::TruncatedFrame {
            expected: FRAME_HEADER_LEN,
            actual: bytes.len(),
        });
    }
    let len = parse_header_len(&bytes[..FRAME_HEADER_LEN], max_frame_bytes)?;
    let expected = FRAME_HEADER_LEN
        .checked_add(len)
        .ok_or(IpcError::FrameTooLarge {
            len,
            max: max_frame_bytes,
        })?;
    if bytes.len() < expected {
        return Err(IpcError::TruncatedFrame {
            expected,
            actual: bytes.len(),
        });
    }
    if bytes.len() > expected {
        return Err(IpcError::TrailingBytes {
            extra: bytes.len() - expected,
        });
    }
    Ok(serde_json::from_slice(&bytes[FRAME_HEADER_LEN..expected])?)
}

/// Writes a single length-prefixed JSON frame to `writer` using [`DEFAULT_MAX_FRAME_BYTES`].
///
/// # Errors
/// Returns encoding errors from [`encode_frame`] or underlying I/O errors.
pub fn write_frame<W: Write>(writer: &mut W, msg: &IpcMessage) -> Result<(), IpcError> {
    write_frame_with_limit(writer, msg, DEFAULT_MAX_FRAME_BYTES)
}

/// Writes a single length-prefixed JSON frame to `writer` enforcing `max_frame_bytes`.
///
/// # Errors
/// Returns encoding errors from [`encode_frame_with_limit`] or underlying I/O errors.
pub fn write_frame_with_limit<W: Write>(
    writer: &mut W,
    msg: &IpcMessage,
    max_frame_bytes: usize,
) -> Result<(), IpcError> {
    let frame = encode_frame_with_limit(msg, max_frame_bytes)?;
    writer.write_all(&frame)?;
    Ok(())
}

/// Reads a single length-prefixed JSON frame from `reader` using [`DEFAULT_MAX_FRAME_BYTES`].
///
/// Returns `Ok(None)` on a clean EOF at a frame boundary.
///
/// # Errors
/// Returns [`IpcError::UnexpectedEof`] on EOF mid-frame, [`IpcError::EmptyFrame`],
/// [`IpcError::FrameTooLarge`], [`IpcError::Codec`], or underlying I/O errors.
pub fn read_frame<R: Read>(reader: &mut R) -> Result<Option<IpcMessage>, IpcError> {
    read_frame_with_limit(reader, DEFAULT_MAX_FRAME_BYTES)
}

/// Reads a single length-prefixed JSON frame from `reader` enforcing `max_frame_bytes`.
///
/// Returns `Ok(None)` on a clean EOF at a frame boundary.
///
/// # Errors
/// Returns [`IpcError::UnexpectedEof`] on EOF mid-frame, [`IpcError::EmptyFrame`],
/// [`IpcError::FrameTooLarge`], [`IpcError::Codec`], or underlying I/O errors.
pub fn read_frame_with_limit<R: Read>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<Option<IpcMessage>, IpcError> {
    let mut header = [0u8; FRAME_HEADER_LEN];
    let mut read_so_far = 0usize;
    while read_so_far < FRAME_HEADER_LEN {
        match reader.read(&mut header[read_so_far..]) {
            Ok(0) => {
                return if read_so_far == 0 {
                    Ok(None)
                } else {
                    Err(IpcError::UnexpectedEof)
                };
            }
            Ok(n) => read_so_far += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(IpcError::Io(err)),
        }
    }

    let len = parse_header_len(&header, max_frame_bytes)?;
    let mut payload = vec![0u8; len];
    if let Err(err) = reader.read_exact(&mut payload) {
        return if err.kind() == io::ErrorKind::UnexpectedEof {
            Err(IpcError::UnexpectedEof)
        } else {
            Err(IpcError::Io(err))
        };
    }

    Ok(Some(serde_json::from_slice(&payload)?))
}

/// Incremental stream decoder handling partial reads (half-frames) and coalesced multi-frame chunks.
#[derive(Clone, Debug)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    read_offset: usize,
    max_frame_bytes: usize,
}

impl Default for FrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameDecoder {
    /// Creates a decoder enforcing [`DEFAULT_MAX_FRAME_BYTES`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_frame_bytes(DEFAULT_MAX_FRAME_BYTES)
    }

    /// Creates a decoder enforcing a custom maximum frame payload size in bytes.
    #[must_use]
    pub fn with_max_frame_bytes(max_frame_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            read_offset: 0,
            max_frame_bytes,
        }
    }

    /// Appends raw bytes received from a transport stream into the internal decode buffer.
    pub fn push(&mut self, chunk: &[u8]) {
        if self.is_empty() && self.read_offset > 0 {
            self.buf.clear();
            self.read_offset = 0;
        }
        self.buf.extend_from_slice(chunk);
    }

    /// Returns the number of unconsumed bytes currently buffered.
    #[must_use]
    pub fn buffered_len(&self) -> usize {
        self.buf.len().saturating_sub(self.read_offset)
    }

    /// Returns `true` when no unconsumed bytes remain in the buffer.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buffered_len() == 0
    }

    /// Clears all buffered bytes (useful when resetting after a fatal protocol error).
    pub fn clear(&mut self) {
        self.buf.clear();
        self.read_offset = 0;
        if self.buf.capacity() > BUFFER_SHRINK_THRESHOLD {
            self.buf.shrink_to_fit();
        }
    }

    /// Attempts to decode the next complete frame from the buffer.
    ///
    /// Returns `Ok(None)` when more bytes are needed for either the 4-byte header or the payload.
    /// Validates the declared frame length immediately once 4 header bytes arrive so oversized frames
    /// are rejected fail-fast before buffering the full body.
    ///
    /// # Errors
    /// Returns [`IpcError::EmptyFrame`], [`IpcError::FrameTooLarge`], or [`IpcError::Codec`].
    pub fn next_frame(&mut self) -> Result<Option<IpcMessage>, IpcError> {
        let unread = &self.buf[self.read_offset..];
        if unread.len() < FRAME_HEADER_LEN {
            return Ok(None);
        }

        let len = parse_header_len(&unread[..FRAME_HEADER_LEN], self.max_frame_bytes)?;
        let total = FRAME_HEADER_LEN
            .checked_add(len)
            .ok_or(IpcError::FrameTooLarge {
                len,
                max: self.max_frame_bytes,
            })?;

        if unread.len() < total {
            return Ok(None);
        }

        let parsed = serde_json::from_slice::<IpcMessage>(&unread[FRAME_HEADER_LEN..total]);
        self.read_offset += total;
        self.maybe_compact();

        Ok(Some(parsed?))
    }

    fn maybe_compact(&mut self) {
        if self.read_offset >= self.buf.len() {
            self.buf.clear();
            self.read_offset = 0;
            if self.buf.capacity() > BUFFER_SHRINK_THRESHOLD {
                self.buf.shrink_to_fit();
            }
        } else if self.read_offset >= BUFFER_SHRINK_THRESHOLD
            && self.read_offset * 2 >= self.buf.len()
        {
            self.buf.drain(..self.read_offset);
            self.read_offset = 0;
        }
    }

    /// Drains all currently complete frames from the buffer, leaving any trailing partial frame intact.
    ///
    /// # Errors
    /// Returns the first framing or JSON decoding error encountered.
    pub fn decode_all(&mut self) -> Result<Vec<IpcMessage>, IpcError> {
        let mut out = Vec::new();
        while let Some(msg) = self.next_frame()? {
            out.push(msg);
        }
        Ok(out)
    }
}

fn parse_header_len(header: &[u8], max_frame_bytes: usize) -> Result<usize, IpcError> {
    let raw = [header[0], header[1], header[2], header[3]];
    let len = u32::from_be_bytes(raw) as usize;
    if len == 0 {
        return Err(IpcError::EmptyFrame);
    }
    if len > max_frame_bytes {
        return Err(IpcError::FrameTooLarge {
            len,
            max: max_frame_bytes,
        });
    }
    Ok(len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_decoder_advances_cursor_and_compacts_large_consumed_prefixes() {
        let msg = IpcMessage::OpenMainWindow { page: None };
        let encoded = encode_frame(&msg).expect("encode");
        assert_eq!(decode_frame(&encoded).expect("decode"), msg);

        let mut dec = FrameDecoder::new();
        // Push enough coalesced frames to exceed BUFFER_SHRINK_THRESHOLD (64 KiB) + trailing partial frame.
        let count = (BUFFER_SHRINK_THRESHOLD / encoded.len()) + 50;
        let mut batch = Vec::with_capacity(encoded.len() * count + 2);
        for _ in 0..count {
            batch.extend_from_slice(&encoded);
        }
        batch.extend_from_slice(&encoded[..2]);
        dec.push(&batch);

        let decoded = dec.decode_all().expect("decode batch");
        assert_eq!(decoded.len(), count);
        assert_eq!(dec.buffered_len(), 2);
        assert!(
            dec.read_offset < BUFFER_SHRINK_THRESHOLD,
            "consumed prefix must compact once >=64 KiB, got offset {}",
            dec.read_offset
        );
        assert!(
            dec.buf.len() < batch.len() / 2,
            "underlying buffer must have compacted, len={} vs batch={}",
            dec.buf.len(),
            batch.len()
        );

        dec.push(&encoded[2..]);
        assert_eq!(dec.next_frame().expect("decode tail"), Some(msg));
        assert!(dec.is_empty());
        assert_eq!(dec.read_offset, 0);
    }
}
