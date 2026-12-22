#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use muxio_core::frame::{Frame, FrameCodec, FrameDecodeError, FrameKind, FrameMuxStreamDecoder};

#[derive(Arbitrary, Debug)]
struct FuzzFrame {
    stream_id: u32,
    seq_id: u8,
    kind: u8,
    payload: Vec<u8>,
}

#[derive(Arbitrary, Debug)]
struct Input {
    frames: Vec<FuzzFrame>,
    /// Per-chunk sizes cycled through in order; 0 is treated as 1.
    /// An empty list means byte-at-a-time feeding.
    chunk_sizes: Vec<u8>,
    /// `(byte offset, xor mask)` corruptions applied to the encoded
    /// stream; at most 8 are applied and a zero mask is a no-op.
    corrupt: Vec<(u16, u8)>,
    truncate: Option<u16>,
    shuffle: bool,
}

type EmittedFrame = (u32, u32, FrameKind, Vec<u8>, Option<FrameDecodeError>);

/// Pushes one `read_bytes` result batch into `emitted`. Returns `true`
/// when a framing error was emitted: transports tear the connection
/// down at the first error, so ingestion stops there — including any
/// frames the decoder already queued after the error within the same
/// batch. Continuing to feed later chunks after an error would compare
/// post-error reuse against discarded buffered frames, which is not a
/// property the decoder promises.
fn collect(
    results: impl Iterator<Item = Result<muxio_core::frame::DecodedFrame, FrameDecodeError>>,
    emitted: &mut Vec<EmittedFrame>,
) -> bool {
    for result in results {
        match result {
            Ok(frame) => emitted.push((
                frame.inner.stream_id,
                frame.inner.seq_id,
                frame.inner.kind,
                frame.inner.payload,
                frame.decode_error,
            )),
            Err(error) => {
                emitted.push((0, 0, FrameKind::Open, Vec::new(), Some(error)));
                return true;
            }
        }
    }
    false
}

fn run_whole(stream: &[u8]) -> Vec<EmittedFrame> {
    let mut decoder = FrameMuxStreamDecoder::new();
    let mut emitted = Vec::new();
    let _ = collect(decoder.read_bytes(stream), &mut emitted);
    emitted
}

fn run_chunked(stream: &[u8], chunk_sizes: &[u8]) -> Vec<EmittedFrame> {
    let mut decoder = FrameMuxStreamDecoder::new();
    let mut emitted = Vec::new();
    let sizes: Vec<usize> = chunk_sizes
        .iter()
        .take(16)
        .map(|size| usize::from(*size).max(1))
        .collect();
    let mut pos = 0usize;
    let mut step = 0usize;
    while pos < stream.len() {
        let size = if sizes.is_empty() {
            1
        } else {
            sizes[step % sizes.len()]
        };
        let end = (pos + size).min(stream.len());
        if collect(decoder.read_bytes(&stream[pos..end]), &mut emitted) {
            break;
        }
        pos = end;
        step += 1;
    }
    emitted
}

fuzz_target!(|input: Input| {
    // Build a byte stream of (mostly) valid frames, optionally
    // reversed (out-of-order delivery), bit-corrupted, or truncated
    // mid-frame, then feed it whole and in odd-sized chunks. The
    // decoder's output must not depend on how the transport chunked
    // the bytes.
    let mut encoded_frames: Vec<Vec<u8>> = Vec::new();
    for fuzz_frame in input.frames.iter().take(64) {
        let kind = match fuzz_frame.kind % 6 {
            0 => FrameKind::Open,
            1 => FrameKind::Data,
            2 => FrameKind::End,
            3 => FrameKind::Cancel,
            4 => FrameKind::Pong,
            _ => FrameKind::Ping,
        };
        encoded_frames.push(FrameCodec::encode(&Frame {
            stream_id: fuzz_frame.stream_id,
            seq_id: u32::from(fuzz_frame.seq_id),
            kind,
            payload: fuzz_frame.payload[..fuzz_frame.payload.len().min(1024)].to_vec(),
        }));
    }
    if input.shuffle {
        encoded_frames.reverse();
    }
    let mut stream: Vec<u8> = encoded_frames.concat();

    if !stream.is_empty() {
        for (offset, mask) in input.corrupt.iter().take(8) {
            if *mask != 0 {
                let index = usize::from(*offset) % stream.len();
                stream[index] ^= mask;
            }
        }
    }
    if let Some(len) = input.truncate {
        stream.truncate(usize::from(len));
    }

    let whole = run_whole(&stream);
    let chunked = run_chunked(&stream, &input.chunk_sizes);
    assert_eq!(chunked, whole, "decoder output depends on chunk boundaries");
});
