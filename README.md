# oxi-flags

[![CI](https://github.com/NDDev-Technocracy-OpenNetwork/oxi-flags/actions/workflows/ci.yaml/badge.svg)](https://github.com/NDDev-Technocracy-OpenNetwork/oxi-flags/actions/workflows/ci.yaml)
[![CodeQL](https://github.com/NDDev-Technocracy-OpenNetwork/oxi-flags/actions/workflows/codeql.yaml/badge.svg)](https://github.com/NDDev-Technocracy-OpenNetwork/oxi-flags/actions/workflows/codeql.yaml)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

Pure-Rust, OpenFeature-compliant feature flags backed by a compile-time `flags.json` manifest, generated typed accessors, and an append-only PostgreSQL change log.

Licensed under the **Apache License, Version 2.0** (see [LICENSE](LICENSE) and [NOTICE](NOTICE)).

## Design Principles

- **Manifest-driven compile-time safety (`build` feature):** Declare keys, types (`boolean`, `integer`, `float`, `string`), defaults, and bounds (`minimum`, `maximum`, `allowedValues`) in an OpenFeature CLI `flags.json` manifest. `oxi_flags::codegen::build_script("flags.json")` emits typed `async` methods and string enums so unknown keys fail at compile time.
- **Official OpenFeature SDK (`store` & `sdk` features):** Every evaluation flows through the official `open-feature` Rust SDK via `FlagsProvider`, keeping OpenFeature optional at your public API boundary unless the `sdk` feature is enabled.
- **Append-only PostgreSQL audit trail (`migrate` & `changes`):** Values live in `flags.changes` with a PostgreSQL trigger refusing `UPDATE`, `DELETE`, and `TRUNCATE` even for table owners and superusers. Every write records its validated `FlagCause` (`FlagActor`, `FlagRequestId`, `FlagAction`) both as row columns and as transaction-local PostgreSQL settings (`app.actor`, `app.request_id`, `app.action` by default, configurable via `CauseSettings`), plus `Author` (`changed_by`) and `reason`.
- **Least-privilege reader guard & fail-safe staleness:** `FlagStore` maintains a dedicated read-only session (`default_transaction_read_only = on`), rejects startup if any reachable role (`INHERIT`, `SET ROLE`, or `ADMIN` membership) owns the schema/table or can mutate the table, sequence, or triggers, caches every active value in memory, and refreshes every two seconds. During a database outage, last-known values remain active and are marked `STALE` rather than silently reverting to defaults.
- **Pure Rust 2024 & AWS-LC TLS:** `#![forbid(unsafe_code)]`, zero `#[allow]`/`#[expect]` in `src/`, zero `unwrap()`/`expect()`/`panic!()` in library code, and SQLx over `rustls` + `aws-lc-rs` with zero OpenSSL, `native-tls`, `ring`, or `rsa`.

## Cargo Features

`default = []` so build scripts can depend on `build` without pulling database or runtime crates.

| Feature | Provides |
|---|---|
| `default = []` | `Catalogue`, `KeyDefinition`, `Limits`, `FlagType`, `FlagValue`, `CatalogueError`, `ValueError` (manifest parsing & validation only). |
| `build` | `codegen` (`build_script`, `write_typed_flags`, `generate`) for `build.rs` typed method generation. |
| `store` | `FlagStore`, `FlagView`, `StoreOptions`, `StoreState`, `StateChanges`, `Key`, `Misfit`, `migrate`, `changes`, `cause` (`TenantKey`, `FlagActor`, `FlagRequestId`, `FlagAction`, `FlagCause`, `CauseSettings`), `FlagsError`, and `FlagsErrorKind`. |
| `command` | Clap `FlagsCommand` (`list`, `set`, `unset`, `history`) and `Commands` JSON runner for operator CLIs and workers (implies `store`). |
| `sdk` | Public `provider` module exposing `FlagsProvider` and the pinned `open_feature` re-export for direct SDK integration (implies `store`). |

## Quick Start

In the crate holding `flags.json`:

```toml
[dependencies]
oxi-flags = { version = "0.1", features = ["store"] }

[build-dependencies]
oxi-flags = { version = "0.1", features = ["build"] }
```

```rust,ignore
// build.rs
fn main() -> std::process::ExitCode {
    oxi_flags::codegen::build_script("flags.json")
}

// src/lib.rs
oxi_flags::include_flags!();
```

Reading flags at runtime:

```rust,ignore
use oxi_flags::{StoreOptions, TenantKey};

let flags = ProjectFlags::connect(StoreOptions::new(reader_url)).await?;
let tenant = TenantKey::new_v7();
if !flags.for_tenant(tenant).api_accept_writes().await {
    // Reject mutating requests while writes are paused.
}
```

## Operational Boundaries

- **Propagation window:** Committed changes reach running stores within roughly the refresh interval (default 2 seconds) plus one read round-trip.
- **Direct session connection:** `FlagStore` sets session `role` and `default_transaction_read_only = on`, so it requires a direct PostgreSQL connection rather than a transaction-multiplexing pooler.
- **Immutable free-text fields:** `changed_by` and `reason` cannot be erased by application roles; do not place personal data in either field.
- **Product-wide overrides today:** `FlagStore::for_tenant(TenantKey)` forwards the tenant targeting key to the OpenFeature context so callers stay source-compatible when per-tenant overrides are added later.
- **Durable replay workflows:** Read flags in activities or before starting deterministic replay workflows, never inside replay code.

## Development Commands

Install the Rust toolchain pinned in [rust-toolchain.toml](rust-toolchain.toml) along with `just`, `cargo-deny`, `gitleaks`, `actionlint`, and Docker (for PostgreSQL 19 integration tests).

```sh
just fix            # Format Rust sources
just check-hygiene  # Formatting, forbidden attributes/unsafe/TLS checks, workflow lint
just check          # Hygiene, Clippy across feature matrix, rustdoc, cargo-deny
just test-unit      # Non-Docker unit and doc tests across all features
just test           # Unit tests plus real PostgreSQL 19 integration & behaviour suite
just build          # Build across feature combinations
just verify         # Full local CI parity (check, test, build, package, notices)
```

## Security & License

- Report vulnerabilities privately via [SECURITY.md](SECURITY.md).
- Licensed exclusively under the **Apache License, Version 2.0** ([LICENSE](LICENSE), [NOTICE](NOTICE)).
