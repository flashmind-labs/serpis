-- Vim's block cursor over proportional text (a chat's prompt and replies) is one width, an "n"
-- of the font, whatever the character under it; cursor-block-fixed-width = false sizes it to
-- the character.
local T = dofile(os.getenv("SERPIS_TEST_DIR") .. "/lib.lua")
local d = serpis.debug
serpis.keys.scheme("vim")

local function block() return d.composer_state().block end
local shots = os.getenv("SERPIS_TEST_SHOTS")
local function shot(name) if shots then d.screenshot(shots .. "/vim-cursor-" .. name .. ".png") end end
local widths = {}
local function near(a, b) return a and b and math.abs(a - b) < 0.5 end

local steps = {
  { "i", nil },
  { function() d.text("x iiii MMMM") end, nil },
  { "ESC 0 f i", function() widths.i = block().w; shot("i") end },
  { "f M", function() widths.M = block().w; shot("M") end },
  { function() T.check("the block is one width on i and M", near(widths.i, widths.M), true) end, nil },
  { "C-k 0", function() widths.t1 = block() and block().w end },
  { "l l l", function() widths.t2 = block() and block().w end },
  { function() T.check("in the transcript too", near(widths.t1, widths.t2), true); serpis.var.set("cursor-block-fixed-width", false) end, nil },
  { "j 0", function() widths.i2 = block().w end },
  { "f M", function() widths.M2 = block().w end },
  { function() T.check("off, it is as wide as its character", widths.M2 > widths.i2 + 2, true) end, nil },
}
local i = 0
local function step()
  i = i + 1
  local s = steps[i]
  if not s then return T.finish() end
  if type(s[1]) == "string" then T.press(s[1]) else s[1]() end
  serpis.defer(400, function() if s[2] then s[2]() end serpis.defer(200, step) end)
end
serpis.defer(1000, step)
