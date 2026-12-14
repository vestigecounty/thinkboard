<!-- Built with the website, from its page's text and a still of each demo; edits made here are lost on the next build. -->
# <img src="assets/thinkboard.svg" alt="" width="32" height="32" align="absmiddle"> ThinkBoard

Summon a board directly above your desktop with a hotkey or a gesture.

[![CI](https://github.com/vestigecounty/thinkboard/actions/workflows/ci.yml/badge.svg)](https://github.com/vestigecounty/thinkboard/actions/workflows/ci.yml)
&nbsp;·&nbsp; macOS · Windows · Linux &nbsp;·&nbsp; [Website](https://vestigecounty.github.io/thinkboard/) &nbsp;·&nbsp; [Issues and ideas on GitHub](https://github.com/vestigecounty/thinkboard/issues) &nbsp;·&nbsp; [Chat on Discord](https://discord.gg/pNyspdkP4)

<p align="center"><img src="docs/hero.webp" alt="A board about a trip to Kyoto, summoned over the desktop: cards, pictures, links, and three AI answers to &quot;What if it rains?&quot;" width="840"></p>

Similar to the old macOS Dashboard. Open your existing **Obsidian** vault's boards, or run standalone. Cards, links, Markdown and pictures, saved straight back to the `.canvas` file.

## Infinite space. Zero clutter.

Grow your board as far as you need. ThinkBoard uses smart clustering — zooming out collapses groups of cards into single, named clusters, and a sprawling board tidies into a grid of cells. Pinch in and the cards come back.

<p align="center"><img src="docs/clusters.webp" alt="A board zoomed out to its six groups, each drawn as one card and tidied into a hexagonal cell of its own: &quot;Kyoto in April&quot;, &quot;Learning Japanese&quot;, &quot;Budget&quot;, &quot;Tokyo&quot;, &quot;Food to try&quot; and &quot;Packing&quot;" width="840"></p>

## Built for AI: the board is the prompt.

If you hook up AI, choosing *Ask AI* on any card sends the entire chain of cards leading to it as the prompt. Nothing to explain in a chat: the context is already on the board.

<p align="center"><img src="docs/ai.webp" alt="Ask AI chosen on a card that only says &quot;Where is the station?&quot;, under Phrases, under Learning Japanese: the chain shimmers as it is read, and the answer streams in beside it — &quot;Eki wa doko desu ka? — EH-kee wah DOH-koh dess kah.&quot;" width="840"></p>

## Think messy. Tidy in one click.

Dump your thoughts on the board, then select them and choose *Auto-layout* to tidy up in left-to-right or top-to-bottom order.

Or turn on *Auto-layout* in the board's menu, and each card will place itself automatically.

<p align="center"><img src="docs/layout.webp" alt="Scattered cards and crossing links, all selected, with the menu open on &quot;Auto-layout →&quot;" width="840"></p>

## Make it yours, a keystroke away.

<kbd>⌘K</kbd> opens the command palette with quick access to every function and every setting. Choose from built-in themes — or let ThinkBoard pick up your vault's own Obsidian theme by itself.

<p align="center"><img src="docs/themes.webp" alt="The theme picker, with the board under it previewing Dracula" width="840"></p>

## Features

- **Summon over anything** — An overlay above every window, on a global hotkey or a four-finger swipe. Esc puts it away.
- **Fast to build** — Drag out of a card's edge to make the next one, type Markdown in place, auto-layout to tidy.
- **Your whole vault** — <kbd>⌘O</kbd> lists every board in the vault, newest first, with fuzzy search. Its notes and pictures drop straight onto a board.
- **Command palette** — <kbd>⌘K</kbd> or <kbd>⌘P</kbd> for every action and every setting, its shortcut beside it.
- **macOS niceties** — Pinch to zoom, swipe with four fingers to summon, your wallpaper behind the board.
- **Keyboard all the way** — Arrows move between cards by where they sit, Tab adds a linked one, Enter edits.
- **Make it yours** — Ten built-in themes, previewed live — or your vault's own Obsidian theme, followed by itself.

### Plain .canvas files

Boards are Obsidian's own canvases. ThinkBoard edits them in place and keeps every field it doesn't use, so the file stays as Obsidian writes it. Keep the same board open in both: a change on either side is merged card by card, never written over, and a rename in Obsidian is followed.

`~/Vault/Trips/Kyoto.canvas`

### Ask AI

Learning Japanese → Phrases → Where is the station? → *Eki wa doko desu ka?*

Off until you choose a provider. Run a model on your own machine with LM Studio or Ollama, or paste a key for OpenAI, OpenRouter, Groq, Together AI, Fireworks AI, Mistral or DeepSeek.

## Quick start

- Press **Pause** (the default hotkey, configurable) to summon or dismiss the board — or, on a Mac, swipe down with four fingers.
- **Double-click** a card to edit it; **Esc** or **Cmd/Ctrl+Enter** when you're done.
- **Drag from a card's edge** (the little dot) onto another card to connect them, or onto empty board to make a new one.
- **Right-click** a card for actions (Ask AI, color, auto-layout for a selection…), or right-click empty space for board options like Auto-layout.
- **Cmd/Ctrl+O** switches boards: pick your vault once (**Settings → Vault**, or "Open vault…" in the command palette) and it lists every board in it. Without a vault it's the ordinary open dialog.
- **Cmd/Ctrl+K** or **Cmd/Ctrl+P** opens the command palette; **Cmd/Ctrl+F** finds text on the board; **Cmd/Ctrl+,** opens settings.
- Open or create boards — and reach **Settings** — from the tray icon.

## Install

**Homebrew** (macOS):

```sh
brew install vestigecounty/tap/thinkboard
brew services start thinkboard   # now, and at every login
```

**Prebuilt binaries** — the latest release: [macOS](https://github.com/vestigecounty/thinkboard/releases/latest/download/thinkboard-macos-universal.zip) (Universal .app), [Windows](https://github.com/vestigecounty/thinkboard/releases/latest/download/thinkboard-windows-x86_64.zip) (x86-64 .zip). Every release is on the [Releases](https://github.com/vestigecounty/thinkboard/releases) page.

> The Mac app isn't notarized by Apple yet, so macOS blocks the first launch of a download: open it once, then choose
> **Open Anyway** in System Settings → Privacy & Security (or run `xattr -dr com.apple.quarantine ThinkBoard.app`).
> Homebrew doesn't flag what it installs as downloaded, so installed that way it opens straight away.

**Linux** — the latest release, for x86-64 and Arm64. The Flatpak takes its runtime from
[Flathub](https://flathub.org/setup).

- **.deb** (Ubuntu, Debian): [x86-64](https://github.com/vestigecounty/thinkboard/releases/latest/download/thinkboard-linux-x86_64.deb) · [Arm64](https://github.com/vestigecounty/thinkboard/releases/latest/download/thinkboard-linux-aarch64.deb) — `sudo apt install ./thinkboard-linux-*.deb`
- **.rpm** (Fedora, openSUSE): [x86-64](https://github.com/vestigecounty/thinkboard/releases/latest/download/thinkboard-linux-x86_64.rpm) · [Arm64](https://github.com/vestigecounty/thinkboard/releases/latest/download/thinkboard-linux-aarch64.rpm) — `sudo dnf install ./thinkboard-linux-*.rpm`
- **Flatpak** (any distribution): [x86-64](https://github.com/vestigecounty/thinkboard/releases/latest/download/thinkboard-linux-x86_64.flatpak) · [Arm64](https://github.com/vestigecounty/thinkboard/releases/latest/download/thinkboard-linux-aarch64.flatpak) — `flatpak install ./thinkboard-linux-*.flatpak`
- **.tar.gz** (any distribution, into ~/.local without root): [x86-64](https://github.com/vestigecounty/thinkboard/releases/latest/download/thinkboard-linux-x86_64.tar.gz) · [Arm64](https://github.com/vestigecounty/thinkboard/releases/latest/download/thinkboard-linux-aarch64.tar.gz) — `tar xzf thinkboard-linux-*.tar.gz && thinkboard-*/install.sh`

**From source** — with a recent Rust toolchain (2024 edition):

```sh
cargo build --release
./target/release/thinkboard
```

The patched `iced` crates it relies on are vendored in-repo, so there's nothing else to set up.

## AI setup

AI is **off by default** — nothing leaves your machine until you configure a provider. In **Settings → AI**, choose
one and, for a hosted provider, paste an API key; then pick a model from the list the provider serves. Keys are kept
per provider, so switching between them doesn't lose the others. Then right-click any card and choose **Ask AI**.

## Configuration

Tweak everything from **Settings** (the command palette, or the tray menu), or edit the config file directly:

- **macOS / Linux:** `~/.config/thinkboard/config.json`
- **Windows:** `%APPDATA%\thinkboard\config.json`

## License

Released under the [MIT License](LICENSE).
