# Monk AI

Private AI that runs on your own computer. Chat, make agents, and keep memories and notes, with an open model that works with no internet once you have downloaded it. Free, with no account.

**[monkai.chat](https://monkai.chat)** · [Download](https://monkai.chat/#download) · [Models](https://monkai.chat/models) · [Privacy](https://monkai.chat/privacy)

![A chat in Monk AI on a computer: a full answer to "help me get better at sleeping"](docs/screens/chat.png)

The answer above is what Ministral 3 3B wrote on a laptop with no graphics card. The other chats, the memories and the hardware readings on this page are samples.

## A quick look

![A short recording: a chat, the Memory page, then Settings and the Hardware page](docs/screens/demo.gif)

## What it does

### Runs open models on your computer

Pick from 50+ open models, such as Qwen, Llama, Gemma and Ministral, or import any GGUF file that fits your memory. Monk AI reads your hardware when it starts and suggests a model that fits.

### Shows what your hardware is doing

See the processor, memory and graphics card in use while a model runs, how many layers are on the graphics card, and a speed test if you want one.

![The Hardware page: processor, memory and graphics card use, and the layers on the graphics card](docs/screens/hardware.png)

Set the context window yourself, or leave it on Automatic and Monk AI picks what fits.

![Model settings: automatic or typed context window, and how much memory it needs](docs/screens/model-settings.png)

### Remembers what you tell it, and lets you check

Facts are saved only from your own words. Open one to see the chat it came from, edit it, or forget it. Incognito chats save nothing.

![The Memory page, with facts sorted by when you said them](docs/screens/memory.png)

### Works with your phone

Pair the Monk AI phone app and both show the same chats, with replies appearing on both screens as they are written. The phone can use the bigger model on your computer. The iPhone app is coming soon.

### Does jobs on your computer

Ask in a chat to sort files, read a website or fill in a program, and the local model works through the steps. It asks before it uses a folder, a website or a program for the first time, and you can undo its file changes. Banks, password managers and terminals are closed to it. On Windows and Linux its programs run where you cannot see them. On a Mac a window may show. Bigger models do this better: 23 of our 25 test jobs with files worked with Qwen3 4B.

### Agents that ask first

Agents can search the web, write notes and set reminders. The first time an agent wants to do a kind of thing, it asks. Deleting, sending and running commands ask every time.

## Install

1. Download the file for your computer from [monkai.chat](https://monkai.chat/#download) or from [Releases](../../releases/latest).

   | Your computer | File |
   | --- | --- |
   | Windows, Intel or AMD (most PCs) | `x64-setup.exe` |
   | Windows on ARM (Snapdragon) | `arm64-setup.exe` |
   | Mac with Apple Silicon (M1 or newer) | `aarch64.dmg` |
   | Mac with Intel | `x64.dmg` |
   | Debian, Ubuntu, Mint | `amd64.deb` |
   | Other Linux | `amd64.AppImage` |

2. Open it, pick a model, and wait for the download.
3. Start talking. You can turn off the internet now.

**"Windows protected your PC"?** The Windows installer is not signed. If you downloaded it from the links above, choose **More info**, then **Run anyway**.

**On a Mac:** the app is signed, and checked by Apple. Drag it to Applications and open it. The first time, your Mac asks if you want to open an app from the internet.

**AppImage does not start?** Run `chmod +x` on the file first.

**Pair a phone:** open Settings, then Your phone, then Show pairing code. Scan it in the phone app under Settings, then Your computer.

## Your data

Chats, memories, notes and the files you add to a chat are kept encrypted on your computer, with the key in its secure key store. A paired phone keeps a copy in step, sealed with a key that only your two devices share. Away from home, that sealed data passes through our relay, which cannot read it and does not store it. Web search, model downloads, connectors and update checks do use the internet, and the Privacy page in the app lists the network calls.

To remove everything, use Delete everything on the Privacy page. A paired phone sends its own chats back at its next sync, so remove them there too.

## Build it yourself

Needs Node 22 and Rust.

```
npm ci
node scripts/fetch-llama.mjs <win-x64|win-arm64|mac-arm64|mac-x64|linux-x64>
npx tauri build
```

The model runs in `llama-server` from [llama.cpp](https://github.com/ggml-org/llama.cpp), downloaded and checked by `scripts/fetch-llama.mjs`.

## Security

Found a security problem? Please report it privately with "Report a vulnerability" on this repo, not in a public issue.

## License

Copyright © 2026 Monk AI. All rights reserved. The source of the part that runs on your computer and talks to your phone (`src-tauri`) is public so anyone can check it. The screens in `src` are the phone app's own, already built. None of it is licensed for reuse.
