-- End-to-end TUI citizenship in Serpis terminals:
-- 1. SGR mouse press/drag/release/right-click/wheel and Shift-bypass local selection.
-- 2. Alt-screen mouse wheel (DEC 1007 + DECCKM) for pagers without mouse tracking.
-- 3. Real `nvim --clean` mouse click positioning (when `nvim` is installed).
-- 4. Main-screen TUI (Kitty keyboard) ESC, C-g, C-h, C-x passthrough in vim scheme + s-K copy mode.
-- 5. `terminal-ctrl-c-prefix = false` single-press C-c and `regular` scheme ESC passthrough.
local T = dofile(os.getenv("SERPIS_TEST_DIR") .. "/lib.lua")
local d = serpis.debug

serpis.keys.scheme("vim")
serpis.var.set("confirm-quit-processes", "never")
serpis.command.run("new-terminal")

local function when(ready, f, tries)
  tries = tries or 150
  if ready() or tries == 0 then return f() end
  serpis.defer(80, function() when(ready, f, tries - 1) end)
end

local function has(s)
  return (serpis.buffer.text() or ""):find(s, 1, true) ~= nil
end

local function state()
  return serpis.buffer.modes()[1]
end

local function line_of(needle)
  local n = 0
  for l in (serpis.buffer.text() .. "\n"):gmatch("(.-)\n") do
    n = n + 1
    if l:find(needle, 1, true) then return n end
  end
end

local function cell_center(row, col)
  local r = d.cell_rect(row, col)
  return r.x + r.w / 2, r.y + r.h / 2
end

local probe_path = os.getenv("SERPIS_TEST_OUT") .. ".tui_probe.py"
do
  local f = io.open(probe_path, "w")
  f:write([[
import os, select, sys, termios, tty

mode = sys.argv[1]
fd = sys.stdin.fileno()
old = termios.tcgetattr(fd)
tty.setraw(fd)
try:
    if mode == "mouse":
        sys.stdout.write("\x1b[2J\x1b[HSEL_TARGET_WORD\r\nREADY_MOUSE\r\n\x1b[?1002h\x1b[?1006h")
    elif mode == "altscroll":
        sys.stdout.write("\x1b[?1049h\x1b[2J\x1b[H\x1b[?1hREADY_ALTSCROLL\r\n")
    elif mode == "kitty":
        sys.stdout.write("\x1b[2J\x1b[H\x1b[>1uREADY_KITTY\r\n")
    sys.stdout.flush()
    while True:
        r, _, _ = select.select([fd], [], [], 10.0)
        if not r:
            break
        data = os.read(fd, 4096)
        if not data:
            break
        if b"Q" in data:
            break
        rep = data.decode("latin1").replace("\x1b", "ESC").replace("\x03", "CTRLC").replace("\x07", "CTRLG").replace("\x08", "CTRLH").replace("\x18", "CTRLX")
        sys.stdout.write("GOT:" + rep + "\r\n")
        sys.stdout.flush()
finally:
    sys.stdout.write("\x1b[?1002l\x1b[?1006l\x1b[?1l\x1b[<u\x1b[?1049l")
    sys.stdout.flush()
    termios.tcsetattr(fd, termios.TCSADRAIN, old)
]])
  f:close()
end

local steps = {
  -- Wait for shell prompt.
  function(go)
    when(function() return (serpis.buffer.text() or ""):find("%S") ~= nil end, function()
      serpis.defer(400, go)
    end)
  end,

  -- 1. SGR mouse click, right-click, wheel up/down, and Shift-bypass local selection.
  function(go)
    serpis.buffer.insert("python3 '" .. probe_path .. "' mouse\r")
    when(function() return has("READY_MOUSE") end, function()
      serpis.defer(150, function()
        local row = line_of("SEL_TARGET_WORD")
        local x, y = cell_center(row, 5)
        d.mouse_move(x, y)
        serpis.defer(60, function()
          d.mouse_button(x, y, "left", true)
          serpis.defer(50, function()
            d.mouse_button(x, y, "left", false)
            serpis.defer(150, function()
              T.check("SGR left press reported", has("GOT:ESC[<0;5;1M"), true)
              T.check("SGR left release reported", has("GOT:ESC[<0;5;1m"), true)
              d.mouse_button(x, y, "right", true)
              serpis.defer(50, function()
                d.mouse_button(x, y, "right", false)
                serpis.defer(150, function()
                  T.check("SGR right press reported", has("GOT:ESC[<2;5;1M"), true)
                  d.wheel(-40)
                  serpis.defer(150, function()
                    T.check("SGR wheel down reported (button 65)", has("GOT:ESC[<65;"), true)
                    d.wheel(40)
                    serpis.defer(150, function()
                      T.check("SGR wheel up reported (button 64)", has("GOT:ESC[<64;"), true)
                      -- Shift+drag bypasses mouse tracking for local selection.
                      local sx1, sy1 = cell_center(row, 5)
                      local sx2, sy2 = cell_center(row, 10)
                      d.mouse_move(sx1, sy1)
                      serpis.defer(60, function()
                        d.mouse_button(sx1, sy1, "left", true, { "shift" })
                        serpis.defer(50, function()
                          d.mouse_move(sx2, sy2)
                          serpis.defer(60, function()
                            d.mouse_button(sx2, sy2, "left", false, { "shift" })
                            serpis.defer(150, function()
                              T.check("Shift-drag selects text locally during mouse tracking", d.selection(), "TARGET")
                              serpis.buffer.insert("Q")
                              serpis.defer(250, go)
                            end)
                          end)
                        end)
                      end)
                    end)
                  end)
                end)
              end)
            end)
          end)
        end)
      end)
    end)
  end,

  -- 2. Alt-screen mouse wheel (DEC 1007 + DECCKM) without mouse tracking.
  function(go)
    serpis.buffer.insert("python3 '" .. probe_path .. "' altscroll\r")
    when(function() return has("READY_ALTSCROLL") end, function()
      serpis.defer(150, function()
        local row = line_of("READY_ALTSCROLL")
        local x, y = cell_center(row, 3)
        d.mouse_move(x, y)
        serpis.defer(60, function()
          d.wheel(-40)
          serpis.defer(150, function()
            T.check("alt-screen wheel down sends DECCKM down", has("GOT:ESCOB"), true)
            d.wheel(40)
            serpis.defer(150, function()
              T.check("alt-screen wheel up sends DECCKM up", has("GOT:ESCOA"), true)
              serpis.buffer.insert("Q")
              serpis.defer(250, go)
            end)
          end)
        end)
      end)
    end)
  end,

  -- 3. Real nvim mouse click support (when nvim is available).
  function(go)
    local has_nvim = os.execute("command -v nvim >/dev/null 2>&1")
    if has_nvim ~= true and has_nvim ~= 0 then
      return go()
    end
    local fpath = os.getenv("SERPIS_TEST_OUT") .. ".nvim_sample.txt"
    local f = io.open(fpath, "w")
    for k = 1, 12 do
      f:write(string.format("line%02d abcdefghij\n", k))
    end
    f:close()
    serpis.buffer.insert("nvim --clean -u NONE -c 'set mouse=a laststatus=2 statusline=NVCUR=%l,%c' '" .. fpath .. "'\r")
    when(function() return has("NVCUR=1,1") and has("line05 abcdefghij") end, function()
      serpis.defer(200, function()
        local row = line_of("line05 abcdefghij")
        local x, y = cell_center(row, 8)
        d.mouse_move(x, y)
        serpis.defer(60, function()
          d.mouse_button(x, y, "left", true)
          serpis.defer(50, function()
            d.mouse_button(x, y, "left", false)
            when(function() return has("NVCUR=5,8") end, function()
              T.check("nvim mouse click moves cursor to clicked cell", has("NVCUR=5,8"), true)
              serpis.buffer.insert(":qa!\r")
              serpis.defer(350, go)
            end, 60)
          end)
        end)
      end)
    end)
  end,

  -- 4. Main-screen Kitty-keyboard TUI: ESC, C-g, C-h, C-x passthrough, s-K copy mode,
  --    terminal-ctrl-c-prefix = false, and regular scheme ESC passthrough.
  function(go)
    serpis.buffer.insert("python3 '" .. probe_path .. "' kitty\r")
    when(function() return has("READY_KITTY") end, function()
      -- Wait for foreground sampling so program_owns_escape sees the running process.
      serpis.defer(550, function()
        T.press("ESC")
        serpis.defer(150, function()
          T.check("main-screen Kitty TUI stays in vim-insert on ESC", state(), "vim-insert")
          T.check("main-screen Kitty TUI receives Kitty ESC", has("GOT:ESC[27u"), true)
          T.press("C-g")
          T.press("C-h")
          T.press("C-x")
          serpis.defer(200, function()
            T.check("vim-insert:terminal passes C-g to TUI", has("ESC[103;5u") or has("CTRLG"), true)
            T.check("vim-insert:terminal passes C-h to TUI", has("ESC[104;5u") or has("CTRLH"), true)
            T.check("vim-insert:terminal passes C-x to TUI", has("ESC[120;5u") or has("CTRLX"), true)
            -- s-K toggles copy mode (vim-normal) and back to vim-insert.
            serpis.command.run("terminal-toggle-copy-mode")
            serpis.defer(100, function()
              T.check("terminal-toggle-copy-mode enters vim-normal", state(), "vim-normal")
              serpis.command.run("terminal-toggle-copy-mode")
              serpis.defer(100, function()
                T.check("terminal-toggle-copy-mode returns to vim-insert", state(), "vim-insert")
                -- terminal-ctrl-c-prefix = false forwards a single C-c immediately.
                serpis.var.set("terminal-ctrl-c-prefix", false)
                serpis.defer(100, function()
                  T.press("C-c")
                  serpis.defer(150, function()
                    T.check("terminal-ctrl-c-prefix=false sends single C-c", has("ESC[99;5u") or has("CTRLC"), true)
                    -- regular scheme passes ESC straight to terminal programs.
                    serpis.keys.scheme("regular")
                    serpis.defer(100, function()
                      serpis.buffer.insert("Q")
                      serpis.defer(250, function()
                        serpis.buffer.insert("python3 '" .. probe_path .. "' kitty\r")
                        when(function() return has("READY_KITTY") end, function()
                          serpis.defer(200, function()
                            T.press("ESC")
                            serpis.defer(150, function()
                              T.check("regular scheme passes ESC to terminal", has("GOT:ESC[27u"), true)
                              serpis.buffer.insert("Q")
                              serpis.defer(200, go)
                            end)
                          end)
                        end)
                      end)
                    end)
                  end)
                end)
              end)
            end)
          end)
        end)
      end)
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
