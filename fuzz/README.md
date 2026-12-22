# Fuzzing

Coverage-guided fuzz targets for the wire protocol in `muxio-core`,
using [`cargo-fuzz`](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer +
AddressSanitizer). The targets assert more than "does not crash": each
one checks the invariants of its layer (e.g. decoded frames re-encode
losslessly, decoding does not depend on transport chunk boundaries,
RPC payload reassembly matches the bytes fed in, the full
keepalive-filter + dispatcher pipeline survives arbitrary input).

| Target | Layer under test |
| --- | --- |
| `frame_codec` | `FrameCodec::decode` on raw bytes |
| `frame_mux_stream_decoder` | `FrameMuxStreamDecoder` reassembly (structured inputs, corrupted/truncated/reordered streams) |
| `keepalive_frame_filter` | `KeepaliveFrameFilter::feed`, incl. chunking invariance |
| `rpc_stream_decoder` | `RpcStreamDecoder` header/payload state machine (structured messages) |
| `protocol_pipeline` | `KeepaliveFrameFilter` → `RpcDispatcher::read_bytes`, as transports drive it |

## Running locally

Requires a nightly toolchain (AddressSanitizer and `--build-std` are
nightly-only) with the `rust-src` component, and `cargo-fuzz`:

```sh
rustup toolchain install nightly
rustup component add rust-src --toolchain nightly
cargo install cargo-fuzz
```

Seed the corpus from the checked-in seeds (copy them — do not pass
`fuzz/seeds/<target>` as a corpus argument, because libFuzzer writes
newly discovered corpus units into the first corpus directory and
would pollute the checked-in seeds):

```sh
mkdir -p fuzz/corpus/frame_codec
cp fuzz/seeds/frame_codec/* fuzz/corpus/frame_codec/
cargo +nightly fuzz run frame_codec -- -dict=fuzz/muxio.dict -max_total_time=60
```

The checked-in seeds already cover the wire constants (keepalive
stream id, zero sequence ids, valid RPC headers); `fuzz/muxio.dict`
additionally seeds the raw-byte mutators with those constants so a
cold corpus does not have to discover them by chance.

On Apple Silicon also pass `--target aarch64-apple-darwin` to
`cargo +nightly fuzz run ...`; on Linux the host triple is the default.

Crashing inputs land in `fuzz/artifacts/<target>/`. Reproduce one with:

```sh
cargo +nightly fuzz run frame_codec fuzz/artifacts/frame_codec/crash-<hash> -- -runs=1
```

## CI

`.github/workflows/fuzz.yml` runs every target for 60s on each pull
request and push to `main`, and for 30 minutes per target weekly
(Mondays 03:17 UTC). Manual runs with a custom budget are available via
`workflow_dispatch`. On failure the workflow uploads the artifacts and
corpus.

## Adding seeds

Drop interesting inputs in `fuzz/seeds/<target>/` with a descriptive
`.bin` name. For the structured targets (`frame_mux_stream_decoder`,
`rpc_stream_decoder`) any file from `fuzz/corpus/<target>/` works as a
seed — the inputs are `arbitrary`-encoded, so copy corpus files rather
than hand-crafting bytes.
