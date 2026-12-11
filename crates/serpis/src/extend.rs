//! Serpis extending itself: agent tools that run Lua in the live editor (`serpis_lua`) and
//! read its API (`serpis_api`), so an agent in a chat can write, load and test extensions the
//! way pi's agents write pi extensions. Also the reference for the Lua API (`LUA_API`, checked
//! against the real `serpis` table by a test) and for hooks.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use futures::FutureExt;
use mlua::{Function, LuaSerdeExt, MultiValue, Value as LuaValue};
use serde_json::{Value, json};

use crate::editor::{BUILTIN, Editor, MainSender, buffer_id_to_u64};

/// Every function (and constant) in the `serpis` table except `serpis.debug.*` (for tests):
/// (name, signature and what it does).
pub const LUA_API: &[(&str, &str)] = &[
    // Core.
    ("serpis.version", "string: serpis's version."),
    ("serpis.config_dir", "string: the config directory (init.lua, lua/, extensions/)."),
    ("serpis.where", "string: \"window\" here. A machine's node runs the same config with \"node\": chat hooks and agent tools take effect there, window parts (keys, commands, the UI) do nothing there."),
    ("serpis.message", "(text): show a message in the echo area (and *Messages*)."),
    ("serpis.error", "(text): show an error."),
    ("serpis.notify", "(title, body?, {buffer?}): a desktop notification (notify-backend); a click on it brings serpis to `buffer`. Goes through the notify hook like serpis's own."),
    ("serpis.log.error", "(text, fields?): log an error as `lua`: in the *Log* page (log-view) and the terminal serpis was started from. `fields`, a table, show beside it. In a node's config, its node's log."),
    ("serpis.log.warn", "(text, fields?): log a warning (serpis.log.error)."),
    ("serpis.log.info", "(text, fields?): log a record (serpis.log.error)."),
    ("serpis.log.debug", "(text, fields?): log a debug record: kept when log-level is \"debug\" or \"trace\"."),
    ("serpis.log.trace", "(text, fields?): log a trace record: kept when log-level is \"trace\"."),
    ("serpis.log.level", "(level?): what is kept of serpis's own log (log-level: error, warn, info, debug, trace), set when given; the level now."),
    ("serpis.log.records", "(after?): the log kept here, oldest first: {seq, time = unix ms, level, target, message, fields = {{name, value}}}, after record `after`."),
    ("serpis.reload", "(): reload the whole Lua config now (init.lua and extensions); errors become messages."),
    ("serpis.defer", "(ms, fn): run fn once after ms milliseconds on the UI thread."),
    ("serpis.time", "(): the wall clock in seconds, to the microsecond (to time things)."),
    ("serpis.schedule", "(fn): run fn at the start of the next tick."),
    // Commands.
    ("serpis.command.define", "(name, fn(args), doc?): define an M-x command; args.params holds the parameters it was run with, args.prefix the C-u argument."),
    ("serpis.command.run", "(name, ...params): run a command; errors are raised."),
    ("serpis.command.list", "(): every command's name, sorted (serpis_api topic \"commands\" has their docs)."),
    // Keymaps.
    ("serpis.keymap.set", "(map, keys, cmd | fn): bind keys (\"C-c a\", \"s-k\", \"<leader> b\") in a keymap: \"global\", a major mode (\"chat\", \"terminal\", \"text\"), a minor mode (\"vim-normal\", \"vim-insert\") or \"minor:major\"."),
    ("serpis.keymap.unset", "(map, keys): remove a binding."),
    ("serpis.keymap.list", "(map): {keys = command} in a keymap."),
    // Hooks.
    ("serpis.hook.add", "(name, fn(payload)): run fn on an event (see the hooks topic); some hooks act on what fn returns."),
    ("serpis.hook.run", "(name, payload?): run a hook (your own events too); returns the handlers' non-nil results."),
    // Settings.
    ("serpis.var.get", "(name): a setting's value."),
    ("serpis.var.set", "(name, value): change a setting (runs variable-changed). Set by the config, it lasts while the config sets it; set any other time, until reset or restart, also over a reload. nil resets it."),
    ("serpis.var.reset", "(name): drop what was set: back to its default."),
    ("serpis.var.info", "(name): {value, default, origin = \"default\" | \"config\" | \"live\", doc, defined}, or nil."),
    ("serpis.var.define", "(name, default, doc?): define a setting. Its default follows the file on each reload; a value that was set stays over it."),
    // Buffers (ids are numbers; nil means the current buffer).
    ("serpis.buffer.current", "(): the current buffer's id."),
    ("serpis.buffer.list", "(): every buffer as {id, name, kind}."),
    ("serpis.buffer.name", "(id?): its name."),
    ("serpis.buffer.title", "(id?): its display title (a chat's first prompt, a terminal's program)."),
    ("serpis.buffer.set_title", "(id?, title | nil): override the title (nil restores the default)."),
    ("serpis.buffer.kind", "(id?): its major mode: \"chat\", \"terminal\", \"text\"..."),
    ("serpis.buffer.modes", "(id?): its active minor modes."),
    ("serpis.buffer.add_mode", "(mode, id?): enable a minor mode (its keymap applies)."),
    ("serpis.buffer.remove_mode", "(mode, id?): disable a minor mode."),
    ("serpis.buffer.create", "(kind, name?, params?): create a buffer (\"chat\" takes {cwd}, \"terminal\" {cwd, command}, \"text\" {text}); returns its id."),
    ("serpis.buffer.show", "(id): show it in the focused window."),
    ("serpis.buffer.kill", "(id?, {confirm = true}?): kill it; with confirm, ask like kill-buffer does."),
    ("serpis.buffer.exists", "(id): whether it is alive."),
    ("serpis.buffer.by_name", "(name): the id of the buffer called name, or nil."),
    ("serpis.buffer.hidden", "(): buffers no window shows."),
    ("serpis.buffer.directory", "(id?): its working directory."),
    ("serpis.buffer.machine", "(id?): the machine its work runs on (a chat or terminal elsewhere), nil for this one."),
    ("serpis.buffer.process", "(id?): nil, or {running = false} or {running = true, program} for terminals and chats."),
    ("serpis.buffer.activity", "(id?): what the sidebar shows: {state, detail, program, attention, seconds}."),
    ("serpis.buffer.set_activity", "(id?, {state, detail} | nil): override that (state: \"idle\", \"working\", \"waiting\", \"error\", \"done\")."),
    ("serpis.buffer.text", "(): the focused buffer's text (a chat's: its transcript, then its composer)."),
    ("serpis.buffer.line", "(n): line n (1-based) of the focused buffer."),
    ("serpis.buffer.cursor", "(): line, col (1-based) of the focused buffer's cursor."),
    ("serpis.buffer.set_cursor", "(line, col): move it."),
    ("serpis.buffer.region", "(): the focused buffer's selected text (a mouse selection, a vim visual one, an Emacs region), or nil."),
    ("serpis.buffer.insert", "(text): insert at the cursor, as if typed."),
    ("serpis.buffer.visible", "(): first and last line on screen (1-based)."),
    ("serpis.buffer.highlight", "({line, col}, {line, col}, {duration = ms, face = name}?): flash a range (end exclusive)."),
    ("serpis.buffer.set_local", "(key, value): a buffer-local setting for the current buffer."),
    // Chats (buf: a chat's buffer id; nil = the current buffer; in serpis_lua, CHAT is your own chat).
    // In a node (a chat's own hooks and tools), a chat is its id there, and nil is the chat whose
    // hook or tool is running. Reads see the chat as its node last said; actions are sent to it.
    ("serpis.chat.list", "(): every chat as serpis.chat.info returns it."),
    ("serpis.chat.info", "(buf?): {buffer, model = \"provider/id\", thinking, running, compacting, usage, context = {used, window, percent}, title, cwd, session = path | nil, session_id (the chat's id on its machine), machine = name | nil (where it runs, when not here), keep_going (a turn its node's stopping cut off continues), permission_mode = mode | nil (a Claude Code chat's), background (how many tasks run in the background), limit = {status = \"allowed_warning\" | \"rejected\", kind, utilization, resets_at} | nil (a Claude Code usage limit it is close to or stopped at), continues_at = unix seconds | nil (when, stopped at one, it goes on by itself)}."),
    ("serpis.chat.usage", "(buf?): the whole session's {input, output, cache_read, cache_write, total_tokens, cost} (cost in dollars, every message so far)."),
    ("serpis.chat.cache", "(buf?): the prompt cache: {hit_rate (share of prompt tokens read from the cache), state (\"warm\", \"cold\" or nil before anything was cached), left (seconds until it expires), misses = {{cause, text, tokens, cost}}} (newest last)."),
    ("serpis.chat.running", "(buf?): whether its agent is working."),
    ("serpis.chat.pin", "(buf?): keep a persistent shortcut to the chat in the sidebar and pinned-chats buffer; returns whether it was newly pinned."),
    ("serpis.chat.unpin", "(buf?): remove its persistent shortcut; returns whether one was removed."),
    ("serpis.chat.pinned", "(): ordered persistent shortcuts, each with machine, id, buffer, title, project, state, detail, attention, seconds and available; closed saved chats have no buffer."),
    ("serpis.chat.abort", "(buf?): stop its agent (from the chat's own hooks, in its node, at once: no further model request or tool runs)."),
    ("serpis.chat.set_model", "(buf?, \"provider/model-id\"): switch its model; raises when unknown or the provider has no credentials."),
    ("serpis.chat.set_thinking", "(buf?, level): off, minimal, low, medium, high, xhigh, max (clamped to the model)."),
    ("serpis.chat.attach", "(buf?, path): attach an image file (png, jpeg, gif, webp, bmp) to the chat's next message; raises when it isn't an image."),
    ("serpis.chat.attachments", "(buf?): images waiting for the next message: {name, width, height, mime}."),
    ("serpis.chat.transcript", "(buf?): the transcript's text as shown (on screen or not)."),
    ("serpis.chat.zoomed_image", "(buf?): the image shown enlarged over the chat (a click on one opens it): {w, h} in pixels, or nil."),
    ("serpis.chat.can_retry", "(buf?): whether the chat's last turn failed (a provider error its retries didn't outlast, a stop) and can be sent again."),
    ("serpis.chat.retry", "(buf?): send the chat's failed turn again, as it was (chat-retry)."),
    ("serpis.chat.review", "(buf?): the chat's review of what the agent wrote: {comments = {{id, entry, quote, label, text, kind = \"question\"|\"fix\", state = \"draft\"|\"sent\"}}, drafts, writing = {quote, label, kind, text, id}?}. Comments start from a selection (chat-ask, chat-comment), are saved as you read (kept between runs) and go with your next message."),
    ("serpis.chat.challenges", "(buf?): the challenges of its reports (chat-report-challenge), oldest first: {{id, entry, challenger (its chat's id), challenger_buffer, model, worktree, branch, running, findings, held = {claims}, error, keep, removed_in = seconds | nil}}."),
    ("serpis.chat.answering", "(buf?): the agent's questions being answered in the composer, or nil: {question (shown, from 1), count, picks = {option numbers}, text (typed answer), questions}."),
    ("serpis.chat.whiteboard", "(buf?): the chat's Whiteboard Defense state (chat-whiteboard): {poc, active = {entry, mode, total, question, verdicts, last_verdict}?, completed = {{entry, summary_entry, outcome, verdicts, changes_wanted}}, fresh_runs = {{entry, examiner, model, mode, questions, outcome}}, pending_changes = {summary_entry, items, author_chat}?, nudge = {entry, reason, agent_suggested, edits, files, tools, sensitive}?, form = {entry, mode, questions, fresh, model, focus}?}."),
    ("serpis.chat.prompt", "(buf?, text): send text as if typed (a running agent is steered)."),
    ("serpis.chat.append", "(buf?, type, data): add a custom entry to its session file (pi's `custom` entries); kept when the session is resumed."),
    ("serpis.chat.entries", "(buf?, type?): its custom entries' data (of one type), oldest first; restored on resume, so use them for per-chat state."),
    // Agent.
    ("serpis.agent.tool", "({name, description, parameters = JSON schema, execute = fn(args) -> string | {text, is_error}}): give agents a tool (runs in the chat's node, on its thread; keep it quick). A tool only this window defines is lent to the chats it shows and runs here."),
    ("serpis.agent.prompt", "(text): send text to the current chat."),
    ("serpis.agent.model", "(\"provider/model-id\"): the default model for new chats (agent-model)."),
    ("serpis.agent.models", "(): every known model as {spec, provider, id, name, reasoning, configured}."),
    ("serpis.agent.find_model", "(\"provider/model-id\"): that model (as in models()) or nil."),
    ("serpis.agent.reload_models", "(): re-read models.json and auth.json."),
    ("serpis.agent.claude_code_usage", "(function(usage, err), {machine = \"box\", advice = false}?): Claude Code's /usage on that machine (this one by default): {subscription_type, rate_limits = {five_hour, seven_day, ... = {utilization, resets_at}}, behaviors}, as its CLI answers; advice defaults to claude-code-usage-advice."),
    ("serpis.agent.codex_status", "(function(status, err), {machine = \"box\"}?): Codex account, rate limits and token activity on that machine (this one by default), as app-server reports them."),
    ("serpis.agent.antigravity_usage", "(function(usage, err), {machine = \"box\"}?): Antigravity's /usage quota groups and buckets on that machine (this one by default), as agy reports them."),
    // Sessions.
    ("serpis.session.list", "(fn(list)): saved sessions, newest first ({path, id, cwd, project, name, title, first_prompt, last_prompt, messages, model, seconds}); fn runs when the background scan is done."),
    ("serpis.session.resume", "(path, {show = false}?): load a session into a chat; returns its buffer id."),
    ("serpis.session.of", "(buf?): the session file a chat records to, or nil."),
    ("serpis.session.directory", "(): where new sessions are saved."),
    // UI.
    ("serpis.ui.status", "(name, fn(buf) -> string | nil): a segment in the status bar (buf: the focused buffer)."),
    ("serpis.ui.header", "(name, fn(buf) -> string | nil, {command?}?): a segment in every window's header (buf: that window's buffer); a click on it runs `command`."),
    ("serpis.minibuffer.read", "({prompt, candidates = {string | {label, value?, detail?, checked?, section?, fields?}}, initial?, require_match?, sort?, frecency = category?, on_accept = fn({value, input}), on_select?, on_cancel?, on_toggle = fn(value)?, search?}): ask with completion; with `frecency`, picks are remembered and rank higher next time. `checked` draws a checkbox and `section` a heading above the first of each; `fields` (strings) also find a candidate when typed, each word within one of them, highlighted in `detail` where it shows. With `on_toggle`, RET and clicks call it and the prompt stays open (the keyboard-quit command closes it, set_candidates updates it). `search = false` has no search field: SPC does what RET does, j and k move. `preview = fn(value)` previews the selected candidate (where minibuffer-preview says, or `preview_layout` = \"right\" | \"down\" | \"window\" | \"off\" for this picker): it returns `{buffer = id}` to show a buffer read-only, `{title?, lines}` or `{title?, text}` for text, or nil."),
    ("serpis.minibuffer.y_or_n", "(prompt, fn(yes)): a one-key yes/no question."),
    ("serpis.minibuffer.loading", "(on?): show (true) or hide (false) the open prompt's loading bar while more candidates are fetched; without an argument, whether it shows."),
    ("serpis.minibuffer.set_candidates", "(list): replace the open prompt's candidates (strings or {label, value, detail, checked, section}), keeping the selection."),
    ("serpis.busy.start", "(key, label): show work in progress, a card with a spinner (busy-indicator), until stopped; again with the same key changes its label."),
    ("serpis.busy.stop", "(key): it's done."),
    ("serpis.busy.list", "(): what is in progress: {key, label, seconds}, oldest first."),
    ("serpis.highlight.on_yank", "(payload, {duration = ms}?): flash what was yanked (call from text-yanked)."),
    ("serpis.keys.scheme", "(name?): the keybinding scheme (\"regular\", \"emacs\", \"vim\"); with a name, switch."),
    ("serpis.keys.feed", "(\"C-x b\"): run keys as if typed (bindings only; not text input)."),
    // Windows.
    ("serpis.window.list", "(): windows of this workspace: {id, buffer, focused, visible, rect = {x, y, w, h}}."),
    ("serpis.window.count", "(): how many windows this workspace has."),
    ("serpis.window.buffers", "(): the buffers windows show."),
    ("serpis.window.split", "(\"below\"?): split the focused window (side by side unless \"below\")."),
    ("serpis.window.delete", "(): delete the focused window."),
    ("serpis.window.close", "(): close the view (the last window buries its buffer); never kills buffers."),
    ("serpis.window.only", "(): delete every other window."),
    ("serpis.window.other", "(n?): focus the nth next window."),
    ("serpis.window.focus", "(\"left\" | \"right\" | \"up\" | \"down\"): directional focus."),
    ("serpis.window.focus_id", "(id): focus a window."),
    ("serpis.window.focus_parent", "(): select the enclosing container (i3)."),
    ("serpis.window.focus_child", "(): back down."),
    ("serpis.window.move", "(dir): move the focused window or selected container (i3)."),
    ("serpis.window.resize", "(\"wider\" | \"narrower\" | \"taller\" | \"shorter\", amount?): resize by a fraction (0.05)."),
    ("serpis.window.layout", "(kind?): the focused container's layout; with kind (\"splith\", \"splitv\", \"tabbed\", \"stacked\"), set it."),
    ("serpis.window.fullscreen", "(on?): toggle or set fullscreen for the focused window."),
    ("serpis.window.place", "(win, target, zone): what a mouse drop does; zone \"left\", \"right\", \"up\", \"down\" or \"center\" (tabs)."),
    ("serpis.window.place_tab", "(win, tab_of, index): into the tab group holding tab_of."),
    ("serpis.window.configuration", "(): the layout as a table (to restore later)."),
    ("serpis.window.set_configuration", "(conf): restore one."),
    // Workspaces.
    ("serpis.workspace.current", "(): the current workspace's name."),
    ("serpis.workspace.previous", "(): the previous one's."),
    ("serpis.workspace.list", "(): {name, display, current, empty, buffers}."),
    ("serpis.workspace.switch", "(name): switch (created on demand)."),
    ("serpis.workspace.move_window", "(name, {follow = bool}?): move the focused window or container there."),
    ("serpis.workspace.rename", "(from, to): rename."),
    ("serpis.workspace.back_and_forth", "(): to the previous workspace."),
    // The diff page (id: its buffer; nil = the current buffer).
    ("serpis.diff.open", "({dir?, source?, machine?}?): show the diff page for a folder (the current buffer's by default), comparing `source` (\"uncommitted\", \"staged\", \"unstaged\", \"a..b\", \"a...b\", \"commit:rev\", a branch; diff-default-source by default); returns its buffer id. It reads in the background: serpis.diff.info tells when it has."),
    ("serpis.diff.info", "(id?): {root, machine, compared, loaded, loading, error, file, view, whitespace, wrap, change, changes, rows, cursor, side, selection = {side, line, end_line} | nil, writing = {text, kind, line, end_line, side} | nil, target, drafts, upstream = {upstream, tip, ahead, behind, unfetched, checked, warning} | nil (how the branch \"vs\" compares with stands against its remote; warning when it is out of date)}."),
    ("serpis.diff.files", "(id?): the files that differ: {path, old_path, status, untracked, binary, added, removed, viewed, comments (how many, not counting resolved ones)}."),
    ("serpis.diff.comments", "(id?): the review's comments: {id, path, side = \"old\" | \"new\", line, end_line, text, kind = \"fix\" | \"question\", state = \"draft\" | \"sent\" | \"resolved\", code, outdated}."),
    ("serpis.diff.comment", "({text, line, end_line?, side?, kind?, path?}, id?): add a comment; returns its id. diff-send-review sends the comments."),
    ("serpis.diff.clear_comments", "(id?): delete every comment of the review, without asking; how many there were."),
    // Projects and the sidebar.
    ("serpis.project.root", "(dir): the project root around dir (git or markers), or nil."),
    ("serpis.project.name", "(dir): its display name."),
    ("serpis.project.of_buffer", "(buf?): the project directory a buffer belongs to."),
    ("serpis.project.repo", "(dir): {worktree, main, branch, linked} for the git repository around dir."),
    ("serpis.project.worktrees", "(dir): {path, branch, head, main, locked} (runs git)."),
    ("serpis.project.new_worktree", "(dir, branch, {base = \"origin/main\", kind = \"chat\" | \"terminal\" | false, on_done = fn(path)}?): create a git worktree on a new branch from base (default: the current checkout), or on branch when it exists (and open a buffer in it)."),
    ("serpis.project.add", "(dir): pin a project to the sidebar."),
    ("serpis.project.remove", "(dir): unpin it."),
    ("serpis.project.list", "(): the sidebar's groups: {root, name, git, worktrees = {{path, branch, main, status, buffers}}}."),
    ("serpis.sidebar.toggle", "(on?): show/hide it."),
    ("serpis.sidebar.visible", "(): whether it is shown."),
    ("serpis.sidebar.focus", "(on?): move focus to (or away from) its search."),
    ("serpis.sidebar.focused", "(): whether it has focus."),
    ("serpis.sidebar.query", "(q?): its search text; with q, set it."),
    ("serpis.sidebar.items", "(query?): every buffer as {buffer, name, title, kind, project, worktree, branch, state, detail, program, seconds, agent, attention, visible, current}."),
    ("serpis.sidebar.selected", "(): the selected row as {kind = \"buffer\" | \"project\" | \"worktree\", id | path}."),
    ("serpis.sidebar.open", "(buf): open a buffer as clicking its row does."),
    // Jumps.
    ("serpis.jump.run", "({regex, group = n | \"first\", action = \"goto\" | \"copy\" | fn({buffer, line, col, end_col, text}), highlight?, all_windows?, inline_code?}): avy/hop labels on the matches; inline_code also targets code a chat shows without its backticks."),
    ("serpis.jump.labels", "(): the labels on screen {label, buffer, line, col, text}."),
    ("serpis.jump.cancel", "(): remove them."),
    // Looks.
    ("serpis.font.set", "({mono, sans, size, mono_size}): fonts (family names or file paths)."),
    ("serpis.font.get", "(): the current fonts and sizes."),
    ("serpis.font.list", "(): installed families."),
    ("serpis.theme.current", "(): the theme's name."),
    ("serpis.theme.list", "(): theme names."),
    ("serpis.theme.colors", "(): the current colors as \"#rrggbb\": {accent, bg, fg, fg_dim, border, selection, blue, purple, cyan, green, yellow, orange, red}."),
    ("serpis.theme.load", "(name): switch theme."),
    ("serpis.theme.toggle", "(): light/dark."),
    ("serpis.theme.define", "(name, {light, bg, fg, bg_dim, fg_dim, border, blue, selection, cursor, red, green, yellow, purple, cyan, ...}): a new theme."),
    ("serpis.theme.set", "({font_size, mono_size, accent, bg, cursor}): tweak the current theme."),
];

/// Hooks serpis runs: (name, payload and what a handler may return). A chat's own hooks
/// ("In the chat's node") run where the chat runs, in the node that loads the same config
/// (serpis.where == "node"), and their `buffer` is the chat's id there; the rest run in the window.
pub const HOOKS: &[(&str, &str)] = &[
    ("before-prompt", "In the chat's node: {buffer, text, model, running}: a chat is about to send text. Return {block = \"reason\"} to refuse it (the text stays in the composer), or {context = \"...\"} to have the model read that before the text (the transcript shows the text as typed). Context goes into the conversation, so it keeps the prompt cache: use it, not the system prompt, for instructions that change during a chat."),
    ("before-compact", "In the chat's node: {buffer, reason, tokens, messages}: a chat is about to replace its first `messages` messages with a summary (reason: manual, threshold or overflow). Return false to cancel, or {summary = \"...\"} to supply the summary yourself."),
    ("chat-compacted", "In the chat's node: {buffer, summary, tokens, messages, cache_read}: a chat replaced its first `messages` messages with `summary`; cache_read is what the summary request read from the prompt cache."),
    ("cache-miss", "In the chat's node: {buffer, cause, text, tokens, cost}: a response read much less from the prompt cache than the previous one left; cause is compacted, model, thinking, tools, prompt, expired, upstream, provider (a best-effort automatic cache didn't reuse it) or unexplained (an explicit cache missed with nothing changed), tokens what was rewritten and cost what reading it would have saved."),
    ("before-cache-invalidate", "{buffer, action, tokens, cost, message}: an action (model, thinking, refresh) is about to throw a warm prompt cache away. Return false to keep the cache (the action doesn't happen) or a string to replace the warning."),
    ("assistant-message", "In the chat's node: {buffer, text, stopReason, model, upstream, usage, total}: a model response finished; upstream is who served it behind a router (OpenRouter's provider, e.g. \"Anthropic\"), usage is this response's, total the session's ({input, output, cache_read, cache_write, total_tokens, cost})."),
    ("before-tool-call", "In the chat's node: {buffer, name, args}: the agent wants to run a tool. Return {block = \"reason\"} to refuse, or {args = {...}} to change its arguments."),
    ("after-tool-call", "In the chat's node: {buffer, name, text, isError}: a tool finished. Return {text = \"...\"} to replace what the model sees."),
    ("usage-limit", "In the chat's node: {buffer, limit = {status, kind, utilization, resets_at}, continues_at}: a Claude Code chat stopped at a usage limit; continues_at (unix seconds) when it goes on by itself (claude-code-continue-after-limit), else nil."),
    ("notify", "{title, body, event = \"done\" | \"waiting\" | \"failed\" | \"script\", buffer}: before a desktop notification goes; return false to drop it, {title = ..., body = ...} to change it."),
    ("tool-ask", "In the chat's node: {buffer, id, name, args, always}: Claude Code asks permission for a tool (or asks its questions: name AskUserQuestion). Return \"allow\", \"always\", \"deny\", {deny = \"why\"}, {answers = {[question] = answer}} or (a plan, ExitPlanMode) {plan = mode} to answer for the person; nil leaves it waiting for them."),
    ("tool-finished", "In the chat's node: {buffer, name, isError}: a tool's result reached the chat."),
    ("agent-finished", "In the chat's node: {buffer, total}: a chat's agent stopped (done, failed or aborted)."),
    ("turn-cut-off", "In the chat's node: {buffer, continued, parked, times, text}: the node stopped mid-turn (a crash, a reboot) and started again; the turn was continued, or parked, or waits (chat-keep-going)."),
    ("remote-connected", "{machine, host, serpis}: serpis reached the node on another machine (host: what it calls itself; serpis: its version)."),
    ("phone-paired", "{label, machines, failed}: phone-pair let a phone's key in on those machines (failed: where it couldn't)."),
    ("machine-added", "{name, host}: machine-add added a machine (host: how ssh reaches it); serpis connects to it next."),
    ("remote-disconnected", "{machine, error}: the node on another machine couldn't be reached, or its connection closed; it is retried while one of its chats is shown."),
    ("session-resumed", "{buffer, path, id, messages}: a saved session was loaded into a chat."),
    ("buffer-created", "{buffer, kind}."),
    ("buffer-shown", "{buffer}: a buffer was shown in a window."),
    ("buffer-killed", "{buffer}."),
    ("kill-buffer-query", "{buffer, name, process, running}: before killing. Return false to keep the buffer, true to kill without asking."),
    ("buffer-activity-changed", "{buffer, name, kind, state, previous, detail, agent, attention}: a buffer's sidebar state changed (working, waiting, done...)."),
    ("terminal-exited", "nil: a terminal's program exited."),
    ("variable-changed", "{name, value}: a setting changed."),
    ("config-loaded", "nil: init.lua and the extensions ran."),
    ("text-yanked", "{buffer, start = {line, col}, end = {line, col}, linewise}: text was copied (1-based, end exclusive; see serpis.highlight.on_yank)."),
    ("jump-copied", "{text}: a ninja copy (s-g ...) copied text."),
    ("keyboard-quit", "nil: C-g / ESC cancelled something."),
    ("vim-state-changed", "{state}: normal, insert, visual..."),
    ("theme-changed", "{name}."),
    ("window-configuration-changed", "nil: windows were split, closed or moved."),
    ("window-layout-changed", "{previous, current}: a container's layout changed."),
    ("workspace-switched", "{from, to}."),
    ("workspace-node-moved", "{to, follow}: a window or container moved to another workspace."),
    ("diff-comment-added", "{id, path}: a comment was written on the diff page."),
    ("diff-review-send", "{text, comments, target, compared}: a review is about to go to an agent. Return a string to send that instead, or false to not send it."),
    ("diff-review-sent", "{comments = ids, target}: it went."),
    ("chat-challenge-started", "{id, chat, worktree}: a report's challenge started (chat-report-challenge)."),
    ("chat-challenge-finished", "A challenge ended: as serpis.chat.challenges lists it."),
    ("chat-whiteboard-started", "{chat, examiner?, fresh?, entry, mode, questions}: a Whiteboard Defense started (chat-whiteboard)."),
    ("chat-whiteboard-finished", "{chat, entry, outcome, verdicts, changes_wanted}: a Whiteboard Defense finished."),
    ("worktree-created", "{project, path, branch}."),
    ("worktree-removed", "{project, path, branch}."),
];

const GUIDE: &str = r#"# Configuring and extending serpis (the editor you are running in)

## Changing serpis for the user
A request about serpis itself (bigger text, a theme, a key, the sidebar, how a window or chat
behaves) is a change to the user's config. Don't read serpis's source for it:
1. Find what to change: serpis_api topic "variables" with a filter ("font", "sidebar",
   "theme") lists settings with their values and docs; "commands" lists commands, and keys
   bind them (serpis.keymap.set). "usage" says how serpis is used, with the user's keys.
2. Read the user's config first. Their files: {files}. A file that already sets related
   things (fonts, keys, windows) is where the change goes, in its style; otherwise init.lua.
   Settings: serpis.var.set("font-size", 16). Keys: serpis.keymap.set("global", "s-k",
   "command-name"), or the helper the user's files already use.
3. Load it and check it: serpis_lua { code = "serpis.reload()" } runs the config again and
   reports errors, then read the result back (serpis_lua { code =
   'return serpis.var.get("font-size")' }).
   The result lists what serpis said meanwhile. A warning there (a font not found, a key
   that doesn't parse) means the change didn't take: tell the user, and offer what exists
   (serpis.font.list() lists the installed fonts), rather than reporting success.
4. Tell the user what you changed and in which file.
Only change something live (serpis.var.set in serpis_lua, no file) when the user wants it
just for now: a live change is gone when serpis restarts.

## Extending
Serpis is extended with Lua (LuaJIT: Lua 5.1 plus `bit`, `ffi` and `goto`; there is no `//`
or `utf8` library). Everything a user sees is reachable: commands, keys, hooks, settings,
buffers, chats, agent tools, UI segments.

## Where code lives
- {config}/init.lua: the user's config. Don't put extensions here.
- {config}/extensions/NAME.lua (or NAME/init.lua for several files): one extension per file,
  loaded after init.lua in name order. This is where new extensions go. `require` finds
  modules in {config}/lua/ and {config}/extensions/.
- The setting `extensions-disabled` lists extensions not to load, by name.
- Loaded now: {loaded}.

## Loading
Changes load on reload-config (serpis.reload() from Lua), or about 150 ms after any .lua file
under {config} is saved when the user has config-auto-reload on (off by default). A reload
removes what Lua registered (commands, bindings, hooks, tools, segments) and runs every file
again in a fresh Lua state. So:
- top-level code runs on every reload; define things, don't accumulate them;
- local variables reset on reload. Keep per-chat state in the session with
  serpis.chat.append / serpis.chat.entries (it also survives resume), and settings with
  serpis.var.define (the user can set them in init.lua).
- settings follow the files: an edited serpis.var.define default takes effect, and a
  serpis.var.set or define no longer in the files stops applying. The exception is a value set
  live (serpis.var.set outside the config, as in serpis_lua): it stays over a reload and hides
  the file's default until serpis.var.reset(name), and the reload warns when that happens.
  serpis.var.info(name) says where a value comes from. To change a setting for good, edit the
  file and reload; don't also set it live.

## Working on an extension
1. Read the API: serpis_api with topic "lua", "hooks", "commands" or "variables" (filter
   narrows them).
2. Write {config}/extensions/NAME.lua with your file tools.
3. Load it and check: serpis_lua { code = "serpis.reload()" } reports errors from any file.
4. Exercise it with serpis_lua: run its commands (serpis.command.run), read state back
   (serpis.chat.info(CHAT), serpis.chat.entries(CHAT, "type")), call hooks
   (serpis.hook.run). In serpis_lua, CHAT is your own chat's buffer id.
5. Tell the user what you added and how to use it (command names, keys, settings).

## Conventions
- Commands are kebab-case and show up in M-x; give each a doc string.
- Make behavior configurable with serpis.var.define("my-ext-setting", default, "doc").
- A chat's model is "provider/model-id" (see serpis.agent.models()).
- Hooks receive one payload table; return nil unless the hook acts on results.
- Errors raised in hooks and commands are shown to the user; prefer serpis.message for
  feedback, serpis.error for failures.

## Keep the prompt cache warm
Providers reuse what a chat already sent only while those bytes stay exactly the same. An
extension that changes anything already sent makes the next request rewrite the whole
conversation, about ten times the price of reading it from the cache, on every turn.
- Hooks may block or add, never rewrite what was already sent. Add with serpis.chat.prompt,
  block with before-prompt; don't edit earlier messages, the system prompt or tool definitions
  from one request to the next.
- Agent tools: keep the name, description and parameters fixed. No dates, counts or state in a
  description; changing data goes in the tool's result. Registering, removing or reordering
  tools in the middle of a chat throws its cache away.
- No dates, times or ids in agent-append-system-prompt or agent-guidelines.
- Session entries (serpis.chat.append) are never sent to the model: use them freely.
- Check your extension: serpis.chat.cache(CHAT) shows the hit rate and recent misses with their
  causes, and the cache-miss hook fires on each one. A miss with cause "unexplained" after your
  change means it altered something already sent.

## Example: a command that shows what this chat has spent
serpis.command.define("chat-cost", function()
  local u = serpis.chat.usage()
  serpis.message(string.format("$%.4f, %d tokens", u.cost, u.total_tokens))
end, "Show what the current chat has spent.")
"#;

pub fn install(ed: &mut Editor) {
    let main = ed.main_sender();
    ed.register_tool(BUILTIN, std::sync::Arc::new(LuaEval { main: main.clone() }));
    ed.register_tool(BUILTIN, std::sync::Arc::new(ApiDocs { main }));
}

fn config_dir() -> String {
    let d = crate::config_dir();
    match dirs::home_dir().and_then(|h| d.strip_prefix(&h).ok().map(|r| format!("~/{}", r.display()))) {
        Some(s) => s,
        None => d.display().to_string(),
    }
}

/// The user's Lua config files, as paths under the config directory (or "none yet").
fn config_files() -> String {
    let root = crate::config_dir();
    let mut found = Vec::new();
    let mut dirs = vec![root.clone()];
    while let Some(d) = dirs.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let depth = p.strip_prefix(&root).map(|r| r.components().count()).unwrap_or(9);
            if p.is_dir() && depth < 3 {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "lua") {
                found.push(p.strip_prefix(&root).unwrap_or(&p).display().to_string());
            }
        }
    }
    found.sort();
    if found.is_empty() { format!("none yet (create {}/init.lua)", config_dir()) } else { format!("{} (under {})", found.join(", "), config_dir()) }
}

/// How serpis is used, for someone new to it (or an agent helping them): `[[command]]` becomes
/// the key bound to it now.
const USAGE: &str = r#"# Using serpis

Serpis is a keyboard-driven workspace for coding with agents, a bit like Emacs crossed with
the i3 window manager. Everything is a buffer (a chat, a terminal, a file, the log) shown in a
window; windows tile on workspaces. Every action is a command, run from the palette or by its
key. The keys below are this user's, as bound right now.

## The basics
- The command palette, every command fuzzy-searched: [[execute-extended-command]]
- A new chat: [[new-chat]]. A new terminal: [[new-terminal]]. Open a file: [[find-file]]
- Switch to another buffer: [[switch-to-buffer]]
- Cancel a prompt or a half-typed key sequence: [[keyboard-quit]]

## Chats
- Type in the composer at the bottom; RET sends. While the agent works, what you send steers it.
- Stop the agent: [[chat-abort]]
- Its model: [[chat-select-model]]. Thinking level: [[chat-select-thinking]]. The machine it
  runs on: [[chat-select-machine]]
- Use a skill: [[chat-select-skill]]. Compact a long chat: [[chat-compact]]
- Pick up an earlier chat: [[chat-resume]]

## Windows and workspaces
- Split side by side: [[split-window-right]]. Stacked: [[split-window-below]]
- The next window: [[other-window]]. Window 1 (and so on): [[select-window-1]]
- Close a window (its buffer stays open): [[close-window]]. Kill the buffer: [[kill-current-buffer]]
- Fullscreen a window and back: [[window-fullscreen-toggle]]
- Workspaces: [[workspace]] switches by name, [[workspace-1]] (and so on) by number, and
  [[workspace-back-and-forth]] goes back to the last one
- The sidebar (projects, branches, chats, terminals): [[sidebar-toggle]]

## Settings and help
- Open the config: [[open-config]]. Load it again: [[reload-config]]
- Text size: [[text-scale-increase]] and [[text-scale-decrease]]
- What a key does: [[describe-key]]. What a setting does: [[describe-variable]]
- Serpis's log: [[log-view]]
- Compare a repository's changes and review them for an agent: [[diff-view]]
"#;

fn usage(ed: &Editor) -> String {
    let keys = crate::commands::all_bindings(ed);
    let re = regex::Regex::new(r"\[\[([a-z0-9-]+)\]\]").unwrap();
    re.replace_all(USAGE, |c: &regex::Captures| {
        let cmd = &c[1];
        match keys.get(cmd) {
            _ if !ed.commands.contains_key(cmd) => format!("MISSING COMMAND {cmd}"),
            Some(k) => format!("{} ({cmd})", crate::chrome::pretty_keys(k)),
            None => format!("M-x {cmd} (no key)"),
        }
    })
    .into_owned()
}

/// The reference text for `topic`, filtered to lines (entries) containing `filter`.
pub fn reference(ed: &Editor, topic: &str, filter: Option<&str>) -> String {
    let keep = |s: &str| filter.is_none_or(|f| s.to_lowercase().contains(&f.to_lowercase()));
    let lines: Vec<String> = match topic {
        "lua" => LUA_API.iter().map(|(n, d)| format!("{n}{}{d}", if d.starts_with('(') { "" } else { ": " })).collect(),
        "hooks" => std::iter::once("A chat's hooks (\"In the chat's node\") run where the chat runs: in its machine's node, which loads this same config (serpis.where is \"node\" there), so register them in init.lua or an extension; there, `buffer` is the chat's id and serpis.chat.* takes it.".to_string())
            .chain(HOOKS.iter().map(|(n, d)| format!("{n}: {d}")))
            .collect(),
        "usage" => return usage(ed),
        "commands" => {
            let mut v: Vec<String> = ed.commands.values().map(|c| format!("{}: {}", c.name, c.doc)).collect();
            v.sort();
            v
        }
        "variables" => {
            let mut v: Vec<String> = ed.vars.iter().map(|(n, v)| format!("{n} = {}: {}", v.value, v.doc)).collect();
            v.sort();
            v
        }
        _ => {
            let loaded = if ed.loaded_extensions.is_empty() { "none".to_string() } else { ed.loaded_extensions.join(", ") };
            return GUIDE.replace("{config}", &config_dir()).replace("{loaded}", &loaded).replace("{files}", &config_files());
        }
    };
    let out: Vec<String> = lines.into_iter().filter(|l| keep(l)).collect();
    if out.is_empty() { format!("Nothing in {topic} matches.") } else { out.join("\n") }
}

/// Tool: the API reference.
struct ApiDocs {
    main: MainSender,
}

impl serpis_agent::AgentTool for ApiDocs {
    fn name(&self) -> &str {
        "serpis_api"
    }
    fn description(&self) -> String {
        "Read how to configure, extend and use serpis, the editor this chat runs in: topic \"guide\" (start here: changing the user's config, where extensions live, how they load, how to test them), \"usage\" (how serpis is used, with the user's keys), \"lua\" (the serpis.* API), \"hooks\" (events and payloads), \"commands\" or \"variables\" (everything defined right now). `filter` keeps matching entries.".into()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "topic": {"type": "string", "enum": ["guide", "usage", "lua", "hooks", "commands", "variables"]},
                "filter": {"type": "string", "description": "Only entries containing this text (case-insensitive)."}
            }
        })
    }
    fn prompt_snippet(&self) -> Option<String> {
        Some("Read how to configure, extend and use serpis (the editor you run in)".into())
    }
    fn execute(&self, _id: String, args: Value, _ctx: serpis_agent::ToolContext) -> futures::future::BoxFuture<'static, anyhow::Result<serpis_agent::ToolResult>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.main.send(move |ed| {
            let topic = args.get("topic").and_then(Value::as_str).unwrap_or("guide");
            let _ = tx.send(reference(ed, topic, args.get("filter").and_then(Value::as_str).filter(|f| !f.is_empty())));
        });
        async move { Ok(serpis_agent::ToolResult::text(rx.await.map_err(|_| anyhow::anyhow!("serpis closed"))?)) }.boxed()
    }
}

/// Tool: run Lua in the live editor.
struct LuaEval {
    main: MainSender,
}

/// How long one serpis_lua call may run before it is stopped (it blocks the UI).
const EVAL_LIMIT: Duration = Duration::from_secs(5);

impl serpis_agent::AgentTool for LuaEval {
    fn name(&self) -> &str {
        "serpis_lua"
    }
    fn description(&self) -> String {
        "Run Lua inside serpis, the editor this chat runs in, with the full serpis.* API (see serpis_api). Use it to load and test extensions (serpis.reload()), inspect the editor, or act on it. An expression's value is returned (\"serpis.chat.info(CHAT)\"); otherwise use `return`. CHAT is this chat's buffer id. The result lists returned values, print() output, and messages and errors serpis showed meanwhile. Runs on the UI thread, stopped after 5 s.".into()
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"code": {"type": "string", "description": "Lua code (LuaJIT)."}},
            "required": ["code"]
        })
    }
    fn prompt_snippet(&self) -> Option<String> {
        Some("Run Lua inside serpis (the editor you run in) to load, test or inspect extensions".into())
    }
    fn execute(&self, _id: String, args: Value, ctx: serpis_agent::ToolContext) -> futures::future::BoxFuture<'static, anyhow::Result<serpis_agent::ToolResult>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let code = args.get("code").and_then(Value::as_str).unwrap_or("").to_string();
        let sid = ctx.env.get("SERPIS_SESSION_ID").cloned();
        self.main.send(move |ed| {
            let chat = sid.and_then(|s| ed.chat_by_session_id(&s));
            let _ = tx.send(eval(ed, &code, chat.map(buffer_id_to_u64)));
        });
        async move {
            let (text, is_error) = rx.await.map_err(|_| anyhow::anyhow!("serpis closed"))?;
            let mut r = serpis_agent::ToolResult::text(text);
            r.is_error = is_error;
            Ok(r)
        }
        .boxed()
    }
}

/// Run `code` in the editor's Lua state: (report, failed). Expressions are tried first, as in a
/// REPL; `chat` is exposed as the global `CHAT` meanwhile.
pub fn eval(ed: &mut Editor, code: &str, chat: Option<u64>) -> (String, bool) {
    let Some(lua) = ed.lua.as_ref().map(|l| l.lua.clone()) else {
        return ("Lua isn't running".into(), true);
    };
    let printed = Rc::new(RefCell::new(Vec::<String>::new()));
    let seen = ed.messages.len();
    let globals = lua.globals();
    let old_print: LuaValue = globals.get("print").unwrap_or(LuaValue::Nil);
    let old_chat: LuaValue = globals.get("CHAT").unwrap_or(LuaValue::Nil);
    let out = printed.clone();
    let print = lua.create_function(move |lua, args: MultiValue| {
        let tostring: Function = lua.globals().get("tostring")?;
        let parts: Vec<String> = args.into_iter().map(|v| tostring.call::<String>(v).unwrap_or_default()).collect();
        out.borrow_mut().push(parts.join("\t"));
        Ok(())
    });
    let _ = print.map(|p| globals.set("print", p));
    let _ = globals.set("CHAT", chat);
    // Compiled code doesn't run count hooks: interpret while this runs, so the limit holds.
    let jit: Option<mlua::Table> = globals.get("jit").ok();
    let jit_call = |name: &str| {
        if let Some(f) = jit.as_ref().and_then(|j| j.get::<Function>(name).ok()) {
            let _ = f.call::<()>(());
        }
    };
    jit_call("off");
    jit_call("flush");
    let start = Instant::now();
    let _ = lua.set_hook(mlua::HookTriggers::new().every_nth_instruction(10_000), move |_, _| {
        if start.elapsed() > EVAL_LIMIT {
            Err(mlua::Error::runtime(format!("stopped after {} s", EVAL_LIMIT.as_secs())))
        } else {
            Ok(mlua::VmState::Continue)
        }
    });
    let chunk = match lua.load(format!("return {code}")).set_name("serpis_lua").into_function() {
        Ok(f) => Ok(f),
        Err(_) => lua.load(code).set_name("serpis_lua").into_function(),
    };
    let result = chunk.and_then(|f| crate::lua::with_editor_ptr(ed, || f.call::<MultiValue>(())));
    lua.remove_hook();
    jit_call("on");
    // A reload in the code replaced the Lua state: restore nothing in the new one.
    if ed.lua.as_ref().is_some_and(|l| l.lua.globals().to_pointer() == globals.to_pointer()) {
        let _ = globals.set("print", old_print);
        let _ = globals.set("CHAT", old_chat);
    }

    let mut report = Vec::new();
    let failed = match &result {
        Ok(values) if values.is_empty() => {
            report.push("ok (no value)".to_string());
            false
        }
        Ok(values) => {
            for v in values {
                report.push(describe(&lua, v.clone()));
            }
            false
        }
        Err(e) => {
            report.push(format!("error: {e}"));
            true
        }
    };
    let printed = printed.borrow();
    if !printed.is_empty() {
        report.push(format!("printed:\n{}", printed.join("\n")));
    }
    let messages: Vec<&String> = ed.messages.iter().skip(seen).collect();
    if !messages.is_empty() {
        report.push(format!("messages:\n{}", messages.iter().map(|m| m.as_str()).collect::<Vec<_>>().join("\n")));
    }
    let errors = messages.iter().any(|m| m.starts_with("error:"));
    // A warning (a font not found, say) means something didn't take, though the code ran: said
    // first, so it isn't read as plain success.
    if !errors && messages.iter().any(|m| m.starts_with("warning:")) {
        report.insert(0, "serpis warned (see messages): what was asked may not have taken effect.".into());
    }
    (report.join("\n\n"), failed || errors)
}

/// A Lua value as the model should see it: JSON when it converts, else `tostring`.
fn describe(lua: &mlua::Lua, v: LuaValue) -> String {
    match &v {
        LuaValue::String(s) => return format!("{:?}", s.to_string_lossy()),
        LuaValue::Function(_) | LuaValue::UserData(_) | LuaValue::Thread(_) => {
            return lua.globals().get::<Function>("tostring").and_then(|t| t.call::<String>(v)).unwrap_or_default();
        }
        _ => {}
    }
    let opts = mlua::DeserializeOptions::new().deny_unsupported_types(false).deny_recursive_tables(false);
    match lua.from_value_with::<Value>(v.clone(), opts) {
        Ok(j) => serde_json::to_string_pretty(&j).unwrap_or_default(),
        Err(_) => lua.globals().get::<Function>("tostring").and_then(|t| t.call::<String>(v)).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every function in the `serpis` table is documented, and nothing documented is gone.
    #[test]
    fn lua_api_reference_is_complete() {
        let lua = mlua::Lua::new();
        let api = crate::lua::api(&lua).unwrap();
        fn walk(t: &mlua::Table, prefix: &str, out: &mut Vec<String>) {
            for (k, v) in t.pairs::<String, LuaValue>().flatten() {
                let name = format!("{prefix}.{k}");
                match v {
                    LuaValue::Table(t) if name != "serpis.debug" => walk(&t, &name, out),
                    LuaValue::Table(_) => {}
                    _ => out.push(name),
                }
            }
        }
        let mut real = Vec::new();
        walk(&api, "serpis", &mut real);
        let documented: Vec<&str> = LUA_API.iter().map(|(n, _)| *n).collect();
        let missing: Vec<&String> = real.iter().filter(|n| !documented.contains(&n.as_str())).collect();
        let stale: Vec<&&str> = documented.iter().filter(|n| !real.iter().any(|r| r == **n)).collect();
        assert!(missing.is_empty(), "undocumented in extend::LUA_API: {missing:?}");
        assert!(stale.is_empty(), "documented but not in the API: {stale:?}");
    }

    /// Every hook the source runs is documented.
    #[test]
    fn hooks_reference_is_complete() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut sources = String::new();
        fn read(d: &std::path::Path, out: &mut String) {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    read(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push_str(&std::fs::read_to_string(&p).unwrap());
                }
            }
        }
        read(&root, &mut sources);
        // Chats run their hooks in their node: from serpis-chat, through the node's `Host`, and
        // the tool hooks from the node itself.
        read(&root.join("../../serpis-chat/src"), &mut sources);
        read(&root.join("../../serpis-node/src"), &mut sources);
        let documented: Vec<&str> = HOOKS.iter().map(|(n, _)| *n).collect();
        let mut missing = Vec::new();
        let calls = ["run_hook(\"", "host.hook(self, \"", "run_hook_for(Some(&chat), \"", "run_hook_for(Some(id), \""];
        for part in calls.iter().flat_map(|c| sources.split(c).skip(1)) {
            let name = &part[..part.find('"').unwrap()];
            if !documented.contains(&name) && !missing.contains(&name) {
                missing.push(name);
            }
        }
        assert!(missing.is_empty(), "hooks missing from extend::HOOKS: {missing:?}");
        for d in documented {
            assert!(calls.iter().any(|c| sources.contains(&format!("{c}{d}\""))), "documented hook {d} is never run");
        }
    }
}
