#![no_main]

use libfuzzer_sys::fuzz_target;
use muxio_core::frame::FrameDecodeError;
use muxio_core::keepalive::KeepaliveFrameFilter;
use muxio_core::rpc::RpcDispatcher;

/// Cap work per input: a full transport pipeline over more than this
/// is representative of nothing a fuzzer needs to explore.
const MAX_INPUT: usize = 8192;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Chunking {
    Whole,
    Bytewise,
    Variable,
}

/// A finalized request extracted from the dispatcher. Sorted before
/// comparison: finalization recording order legitimately differs
/// across chunkings when several requests finalize inside one chunk.
type FinalizedRequest = (u32, u64, Option<Vec<u8>>, Option<Vec<u8>>);

#[derive(PartialEq, Debug)]
struct PipelineOutcome {
    finalized: Vec<FinalizedRequest>,
    error: Option<FrameDecodeError>,
}

/// Drains every finalized request among `header_ids` out of the
/// dispatcher, exercising the same extraction transports perform.
fn drain_finalized(
    dispatcher: &RpcDispatcher,
    header_ids: &[u32],
    finalized: &mut Vec<FinalizedRequest>,
) {
    for header_id in header_ids {
        if dispatcher.is_rpc_request_finalized(*header_id) == Some(true)
            && let Some(request) = dispatcher.delete_rpc_request(*header_id)
        {
            finalized.push((
                *header_id,
                request.rpc_method_id,
                request.rpc_param_bytes,
                request.rpc_prebuffered_payload_bytes,
            ));
        }
    }
}

/// One transport-style pass: filter keepalive frames out of the byte
/// stream, then hand the surviving bytes to the dispatcher. Stops at
/// the first framing error, exactly like a transport tearing the
/// connection down (empty forwarded slices are skipped, as transports
/// do after control-frame stripping).
///
/// Request ids returned by every successful `read_bytes` call are
/// accumulated and finalized requests are extracted once at the end,
/// not between chunks: deleting a request mid-stream changes how
/// later events route when the wire reuses a request id (the
/// dispatcher matches by id), so mid-stream extraction timing would
/// legitimately depend on chunk boundaries. Deferring extraction
/// makes the outcome a pure function of the event sequence. Clean
/// outcomes (finalized set plus terminal error) must be identical
/// for every chunking: transports deliver arbitrary socket splits,
/// so any divergence is a real bug.
fn run_pipeline(data: &[u8], chunking: Chunking) -> PipelineOutcome {
    let mut filter = KeepaliveFrameFilter::new();
    let mut dispatcher = RpcDispatcher::new();
    let mut seen_ids: Vec<u32> = Vec::new();
    let mut finalized: Vec<FinalizedRequest> = Vec::new();
    let mut error: Option<FrameDecodeError> = None;

    let mut pos = 0usize;
    while pos < data.len() {
        let size = match chunking {
            Chunking::Whole => data.len() - pos,
            Chunking::Bytewise => 1,
            Chunking::Variable => 1 + usize::from(data[pos]) % 31,
        };
        let end = (pos + size).min(data.len());
        match filter.feed(&data[pos..end]) {
            Ok((forwarded, _controls)) => {
                pos = end;
                if forwarded.is_empty() {
                    continue;
                }
                match dispatcher.read_bytes(&forwarded) {
                    Ok(active_ids) => seen_ids.extend(active_ids),
                    Err(dispatcher_error) => {
                        error = Some(dispatcher_error);
                        break;
                    }
                }
            }
            Err(filter_error) => {
                error = Some(filter_error);
                break;
            }
        }
    }

    // Extraction: the trailing empty read enumerates whatever the
    // queue still holds, including requests finalized inside a
    // failing chunk (whose `read_bytes` returned no ids) and any tail
    // on clean exhaustion. Accumulating every call's ids above means
    // extraction does not depend on that final enumeration alone.
    // Repeated ids are harmless: after a finalized entry is deleted,
    // further occurrences simply find the next match (or none).
    if let Ok(active_ids) = dispatcher.read_bytes(&[]) {
        seen_ids.extend(active_ids);
    }
    drain_finalized(&dispatcher, &seen_ids, &mut finalized);

    finalized.sort();
    PipelineOutcome { finalized, error }
}

/// Multiset containment for sorted finalized lists.
fn is_subset(small: &[FinalizedRequest], big: &[FinalizedRequest]) -> bool {
    let mut big_index = 0usize;
    for entry in small {
        while big_index < big.len() && &big[big_index] < entry {
            big_index += 1;
        }
        if big_index >= big.len() || &big[big_index] != entry {
            return false;
        }
        big_index += 1;
    }
    true
}

fuzz_target!(|data: &[u8]| {
    let data = &data[..data.len().min(MAX_INPUT)];
    let whole = run_pipeline(data, Chunking::Whole);
    let bytewise = run_pipeline(data, Chunking::Bytewise);
    let variable = run_pipeline(data, Chunking::Variable);

    if whole.error.is_none() {
        // Clean runs are fully chunking-invariant.
        assert_eq!(bytewise, whole, "byte-wise pipeline outcome diverges");
        assert_eq!(variable, whole, "variable-chunk pipeline outcome diverges");
    } else {
        // `feed` is atomic: a whole-chunk framing error discards the
        // valid prefix inside that chunk instead of dispatching it,
        // while finer chunkings dispatch everything before the error
        // point. Every chunking must still terminate with an error,
        // and chunkings that dispatched more of the prefix can only
        // have finalized a superset of the whole-chunk outcome.
        assert!(
            bytewise.error.is_some(),
            "byte-wise pipeline must fail where whole-chunk failed"
        );
        assert!(
            variable.error.is_some(),
            "variable-chunk pipeline must fail where whole-chunk failed"
        );
        assert!(
            is_subset(&whole.finalized, &bytewise.finalized),
            "whole-chunk finalized set is not covered by byte-wise outcome"
        );
        assert!(
            is_subset(&whole.finalized, &variable.finalized),
            "whole-chunk finalized set is not covered by variable-chunk outcome"
        );
    }
});
