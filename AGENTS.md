# Nerda Clipboard

Clipboard history for macOS in Rust, built with [Rune](https://github.com/anomalyco/rune). It is in daily use: be careful with anything that changes what is recorded, skipped or pasted. The README describes the product, the settings, the build and the source layout.

## Commands

- Tests: `cargo test`.
- Run: `cargo run --release` (`-- --show` also opens the shelf). Set `NERDA_CLIPBOARD_DIR` to a scratch folder so the real history is never touched.
- Install: `scripts/bundle.sh --install`. Release: `scripts/release.sh` (`--publish` to tag and publish).

## Testing

Read [docs/TESTING.md](docs/TESTING.md) before adding, changing or removing a test, and before changing `pasteboard.rs`, `watch.rs` or the history thread. In short:

- `cargo test` must pass before every commit. There is no CI; `scripts/release.sh --publish` runs the suite and stops on a failure, which makes it the gate before a release.
- Decisions live in plain code and are tested there; `pasteboard.rs`, `status_item.rs` and the history thread only feed them. Pull a rule out of OS-facing code before testing it.
- A bug fix starts with a test that fails without the fix.
- Tests never depend on the real clock, sleep, or read the pasteboard, settings or history; files only in a temp folder the test removes. Tests use their own data, never `demo::entries()` (screenshot sample data).
- Assert behaviour (the `Op` sent, the entries left), not wording, menu order or layout constants. The `#[ignore]`d tests in `bench.rs` are measurements; run them as `docs/TESTING.md` says.
