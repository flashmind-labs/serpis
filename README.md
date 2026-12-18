<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/serpis-logo-dark.svg">
    <img alt="serpis" src="assets/serpis-logo-light.svg" width="380">
  </picture>
</p>

An agent harness for power users: pi's agent and tools inside an Emacs-shaped GUI (Rust, egui).
Everything is a buffer (chats, terminals, text), every key goes through keymaps, and the whole
core is open to extension from Lua or Rust plugins that link the same library.

## Install (macOS)

[Releases](https://github.com/flashmind-labs/serpis/releases) have `Serpis-macos-arm64.dmg`. Open
it and drag Serpis onto Applications. The app isn't notarized yet, so macOS refuses to open a
downloaded copy until you clear the quarantine flag:

```sh
xattr -dr com.apple.quarantine /Applications/Serpis.app
```

Or build it from source (needs Rust and zig 0.16):

```sh
scripts/install-macos.sh      # builds Serpis.app into ~/Applications, and `serpis [dir]` into ~/.local/bin
```

Run it again to update. The bundle carries serpis' core library and Rust's standard library, so
it survives `cargo clean` and toolchain updates. Started from the Dock or Finder, serpis reads your
login shell's environment once (PATH, exported API keys), like VS Code; from a terminal it keeps
the terminal's (`SERPIS_NO_SHELL_ENV=1` turns the import off). Rust plugins must be rebuilt
against the installed version. The icon is drawn by `scripts/make-icon.py`.

## Install (Linux)

Build it from source with Rust and zig 0.16 installed:

```sh
scripts/install-linux.sh
```

This installs the app for the current user. The GUI and its private libraries go in
`$XDG_DATA_HOME/serpis` (normally `~/.local/share/serpis`), its application-menu entry goes in
`$XDG_DATA_HOME/applications`, and `serpis [dir]` goes in `~/.local/bin`. Run the script again to
update. `SERPIS_APP_DIR`, `SERPIS_DESKTOP_DIR` and `SERPIS_BIN_DIR` override those locations.
Desktop notifications use `notify-send` when it is installed.

## Install (iPhone)

```sh
scripts/install-ios.sh [iPhone]   # builds the app and installs it on your iPhone (by cable, or paired over the network)
```

It needs Xcode, `xcodegen` (`brew install xcodegen`) and Rust (the iOS targets are added with
rustup). It signs with your own Apple developer team, found from the Apple Development
certificate in your keychain (`SERPIS_IOS_TEAM` chooses one), and keeps it in the untracked
`ios/Local.xcconfig`. A free Apple ID works (Xcode > Settings > Accounts); its apps run for 7
days, then run the script again. `--build-only` builds without a phone. The first time, the
phone needs Developer Mode (Settings > Privacy & Security) and to trust your developer profile
(Settings > General > VPN & Device Management). Then run `phone-pair` in serpis on the desktop
and scan its code with the Camera.

## Run

```sh
cargo run -p serpis-bin            # needs zig 0.16 on PATH (libghostty-vt is built from source)
```

Models, keys and defaults come from the same files as pi: `~/.serpis/agent/{models.json,auth.json}`,
falling back to `~/.pi/agent/`, plus the usual `*_API_KEY` variables. Your pi default model and
thinking level are picked up automatically. `chat-select-model` (`C-c C-m`) switches the current
chat's model. In the local model picker, Enter selects for this chat; Ctrl+S selects and also
sets `agent-model`, the default for new chats. Set `serpis.var.set("agent-model", "provider/model-id")`
in your config to keep a default across restarts.

## Keys (regular scheme, macOS)

| Keys | Action |
|---|---|
| `s-P` / `M-x` | run any command |
| `s-p` | switch buffer |
| `s-n` / `s-t` | new chat / new terminal (in the current buffer's project) |
| `s-O` | open a folder as a project (pick a known one, type a path, or Browse… for the system dialog) |
| `s-N` / `s-T` | new chat in a new git worktree (pick the branch it starts from) / new terminal |
| `s-b` / `s-e` | toggle the sidebar / search it |
| `s-r` / `C-c C-r` | resume a saved chat session (`chat-resume`) |
| `s-\` / `s-\|` | split right / below |
| `s-]` `s-[` `s-1..9` | move between windows |
| `s-w` / `s-W` | close window (the buffer stays; the last leaves the workspace empty) / kill buffer (and its windows) |
| `RET` / `S-RET` / `M-RET` | send / newline / queue follow-up |
| `ESC` or `C-c C-c` | abort the agent |
| `TAB` | fold/unfold the tool output at point |
| `s-D` | compare and review the current folder's changes (`diff-view`) |
| `s-,` | open `init.lua` (`M-x reload-config` applies changes; `config-auto-reload` on applies them on save) |
| `s-=` / `s--` / `s-0` | bigger / smaller / reset font size |

Fonts are set in `init.lua` with an installed family name or a font file, e.g.
`serpis.font.set({ mono = "Intel One Mono", sans = "Inter", mono_size = 14 })`, or picked with
`select-font` / `select-ui-font`. The defaults match t3code's: the system UI font (San Francisco on
macOS) and SF Mono. Variable fonts are set up the way browsers set them up: the optical size
follows the text size (`font-optical-size`), weights come from `font-sans-weight` /
`font-mono-weight`, bold and headings use `font-bold-weight`, and the font's own tracking table
spaces UI text (`font-tracking`). Markdown tables in chats render as aligned grids. Prompts (`M-x`, pickers) open as a floating command palette;
`minibuffer-style` = `"bottom"` puts them in the echo area, Emacs style. `chat-max-width` sets the
width of a chat's reading column, and `chat-measure` the longest line of an agent's prose in it
(70 characters by default; 45 to 75 read best), while code, tables and cards keep the whole column.

Chats' agents (serpis's own, Claude Code, Codex) come with a report skill (`skills/report`, kept
in the agent directory's `builtin-skills`, its text in their system prompt so they have it from
the start) and are told to end every task with a report written as it says: `Done`, `Partly done` or `Blocked` and the result first, then what needs you (each with a
recommendation), what changed, how it was checked and what wasn't, what's left; each claim saying
how it is known, short and plain, with no padding. A skill of yours named `report` is
used instead; `chat-report-skill` off, neither. A report ends work (code changed, commands run, a
bug tracked down, a review): questions, research, plans and ideas talked through get a
conversational reply. `examples/extensions/report-mode.lua` turns reports off for one chat
(`C-c ,` or the header's "no reports" pill), from its next message, without touching the
system prompt.

When an agent finishes a run, its last message is its report if it has the report shape or
80 words or more (`chat-report`, `chat-report-min-words`): it sits on its own surface, a size up
(`chat-report-scale`), under a header with its length and reading time, so it doesn't read like
the steps before it. Each theme has a color for it (`bg_report` in a palette; derived from its
colors otherwise: lifted in dark themes, outlined paper in light ones);
`chat-report-background` overrides it, or `"none"` puts a rule above the report instead.

A place in the code named anywhere in a chat (`src/queue.rs:142`, also `path:12-20` and
`path:12:5`: in the agent's text, your messages, thinking, or what a tool printed, such as grep's
or a compiler's) is a link: clicked, the diff page of the chat's folder opens on that line
(`diff-show-line`), or the file itself when it has no changes there.

To review what an agent wrote, select part of it: a bar beside the selection asks about it (`a`,
`chat-ask`) or asks for a change (`c`, `chat-comment`). The comment is written in the composer
under what it quotes; RET saves it to the chat's review (Send now sends just that one), shown
under what it is about (click to change it). The composer keeps its text box, with the review in
a row above it, and sending sends the review with what you typed, as one message. The review is
kept between runs, a comment half written included (`serpis.chat.review()` reads it). What the
message says besides your comments is in `chat-review-reply-instructions` (said first: reply with
a report, the changes under Changed; only while `chat-report-skill` is on),
`chat-review-question-instructions` and `chat-review-fix-instructions`. Each comment says where it
is as a place ("item 2 under "Needs you""), so the agent doesn't take it as a heading to reuse.

A review once sent shows as one in your message (each comment with what it quotes, where it is
as a link back, and what you wrote; a diff page's review the same, with the code and its
`path:line`), and its comments stay on the report, marked "sent", with a link to the agent's
answer once it quotes them; the quote in the answer links back. All of it is read from the
transcript, so it lasts as long as the chat.

A report can be challenged: Challenge on its header (`chat-report-challenge`) sets it up in the
composer, with the challenger's model (another vendor's listed first) and thinking, "default from
now on" (`chat-report-challenge-model`, `-thinking`: ticked when there is a default, unticked
there is none and challenges start on the chat's own model; kept between runs), and what you type
as a note to it; RET
starts it. A fresh agent, in a new worktree of the chat's checkout with its uncommitted work
copied in, is sent the report with the `challenge` skill (`skills/challenge`) and tries to prove
its claims wrong, running its checks again where it may (`chat-report-challenge-run`). The
header shows it running (Open chat, Stop), then how it went (Again). It records each finding
with a tool of its own (`challenge_finding`; `challenge_held` for a claim it couldn't break,
`challenge_proof` to answer "prove it"), which checks that the claim exists and the quote is the
report's own words and tells it what to fix if not; serpis's agent gets them as tools, a
challenger on Claude Code, Codex or Antigravity from `serpis-node mcp-challenge` over MCP, its
calls allowed without asking. A challenger without them (its machine's serpis-node older than
this) lists its findings in its report in the skill's shape instead. Each
finding goes to your review as soon as it is recorded, a draft under the claim it disputes,
marked confirmed (it ran something) or plausible (it read the code), with its evidence; claims
it couldn't break are marked held. On a
finding: click to add your note, dismiss it, or "prove it" (a plausible one): its challenger is
asked to show it by running something, and it comes back confirmed, or withdrawn and out of your
review (keep anyway puts it back). Sent, findings go first, under their own heading, and the
agent is asked to fix each or show why it is wrong. Scripts pass `{model, thinking, note}` to
start one at once. The worktree and branch are removed `chat-report-challenge-worktree-ttl`
seconds (1800) after it ends, once its chat is closed (`chat-challenge-keep` keeps them,
`chat-challenge-remove` removes them now, `chat-challenge-open` shows its chat,
`chat-challenge-stop` stops it). `serpis.chat.challenges()` lists a chat's challenges.

A report (or any session checkpoint) can also be put through a **Whiteboard Defense** (`chat-whiteboard`, `skills/whiteboard`): Defend on a report's header, `chat-whiteboard`, or `/skill:whiteboard` sets up a short, one-question-at-a-time check grounded in the actual `git diff`. It runs either **in the same chat** (keeps the prompt cache warm, remembers rejected alternatives, works on local or remote chats) or in a **fresh examiner chat** (`M-e`, optionally on another vendor's model via `M-v` / `chat-whiteboard-fresh-model` to avoid author blind spots; `chat-whiteboard-open` jumps back to it). The examiner works in the same checkout with its usual tools: it is told not to edit, but nothing stops it, unlike a challenge's worktree. Rather than quizzing line-level code trivia, the agent tests high-level ownership — why X over Y, failure modes, adversarial inputs, data structures, and invariants — in Defense (direct) or Socratic (guided) mode (`chat-whiteboard-mode`, `chat-whiteboard-questions`, `"auto"` by default so the agent sizes the count to the scope). Each answer gets a verdict (`SOLID`, `PARTIAL`, `GAP`, `MISALIGNED`, or `EXPLAINED`): a `MISALIGNED` verdict surfaces where the code does something different from what you expected and offers `Change code` (`chat-whiteboard-change`) alongside `Explain` (`chat-whiteboard-explain`), `Skip` (`chat-whiteboard-skip`), `End` (`chat-whiteboard-end`), and `×` (`chat-whiteboard-cancel`). Abandoned defenses auto-close when you move on to a new task report or normal conversation. If a defense finishes with `## Changes wanted`, a bar above the composer offers one-click `Apply changes` (or `Send to author chat` from a fresh examiner, `chat-whiteboard-apply-changes` / `chat-whiteboard-dismiss-changes`). After files in sensitive domains are edited (a word of the path such as `auth`, `jwt`, `migrations`, `mutex`, `billing` or `sandbox`, plus `chat-whiteboard-sensitive`), enough edits or distinct files accumulate (`chat-whiteboard-threshold`), or an agent flags a complex report with `**Whiteboard:** <reason>`, serpis shows a non-blocking checkpoint nudge above the composer (`chat-whiteboard-nudge`: `"auto"`, `"agent"`, or `"off"`), with `Defend`, `Not now` (`chat-whiteboard-dismiss`), and `PoC` (`chat-whiteboard-toggle-poc`, which silences nudges for throwaway PoC/experiment chats and displays a clickable `PoC` pill in the composer toolbar). `serpis.chat.whiteboard()` reads the state, and `chat-whiteboard-started` / `chat-whiteboard-finished` hooks fire as defenses run.

Mermaid diagrams (` ```mermaid ` blocks) in a chat are drawn as part of the page, not as a
picture: ariel-rs lays them out, and serpis paints the boxes, lines and text in its own font and
the theme's colors (`diagram.rs`). Flowcharts, sequence and state diagrams draw; a
flowchart too wide for the column is drawn top to bottom; a node under the mouse is lit with its
lines; copied, a diagram is its source. A block that can't be drawn stays as code, saying why.
Chats' agents also get a `diagrams` skill (`skills/diagrams`): when a diagram helps, and how to
write one that draws. `chat-diagrams` off: neither, and every block is code. A diagram is laid
out on a thread of its own, its code shown until it's done, and one still being written isn't
drawn; one of more than `chat-diagrams-max-lines` lines (300) stays code.

In a chat, the prompt and the transcript are separate: selections, edits, `gg` and `G` act on
the one that has focus. In vim normal state the prompt sits below the transcript: `k` on the
prompt's first line moves up into the transcript and `j` on its last line comes back down. Clicks,
jumps (`gw`), `C-k` / `C-j` and `C-c C-o` (`chat-toggle-focus`) switch too; `i`, `a`, `o` in the
transcript go back to the prompt.

With the mouse, in text, a chat's transcript and its prompt: drag to select, double-click for
a word, triple-click for its line, and click four times for everything.

`set-keybinding-scheme` switches to `emacs` or `vim` (or call `serpis.keys.scheme("vim")` in
`init.lua`). Vim works everywhere: in the chat transcript and prompt, in text buffers, and in
terminals, where normal state navigates the scrollback and edits the command line after the prompt
(`dw`, `ciw`, `A`, `p`, ...): edits are replayed to the program as keys, so they work in zsh, bash or
Claude Code's prompt. zsh gets OSC 133 prompt marks automatically; other shells fall back to
`terminal-prompt-regexp`. `<leader>` (`leader-key`, default `SPC`) starts vim normal-state
bindings and `C-w` is the window prefix. Page Up and Page Down scroll half a page in normal and
visual state, as `C-u` and `C-d` do (`vim-page-keys` = `"full"`: a page, as `C-b` and `C-f`).
Yanks copy to the system clipboard. Deletes and changes (`dw`, `dd`, `ciw`, `x`, `D`, ...) leave
it alone: what they remove stays in vim's own register for `p`, until something new is copied.
`vim-delete-to-clipboard` = `true` puts it on the clipboard too, like vim's
`clipboard=unnamedplus`.

In every scheme, word and line kills (Opt-Backspace, `C-w` in vim insert state, `M-d`, `C-k`) leave
the clipboard alone too. In the emacs scheme `C-y` (`yank-last-kill`) puts the last one back, or the
clipboard if something was copied since; Cmd-V always pastes the clipboard. `kill-to-clipboard` =
`true` copies kills as well. Cuts (Cmd-X, `kill-region`) always copy.

In terminals `C-c` is a prefix, as in Emacs: `C-c C-c` sends a real Ctrl-C, and a `C-c` followed by
an unbound key goes to the program as both keys (`prefix-passthrough-modes`,
`prefix-passthrough-timeout`). In vim insert state `ESC` follows `terminal-escape`: `"auto"` sends
it to full-screen programs (neovim, less, Claude Code) and leaves insert state at a shell prompt,
`"terminal"` always sends it, `"serpis"` always leaves insert state. `C-c C-z` cycles it for the
current terminal, `C-c ESC` does whichever ESC doesn't, and the header shows `ESC → program`
while ESC goes to the program.
Windows can also be split, closed and resized with the mouse (header buttons, draggable dividers).

## Previews in pickers

The buffer switcher (`s-p`), `kill-buffer` and `switch-to-hidden-buffer` preview the selected
buffer as it is now: a chat's transcript from its end, a terminal's screen, a text buffer where you
last were. Previewing is read-only. It never resizes a terminal, clears a chat's attention dot,
or changes a window or its history; ESC leaves everything as it was. `minibuffer-preview` says where it goes:

| Value | Where |
|---|---|
| `"auto"` (default) | beside the list when the frame is at least `minibuffer-preview-min-width` (1000) wide, else under it; in the window with `minibuffer-style` `"bottom"` |
| `"right"` | beside the list, in a wider palette (Telescope, fzf-lua); `minibuffer-preview-width` is its share |
| `"down"` | under the list (fzf's `--preview-window=down`) |
| `"window"` | in the focused window, at full size, until the prompt closes (consult) |
| `"off"` | no preview |

While a prompt is open, `C-/` shows or hides the preview, `M-/` moves it (right, down, window, off)
for that prompt, and `S-<down>` / `S-<up>` scroll it (a terminal's into its scrollback; a chat's or a text's
also with the mouse wheel). The preview
follows the selection once it has stayed put for `minibuffer-preview-delay` ms (50), so holding
`C-n` doesn't draw every buffer on the way. Lua pickers get one with `preview`:

```lua
serpis.minibuffer.read({
  prompt = "Note: ",
  candidates = notes,
  preview_layout = "down", -- optional, this picker only
  preview = function(path)
    local f = io.open(path); local text = f and f:read("a") or ""; if f then f:close() end
    return { title = path, text = text } -- or { buffer = id }, or nil
  end,
  on_accept = function(c) ... end,
})
```

## Sidebar: projects, worktrees and agents

The sidebar (`s-b`, or the button at the bottom left) lists every chat and terminal grouped by project (a repository's main
checkout) and by git worktree, each worktree with its branch and changes (`+added −removed`,
untracked, ahead/behind). Each buffer shows what it is doing: a spinner and the current step
while it works (`bash cargo test`, `thinking`), a yellow dot when an agent waits for you, a red
cross on errors. A buffer that finishes or starts waiting while you aren't looking gets a dot
until you open it. Project headers count working and waiting agents.

Chats work, and so do agents in terminals: programs in `agent-programs` (`claude`, `codex`, `pi`,
...) count as working while output flows or their title spins (`terminal-busy-title-regexp`),
and as waiting for you after `terminal-quiet-seconds` of quiet. Other commands work until they
exit.

`s-e` focuses the search: type to filter all buffers by name, title, project, branch, state
and (from three characters) content; arrows / `C-n` `C-p` pick, `RET` opens (focusing the window
that already shows it, on any workspace), `s-RET` opens in a split, `TAB` folds, `ESC` clears and
leaves. Hover buttons and right-click menus (`sidebar-buffer-menu`, `sidebar-project-menu`,
`sidebar-worktree-menu`) start chats and terminals in a project or worktree, create and remove
worktrees and kill buffers.

The buttons at the top of the sidebar, and those on a project's or worktree's row when you hover
over it, include Review changes (`±`), which opens `diff-view` for the current folder, or for that
row's project or worktree.

Pin high-priority chats from their sidebar hover button, right-click menu, or the `chat-pin`
command. They stay in a compact **Pinned** section above the project tree and remain there after
restart or after their buffer closes; opening a closed pin resumes its saved session. `pinned-chats`
opens a dashboard of the same shortcuts, and `pinned-chats-split` keeps that dashboard beside the
active chat. Slots are stable in pin order, so `chat-pin-open 1` opens the first one. Use
`chat-unpin` (or the row's ×) to remove a shortcut; the chat and its project remain untouched.

Every project can have any number of chats. `worktree-new-chat` (`s-N`) asks for a branch,
runs `git worktree add` under `worktree-directory` (default `~/.serpis/worktrees/<project>/<branch>`)
and opens a chat there; `worktree-remove` kills the worktree's buffers and removes it after
confirming (`worktree-delete-branch` decides about the branch). `project-add` pins a project so
it is listed with no buffers open. Chats are titled by their first prompt (`buffer-set-title`
renames).

From Lua: `serpis.sidebar.toggle/focus/query/items/selected/open`,
`serpis.chat.pin/unpin/pinned`,
`serpis.project.list/add/remove/repo/worktrees/new_worktree`,
`serpis.buffer.activity/set_activity/title/set_title`, and the hooks `buffer-activity-changed`
({buffer, name, kind, state, previous, detail, agent, attention}), `worktree-created` and
`worktree-removed`. For example, a desktop notification when an agent needs you:

```lua
serpis.hook.add("buffer-activity-changed", function(e)
  if e.attention then
    os.execute(string.format([[osascript -e 'display notification "%s" with title "serpis"']], e.name .. ": " .. e.state))
  end
end)
```

Buffers show the same name everywhere (sidebar, switcher, tabs, headers, the window title): a
chat's title, else a readable name like `Chat 2` or `Terminal`. Internal names (`*chat*<2>`) stay
as stable identifiers for scripts. The switcher (`s-p`) also finds a buffer by its kind, project,
branch or folder, shown beside the name: each typed word matches within one of them, orderless
style (`alpha term` is a terminal in `alphaproj`), and what matched lights up there.

Commands that need a folder take it as a parameter when scripted (`serpis.command.run("new-chat",
"~/src/app")`) and ask when run by hand: `project-open` (`s-O`, also the folder button in the
sidebar), `new-chat-in-folder`, `new-terminal-in-folder`, `project-add`, or `C-u` before `new-chat`
/ `new-terminal` in the emacs and vim schemes. The folder picker lists projects you have worked in and
the folders in your home folder; typed paths start from home (`src/app`, no `~/` needed) unless they
begin with `/`, `~` or `.`; and Browse… opens the system's folder dialog.

## The agent's instructions

Serpis's agent builds its system prompt when a chat starts, from:

- `SYSTEM.md` in the config directory (`~/.config/serpis`), in place of serpis's own prompt;
- `APPEND_SYSTEM.md` there, added to it, then the `agent-append-system-prompt` setting;
- `AGENTS.md` (or `CLAUDE.md`) in `~/.serpis/agent`, then in each folder from the root down to the
  chat's, as the project's instructions.

`agent-system-prompt-files` off ignores the two config-directory files. A chat keeps the prompt
it started with, so its prompt cache stays warm: `chat-refresh-context` picks up changes once, and
`agent-live-context` rebuilds the prompt for every message. Claude Code and Codex chats use their
own prompts and project-instruction files.

## Skills

Chats on serpis's own agent have skills the way pi has them (the Agent Skills format,
agentskills.io): a folder with a `SKILL.md` whose frontmatter names it and says when it applies.
The system prompt lists each skill's name, description and file, and the agent reads the file
when a task matches; `disable-model-invocation: true` keeps one out of that list. serpis's own
live in `~/.serpis/agent/skills`. Without that folder, pi's (`~/.pi/agent/skills`, and the paths
its `skills` setting adds) are used instead, so skills you made for pi work as they are
(`agent-skills-pi` = `false` leaves them out). Then the project's `.pi/skills`, `~/.agents/skills` and `.agents/skills` up to the
repository's root, and `agent-skill-paths`; the first of a name wins. `agent-skills-claude` adds
Claude Code's (`~/.claude/skills`), `agent-skills` = `false` turns them off.

`/skill:name what to do` sends a skill's instructions with the message, for when it should apply
for sure (the transcript shows what you typed); `C-c /` (`chat-select-skill`) picks one and starts
the message with it.

Claude Code chats have both: Claude Code's own skills (`~/.claude/skills`, its plugins), which
`claude` loads itself, and serpis's, listed in its system prompt the same way for it to load when
a task matches (`claude-code-skills`; those it already has under the same name are left out). The
list is read when a chat's `claude` starts: a running one keeps it, so a change to your skills
costs no restart (`claude-code-skills-restart` = `true` restarts it, resuming, to see them). In
them, `/skill:name` sends one of serpis's, and Claude Code's own you call as it does, `/name`.
serpis's own agent doesn't see Claude Code's skills (`agent-skills-claude` adds them).

Codex chats use the skills Codex finds itself (`~/.codex/skills`, the project's `.codex/skills`)
and also receive Serpis's skill list in their thread instructions, without those Codex already
has under the same name (`codex-skills`; `codex-skills-restart` restarts the app-server and
resumes the thread when that list changes). Antigravity chats do the same with its
`~/.gemini/config/skills` (`antigravity-skills`). `/skill:name` still expands a Serpis skill
explicitly.

## Notifications

When something you'd want to know about happens out of sight, serpis sends a desktop
notification; a click on it brings you back to that chat or terminal:

- a chat's turn ends, on serpis's own agent or Claude Code, here or on another machine ("Done in
  2m 14s: …" with the start of its reply), if it ran at least `notify-after` seconds (15);
- an agent waits for you: a permission, its questions, a plan to approve (at once);
- a run fails;
- a terminal's command finishes (after `notify-after`; `notify-terminals` = `false` stops it).

Always, by default; `notify-when` = `"unseen"` sends them only while serpis isn't the focused app
(or its window is hidden) or the buffer isn't on screen, `"away"` only while serpis isn't the
focused app. Some window managers (AeroSpace) hide windows without telling the app it lost focus,
which those two can't see. `notify-events`
picks among `"done"`, `"waiting"` and `"failed"`; `notify` = `false` turns them off,
`notify-sound` the sound. On macOS they come from Serpis.app when it is installed
(`scripts/install-macos.sh`), even when serpis runs from a terminal, and a click brings you back;
without it they show through AppleScript, and a click doesn't. Scripts send their own
with `serpis.notify(title, body, {buffer = ...})`, and the `notify` hook changes any (return
`{title = ..., body = ...}`) or drops it (`false`).

## Diffs and review

`s-D` (`diff-view`) compares the repository of the current buffer's folder, on whichever machine
it is. On a branch of its own it opens against the main branch, from where they forked, uncommitted
work and untracked files included: what a pull request would contain, plus what isn't committed
yet. On the main branch it opens on uncommitted changes. `d` picks anything else: uncommitted,
staged, unstaged, the last commit, any branch, another worktree, or a typed `a..b`, `a...b` or
`commit:rev`. A project's or worktree's right-click menu in the sidebar has it too (`Review changes`).

It compares tokens instead of lines, as difftastic does, with the grammars serpis highlights with:

- A renamed variable marks the name, not the line.
- Re-indenting a block or re-wrapping a call isn't a change: those lines dim, and `n` and `p` skip
  them. Spacing still counts inside strings, and for indentation where it is syntax (Python, YAML,
  Makefiles). `w` cycles `diff-whitespace`: `smart`, `hide` (they look unchanged), `exact`.
- As in JetBrains' viewer, lines that are alike sit across from each other, gaps are hatched, and
  lines that share little are shaded whole instead of marked word by word.
- An inserted function reads as the whole function, not the end of one and the start of the next.
- Blocks of `diff-move-min-lines` or more cut here and pasted there show as moved, in purple.

It works on tokens, not on a syntax tree as difftastic does: a change of nesting reads as tokens
added around unchanged ones. In return it knows every language with a grammar and never fails on
code that doesn't parse.

| Keys | Action |
|---|---|
| `n` `p` | next / previous change, on into the next file |
| `]` `[` `f` | next / previous file, or pick one |
| `j` `k` `J` `K` | move, extend the selection (the mouse: drag) |
| `h` `l` | the other side |
| `TAB` `x` | open the fold at the cursor, open or close them all |
| `s` `z` `b` | side by side or unified, wrap, the file list |
| `v` | mark viewed and go on (changing the file clears it) |
| `/` `y` `o` | search this file, copy the selection, open the file |
| `c` `a` | comment on the selected lines, or ask about them (or click or drag line numbers) |
| `e` `D` `R` | edit, delete, resolve the comment below the line |
| `C` | delete all the comments, after asking |
| `S` | send the review to the agent |

In the composer, `RET` is a new line, `s-RET` or `C-c C-c` keeps the comment, `C-c C-s` sends it on its
own right away, `M-k` switches between fix and question, and `ESC` drops it.

A review goes to the chat the page was opened from, or one you pick (`diff-select-target`), or a
new chat, or an agent in a terminal, where it is pasted at the prompt (`diff-review-terminal-submit`
presses Return too). Fixes and questions are sent apart, each with its file, line and code, and the
chat shows beside the page. While its agent works the review waits its turn
(`diff-review-while-running`). The page checks the repository every `diff-refresh-seconds`, so what
the agent changes shows up, and comments follow their code: when it is gone they move above the
file, marked outdated. The file list, the file's header and closed folders show how many comments
they hold.

A review waits until it is sent. Comments not sent yet, a comment still being written, what was
compared, the file showing and viewed marks are kept per worktree under `reviews/` in the config
folder: quit, come back, and `s-D` carries on where you stopped. Sent and resolved comments show
until the page closes and aren't kept.

The `vs <branch>` button compares with your local branch, not the remote's. A warning icon beside
it says when that branch is out of date, and hovering says by how much and whether to fetch or
pull. The page asks the remote with `git ls-remote` when it opens and every
`diff-upstream-check-seconds` (300) while on screen. That changes nothing in the repository and
never prompts: when the remote can't be reached, it goes by the last fetch, and the icon's text
says so. A branch following nothing is compared with `origin`'s of the same name. 0 turns this off,
and scripts read it from `serpis.diff.info().upstream`.

The other settings are `diff-view-style`, `diff-split-min-width`, `diff-wrap`,
`diff-context-lines`, `diff-file-tree`, `diff-tree-width`, `diff-default-source`,
`diff-base-branch`, `diff-open-in`, `diff-review-fix-instructions`,
`diff-review-question-instructions`, `diff-review-quote-lines` and `diff-review-focus`. Scripts have
`serpis.diff.open/info/files/comments/comment`, and the hooks `diff-comment-added`,
`diff-review-send` (return a string to replace what is sent, `false` to not send it) and
`diff-review-sent`. For example, a house rule on every review:

```lua
serpis.hook.add("diff-review-send", function(p)
  return p.text .. "\nCite the file and line in every answer."
end)
```

## Shell commands in chats

A command or lookup that goes well closes to one line when it finishes, so a run of them reads as a
list of what the agent did: `✓ Run the test suite   4 steps   12s`. That line is the agent's own
description of the command where it gave one, else the command. A click or `TAB` opens it to the exact
commands and everything they printed. What is running stays open with a spinner, its output live;
so do failures and what waits for your approval, and `edit` and `write` keep showing their diffs.
`chat-tool-compact` and `chat-tool-spinner` turn these off.

Usage and cache lines stay out of such a run: its total is in the composer, and the turn's last
message has its own. A call whose request missed the prompt cache shows `⚠` on its line, and
hovering the sign says why and what it cost.

A bash card shows a chain of commands (`cd x && make 2>&1 | tail; echo done`) a step per row, with
the operator joining each to the last in a gutter on the left, so you can read it at a glance and
see what depends on what. Its header counts the steps. Pipelines, loops, subshells, quotes and
heredocs stay whole, and a command that can't be fully understood shows as written. Only the
display changes: what runs is the command as written. Selected and copied, the rows still run the
same, with each operator at the end of its row.

On an open card, the steps stay in view above what it printed. Until opened, one shows `chat-shell-steps-shown` of them
(6, fewer if they run past 10 lines); opened, or waiting for your approval, all. `chat-shell-steps`
turns this off.

## Log

`log-view` opens the `*Log*` page: what serpis logs (also printed to the terminal it was started
from, as before), and the log of each connected machine's serpis-node, where its chats and their
agents run (Claude Code's included). A row a record, with when, how severe, where from and what;
a click opens one in full, and dragging selects what they say, across records too (`s-c`, `M-w` or `y`
copies it: `log-copy`; dragging past the end of a closed record takes all of it). `l` cycles the level shown (or the Errors · Warnings · Info · Debug
control), `/` searches, `f` follows the newest (scrolling up pauses, `G` follows again), `s` shows
the next machine's log, `c` clears, `q` closes. `log-level` says what is kept (`"debug"` for
more); `log-view-level` what shows first.

Extensions log with `serpis.log.info(text, fields)` (`error`, `warn`, `debug`, `trace` too):
`serpis.log.info("synced", {files = 3})` shows `files=3` beside it. In a node's config, they go to
that node's log. `serpis.log.records(after)` reads the log back.

## Jumping and copying (avy, hop.nvim, ninja)

`jump-word` (`M-g w`, vim `gw`), `jump-line` (`M-g l`), `jump-char` (`M-g c`), `jump-char-2`
(`M-g C`) and `jump-pattern` (`M-g /`) label targets in every visible window (text buffers, chat
transcripts and prompts, terminals) and jump to the one whose label you type; the nearest targets
get single keys. ninja copies instead of jumping, without moving the cursor: `s-g l` a line,
`s-g w` a word, `s-g h` a hash, `s-g u` a URL, `s-g q` a quoted string. Settings: `jump-keys`
(hop's by default; `"abcdefghijklmnopqrstuvwxyz"` for avy's), `jump-all-windows`, `jump-dim`,
`jump-label-colors`, `jump-single-candidate`, and `vim-g-commands` for vim's `g` keys. Lua:
`serpis.jump.run{regex = "...", group = 1, action = "goto" | "copy" | function(t) ... end}`.

## Sessions

Chats save themselves as they go, in pi's session format (JSONL, `~/.serpis/agent/sessions/`),
so serpis resumes pi's sessions and pi resumes serpis's. `chat-resume` (`s-r`, like `/resume`)
picks from the current project's sessions in `session-directory` and `session-directories` (pi's
`~/.pi/agent/sessions` by default), newest first, and continues the chosen one in place: new
messages append to the same file. `C-u s-r` lists every project. `chat-continue` resumes the latest
session of the project, `session-delete` removes one, and `chat-clear` starts a new one.

Chats left open come back after a restart (`session-restore-on-start`), and the sidebar lists each
project's latest closed sessions under it (`sidebar-recent-sessions`, click to resume). Its search
covers saved sessions too. A project you chat in stays listed (`project-remember`).
Branches and compactions written by pi are followed: the active branch is resumed, with the
compaction summary in place of what it replaced. `session-save` turns recording off.

From Lua: `serpis.session.list(fn)`, `serpis.session.resume(path, {show})`, `serpis.session.of(buffer)`,
`serpis.session.directory()`, and the hook `session-resumed` ({buffer, path, id, messages}).

## Windows and workspaces

Layout works like i3/sway. A window is a view onto a buffer, and closing it (`close-window`, `:q`)
closes it: the others take its space, and closing the last leaves the workspace empty (it offers
what to open, and what you open fills it). Nothing is shown in its place, and the buffer isn't
killed: hidden buffers stay in `switch-to-hidden-buffer`. Killing is separate
(`kill-current-buffer`) and closes the windows that showed the buffer, in any workspace, as an
app's do in i3 (`kill-buffer-closes-window` = `false` shows what they showed before instead). It
asks first when a terminal runs a program other than its idle shell (`confirm-kill-processes` /
`confirm-quit-processes`: `"running"`, `"always"`, `"never"`; the `kill-buffer-query` hook can
veto or approve). serpis starts on an empty workspace; `workspace-initial-buffer` names a buffer
new workspaces show instead.

Each workspace is a tree of containers holding any number of windows, laid out `splith`, `splitv`,
`tabbed` or `stacked`:

- `windmove-*` focuses along the tree (tabs with left/right), `window-move-*` moves the window:
  it swaps with a neighbor, enters the container next to it, or leaves its container, as in i3
  (vim: `C-w H/J/K/L`).
- `focus-parent` / `focus-child` select a whole container, so moves, closes and workspace moves
  apply to all of it.
- `layout-toggle-split`, `layout-tabbed`, `layout-stacked`, `layout-toggle-all`,
  `window-fullscreen-toggle`; dividers between any two windows drag, double-click evens them.
- Workspaces keep their live layouts: `workspace-1..9`, `workspace` (picker with preview),
  `workspace-move-window-1..9`, `workspace-back-and-forth`, `workspace-rename`. Settings:
  `workspace-display-names`, `workspace-auto-back-and-forth`, `workspace-move-follows`,
  `workspace-keep-empty`, `workspace-initial-buffer`.

With the mouse: drag a window header, a tab or a group's grip (`Alt`-drag a header for its whole
container) onto a window's edge to split there, onto its middle to group as tabs, onto a tab bar to
insert or reorder, or onto a workspace chip in the status bar (`+` makes a new one); `ESC` cancels.
Middle-click closes a header or tab, double-click a header for fullscreen, the wheel over a tab bar
switches tabs, and dividers drag. Right-click menus come from `window-menu` and `workspace-menu`,
lists of `{label, command, args}` entries you can change (`mouse-middle-click-closes`,
`mouse-double-click-fullscreen` and `mouse-drop-edge` tune the rest).

From Lua: `serpis.window.focus/move/layout/focus_parent/fullscreen/close/configuration`,
`serpis.window.list/place/place_tab` (what a drop does),
`serpis.workspace.switch/move_window/list/rename`, and the hooks `workspace-switched` and
`window-layout-changed`.

## Chats on any machine

Every chat runs in a node (`serpis-node`, one file, no GUI): one per machine and account, which
runs the agent, its tools, its LLM calls and its session file, with that machine's files and API
keys. The window only shows chats and sends what you type, chats on this machine included: their
node is started when serpis needs it (the `serpis-node` beside serpis, `local-node-binary`) and
keeps running when serpis quits, so a chat keeps going, and serpis on any other machine (or the
phone) that reaches this one can show it and drive it, live, while you watch it here.
`chat-resume` marks the chats that are open or running, wherever they run; picking one shows it.
Closing a chat's window leaves it running if it is working; an idle one nobody else is showing is
closed, its session kept. A rebuilt serpis restarts this machine's node on the new build once its
chats are idle.

The node runs the same `init.lua` and extensions as the window, for the chat's side of them: chat
hooks (`before-prompt`, `before-tool-call`, `assistant-message`, ...), agent tools written in Lua,
and settings; keymaps, commands and the UI do nothing there (`serpis.where` is `"node"` there,
`"window"` here). Settings this window changes go to this machine's node, and `reload-config`
reloads it too. Tools that need the window (`serpis_lua`, `serpis_api`, and Lua tools only the
window defines) are lent by each window to the chats it shows, wherever they run.

`machine-add` (or "Add a machine…" wherever serpis asks for a machine) adds one: it suggests
the hosts in your ssh config, your Tailscale machines, rayfish peers, machines on this network
that offer ssh and the ones used before, or takes any ssh destination (`me@10.0.0.5`,
`ssh://me@box:2222`, an EC2 name). serpis then logs in, and walks you through what stands in
the way: a host key it hasn't seen is shown by its fingerprint and, once you trust it, kept in
serpis's own `~/.serpis/known_hosts` (`remote-known-hosts`; ssh's own is read, never written,
and every login checks host keys strictly); a machine that doesn't take your key gets it with
`ssh-copy-id`, in a terminal where you type the password once (or the key goes on the clipboard,
or you log in as another account). Named, it is kept (`remote-machines`) and serpis installs its
node there. `machine-rename`, `machine-remove` and `machine-forget-host-key` (after a machine
was reinstalled) do the rest; each source of suggestions can be turned off (`machine-suggest-*`),
and the `machine-added` hook runs once one is added. `machine-remove` only takes a machine off
this desktop's list: nothing on the machine changes, and its node keeps running for anyone
else using it.

`phone-pair` pairs the iPhone app: it shows a code the phone's camera scans (the app opens). The
code carries the machines you share (as ssh reaches them) with the host keys trusted here, so the
phone trusts exactly those, and a pairing key each machine lets in for `phone-pair-minutes`, only
to run `serpis-node pair` (`restrict`, a forced command and an `expiry-time` in its
`authorized_keys` line). With it the phone offers its own key; the machine's node tells this
window, which asks you (showing the key's fingerprint, as the phone does), and once you say yes
the phone's key is added on every machine shared and the pairing key removed everywhere. The
phone never adds or configures machines itself.

"This machine" (`phone-pair local`) shares the desktop serpis runs on, so the phone drives the
chats this window shows. It needs ssh on here (Remote Login on macOS: System Settings › General ›
Sharing; the code says so when nothing answers) and an address the phone can use, which serpis
asks for once, offering this machine's Tailscale name and its name and address on this network
(`phone-pair-local-address` keeps it; set it to `""` to be asked again). Its host keys are read
from `phone-pair-local-host-keys`, its port from `phone-pair-sshd-config`.

Machines are ssh destinations: those added, `remote-hosts` (`serpis.var.set("remote-hosts", {"gpu-box",
"me@lab"})`, or `{name, host, env = {...}}` tables), plus the peers of your
[rayfish](https://github.com/rayfish/rayfish) networks (`remote-rayfish`), named
`host.network.ray`. With rayfish, `ray ssh on` and `ray ssh allow <network> <this machine> --user
<account>` on the other machine let serpis in by mesh identity, no keys needed; rayfish logs in
as the account the client asks for, so when a machine refuses yours serpis asks for the username
there, and keeps it (`remote-users`) once a login with it works; `"alice@box.net.ray"` in
`remote-hosts`, or `User` in `~/.ssh/config`, names it up front. serpis keeps no
credentials of its own: sshd, or rayfish, decides who gets in.

A chat's header shows its folder; clicking it (`chat-select-folder`) changes it, on the machine
it runs on, messages included. New chats and terminals start in the folder of the chat or terminal
you are in (`new-buffer-directory`).

The composer's machine pill (`chat-select-machine`) moves a chat to a machine and a folder there,
messages and all: here to a machine, back, or from one machine to another. It continues there as
the same chat (its id keeps provider caches warm), with that folder's instructions, and the machine
it left keeps its session, marked as moved. Only an idle chat moves. Its folder can come along ("Bring
<folder> with it"): a git repository as its current branch plus its uncommitted work (changes,
deletions, untracked files; ignored ones stay), made without touching its index, working tree or
refs, and checked out there with the work uncommitted again; any other folder as its files. A
carried folder keeps its identity: each machine remembers where it put it (`~/.serpis/carried.json`),
so it goes back to the folder it was in before, or came from, brought up to date in place. On a
machine it hasn't been on, beside a clone of the same repository at the same place in the home it
becomes a worktree of that clone; otherwise it goes to `remote-carry-directory`
(`~/.serpis/worktrees/{project}/{branch}`; `"~/{path}"` keeps the home's layout) or, for other
folders, `remote-carry-directory-plain` (`~/.serpis/carried/{project}`). Nothing there is lost:
changes made there since are stashed (`git stash list`), commits kept on a `serpis/kept/...`
branch, a changed plain folder moved aside, and the message says so. Or it continues in a folder already there. `chat-resume`'s
"every machine" scope (TAB to it, or `chat-resume-scope` = `"everywhere"`) lists the saved
sessions of this machine and of every other one together, newest first, each saying where it is;
one picked there resumes there. Sessions whose chat moved on aren't listed
(`chat-resume-show-moved`). Besides the pill, `remote-new-chat`, `remote-attach-chat` (chats running there), `remote-resume-chat`
(sessions saved there) and `remote-close-chat` do the rest, and `chat-select-model` lists that
machine's models. Closing such a chat's window only stops showing it. The sidebar groups them as
`folder · machine`, and they are shown again when serpis starts.

serpis installs its node (`serpis-node`, one file, no GUI) on a machine the first time it
connects: into `~/.serpis/bin` there, named by its SHA-256 and checked before every start. The
first machine of each system (Linux x86-64 or arm64, with glibc or musl; macOS) gets it then, once per build of its
sources, into `~/.serpis/nodes`. serpis asks the machine what it is first, so Alpine gets a musl
build and Debian a glibc one (`serpis-node system` shows the answer); a glibc older than 2.28, or
a machine that can't say, gets the musl build too, since it is static and starts anywhere. serpis
doesn't support 32-bit systems: connecting to one stops with an error saying so, on a 64-bit kernel
too, and nothing is downloaded or installed there. A released serpis downloads the node published with it
(`remote-node-releases`) and checks it against the checksums built into serpis. serpis run from
its source builds it with `scripts/build-node.sh` (anything but this Mac needs `cargo install
cargo-zigbuild` and `rustup target add <target>`, and says so). When it can't get one, a `serpis-node` already
installed there is used. `remote-deploy` turns installing off, and `remote-node-command` runs something else there. On the machine, the
node keeps its settings in `~/.serpis/node/settings.json` (the variables above, by name) and uses
models and keys from `~/.serpis/agent` or `~/.pi/agent` there. When it has none, serpis offers to
copy this machine's API keys, models.json and default model there (over the ssh connection, into
files only that account can read), adding only what it lacks; OAuth logins aren't copied, since
their tokens belong to one machine. `remote-setup` offers it any time, `remote-offer-setup` turns
the offer off. A machine's chats run the Lua config that machine has (`~/.config/serpis` there);
it isn't copied yet. `scripts/ssh-check.sh <host>`
runs a whole chat over real ssh in a throwaway directory there, with a mock model.

On a Mac, an icon in the menu bar shows while this machine's node or terminals run, because they
keep going after serpis quits. Its number counts the chats working right now, and its menu says what
is running, opens serpis, and has Quit Serpis, which closes the window (saving its session) and
stops the node and terminals. It asks first when chats are working or terminals are open: terminals
end, and chats come back when the node next starts. serpis's own `quit` only closes the window.
`Contents/Helpers/SerpisStatus.app/Contents/MacOS/serpis-status --quit`, inside the app, does the same
as the menu without asking.
`status-indicator` turns the icon off. It comes with the app, so a build run with `cargo run`
doesn't show one, and neither does a Mac reached over ssh.

A chat keeps going when its machine's node stops mid-turn (a crash, a reboot, a kill): when the
node starts again, the turn continues from what was saved, and the chat says so. A tool that was
cut off isn't run again (it may have done its work): its result says it was cut off, and the
model carries on from there. A turn cut off more than `chat-keep-going-limit` times in a row (2)
is parked instead, in case it is what stops the node. `chat-keep-going` turns this off (the
chat then waits for you), and each chat can choose for itself: the composer's `↻ Keeps going`
pill (`chat-toggle-keep-going`). Scripts hear of it through the `turn-cut-off` hook.

A node that isn't running is started by whatever connects to it next. For a chat to continue
after a reboot or a crash with nobody connecting (an agent working through the night),
`remote-install-service` installs the machine's node as a service (asking first): a systemd
user unit on Linux, a launchd agent on a Mac, which start it at boot (Linux: once `loginctl
enable-linger <user>`, with sudo where it asks, lets the user's services run without a login, which serpis says) and again
after a crash. `remote-uninstall-service` removes it.

## Codex

With the `codex` CLI installed and signed in, its models appear in `chat-select-model` as
`codex/gpt-...`. Serpis asks `codex app-server` for the current model catalog, including each
model's reasoning levels. A chat on one of those models runs through Codex's own harness, login,
tools, MCP servers, rules, sandbox and compaction. The result is still an ordinary Serpis chat:
the transcript, tool cards, diffs, session file, hooks, remote machines and phone all work the
same way.

Each chat keeps one app-server process and one Codex thread. The Codex thread ID is saved with
assistant messages, so reopening a Serpis session resumes Codex's stored thread. Switching an
existing chat to Codex sends the earlier conversation with the first turn. Text, images,
reasoning summaries, commands, file changes, MCP calls and web searches stream into the usual
Serpis entries. The context meter uses Codex's token count, and `chat-compact` asks Codex to
compact its thread.

Command, file-change and extra-permission requests wait on the tool card. Allow, Always and Deny
use the same keys and phone controls as Claude Code permissions. `before-tool-call` can block a
request first, and `tool-ask` can answer it. `codex-permission-prompts` can answer every request
with `ask`, `allow` or `deny`. `codex-approval-policy` defaults to `on-request`; set it to an empty
string to inherit Codex's config. `codex-sandbox` can override the sandbox, while `codex-args`,
`codex-env` and `codex-path` control how app-server starts. Each remote machine uses its own Codex
installation and login.

Messages sent while Codex works use `turn/steer`; follow-ups start after the current turn.
Stopping sends `turn/interrupt`. Reasoning levels include `ultra` when the selected model offers
it.

`codex-status` shows the signed-in account, ChatGPT plan-limit windows and reset times, available
credits and account token activity reported by `codex app-server`. It asks the current chat's
machine, or this machine when there is no current remote chat. The page's `g` refreshes it and `q`
closes it. API-key and cloud-provider accounts still show their authentication type; status fields
that only ChatGPT-backed accounts provide are marked unavailable.

## Claude Code

With the `claude` CLI installed and logged in, its models show up in `chat-select-model` as
`claude-code/opus`, `claude-code/sonnet`, ... (the list your account offers, asked from `claude`
itself). A chat on one of them runs its turns through Claude Code, with its harness, tools,
permission rules, compaction, MCP servers and login, so a Claude subscription pays for it. It is
still an ordinary serpis chat: the same transcript, tool cards and diffs, session files, resume,
hooks, sidebar, other machines (each with its own `claude`) and the phone. One `claude` process
serves a chat, and its session id is the chat's, so resuming the chat resumes Claude Code's
session. Switching a chat to Claude Code midway hands it the conversation so far. Its tools are
shown under serpis's names where they match (`Bash` is `bash`, `Edit` is `edit` with its diff);
its todo list and plans get cards of their own. Thinking levels are its `--effort` levels, and
`chat-compact` sends `/compact`.

When it asks permission (an edit, a command its rules don't allow), the tool's card shows what
it wants to do and waits, and a bar above the composer offers Allow (`C-c C-y`), Always
(`C-c C-a`: what Claude Code suggests, such as "edits in this session") and Deny (`C-c C-d`;
`chat-deny` with a reason tells it why). The chat keeps waiting on its machine until someone
answers, from any window. `before-tool-call` handlers can block it first, and `tool-ask` handlers
can answer for you (return `"allow"`, `"always"`, `"deny"` or `{deny = "why"}`);
`claude-code-permission-prompts` = `allow` or `deny` answers every prompt the same way.

Its multiple-choice questions (AskUserQuestion, and Codex's and Antigravity's the same way) are
answered in a form above the composer, one at a time: click an option or pick it with `M-1`…`M-9`
(one of a single choice goes on to the next question), or type an answer of your own in the
prompt; `RET` (Next, then Submit) goes on, `M-p` (Back) goes back, and `C-c C-d` (Skip) lets it
go on without. `serpis.chat.answering()` says where the form is. On the phone they are a form. Scripts answer with
`chat-answer-questions` given `{["Which color?"] = "Blue"}`, or from a `tool-ask` handler
returning `{answers = {...}}`. When prompts aren't asked (`allow`, `deny`), it is told to ask in
its reply instead.
`claude-code-permission-mode`, `claude-code-args` and `claude-code-path` set the rest.
`cargo run -p serpis-chat --example claude_code_smoke -- <dir> <prompt>` tries it headless.

While it thinks, its reply says so (`Thinking… · ~1.2k tokens`, its own estimate); its thinking
itself comes summarized (`claude-code-thinking-display`) and shows as any chat's does. A message
sent while it works goes to it at once and is taken in at its next step, in the same turn, as
in its own prompt (shown queued until then); `chat-send-follow-up` still waits for the turn to
end. A plan it asks to carry out (plan mode) waits on its card: `C-c C-y` approves it (it goes
on asking before edits), `C-c C-a` approves it accepting edits, `chat-approve-plan` picks any
mode, and `C-c C-d` (Keep planning) asks what should change. A resumed chat keeps its mode, its
subagents' steps, how its background work ended, and why it went on by itself.

Its permission mode shows in the composer the way its own prompt line shows it
(`⏵⏵ auto mode on`, `⏸ plan mode on`, `⏵⏵ accept edits on`), on the phone too. `S-TAB` cycles
through `claude-code-permission-mode-cycle` (default, accept edits, plan, auto) and a click on it
picks any mode (`chat-select-permission-mode`); the switch is immediate, with no restart, and
when Claude Code changes mode itself (edits allowed for the session, a plan approved) the chat
follows. New chats start in `claude-code-permission-mode`.

Work it runs on the side shows as it goes, as many at once as it starts. A background shell
(Bash with `run_in_background`), a monitor or an agent keeps a live status on the card that
started it (`● in background`, then how it ended), and the composer counts what is running by
kind, as Claude Code does (`· 1 shell · 1 monitor`). A click on that count (`chat-show-task`)
opens the work's card in the transcript, with what it has printed; `C-c C-k` (`chat-stop-task`)
stops one. Both ask which when several run. When such work finishes after the turn, Claude Code takes a turn of its own to act on
it, and the chat runs that turn like any other: shown with what started it, recorded, stoppable.
A subagent's steps (its commands, edits and answer) show inside its Agent card, live, even
when it runs in the background. Stopping or closing a chat ends everything its `claude`
started: what it runs is sent SIGTERM (so scripts clean up), then SIGKILL after a moment.

A command (or subagent) it waits on can move to the background, as Ctrl+B does in its TUI:
`C-c C-b` (`chat-background-task`; its card says so) returns its call and the turn goes on while
it runs, as any background shell. The phone has a Background button for it.

What its commands print shows on their cards as they run, background ones and those it waits
for: the last `chat-task-output-lines` lines (8; open the card for the last 40), as plain text,
with how much it printed in all. serpis reads it every `claude-code-task-output-interval`
milliseconds (1000; 0 turns it off), as Claude Code's own `/tasks` view does, and once more when
the command ends; the phone shows the same.

The composer's context meter (all chats) shows how full the context is, for a Claude Code chat as
Claude Code counts it (its window, its system prompt and tools), with a tick where it compacts by
itself; it turns yellow as it gets close, and its tooltip says by how much. Claude Code
compacting (by itself, or with `/compact`) shows as compacting, then a note in the transcript
where it happened (`Compacted by itself: 155.0k → 21.0k tokens`), kept when the chat is resumed.

The commands an agent runs, serpis's own or Claude Code's (and `claude` itself), have
`SERPIS_AGENT=1` in their environment, beside `SERPIS_SESSION_ID`; your own terminals don't. A
shell config can tell them apart, e.g. in `~/.zshrc`:

```zsh
if [[ -n $SERPIS_AGENT || -n $CLAUDECODE ]]; then
  unsetopt nomatch equals          # globs and "=word" as bash reads them
else
  alias rm='rm -i' cp='cp -i' mv='mv -i'
fi
```

`claude-code-usage` shows your subscription's usage as Claude Code's `/usage` reports it, in a
page of its own: the current five-hour session and the week (and any per-model weeks), each with
a bar that turns yellow and then red as it fills and when it resets, extra usage, where the week
went, and Claude Code's advice from the machine's last week of transcripts
(`claude-code-usage-advice` = `false` skips that scan). `g` asks again, `q` closes it. It asks the current chat's
machine, else this one (or the machine you name), and nothing reaches a model. Scripts get the
same answer from `serpis.agent.claude_code_usage(function(usage, err) ... end, {machine = ...})`.

Usage limits show where you work. When Claude Code warns that the account is close to one, the
composer says how close (`⚠ 85% of session limit`; a click opens `claude-code-usage`). When a
turn is refused at one, a bar above the composer says which limit, when it resets, and that the
chat goes on by itself then: its machine's node sends `claude-code-limit-continue-prompt`
(`claude-code-limit-continue-delay` seconds after the reset), so this machine can sleep, and a
node restarted meanwhile still does it. The bar's button, or `chat-toggle-continue-after-limit`,
makes it wait for you instead (`claude-code-continue-after-limit` = `false` makes that the
default); anything you send before the reset goes at once. The phone shows the same. Scripts
see it in `serpis.chat.info()` (`limit`, `continues_at`) and the `usage-limit` hook.

## Terminals on any machine

A terminal on this machine is a child of the window, on a PTY of its own: the quickest it can
be. Terminals on other machines run in that machine's terminal host (`serpis-node terminals`), a
process of its own beside the node, so a new serpis build never takes a shell with it: they keep
running when serpis quits, and the next serpis shows the ones that were shown
(`session-restore-on-start`), with what they printed and their screen as it is; killing a buffer
ends its terminal. `terminal-persistent` runs this machine's terminals that way too.

`remote-new-terminal` opens one on another machine (pick the machine, then a folder there),
`new-terminal` in a chat or terminal on another machine opens it there, in its folder
(`terminal-follow-machine`; `chat-follow-machine` does the same for `new-chat`), and `terminal-attach` shows one no buffer shows. Everything about a
terminal goes over the connection the window has to its machine's node anyway, bytes included,
and a dropped one is attached again with the machine. What runs in it (for the sidebar's
activity) is asked of its machine every `terminal-poll-seconds`. A terminal runs with the home
and shell its node has, and its zsh gets serpis's prompt marks (`terminal-shell-integration`).

## Images

- **Chats**: paste an image (Cmd-V with a screenshot on the clipboard) or drop image files on a chat:
  they wait in the composer as thumbnails (× removes one) and go with the next message, if the model
  takes images. Images show in your messages, in tool results (`read` on an image) and in resumed
  sessions. Other dropped files go into the prompt as paths. Lua: `serpis.chat.attach(buf, path)`.
- **Terminals**: programs can show images with the Kitty graphics protocol (`kitten icat`, yazi's
  previews, anything using Unicode placeholders), drawn from libghostty's image store. Pasting an
  image saves it as a PNG under `$TMPDIR/serpis-pastes` and pastes its path, which Claude Code and
  others attach; dropped files paste their paths. Ctrl-V still reaches the program (Claude Code reads
  the clipboard itself). `terminal-image-storage-mb` sets the memory per terminal (0 turns it off).

## Extend

- **Lua** (LuaJIT): `~/.config/serpis/init.lua` (created on first run with examples), plus one file per
  extension in `~/.config/serpis/extensions/` (`name.lua` or `name/init.lua`), loaded after it.
  `reload-config` reloads them all, as does saving any of them with `config-auto-reload` on. Commands, keymaps, hooks, settings, buffers, windows, chats (model,
  usage, abort, session entries) and agent tools; the reference is `crates/serpis/src/extend.rs`. See
  `examples/extensions/` for ports of pi's max-money and model-presets extensions, and `checklist`,
  a list to tick off before starting a task and before shipping it, from a pill in a chat's header. One rule keeps
  prompt caching working: hooks and tools may block or add, never rewrite what a chat already sent
  (earlier messages, the system prompt, tool definitions), or every turn rewrites the cache.
  `serpis.chat.cache` and the `cache-miss` hook show what an extension does to it.
- **From a chat**: agents can extend serpis while it runs, like pi's agents write pi extensions.
  `serpis_api` gives them the guide and the reference (plus the commands, settings and hooks defined
  right now); `serpis_lua` runs Lua in the editor to load, test and inspect what they wrote. Hide
  them with `agent-disabled-tools`.
- **Rust**: a `dylib` crate depending on `serpis`; see `examples/plugins/hello`. Put the built library in
  `~/.config/serpis/plugins/` and it is loaded at start and on `reload-config` (on rebuild too, with
  `config-auto-reload` on). Plugins get `&mut Editor`:
  they can define buffer kinds, agent tools, interceptors, anything the built-ins do. They must be
  rebuilt against the serpis they run in (stale builds are refused, not crashed).

## Layout

```
crates/serpis-ai      pi-ai port: model catalog, auth, API adapters, streaming
crates/serpis-agent   agent loop + tools (read, bash, edit, write, grep, find, ls, web_search)
crates/serpis         editor core (dylib): buffers, windows, keymaps, Lua, plugins, UI, packages
crates/serpis-bin     the `serpis` binary
crates/serpis-chat    a chat without a window: conversation, agent, session, cache bookkeeping
crates/serpis-proto   what nodes and their clients say to each other
crates/serpis-node    the node: runs a machine's chats and their Lua; `serpis-node agent` for ssh
tests/ui              scripted UI tests (scripts/ui-test.sh)
docs/PLAN.md          design and roadmap
```

## Release

Set the new version in `Cargo.toml`, commit it, then push a tag naming it:

```sh
git tag v0.2.0 && git push origin v0.2.0
```

`.github/workflows/release.yml` refuses a tag that doesn't match `Cargo.toml`. It builds `serpis-node`
for Linux x86-64 and arm64 with glibc and with musl (each run on Ubuntu, and on Debian 10 or Alpine,
before anything is published) and for macOS arm64 and x86-64, builds `Serpis.app` with those nodes'
checksums inside it, packs it into a disk image (`scripts/make-dmg.sh`), and publishes all of them with a `SHA256SUMS` file as a GitHub release.

## Test

```sh
cargo test                 # unit tests
scripts/ui-test.sh         # drives a real window: vim grammar, emacs keys, terminal, layout, workspaces, sidebar, sessions
scripts/ui-test.sh --narrow  # the same at 760x560, however big the window is
scripts/promo/build.sh     # the promo video, from a scripted run (scripts/promo/README.md)
scripts/report-eval.sh     # agents' reports with each variant of the report skill, on real tasks (costs money: evals/report/README.md)
```

Every UI test also checks that no controls overlap or spill out of their place. These are
the composer's pills and labels and a window header's title, badges and buttons, checked in
every frame of the test. Your window manager decides the window's size, so a normal run
covers whatever size you happen to have, and `--narrow` always covers a cramped one.
