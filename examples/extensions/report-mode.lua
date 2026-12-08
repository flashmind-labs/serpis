local CHOICE = "report-mode"
local TOLD = "report-mode-told"

serpis.var.define("report-mode", true, "A new chat's agent ends its work with a report (report-mode-toggle changes it for one chat).")
serpis.var.define("report-mode-off", [[
Reports are off in this chat: the person turned them off. Until they turn them back on, don't
write reports. Reply as a conversation, at the length the subject needs: your reasoning, the
options worth weighing and what you'd pick, in plain prose. The report skill's rules on plain
words and on saying how you know still hold; its shape and length limits don't.]], "What a chat's agent is told when reports are turned off.")
serpis.var.define("report-mode-on", "Reports are back on in this chat: end each task with a report again, as the report skill says.", "What a chat's agent is told when reports are turned back on.")
serpis.var.define("report-mode-pill", true, "Show \"no reports\" in a chat's header while reports are off.")

local function last(buf, kind)
  local e = serpis.chat.entries(buf, kind)
  return e[#e]
end

local function on(buf)
  local c = last(buf, CHOICE)
  if c then return c.on == true end
  return serpis.var.get("report-mode") == true
end

serpis.hook.add("before-prompt", function(e)
  if serpis.var.get("chat-report-skill") == false then return end
  local info = serpis.chat.info(e.buffer)
  if info and info.compacting then return end
  local want, told = on(e.buffer), last(e.buffer, TOLD)
  if told and not told.reset and told.on == want then return end
  serpis.chat.append(e.buffer, TOLD, { on = want })
  if not want then return { context = serpis.var.get("report-mode-off") } end
  if told and told.on == false then return { context = serpis.var.get("report-mode-on") } end
end)

serpis.hook.add("chat-compacted", function(e)
  serpis.chat.append(e.buffer, TOLD, { reset = true })
end)

if serpis.where ~= "window" then return end

serpis.command.define("report-mode-toggle", function()
  local buf = serpis.buffer.current()
  if serpis.buffer.kind(buf) ~= "chat" then return serpis.error("Not a chat") end
  local now = not on(buf)
  serpis.chat.append(buf, CHOICE, { on = now })
  serpis.message(now and "Reports on in this chat, from the next message"
    or "No reports in this chat, from the next message")
end, "Have the current chat's agent end its work with a report, or reply as a conversation.")

serpis.keymap.set("chat", "C-c ,", "report-mode-toggle")

serpis.ui.header("report-mode", function(buf)
  if buf and serpis.var.get("report-mode-pill") and serpis.var.get("chat-report-skill") ~= false
    and serpis.buffer.kind(buf) == "chat" and not on(buf) then
    return "no reports"
  end
end, { command = "report-mode-toggle" })
