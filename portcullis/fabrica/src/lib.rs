//! **Fabrica** — Atrium's hermetic, air-gapped, reproducible source-build and
//! catalog-rebuild engine (`docs/spec/fabrica.md`, `docs/spec/opifex.md` §10.5).
//!
//! *"Fabrica builds the bundle; Opifex verifies and installs it."*
//!
//! Architecture (strict 4-phase pipeline):
//! 1. [`fetch`]: Phase 1 Fetch & Verify — zero code execution, bounded reads,
//!    SHA-256 verification before tar extraction, `Cargo.lock` and `[[patch]]`
//!    verification, upstream `.cargo/` rejection, offline vendored config.
//! 2. [`build`]: Phase 2 Hermetic Offline Reproducible Builder — [`build::SandboxBackend`]
//!    with [`build::HostIsolated`] (cleared env, `--offline --locked`, fixed
//!    remap prefixes, bounded output & timeout) and [`build::FreeBsdJailPlan`]
//!    (validated FreeBSD `jail.conf`, `nullfs` fstab, and `rctl` plan).
//! 3. [`audit`]: Phase 3 Hostile-Output Audit & Pack — `O_NOFOLLOW` tree audit,
//!    permissive SPDX transitive license audit, `portcullis_toml::validate`,
//!    unsigned `opifex::app::pack`, and 4-field `opifex::sign::read`.
//! 4. [`rebuild`]: Phase 4 Match-vs-`dev.` Identity Gate — requires exact match
//!    on BOTH `content` and `manifest` SHA-256 to preserve publisher identity;
//!    any divergence produces file-level diffs and downgrades cleanly to an
//!    unsigned `dev.` bundle with all publisher signatures stripped.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod audit;
pub mod build;
pub mod fetch;
pub mod fleet;
pub mod jail_runner;
pub mod rebuild;
pub mod recipe;
