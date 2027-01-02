# lightbox

English | [简体中文](README.zh-CN.md)

A terminal pane for reviewing what coding agents make: images, GIFs, comparisons, galleries, audio and video. It works with Claude Code, Codex and pi, in your terminal, with no browser and no server.

```
┌─ claude / codex ───────────────┬─ lightbox ───────────────────────┐
│ > fix the navbar alignment     │ compare  navbar fix      ● live  │
│ ● Edited Nav.tsx               │ Δ 3.2% px in 160×90 at 400,60    │
│ ● Here's the result:           │   before  │  after               │
│   ```review                    │  ▄▄▀▀▄▄▄  │  ▄▄▄▄▄▄▄             │
│   compare: a.png | b.png       │                                  │
│   ```                          │ m mode  1-4 side/swipe/blink/diff│
└────────────────────────────────┴──────────────────────────────────┘
```

- **Agents write markdown.** A hook picks it up when the turn ends; the agent runs no commands.
- **Review, not just display.** Swipe and pixel-diff comparisons, waveforms, a video filmstrip. Approve, reject or comment, and the agent gets your feedback on its next turn.
- **Speech.** `<speak>…</speak>` is read aloud through any OpenAI-compatible speech endpoint.
- **Your own tags.** Map a tag like `<imagine>…</imagine>` to any script; media it produces shows up in the pane.
- **Native graphics.** Kitty, iTerm2 and Sixel, or Unicode half-blocks elsewhere. Linux, macOS, Windows and WSL.

## Quick start

```sh
curl -sSL https://raw.githubusercontent.com/OAISP/lightbox/main/install.sh | sh   # then offers to run setup
lightbox setup     # connects Claude Code, Codex and pi
lightbox doctor    # checks agents, media tools and terminal
```

Start a new agent session and ask it to show you something.

- **Windows:** download `lightbox_windows_amd64.zip` from [Releases](https://github.com/OAISP/lightbox/releases).
- **From source:** `cargo install --git https://github.com/OAISP/lightbox` (Rust 1.90+).
- **ffmpeg** on `PATH` is needed for video and for audio formats such as Opus.

## Showing media

In a reply, one file is a markdown image, and its title becomes the note:

```markdown
![Login screen](shots/login.png "Button now lines up with the input")
```

A `review` block holds several files as a set. Each line is one item, and indented lines become its note:

````markdown
```review
compare: before.png | after.png "Navbar fix"
  Logo centred; check the right edge at 768px.
audio: out/voice.wav
video: demo.mp4 @ 0:04
gallery: icons/*.png
```
````

- **Kinds:** `image`, `audio`, `video`, `compare` and `gallery`. Without a prefix, the kind comes from the file extension.
- **Videos** also work in `compare`, where both play in step, and in `gallery`.
- **Paths** resolve against the agent's current directory, then the folders above it up to the project's.
- **Skipped:** missing files, and anything inside other code blocks or inline code.

From a shell or a script:

```sh
lightbox show shot.png voice.wav --note "What to notice"
lightbox compare before.png after.png
lightbox parse < reply.md
```

## The pane

The pane splits the agent's own terminal pane, even after you switch tabs:

| Terminal | Opens |
|---|---|
| tmux, WezTerm, iTerm2, kitty (remote control on) | when media arrives |
| Windows Terminal with WSL | when media arrives and the agent's tab is in front; otherwise once you go back to it |
| Windows Terminal without WSL, zellij | after a project's first media, with your next prompt, or for Codex as its turn ends (they can only split the focused tab; `LIGHTBOX_AUTOSPLIT=always` doesn't wait) |
| anything else | run `lightbox pane` in a second tab |

- **One pane per project** (the enclosing git repo); `lightbox pane --all` shows every project.
- **Closing:** a pane closes when its agent's session ends. `q` closes it until new media opens it again as above, and `lightbox open` brings it back at once.

| Keys | |
|---|---|
| everywhere | `n`/`p` next/previous · `a`/`x`/`c` approve/reject/comment · `tab` list · `G` newest · `o` open externally · `y` copy path · `?` help · `q` quit |
| image, GIF | `space` play/pause · `←` `→` frames |
| compare | `1`–`4` side-by-side/swipe/blink/diff · `m` next mode · `←` `→` move the swipe |
| compare videos | `1`–`4` side-by-side/before/after/diff · `m` next mode · otherwise as video |
| gallery | arrows select · `enter` full size, where videos play |
| audio, video | `space` play/pause · `←` `→` seek · `[` `]` filmstrip (video) |

**Feedback:** Claude Code and pi add your approvals, rejections and comments to the agent's next turn. Codex agents read them with `lightbox feedback`.

## Speech

Add a `[tts]` section to `~/.config/lightbox/config.toml` (`%APPDATA%\lightbox\config.toml` on Windows). Any server that implements OpenAI's `/v1/audio/speech` works, hosted or local:

```toml
[tts]
endpoint = "http://localhost:8880/v1"
model = "kokoro"
voice = "af_heart"
```

Then run `lightbox setup` again so agents learn `<speak>…</speak>`.

- **Playback:** speech plays in the background after the turn. A newer reply cuts off the previous one, and `lightbox speak --stop` silences it.
- **Testing:** `lightbox speak "hello"` checks your setup.
- **More settings:** see [config.toml](#configtoml) for keys, voices and Bluetooth warm-up.

## Reply tags

Map a tag name to a program:

```toml
[tags.imagine]
run = ["/home/me/bin/gen-image"]
description = "Illustrate an idea for the user: a text prompt becomes an image in the review pane"
```

After the turn, each `<imagine size="1024x768">a cat reviewing a pull request</imagine>` in the reply runs the program in the background:

| | |
|---|---|
| stdin | the tag's text |
| environment | `LIGHTBOX_ATTR_<NAME>` for each attribute (`LIGHTBOX_ATTR_SIZE`), `LIGHTBOX_TAG`, `LIGHTBOX_PROJECT`, and `LIGHTBOX_OUT`, a fresh output folder kept for a week |
| working directory | the project |
| stdout | each line that is a path to a media file shows in the pane, noted with the tag's text |
| failure | a non-zero exit, a timeout or skipped calls show in `lightbox doctor` |

A complete tag script:

```sh
#!/bin/sh
curl -sf --data-binary @- https://images.internal/generate -o "$LIGHTBOX_OUT/out.png" &&
  echo "$LIGHTBOX_OUT/out.png"
```

- **Running:** tags run in parallel with each other and with speech, never through a shell.
- **Agent instructions:** run `lightbox setup` after adding a tag; it writes each `description` into the agents' instructions.
- **Safety:** a tag runs with no permission prompt, so use programs whose worst case on unexpected input is harmless, such as showing, notifying or generating. Don't use programs that change state.

## Reference

### Commands

| Command | |
|---|---|
| `setup [--uninstall\|--print]` | connect agents; re-running changes nothing, and originals are kept as `*.lightbox-backup` |
| `doctor` | check agents, ffmpeg, audio, speech, tags, terminal and the pane |
| `show`, `image`, `audio`, `video`, `compare`, `gallery` | queue files; `--note`, `--title`, `--at 1:23` |
| `parse [file]` | queue media and run the tags found in a reply (stdin by default) |
| `pane [--all]`, `open` | run the pane yourself, or open it beside this terminal |
| `feedback` | print review feedback the agent hasn't seen |
| `speak [text] [--voice v] [--stop]` | say text, or stop speaking |
| `clear` | empty the queue |

### What setup changes

| Agent | Files |
|---|---|
| Claude Code | `Stop` and `UserPromptSubmit` hooks in `settings.json`, and a marked section in `CLAUDE.md` |
| Codex | `notify` in `config.toml` (left alone if another program owns it), and a marked section in `AGENTS.md` |
| pi | [`extensions/lightbox.ts`](integrations/pi/lightbox.ts), and a marked section in `AGENTS.md` |

### config.toml

Keys go under their section header, as in the examples above.

| `[tts]` | Default | |
|---|---|---|
| `endpoint`, `model`, `voice` | required | the server URL (`…/v1` or the full `…/audio/speech`), the model and the voice |
| `api_key` / `api_key_env` | `$OPENAI_API_KEY` | the key; local servers usually need none (if you put it in the file, `chmod 600` it) |
| `instructions`, `speed` | — | a style prompt (for models that take one), and speed from 0.25 to 4 |
| `response_format` | `"wav"` | `"pcm"` for servers that only send raw 24 kHz PCM |
| `warm_up` | `1.5` | seconds of silence before speech, so Bluetooth earbuds are awake; `0` when wired |

| `[tags.<name>]` | Default | |
|---|---|---|
| `run`, `description` | required | the program and arguments, and when agents should use the tag |
| `timeout`, `max_per_reply` | `120`, `3` | seconds before the program is killed, and calls per reply |

### Environment

| Variable | |
|---|---|
| `LIGHTBOX_PROTOCOL` | force `kitty`, `iterm2`, `sixel` or `halfblocks` |
| `LIGHTBOX_AUTOSPLIT` | `0`: never split, run `lightbox pane` yourself; `always`: in zellij, and Windows Terminal without WSL, split as soon as media arrives, in whichever tab is focused |
| `LIGHTBOX_TTS=off` | mute speech |
| `LIGHTBOX_CONFIG` | the config file path |
| `LIGHTBOX_HOME` | the state directory (default `$XDG_STATE_HOME/lightbox`, `~/Library/Application Support/lightbox` on macOS, `%LOCALAPPDATA%\lightbox` on Windows) |

## How it works

1. **Hook:** when a turn ends, the agent's hook (Claude Code `Stop`, Codex `notify`, the pi extension) hands the reply to `lightbox hook`.
2. **Queue:** media goes into a per-project queue under `LIGHTBOX_HOME`, and lightbox opens the pane if needed. Speech and tags run in a detached process, so the agent never waits.
3. **Pane:** the pane follows the queue. Your feedback is stored per project, and the `UserPromptSubmit` hook (or pi's equivalent) adds it to the next turn.

Audio is decoded in pure Rust. Linux pipes it to `pw-play`, `paplay`, `aplay` or `ffplay` (no ALSA headers, and WSLg works); macOS and Windows use rodio. Over SSH, graphics work, but audio plays on the remote machine.

## Development

```sh
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
```

Release: push a `v*` tag. CI builds static Linux (musl), macOS and Windows binaries with checksums.

## License

[MIT](LICENSE)
