#![no_main]

use libfuzzer_sys::fuzz_target;
use muxio_core::constants::FRAME_HEADER_SIZE;
use muxio_core::frame::{FrameCodec, FrameKind};

fuzz_target!(|data: &[u8]| {
    if let Ok(decoded) = FrameCodec::decode(data) {
        let frame = &decoded.inner;
        assert!(decoded.decode_error.is_none());

        // `Cancel` frames discard their payload on decode.
        if frame.kind == FrameKind::Cancel {
            assert!(frame.payload.is_empty(), "Cancel payload must be discarded");
        }

        // Re-encoding a decoded frame must round-trip, and the encoded
        // form can never be longer than the input it was decoded from
        // (the input may carry trailing bytes past the first frame).
        let encoded = FrameCodec::encode(frame);
        assert!(
            encoded.len() <= data.len(),
            "encoded frame longer than the input it was decoded from"
        );
        // Exact wire fidelity: a symmetric encode/decode defect (shared
        // field offset or endianness bug) would pass a self-roundtrip
        // while corrupting the wire format, so compare against the
        // consumed input prefix directly. `Cancel` frames discard
        // their payload on decode, so only the header bytes (with a
        // zeroed length field) must match.
        if frame.kind == FrameKind::Cancel {
            assert_eq!(&encoded[..4], &0u32.to_le_bytes());
            assert_eq!(&encoded[4..], &data[4..FRAME_HEADER_SIZE]);
        } else {
            assert_eq!(encoded.as_slice(), &data[..encoded.len()]);
        }
        let reparsed = FrameCodec::decode(&encoded).expect("encoded frame must decode");
        assert_eq!(reparsed.inner.stream_id, frame.stream_id);
        assert_eq!(reparsed.inner.seq_id, frame.seq_id);
        assert_eq!(reparsed.inner.kind, frame.kind);
        assert_eq!(reparsed.inner.payload, frame.payload);
    }
});
