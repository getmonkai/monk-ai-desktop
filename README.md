# Monk AI for your computer

The Monk AI phone app on your computer: the same chats, agents, notes, memory and voice, with a model that runs on the computer. A paired phone can use that model too. Everything stays on your own devices: the phone and the computer talk over your Wi-Fi, encrypted end to end with a key that only your phone and computer share (from the pairing QR code).

## Download

Get the installer for your computer from [Releases](../../releases/latest):

- **Windows (most PCs, Intel or AMD):** `Monk AI_x.y.z_x64-setup.exe`
- **Windows on ARM (Snapdragon):** `Monk AI_x.y.z_arm64-setup.exe`
- **Mac (Apple Silicon or Intel):** the `.dmg` for your Mac
- **Linux:** the `.AppImage` or `.deb`

Then open Monk AI and pick a model. To pair a phone, open Settings > Your phone > Show pairing code, and scan it from the phone app (Settings > Your computer). Turn on "Start with this computer" to keep it ready.

**Your data here:** a paired phone keeps its chats, memories, notes, reminders and agents in step with this computer, sealed with a key kept in the computer's secure key store. That copy is also a backup: a new phone that pairs gets everything back. Privacy > Delete everything removes it (a paired phone sends its chats back at its next sync).

**"Windows protected your PC"?** Click **More info**, then **Run anyway**. The installers are not signed yet. On a Mac, right-click the app and choose **Open**.

## Build it yourself

Needs Node 22 and Rust.

```
npm ci
node scripts/fetch-llama.mjs <win-x64|win-arm64|mac-arm64|mac-x64|linux-x64>
npx tauri build
```

The model runs in [llama.cpp](https://github.com/ggml-org/llama.cpp)'s `llama-server`, downloaded and checked by `scripts/fetch-llama.mjs`.

## Security

Found a security problem? Please report it privately through GitHub's "Report a vulnerability" on this repo, not in a public issue.

Copyright © 2026 Monk AI. All rights reserved. The source of the part that runs on your computer and talks to your phone (`src-tauri`) is public so anyone can check it. The screens in `src` are the phone app's own, already built. None of it is licensed for reuse.
