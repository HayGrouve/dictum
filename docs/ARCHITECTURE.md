# Architecture

```
crates/
  dictum-engine/   speech → text; pure Rust + ONNX Runtime; no OS integration
  dictum/          the app: hotkey, mic, pipeline, insertion, tray (Windows and macOS)
```

## Engine (`dictum-engine`)

| Module | Responsibility |
| --- | --- |
| `mel.rs` | Pure-Rust NeMo-compatible 128-bin log-mel feature extractor (512-point real FFT via 256-point complex FFT, precomputed twiddles, reflect padding, sparse Slaney mel filterbank, per-feature normalisation). Matches `nemo128.onnx` to ~1e-5 while running ~4–5× faster with no extra ONNX session. |
| `parakeet.rs` | Parakeet TDT inference: `mel.rs` (log-mel features) → FastConformer encoder (int8 on CPU) → greedy TDT decoding with the joint `decoder_joint` model (FP32 preferred when present for lower WER on spontaneous/accented speech, with lazy frame extraction so duration-skipped frames are never copied). `Interrupt` cancels an in-flight run (ONNX Runtime `RunOptions::terminate` + a flag checked between decoder steps). |
| `boost.rs` | Vocabulary boosting. The user's terms are matched against the model's SentencePiece tokens (case-insensitive, every segmentation); during greedy decoding, tokens that start or continue a term get a logit bonus (12; halved for terms under 5 letters). It is all-or-nothing per term: when a boosted token changes the output, the decoder checkpoints and rolls back (boosting off for that step) unless the term is completed, so a half-forced term never leaves fragments. With a 40-term dev vocabulary the reference transcripts are unchanged (`vocabulary_does_not_change_ordinary_speech`). |
| `vad.rs` | Silero VAD v6 (bundled, 2 MB); 32 ms windows with carried state. |
| `segment.rs` | Turns a recording into segments: hysteresis on VAD probabilities, trimming with padding, `Pause` snapshots after 96 ms of silence (~150–250 ms after the last word, given Silero's lag) once the segment's speech (from its first word) has grown by 25 % since the last reported pause (so transcribing each snapshot adds up to at most ~5× the segment), `LongPause` after 256 ms (always reported), `CutPause` after 1 s, and splits at pauses once a segment is ≥ 10 s. A segment is its speech plus fixed padding, identified by `SegmentKey` (that sample range), so its key does not depend on when the hotkey is released and the same speech is never transcribed twice; its audio can (padding past the recorded audio is zeros, where a later release would have recorded room noise). `finish` returns an `Ending`: the whole rest, plus the same speech cut at the last pause of ≥ 1 s followed by more speech (the part before keeps that pause's snapshot key; shorter pauses often fall inside a sentence, where the cut cost the model too much context), used only if the part after is at most half of it (otherwise the cut saves little and loses context for most of the speech). A blip after the last pause (the hotkey's click) is left out. |
| `speculation.rs` | `Speculator`: from the segmenter's events, which speculative transcriptions to run, which to keep whatever comes next, and the final segments at the release. Shared by `pipeline.rs` and the latency test, which replays it on a virtual clock against a baseline config. |
| `resample.rs` | Streaming Kaiser-windowed sinc resampler (polyphase table, exact integer positions) from the device rate to 16 kHz. |
| `vocab.rs` | SentencePiece detokenisation. |
| `text.rs` | Deterministic clean-up: filler removal and voice commands (English and Bulgarian; only sounds that are nothing else count as fillers, so not "mm" or "мм", which are millimetres), vocabulary spelling (terms written as listed, split/joined words and one-letter misses in long terms corrected), personal dictionary. `join_segments` drops the period the model puts at the end of a segment when the next one continues the sentence: a comma before "and"/"or" (what the model writes there in the uncut fixtures), nothing before "of", "to", "with", "which"… — unless the period belongs to an abbreviation, an initial or an ellipsis. It runs whatever the language, with these English word lists, so another language's word spelled the same (Polish "to", say) gets the same treatment. No LLM — microseconds, no network. |
| `model.rs` | Pinned model manifest (sizes + SHA-256) and a resumable, verifying downloader. A partial file that already has its full size is judged by its hash, without a request (the server would answer 416). Also the HTTP agent the whole app uses: 20 s to connect, and a connection on which nothing moves for 30 s fails. ureq only limits whole phases, which would cut off a slow download, so a small `Transport` wrapper (`IdleLimit`) does this; there is no limit on the total time. A failed download carries a `DownloadProblem`, the cause in words for the user. The files come from Hugging Face; if that fails for any reason but the disk or a cancel, the default model's come from an unmodified copy in this repository's release `models-parakeet-tdt-0.6b-v3`, checked the same way and continuing the same partial file. That is a prerelease whose tag is no version, so `releases/latest` never returns it, and `update.rs` would refuse it. |

Why Parakeet TDT on ONNX Runtime: best accuracy/speed trade-off for local dictation on CPUs
(lower WER than Whisper large-v3 on the Open ASR leaderboard at a fraction of the compute), TDT
decoding skips frames instead of decoding every one, it emits punctuation and casing, and ONNX
Runtime ships prebuilt for Windows (with DirectML), macOS (with CoreML) and Linux.

## App (`dictum`)

```
 keyboard hook ──Command──► controller ──Job──► worker ──Done──► output
 (its own thread)           mic → resample      Parakeet         wait for modifiers up,
 hotkey::Machine            → VAD/segmenter     reuse/cancel     paste or type,
                                                speculation      restore clipboard
```

- **`hotkey.rs`** — platform-independent state machine: hold-to-talk, hands-free lock, cancel,
  "this was another shortcut" (another key within 300 ms → abort), resync after missed key-ups.
  `Hotkey::refusal` says why a hotkey shouldn't be used, per system, and whether it fires all the
  same. Settings refuses to pick such a one, but not to save other changes while the file has it.
  `Config::bindings` never fails: a file that has a hotkey that fires, if badly, keeps it (only the
  log and the settings window's "Controls" say what is wrong); for one that can't, the default
  takes over, with the reason on screen and in the tray.
- **`flight.rs`** — which stopped dictations Esc can still cancel. The hook must decide at once
  whether an Esc is ours (then the app doesn't see it) and may not wait for a lock, so this is two
  counters: the newest session stopped, and the latest one decided. A dictation is decided by
  whoever comes first, `cancel` (hook) or `land` (output, right before inserting), so an Esc either
  stops the text or reaches the app, never both. The worker skips cancelled jobs and a wait for
  the polished text ends early.
- **`pipeline.rs`** — `Dictation` (controller side) and `Worker` (engine side), applying the
  engine's `Speculator` steps. Speculation protocol: every pause sends `Speculate{generation}`;
  any later job that makes it useless bumps the generation (`SpecControl::supersede`), which
  skips it if queued or interrupts it if running, unless something is sure to reuse it
  (kept per session): an early segment with its key (`SpecControl::keep`); what a stopped
  recording's `Finish` will reuse, so the next recording's pauses don't interrupt it (`keep`);
  or the part before the latest pause of ≥ 1 s, which the ending can be cut at whatever is said
  next (`keep_for_cut`, one per session with its key; the next such pause, an early segment, or
  an ending not cut there releases it). Cancelling releases only that recording's; an entry
  goes once the worker has run or passed its job, and the worker stores the transcript in the
  same step, so the controller never sees a finished speculation as neither kept nor ready. `SpecControl` also holds the speculative
  transcripts by key (one store for both sides) until the next early segment, after which none
  can match; empty ones (the model sometimes returns nothing for cut-off audio) are not kept.
  `Segment`/`Finish` jobs reuse them when keys match. At the release the controller takes the
  `Ending`'s cut when the part before the pause is speculated (done, kept or under way), so
  only the part after it is transcribed; if that speculation came to nothing, `Finish`
  transcribes the two parts rejoined. `Finish` carries the release `Instant`: `Done.latency` is
  release → text ready (after a missed key-up, from when the key was first seen up, at most one
  ~100 ms poll after the real release), and the output log says whether a speculation was reused.
  With a `Preview` (`live_preview`, and the indicator on), the worker also reports each
  dictation's text so far, processed as it would be inserted: after every speculation (earlier
  segments plus that transcript), every early segment, and the final text. That is all the
  live caption is; it costs no extra transcription, so it updates at pauses, not word by word.
- **`polish.rs`** — the optional second hotkey's rewrite: the Messages API called with `ureq`
  (Claude Haiku, thinking off, `temperature: 0`), instructions for clean coding prompts, and checks
  that reject empty, runaway, or duplicated answers. `Polisher::start` runs a request on its own thread; the worker starts
  one for each long pause's full text (`polish_ahead` on `LongPause`, 256 ms of silence, so
  earlier speculation doesn't mean more API calls) and `Finish` reuses it when nothing more was
  said. The output thread waits until `timeout_ms` after the release, then falls back to the
  plain text. `hotkey::Machine` tracks which hotkey started a dictation (`Style`); a longer
  hotkey completed within 300 ms switches a fresh dictation to it. In doubt it is a plain one, as
  that must never reach the API by mistake: completing the plain hotkey while the polish one's keys
  are held (`ctrl+win`, then Shift for `ctrl+shift+win`; `right_ctrl`, then Win for `ctrl+win`)
  makes it plain at any time, whatever else is down by then. `set_style` tells the worker at once, past the jobs in its queue, and
  drops a rewrite under way. A press that matches both hotkeys means the narrower one (`right_ctrl`
  rather than `ctrl`), or the plain one if neither is. `Config::bindings` turns polishing off only if
  exactly the same presses match both. While the hotkey is held, nothing goes to the API for the
  first 350 ms (`SETTLED`), as it may still become another one; then `Polisher::warm` opens the
  connection with a free `GET /v1/models`, at most every 10 s, so the first rewrite skips DNS, TCP
  and TLS.
- **`audio.rs`** — cpal input stream opened once, then paused/resumed per dictation; follows
  default-device changes; mono mixdown in the callback. Which device that is, `mic.rs` decides,
  apart from cpal so it is tested everywhere: between dictations `recover` reopens a microphone that
  failed, and returns to the preferred one when the default stands in for it. A stream that works is
  only closed once its replacement is open; a device that is listed but doesn't open
  is tried again after 10 s, one that opens but sends nothing after a minute (the default serves
  meanwhile; it is given up after one recording of a second or two shorter ones in a row without a
  single chunk, silence being audio too), then ever more rarely; pressing the hotkey tries whatever is left.
- **`watch.rs`** — judges one recording's audio: no audio for 2 s (5 s before the first, for slow
  Bluetooth headsets; 300 ms after an error from the system, as not every error is fatal) means the
  device is gone, and nothing above -70 dBFS for the first 3 s that it is muted. Losing the device
  ends a hands-free recording; while the hotkey is held, a warning shows and the release works as
  always. Either way the audio so far is transcribed.
- **`activity.rs`** — what the tray (icon, tooltip) and the indicator show, from what the app is
  doing (`Activity`: loading, error, the recording and the queue of dictations whose text isn't
  in yet, each with the style its text will really get (`shown`: plain if the polisher is
  unavailable)), and whether the wait shown is for the recording that just ended (only then
  does the indicator hold the recording for 150 ms, so a quick result doesn't flash). It keeps
  the latest preview of each dictation still recording or pending, by session, and the caption
  is the one of the dictation the indicator shows, so a late result of an earlier dictation never
  shows over the current recording.
  `app.rs`'s `Board` keeps one and shows it. Errors are kept by kind (`Problem`: model, microphone,
  settings, polish), and only what resolves a kind clears it, so a dictation that works doesn't
  hide a settings mistake. A message (`notice.rs` has the texts) waits until no dictation is on
  screen, then stays for a few seconds. Messages show in the caption's place, marked with a blue or
  amber dot so they can't be taken for recognised words, and also with `indicator = false`: they
  are rare, and the first start or a lost text would otherwise pass in silence.
- **`app.rs`** — thread wiring, model download/load, status board → tray, safety nets (missed
  key-up watchdog, max recording length, accidental taps < 250 ms). `Output` keeps the last text in
  memory before it tries to insert it, for *Copy last dictation*. For a polished prompt it compares
  the window in front (on macOS the app and its focused window) with the one at the release, and
  doesn't insert into another. The controller asks the
  platform for a clipboard snapshot when a dictation that pastes (with `restore_clipboard`)
  starts, and drops it if the dictation is cancelled or recognises nothing; the snapshot's
  ticket ties that to the dictation, so a later one keeps its own.
- **`platform/paste.rs`** — what both platforms share around a paste that restores the
  clipboard (platform independent, so it is built and tested everywhere). Saving the clipboard
  can take 100s of ms (a 4K screenshot is two ~33 MB formats; Office and browsers render their
  formats only when asked), so it happens in the background 350 ms into a dictation (past the
  other-shortcut and accidental-tap windows) and the paste reuses it if the clipboard is
  unchanged (Windows sequence number, macOS change count), else saves afresh. Restoring also
  runs in the background, 250 ms after the target app read the text, so the indicator goes idle
  as soon as the text is in. One `Gate` serialises snapshot, paste and restore: a snapshot never
  reads our offered text (that would look like the paste being consumed) and the next paste
  waits for the previous restore. `Tickets` decide whether a snapshot is still wanted: a new
  dictation, a cancel or the paste revokes it, so no copy of the clipboard outlives its use.
- **`settings.rs`** — the settings window minus the drawing: sections, fields and how each is
  edited (`Control`), labels, choices, reading the config into the window and back (`Form`),
  validation, enable rules, the controls help and saving. Platform differences (hotkey presets,
  "Start with Windows" / "Start at login") are data here. Each platform draws its window from it.
- **`config.rs`** — the settings file. A mistake in it is reported by line and setting name, never
  by quoting it or the parser's message, as the line may hold the API key; `PolishConfig`'s `Debug`
  leaves the key out too. Saving writes a new file (0600 on Unix, or the old file's permissions)
  and swaps it in: `rename`, or `ReplaceFileW` on Windows, which keeps the access rights.
- **`api_key.rs`** — keeps the API key in the system's credential store (`Store`): the Credential
  Manager through `CredWriteW` and friends on Windows, the Keychain on macOS. A key found in the file
  at the start is stored, read back and compared before `config::clear_api_key` cuts it out of the
  file, which stays the same byte for byte otherwise; if any step fails, the file keeps the key and it
  is used from there. So a key in the file always replaces the stored one, which also covers going
  back to an older version and forward again. `settings::Form` saves a new key the same way, and puts
  the old one back if the file can't be saved. On macOS, `platform/security_tool.rs` goes through
  `/usr/bin/security` rather than the API: the Keychain gives an entry only to the program that made
  it, and as Dictum isn't signed with an Apple certificate, every update would count as another
  program and ask for the login password. The key is passed on its standard input, never as an
  argument. A Keychain that doesn't answer within 3 s counts as failed, together with the calls right
  after it, and the settings window reads the key off the main thread. If the store can't be read at
  the start, a message says so, and `Source` asks again on the threads that polish until there is an
  answer; meanwhile the plain text is inserted.
- **`signature.rs`** — checks an update against the public keys in `assets/update-keys.txt`: a
  minisign file (Ed25519 over the BLAKE2b hash of the zip) whose trusted comment, itself signed, must
  be exactly `dictum v<version> <file name>`. Any line in the list, even one that can't be read, makes
  signatures mandatory; CI applies the same rule to decide whether a release starts as a draft. See
  [SIGNING.md](SIGNING.md).
- **`update.rs`** — on-demand updates from GitHub Releases (`releases/latest`): this platform's
  asset is checked against GitHub's SHA-256 `digest` and its signature (a newer release without one
  isn't offered, if signatures are mandatory), unpacked in memory, written next to what it
  replaces as `*.dictum-new`, then swapped in by renaming with the old copy kept as
  `*.dictum-old` until the next start; any failed rename rolls the swap back. On Windows that is
  each file (allowed for the running exe and loaded DLLs), on macOS the whole `Dictum.app`
  (allowed while it runs). The dialog texts live here too; `platform/*/updates.rs` shows them,
  installs and restarts.
- **`platform/windows/`** — `WH_KEYBOARD_LL` hook (ignores our own injected input via a
  `dwExtraInfo` marker; injects an unassigned key so Win/Alt hotkeys don't open the Start menu)
  on a thread of its own with nothing but a message loop: Windows holds back every key press until
  the hook answers, and drops a slow hook without a word, so drawing or a menu on the main thread
  must not be in its way. It takes requests (reset, reinstall, quit) as thread messages. As hooks
  also get lost around sleep and the lock screen, `session.rs` has it renewed after a resume, an
  unlock or a reconnect: the new hook goes in before the old one comes out, and the state machine
  drops keys that are no longer down. It also has
  `SendInput` paste/typing, clipboard save/restore of every HGLOBAL format (8-bit text that
  Windows synthesises from Unicode text is left to Windows) plus
  `ExcludeClipboardContentFromMonitorProcessing` / `CanIncludeInClipboardHistory=0`. The text is
  offered with delayed rendering, so `WM_RENDERFORMAT` says when the target app read it. The
  background snapshot (`save_yielding`) closes the clipboard between formats: while it is open,
  a copy in another app fails, so that window is kept to one format, and a copy landing in a gap
  just makes the paste save afresh. Also a message-only window for cross-thread status updates
  and clipboard ownership, `tray-icon` menu, `PlaySound` cues synthesised at runtime, HKCU `Run`
  autostart, single-instance mutex, and the settings window: a modeless dialog built from an
  in-memory `DLGTEMPLATEEX` (dialog units, so it scales with DPI; Common Controls v6 via the
  manifest in `build.rs`). Device listing runs off the
  main thread. Saving writes only the changed fields with `toml_edit`, so comments survive, then
  restarts the app. Which fields it has and what they do come from `settings.rs`; the dialog only
  places them, through an exhaustive `match`, so a field it doesn't place fails to compile.
  The dictation indicator is a layered `WS_EX_NOACTIVATE | WS_EX_TRANSPARENT` topmost window on
  the monitor of the foreground window. The board posts it the phase and sets the shared
  `Caption`, and the controller feeds mic chunks into a shared level meter. A 30 fps timer runs
  only while it is visible. Frames are drawn in software by `indicator.rs`'s `Renderer`
  (platform independent, anti-aliased via signed distance fields, with the shadows inside the
  frame) and handed to `UpdateLayeredWindow`. A frame is the pill at the bottom centre with room
  above it for the caption (`indicator/caption.rs`): the text so far, wrapped with `fontdue` in
  the bundled Inter, its last two lines in a bubble of the pill's material, new or changed text
  fading in. The caption is drawn once per text and scale and then copied into each frame.
  Frames are a fixed size, mostly transparent, so the platforms never resize the window.
  `indicator::Timeline` (shared with macOS) decides what to draw when; the tray icons come from
  `icons.rs` (also built into `build.rs` for the app icon, so it and `ui.rs` use nothing else of
  the crate). `DICTUM_PREVIEW_DIR=… cargo test -p dictum write_previews -- --ignored` renders
  every indicator phase and tray icon to PNGs, with a contact sheet, plus captioned frames.

- **`platform/macos/`** — same surface as `platform/windows/`:
  - `tap.rs`: a `CGEventTap` (`kCGEventKeyDown/KeyUp/FlagsChanged`) on its own `CFRunLoop`
    thread feeds `hotkey::Machine`; Fn is `kCGEventFlagMaskSecondaryFn`, left/right modifiers
    come from the device-dependent flag bits. Our own events carry a marker in
    `kCGEventSourceUserData` and are ignored. A tap macOS disables for being slow is re-enabled.
    It waits until Accessibility (`AXIsProcessTrusted`, which sees changes without a restart) and
    Input Monitoring are granted, and the menu shows what is missing until then.
  - `input.rs`: Cmd+V and Unicode typing via `CGEventPost`, with explicit flags so held keys
    don't leak in; `wait_for_modifiers_released` uses `CGEventSourceKeyState` / `FlagsState`.
    `keys::is_down` falls back to the side-specific modifier flags, because the key state reads
    Fn and the right-hand Option and Cmd as up while they are held.
  - `clipboard.rs`: saves every `NSPasteboardItem` type, offers the text through an
    `NSPasteboardItemDataProvider` (so we know when the target app read it), marks it
    `org.nspasteboard.TransientType` / `AutoGeneratedType`, and restores unless the change count
    moved. Runs on the main thread, including the background snapshot (`snapshot`, kept there
    as the pasteboard's objects aren't `Send`; reading doesn't lock other apps out, unlike on
    Windows).
  - `mod.rs`: `NSApplication` (accessory: no Dock icon) with `tray-icon`, cross-thread calls
    through the main dispatch queue, `NSSound` cues, `flock` single instance, a hidden Edit menu
    so text fields get Cmd+C/V/X/A/Z, and a LaunchAgent (`autostart.rs`) for Start at login.
  - `indicator.rs`: a borderless, non-activating, click-through `NSPanel` at the bottom of the
    main screen showing frames from `indicator.rs` as a `CGImage`, redrawn on a dispatch timer.
  - `settings.rs`: lays the shared form out in two columns (sections with multi-line text on the
    right), so new fields need no changes here.

  Permissions are tied to the signature, so `scripts/macos-bundle.sh` signs with one stable
  self-signed identity ("Dictum Signing"); CI signs releases with the same one.

## CI (`.github/workflows/ci.yml`)

| Job | What it proves |
| --- | --- |
| Decide what to run | The tag matches `Cargo.toml`. On a push to `main`, whether a pull request already passed with exactly these files (same Git tree, workflow included): then the three platform jobs are skipped. |
| Format + clippy | For all three targets, from Linux. |
| Model downloads resolve | Every model file can be downloaded: its URLs answer with the expected size (and Hugging Face's with the expected hash for the big files). A dead URL is a warning while the file's other one works, else a failure. The other jobs have the model cached, so they wouldn't notice. |
| Dependency audit | `cargo deny check advisories`; exceptions, with reasons, go in `deny.toml`. |
| Windows, macOS, Linux | Tests with the real model, and the packages. The latency test, which takes minutes, runs on Linux only. |
| All checks passed | All of the above: the one check to require. |
| Sign the macOS app, Publish release | Tags only. The signing job alone gets the key, and it runs no project code: it signs the app the macOS job built and tested. |

Actions are pinned to commits and every job's token has only the rights it needs. A weekly run on
`main` finds dead links and new advisories, and keeps the caches pull requests start from.
