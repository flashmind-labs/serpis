local T = dofile(os.getenv("SERPIS_TEST_DIR") .. "/lib.lua")
serpis.keys.scheme("vim")
serpis.var.set("confirm-quit-processes", "never")
local function when(ready, f, n)
  n = n or 150
  if ready() or n == 0 then return f() end
  serpis.defer(100, function() when(ready, f, n - 1) end)
end
local function slowest()
  local m = 0
  for _, f in ipairs(serpis.debug.slow_frames()) do if f.ms > m then m = f.ms end end
  return m
end
local function line() return (serpis.buffer.text():gsub("%s+$", ""):match("[^\n]*$")) end
serpis.command.run("new-terminal")
when(function() return serpis.buffer.text():find("%S") end, function()
  serpis.defer(700, function()
    serpis.debug.paste("echo “héllo wörld” — ünïcödé 日本語 ‘quotes’ «and» more … ñ")
    serpis.defer(500, function()
      T.press("ESC 0 i DEL ESC $ x 0 x")
      serpis.defer(1500, function()
        T.check("edits across non-ASCII text", line(), "% cho “héllo wörld” — ünïcödé 日 本 語  ‘quotes’ «and» more …")
        T.check("no frame blocks for a second", slowest() < 1000, true)
        T.press("i C-c C-c")
        T.finish()
      end)
    end)
  end)
end)
