-- Whiteboard Defense, end to end through real clicks and keys:
-- 1. An agent-flagged report (`**Whiteboard:** ...`) triggers the non-blocking checkpoint nudge bar.
-- 2. PoC mode silences the nudge and displays a clickable `PoC` pill in the composer toolbar.
-- 3. Report header's `Defend` opens the composer setup form (mode, questions, optional focus);
--    RET starts an in-chat defense grounded in `git diff`, rendering question/verdict/summary cards.
-- 4. A `MISALIGNED` verdict + `## Changes wanted` summary surfaces the one-click `Apply changes`
--    handoff bar above the composer, which sends the requested fixes to the agent.
-- 5. Fresh-agent mode opens a `*whiteboard*` examiner chat on another model, `Explain`
--    finishes it, and the outcome propagates back to the author chat's report.
local T = dofile(os.getenv("SERPIS_TEST_DIR") .. "/lib.lua")
local d = serpis.debug
local agent_dir = os.getenv("SERPIS_AGENT_DIR")
os.execute("mkdir -p '" .. agent_dir .. "'")
local f = io.open(agent_dir .. "/models.json", "w")
f:write(string.format('{"providers":{"mock":{"baseUrl":"%s","api":"openai-completions","apiKey":"x","models":[{"id":"m"},{"id":"other"}]}}}', os.getenv("SERPIS_TEST_MOCK_URL")))
f:close()
serpis.agent.reload_models()
serpis.agent.model("mock/m")
serpis.var.set("remote-rayfish", false)
T.room()

local home = os.getenv("HOME")
local proj = home .. "/wb-proj"
os.execute("mkdir -p '" .. proj .. "' && cd '" .. proj .. "' && git init -q && git -c user.name=t -c user.email=t@t commit -q --allow-empty -m start")

local function read(path)
  local h = io.open(path)
  if not h then return nil end
  local s = h:read("a")
  h:close()
  return s
end
local function mock_lines()
  local out = {}
  for line in (read(os.getenv("SERPIS_TEST_MOCK_LOG")) or ""):gmatch("[^\n]+") do
    out[#out + 1] = line
  end
  return out
end
local function click_at(x, y)
  d.mouse_move(x, y)
  serpis.defer(100, function()
    d.mouse_button(x, y, "left", true)
    d.mouse_button(x, y, "left", false)
  end)
end
local function click(r) if r then click_at(r.x + r.w / 2, r.y + r.h / 2) end end

local started_hooks = {}
local finished_hooks = {}
serpis.hook.add("chat-whiteboard-started", function(ev) started_hooks[#started_hooks + 1] = ev end)
serpis.hook.add("chat-whiteboard-finished", function(ev) finished_hooks[#finished_hooks + 1] = ev end)

local chat, fresh_buf
local steps = {
  -- 1. Open chat and produce an agent-flagged report.
  function()
    serpis.command.run("new-chat", proj)
    return 600
  end,
  function()
    chat = serpis.buffer.current()
    serpis.chat.prompt(chat, "REPORT:whiteboard")
    return 2500
  end,
  function()
    local logs = mock_lines()
    local last = logs[#logs] or ""
    T.check("system prompt carries whiteboard_rule", last:find('"whiteboard_rule": true', 1, true) ~= nil, true)
    local wb = serpis.chat.whiteboard(chat)
    T.check("agent-flagged report triggers nudge", wb.nudge ~= nil, true)
    T.check("nudge marked agent_suggested", wb.nudge and wb.nudge.agent_suggested, true)
    T.check("nudge bar drawn", d.rect("whiteboard-nudge") ~= nil, true)
    T.check("nudge PoC button drawn", d.rect("whiteboard-nudge-poc") ~= nil, true)
    -- Click PoC on the nudge bar: silences nudges and reveals PoC pill in toolbar.
    click(d.rect("whiteboard-nudge-poc"))
    return 600
  end,
  function()
    local wb = serpis.chat.whiteboard(chat)
    T.check("PoC mode turned on", wb.poc, true)
    T.check("PoC silences nudge", wb.nudge, nil)
    -- Turn PoC mode back off via command: nudge returns.
    serpis.command.run("chat-whiteboard-toggle-poc", false)
    return 500
  end,
  function()
    local wb = serpis.chat.whiteboard(chat)
    T.check("PoC mode turned off", wb.poc, false)
    T.check("nudge returns when PoC off", wb.nudge ~= nil, true)
    -- Scroll to top so report header's Defend button is on screen.
    serpis.command.run("chat-focus-transcript")
    serpis.command.run("beginning-of-buffer")
    return 600
  end,
  function()
    local b = d.rect("report-whiteboard")
    T.check("report header has Defend button", b ~= nil, true)
    click(b)
    return 600
  end,
  function()
    local wb = serpis.chat.whiteboard(chat)
    T.check("Defend opens setup form", wb.form ~= nil, true)
    T.check("default mode is defense", wb.form and wb.form.mode, "defense")
    T.check("default questions is auto", wb.form and wb.form.questions, "auto")
    T.check("chat-whiteboarding minor mode active", table.concat(serpis.buffer.modes(), ","):find("chat-whiteboarding", 1, true) ~= nil, true)
    -- Click Mode -> socratic, click Questions -> 3.
    click(d.rect("whiteboard-mode"))
    return 400
  end,
  function()
    click(d.rect("whiteboard-questions"))
    return 400
  end,
  function()
    local wb = serpis.chat.whiteboard(chat)
    T.check("mode clicked to socratic", wb.form and wb.form.mode, "socratic")
    T.check("questions cycled to 3", wb.form and wb.form.questions, 3)
    -- Toggle back via M-m, type optional focus, submit with RET.
    T.press("M-m")
    d.text("Focus on optimistic locking.")
    return 400
  end,
  function()
    T.press("RET")
    return 2500
  end,
  function()
    local wb = serpis.chat.whiteboard(chat)
    T.check("form closed after RET", wb.form, nil)
    T.check("defense is active", wb.active ~= nil, true)
    T.check("active question is 1 of 2", wb.active and wb.active.question and wb.active.question.index, 1)
    T.check("chat-whiteboard-started hook fired", #started_hooks >= 1, true)
    T.check("active bar shows Explain/Skip/End/Close", d.rect("whiteboard-explain") ~= nil and d.rect("whiteboard-skip") ~= nil and d.rect("whiteboard-end") ~= nil and d.rect("whiteboard-cancel-active") ~= nil, true)
    local t = serpis.chat.transcript(chat) or ""
    T.check("question rendered as WHITEBOARD card", t:find("WHITEBOARD", 1, true) ~= nil and t:find("Tradeoff", 1, true) ~= nil, true)
    -- Answer Q1 solidly.
    serpis.chat.prompt(chat, "ANSWER_SOLID")
    return 2500
  end,
  function()
    local wb = serpis.chat.whiteboard(chat)
    T.check("advanced to question 2", wb.active and wb.active.question and wb.active.question.index, 2)
    T.check("Q1 verdict recorded as solid", wb.active and wb.active.last_verdict, "solid")
    -- Answer Q2 with a misalignment -> summary with Changes wanted.
    serpis.chat.prompt(chat, "ANSWER_MISALIGNED")
    return 2500
  end,
  function()
    local wb = serpis.chat.whiteboard(chat)
    T.check("defense finished", wb.active, nil)
    T.check("completed outcome is changes_wanted", wb.completed[1] and wb.completed[1].outcome, "changes_wanted")
    T.check("chat-whiteboard-finished hook fired", #finished_hooks >= 1, true)
    T.check("pending_changes populated", wb.pending_changes ~= nil and #wb.pending_changes.items == 1, true)
    T.check("apply-changes bar drawn", d.rect("whiteboard-changes") ~= nil and d.rect("whiteboard-apply-changes") ~= nil, true)
    local t = serpis.chat.transcript(chat) or ""
    T.check("summary card rendered", t:find("Changes wanted", 1, true) ~= nil and t:find("Whiteboard Defense", 1, true) ~= nil, true)
    -- Click Apply changes: sends requested changes to the agent.
    click(d.rect("whiteboard-apply-changes"))
    return 2500
  end,
  function()
    local wb = serpis.chat.whiteboard(chat)
    T.check("pending_changes cleared after apply", wb.pending_changes, nil)
    local t = serpis.chat.transcript(chat) or ""
    T.check("agent applied the change", t:find("webhook deliveries now return 200", 1, true) ~= nil, true)
    -- Start a fresh-agent examiner defense on another model via the setup form.
    serpis.command.run("chat-whiteboard")
    return 500
  end,
  function()
    T.check("examiner toggle drawn in form", d.rect("whiteboard-examiner") ~= nil, true)
    click(d.rect("whiteboard-examiner"))
    return 400
  end,
  function()
    local wb = serpis.chat.whiteboard(chat)
    T.check("form switched to fresh examiner", wb.form and wb.form.fresh, true)
    serpis.command.run("chat-whiteboard-form-model", "mock/other")
    return 300
  end,
  function()
    local wb = serpis.chat.whiteboard(chat)
    T.check("fresh model chosen", wb.form and wb.form.model, "mock/other")
    T.press("RET")
    return 2500
  end,
  function()
    fresh_buf = serpis.buffer.current()
    T.check("fresh examiner opened its own buffer", fresh_buf ~= chat, true)
    local wb = serpis.chat.whiteboard(fresh_buf)
    T.check("fresh examiner active on Q1", wb.active ~= nil and wb.active.question and wb.active.question.index == 1, true)
    T.check("Explain button visible in fresh examiner", d.rect("whiteboard-explain") ~= nil, true)
    -- Click Explain: mock returns Explained + Ready summary; outcome propagates to source chat.
    click(d.rect("whiteboard-explain"))
    return 2500
  end,
  function()
    local fwb = serpis.chat.whiteboard(fresh_buf)
    T.check("fresh examiner finished Ready", fwb.completed[1] and fwb.completed[1].outcome, "ready")
    return 500
  end,
  function()
    local swb = serpis.chat.whiteboard(chat)
    T.check("source chat recorded fresh run outcome", swb.fresh_runs[1] and swb.fresh_runs[1].outcome, "ready")
    T.finish()
  end,
}

local i = 0
local function go()
  i = i + 1
  local step = steps[i]
  if not step then return end
  local ok, wait = pcall(step)
  if not ok then
    T.check("step " .. i, wait, "no error")
    return T.finish()
  end
  serpis.defer(wait or 300, go)
end
go()
