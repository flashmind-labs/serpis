-- Runs after report_whiteboard with the same config: the chats come back with their defenses
-- as they ended, and showing them again doesn't fire chat-whiteboard-finished again or tell the
-- author's chat a second time how the fresh examiner's defense went.
local T = dofile(os.getenv("SERPIS_TEST_DIR") .. "/lib.lua")

local finished_hooks = 0
serpis.hook.add("chat-whiteboard-finished", function() finished_hooks = finished_hooks + 1 end)

local author, examiner
local steps = {
  function()
    for _, b in ipairs(serpis.buffer.list()) do
      if b.kind == "chat" then
        local wb = serpis.chat.whiteboard(b.id)
        if #wb.fresh_runs > 0 then author = b.id end
        if wb.completed[1] and wb.completed[1].outcome == "ready" and #wb.fresh_runs == 0 then examiner = b.id end
      end
    end
    T.check("the author's chat is back", author ~= nil, true)
    T.check("and the examiner's", examiner ~= nil, true)
    -- Drawn, each lays out its transcript and works its defenses out again.
    if author then serpis.buffer.show(author) end
    return 1500
  end,
  function()
    if examiner then serpis.buffer.show(examiner) end
    return 1500
  end,
  function()
    local wb = author and serpis.chat.whiteboard(author) or { completed = {}, fresh_runs = {} }
    T.check("its defense still ended with changes wanted", wb.completed[1] and wb.completed[1].outcome, "changes_wanted")
    T.check("the examiner's outcome is still known", wb.fresh_runs[1] and wb.fresh_runs[1].outcome, "ready")
    local told = 0
    for _, e in ipairs(author and serpis.chat.entries(author, "serpis-whiteboard") or {}) do
      if e.kind == "fresh_done" then told = told + 1 end
    end
    T.check("the author's chat was told once", told, 1)
    T.check("no finished hook fires for defenses that ended before", finished_hooks, 0)
    T.finish()
    return 100000
  end,
}
local i = 0
local function go()
  i = i + 1
  if not steps[i] then return end
  local ok, wait = pcall(steps[i])
  if not ok then
    T.check("step " .. i, wait, "no error")
    return T.finish()
  end
  serpis.defer(wait or 300, go)
end
go()
