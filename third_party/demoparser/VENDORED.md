# Vendored demoparser (CS2 demo parser core)

- Upstream: https://github.com/LaihoE/demoparser (MIT)
- Commit: 0f587c692e781d9aa4244660025c62d70e86d045 (2026-11-29)
- Crates: `src/parser` -> `parser/`, `src/csgoproto` -> `csgoproto/`

Local changes (reapply when updating):
- `csgoproto/build.rs` is a no-op and `[build-dependencies]` is dropped (upstream clones
  protobufs from the network at build time; the generated `src/protobuf.rs` is committed upstream).
- Removed `parser/src/bin/` (benchmarks), the crates' `Cargo.lock` files, and the csgoproto
  codegen tool (`src/main.rs`, `src/parser.rs`, `update_protos.py`).
- `parser/build.rs` is a no-op (upstream runs `cargo run` on the removed csgoproto codegen tool on
  every build; a nested cargo can deadlock on the build lock).
- `#![allow(warnings)]` added to both crate roots (upstream warnings drowned out ours).
- `parser/src/second_pass/game_events.rs`, `parse_event`: an event that doesn't decode, or has
  more keys than its description, is skipped (`Ok(None)`) instead of failing the whole demo.
  League servers that restored a match from a backup (DEM_Recovery frames) write such events.

History: c8f7927 (2026-09-30) until 0.4.19; updated for CS2's 11 Nov 2026 update (build 14197,
fixed8 fields: IllegalPathOp), 64-bit ResourceId_t (EntityNotFound) and string tables kept across
FullPackets.
