# lightbox

[English](README.md) | 简体中文

在终端里查看编程智能体产出的图片、GIF、对比图、图集、音频和视频。支持 Claude Code、Codex 和 pi，直接在终端中运行，无需浏览器，也无需服务器。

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

- **智能体只需写 Markdown。** 回合结束时由钩子自动识别，智能体无需运行任何命令。
- **真正的评审，而不只是展示。** 滑动对比、像素差异、音频波形、视频胶片条。你可以通过、驳回或评论，智能体会在下一轮收到反馈。
- **语音。** `<speak>…</speak>` 中的文字会通过任意兼容 OpenAI 的语音接口朗读出来。
- **自定义标签。** 把 `<imagine>…</imagine>` 这样的标签映射到任意脚本，脚本生成的媒体会显示在面板中。
- **原生图形。** 支持 Kitty、iTerm2 和 Sixel 协议，其他终端用 Unicode 半块字符显示。支持 Linux、macOS、Windows 和 WSL。

## 快速开始

```sh
curl -sSL https://raw.githubusercontent.com/OAISP/lightbox/main/install.sh | sh   # 安装后会询问是否运行 setup
lightbox setup     # 接入 Claude Code、Codex 和 pi
lightbox doctor    # 检查智能体、媒体工具和终端
```

新开一个智能体会话，让它给你看点东西即可。

- **Windows：** 从 [Releases](https://github.com/OAISP/lightbox/releases) 下载 `lightbox_windows_amd64.zip`。
- **从源码安装：** `cargo install --git https://github.com/OAISP/lightbox`（需要 Rust 1.90+）。
- **ffmpeg：** 视频以及 Opus 等音频格式需要 `PATH` 中有 `ffmpeg`。

## 展示媒体

在回复中，单个文件用 Markdown 图片语法，标题即为备注：

```markdown
![Login screen](shots/login.png "Button now lines up with the input")
```

多个文件放在 `review` 代码块中，作为一组展示。每行一项，缩进的行是上一项的备注：

````markdown
```review
compare: before.png | after.png "Navbar fix"
  Logo centred; check the right edge at 768px.
audio: out/voice.wav
video: demo.mp4 @ 0:04
gallery: icons/*.png
```
````

- **类型：** `image`、`audio`、`video`、`compare` 和 `gallery`。不写前缀时按扩展名判断。
- **视频：** 也可用于 `compare`（两个视频同步播放）和 `gallery`。
- **路径：** 先相对于智能体的当前目录解析，再逐级向上直到项目根目录。
- **会被跳过的：** 不存在的文件，以及其他代码块或行内代码中的内容。

在终端或脚本中：

```sh
lightbox show shot.png voice.wav --note "What to notice"
lightbox compare before.png after.png
lightbox parse < reply.md
```

## 面板

面板会在智能体所在的终端窗格旁边拆分出来，即使你中途切换了标签页：

| 终端 | 何时打开 |
|---|---|
| tmux、WezTerm、iTerm2、kitty（需开启远程控制） | 媒体到达时 |
| Windows Terminal（WSL） | 媒体到达且智能体的标签页在最前时打开；否则等你切回该标签页时打开 |
| Windows Terminal（非 WSL）、zellij | 项目首次出现媒体后，在你下次提交提示词时打开，Codex 则在回合结束时打开（它们只能拆分当前聚焦的标签页；设置 `LIGHTBOX_AUTOSPLIT=always` 则不等待） |
| 其他终端 | 在另一个标签页中运行 `lightbox pane` |

- **每个项目一个面板**（以所在的 git 仓库为准）；`lightbox pane --all` 显示所有项目。
- **关闭：** 智能体会话结束时，面板随之关闭。按 `q` 关闭面板，有新媒体时按上表重新打开；`lightbox open` 可立即打开。

| 按键 | |
|---|---|
| 任意视图 | `n`/`p` 下一项/上一项 · `a`/`x`/`c` 通过/驳回/评论 · `tab` 列表 · `G` 最新 · `o` 用外部程序打开 · `y` 复制路径 · `?` 帮助 · `q` 退出 |
| 图片、GIF | `space` 播放/暂停 · `←` `→` 逐帧 |
| 对比 | `1`–`4` 并排/滑动/闪烁/差异 · `m` 切换模式 · `←` `→` 移动滑动分界 |
| 视频对比 | `1`–`4` 并排/之前/之后/差异 · `m` 切换模式 · 其余同视频 |
| 图集 | 方向键选择 · `enter` 查看大图，视频可播放 |
| 音频、视频 | `space` 播放/暂停 · `←` `→` 快进快退 · `[` `]` 胶片条（视频） |

**反馈：** Claude Code 和 pi 会把你的通过、驳回和评论自动加入智能体的下一轮。Codex 中的智能体用 `lightbox feedback` 读取。

## 语音

在 `~/.config/lightbox/config.toml`（Windows 下为 `%APPDATA%\lightbox\config.toml`）中添加 `[tts]` 配置。任何实现了 OpenAI `/v1/audio/speech` 接口的服务都可以，云端或本地均可：

```toml
[tts]
endpoint = "http://localhost:8880/v1"
model = "kokoro"
voice = "af_heart"
```

然后重新运行 `lightbox setup`，让智能体学会使用 `<speak>…</speak>`。

- **播放：** 语音在回合结束后于后台播放。新回复会打断上一段，`lightbox speak --stop` 可立即停止。
- **测试：** 用 `lightbox speak "你好"` 检查配置。
- **更多设置：** 密钥、音色和蓝牙预热等见 [config.toml](#configtoml)。

## 回复标签

把标签名映射到一个程序：

```toml
[tags.imagine]
run = ["/home/me/bin/gen-image"]
description = "Illustrate an idea for the user: a text prompt becomes an image in the review pane"
```

回合结束后，回复中的每个 `<imagine size="1024x768">一只正在评审 PR 的猫</imagine>` 都会在后台运行该程序：

| | |
|---|---|
| stdin | 标签内的文字 |
| 环境变量 | 每个属性对应一个 `LIGHTBOX_ATTR_<NAME>`（如 `LIGHTBOX_ATTR_SIZE`），另有 `LIGHTBOX_TAG`、`LIGHTBOX_PROJECT` 和 `LIGHTBOX_OUT`（专用输出目录，保留一周） |
| 工作目录 | 项目目录 |
| stdout | 每一行若是媒体文件路径，就会显示在面板中，并以标签文字作为备注 |
| 失败 | 非零退出码、超时或被跳过的调用会显示在 `lightbox doctor` 中 |

一个完整的标签脚本：

```sh
#!/bin/sh
curl -sf --data-binary @- https://images.internal/generate -o "$LIGHTBOX_OUT/out.png" &&
  echo "$LIGHTBOX_OUT/out.png"
```

- **运行方式：** 各标签之间、标签与语音之间并行执行，且从不经过 shell。
- **智能体说明：** 添加标签后运行 `lightbox setup`，它会把每个 `description` 写入智能体的说明中。
- **安全：** 标签不经过权限确认就会运行，所以请只用于遇到意外输入也无害的程序，比如展示、通知、生成。不要用于会修改状态的操作。

## 参考

### 命令

| 命令 | |
|---|---|
| `setup [--uninstall\|--print]` | 接入智能体；重复运行不会产生变化，原文件备份为 `*.lightbox-backup` |
| `doctor` | 检查智能体、ffmpeg、音频、语音、标签、终端和面板 |
| `show`、`image`、`audio`、`video`、`compare`、`gallery` | 将文件加入队列；可用 `--note`、`--title`、`--at 1:23` |
| `parse [file]` | 处理一段回复：加入其中的媒体并运行其中的标签（默认读取 stdin） |
| `pane [--all]`、`open` | 手动运行面板，或在当前终端旁打开面板 |
| `feedback` | 输出智能体尚未看到的评审反馈 |
| `speak [text] [--voice v] [--stop]` | 朗读文字，或停止朗读 |
| `clear` | 清空队列 |

### setup 会修改什么

| 智能体 | 文件 |
|---|---|
| Claude Code | `settings.json` 中的 `Stop` 和 `UserPromptSubmit` 钩子，以及 `CLAUDE.md` 中带标记的一段说明 |
| Codex | `config.toml` 中的 `notify`（如已被其他程序占用则不改动），以及 `AGENTS.md` 中带标记的一段说明 |
| pi | [`extensions/lightbox.ts`](integrations/pi/lightbox.ts)，以及 `AGENTS.md` 中带标记的一段说明 |

### config.toml

各键写在所属的段标题下，与上文示例一致。

| `[tts]` | 默认值 | |
|---|---|---|
| `endpoint`、`model`、`voice` | 必填 | 服务地址（`…/v1` 或完整的 `…/audio/speech`）、模型和音色 |
| `api_key` / `api_key_env` | `$OPENAI_API_KEY` | 密钥；本地服务通常不需要（若写在文件里，请执行 `chmod 600`） |
| `instructions`、`speed` | — | 风格提示（支持的模型才有效），以及语速（0.25–4） |
| `response_format` | `"wav"` | 只输出 24 kHz 原始 PCM 的服务请设为 `"pcm"` |
| `warm_up` | `1.5` | 播放语音前的静音秒数，用于唤醒蓝牙耳机；有线设备可设为 `0` |

| `[tags.<name>]` | 默认值 | |
|---|---|---|
| `run`、`description` | 必填 | 程序及其参数，以及智能体应在何时使用该标签 |
| `timeout`、`max_per_reply` | `120`、`3` | 程序超时秒数，以及每条回复最多调用次数 |

### 环境变量

| 变量 | |
|---|---|
| `LIGHTBOX_PROTOCOL` | 强制使用 `kitty`、`iterm2`、`sixel` 或 `halfblocks` |
| `LIGHTBOX_AUTOSPLIT` | `0`：不自动拆分终端，手动运行 `lightbox pane`；`always`：在 zellij 和 Windows Terminal（非 WSL）中，媒体一到达就拆分当前聚焦的标签页 |
| `LIGHTBOX_TTS=off` | 关闭语音 |
| `LIGHTBOX_CONFIG` | 配置文件路径 |
| `LIGHTBOX_HOME` | 状态目录（默认 `$XDG_STATE_HOME/lightbox`；macOS 为 `~/Library/Application Support/lightbox`；Windows 为 `%LOCALAPPDATA%\lightbox`） |

## 工作原理

1. **钩子：** 回合结束时，智能体的钩子（Claude Code 的 `Stop`、Codex 的 `notify`、pi 扩展）把回复交给 `lightbox hook`。
2. **队列：** 媒体进入 `LIGHTBOX_HOME` 下按项目划分的队列，必要时打开面板。语音和标签在独立的后台进程中运行，智能体无需等待。
3. **面板：** 面板跟随队列更新。你的反馈按项目保存，并由 `UserPromptSubmit` 钩子（或 pi 中的对应事件）加入下一轮。

音频解码为纯 Rust 实现。Linux 通过 `pw-play`、`paplay`、`aplay` 或 `ffplay` 播放（无需 ALSA 头文件，WSLg 可用）；macOS 和 Windows 使用 rodio。通过 SSH 使用时图形正常，但音频在远程机器上播放。

## 开发

```sh
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
```

发布：推送 `v*` 标签，CI 会构建 Linux（musl 静态链接）、macOS 和 Windows 二进制文件并附带校验和。

## 许可证

[MIT](LICENSE)
