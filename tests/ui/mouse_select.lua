-- Selecting text with the mouse and copying it with Cmd-C, in chats (transcript and composer)
-- and terminals, with the emacs and the vim scheme: what was painted as selected is what gets
-- copied, and the yank flash (serpis.highlight.on_yank) covers exactly that text.
-- Real input throughout: pointer events, and Cmd-C as macOS delivers it (an egui Copy event).
local T = dofile(os.getenv("SERPIS_TEST_DIR") .. "/lib.lua")
local d = serpis.debug
local agent_dir = os.getenv("SERPIS_AGENT_DIR")
os.execute("mkdir -p '" .. agent_dir .. "'")
local f = io.open(agent_dir .. "/models.json", "w")
f:write(string.format('{"providers":{"mock":{"baseUrl":"%s","api":"openai-completions","apiKey":"x","models":[{"id":"m"}]}}}', os.getenv("SERPIS_TEST_MOCK_URL")))
f:close()
serpis.agent.reload_models()
serpis.agent.model("mock/m")
serpis.var.set("remote-rayfish", false)
serpis.var.set("sidebar-visible", false)
local shots = os.getenv("SERPIS_TEST_SHOTS")
local function shot(name) if shots then d.screenshot(shots .. "/" .. name .. ".png", true) end end

-- Flash long enough to inspect it after the copy.
serpis.hook.add("text-yanked", function(e) serpis.highlight.on_yank(e, { duration = 4000 }) end)

local MSG = "alpha beta gamma delta"
local OUT = "one two /tmp/x-y.txt three"

-- Steps run in order; each gets `next` and calls it when done.
local queue = {}
local function step(fn) table.insert(queue, fn) end
local function run()
  local fn = table.remove(queue, 1)
  if not fn then return T.finish() end
  local ok, err = pcall(fn, function() serpis.defer(1, run) end)
  if not ok then
    T.check("step runs", tostring(err), nil)
    run()
  end
end
local function wait(ms) step(function(next) serpis.defer(ms, next) end) end
local function when(ready, tries)
  step(function(next)
    local n = tries or 100
    local function poll()
      if ready() or n == 0 then return next() end
      n = n - 1
      serpis.defer(100, poll)
    end
    poll()
  end)
end

-- The focused surface's line (1-based) holding `text`, and where its columns are on screen.
local function line_of(text)
  for n = 1, 400 do
    local l = serpis.buffer.line(n)
    if not l then return nil end
    if l:find(text, 1, true) then return n end
  end
end
-- Left or right edge (just inside) of a character, mid-height.
local function edge(line, col, side)
  local r = d.cell_rect(line, col)
  assert(r, "no cell at " .. line .. ":" .. col)
  return (side == "right") and (r.x + r.w - 2) or (r.x + 2), r.y + r.h / 2
end
local function center(line, col)
  local r = d.cell_rect(line, col)
  assert(r, "no cell at " .. line .. ":" .. col)
  return r.x + r.w / 2, r.y + r.h / 2
end

-- Pointer gestures, a frame or more between events as a hand makes them.
local function drag(x, y, tx, ty, next)
  d.mouse_move(x, y)
  serpis.defer(60, function()
    d.mouse_button(x, y, "left", true)
    local i = 0
    local function move()
      i = i + 1
      if i <= 4 then
        d.mouse_move(x + (tx - x) * i / 4, y + (ty - y) * i / 4)
        return serpis.defer(40, move)
      end
      d.mouse_button(tx, ty, "left", false)
      serpis.defer(150, next)
    end
    serpis.defer(40, move)
  end)
end
local function clicks(x, y, n, next)
  d.mouse_move(x, y)
  local function one(k)
    serpis.defer(50, function()
      d.mouse_button(x, y, "left", true)
      serpis.defer(30, function()
        d.mouse_button(x, y, "left", false)
        if k > 1 then one(k - 1) else serpis.defer(150, next) end
      end)
    end)
  end
  one(n)
end

-- Copy with Cmd-C and check what was copied and what flashed, against the selection painted
-- before (its range, and where its first and last characters are on screen).
local function copy_and_check(name, want, selected)
  local sel
  step(function(next)
    sel = d.selection_range()
    T.check(name .. ": selected", d.selection(), selected or want)
    d.copy()
    serpis.defer(120, next)
  end)
  step(function(next)
    T.check(name .. ": copied", d.clipboard(), want)
    local fl = d.flashes()[1]
    T.check(name .. ": flashed", fl ~= nil, true)
    if fl and sel then
      T.check(name .. ": flash covers the selection", table.concat(fl.start, ":") .. "-" .. table.concat(fl["end"], ":"),
        table.concat(sel.start, ":") .. "-" .. table.concat(sel["end"], ":"))
      -- Painted where the selected characters are.
      local a = d.cell_rect(sel.start[1], sel.start[2])
      local b = d.cell_rect(sel["end"][1], sel["end"][2] - 1)
      local r1, rn = fl.rects[1], fl.rects[#fl.rects]
      local near = function(u, v) return u and v and math.abs(u - v) < 1.5 end
      T.check(name .. ": flash starts at the first selected character", r1 and a and near(r1.x, a.x) and near(r1.y, a.y), true)
      T.check(name .. ": flash ends at the last selected character", rn and b and near(rn.x + rn.w, b.x + b.w) and near(rn.y, b.y), true)
    end
    shot(name:gsub("[^%w]+", "-"))
    serpis.defer(50, next)
  end)
end

local function chat_cases(scheme)
  local chat, line
  step(function(next)
    serpis.keys.scheme(scheme)
    serpis.command.run("new-chat")
    serpis.defer(600, next)
  end)
  step(function(next)
    chat = serpis.buffer.current()
    serpis.chat.prompt(chat, MSG)
    next()
  end)
  when(function() return (serpis.chat.transcript(chat) or ""):find("ok", 1, true) and not serpis.chat.running(chat) end)
  wait(300)

  -- Where the transcript's characters are (measured with it focused), then the composer
  -- focused again, as it is while typing: the mouse alone has to move the focus.
  local function in_transcript(word, last, backward)
    return function(next)
      serpis.command.run("chat-focus-transcript")
      line = line_of(MSG)
      local a = MSG:find(word, 1, true)
      local x, y = edge(line, a, "left")
      local tx, ty = edge(line, a + #last - 1, "right")
      serpis.command.run("chat-focus-prompt")
      serpis.defer(100, function()
        if backward then drag(tx, ty, x, y, next) else drag(x, y, tx, ty, next) end
      end)
    end
  end
  step(in_transcript("beta", "beta gamma"))
  copy_and_check(scheme .. " chat transcript drag (composer focused)", "beta gamma")
  -- Again right away, another part: the old selection and flash don't get in the way.
  step(in_transcript("alpha", "alpha"))
  copy_and_check(scheme .. " chat transcript second drag", "alpha")
  step(in_transcript("gamma", "gamma delta", true))
  copy_and_check(scheme .. " chat transcript backward drag", "gamma delta")
  -- A double-click on a word.
  step(function(next)
    serpis.command.run("chat-focus-transcript")
    line = line_of(MSG)
    local x, y = center(line, MSG:find("delta", 1, true) + 1)
    serpis.command.run("chat-focus-prompt")
    serpis.defer(100, function() clicks(x, y, 2, next) end)
  end)
  copy_and_check(scheme .. " chat transcript double-click", "delta")
  wait(600)

  -- The composer: type, then drag across part of it (from the transcript's focus).
  local x, y, tx, ty
  step(function(next)
    serpis.command.run("chat-focus-prompt")
    if scheme == "vim" then serpis.command.run("vim-insert-state") end
    d.text("composer words here")
    serpis.defer(200, next)
  end)
  step(function(next)
    -- Its cells: the composer is the focused surface now.
    local l = line_of("composer words here")
    x, y = edge(l, 10, "left")
    tx, ty = edge(l, 14, "right")
    serpis.command.run("chat-focus-transcript")
    serpis.defer(100, function() drag(x, y, tx, ty, next) end)
  end)
  copy_and_check(scheme .. " chat composer drag", "words")
  step(function(next)
    if scheme == "vim" then T.press("ESC") end
    serpis.buffer.kill(chat, { confirm = false })
    serpis.defer(200, next)
  end)
end

local function terminal_cases(scheme)
  local term, line
  step(function(next)
    serpis.keys.scheme(scheme)
    serpis.command.run("new-terminal")
    term = serpis.buffer.current()
    next()
  end)
  when(function() return serpis.buffer.text():find("%S") ~= nil end)
  wait(700)
  step(function(next)
    serpis.buffer.insert("clear; echo '" .. OUT .. "'\r")
    next()
  end)
  when(function()
    for n = 1, 60 do if serpis.buffer.line(n) == OUT then return true end end
  end)
  wait(300)
  -- Terminal cells: a drag takes every cell it passes over, ends included.
  local function cells(from, to, next)
    for n = 1, 60 do if serpis.buffer.line(n) == OUT then line = n end end
    local x, y = center(line, from)
    local tx, ty = center(line, to)
    drag(x, y, tx, ty, next)
  end
  step(function(next) cells(5, 7, next) end)
  copy_and_check(scheme .. " terminal drag", "two")
  step(function(next) cells(1, 3, next) end)
  copy_and_check(scheme .. " terminal second drag", "one")
  step(function(next) cells(26, 22, next) end)
  copy_and_check(scheme .. " terminal backward drag", "three")
  step(function(next)
    local x, y = center(line, 12)
    clicks(x, y, 2, next)
  end)
  copy_and_check(scheme .. " terminal double-click", "/tmp/x-y.txt")
  wait(600)
  step(function(next)
    serpis.buffer.kill(term, { confirm = false })
    serpis.defer(300, next)
  end)
end

-- Cmd-C on a vim visual selection copies what visual paints: the cursor's character too
-- (v), whole lines (V).
local function visual_cases()
  local id
  local function case(name, keys, want, selected)
    step(function(next)
      serpis.keys.scheme("vim")
      id = serpis.buffer.create("text", "*visual*", { text = "alpha beta\ngamma delta" })
      serpis.buffer.show(id)
      serpis.defer(150, function() T.press(keys); serpis.defer(200, next) end)
    end)
    copy_and_check(name, want, selected)
    step(function(next)
      T.check(name .. ": back to normal state", serpis.buffer.modes()[1], "vim-normal")
      serpis.buffer.kill(id)
      serpis.defer(100, next)
    end)
  end
  case("vim visual Cmd-C", "w v e", "beta")
  case("vim visual-line Cmd-C", "V j", "alpha beta\ngamma delta\n", "alpha beta\ngamma delta")
  -- Cmd-X cuts to the clipboard, though vim's own d keeps the clipboard alone.
  step(function(next)
    id = serpis.buffer.create("text", "*visual*", { text = "alpha beta" })
    serpis.buffer.show(id)
    serpis.defer(150, function()
      T.press("w v e")
      serpis.defer(200, function() d.copy(true); serpis.defer(150, next) end)
    end)
  end)
  step(function(next)
    T.check("vim visual Cmd-X: cut", serpis.buffer.text(), "alpha ")
    T.check("vim visual Cmd-X: on the clipboard", d.clipboard(), "beta")
    T.check("vim visual Cmd-X: back to normal state", serpis.buffer.modes()[1], "vim-normal")
    serpis.buffer.kill(id)
    serpis.defer(100, next)
  end)
end

visual_cases()
chat_cases("emacs")
chat_cases("vim")
terminal_cases("emacs")
terminal_cases("vim")
serpis.defer(500, run)
