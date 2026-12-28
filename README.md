# Dictum

Hold a hotkey, speak, release — the text appears wherever your cursor is.

Dictum is a fast, private take on [Wispr Flow](https://wisprflow.ai/) with nothing extra: no
window, no account, no cloud, no transcript history. It runs on Windows and on Apple Silicon Macs.
An optional second hotkey has Claude polish what you said into a clean prompt; only that one
sends anything off the machine.
Speech recognition runs entirely on your machine with NVIDIA's **Parakeet TDT 0.6B v3** (25
languages, including English and Bulgarian, with punctuation and capitalisation).

## Installing

### Windows

Download `dictum-windows-x64.zip` from the
[latest release](https://github.com/HayGrouve/dictum/releases/latest), unzip it anywhere and
run `dictum.exe`. The zip contains the exe plus the DLLs it needs (MSVC
runtime, DirectML); nothing has to be installed.

> **Smart App Control / SmartScreen:** builds are not code-signed yet. If Smart App Control is
> on, Windows blocks unsigned apps outright; it can only be allowed by turning Smart App Control
> off (Windows Security → App & browser control) or by signing the binary (e.g. Azure Trusted
> Signing).

Dictum cannot type into apps running as administrator unless it runs as administrator too
(a Windows security boundary).

### macOS (Apple Silicon)

1. Download `dictum-macos-arm64.zip` from the
   [latest release](https://github.com/HayGrouve/dictum/releases/latest), unzip it and drag
   **Dictum.app** into **Applications**.
2. Open it. Dictum is not notarized by Apple, so macOS blocks it the first time: in System
   Settings → Privacy & Security, click **Open Anyway** next to the note about Dictum.
3. Allow **Microphone**, **Accessibility** and **Input Monitoring** for Dictum, all in System
   Settings → Privacy & Security. On macOS 27, Accessibility is called **Device Control and Data
   Access**. Until both keyboard permissions are on, the menu bar icon stays red and its menu says
   what is missing.
4. In System Settings → Keyboard, set **Press 🌐 key to** to **Do Nothing**, so releasing Fn
   doesn't open the emoji picker or Apple's dictation. Or pick another hotkey in *Settings…*.

While a password field or Terminal's *Secure Keyboard Entry* is active, macOS hides keystrokes
from every app, so the hotkey doesn't work there.

### First start

On first launch Dictum downloads the speech model (~725 MB, checksum-verified, resumable) to
`%LOCALAPPDATA%\Dictum\models` on Windows or `~/Library/Application Support/Dictum/models` on
macOS. It comes from Hugging Face or, if that fails, from a copy in
[this repository's releases](https://github.com/HayGrouve/dictum/releases/tag/models-parakeet-tdt-0.6b-v3).
A message on screen and the icon show progress, and then that Dictum is ready. If the
download fails, the message says why (no connection, say, or a full disk); it is tried again and
continues where it stopped.

## Using it

| Do this | To |
| --- | --- |
| Hold the hotkey, speak, release | Dictate into the focused app |
| While holding, tap **Space** | Switch to hands-free; press the hotkey again to finish |
| **Esc** while recording, or until the text is in | Discard the dictation |
| Icon menu → **Copy last dictation** | Get the last text back, for example if it couldn't be inserted |

The hotkey is **Ctrl+Win** on Windows and **Fn** (🌐) on macOS; *Settings…* changes it.
An optional second hotkey dictates polished prompts (see below). Esc goes to your app as usual
whenever there is no dictation to discard.

## What you see

While you dictate, a small bar at the bottom of the screen shows that Dictum is listening, with
live levels from your microphone. In hands-free mode its red dot becomes a stop square, and it
turns amber if transcription takes a moment. With the polish hotkey it is violet instead, with a
sparkle (or a violet stop square), and stays violet, the sparkle twinkling, while Claude
rewrites the text; if polishing isn't set up (no API key), it stays red, as the plain text is
what gets inserted. It never takes focus and clicks pass through it. Turn it off with
`indicator = false` or in *Settings…*.

Above the bar, a caption shows the words recognised so far, updated each time you pause briefly
(new words fade in; earlier ones can still change as more context comes in). It shows the last
two lines and stays until the text is in. The text itself still goes into the app only when you
finish, so nothing in the app changes under you. Turn the caption off with
`live_preview = false`.

Short messages appear in the same place when there is something to know: the progress of the first
download and "Ready. Hold Ctrl+Win and speak." after it, that the model is still loading if you
press the hotkey too early, no sound from the microphone (muted or unplugged), and text that could
not be inserted, with where to find it. They never take focus either. They also show with
`indicator = false`, which only turns off what you see during a normal dictation: without them, a
first start or a lost text would look like Dictum doing nothing.

If the microphone stops working while you speak, what you said until then is still inserted. With a
chosen `microphone` that is unplugged or doesn't open, Dictum uses the system default, and goes back
to yours later. One that opens but sends nothing at all, not even silence, only shows when you
dictate: that dictation is lost, with a message, and the next one uses the system default (if you
held the hotkey for less than a second, only after two in a row). Dictum tries yours again after a
minute, then ever more rarely.

An icon in the tray (Windows) or menu bar (macOS) shows the state (grey = ready, red =
listening, violet with a white sparkle = listening for a polished prompt, amber = transcribing,
amber with a violet sparkle = finishing a polished prompt, blue = loading, dark red with "!" =
something is wrong; the tooltip says what) and its menu has *Copy last dictation*, *Settings…*,
*Open log*, *Start with Windows* / *Start at login*, *Check for updates*, *Restart* and *Quit*.
Short sounds mark start/stop (can be turned off).

## Polished prompts (optional)

A second hotkey sends what you said to Claude, which rewrites it into the prompt you meant to
type: self-corrections applied ("make it blue, actually scratch that, green" → "Make it green."),
sentences repaired, misheard technical terms fixed, spoken paths and symbols written out ("app
slash page dot tsx" → `app/page.tsx`), and longer requests structured as a goal plus bullet points
(numbered when you count them off) with code names in backticks. It is tuned for prompts to AI
coding assistants, in English or another language such as Bulgarian, with English technical terms
kept in English. The normal hotkey stays exactly as it is, so you can switch between the two.

It is off until you set it up in *Settings…* → *Polished prompts*: pick a hotkey ("Off" turns
it off again) and paste your API key from console.anthropic.com. The key field then shows only
the last 4 characters of the key; clear it to remove the key. The key is kept in Windows Credential
Manager or the macOS Keychain. The other settings, and a few more, are in `config.toml`:

```toml
[polish]
hotkey = "right_option"        # or "fn+shift", "right_cmd", "right_ctrl", …
api_key = ""                   # better in Settings…; a key put here is moved at the next start
model = "claude-haiku-5-5"
timeout_ms = 4000              # after this, the plain text is inserted instead
instructions = "We use Next.js App Router, Tailwind and Convex."   # optional
```

Instead, you can set the environment variable `ANTHROPIC_API_KEY`; it counts when no key is saved.

Rewrites start while you are still talking: at every pause the text so far is sent, so when you
release the key the result is often on its way already. The indicator is violet for a polished
prompt (a sparkle instead of the red dot) and stays violet until the text arrives. If it fails
or takes longer than `timeout_ms`, the plain text is inserted with an error sound. Your
`vocabulary` is passed along so its spellings survive. If you switch to another window before the
polished text arrives, it is not typed there: a message says so, and *Copy last dictation* has the
text. (Another tab or field in the same window isn't noticed.)

One of the two hotkeys can contain the other:

- `fn+shift` to polish, with `fn` as the normal one, works if you press the extra key within 300 ms.
- `ctrl+win` to polish, with `ctrl+shift+win` as the normal one, works in any order: once Shift
  joins, it is a normal dictation, and what you say is not sent, whatever other key you touched
  meanwhile. If you add Shift only after you have
  spoken and paused, the text up to that pause may already have been sent; its rewrite is dropped.

With `ctrl` as the normal one and `right_ctrl` to polish, the right Ctrl polishes and the left one
doesn't: a press means the more specific hotkey. Only the same hotkey twice (`ctrl+win` and
`win+ctrl`) doesn't work: polishing stays off then.

If polishing fails, the log (*Open log*) says why. Common causes: the key's ID (`apikey_…`)
pasted instead of the key, a key that isn't scoped to a workspace (create it inside one), or no
API credits on the account (API usage is billed separately from a Claude subscription).

## Settings

*Settings…* opens a window with the settings you're likely to change: hotkey, microphone, the
on-screen indicator, sounds, starting with the computer, how text is inserted, filler-word and
stutter removal, voice commands, trailing space, the hotkey and API key for polished prompts,
vocabulary and replacements, plus a reminder of the controls above. *Save* writes them to the config
file and restarts Dictum to apply them.

Everything is stored in `config.toml` (`%APPDATA%\Dictum` on Windows,
`~/Library/Application Support/Dictum` on macOS), created on first run with every option
documented (the settings window keeps your comments and formatting). Highlights:

- `hotkey` — e.g. `"ctrl+win"` (Windows default), `"fn"` (macOS default), `"right_ctrl"`,
  `"right_alt"` / `"right_option"`, `"right_cmd"`, `"f13"`. Refused, with the reason: keys the
  system never passes on (`fn` on Windows), a plain letter or anything else that would go off while
  you type, and a hotkey with the hands-free or cancel key in it. The order of the keys doesn't
  matter. A file that already has one
  doesn't stop Dictum: a hotkey that works badly stays in use (*Settings…* says what is wrong with
  it), and one that can't work is replaced by the default, with a message on screen
- `copy_last_hotkey` — copies the last dictation, like the menu does, e.g. `"ctrl+alt+c"`; off (empty)
  by default
- `insert_method` — `"paste"` (default; restores your clipboard afterwards and keeps dictated
  text out of clipboard history) or `"type"` (never touches the clipboard)
- `remove_fillers` ("um", "uh", „ъм“, „ъъ“, „ммм“; never words like „ами“ or „значи“),
  `voice_commands` ("new line" / "new paragraph", „нов ред“ / „нов абзац“; off by default), `trailing_space`
- `remove_stutters` — "I I I want to" → "I want to", "w- want" → "want"; words people double on
  purpose ("had had", "very very") are kept
- `hands_free_key`, `cancel_key` — `"space"` and `"escape"` by default
- `vocabulary` — terms speech recognition tends to get wrong, written the way you want them, e.g.
  `["Claude Code", "Vercel", "shadcn", "TanStack", "Convex", "pnpm"]`. Recognition favours them
  when the audio is ambiguous (inside the decoder, not by guessing afterwards), and near misses
  are corrected: "Shadn" → shadcn, "turbo repo" → Turborepo, "next.js" → Next.js. A long list
  doesn't change ordinary speech; see [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- `[replacements]` — a personal dictionary for anything `vocabulary` doesn't catch, e.g.
  `"versal" = "Vercel"`
- `device = "gpu"` — *experimental*: DirectML (any DX12 GPU) on Windows, CoreML on macOS, for the
  acoustic model. CPU is the default and already far faster than real time; the GPU path is
  untested on real hardware
- `microphone` — part of a device name; empty follows the system default device

After editing the file by hand, use *Restart* in the menu.

## Performance

Measured by `cargo test --release -p dictum-engine --test accuracy` (same results in CI on
Windows, macOS and Linux) and `--test latency` (release → text ready, replayed on a virtual
clock with real transcription times):

| | |
| --- | --- |
| Accuracy (LibriSpeech dev-clean sample + JFK) | **2.5 % WER** |
| Speed (4 vCPU slice of a Ryzen 5 5600G, WSL) | **~19× faster than real time** on CPU (11 s of speech → 0.57 s) |
| Speed (GitHub's Windows runner, only 2 vCPUs) | ~6× faster than real time (11 s → 1.9 s) |
| Text ready after you release the key (median of 13 dictations) | **≈ 0 ms** if you let go ≥ 1 s after the last word; **≈ 0.15–0.3 s** if you let go 250–400 ms after it (≈ 0.3–0.4 s without early speculation; letting go sooner gains little); slowest ~0.6–0.9 s; slower machines take longer |
| 150 s continuous dictation | split at pauses and transcribed while you talk; ≈ 0 ms left at release, 2.5 % WER |

Inference speed scales with physical cores (ONNX Runtime uses one thread per core by default;
override with `threads`). Speculation makes it matter less for typical dictation: most of the
work is done while you talk, leaving ≈ 0.15–0.3 s if you let go a quarter of a second after
the last word, and none if you wait a second.

How: the model stays loaded and warmed up; the microphone stream stays open but paused (so
starting costs milliseconds and Windows doesn't show the mic as in use); Silero VAD trims silence
and finds pauses; each pause (from ~150–250 ms after the last word) triggers a speculative
transcription whose result is reused if you release without saying more, and cancelled
mid-inference if you keep talking (in a long stretch of speech, a short pause counts only once a
quarter more has been said since the last one, so the extra work stays bounded). If you say more
after a pause of a second or more, only that last part is left to transcribe at release (if it
is at most half of the speech). See
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Privacy

Audio never leaves the machine and is never written to disk. Dictated text is never logged or
saved either: only the last dictation is kept, in memory, for *Copy last dictation*, until the next
one replaces it or Dictum quits.
The one exception is the optional polish hotkey: its dictations' text (never audio) is sent to
Anthropic's API, along with your `vocabulary` and `instructions`. To save time, a polished
dictation also connects to the API shortly after it starts (an empty request with just your key). Without
`[polish]` set up, nothing is sent anywhere.
When pasting, your previous clipboard contents (all formats) are put back and the dictated text
stays out of clipboard history: Windows is told to exclude it from clipboard history and cloud
clipboard, and on macOS it is marked transient so clipboard managers skip it. *Copy last
dictation* leaves the text on your clipboard, with the same marks. To paste faster,
Dictum copies your clipboard into memory shortly after you start talking; that copy never leaves
the app or touches disk, and is dropped once the paste is done or the dictation is cancelled.

The API key is kept in Windows Credential Manager (as "Dictum: Anthropic API key") or the macOS
Keychain, and never logged. Other programs you run can ask the system for it, too. It stays on the
computer it was entered on: if you sync `config.toml` or have a roaming profile, enter the key once on
each computer. A key in `config.toml` is moved at the next start: Dictum stores it, reads it back, and
only then takes it out of the file. If the system doesn't take it (a locked Keychain, say), the key
stays in the file and is used from there, and a message says so. Dictum 0.10 and older only look in the
file: after going back to one, enter the key again.

If `config.toml` has an error, the message gives the line and setting, never the contents. On macOS a
new file is readable only by you, and saving keeps whatever permissions the file has.

## Updating

*Check for updates* in the menu asks GitHub for the latest release; Dictum never checks on its
own. If there is a newer version it shows the release notes and asks first. The zip is verified
against the SHA-256 checksum GitHub publishes and, once signing is set up
([docs/SIGNING.md](docs/SIGNING.md)), against the author's signature; without a valid one it is
refused. Then the new version is swapped in next to the old one
(rolled back if anything fails) and Dictum restarts. On Windows that replaces the exe and its
DLLs; on macOS the whole Dictum.app. Settings, vocabulary and the speech model live elsewhere and
are kept. Every macOS release is signed with the same key, so the permissions you granted stay.

## Releasing

1. Bump `version` in the root `Cargo.toml` (e.g. `0.5.0`) in a PR and merge it.
2. Tag the merge commit: `git tag v0.5.0 && git push origin v0.5.0`.
3. CI builds and tests everything, refuses to publish if the tag doesn't match `Cargo.toml`,
   signs the macOS app and creates the GitHub release with `dictum-windows-x64.zip`,
   `dictum-macos-arm64.zip` and generated notes. *Check for updates* sees it from then on.
4. Once `crates/dictum/assets/update-keys.txt` lists a key, that release is a draft that nobody sees:
   sign and publish it with `scripts/release-signing.sh`, on your own computer
   ([docs/SIGNING.md](docs/SIGNING.md)).

The macOS app is signed with the self-signed identity "Dictum Signing", from the
`MACOS_SIGNING_P12` and `MACOS_SIGNING_PASSWORD` secrets (`scripts/macos-signing-cert.sh
--github` created them). Only the job *Sign the macOS app* reads them, only for a tag, in the
environment `release`; other CI builds are signed ad hoc. macOS ties permissions to that identity,
so keep it: a new one makes everyone grant the permissions again. Tag builds fail without it.

*All checks passed* is the check to require before merging. A push to `main` skips the platform
tests if the pull request already ran them on exactly the same files; a tag never skips anything.

## Building

Rust 1.92+.

```sh
cargo build --release -p dictum          # Windows: target/release/dictum.exe
scripts/macos-bundle.sh --install        # macOS: target/release/Dictum.app, copied to /Applications
cargo test --workspace                   # unit tests (any OS)
DICTUM_MODEL_DIR=~/.cache/dictum cargo test --release -p dictum-engine -- --nocapture
                                         # accuracy/latency on real speech (downloads the model)
cargo run --release -p dictum-engine --example transcribe -- <model-dir> file.wav
ANTHROPIC_API_KEY=sk-ant-… cargo test -p dictum live_rewrites -- --ignored --nocapture
                                         # sample dictations through the polish rewrite
```

On macOS, `scripts/macos-bundle.sh` signs with "Dictum Signing" when it is in your keychain, so
your builds keep their permissions across rebuilds; without it they are signed ad hoc and need
the permissions granted again after each build. `scripts/macos-signing-cert.sh` creates a new
identity, which only makes sense for a fork with its own releases.

The engine and all logic (hotkey state machine, pipeline, text clean-up, the settings form) are
platform independent and tested on Linux, macOS and Windows in CI. The Windows-specific layer
(keyboard hook, paste/typing into a real edit control, clipboard restore, the settings dialog) is
tested on the Windows runner. See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for how the macOS
layer is built.

## Credits

See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) — Parakeet (CC BY 4.0), Silero VAD (MIT),
ONNX Runtime (MIT).

## License

Dictum is [MIT](LICENSE) licensed. Bundled and downloaded third-party components keep their own
licenses (see above).
