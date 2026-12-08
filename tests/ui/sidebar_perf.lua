local T = dofile(os.getenv("SERPIS_TEST_DIR") .. "/lib.lua")
local d = serpis.debug
local tmp = os.getenv("SERPIS_TEST_OUT") .. ".d"
local function sh(cmd) local p = io.popen(cmd .. " 2>&1"); local o = p:read("*a"); p:close(); return (o:gsub("%s+$", "")) end
sh("mkdir -p '" .. tmp .. "'")
local dirs = {}
for i = 1, 4 do
  local p = tmp .. "/proj" .. i
  sh("mkdir -p '" .. p .. "/sub/deep' && cd '" .. p .. "' && git init -q -b main && git -c user.email=t@t -c user.name=t commit -q --allow-empty -m init")
  table.insert(dirs, sh("cd '" .. p .. "/sub/deep' && pwd -P"))
end
serpis.var.set("perf-slow-frame-ms", 0)
local long = string.rep("a long title word ", tonumber(os.getenv("SB_LONG") or "12"))
local n = 0
for i = 1, 16 do
  local id = serpis.buffer.create("terminal", "*t" .. i .. "*", { cwd = dirs[(i % 4) + 1] })
  serpis.buffer.show(id)
  serpis.buffer.set_local("title", "term " .. i .. " " .. long)
  serpis.buffer.set_local("activity", { state = (i % 3 == 0) and "error" or "waiting", detail = "detail " .. i .. " " .. long })
end
local function summary(label)
  local agg, frames = {}, 0
  for _, f in ipairs(d.slow_frames()) do
    frames = frames + 1
    for _, p in ipairs(f.parts) do
      local a = agg[p[1]] or { 0, 0 }
      a[1] = a[1] + p[2]; a[2] = math.max(a[2], p[2]); agg[p[1]] = a
    end
  end
  local out = {}
  for k, v in pairs(agg) do table.insert(out, string.format("%s avg=%.2f max=%.2f", k, v[1] / math.max(frames, 1), v[2])) end
  table.sort(out)
  T.check(label .. " (" .. frames .. " frames): " .. table.concat(out, " | "), true, true)
end
local function clicks()
  local rows = {}
  for _, r in ipairs(d.sidebar_rows()) do if r.kind == "buffer" then table.insert(rows, r) end end
  local j = 0
  local function click()
    j = j + 1
    local r = rows[j]
    if not r or j > 6 then summary("clicking"); return T.finish() end
    local x, y = r.x + 60, r.y + r.h / 2
    d.mouse_move(x, y)
    d.mouse_button(x, y, "left", true)
    d.mouse_button(x, y, "left", false)
    serpis.defer(150, click)
  end
  T.check("buffer rows: " .. #rows, #rows > 0, true)
  click()
end
serpis.defer(1500, function()
  summary("settled")
  local k = 0
  local function wiggle()
    k = k + 1
    serpis.var.set("sidebar-width", 250 + (k % 7) * 9)
    if k < 40 then serpis.defer(30, wiggle) else summary("resizing"); clicks() end
  end
  wiggle()
end)
