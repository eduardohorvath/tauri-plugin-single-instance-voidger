# Voidger Phase 0 fork — tauri-plugin-single-instance 2.4.3 (clean)

This tree is the **product-candidate** copy. Spike HWND-gap instrumentation
is stripped. The tested implementation remains at `../plugin/` as of evidence
commit `954fccb344ce7a0f7732fe7b1c08bc63a75bc4f4`. See `../CLEAN_FORK.md`.

Not a product integration. Public API is unchanged: `init`, `Builder`,
`callback`, `dbus_id`, `destroy`. Features `deep-link` / `semver` remain
optional and unused.

Baseline: crates.io **2.4.3** (2026-07-13), SPDX Apache-2.0 OR MIT.

Do not edit `src/`, `src-tauri/`, or anything outside
`spikes/single-instance-phase0/`.

## Patch intent

| File | What changed vs 2.4.3 |
| --- | --- |
| `src/lib.rs` | Unchanged public API |
| `src/platform_impl/macos.rs` | Exclusive `File::try_lock` before bind; fail closed; `temp_dir` socket |
| `src/platform_impl/windows.rs` | Event **before** mutex; secondary never `Ok(())`; bounded waits; HWND destroyed while mutex still owned |
| `src/platform_impl/linux.rs` | No unwrap; non-`NameTaken` → `Err`; manage name only when owning |

No new crate features, no new public types, no extra Cargo dependencies.

## Windows order (actual code)

1. `CreateEventW` (`{id}-sia`, manual-reset, unsignaled).
2. `SetLastError(ERROR_SUCCESS)`.
3. `CreateMutexW` (`{id}-sim`, initial owner).
4. If mutex already exists: poll `FindWindowW` and bounded `WaitForSingleObject` on the mutex (20 × 25 ms). HWND found → bounded `SendMessageTimeoutW` unless `--launch-to-tray`. `WAIT_ABANDONED` / `WAIT_OBJECT_0` → become primary. Timeout with no HWND → `SetEvent` unless `--launch-to-tray`, then exit.
5. Primary creates the IPC HWND, then `WaitForSingleObject(event, 0)` to drain a click that landed in the mutex→HWND gap.

`--launch-to-tray` never sends COPYDATA and never `SetEvent`.

`SendMessageTimeoutW(..., SMTO_ABORTIFHUNG, 500 ms)` — not `SendMessageW`. OpenEvent retry is 20 × 25 ms. There is **no** `INFINITE` wait.

`WAIT_ABANDONED` is handled **only** as one outcome of that bounded mutex wait after `ERROR_ALREADY_EXISTS`. It is not an infinite wait and is not the ownership bit for a live primary.

### Shutdown order

`destroy`: `DestroyWindow` **first** (mutex still owned) → `CloseHandle` Event → `ReleaseMutex` + `CloseHandle` mutex.

## Linux

Session bus `Builder::session()`. `NameTaken` → notify + `exit(0)`. Any other `build()` error → `Err` (fail closed). No `unwrap` on session/name/serve.

## macOS / Rust 1.89

`File::try_lock` (flock) is the ownership bit. Bind-only without flock is **not** sufficient (macOS burst still dual-setup).

The official crate README / `rust-version` still say **1.77.2**. `File::try_lock` on `std::fs::File` stabilized in **Rust 1.89**. This spike therefore requires rustc **1.89+**. Voidger already pins 1.89, so the in-tree probe is fine. A future upstream PR must bump MSRV or not use `try_lock`.

## Identifiers

Probe uses `com.voidger.si-phase0-probe`. Never `com.voidger.desktop` or `com.voidger.desktop.e2e`.
