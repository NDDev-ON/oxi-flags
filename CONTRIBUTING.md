# Contributing to `oxi-flags`

Thank you for contributing to `oxi-flags`. All contributions are accepted under the **Apache License 2.0** (see [LICENSE](LICENSE) and [NOTICE](NOTICE)).

## Prerequisites

- Stable Rust toolchain pinned in [rust-toolchain.toml](rust-toolchain.toml) (`rustfmt`, `clippy`).
- Docker (with `postgres:19-alpine`) for running the real PostgreSQL 19 behaviour test suite.
- `just`, `cargo-deny`, `gitleaks`, and `actionlint` for full local CI parity.

## Engineering Rules

1. **Pure Rust 2024 & AWS-LC TLS:** Zero `unsafe`, zero `#[allow(...)]` or `#[expect(...)]` in `src/`, zero `unwrap()`/`expect()`/`panic!()` in library code, and zero `openssl`, `openssl-sys`, `native-tls`, `ring`, or `rsa` in the resolved dependency graph.
2. **Real PostgreSQL 19 proofs:** Behavioural and hardening tests exercise real `postgres:19-alpine` containers, real TCP fault-injection proxies, and the real OpenFeature SDK without database mocks.
3. **Generated code parity:** Keep `tests/fixtures/flags.rs` byte-for-byte identical to `oxi_flags::codegen::generate` output for `tests/fixtures/flags.json`.
4. **License & attribution hygiene:** Preserve `LICENSE`, `NOTICE`, and verify `cargo deny check licenses sources bans` stays green with zero warnings.
5. **Signed commits & PRs:** Sign commits (`git commit -S`), use Conventional Commits (`feat:`, `fix:`, `docs:`, `test:`, `ci:`, `chore:`), and keep `just verify` green.
