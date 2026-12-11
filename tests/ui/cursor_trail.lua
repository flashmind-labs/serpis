-- Serpis-wide Kitty-style cursor trail animation:
-- - Small 1-cell moves within the same view stay below cursor-trail-start-threshold.
-- - Large jumps trigger an animated trail whose trailing corners lag behind leading corners,
--   then settle cleanly.
-- - Switching windows (text <-> terminal split) and opening the command palette animate across
--   views seamlessly.
-- - Setting cursor-trail to 0 disables the trail cleanly.
local T = dofile(os.getenv("SERPIS_TEST_DIR") .. "/lib.lua")
local d = serpis.debug

serpis.keys.scheme("vim")
serpis.var.set("confirm-quit-processes", "never")
-- Slow enough decay that the mid-flight trail is easy to observe in a test frame.
serpis.var.set("cursor-trail-decay", { 0.12, 0.45 })

local function when(ready, f, tries)
  tries = tries or 80
  if ready() or tries == 0 then return f(ready()) end
  serpis.defer(20, function() when(ready, f, tries - 1) end)
end

local function trail_active()
  local t = d.cursor_trail()
  return t ~= nil and t.active == true
end

local function trail_settled()
  local t = d.cursor_trail()
  return t ~= nil and t.active == false
end

local steps = {
  -- 1. Text buffer: small move skips, large jump animates and settles.
  function(go)
    local id = serpis.buffer.create("text", "*trail*", { text = string.rep("x", 50) })
    serpis.buffer.show(id)
    serpis.defer(100, function()
      T.press("$")
      when(trail_active, function()
        when(trail_settled, function(ok)
          T.check("text buffer cursor settles", ok, true)
          -- 1-cell move (below threshold 2) does not trigger a trail.
          T.press("h")
          serpis.defer(60, function()
            T.check("1-cell move stays below start threshold", trail_active(), false)
            -- Big jump to start of line triggers the trail.
            T.press("0")
            when(trail_active, function(started)
              T.check("large jump activates cursor trail", started, true)
              when(trail_settled, function(done)
                T.check("cursor trail settles cleanly", done, true)
                go()
              end, 100)
            end, 25)
          end)
        end, 100)
      end, 25)
    end)
  end,

  -- 2. Split pane jump into a terminal triggers a cross-window trail.
  function(go)
    serpis.command.run("split-window-right")
    serpis.command.run("new-terminal")
    when(function() return (serpis.buffer.text() or ""):find("%S") ~= nil end, function()
      when(trail_settled, function()
        serpis.command.run("other-window")
        when(trail_active, function(started)
          T.check("switching between terminal and text panes triggers trail", started, true)
          when(trail_settled, function(done)
            T.check("cross-window trail settles", done, true)
            go()
          end, 100)
        end, 20)
      end, 100)
    end, 120)
  end,

  -- 3. Floating command palette triggers a trail on open and close.
  function(go)
    serpis.command.run("execute-extended-command")
    when(trail_active, function(started)
      T.check("opening command palette triggers trail", started, true)
      T.press("ESC")
      when(trail_settled, function(done)
        T.check("trail settles after closing palette", done, true)
        go()
      end, 100)
    end, 25)
  end,

  -- 4. Disabling cursor-trail turns it off completely.
  function(go)
    serpis.var.set("cursor-trail", 0)
    T.press("$")
    serpis.defer(80, function()
      T.check("cursor-trail=0 disables trail", d.cursor_trail(), nil)
      go()
    end)
  end,
}

local idx = 0
local function run_next()
  idx = idx + 1
  if steps[idx] then
    steps[idx](run_next)
  else
    T.finish()
  end
end
run_next()
