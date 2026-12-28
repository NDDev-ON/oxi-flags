# Changelog

All notable changes to `oxi-flags` are documented in this file.

## 0.1.0

### Added

- Initial Apache-2.0 release of `oxi-flags`, a standalone OpenFeature-compliant feature-flag SDK (`default = []`, opt-in `build`, `store`, `command`, and `sdk` features over SQLx + `rustls` + `aws-lc-rs`).
- Manifest parsing and strict validation (`Catalogue`, `KeyDefinition`, `Limits`, `FlagType`, `FlagValue`) for OpenFeature CLI `flags.json` manifests with numeric bounds, enumerated string values, and doctest/codegen injection guards.
- Build-script code generator (`codegen::build_script`, `include_flags!`) emitting typed `ProjectFlags`, `Flags`, and string value enums with `::oxi_flags::` paths.
- Self-contained validated tenant and write-cause value types (`TenantKey`, `FlagActor`, `FlagRequestId`, `FlagAction`, `FlagCause`, `CauseSettings`, `CauseError`) plus neutral error classification (`FlagsError`, `FlagsErrorKind`, `ChangeField`).
- Append-only PostgreSQL schema migration (`migrate::migrate`, `flags.changes` with `refuse_rewrite` trigger and least-privilege `grant_reader`/`grant_writer` helpers), atomic change writes (`changes::change` with optimistic `--expect` CAS, advisory lock timeouts, and transaction-local GUC cause settings), `changes::list`, and `changes::history`.
- Dedicated-session `FlagStore` with least-privilege reader reachability verification, `REPEATABLE READ READ ONLY` snapshot reads, `STALE` outage preservation, OpenFeature `FlagsProvider`, and clap `FlagsCommand`/`Commands` JSON CLI integration.
- Real PostgreSQL 19 container behaviour and hardening test suite, GitHub-hosted CI, CodeQL, and SLSA-attested release workflows.
