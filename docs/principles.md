# Design principles

Every design and review in Cataly is judged against these principles, in this order.

## 1. Thin over OMP

- OMP is the engine. A new OMP release must work without anyone touching Cataly, unless
  OMP itself changes its public surfaces.
- Use only OMP's stable public surfaces: the rpc-ui protocol, the extension API, session
  files and CLI flags. Never depend on OMP internals. Carry no patch to OMP.
- The OMP extension is TypeScript, because OMP loads TypeScript. Keep it as small as
  possible. Logic lives in the Rust binary.
- CI runs against the latest OMP release.

## 2. Light

- No unused feature, code path, setting or compatibility shim.
- One implementation per concern.
- Few long-lived processes: one Rust daemon where possible. Measure memory before and
  after every change.

## 3. Fast

- Start-up, wake (messenger message to session reaction) and command latency are as low
  as possible.
- Measure first. Optimise nothing without a measurement.

## 4. Stable

- No panics in production paths. Every external call (OMP, network, file system,
  subprocess) has a bound, a timeout and a recovery path.
- Fail closed when safety is at stake.
- Every supported behaviour ships with tests on Linux, macOS and Windows. OS-specific
  features use the native platform's tests.

## Fixed constraints

- The Cataly hub and commands are Rust. The macOS login service uses Bun to launch the hub with
  the same privacy identity across Cataly updates.
- Releases target linux-x64, linux-arm64, darwin-arm64, darwin-x64 and windows-x64.
  Windows uses the native MSVC target and the GitHub-hosted `windows-latest` runner.
