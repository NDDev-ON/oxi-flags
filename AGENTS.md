# Oxi Flags (`NDDev-Technocracy-OpenNetwork/oxi-flags`)

Pure-Rust, OpenFeature-compliant feature flags backed by a compile-time `flags.json` manifest, generated typed accessors, and an append-only PostgreSQL change log (`Apache-2.0`).

## Commands

- `just fix` — Format all Rust sources (`cargo fmt --all`)
- `just check-hygiene` — Formatting, forbidden `unsafe`/`allow`/`expect`/TLS dependency checks, and `actionlint`
- `just check` — Hygiene, Clippy across all feature combinations, strict library Clippy, `rustdoc -D warnings`, and `cargo-deny`
- `just test-unit` — Non-Docker unit and doc tests across `--no-default-features`, `build`, `store`, `command`, `sdk`, and `--all-features --lib --doc`
- `just test` — Unit tests plus full real PostgreSQL 19 container integration and behaviour tests (`tests/behaviours`)
- `just build` — Build across feature combinations
- `just verify` — Full CI parity (`check`, `test`, `build`, `cargo package --locked`, and `scripts/release-notices.py`)

## Engineering Rules

Work in a topic branch from `main` and open signed pull requests against `main`.

1. **Pure Rust 2024 & AWS-LC TLS:** `#![forbid(unsafe_code)]`, zero `#[allow(...)]` or `#[expect(...)]` in `src/`, zero `unwrap()`/`expect()`/`panic!()` in library code, and zero `openssl`, `openssl-sys`, `native-tls`, `ring`, or `rsa` in the resolved dependency graph.
2. **Least-privilege & append-only database invariants:** `FlagStore` must refuse startup on any connection that can reach write, ownership, trigger, schema-create, or sequence-update privileges (`INHERIT`, `SET ROLE`, `ADMIN OPTION`). `flags.changes` must remain append-only with explicit column lists and `pg_catalog, pg_temp` `search_path` isolation.
3. **Fail-safe outage semantics:** Never fall back to defaults when PostgreSQL is unreachable; preserve last-known values and report `STALE` until a fresh snapshot succeeds.
4. **Codegen fixture parity:** Any change to `src/codegen.rs` or `tests/fixtures/flags.json` must keep `tests/fixtures/flags.rs` matching byte-for-byte.
5. **Apache-2.0 & synthetic fixtures only:** Keep all source, comments, tests, and docs in English using neutral synthetic fixtures. Preserve `LICENSE` and `NOTICE` and keep `cargo deny check licenses sources bans` green with zero warnings.
