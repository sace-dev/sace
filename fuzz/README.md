# `fuzz/` — cargo-fuzz harness

Standalone package (its own `[workspace]` and `Cargo.lock`): root `cargo build` / `cargo test`
never compile libFuzzer, and nothing here touches the root lockfile.

| Target | Fuzzes | Properties |
|---|---|---|
| `fuzz_jsonrpc_framing` | Newline-delimited JSON-RPC fixtures and the adapter reply parser from `StdioAdapter::call` | never panics; every fixture reply is exactly one `\n`-terminated frame (no frame injection); the `id` round-trips |
| `fuzz_zstd_blob_decode` | `decode_blob` (`crates/sace-store-sqlite/src/lib.rs`): `ZSTD` + zstd frame, or legacy raw JSON | never panics; anything that decodes re-encodes to a blob whose frame decompresses to exactly its JSON bytes |

`src/lib.rs` contains the framing fixtures and copies of the adapter reply parser and blob codec.
Update the corresponding fuzz helper when either production decoder changes.

## Run

cargo-fuzz needs a nightly toolchain:

```bash
cargo install cargo-fuzz
cargo +nightly fuzz run fuzz_jsonrpc_framing -- -max_total_time=300
cargo +nightly fuzz run fuzz_zstd_blob_decode -- -max_total_time=300 -malloc_limit_mb=2048
cargo +nightly fuzz cmin fuzz_zstd_blob_decode        # shrink the corpus
cargo +nightly fuzz tmin fuzz_zstd_blob_decode artifacts/fuzz_zstd_blob_decode/crash-…
```

On stable you can still check the harness, run the copies' unit tests, and replay fixed inputs:

```bash
cargo check --manifest-path fuzz/Cargo.toml --all-targets
cargo test  --manifest-path fuzz/Cargo.toml --lib
cargo run --release --manifest-path fuzz/Cargo.toml --bin fuzz_zstd_blob_decode -- some/input/file
```

`corpus/`, `artifacts/` and `coverage/` are git-ignored. Commit a crash reproducer as a
regression test in the owning crate, not as a corpus file.

## Fixed finding: frame-declared content size drove the allocation

`decode_blob` previously called `Decompressor::decompress(frame, size)` with `size` read straight
from the zstd frame header, reserving `size` bytes up front. A corrupt 20-byte row (`ZSTD`, a zstd
magic, a single-segment header declaring 2^62 bytes, and an empty raw block) aborted the process
instead of returning `Err`:

```text
5a 53 54 44  28 b5 2f fd  e0  00 00 00 00 00 00 00 40  01 00 00
```

**Fixed** in `crates/sace-store-sqlite/src/lib.rs` (and mirrored in `fuzz/src/lib.rs`):
`decode_blob` rejects declared sizes above `MAX_BLOB_BYTES` (64 MiB) before allocating and bounds
unknown-size streaming decompression with `Read::take(MAX_BLOB_BYTES + 1)`. The 20-byte reproducer
is now a permanent unit test in `sace-store-sqlite` and `fuzz`.
