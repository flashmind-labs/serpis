-- The tools a chat's agent is offered, against the local mock model (tests/ui/mock_llm.py): by
-- default read, bash, edit and write as in pi, without grep, find and ls (agent-disabled-tools),
-- and every tool once that setting is emptied.
local T = dofile(os.getenv("SERPIS_TEST_DIR") .. "/lib.lua")
local out = os.getenv("SERPIS_TEST_OUT")
local project = out .. ".d"
os.execute("mkdir -p '" .. project .. "'")

local agent_dir = os.getenv("SERPIS_AGENT_DIR")
os.execute("mkdir -p '" .. agent_dir .. "'")
local f = io.open(agent_dir .. "/models.json", "w")
f:write(string.format('{"providers":{"mock":{"baseUrl":"%s","api":"openai-completions","apiKey":"x","models":[{"id":"m"}]}}}', os.getenv("SERPIS_TEST_MOCK_URL")))
f:close()
serpis.agent.reload_models()
serpis.agent.model("mock/m")
serpis.var.set("session-directories", {})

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
-- The tool names of the last request the mock got (the log is shared: the last line is ours).
local function offered()
  local l = lines()
  local names = {}
  for name in ((l[#l] or ""):match('"tools": %[(.-)%]') or ""):gmatch('"([^"]+)"') do names[name] = true end
  return names
end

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
    when(function() return #lines() > before and not serpis.chat.running(chat) end, go)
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
    T.room()
    serpis.command.run("new-chat", project)
  end,
  function() chat = serpis.buffer.current() end,
  send("first"),
  function()
    local t = offered()
    for _, name in ipairs({ "read", "bash", "edit", "write" }) do
      T.check("a new chat offers " .. name, t[name] == true, true)
    end
    for _, name in ipairs({ "grep", "find", "ls" }) do
      T.check("but not " .. name, t[name] == true, false)
    end
    serpis.var.set("agent-disabled-tools", {})
  end,
  send("second"),
  function()
    local t = offered()
    for _, name in ipairs({ "grep", "find", "ls", "bash" }) do
      T.check("with agent-disabled-tools emptied it offers " .. name, t[name] == true, true)
    end
    serpis.var.set("agent-disabled-tools", { "bash", "edit", "write" })
  end,
  send("third"),
  function()
    local t = offered()
    T.check("a read-only chat offers grep", t.grep == true, true)
    T.check("and read", t.read == true, true)
    T.check("but not bash", t.bash == true, false)
    T.check("nor write", t.write == true, false)
  end,
}
serpis.defer(500, go)
