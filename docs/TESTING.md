# Testing

How Nerda Clipboard is checked, and the rules for adding, changing and removing tests. It adapts the shared testing standard for Kamron's projects to this repository; where they differ, this file wins.

There is no CI. Tests run on the Mac: **the default suite must pass before every commit**. The release script is the gate before a release: `scripts/release.sh --publish` runs `cargo test --release` and stops on a failure before anything is built, tagged or published.

## Kinds of checks

| Kind | Command | When |
| --- | --- | --- |
| Unit tests (default suite) | `cargo test` | Before every commit. Fast (well under a second once built), offline, deterministic. |
| Measurements | `cargo test --release -- --ignored --nocapture --test-threads 1 bench::` | When a change could affect speed or memory: recording, the history file, thumbnails, the shelf's frames, the caret's blink. They print tables and assert nothing. |
| Headless renders | `cargo build --release --features tooling`, then `target/release/nerda-clipboard --snap shelf.png --scene search` (`--list-scenes` for the rest) | After a change to how the shelf looks. Compare the picture by eye. |
| Manual checks | See [Manual checks](#manual-checks) | Before a release, and after touching `pasteboard.rs`, `status_item.rs` or the wiring in `main.rs`. |

A debug build always has Rune's headless tooling; a release build has it only with `--features tooling`.

### Environment variables

| Variable | Used by | Effect |
| --- | --- | --- |
| `NERDA_CLIPBOARD_DIR` | The app | Keeps the history and `config.json` in this folder instead of `~/Library/Application Support/nerda.clipboard`. Use a fresh `mktemp -d` folder for manual checks so the real history is never touched. |
| `NERDA_CLIPBOARD_DEBUG` | The app | Prints what the history thread sees (each change, what was recorded and how long after the change, what was given up) and how long the shelf took to appear. |
| `NERDA_BENCH_DIR` | Measurements | Keeps the generated histories in this folder, one per size, instead of a temp folder. |

The default suite needs none of them. Leave `NERDA_CLIPBOARD_DEBUG` unset when running it: the shelf tests would print and start a timing thread.

### The ignored tests

`cargo test` reports four ignored tests. They are the measurements in `src/bench.rs` (`ingest`, `scale`, `thumbnails`, `caret_blink`), not checks that were switched off. Run them in release mode, one thread at a time, with the command above; a debug build measures the wrong thing.

## What the default suite covers

| Rule | Where it lives | Tests |
| --- | --- | --- |
| Passwords, temporary copies (the nspasteboard.org markers, 1Password) and the app's own writes are never recorded | `pasteboard::is_private` | `pasteboard.rs` |
| When the pasteboard is read, retries of a copy that arrives after the pasteboard was cleared (Chromium, ef55369), giving up on empty changes, pause, ignored apps, the app's own pastes | `watch::Watch` | `watch.rs` |
| Which entry ↩, ⇧↩, ⌘C, ⌘1–⌘9, a double-click and the card menu paste under a search and a filter; what pin, delete, bulk delete and Clear send to the history | `ui.rs`, observed through the `Op`s it sends | `ui.rs` |
| The shelf's keys: selection, search, filters, marking, the delete and clear questions, Escape's order, menus, closing | `ui.rs` | `ui.rs` |
| Which keys the search field takes from the cards (⌘A, ⌘C, ⌘⌫, forward delete, ⇧ and ⌥ arrows), and that they never reach the history | `ui::for_search` | `ui.rs` |
| Only the cards near the viewport are built, and the selected card scrolls into view | `ui.rs`, `view.rs` | `ui.rs` |
| History on disk: a repeated copy moves to the front, trimming and the image budget keep pinned entries and the newest, deletes drop payloads and thumbnails, representations come back plain text first, image thumbnails | `store::Db` | `store.rs` |
| Classifying copied text as a link, a colour or text; link hosts; clipping on character boundaries | `model.rs` | `model.rs` |
| Settings files with missing or removed fields still load | `config.rs` | `config.rs` |
| The ⋯ menu shows a hidden menu bar icon again; saving that choice keeps the other settings' values and leaves a settings file that does not parse alone | `ui::set_menu_bar_icon`, `config::update` | `ui.rs`, `config.rs` |
| The allocator that returns large blocks keeps contents across grow and shrink | `alloc.rs` | `alloc.rs` |

How the tests are built:

- Store tests use a real SQLite history in a folder under the temp folder, removed when the test ends.
- Shelf tests drive a headless Rune `Runtime` with keys and clicks, on their own small history (`history()` in `ui.rs`), with the shelf opened the way the app opens it (`demo` off). `Store::recording()` stands in for the history thread, so a test sees each `Op` the shelf sends.
- `Watch` tests pass the change count, what a read found and the time; there is no real pasteboard or clock.
- No test reads this Mac's pasteboard, settings or history. A headless `Runtime` never writes the pasteboard either; a test that checks what the search field copies reads Rune's in-memory clipboard (`rune::clipboard::memory()`). The shelf tests call the real `open`, which asks AppKit for the screen under the pointer; off the main thread, as tests run, that returns nothing and the placement is skipped.
- Not covered by the default suite: which representation `pasteboard::read` keeps (files, then text, then text from RTF, then PNG or TIFF) and its size caps (`MAX_*_BYTES`). Both read AppKit data; manual check 1 covers the first.

## Manual checks

These stay manual because they need the real pasteboard, Accessibility, the global shortcut, a real window or other apps; none of that can run in a unit test. The rules behind them are tested above; what is checked here is the thin layer that talks to macOS.

Quit the installed Nerda Clipboard first (they would share the shortcut), then run a build on a scratch history:

```sh
NERDA_CLIPBOARD_DIR="$(mktemp -d)" NERDA_CLIPBOARD_DEBUG=1 cargo run --release -- --show
```

1. **Copies are recorded.** Copy text in TextEdit, a link in Safari, rich text in Notes, an image in Preview, two files in Finder and `#0a84ff`. Each appears first on the shelf (⇧⌘V) as the right kind.
2. **Late copies are recorded.** In Chrome, right-click a large image and choose Copy Image. It appears, and the debug log's "recorded change … after … ms" shows a wait above 0 ms.
3. **Private copies are not.** Copy a password from the Passwords app or 1Password. Nothing new appears, and the debug log shows no recorded change.
4. **The app's own pastes are not recorded again.** Paste an older entry with ↩. It moves to the front, and the debug log shows no "recorded change" line after the paste.
5. **Paste reaches the app behind.** With Accessibility allowed, ↩ pastes into the app that was in front. Without it, the shelf shows the Accessibility notice and the entry is on the clipboard for ⌘V.
6. **Pause.** Choose Pause Recording in the menu bar, copy something, resume, copy something else. Only the second copy appears.
7. **Hiding the menu bar icon.** Choose Hide Menu Bar Icon in the menu bar: the icon goes, and `config.json` says `"show_menu_bar_icon": false`. Quit and run again: the icon stays hidden. Open the shelf and choose Show Menu Bar Icon in its ⋯ menu: the icon comes back, and the file says `true`.
8. **The shelf.** ⇧⌘V opens it on the display under the pointer, above the Dock; clicking another app closes it; the search caret blinks. Type a search, press ⌘A and ⌘C: the search text shows selected, and it appears as a new entry the next time the shelf opens.
9. **Release signing.** After `scripts/release.sh`, install the disk image over the previous version: Accessibility is still allowed.

## Rules

What deserves a test here, and how tests are written. They bind every change, by a person or an agent.

### What gets a test

- Test by risk: what is recorded or skipped (privacy), which entry is pasted or deleted, what history is kept or trimmed, the shelf's key and phase rules, and parsing of what comes off the pasteboard.
- No tests for constants, labels, display wording, enum stepping, default values, layout and looks, or code that only forwards a call.
- Rendering is checked with `--snap` scenes and performance with `bench.rs`. Neither becomes an assertion in the default suite.

### Where rules live

- A decision lives in plain code and is tested there: `model.rs`, `Db`, `Watch`, `pasteboard::is_private`, the shelf functions in `ui.rs`.
- `pasteboard.rs`, `status_item.rs` and the history thread's loop in `store::spawn` stay a thin shell that only feeds those decisions. When a new rule would land there, pull it out first, then test it.
- What stays in the shell is covered by the manual checks above. Add a step there when you add OS-facing behaviour.

### How a test is written

- Test the behaviour the user sees: which `Op` the shelf sends, which entries are left, which reads are recorded. Do not assert exact wording, exact menu order, private layout constants or whole data snapshots.
- Time, files and data are passed in. No test depends on or waits for the real clock (no sleeps, no asserts on ages or timestamps), no unseeded randomness, no reading this Mac's settings, pasteboard or history, and nothing written outside a temp folder that the test removes.
- Tests own their fixtures. `demo::entries()` is sample data for screenshots and `--snap`; the default suite never uses it, so it can change freely. The measurements in `bench.rs` may run the shelf in demo mode, since they assert nothing.
- Shelf tests run with `demo` off, as the app does.
- Fakes only at a process or OS boundary, one per boundary: `Store::recording()` for the history thread, and the read closure passed to `Watch::look` for the pasteboard.
- One behaviour, one test. Parameterise with a table of cases instead of copying a test. Test names state the rule in plain English.

### When tests are added and removed

- Every bug fix starts with a test that fails without the fix, in the same commit and named after the bug. When the bug is visual or depends on OS timing that cannot be pulled out, say so in the commit message and add a manual check instead.
- A feature ships with tests for its rules, not one test per line.
- A test is deleted only with the code it covers, or when it breaks the rules above (wording, constants restated, duplicate coverage). When a feature goes, keep the tests of logic that stays.
- The history schema has no migrations yet (`CREATE TABLE IF NOT EXISTS`). The first change to it comes with a test that opens a `history.db` made with the old schema.
