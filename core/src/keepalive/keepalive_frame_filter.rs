use crate::constants::{
    FRAME_HEADER_SIZE, FRAME_KIND_OFFSET, FRAME_LENGTH_FIELD_SIZE, FRAME_STREAM_ID_OFFSET,
};
use crate::frame::{FrameCodec, FrameDecodeError, FrameKind};

use super::KEEPALIVE_STREAM_ID;

/// Maximum payload length accepted for any single frame. Frames are
/// normally chunked at 64 KiB; this generous cap keeps a hostile or
/// corrupt length header from forcing unbounded buffering (and, on
/// 32-bit targets, overflow) before the frame ever completes.
pub const MAX_FRAME_PAYLOAD_SIZE: usize = 16 * 1024 * 1024;

/// Maximum payload length of a keepalive `Ping`/`Pong` frame. Real
/// keepalive payloads are a 4-byte token echo; anything larger on the
/// reserved stream is corruption, not keepalive traffic.
pub const MAX_KEEPALIVE_PAYLOAD_SIZE: usize = 64;

/// A keepalive control frame extracted from the inbound byte stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeepaliveFrame {
    /// Peer asks for a `Pong` echo (frame seq id + payload to echo).
    Ping { seq_id: u32, payload: Vec<u8> },
    /// Peer answered our outstanding ping.
    Pong { payload: Vec<u8> },
}

/// Incremental frame-boundary filter stripping keepalive frames from the
/// inbound byte stream before bytes reach the RPC dispatcher.
///
/// Transports feed every inbound chunk through the filter in their
/// reader/dispatch loop: returned data bytes are forwarded to the
/// endpoint unchanged, and returned control frames are answered/handled
/// by the runtime — never dispatched to application handlers.
///
/// A trailing partial frame (for example a ping split across two socket
/// reads) is buffered internally until its remaining bytes arrive;
/// complete data frames are forwarded immediately, so chunking
/// semantics for the RPC layer are unchanged. Only `Ping`/`Pong` frames
/// *on the reserved keepalive stream* are stripped; other frames with
/// those kinds are forwarded untouched so the mux decoder reports them
/// exactly as it would without a filter.
///
/// Framing corruption fails fast with [`FrameDecodeError`] instead of
/// being silently swallowed or buffered without bound: a declared
/// payload length above [`MAX_FRAME_PAYLOAD_SIZE`], a keepalive payload
/// above [`MAX_KEEPALIVE_PAYLOAD_SIZE`], a length that overflows
/// `usize` arithmetic, or a control frame the codec rejects all return
/// `Err` and clear the internal buffer. Transports should tear the
/// connection down on error.
pub struct KeepaliveFrameFilter {
    buffer: Vec<u8>,
}

impl Default for KeepaliveFrameFilter {
    fn default() -> Self {
        Self::new()
    }
}

/// Parses and bounds-checks the frame header at `buf[pos..]`.
/// Returns `(total_frame_len, kind_byte, stream_id)`.
fn parse_header(buf: &[u8], pos: usize) -> Result<(usize, u8, u32), FrameDecodeError> {
    let len = u32::from_le_bytes(
        buf[pos..pos + FRAME_LENGTH_FIELD_SIZE]
            .try_into()
            .expect("length field slice"),
    ) as usize;
    // Untrusted wire length: checked arithmetic (32-bit `usize` wraps
    // `FRAME_HEADER_SIZE + u32::MAX` to a small value) and a hard cap.
    let total = FRAME_HEADER_SIZE
        .checked_add(len)
        .ok_or(FrameDecodeError::CorruptFrame)?;
    if len > MAX_FRAME_PAYLOAD_SIZE {
        return Err(FrameDecodeError::CorruptFrame);
    }
    let kind_byte = buf[pos + FRAME_KIND_OFFSET];
    let stream_id = u32::from_le_bytes(
        buf[pos + FRAME_STREAM_ID_OFFSET..pos + FRAME_STREAM_ID_OFFSET + 4]
            .try_into()
            .expect("stream id slice"),
    );
    Ok((total, kind_byte, stream_id))
}

/// Whether the frame at `pos..pos+total` is a strippable keepalive
/// control frame, decoding it into a [`KeepaliveFrame`]. Non-keepalive
/// frames yield `None` and are forwarded as data.
fn decode_control(
    buf: &[u8],
    pos: usize,
    total: usize,
    kind: FrameKind,
    stream_id: u32,
) -> Result<Option<KeepaliveFrame>, FrameDecodeError> {
    if stream_id != KEEPALIVE_STREAM_ID {
        return Ok(None);
    }
    let payload_len = total - FRAME_HEADER_SIZE;
    if payload_len > MAX_KEEPALIVE_PAYLOAD_SIZE {
        return Err(FrameDecodeError::CorruptFrame);
    }
    // Propagate codec rejection: silently dropping a malformed control
    // frame would desynchronize the stream without any signal.
    let decoded = FrameCodec::decode(&buf[pos..pos + total])?;
    let frame = decoded.inner;
    Ok(Some(match kind {
        FrameKind::Ping => KeepaliveFrame::Ping {
            seq_id: frame.seq_id,
            payload: frame.payload,
        },
        _ => KeepaliveFrame::Pong {
            payload: frame.payload,
        },
    }))
}

impl KeepaliveFrameFilter {
    pub fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    /// Bytes currently buffered awaiting a complete trailing frame.
    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    /// Feeds one inbound chunk; returns `(data_bytes, control_frames)`
    /// for all complete frames now available, or the framing error that
    /// makes the stream unusable.
    pub fn feed(
        &mut self,
        input: &[u8],
    ) -> Result<(Vec<u8>, Vec<KeepaliveFrame>), FrameDecodeError> {
        if self.buffer.is_empty() {
            self.feed_from_slice(input)
        } else {
            self.buffer.extend_from_slice(input);
            match self.drain_buffered() {
                Ok(result) => Ok(result),
                Err(error) => {
                    self.buffer.clear();
                    Err(error)
                }
            }
        }
    }

    /// Fast path: no partial frame is buffered, so scan `input` in
    /// place. Data is copied out exactly once (and only up to the first
    /// stripped control frame is deferred); a trailing partial frame is
    /// copied into the buffer.
    fn feed_from_slice(
        &mut self,
        input: &[u8],
    ) -> Result<(Vec<u8>, Vec<KeepaliveFrame>), FrameDecodeError> {
        let mut controls = Vec::new();
        let mut data: Vec<u8> = Vec::new();
        // Set once data assembly starts (first stripped control).
        let mut assembling = false;
        let mut pos = 0usize;

        while input.len() - pos >= FRAME_HEADER_SIZE {
            let (total, kind_byte, stream_id) = parse_header(input, pos)?;
            if input.len() - pos < total {
                break;
            }
            match FrameKind::try_from(kind_byte) {
                Ok(kind @ (FrameKind::Ping | FrameKind::Pong)) => {
                    match decode_control(input, pos, total, kind, stream_id)? {
                        Some(control) => {
                            if !assembling {
                                data.extend_from_slice(&input[..pos]);
                                assembling = true;
                            }
                            controls.push(control);
                        }
                        None => {
                            if assembling {
                                data.extend_from_slice(&input[pos..pos + total]);
                            }
                        }
                    }
                }
                _ => {
                    if assembling {
                        data.extend_from_slice(&input[pos..pos + total]);
                    }
                }
            }
            pos += total;
        }

        if !assembling {
            // No control frames stripped: the complete prefix forwards
            // as one copy; any trailing partial is buffered.
            let complete = &input[..pos];
            if pos < input.len() {
                self.buffer.extend_from_slice(&input[pos..]);
            }
            return Ok((complete.to_vec(), controls));
        }
        if pos < input.len() {
            self.buffer.extend_from_slice(&input[pos..]);
        }
        Ok((data, controls))
    }

    /// Processes frames already accumulated in `self.buffer` (a partial
    /// frame from an earlier chunk completed by newer input).
    fn drain_buffered(&mut self) -> Result<(Vec<u8>, Vec<KeepaliveFrame>), FrameDecodeError> {
        let mut data = Vec::new();
        let mut controls = Vec::new();
        let mut pos = 0usize;

        while self.buffer.len() - pos >= FRAME_HEADER_SIZE {
            let (total, kind_byte, stream_id) = parse_header(&self.buffer, pos)?;
            if self.buffer.len() - pos < total {
                break;
            }
            match FrameKind::try_from(kind_byte) {
                Ok(kind @ (FrameKind::Ping | FrameKind::Pong)) => {
                    if let Some(control) =
                        decode_control(&self.buffer, pos, total, kind, stream_id)?
                    {
                        controls.push(control);
                    } else {
                        data.extend_from_slice(&self.buffer[pos..pos + total]);
                    }
                }
                _ => data.extend_from_slice(&self.buffer[pos..pos + total]),
            }
            pos += total;
        }

        self.buffer.drain(..pos);
        Ok((data, controls))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::Frame;
    use crate::keepalive::keepalive_state::{encode_keepalive_ping, encode_keepalive_pong};

    fn data_frame(payload: &[u8]) -> Vec<u8> {
        FrameCodec::encode(&Frame {
            stream_id: 3,
            seq_id: 0,
            kind: FrameKind::Data,
            payload: payload.to_vec(),
        })
    }

    #[test]
    fn strips_ping_and_forwards_data_in_same_chunk() {
        let mut filter = KeepaliveFrameFilter::new();
        let mut chunk = encode_keepalive_ping(1);
        let data = data_frame(b"hello");
        chunk.extend_from_slice(&data);
        chunk.extend_from_slice(&encode_keepalive_pong(2, &2u32.to_le_bytes()));
        let (forwarded, controls) = filter.feed(&chunk).expect("feed");
        assert_eq!(forwarded, data);
        assert_eq!(
            controls,
            vec![
                KeepaliveFrame::Ping {
                    seq_id: 0,
                    payload: 1u32.to_le_bytes().to_vec(),
                },
                KeepaliveFrame::Pong {
                    payload: 2u32.to_le_bytes().to_vec(),
                },
            ]
        );
        assert_eq!(filter.buffered_len(), 0);
    }

    #[test]
    fn buffers_partial_frames_across_chunks() {
        let mut filter = KeepaliveFrameFilter::new();
        let ping = encode_keepalive_ping(9);
        let (forwarded, controls) = filter.feed(&ping[..5]).expect("feed partial ping");
        assert!(forwarded.is_empty());
        assert!(controls.is_empty());
        assert_eq!(filter.buffered_len(), 5);

        let (forwarded, controls) = filter.feed(&ping[5..]).expect("feed rest of ping");
        assert!(forwarded.is_empty());
        assert_eq!(
            controls,
            vec![KeepaliveFrame::Ping {
                seq_id: 0,
                payload: 9u32.to_le_bytes().to_vec(),
            }]
        );

        // Partial data frames are held until complete, then forwarded whole.
        let data = data_frame(b"payload");
        let (forwarded, controls) = filter.feed(&data[..4]).expect("feed partial data");
        assert!(forwarded.is_empty());
        assert!(controls.is_empty());
        let (forwarded, controls) = filter.feed(&data[4..]).expect("feed rest of data");
        assert_eq!(forwarded, data);
        assert!(controls.is_empty());
    }

    #[test]
    fn partial_frame_then_control_in_same_chunk() {
        // A chunk completing a buffered data frame and carrying a ping.
        let mut filter = KeepaliveFrameFilter::new();
        let data = data_frame(b"abc");
        filter.feed(&data[..6]).expect("feed partial");
        let mut rest = data[6..].to_vec();
        rest.extend_from_slice(&encode_keepalive_ping(3));
        let (forwarded, controls) = filter.feed(&rest).expect("feed rest");
        assert_eq!(forwarded, data);
        assert_eq!(controls.len(), 1);
    }

    #[test]
    fn pure_ping_chunk_yields_no_data() {
        let mut filter = KeepaliveFrameFilter::new();
        let (forwarded, controls) = filter.feed(&encode_keepalive_ping(0)).expect("feed");
        assert!(forwarded.is_empty());
        assert_eq!(controls.len(), 1);
    }

    #[test]
    fn unknown_kinds_forward_untouched() {
        let mut filter = KeepaliveFrameFilter::new();
        // A frame with an invalid kind byte (0xFF): the filter must not
        // swallow it — the mux decoder reports corruption as before.
        let mut bogus = data_frame(b"x");
        bogus[FRAME_KIND_OFFSET] = 0xFF;
        let (forwarded, controls) = filter.feed(&bogus).expect("feed bogus kind");
        assert_eq!(forwarded, bogus);
        assert!(controls.is_empty());
    }

    #[test]
    fn ping_off_keepalive_stream_forwards_as_data() {
        let mut filter = KeepaliveFrameFilter::new();
        // Ping kind on a regular stream is not keepalive traffic: only
        // the reserved stream id is stripped.
        let frame = FrameCodec::encode(&Frame {
            stream_id: 7,
            seq_id: 0,
            kind: FrameKind::Ping,
            payload: 1u32.to_le_bytes().to_vec(),
        });
        let (forwarded, controls) = filter.feed(&frame).expect("feed");
        assert_eq!(forwarded, frame);
        assert!(controls.is_empty());
    }

    #[test]
    fn oversized_declared_length_is_rejected_not_buffered() {
        let mut filter = KeepaliveFrameFilter::new();
        // Header alone claiming ~4 GiB: must error immediately (and on
        // 32-bit targets must not wrap the total length), never hang
        // waiting for bytes that will never model a valid frame.
        let mut header = Vec::new();
        header.extend_from_slice(&u32::MAX.to_le_bytes());
        header.extend_from_slice(&3u32.to_le_bytes());
        header.extend_from_slice(&0u32.to_le_bytes());
        header.push(FrameKind::Data as u8);
        let result = filter.feed(&header);
        assert_eq!(result, Err(FrameDecodeError::CorruptFrame));
        assert_eq!(filter.buffered_len(), 0);
    }

    #[test]
    fn oversized_keepalive_payload_is_rejected() {
        let mut filter = KeepaliveFrameFilter::new();
        let ping = FrameCodec::encode(&Frame {
            stream_id: KEEPALIVE_STREAM_ID,
            seq_id: 0,
            kind: FrameKind::Ping,
            payload: vec![0u8; MAX_KEEPALIVE_PAYLOAD_SIZE + 1],
        });
        assert_eq!(filter.feed(&ping), Err(FrameDecodeError::CorruptFrame));
    }

    #[test]
    fn default_filter_behaves_like_new() {
        let mut filter = KeepaliveFrameFilter::default();
        let (forwarded, controls) = filter.feed(&encode_keepalive_ping(4)).expect("feed");
        assert!(forwarded.is_empty());
        assert_eq!(controls.len(), 1);
    }

    #[test]
    fn stripped_ping_then_trailing_partial_buffers_remainder() {
        // Assembly is already underway (a ping was stripped) when the
        // chunk ends mid-frame: the partial tail must buffer, not drop.
        let mut filter = KeepaliveFrameFilter::new();
        let data = data_frame(b"hello");
        let mut chunk = encode_keepalive_ping(1);
        chunk.extend_from_slice(&data[..5]);
        let (forwarded, controls) = filter.feed(&chunk).expect("feed ping + partial");
        assert!(forwarded.is_empty());
        assert_eq!(controls.len(), 1);
        assert_eq!(filter.buffered_len(), 5);

        let (forwarded, controls) = filter.feed(&data[5..]).expect("feed rest of data");
        assert_eq!(forwarded, data);
        assert!(controls.is_empty());
    }

    #[test]
    fn non_keepalive_ping_after_stripped_ping_forwards_as_data() {
        // Once assembly starts (first control stripped), a subsequent
        // Ping-kind frame on a regular stream is copied out as data.
        let mut filter = KeepaliveFrameFilter::new();
        let regular = FrameCodec::encode(&Frame {
            stream_id: 7,
            seq_id: 0,
            kind: FrameKind::Ping,
            payload: 1u32.to_le_bytes().to_vec(),
        });
        let mut chunk = encode_keepalive_ping(2);
        chunk.extend_from_slice(&regular);
        let (forwarded, controls) = filter.feed(&chunk).expect("feed");
        assert_eq!(forwarded, regular);
        assert_eq!(controls.len(), 1);
    }

    #[test]
    fn buffered_completion_of_non_keepalive_ping_forwards_as_data() {
        // The buffered-drain path past a split chunk: a Ping-kind
        // frame on a regular stream completes across feeds and must
        // forward whole, not strip.
        let mut filter = KeepaliveFrameFilter::new();
        let regular = FrameCodec::encode(&Frame {
            stream_id: 7,
            seq_id: 0,
            kind: FrameKind::Ping,
            payload: 9u32.to_le_bytes().to_vec(),
        });
        let (forwarded, controls) = filter.feed(&regular[..5]).expect("feed partial");
        assert!(forwarded.is_empty());
        assert!(controls.is_empty());
        let (forwarded, controls) = filter.feed(&regular[5..]).expect("feed rest");
        assert_eq!(forwarded, regular);
        assert!(controls.is_empty());
    }

    #[test]
    fn buffered_oversized_completion_errors_and_clears_buffer() {
        // A header claiming an oversized payload, split across chunks:
        // the completing feed errors from the buffered path, which
        // must clear the buffer so the stream can resync on the next
        // valid frame instead of wedging on the poisoned prefix.
        let mut filter = KeepaliveFrameFilter::new();
        let mut header = Vec::new();
        header.extend_from_slice(&u32::MAX.to_le_bytes());
        header.extend_from_slice(&3u32.to_le_bytes());
        header.extend_from_slice(&0u32.to_le_bytes());
        header.push(FrameKind::Data as u8);
        let (forwarded, controls) = filter.feed(&header[..5]).expect("feed partial header");
        assert!(forwarded.is_empty());
        assert!(controls.is_empty());
        assert_eq!(
            filter.feed(&header[5..]),
            Err(FrameDecodeError::CorruptFrame)
        );
        assert_eq!(filter.buffered_len(), 0);
        let data = data_frame(b"after error");
        let (forwarded, _) = filter.feed(&data).expect("feed after error");
        assert_eq!(forwarded, data);
    }
}
