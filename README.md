# lightbox

A native terminal pane for reviewing what coding agents produce: images, animated GIFs, before/after comparisons, galleries, audio and video. Works with Claude Code, Codex, pi and anything that can run a command, in any terminal, with no browser and no server.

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

- **Zero effort for the agent.** It writes ordinary markdown in its reply; a hook picks it up when the turn ends.
- **Real review, not just display.** Swipe and pixel-diff comparisons, audio waveforms with playback, a video filmstrip, notes on every item, and sets you can step through. Approve, reject or comment, and the agent gets your feedback on its next turn.
- **Your own reply tags.** Map a tag like `<imagine>…</imagine>` to any script; what it produces shows up in the pane.
- **Agents can talk.** Text in `<speak>…</speak>` is read aloud through any OpenAI-compatible speech endpoint.
- **Native everywhere.** Kitty, iTerm2 and Sixel graphics, with Unicode half-blocks wherever those aren't supported. Linux, macOS, Windows and WSL.

## Install

```sh
curl -sSL https://raw.githubusercontent.com/OAISP/lightbox/main/install.sh | sh
```

The installer downloads the release binary for your platform (Linux or macOS, x86-64 or ARM64), verifies its checksum, and installs it to `/usr/local/bin` or `~/.local/bin` without using sudo. On Windows, download `lightbox_windows_amd64.zip` from [Releases](https://github.com/OAISP/lightbox/releases). To build from source, run `cargo install --git https://github.com/OAISP/lightbox` (Rust 1.90+).

Video, and audio formats that the built-in decoder doesn't read (such as Opus), need `ffmpeg` on `PATH`.

## Setup

```sh
lightbox setup
```

Setup finds Claude Code, Codex and pi, shows what it will change, and asks first:

| Agent | What setup adds |
|---|---|
| Claude Code | `Stop` and `UserPromptSubmit` hooks in `settings.json`; instructions in `CLAUDE.md` |
| Codex | `notify` in `config.toml` (left alone if another program already uses it; Codex allows one); instructions in `AGENTS.md` |
| pi | the [lightbox extension](integrations/pi/lightbox.ts) in `extensions/`; instructions in `AGENTS.md` |

Re-running changes nothing. Originals are kept as `*.lightbox-backup`. `lightbox setup --uninstall` removes everything setup added, and `lightbox setup --print` shows the manual steps instead. `lightbox doctor` checks the setup, ffmpeg, audio playback and terminal support.

## Usage

### In replies

One file is a markdown image; the optional title is the note:

```markdown
![Login screen](shots/login.png "Button is now aligned with the input")
```

Several files go in a `review` block. Each line is one item, and indented lines below it become its note:

````markdown
```review
compare: shots/before.png | shots/after.png "Navbar fix"
  Logo is centred now; check the right edge at 768px.
audio: out/tts.wav
  Warmer voice, about 10% slower.
video: demo.mp4 @ 0:04
gallery: icons/*.png
```
````

Kinds are `image`, `audio`, `video`, `compare` and `gallery`. Without a prefix, the kind comes from the file extension. Paths resolve against the session's working directory, and files that don't exist are skipped. In a terminal without lightbox, the block reads as plain text.

### From the shell

```sh
lightbox show shot.png voice.wav demo.mp4 --note "What to notice"
lightbox compare before.png after.png
lightbox audio out.wav --at 0:04
lightbox gallery 'shots/*.png'
lightbox parse < reply.md
lightbox speak "Build is green"
```

Items queued together form a **set**. The pane opens a set at its first item, and `n`/`p` step through it.

### Feedback

In the pane, `a` approves an item, `x` rejects it and `c` adds a comment. Claude Code and pi add your feedback to the agent's next turn automatically. Codex agents read it with `lightbox feedback`.

### Speech

Agents can say things aloud: text in a reply's `<speak>…</speak>` (optionally `<speak voice="name">`) is read out when the turn ends. Speech uses any server that implements OpenAI's `/v1/audio/speech`, hosted or local (such as Kokoro-FastAPI). Configure it in `~/.config/lightbox/config.toml` (`%APPDATA%\lightbox\config.toml` on Windows):

```toml
[tts]
endpoint = "http://localhost:8880/v1"
model = "kokoro"
voice = "af_heart"
# api_key = "…"                    # or read from api_key_env, default OPENAI_API_KEY
# instructions = "Calm and brief"  # for models that take a style prompt
# speed = 1.0
# response_format = "pcm"          # for servers that only send raw 24 kHz PCM; default "wav"
# warm_up = 1.5                    # seconds of silence first, so Bluetooth earbuds are awake; 0 when wired
```

Then run `lightbox setup` again so agents learn the tag; setup only teaches it once speech is configured. Speech plays in the background, without the pane. A new reply cuts off the previous one, `lightbox speak --stop` silences it, and `lightbox doctor` shows the last background error.

### Reply tags

Define your own tags and the program each one runs, in the same `config.toml`:

```toml
[tags.imagine]
run = ["/home/me/bin/gen-image"]   # program and arguments, never run through a shell
description = "Illustrate an idea for the user: a text prompt becomes an image in the review pane"
timeout = 180                       # seconds, default 120
max_per_reply = 2                   # default 3
```

When the agent's turn ends, each `<imagine size="1024x768">a cat reviewing a pull request</imagine>` in its reply (outside code) runs the program in the background, in the project folder:

- the tag's text arrives on **stdin**; attributes arrive as `LIGHTBOX_ATTR_<NAME>` (`LIGHTBOX_ATTR_SIZE=1024x768`), along with `LIGHTBOX_TAG`, `LIGHTBOX_PROJECT` and `LIGHTBOX_OUT`, a fresh folder for output files (kept for a week);
- every line it prints that is a path to an image, GIF, audio or video file shows up in the pane, with the tag's text as the note;
- tags run in parallel with each other and with speech; failures, timeouts and skipped calls show in `lightbox doctor`.

Run `lightbox setup` after adding tags: it writes each `description` into the agents' instructions. A tag is triggered by the agent's reply, with no permission prompt, so point tags at programs whose worst case on unexpected input is harmless (showing, notifying, generating), not at ones that change things.

## The pane

The pane opens by splitting the agent's own terminal pane, even if you have switched to another tab:

| Terminal | When the pane opens |
|---|---|
| tmux, WezTerm, iTerm2, kitty (remote control on) | When media arrives, beside the agent |
| Windows Terminal, zellij | These can only split the focused tab, so after a project's first media the pane opens when you next submit a prompt (Claude Code, pi) |
| Anything else | Run `lightbox pane` in a second tab |

Each project gets its own pane: a project is the enclosing git repository, so concurrent agent sessions don't mix their media. `lightbox pane --all` shows every project. A pane closes when its agent's terminal session ends. `q` closes it until new media arrives, and `lightbox open` reopens it.

| View | Keys |
|---|---|
| Image / GIF | `space` play/pause, `←` `→` step frames |
| Compare | `1` side-by-side, `2` swipe (`←` `→` move the split), `3` blink (`space` flips), `4` pixel diff, `m` next mode |
| Gallery | arrows select, `enter` full size |
| Audio | `space` play/pause, `←` `→` seek, `0` restart |
| Video | `space` play/pause, `←` `→` seek, `[` `]` filmstrip frames |

Everywhere: `n`/`p` next/previous, `a`/`x`/`c` approve/reject/comment, `tab` list of all items, `G` newest set, `o` open in the system viewer, `y` copy path, `?` help, `q` quit. `Esc` only backs out of the list, help or a gallery's full view; it never closes the pane.

## Configuration

| Variable | Effect |
|---|---|
| `LIGHTBOX_PROTOCOL` | Force `kitty`, `iterm2`, `sixel` or `halfblocks` instead of querying the terminal |
| `LIGHTBOX_AUTOSPLIT=0` | Never split the terminal; run `lightbox pane` yourself |
| `LIGHTBOX_TTS=off` | Don't speak |
| `LIGHTBOX_CONFIG` | Config file path instead of the default above |
| `LIGHTBOX_HOME` | State directory (default: `$XDG_STATE_HOME/lightbox`, `~/Library/Application Support/lightbox`, `%LOCALAPPDATA%\lightbox`) |

## Notes

- **Audio** is decoded in pure Rust. macOS and Windows play it through rodio. Linux pipes it to `pw-play`, `paplay`, `aplay` or `ffplay`, so builds need no ALSA headers and WSLg works.
- **Over SSH**, images and video work. Audio plays on the remote machine; no terminal protocol carries sound.

## Development

```sh
cargo build --release
cargo test
cargo clippy --all-targets
```

## License

[MIT](LICENSE)
