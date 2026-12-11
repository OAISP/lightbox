# lightbox

A native terminal pane for reviewing what coding agents produce: images, animated GIFs, before/after comparisons, galleries, audio and video. Works with Claude Code, Codex and anything that can run a command, in any terminal, with no browser and no server.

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
- **Real review, not just display.** Swipe and pixel-diff comparisons, audio waveforms with playback, a video filmstrip, notes on every item, and sets you can step through.
- **Native everywhere.** Kitty, iTerm2 and Sixel graphics, with Unicode half-blocks wherever those aren't supported. Linux, macOS, Windows and WSL.

## Install

```sh
curl -sSL https://raw.githubusercontent.com/OAISP/lightbox/main/install.sh | sh
```

The installer downloads the release binary for your platform (Linux or macOS, x86-64 or ARM64), verifies its checksum, and installs it to `/usr/local/bin` or `~/.local/bin` without using sudo. On Windows, download `lightbox_windows_amd64.zip` from [Releases](https://github.com/OAISP/lightbox/releases). To build from source, run `cargo install --git https://github.com/OAISP/lightbox` (Rust 1.90+).

Video, and audio formats that the built-in decoder doesn't read (such as Opus), need `ffmpeg` on `PATH`.

## Setup

`lightbox setup` prints everything below with the binary's absolute path filled in.

**Claude Code**: add a Stop hook to `~/.claude/settings.json`:

```json
{ "hooks": { "Stop": [ { "hooks": [ { "type": "command", "command": "lightbox hook claude" } ] } ] } }
```

**Codex**: in `~/.codex/config.toml`:

```toml
notify = ["lightbox", "hook", "codex"]
```

Then add the agent instructions that `lightbox setup` prints to `CLAUDE.md` or `AGENTS.md`.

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
```

Items queued together form a **set**. The pane opens a set at its first item, and `n`/`p` step through it.

## The pane

The pane opens automatically by splitting the current terminal in tmux, zellij, WezTerm, kitty (with remote control enabled), Windows Terminal and iTerm2. Anywhere else, run `lightbox pane` in a second tab.

Each project gets its own pane: a project is the enclosing git repository, so concurrent agent sessions don't mix their media. `lightbox pane --all` shows every project.

| View | Keys |
|---|---|
| Image / GIF | `space` play/pause, `←` `→` step frames |
| Compare | `1` side-by-side, `2` swipe (`←` `→` move the split), `3` blink (`space` flips), `4` pixel diff, `m` next mode |
| Gallery | arrows select, `enter` full size |
| Audio | `space` play/pause, `←` `→` seek, `0` restart |
| Video | `space` play/pause, `←` `→` seek, `[` `]` filmstrip frames |

Everywhere: `n`/`p` next/previous, `tab` list of all items, `G` newest set, `o` open in the system viewer, `y` copy path, `?` help, `q` quit. `Esc` only backs out of the list, help or a gallery's full view; it never closes the pane.

## Configuration

| Variable | Effect |
|---|---|
| `LIGHTBOX_PROTOCOL` | Force `kitty`, `iterm2`, `sixel` or `halfblocks` instead of querying the terminal |
| `LIGHTBOX_AUTOSPLIT=0` | Never split the terminal; run `lightbox pane` yourself |
| `LIGHTBOX_HOME` | State directory (default: `$XDG_STATE_HOME/lightbox`, `~/Library/Application Support/lightbox`, `%LOCALAPPDATA%\lightbox`) |

`lightbox status` shows whether this project's pane is running and which graphics protocol it detected.

## Notes

- **Audio** is decoded in pure Rust. macOS and Windows play it through rodio. Linux pipes it to `pw-play`, `paplay`, `aplay` or `ffplay`, so builds need no ALSA headers and WSLg works.
- **Over SSH**, images and video work. Audio plays on the remote machine; no terminal protocol carries sound.
- **Windows Terminal** opens the split in whichever tab is focused, because `wt.exe` can't target a specific tab.

## Development

```sh
cargo build --release
cargo test
cargo clippy --all-targets
```

## License

[MIT](LICENSE)
