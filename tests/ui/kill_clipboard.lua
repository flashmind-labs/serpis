-- Word and line kills (Opt-Backspace, C-w in vim insert, M-d, C-k) leave the clipboard alone
-- in every scheme unless kill-to-clipboard is on; C-y (emacs) puts the last kill, Cmd-V always
-- the clipboard, and Cmd-X still cuts to it. Real key presses.
local T = dofile(os.getenv("SERPIS_TEST_DIR") .. "/lib.lua")
local d = serpis.debug
local KEPT = "copied elsewhere"

local queue = {}
local function run()
  local f = table.remove(queue, 1)
  if not f then return T.finish() end
  f()
  serpis.defer(200, run)
end
local function step(f) table.insert(queue, f) end

local function composer() return d.composer_state().text end
local function text() return serpis.buffer.text() end

-- Type into a new chat or text buffer, press `keys`, check its text and the clipboard.
local function case(scheme, kind, typed, keys, want, clip)
  local name = scheme .. " " .. kind .. " " .. keys
  local id
  step(function()
    serpis.keys.scheme(scheme)
    d.clipboard(KEPT)
    if kind == "chat" then
      serpis.command.run("new-chat")
      id = serpis.buffer.current()
    else
      id = serpis.buffer.create("text", "*kill*", { text = "" })
      serpis.buffer.show(id)
      if scheme == "vim" then serpis.command.run("vim-insert-state") end
    end
  end)
  step(function() d.text(typed) end)
  step(function() T.press(keys) end)
  step(function()
    T.check(name .. ": text", (kind == "chat" and composer or text)(), want)
    T.check(name .. ": clipboard", d.clipboard(), clip or KEPT)
    serpis.buffer.kill(id, { confirm = false })
  end)
end

for _, scheme in ipairs({ "regular", "emacs", "vim" }) do
  case(scheme, "chat", "one two", "M-DEL", "one ")
  case(scheme, "text", "one two", "M-DEL", "one ")
end
case("vim", "chat", "one two", "C-w", "one ")
case("vim", "chat", "one two", "C-u", "")
case("emacs", "chat", "one two", "C-a M-d", " two")
case("emacs", "chat", "one two", "C-a C-k", "")
case("regular", "chat", "one two", "s-DEL", "one two") -- at the end: nothing left to kill

-- C-y puts the kill; Cmd-V the clipboard.
case("emacs", "chat", "one two", "M-DEL C-y", "one two")
case("emacs", "chat", "one two", "M-DEL s-v", "one " .. KEPT)
-- Cmd-X is a cut, and what it cuts is then what C-y puts.
case("emacs", "chat", "one two", "M-DEL s-a s-x C-y", "one ", "one ")

-- Something another app copies after the kill wins.
local id
step(function()
  d.clipboard(KEPT)
  serpis.command.run("new-chat")
  id = serpis.buffer.current()
end)
step(function() d.text("one two") end)
step(function() T.press("M-DEL") end)
step(function() d.clipboard("newer"); T.press("C-y") end)
step(function()
  T.check("C-y after another app copied", composer(), "one newer")
  serpis.buffer.kill(id, { confirm = false })
end)

step(function() serpis.var.set("kill-to-clipboard", true) end)
case("vim", "chat", "one two", "C-w", "one ", "two")
case("emacs", "chat", "one two", "M-DEL C-y", "one two", "two")
serpis.defer(500, run)
