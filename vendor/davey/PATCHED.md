# Patched copy of davey

[davey](https://github.com/Snazzah/davey) 0.1.5 as published on crates.io, MIT like the original (`README.md`), wired in
through `[patch.crates-io]` in nobilis's `Cargo.toml`.

Why: davey (0.2.0, November 2026, included) asks for openmls 0.8 / openmls_rust_crypto 0.5, whose hpke-rs 0.6 pins
`libcrux-sha3 = 0.0.8` (RUSTSEC-2026-0207, RUSTSEC-2026-0208) and brings `libcrux-secrets 0.0.5` (RUSTSEC-2026-0212).
openmls_rust_crypto 0.6 moves to hpke-rs 0.7, with libcrux-sha3 0.0.10 and libcrux-secrets 0.0.6.

What is changed, and nothing else:

- `Cargo.toml`: `openmls` 0.8.1 -> 0.9.2, `openmls_basic_credential` 0.5.0 -> 0.6.0, `openmls_rust_crypto` 0.5.1 -> 0.6.0.
- `src/session.rs`, `process_commit`: openmls 0.9 changed how a client's own commit comes back. 0.8 refused it with
  `StageCommitError::OwnCommit`, which davey caught to merge its pending commit; 0.9 hands it back as
  `ProcessedMessageContent::OwnPendingCommit` (and refuses only an own commit that is *not* the pending one,
  `OwnCommitMismatch`). The pending commit is merged on `OwnPendingCommit` instead, and the now-unused
  `ProcessMessageError` import is dropped.
- `src/session.rs`, `nobilis_tests` (added): one whole handshake round - an external-sender Add proposal, the commit
  fanned back to its author, the welcome, an Opus frame sealed and opened - so the openmls move is checked by more than
  its compiling.

Drop this copy once a davey release asks for openmls_rust_crypto 0.6 or newer itself.
