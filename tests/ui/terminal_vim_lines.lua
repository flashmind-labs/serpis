local T = dofile(os.getenv("SERPIS_TEST_DIR") .. "/lib.lua")
serpis.keys.scheme("vim")
serpis.var.set("confirm-quit-processes", "never")
local function when(ready, f, n)
  n = n or 150
  if ready() or n == 0 then return f() end
  serpis.defer(100, function() when(ready, f, n - 1) end)
end
local function state() return serpis.buffer.modes()[1] end
local function cmdline(sym)
  local lines, last = {}, nil
  for l in (serpis.buffer.text() .. "\n"):gmatch("(.-)\n") do
    table.insert(lines, (l:gsub("%s+$", "")))
    if l:sub(1, #sym) == sym then last = #lines end
  end
  if not last then return "<no prompt>" end
  local out = { lines[last]:sub(#sym + 2) }
  for i = last + 1, #lines do table.insert(out, lines[i]) end
  while #out > 1 and out[#out] == "" do table.remove(out) end
  return table.concat(out, "|")
end
local three = "echo aa \\\n  bb cc \\\n  dd ee"
local cases = {
  { "dd last line", three, "ESC d d", "echo aa \\|  bb cc \\" },
  { "dd middle line", three, "ESC k d d", "echo aa \\|  dd ee" },
  { "dd first line", three, "ESC k k d d", "  bb cc \\|  dd ee" },
  { "2dd first two", three, "ESC k k 2 d d", "  dd ee" },
  { "2dd last two", three, "ESC k 2 d d", "echo aa \\" },
  { "dj from first", three, "ESC k k d j", "  dd ee" },
  { "dk from last", three, "ESC d k", "echo aa \\" },
  { "3dd all", three, "ESC k k 3 d d", "" },
  { "dd single line", "echo aa bb", "ESC d d", "" },
  { "dd then u", three, "ESC k d d u", "echo aa \\|  bb cc \\|  dd ee" },
  { "dd trailing-newline paste, last text line", "echo aa \\\n  bb cc\n\n", "ESC k k d d", "echo aa \\" },
  { "dd empty last line", "echo aa \\\n  bb cc\n", "ESC d d", "echo aa \\|  bb cc" },
  { "S middle line", three, "ESC k S", "echo aa \\|  zz|  dd ee", "zz" },
  { "cc first line", three, "ESC k k c c", "zz|  bb cc \\|  dd ee", "zz" },
  { "S last line", three, "ESC S", "echo aa \\|  bb cc \\|  zz", "zz" },
  { "s on first line", three, "ESC k k 0 s", "zzcho aa \\|  bb cc \\|  dd ee", "zz" },
  { "C middle line", three, "ESC k 0 w C", "echo aa \\|  zz|  dd ee", "zz" },
  { "D first line", three, "ESC k k 0 w D", "echo|  bb cc \\|  dd ee" },
  { "A first line", three, "ESC k k A", "echo aa \\zz|  bb cc \\|  dd ee", "zz" },
  { "A middle line", three, "ESC k A", "echo aa \\|  bb cc \\zz|  dd ee", "zz" },
  { "I middle line", three, "ESC k I", "echo aa \\|  zzbb cc \\|  dd ee", "zz" },
  { "I first line", three, "ESC k k I", "zzecho aa \\|  bb cc \\|  dd ee", "zz" },
  { "i middle line", three, "ESC k 0 w i", "echo aa \\|  zzbb cc \\|  dd ee", "zz" },
  { "a first line", three, "ESC k k 0 a", "ezzcho aa \\|  bb cc \\|  dd ee", "zz" },
  { "o first line", three, "ESC k k o", "echo aa \\|zz|  bb cc \\|  dd ee", "zz" },
  { "O last line", three, "ESC O", "echo aa \\|  bb cc \\|zz|  dd ee", "zz" },
  { "o last line", three, "ESC o", "echo aa \\|  bb cc \\|  dd ee|  zz", "zz" },
  { "x middle line", three, "ESC k 0 x", "echo aa \\| bb cc \\|  dd ee" },
  { "dd p moves a line down", three, "ESC k k d d p", "  bb cc \\|echo aa \\|  dd ee" },
  { "dd P puts it back", three, "ESC k d d P", "echo aa \\|  bb cc \\|  dd ee" },
  { "dd j P on the last line", three, "ESC k k d d j P", "  bb cc \\|echo aa \\|  dd ee" },
  { "yy p copies a line", three, "ESC k k y y p", "echo aa \\|echo aa \\|  bb cc \\|  dd ee" },
}
local function slowest(from)
  local m, fr = 0, serpis.debug.slow_frames()
  for i = from + 1, #fr do if fr[i].ms > m then m = fr[i].ms end end
  return m
end
local configs = { { "emacs", "bindkey -e" }, { "vi", "bindkey -v" } }

local function run(ci, i)
  local cfg = configs[ci]
  if not cfg then T.press("C-c C-c"); return T.finish() end
  local c = cases[i]
  if not c then return run(ci + 1, 1) end
  if state() ~= "vim-insert" then T.press("i") end
  T.press("C-c C-c")
  serpis.defer(200, function()
    if i == 1 then serpis.buffer.insert(cfg[2] .. "\r") end
    serpis.defer(i == 1 and 400 or 0, function()
      serpis.debug.paste(c[2])
      when(function() return cmdline("%") == c[2]:gsub("\n", "|"):gsub("|+$", "") end, function()
        local n0 = #serpis.debug.slow_frames()
        T.press(c[3])
        local function check()
          when(function() return cmdline("%") == c[4] end, function()
            T.check("[" .. cfg[1] .. "] " .. c[1], cmdline("%"), c[4])
            T.check("[" .. cfg[1] .. "] " .. c[1] .. ": no frame blocks", slowest(n0) < 300, true)
            run(ci, i + 1)
          end, 20)
        end
        if c[5] then
          when(function() return state() == "vim-insert" end, function()
            serpis.defer(100, function() serpis.buffer.insert(c[5]); check() end)
          end, 20)
        else
          serpis.defer(100, check)
        end
      end, 20)
    end)
  end)
end
serpis.command.run("new-terminal")
when(function() return serpis.buffer.text():find("%S") end, function() serpis.defer(700, function() run(1, 1) end) end)
