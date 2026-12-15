# Patched copy of ruma-identifiers-validation

[ruma-identifiers-validation](https://github.com/ruma/ruma) 0.12.1 as published on crates.io, MIT like the original, wired in
through `[patch.crates-io]` in nobilis's `Cargo.toml`.

Why: ruma 0.17 (which matrix-sdk 0.19 pins) uses it, and it panics on two inputs a homeserver chooses
(RUSTSEC-2026-0588, RUSTSEC-2026-0589). The upstream fixes are in 0.13.0 and 0.14.0, which ruma 0.18 / matrix-sdk 0.20
bring; until the Matrix backend moves there, this copy refuses those inputs instead.

What is changed, and nothing else:

- `src/mxc_uri.rs`, `validate`: the index it returns is a `NonZeroU8`; `(index + 6) as u8` wrapped for a server name of
  250 bytes or more (to 0 at exactly 250, which `.unwrap()` turned into a panic, and otherwise to a wrong index). It is
  now `ServerNameMalformed` when the index does not fit.
- `src/key_id.rs`, `validate`: the colon's index was `as u8` too; past byte 255 it wrapped to a wrong index and the
  slice after it split a multi-byte character (a panic). It is now `MaximumLengthExceeded` when the index does not fit.
- Tests for both, in `nobilis_tests` at the end of each file.

The version stays 0.12.1, so `cargo audit` still lists both advisories: they are ignored in `.cargo/audit.toml` with a
pointer here. Drop this directory, the `[patch]` entry and those two ignores when matrix-sdk 0.20 is taken.
