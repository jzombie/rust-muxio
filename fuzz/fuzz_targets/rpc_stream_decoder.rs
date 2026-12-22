#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use muxio_core::frame::{DecodedFrame, Frame, FrameDecodeError, FrameKind};
use muxio_core::rpc::rpc_internals::{RpcMessageType, RpcStreamDecoder, RpcStreamEvent};

/// Fixed-size RPC header prefix before metadata:
/// msg_type (1) + request_id (4) + method_id (8) + metadata_len (2).
const HEADER_PREFIX_LEN: usize = 15;

#[derive(Arbitrary, Debug)]
struct FuzzRpcMessage {
    msg_type: u8,
    valid_msg_type: bool,
    rpc_request_id: u32,
    rpc_method_id: u64,
    metadata: Vec<u8>,
    payload: Vec<u8>,
    /// Wire `metadata_len` override; `None` declares the actual
    /// metadata length. Arbitrary values (including `513..=65535`)
    /// exercise truncated-header waiting and metadata/payload
    /// boundary bleed.
    declared_metadata_len: Option<u16>,
    /// Byte offsets inside the wire message at which frame payloads
    /// split. Irregular cuts reach splits inside the 15-byte prefix
    /// and inside metadata at any total message size.
    split_offsets: Vec<u16>,
    /// `0`: none. `1`: `End` with empty payload. `2`: `Cancel` with
    /// empty payload. `3`: `End` carrying `terminal_payload`.
    /// `4`: `Cancel` carrying `terminal_payload`.
    terminal: u8,
    terminal_payload: Vec<u8>,
    /// Frame kind used for wire frames fed while the decoder is still
    /// accumulating the header: `0` legacy (`Open` first, then
    /// `Data`), `1` `End`, `2` `Cancel`, `3` `Data`.
    pre_header_kind: u8,
    /// `0`: no decode error. `1`: `ReadAfterCancel` on the first wire
    /// frame. `2`: `CorruptFrame` on every wire frame.
    /// `3`: `IncompleteHeader` on the last wire frame.
    decode_error_mode: u8,
    truncate: Option<u16>,
}

#[derive(Arbitrary, Debug)]
struct Input {
    messages: Vec<FuzzRpcMessage>,
}

struct WireFrame {
    kind: FrameKind,
    seq_id: u32,
    payload: Vec<u8>,
    decode_error: Option<FrameDecodeError>,
}

struct Expected {
    valid: bool,
    header_complete: bool,
    rpc_request_id: u32,
    rpc_method_id: u64,
    rpc_msg_type: RpcMessageType,
    metadata: Vec<u8>,
}

#[derive(Default)]
struct Track {
    headers: usize,
    payload: Vec<u8>,
    ended: bool,
}

fn drive(
    decoder: &mut RpcStreamDecoder,
    frame: &WireFrame,
) -> Result<Vec<RpcStreamEvent>, FrameDecodeError> {
    decoder.decode_rpc_frame(&DecodedFrame {
        inner: Frame {
            stream_id: 11,
            seq_id: frame.seq_id,
            kind: frame.kind,
            payload: frame.payload.clone(),
        },
        decode_error: frame.decode_error.clone(),
    })
}

fn handle_events(events: Vec<RpcStreamEvent>, track: &mut Track, expected: &Expected) {
    for event in events {
        assert!(!track.ended, "event emitted after End");
        match event {
            RpcStreamEvent::Header {
                rpc_request_id,
                rpc_method_id,
                rpc_header,
            } => {
                track.headers += 1;
                assert_eq!(track.headers, 1, "second Header event for one stream");
                assert!(expected.valid && expected.header_complete);
                assert_eq!(rpc_request_id, expected.rpc_request_id);
                assert_eq!(rpc_method_id, expected.rpc_method_id);
                assert_eq!(rpc_header.rpc_msg_type, expected.rpc_msg_type);
                assert_eq!(rpc_header.rpc_request_id, expected.rpc_request_id);
                assert_eq!(rpc_header.rpc_method_id, expected.rpc_method_id);
                assert_eq!(rpc_header.rpc_metadata_bytes, expected.metadata);
            }
            RpcStreamEvent::PayloadChunk { bytes, .. } => {
                assert_eq!(track.headers, 1, "payload before header");
                track.payload.extend_from_slice(&bytes);
            }
            RpcStreamEvent::End { .. } => {
                assert_eq!(track.headers, 1, "End before header");
                track.ended = true;
            }
            RpcStreamEvent::Error { .. } => {
                panic!("decoder must return errors, not emit Error events");
            }
        }
    }
}

fn decode_error_for(mode: u8, index: usize, count: usize) -> Option<FrameDecodeError> {
    match mode % 4 {
        1 if index == 0 => Some(FrameDecodeError::ReadAfterCancel),
        2 => Some(FrameDecodeError::CorruptFrame),
        3 if index + 1 == count => Some(FrameDecodeError::IncompleteHeader),
        _ => None,
    }
}

fuzz_target!(|input: Input| {
    for message in input.messages.iter().take(8) {
        let valid = message.valid_msg_type;
        let type_byte = if valid {
            message.msg_type % 3
        } else {
            // Guarantee an invalid message-type byte.
            3 + (message.msg_type % 253)
        };
        let expected_type = match type_byte {
            0 => RpcMessageType::Call,
            1 => RpcMessageType::Response,
            _ => RpcMessageType::Event,
        };
        // Actual metadata bytes present on the wire; the declared
        // length below is independent of this count.
        let metadata = &message.metadata[..message.metadata.len().min(512)];
        let payload = &message.payload[..message.payload.len().min(2048)];
        let declared_metadata_len = message
            .declared_metadata_len
            .unwrap_or(metadata.len() as u16) as usize;

        let mut wire = Vec::new();
        wire.push(type_byte);
        wire.extend_from_slice(&message.rpc_request_id.to_le_bytes());
        wire.extend_from_slice(&message.rpc_method_id.to_le_bytes());
        wire.extend_from_slice(&(declared_metadata_len as u16).to_le_bytes());
        wire.extend_from_slice(metadata);
        wire.extend_from_slice(payload);
        if let Some(len) = message.truncate {
            wire.truncate(usize::from(len));
        }

        let header_total = HEADER_PREFIX_LEN + declared_metadata_len;
        let header_complete = valid && wire.len() >= header_total;
        let expected_metadata: &[u8] = if header_complete {
            &wire[HEADER_PREFIX_LEN..header_total]
        } else {
            &[]
        };
        let expected_payload: &[u8] = if wire.len() > header_total {
            &wire[header_total..]
        } else {
            &[]
        };
        let expected = Expected {
            valid,
            header_complete,
            rpc_request_id: message.rpc_request_id,
            rpc_method_id: message.rpc_method_id,
            rpc_msg_type: expected_type,
            metadata: expected_metadata.to_vec(),
        };

        // Split the wire bytes at irregular offsets (inside the
        // prefix, inside metadata, or anywhere else). Frame kinds for
        // frames fed before the header completes follow
        // `pre_header_kind`: in `AwaitHeader` the decoder ignores the
        // frame kind and treats every payload as header/payload
        // bytes, which is exactly the behavior pinned here.
        let mut cuts: Vec<usize> = Vec::new();
        if wire.len() > 1 {
            for offset in message.split_offsets.iter().take(8) {
                let cut = usize::from(*offset) % wire.len();
                if cut > 0 && cut < wire.len() {
                    cuts.push(cut);
                }
            }
            cuts.sort_unstable();
            cuts.dedup();
        }
        let mut segments: Vec<&[u8]> = Vec::new();
        let mut start = 0usize;
        for cut in &cuts {
            segments.push(&wire[start..*cut]);
            start = *cut;
        }
        if start < wire.len() {
            segments.push(&wire[start..]);
        }

        let pre_header_mode = message.pre_header_kind % 4;
        let segment_count = segments.len();
        let mut wire_frames = Vec::new();
        let mut segment_start = 0usize;
        for (index, segment) in segments.iter().enumerate() {
            let kind = if segment_start < header_total {
                match pre_header_mode {
                    1 => FrameKind::End,
                    2 => FrameKind::Cancel,
                    3 => FrameKind::Data,
                    _ if index == 0 => FrameKind::Open,
                    _ => FrameKind::Data,
                }
            } else {
                FrameKind::Data
            };
            wire_frames.push(WireFrame {
                kind,
                seq_id: index as u32,
                payload: segment.to_vec(),
                decode_error: decode_error_for(message.decode_error_mode, index, segment_count),
            });
            segment_start += segment.len();
        }

        let mut decoder = RpcStreamDecoder::new();
        let mut track = Track::default();
        let mut error_seen = false;

        for frame in &wire_frames {
            match drive(&mut decoder, frame) {
                Ok(events) => handle_events(events, &mut track, &expected),
                Err(_) => {
                    error_seen = true;
                    break;
                }
            }
        }

        // Terminal frames are only fed once the header completed;
        // before that the decoder (in `AwaitHeader`) ignores frame
        // kinds entirely, which the `pre_header_kind` cases above
        // exercise. `End` with a payload drops the payload;
        // `Cancel` errors either way.
        let terminal_mode = message.terminal % 5;
        if !error_seen && header_complete && terminal_mode != 0 {
            let (kind, terminal_bytes): (FrameKind, &[u8]) = match terminal_mode {
                1 => (FrameKind::End, &[]),
                2 => (FrameKind::Cancel, &[]),
                3 => (
                    FrameKind::End,
                    &message.terminal_payload[..message.terminal_payload.len().min(512)],
                ),
                _ => (
                    FrameKind::Cancel,
                    &message.terminal_payload[..message.terminal_payload.len().min(512)],
                ),
            };
            let terminal_frame = WireFrame {
                kind,
                seq_id: wire_frames.len() as u32,
                payload: terminal_bytes.to_vec(),
                decode_error: decode_error_for(
                    message.decode_error_mode,
                    wire_frames.len(),
                    wire_frames.len(),
                ),
            };
            match drive(&mut decoder, &terminal_frame) {
                Ok(events) => handle_events(events, &mut track, &expected),
                Err(_) => error_seen = true,
            }
        }

        // Frames after `End` land in the `Done` state and must be
        // silently ignored. The stream decoder ignores
        // `DecodedFrame::decode_error` (the mux/session layers own
        // it), so even a corrupt-marked frame must not error here.
        if !error_seen && track.ended {
            let extra_frame = WireFrame {
                kind: FrameKind::Data,
                seq_id: u32::MAX,
                payload: b"garbage".to_vec(),
                decode_error: if message.decode_error_mode % 4 == 0 {
                    None
                } else {
                    Some(FrameDecodeError::CorruptFrame)
                },
            };
            let events = drive(&mut decoder, &extra_frame).expect("Done state must not error");
            assert!(events.is_empty(), "Done state must not emit events");
        }

        if !valid {
            assert_eq!(track.headers, 0, "invalid msg_type produced a Header");
            assert!(track.payload.is_empty());
            assert!(!track.ended);
            assert_eq!(
                error_seen,
                wire.len() >= HEADER_PREFIX_LEN,
                "invalid msg_type must error exactly once the prefix is buffered"
            );
        } else if header_complete {
            assert_eq!(track.headers, 1);
            assert_eq!(track.payload, expected_payload);
            match terminal_mode {
                1 | 3 => {
                    assert!(
                        track.ended,
                        "End frame after complete header must end the stream"
                    );
                    assert!(!error_seen);
                }
                2 | 4 => {
                    assert!(error_seen, "Cancel in AwaitPayload must error");
                    assert!(!track.ended);
                }
                _ => assert!(!track.ended && !error_seen),
            }
        } else {
            assert_eq!(track.headers, 0);
            assert!(track.payload.is_empty());
            assert!(!track.ended && !error_seen);
        }
    }
});
