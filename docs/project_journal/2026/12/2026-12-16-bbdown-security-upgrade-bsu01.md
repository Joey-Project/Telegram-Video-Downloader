---
id: 20261216-bsu01
title: Upgrade BBDown-rust and Vite for dependency security
status: completed
created: 2026-12-16
updated: 2026-12-16
branch: wip/bbdown-v0.11.5-security
pr: ""
supersedes: []
superseded_by: ""
---

# Upgrade BBDown-rust and Vite for dependency security

## Scope

- Pin `bbdown-core` to the published BBDown-rust `v0.11.5` commit
  `6d34a88c8e0a8758eeb861baafc81a9d2f52389b`, which upgrades the Rust
  RSA dependency to the patched 0.10 series.
- Pin the Vitest toolchain's Vite dependency to `8.3.7` to address
  `GHSA-p4f5-76q4-ffq7`.

## Evidence

- [BBDown-rust v0.11.5](https://github.com/Joey-Project/BBDown-rust/releases/tag/v0.11.5)
- [RustSec RSA advisory](https://rustsec.org/advisories/RUSTSEC-2023-0071.html)
- [GitHub Vite advisory](https://github.com/advisories/GHSA-p4f5-76q4-ffq7)
