local T = dofile(os.getenv("SERPIS_TEST_DIR") .. "/lib.lua")
local function recalled()
  serpis.buffer.insert("echo aa \\\r")
  serpis.defer(300, function()
    serpis.buffer.insert("bb cc\r")
    serpis.defer(300, function() T.press("<up>") end)
  end)
end
local function pasted(text) return function() serpis.debug.paste(text) end end
local cases = {
  { "k x on a recalled command's first line", recalled, "ESC k 0 x", "cho aa \\|bb cc" },
  { "k $ x, j 0 x on a recalled command", recalled, "ESC k $ x j 0 x", "echo aa|b cc" },
  { "A after k on a recalled command", recalled, "ESC k A", "echo aa \\zz|bb cc", "zz" },
  { "u after x on a recalled command's first line", recalled, "ESC k 0 x u", "echo aa \\|bb cc" },
  { "k x on a paste ending in newlines", pasted("echo aa \\\n  bb cc\n\n"), "ESC k k k 0 x", "cho aa \\|  bb cc" },
  { "x on each line of a paste", pasted("echo aa \\\n  bb cc\n\n"), "ESC k k k $ x j $ x", "echo aa|  bb c" },
  { "a after k on a paste ending in newlines", pasted("echo aa \\\n  bb cc\n\n"), "ESC k k k $ a", "echo aa \\zz|  bb cc", "zz" },
  { "u after x on a paste ending in newlines", pasted("echo aa \\\n  bb cc\n\n"), "ESC k k k 0 x u", "echo aa \\|  bb cc" },
  { "dd on a paste's second line", pasted("echo aa \\\n  bb cc\nls"), "ESC k d d", "echo aa \\|ls" },
  { "dw on a continuation line", function()
    serpis.buffer.insert("echo aa \\\r")
    serpis.defer(300, function() serpis.buffer.insert("bb cc") end)
  end, "ESC 0 d w k 0 x", "echo aa \\|> cc" },
}
dofile(os.getenv("SERPIS_TEST_DIR") .. "/terminal_vim_lib.lua")(T, {
  { "%", "bindkey -e", "%" },
  { "% vi", "bindkey -v", "%" },
  { "🐍", "bindkey -e; PROMPT='🐍 '", "🐍 " },
}, nil, cases)
