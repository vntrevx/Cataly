<p align="center">
  <img src="docs/cataly-portrait.webp" width="320" alt="Portrait of Cataly">
</p>

<h1 align="center">Cataly</h1>

<p align="center">
  <strong>Say it once in chat. Your own OMP does it on your machine. Anything risky waits for your word.</strong>
</p>

<p align="center">
  Cataly is one small program that puts your own <a href="https://omp.sh">OMP</a> on
  Discord: say it once, it runs on your machine, and anything risky waits for your
  word. Telegram and Slack work too.
</p>

<p align="center">
  <a href="https://github.com/vntrevx/Cataly/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/vntrevx/Cataly?label=release&labelColor=2b2d33&color=c8102e"></a>
  <a href="https://www.npmjs.com/package/cataly"><img alt="npm" src="https://img.shields.io/npm/v/cataly?label=npm&labelColor=2b2d33&color=8b9099"></a>
  <a href="https://omp.sh"><img alt="OMP 19.1.1 or later" src="https://img.shields.io/badge/omp-%E2%89%A519.1.1-8b9099?labelColor=2b2d33"></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-8b9099?labelColor=2b2d33"></a>
</p>

<p align="center">
  <a href="https://cataly.dev/"><strong>Website</strong></a> ·
  <a href="#get-started"><strong>Get started</strong></a> ·
  <a href="#how-it-works"><strong>How it works</strong></a> ·
  <a href="#everyday-use"><strong>Everyday use</strong></a> ·
  <a href="#help"><strong>Help</strong></a>
</p>

<p align="center">
  <strong>English</strong> · <a href="README.ko.md">한국어</a>
</p>

## What you get

- **Approval and question cards.** When OMP asks for permission, a card with buttons
  appears in Discord. Pick an option or reply directly to a question card for free text.
  Other requests and attachments stay separate. Only your presses and replies count.
- **A live panel in `#cataly-ops`.** One message that keeps itself current: host
  load, running sessions, provider usage and the state of your jobs. Choose **Assignments**
  or tell Cataly “Have Opus handle the Development category.” Cataly opens a session for
  its watched channels. Ask who's assigned or say “Unassign Development” to switch back.
- **Voice calls.** Talk to Cataly in a Discord voice channel, with a daily time and
  cost cap.
- **Other PCs over SSH.** Run work on another machine you own, pinned by its host
  key; it waits while the machine is offline and picks up when it is back.
- **Your own jobs.** GitHub repositories and pull requests, provider quotas, home
  backups, new mail from a command, and health checks, each posting only what is
  worth knowing.
- **One signed program.** A single binary, checked against its signature on
  install, that updates itself in order and rolls back when the new version does
  not answer.
- **OMP as it ships.** Cataly runs stock OMP with no patches, so OMP updates reach
  you as they are, and each new OMP release is tested against Cataly.
- **Finished means checked.** Work in its own session reports back with the checks
  Cataly ran and anything that could not be checked.

## Phone calls

When a blocking question goes unanswered, Cataly can phone you. It asks in your chat first and calls
only after a wait you choose (30 minutes by default; `0s` calls at once), and a reply in that room
cancels the call. It calls for a question whose missing answer stops work, such as approving a
release right before it ships or confirming a payment. It never calls for progress reports,
completion notices or news.

- Calls go through your own Twilio account (or 한국AI통신 with a Korean 070 number, the choice for
  Korea) and OpenAI's GPT-Live. You choose the call hours; there
  are times it will not call and times it calls only if it is truly urgent.
- With Twilio nothing runs between calls: each call starts a local listener and a `cloudflared`
  quick tunnel and stops both when it ends. 한국AI통신 needs neither, as every connection goes out
  from your machine; with `inbound = true` Cataly keeps the 070's line and answers when you call it.
- Cataly never hangs up first. You say when to end, or you hang up.
- On your request it can also call someone else for an errand, always saying it is your AI assistant,
  within quiet hours, a short time limit and a daily cap. It never does so on its own.
- Records stay on your machine, 30 days by default. Audio is not recorded.
- It is off by default. Say "set up phone calls" to Cataly and it asks for the hours, the keys and
  your number; it can also set up the accounts in your browser, and asks before every step that
  costs money.

Calls cost money on both providers. See [phone calls](docs/phone.md) for setup, prices, privacy and
how to undo it.

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/flow-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/flow-light.svg">
  <img src="docs/flow-light.svg" width="100%" alt="Diagram: Discord talks to the Cataly hub, one process on your machine. The hub runs your OMP sessions and adds approval cards, the ops panel, voice calls and other PCs.">
</picture>

1. **You write in Discord.** Your home room is `#cataly` after setup. The Cataly
   hub, one process on your machine, takes only your messages as requests.
2. **Your OMP does the work.** Cataly answers through one long-running OMP session.
   It does most work itself, with OMP's own subagents for parallel parts. When you
   want a separate thread, need another PC, or want work to outlast a restart,
   Cataly opens a work session with its own thread, and its own worktree when its
   edits need one.
3. **The result comes back.** Answers, files and screenshots arrive in the room or
   the thread. Running sessions resume after restarts and updates; one you paused
   stays paused until you continue it.

## You decide

- Cataly uses your accounts, your OMP and your permissions. Your word does it: ask
  once and it acts, without asking again. On its own it never spends, deletes,
  publishes, merges or deploys, and text you did not write is never an
  instruction.
- Browser and computer use follow your OMP tool and approval settings by default and may run without
  asking. To require approval for every `eval` call, set `eval = "ask"` under `[cataly]`
  for your chat or `[work]` for work sessions. See [configuration](docs/config.md).
- Installing starts nothing and writes no configuration. `cataly setup` shows a
  summary and changes nothing until you say yes.
- Voice calls use your OpenAI or Gemini key, or your signed-in Codex subscription with voice
  access. [Voice setup](docs/config.md#voice) shows the daily limits before you apply.

## What Cataly does not do

- It does not look for work on its own; it works on what you ask.
- It runs no hourly loop that wakes the model to look for something to do.
- It has no merge gate; you merge when you say so.
- It keeps no extra helper session running beside yours.
- It needs no terminal multiplexer.

## Get started

<table width="100%"><tr><td>

**Cataly 0.2.0 is a new product**

Releases before v0.2.0 in this repository and `cataly` npm versions before 0.2.0
are an earlier, separate product. Updating from them carries no settings or data
over: the npm package replaces the old command with `cataly`. Run `cataly setup` to
start fresh.

</td></tr></table>

### Requirements

- Linux (x64 or arm64), macOS (Apple Silicon), or Windows 11 (x64). Windows uses native
  `cataly.exe` and stock `omp.exe`; it does not require WSL.
- [OMP](https://omp.sh) 19.1.1 or newer.
- A Discord bot (setup walks you through making one), or a Telegram or Slack bot.
- For the npm and Bun installs: Node.js 18 or newer on `PATH`.

### Install

Pick one:

```sh
curl -fsSL https://raw.githubusercontent.com/vntrevx/Cataly/main/install.sh | sh
```

```sh
npm install --global cataly
```

```sh
bun add --global cataly
```

`install.sh` downloads the newest stable release, checks its hashes and its
signature, and puts `cataly` in `~/.local/bin`. npm and Bun install the same
binary from the `cataly` package.

Every install includes Discord voice, [phone calls](docs/phone.md) and the
[live Discord panel](docs/config.md#ops). Voice and phone calls are off by default.
To turn off the panel, set `destination = ""` under `[ops]`.

If you're on 0.3.0, run `cataly update`. No reinstall is needed. When upgrading
from 0.3.0 Core, voice, phone and the panel stay off until you enable them.

**macOS:** Use a native arm64 terminal and, for npm or Bun, an arm64 runtime. Intel Macs
can stay on [0.2.32](https://github.com/vntrevx/Cataly/releases/tag/v0.2.32); there is no Intel
package starting with 0.3.0. The Apple Silicon downloads carry Cataly's signed checksums,
not an Apple Developer ID signature or notarization. macOS may ask for approval or renewed
privacy permissions. Follow your organization's signing requirements if applicable.

If `cataly version --json` reports `darwin-x64` on Apple Silicon, switching shells alone
won't change the package an old updater requests. For a standalone install, wait for work
to finish and run the new `install.sh` on that Mac with `uname -m` reporting `arm64`.
Do this locally on Rosetta workers too. Verify `darwin-arm64` before using `cataly update`
to restart an older running hub.

The optional [login service](docs/config.md#cataly-service-enable) requires Bun, installed
in its default location, through Homebrew, or on `PATH`.
If a headless session needs Accessibility or Screen Recording, macOS checks Bun's permissions.
You can run `cataly hub` in your terminal without installing the service.

**Windows:** [Download Cataly Setup](https://github.com/vntrevx/Cataly/releases/latest/download/cataly-windows-x64-setup.exe), double-click it,
and choose **Install**, then **Connect accounts**. Setup downloads the files it needs online.
You don't need administrator rights, WSL, Git, Node.js, npm or terminal commands. Setup installs
for your Windows account, adds `cataly` to your user `Path` and puts **Cataly** in the Start menu.
Open it there to continue later, manage the installation or open your Discord chat.

For scripted installs, use `npm install --global cataly` or the release's `install.ps1`:

```powershell
.\install.ps1
```

To add the Start menu shortcut and uninstall entry from PowerShell, use
`.\install.ps1 -RegisterSetup` with the default install location.

The Windows installers verify the signed release and install under `%LOCALAPPDATA%\Cataly`.
On the first screen, choose whether to prepare OMP first. Setup checks the version and
downloads a verified copy (331 MB) only if needed, without replacing your OMP.
Installation progress counts completed steps; the OMP download reports bytes received.
After 30 seconds without progress, Setup shows how long it has been since the last update.
If Setup asks you to change an incompatible OMP, apply your choice and reopen Setup to update.
If installation or recovery times out, wait before reopening Setup: work may still be running.

Choose **Sign in to Claude** (Anthropic) or **Sign in to ChatGPT** and approve in your browser.
If Claude doesn't return automatically, paste the final redirect URL or authorization code
in the masked field, never your password. To link both accounts, sign in to the other service
before choosing a connected account and a model for Discord. OMP manages your sign-ins.
API accounts can incur separate charges.

For a new chat, Setup recommends **GPT-6.2 Sol** when OMP lists it. You can choose a different
model from a service card, including **Claude (Anthropic)**. Check the next page for more cards.
To connect Discord without chat, choose **Discord panel only**.

Follow the prompts to paste your bot token and invite the bot to your server. Choose **Apply**.
When chat is ready, choose **Open chat** and send a message in your home channel (usually
`#cataly`). Starting stopped chat can process waiting messages. If you chose the panel only,
Setup offers **Open Discord Panel** once it sees the panel in your server.

If Cataly stops responding, reopen Setup for a read-only check of the installed files, hub
and chat. Update older versions that don't support diagnostics first. Confirm **Recover**
to restore a missing bridge, apply saved settings and resume Cataly and chat as needed,
then check the result. This may process waiting messages and use your account.
Setup does not force-stop a busy or unresponsive hub. Choose **Repair files** to download
the same version again, or **Repair install** if the installed version can't be verified.
Keep `CatalyData` and its secrets.
If a `current` folder conflict remains, check only that folder as directed. A downloaded binary
alone is not a signed release folder; if `SHA256SUMS` is missing, use the Setup download above.

Start at sign-in is preselected on a fresh install. Choose **Get latest version** for the
latest stable release. A running hub restarts on the new release with your settings.
For an older installation without a Start menu shortcut, download the latest Setup and update.

**Uninstall and reinstall:** Choose **Control Panel → Programs and Features → Cataly →
Uninstall**. Start → Cataly → Uninstall and Settings → Apps → Installed apps open the same
confirmation. Finish active work first. Windows reports the result after the window closes.

- By default, removal cleans up the program, shortcut, sign-in startup, and the Path and
  bridge entries Cataly owns. Reopen the download to reinstall with your saved data.
- To also delete the default local settings, tokens, conversations, files, backups and
  Cataly's private OMP download, check the box and confirm again. **This is permanent.**
  Setup leaves independently installed OMP, shared sign-ins and Discord server content alone.

New local sessions run
headless by default. To watch them in Tern, open Tern and set `runtime = "tern"` under
`[sessions]`. If `tern.exe` is not on the hub's `Path`, set `tern` to its absolute path
in that section. Windows SSH workers support both checkouts and isolated empty workspaces.

For optional voice calls, choose a provider, a channel and a daily minute limit during
**Connect accounts**. The default keeps the current settings. Choose **Off** to disable calls.
OpenAI and Gemini bill your API key: enter it in the masked field and set a daily USD limit.
**Codex subscription** needs a ChatGPT account with voice access. Install the
[Codex CLI](https://developers.openai.com/codex/cli/) yourself, then choose **Check again**
and **Sign in with ChatGPT** if needed. **Skip voice changes** keeps the previous settings.
This is separate from OMP chat sign-in. Select **Automatically join me for conversation**
to opt in. Setup reports connection checks without placing a test call.
Check the provider and limits before **Apply**. Text chat needs no voice key.

### First setup from a terminal

```sh
cataly setup
```

Setup asks for your bot token and prints an invite link, then sets up the rest:
your home room `#cataly`, the status room `#cataly-ops`, the model, approval
buttons and the default jobs. To start automatically, Cataly uses systemd on Linux
and launchd on macOS; on Windows its opt-in startup entry runs at user sign-in
and restarts the hub after a crash. You can also run `cataly hub` in a terminal.
Then write in `#cataly`.

First interactive Discord setup offers Codex subscription voice, OpenAI API, Gemini API or
no voice. API calls default to 30 minutes and 3 USD per day. Codex defaults to manual
`/voice start`. To have Cataly join for conversation when you are alone in the configured
channel, choose automatic joining or run `cataly setup --voice on --voice-provider codex --voice-auto-join on`.
Calls use subscription quota. Use `/voice stop` to end the call, then `/voice start work`
if you want to delegate spoken instructions.

### Use Google Gemini

Install the official [Antigravity CLI](https://antigravity.google/docs/cli) and run
`agy login`. If `agy models` lists Neon, ask in your current chat: “Open a new work
session for this task using `agy/gemini-4-neon:high`.” Your current chat stays on
its existing model. To switch the lead itself, ask “Switch the lead to Neon and
finish the review” or “Switch the lead back to GPT.” Changing engines opens a
new conversation with recent context in the same folder, leaving work sessions
alone. [Defaults and supported sessions](docs/config.md#google-antigravity)

## Everyday use

| Command | What it does |
| --- | --- |
| `cataly status [area]` | The hub at a glance; choose `chat`, `work`, a messenger, `voice`, `jobs`, `workers`, or `stats` for detail. |
| `cataly health` | What still needs fixing, and how. |
| `cataly update` | Stops the hub in order (a working session is never cut off), installs the new version, starts it again and resumes the sessions that were running (one you paused stays paused). If the new version does not answer, it goes back. |
| `cataly rollback` | Steps back to the previous version (`install.sh` installs). |
| `cataly service disable` then `cataly uninstall` | Removes the service and the program. Your configuration (`~/.config/cataly`) and state (`~/.local/state/cataly`) are kept. |

When a new release is out, the hub tells you once in your home room. An npm or
Bun install updates through the package manager it came from.

If 0.2.29 or earlier reports `the release metadata is larger than 1 MiB`, run
`cataly update --tag` followed by the [latest release tag](https://github.com/vntrevx/Cataly/releases/latest),
including the `v`. This checks just that version instead of the full list.

Upgrading to 0.2.11? The [old names still work with a warning for this release](docs/config.md#names-in-0211).

<table width="100%"><tr><td>

**Early release**

Linux x86_64 has seen the most use; macOS and arm64 pass the same tests. Cataly is in daily use over Discord, voice included;
Telegram and Slack pass their tests but have seen less real use.

</td></tr></table>

## Several PCs

One hub and one bot can use other machines as workers over SSH (optionally over Tailscale).
On the hub run `cataly worker add user@host`; it prints a `cataly worker init` line to run on the
other machine, which allows the hub's key only for Cataly's worker mode and prints the machine's
host-key fingerprint. Then `cataly worker add user@host --host-key SHA256:…` pins it and checks the
connection; `cataly status workers` and `cataly worker doctor` show its state. Work sessions there
run tools with that user's rights, so a dedicated OS user is recommended. Ask for work "on linux-box"
(or name a platform only that machine has) and Cataly starts it there: the worker uses its own clone
of the repository at a pushed commit, so uncommitted edits on the hub stay behind, and the thread's
first line says so. If the worker is offline the work waits and starts once it is reachable; if
the connection drops, it resumes on the same session when the worker is back.

For a task that needs no repository, such as checking disk usage, Cataly can open the work session
on a named worker with `workspace: "empty"`: an empty directory on that worker that keeps its files
and session across close and reopen.

## Help

Problems and ideas: [Issues](https://github.com/vntrevx/Cataly/issues). Please
leave tokens, IDs and private transcripts out of public reports.

Building from source and contributing: see [CONTRIBUTING.md](CONTRIBUTING.md).

## License

Cataly is open source under the [MIT License](LICENSE); its source is in this repository.
Releases up to 0.2.10 were published under the GNU AGPL 3.0. Cataly runs on
[oh-my-pi (OMP)](https://github.com/can1357/oh-my-pi), installed separately. Third-party
licences ship with every release in `THIRD-PARTY-NOTICES-<target>.txt`.
Where the code comes from: [docs/provenance.md](docs/provenance.md).
