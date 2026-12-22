#![no_main]

use libfuzzer_sys::fuzz_target;
use muxio_core::constants::FRAME_HEADER_SIZE;
use muxio_core::frame::FrameDecodeError;
use muxio_core::keepalive::{KeepaliveFrame, KeepaliveFrameFilter};

/// Cap work per input: the interesting framing behavior happens within
/// the first few KiB, and unbounded inputs only slow the fuzzer down.
const MAX_INPUT: usize = 4096;

fn assert_controls_bounded(controls: &[KeepaliveFrame]) {
    for control in controls {
        let payload = match control {
            KeepaliveFrame::Ping { payload, .. } => payload,
            KeepaliveFrame::Pong { payload } => payload,
        };
        assert!(
            payload.len() <= muxio_core::keepalive::MAX_KEEPALIVE_PAYLOAD_SIZE,
            "keepalive payload exceeds the protocol cap"
        );
    }
}

type FeedResult = Result<(Vec<u8>, Vec<KeepaliveFrame>), FrameDecodeError>;

fn control_wire_len(control: &KeepaliveFrame) -> usize {
    let payload = match control {
        KeepaliveFrame::Ping { payload, .. } => payload,
        KeepaliveFrame::Pong { payload } => payload,
    };
    FRAME_HEADER_SIZE + payload.len()
}

/// Feeds `data` through a fresh filter in chunks sized by
/// `next_size(pos)`, stopping at the first error exactly like a
/// transport tearing the connection down. Returns the accumulated
/// result and the filter's buffered length at stopping time — on
/// error this exercises the buffered slow path's `buffer.clear()`,
/// which the whole-chunk fast path (empty buffer) cannot reach.
fn feed_in_chunks(data: &[u8], mut next_size: impl FnMut(usize) -> usize) -> (FeedResult, usize) {
    let mut filter = KeepaliveFrameFilter::new();
    let mut forwarded = Vec::new();
    let mut controls = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let end = (pos + next_size(pos).max(1)).min(data.len());
        match filter.feed(&data[pos..end]) {
            Ok((chunk_data, chunk_controls)) => {
                forwarded.extend_from_slice(&chunk_data);
                controls.extend(chunk_controls);
                pos = end;
            }
            Err(error) => return (Err(error), filter.buffered_len()),
        }
    }
    (Ok((forwarded, controls)), filter.buffered_len())
}

fuzz_target!(|data: &[u8]| {
    let data = &data[..data.len().min(MAX_INPUT)];

    // Whole-chunk feed: on error the filter must have dropped its
    // buffer (documented fail-fast contract) so a reused transport
    // cannot carry a poisoned partial frame into the next read.
    let mut filter = KeepaliveFrameFilter::new();
    match filter.feed(data) {
        Err(error) => {
            assert_eq!(filter.buffered_len(), 0, "buffer not cleared after error");

            // Chunked feeding parses the same headers, so it must fail
            // with the same error — and on the buffered slow path the
            // error must clear the accumulated partial frame.
            let (bytewise, bytewise_buffered) = feed_in_chunks(data, |_| 1);
            assert_eq!(
                bytewise,
                Err(error.clone()),
                "byte-wise feed must fail where whole-chunk feed failed"
            );
            assert_eq!(
                bytewise_buffered, 0,
                "buffer not cleared after byte-wise error"
            );

            let (variable, variable_buffered) =
                feed_in_chunks(data, |pos| 1 + usize::from(data[pos]) % 31);
            assert_eq!(
                variable,
                Err(error),
                "variable-chunk feed must fail where whole-chunk feed failed"
            );
            assert_eq!(
                variable_buffered, 0,
                "buffer not cleared after variable-chunk error"
            );
        }
        Ok((forwarded, controls)) => {
            assert_controls_bounded(&controls);

            // Forwarded data is the consumed prefix of the input with
            // complete control frames removed: a subsequence of that
            // prefix (not of the still-buffered trailing partial), in
            // order.
            let consumed = &data[..data.len() - filter.buffered_len()];
            let mut rest = consumed.iter();
            for byte in &forwarded {
                assert!(
                    rest.by_ref().any(|candidate| candidate == byte),
                    "forwarded bytes are not an in-order subsequence of the input"
                );
            }

            // Exact byte conservation: every input byte is either
            // forwarded, part of a stripped control frame's wire form,
            // or still buffered as a trailing partial frame.
            let stripped_len: usize = controls.iter().map(control_wire_len).sum();
            assert_eq!(
                forwarded.len() + stripped_len + filter.buffered_len(),
                data.len(),
                "forwarded + stripped + buffered must conserve input bytes"
            );

            // Chunking invariance: feeding one byte at a time — and in
            // irregular multi-byte chunks crossing the fast/slow path
            // transition — must produce exactly the whole-chunk result.
            // Transports deliver arbitrary socket chunk splits, so any
            // divergence here is a real protocol bug.
            let expected = (forwarded.clone(), controls.clone());
            let (bytewise, bytewise_buffered) = feed_in_chunks(data, |_| 1);
            assert_eq!(
                bytewise.as_ref().expect("byte-wise feed must succeed"),
                &expected,
                "byte-wise result diverges from whole-chunk"
            );
            assert_eq!(
                bytewise_buffered,
                filter.buffered_len(),
                "byte-wise buffered length diverges from whole-chunk"
            );

            let (variable, variable_buffered) =
                feed_in_chunks(data, |pos| 1 + usize::from(data[pos]) % 31);
            assert_eq!(
                variable.as_ref().expect("variable-chunk feed must succeed"),
                &expected,
                "variable-chunk result diverges from whole-chunk"
            );
            assert_eq!(
                variable_buffered,
                filter.buffered_len(),
                "variable-chunk buffered length diverges from whole-chunk"
            );

            // Idempotence: forwarded bytes contain no strippable
            // control frames, so a fresh filter passes them through
            // unchanged and buffers nothing.
            let mut fresh = KeepaliveFrameFilter::new();
            let (reforwarded, recontrols) = fresh
                .feed(&forwarded)
                .expect("forwarded bytes must re-feed cleanly");
            assert_eq!(reforwarded, forwarded, "forwarded bytes are not idempotent");
            assert!(
                recontrols.is_empty(),
                "forwarded bytes still carry controls"
            );
            assert_eq!(fresh.buffered_len(), 0, "forwarded bytes left a partial");
        }
    }

    // Post-error reuse: after an error clears the buffer, further feeds
    // (including the remainder of the poisoned chunk) must never panic,
    // and every error must again leave the buffer empty.
    let mut reused_filter = KeepaliveFrameFilter::new();
    for byte in data {
        if reused_filter.feed(std::slice::from_ref(byte)).is_err() {
            assert_eq!(
                reused_filter.buffered_len(),
                0,
                "buffer not cleared after reused-filter error"
            );
        }
    }
});
