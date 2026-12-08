local T = dofile(os.getenv("SERPIS_TEST_DIR") .. "/lib.lua")
local d = serpis.debug
local function sh(cmd)
  local p = io.popen(cmd .. " 2>&1")
  local out = p:read("*a")
  p:close()
  return (out:gsub("%s+$", ""))
end
local out = os.getenv("SERPIS_TEST_OUT")
local project = out .. ".d"
sh("mkdir -p '" .. project .. "'")

local agent_dir = os.getenv("SERPIS_AGENT_DIR")
sh("mkdir -p '" .. agent_dir .. "'")
local f = io.open(agent_dir .. "/models.json", "w")
f:write(string.format('{"providers":{"mock":{"baseUrl":"%s","api":"openai-completions","apiKey":"x","models":[{"id":"m"}]}}}', os.getenv("SERPIS_TEST_MOCK_URL")))
f:close()
serpis.agent.reload_models()
serpis.agent.model("mock/m")
serpis.var.set("session-directories", {})
serpis.var.set("chat-compact-keep-tokens", 1)

local log = os.getenv("SERPIS_TEST_MOCK_LOG")
local function lines()
  local list = {}
  local fh = io.open(log)
  if fh then
    for l in fh:lines() do table.insert(list, l) end
    fh:close()
  end
  return list
end
local function has(s, part) return s:find(part, 1, true) ~= nil end
local function last_sent()
  local l = lines()
  return l[#l] or ""
end
local function sent_as_typed(text) return has(last_sent(), '"text": "' .. text .. '"') end
local function message_has(text)
  for _, m in ipairs(d.messages()) do
    if has(m, text) then return true end
  end
  return false
end
local function click(rect)
  local x, y = rect.x + rect.w / 2, rect.y + rect.h / 2
  d.mouse_move(x, y)
  d.mouse_button(x, y, "left", true)
  d.mouse_button(x, y, "left", false)
end
local function pill() return d.rect("header-button:report-mode-toggle") end

local RULE = "Reports are off in this chat"
local ON = "Reports are back on in this chat"
local chat
local function when(ready, go, tries)
  tries = tries or 0
  if not ready() and tries < 100 then return serpis.defer(100, function() when(ready, go, tries + 1) end) end
  serpis.defer(200, go)
end
local function send(text)
  return function(go)
    local before = #lines()
    serpis.chat.prompt(chat, text)
    when(function() return #lines() > before and not serpis.chat.running(chat) and not serpis.chat.info(chat).compacting end, go)
    return false
  end
end

local i = 0
local list
local function go()
  i = i + 1
  local s = list[i]
  if not s then return T.finish() end
  local wait = s(go)
  if wait ~= false then serpis.defer(wait or 300, go) end
end

list = {
  function()
    local ext = serpis.config_dir .. "/extensions"
    sh("mkdir -p '" .. ext .. "' && cp '" .. os.getenv("SERPIS_TEST_DIR") .. "'/../../examples/extensions/report-mode.lua '" .. ext .. "'")
    serpis.reload()
    T.room()
    serpis.command.run("new-chat", project)
  end,
  function()
    chat = serpis.buffer.current()
    T.check("a new chat starts with reports on: no pill", pill(), nil)
  end,
  send("first"),
  function()
    T.check("reports on: the first message goes as typed", sent_as_typed("first"), true)
    T.check("and the agent is told to end tasks with a report", has(last_sent(), '"report_rule": true'), true)
    T.press("C-c ,")
  end,
  function()
    T.check("C-c , turns reports off", message_has("No reports in this chat"), true)
    T.check("and the pill shows", pill() ~= nil, true)
  end,
  send("second"),
  function()
    local sent = last_sent()
    T.check("the next message says reports are off", has(sent, RULE), true)
    T.check("before the message itself", has(sent, '\\n\\nsecond"'), true)
    T.check("the transcript shows the message as typed", has(serpis.chat.transcript(chat), RULE), false)
  end,
  send("third"),
  function()
    T.check("and only once", sent_as_typed("third"), true)
    click(pill())
  end,
  function()
    T.check("a click on the pill turns reports on", pill(), nil)
  end,
  send("fourth"),
  function()
    local sent = last_sent()
    T.check("the next message says they're back on", has(sent, ON), true)
    T.check("without the off rule", has(sent, RULE), false)
  end,
  send("fifth"),
  function()
    T.check("on: said once", sent_as_typed("fifth"), true)
    T.press("C-c ,")
  end,
  send("sixth"),
  function()
    T.check("off again: the rule again", has(last_sent(), RULE), true)
    serpis.command.run("chat-compact")
    when(function() return not serpis.chat.info(chat).compacting end, go)
    return false
  end,
  send("seventh"),
  function()
    T.check("after compacting, the rule comes with the next message", has(last_sent(), RULE), true)
    local path = serpis.session.of(chat)
    T.check("session saved", path ~= nil, true)
    serpis.buffer.kill(chat)
    chat = serpis.session.resume(path)
    serpis.buffer.show(chat)
  end,
  function()
    T.check("resumed: still off", pill() ~= nil, true)
  end,
  send("eighth"),
  function()
    T.check("resumed: the agent was told already", sent_as_typed("eighth"), true)
    serpis.var.set("report-mode", false)
    serpis.command.run("new-chat", project)
  end,
  function()
    chat = serpis.buffer.current()
    T.check("report-mode off: a new chat shows the pill", pill() ~= nil, true)
  end,
  send("ninth"),
  function()
    T.check("and its first message says reports are off", has(last_sent(), RULE), true)
    serpis.var.set("chat-report-skill", false)
    serpis.command.run("new-chat", project)
  end,
  function()
    chat = serpis.buffer.current()
    T.check("chat-report-skill off: no pill", pill(), nil)
  end,
  send("tenth"),
  function()
    T.check("and nothing said", sent_as_typed("tenth"), true)
  end,
}
go()
