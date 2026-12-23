# wispr-flow-linux-helper

This fork publishes helper binaries independently for
[srivasv/wispr-flow-linux](https://github.com/srivasv/wispr-flow-linux).
Fork release tags use `v<version>-srivas.<revision>`; pushing a tag runs the
existing x86_64/aarch64 release workflow with the glibc 2.35 compatibility check.
Fixes are also submitted to [upstream](https://github.com/wispr-flow-linux/helper).


> Standalone repo (`github.com/wispr-flow-linux/helper`), split out of the
> `wispr-flow-linux` monorepo. Tagged `v*` releases publish prebuilt
> `wispr-flow-linux-helper-x86_64` and `wispr-flow-linux-helper-aarch64`
> binaries as Release assets, which the main `wispr-flow-linux` package build
> downloads instead of compiling the helper itself.

Clean-room Linux helper for Wispr Flow. It is a standalone process that speaks the
helper IPC contract the Wispr Flow Electron app already uses for its macOS (Swift)
and Windows (C#) helpers, and backs the OS-integration commands with **X11 and
Wayland** backends. The app ships no Linux helper; this fills that gap.

The Wayland backend injects via an **in-process `/dev/uinput` virtual keyboard**
(no `ydotoold` daemon, no root — just `/dev/uinput` write access from the logind
`uaccess` ACL) + `wl-clipboard`. **`PasteText` is live-validated** inserting text
into a focused native KDE Plasma Wayland app.

**Contract is the source of truth:**
[`docs/reference/ipc-contract.md`](https://github.com/wispr-flow-linux/wispr-flow-linux/blob/main/docs/reference/ipc-contract.md)
(+ `keycodes.json`, `commands.json`), kept in the main `wispr-flow-linux` repo.
Recovered directly from the shipped Electron bundle — not guessed.

## What works

| Command | X11 backend | Wayland backend |
|---|---|---|
| `IsReady` → `ACK` | ✅ handshake + keepalive | ✅ |
| `PasteText` | ✅ clipboard (`xclip`/`xsel`) + XTEST paste chord | ✅ **live-validated** — in-process text/plain+text/html clipboard + uinput paste chord (per-app: Ctrl+Shift+V for terminals, Ctrl+V elsewhere) |
| `SimulateKeyPress` | ✅ VK→keysym→keycode + XTEST | ✅ VK→evdev + uinput chord |
| `GetActiveAppInfo` / `GetAppInfo` | ✅ `_NET_ACTIVE_WINDOW`→PID/`WM_CLASS` | ✅ **KDE** via KWin script bridge; ⬜ other compositors |
| `GetRunningApps` | ✅ `_NET_CLIENT_LIST` | ⚠️ KDE: active app only (full list TBD); ⬜ other |
| `SetFocusChangeDetectorState` → `AppInfoUpdate` | ⬜ (TODO: `PropertyNotify`) | ✅ **KDE** — focus events on fd 3, gated & deduped |
| `GetSelectedTextViaCopy` | ⚠️ Ctrl+C copy-probe | ⚠️ Ctrl+C copy-probe |
| `GetAccessibilityStatus` | ✅ (connection live) | ✅ (uinput live) |
| `DictationStart` / `GetTextBoxInfo` → `TextBoxInfo` | AT-SPI caret/selection context | Same reader; unavailable for private fields or unmappable rich-text carets |
| `PasteText` → `UpdateEditedText` (auto-learn corrected words) | ✅ AT-SPI | ✅ AT-SPI — watches the pasted span, reports the edited text on focus loss / 15 s idle. New pastes cancel older observations. GTK/Qt work out of the box; Chromium/Electron apps need `--force-renderer-accessibility`. Terminals, password fields, unknown roles and ambiguous pasted spans are skipped. |
| everything else (intervals/BLE/panel/analytics…) | ACK no-op | ACK no-op |

`detect()` picks Wayland when `$WAYLAND_DISPLAY` is set and `/dev/uinput` is
writable, else X11 (`$DISPLAY`), else a no-op stub.

Design choice: unhandled commands are ACK'd as safe no-ops so the unmodified app
stays healthy instead of relaunch-looping the helper. See `src/main.rs` dispatch.

## Build

Needs a Rust toolchain (not currently installed on this machine):

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh   # if needed
cargo build            # debug
cargo build --release  # single stripped binary -> target/release/wispr-flow-linux-helper
cargo test             # framing roundtrip + decoder tests (proto.rs)
```

`x11rb` is pure-Rust (speaks the X11 wire protocol over the socket), so no
`libxcb`/`libX11` dev headers are required. For the clipboard baseline, install
`xclip` (or `xsel`). XTEST must be enabled on the X server (it is by default).

## Test without the full app

`test_harness.py` mimics Electron's spawn (4 stdio pipes: commands on stdin,
events on **fd 3**) and runs a scripted conversation:

```bash
cargo build
python3 test_harness.py            # uses ./target/debug/wispr-flow-linux-helper
RUST_LOG=debug python3 test_harness.py ./target/release/wispr-flow-linux-helper
```

Expected: an `ACK` for `IsReady`, an `ActiveAppInfo` for the focused window, a
`RunningApps` list, and an `AccessibilityStatus`. (PasteText/SimulateKeyPress are
commented out in the harness because they inject into the focused window.)

**Live injection test** (`live_inject_test.py`) exercises the real PasteText +
chord path against a focused editor:

```bash
# launches its own kate:
python3 live_inject_test.py target/release/wispr-flow-linux-helper
# or inject into whatever you already have focused (keep it focused ~5s):
python3 live_inject_test.py target/release/wispr-flow-linux-helper none
```

It PasteTexts a marker, overwrites the clipboard with a sentinel, then Ctrl+A/Ctrl+C
to read the editor back. The automated readback has a clipboard-owner race that can
report a false negative — the paste landing is verifiable by eye in the editor.

## Paste chord: per-app terminal detection + override

`PasteText` sets the clipboard, then synthesizes a paste chord. Terminals don't
paste on the stock Ctrl+V (it's quoted-insert in readline, visual-block in vim —
see wispr-flow-linux/wispr-flow-linux#35), so the chord is chosen per paste:

1. **Focused app is a terminal emulator** (kitty, ghostty, alacritty, konsole,
   wezterm, foot, xterm, warp, … — list in `src/paste.rs::looks_like_terminal`,
   matched against the active app's name / `bundleId`): **Ctrl+Shift+V**.
   Detection uses native X11 identity or the `ActiveAppProvider` (KWin bridge /
   GNOME extension / AT-SPI), so it needs no configuration and leaves non-terminal
   apps on the stock chord. Unknown focus → Ctrl+V.
2. **`WISPR_LINUX_HELPER_PASTE_KEYS`** env var, when set, overrides detection
   globally (`ctrl+v` or `ctrl+shift+v`) — the escape hatch if your terminal
   isn't in the list or you want one chord everywhere:

```bash
WISPR_LINUX_HELPER_PASTE_KEYS=ctrl+shift+v wispr-flow-linux-helper
```

Terminal not detected? The debug log line `paste target: app='…' id='…'
terminal=…` (stderr, `RUST_LOG=debug`) shows exactly what identity the provider
reported — PRs extending the list are welcome.

## Wiring into the app (Phase 0 packaging)

One mandatory patch to the unmodified Electron main bundle: the helper-path
resolver is a two-way `isMac ? mac : windows` switch with **no Linux case**
(ipc-contract.md §8). Add a `'linux'` branch pointing at this binary, staged
under `resources/Release/` (or wherever the Linux build places it), and spawn it
with `stdio:["pipe","pipe","pipe","pipe"]` (the app already does this).

## Layout

```
src/
  main.rs            entry: stdin reader, fd3 writer, dispatch, IsReady/ACK
  proto.rs           envelope + framing (escape '+'/'|', delimiter '|') + tests
  keymap.rs          Windows VK -> X11 keysym AND -> Linux evdev KEY_* (from keycodes.json)
  backend/
    mod.rs           Backend trait + types + detect() (Wayland > X11 > stub)
    x11.rs           X11 implementation (XTEST + _NET_* + xclip/xsel)
    wayland.rs       Wayland implementation (uinput injection + clipboard + KWin)
    uinput.rs        in-process /dev/uinput virtual keyboard
    wl_clipboard.rs  in-process text/plain+text/html clipboard (ext_data_control)
    kwin.rs          KDE active-window bridge + focus-event source (zbus + KWin script)
    stub.rs          no-op fallback (keeps handshake alive on unsupported sessions)
test_harness.py      Electron stand-in: scripted handshake/info conversation
live_inject_test.py  live PasteText + Ctrl+A/Ctrl+C round-trip against a focused editor
focus_test.py        focus-event (AppInfoUpdate) streaming + SetFocusChangeDetectorState gating
clipboard_test.py    in-process clipboard offers text/plain + text/html
```

## Roadmap (next, in priority order)

1. ✅ **KDE active-app identity + focus events** — done (`backend/kwin.rs`): KWin
   script pushes `windowActivated` → zbus service → cache + `AppInfoUpdate` events
   on fd 3 (gated by `SetFocusChangeDetectorState`).
2. ❌ **Held-modifier snapshot/restore** (Wayland) — removed; not achievable from
   a uinput device (the release is dropped by the kernel, the restore strands the
   modifier). Neutralising a physically-held modifier would need `EVIOCGRAB` on
   the real device, or deferring the chord until the user lets go.
3. ✅ **text/plain + text/html clipboard** (Wayland) — done (`backend/wl_clipboard.rs`,
   `ext_data_control`). TODO: X11 in-process selection owner; prior-clipboard
   save/restore (read side still uses `wl-paste`).
4. **Full `GetRunningApps` on KDE** — walk `workspace.windowList` in the KWin script.
   **GNOME path** — shell-extension equivalent of the KWin bridge.
5. **AT-SPI selection** — replace the copy-probe with real `atspi` Text-interface
   reads (`GetSelectedTextViaCopy` without synthetic Ctrl+C). Both backends.
6. **Focus tracking on X11** — `PropertyNotify` on `_NET_ACTIVE_WINDOW` → `AppInfoUpdate`.
7. **codingCliAgent detection** — terminal + running-process heuristics for the
   `ActiveAppInfo.codingCliAgent` enum.

## Legal

Clean-room reimplementation against a recovered IPC contract; ships no Wispr Flow
proprietary code, and is released into the public domain under the
[Unlicense](UNLICENSE). The app itself remains under its own terms — see the
[legal posture](https://github.com/wispr-flow-linux/wispr-flow-linux#legal-posture)
in the main repo.

## Isolated integration test

`parity_test.py` starts its own Xvfb display and D-Bus session and tests the real
helper against GTK fields. It verifies native X11 terminal paste detection,
invalid-override clipboard preservation, and post-paste Unicode corrections.
It requires Python 3 with PyGObject/GTK 3, Xvfb, xdotool, xprop and xclip.

```bash
/usr/bin/python3 parity_test.py ./target/debug/wispr-flow-linux-helper
```

The edit-observation regression runs GTK4 Zenity and Qt KDialog with both
focus-event targeting and bounded fallback search. It checks event delivery,
corrected text, non-editable focus targets, and fair traversal across windows.
The helper listens for GTK focused-state changes and Qt legacy focus events
independently of the compositor's active-app provider. Qt 5's older event-body
format is accepted alongside the modern AT-SPI format. Unsupported or stale
accessibles fall back to a bounded search; private fields remain excluded.
It requires GTK4 Zenity and KDialog in addition to the dependencies above.

```bash
cargo test --locked --no-run --message-format=json > /tmp/helper-tests.json
/usr/bin/python3 edit_observation_test.py /tmp/helper-tests.json
```

For Qt Quick fields (used by Plasma), install a Qt 6 `qml6`/`qml` runtime and
Qt Quick Controls, then run the same event/fallback matrix:

```bash
/usr/bin/python3 edit_observation_test.py /tmp/helper-tests.json --qtquick
```

This validates a Qt Quick text field, not every Plasma widget or application.

Rich-text correction observation expands embedded objects through AT-SPI
Hypertext links inside the focused editor. It never concatenates arbitrary
children or follows link URLs. Plain fields retain caret-based matching;
expanded fields require a unique dictated span. Passwords, nested editors,
attachments, foreign objects and inconsistent snapshots are skipped. Snapshot
reads have a two-second deadline, depth 16, 256 objects and 100,000 characters
per pass; two consistent passes are required. Existing report and watch caps
still apply. Lazy Chromium accessibility is activated by top-level metadata
queries, without enabling a screen reader.

Google Docs requires both screen reader and braille support enabled in
Tools > Accessibility settings. Correction observation follows the caret's
embedded table/row/cell chain to one text block, retaining the full paragraph
including inline links. Moving to another block ends observation with the last
captured text. Dictated spans crossing blocks remain unsupported.

The Chromium matrix uses a fresh profile, private Xvfb and private D-Bus for
plain/rich text, paragraphs, formatting, Unicode, links, mentions, anchors,
editor replacement and rejected private/ambiguous content. It covers focus
events, Google Docs-style table corrections after 15 seconds idle, and
discovery without a renderer-accessibility launch flag. Install
Chromium (or Chrome) and the AT-SPI Python introspection bindings, then run:

```bash
CHROMIUM_BIN=/path/to/chromium /usr/bin/python3 \
  edit_observation_test.py /tmp/helper-tests.json --chromium
WISPR_EDIT_TEST_ISOLATED=1 dbus-run-session -- \
  cargo test rich_text_boundaries -- --ignored
```

The D-Bus fixture verifies safety checks before text reads, malformed links,
cycles, changing identities, timeouts and resource limits. Real ChatGPT/Slack
dictionary acceptance remains a separate manual check after installing a
package containing this helper.

### Embedded terminals and selected text

Paste uses Ctrl+Shift+V for terminal apps and focused terminal widgets, including
VS Code's xterm.js textarea; ordinary editor fields keep Ctrl+V. Embedded terminal
detection requires accessibility data and an active ancestor window. If the
probe times out (800 ms), paste keeps the default shortcut or explicit override.

Selection reads use tracked focus or the deep active-window editor search before
falling back to copy. The AT-SPI 0.22 Text proxy spells `GetNSelections` incorrectly
on the wire, so the helper calls that exact D-Bus method directly. The selection
probe has a two-second budget, including tree discovery.

Run the isolated protocol and deep-editor regression without touching the desktop:

```bash
WISPR_EDIT_TEST_ISOLATED=1 dbus-run-session -- \
  cargo test selection_discovers_deep_active_editor -- --ignored
```

## Synergy 3 shortcuts

The global keyboard listener pauses while Synergy 3 controls another computer.

- Physical keyboards, OpenDeck virtual keyboards, and mouse shortcut buttons
  pass through the same gate. Keys already sent to Wispr are released when
  control leaves Linux, and remote presses are discarded.
- The gate reads Synergy's existing `entering screen` / `leaving screen` INFO
  records from `$XDG_STATE_HOME/Synergy/synergy.jsonl` (default:
  `~/.local/state/Synergy/synergy.jsonl`). No Synergy configuration edit is needed.
- Only records from the running user's current `synergy-core` lifetime count.
  Startup also checks the previous rotated log; live rotation retains focus
  and reads the open log while its replacement is temporarily absent.
- The core's `starting core` record establishes local focus before the first
  screen switch, so shortcuts work immediately after a reboot.
- A private checkpoint in `$XDG_STATE_HOME/wispr-flow/synergy-focus.json`
  preserves known focus across helper restarts after focus records rotate out.
  It is accepted only for the same Synergy core lifetime and a retained log
  inode with matching bytes at the saved cursor. Unseen records are replayed
  before any keys are forwarded; missing continuity still pauses shortcuts.
- With Synergy stopped, capture behaves normally. If Synergy is running but
  focus is unknown or its log is unreadable, shortcuts pause with a warning.
  Restore INFO logging, then move to the remote screen and back to resynchronize.
- This integration requires Synergy 3's JSONL format and INFO logging. Synergy's
  log delivery is asynchronous, so instantaneous switching still needs live
  validation. Deskflow, Barrier, and other log formats are not supported.

Run the passive live capture check while moving Linux → remote → Linux and
trying both the physical keyboard and OpenDeck on each screen:

```bash
cargo test live_synergy_capture -- --ignored --nocapture
```

The 120-second check injects no input and prints event counts, never typed text.
It compares ungated evdev input against the actual gated capture pipeline and
requires remote suppression plus working local input before and after switching.
