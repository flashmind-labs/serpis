local T = dofile(os.getenv('SERPIS_TEST_DIR') .. '/lib.lua')
local b, d, feed = serpis.buffer, serpis.debug, serpis.keys.feed
serpis.keys.scheme('vim')
serpis.var.set('confirm-quit-processes', 'never')

local function wait_for(text, next, n)
  if b.text():find(text, 1, true) then return serpis.defer(100, next) end
  n = n or 80
  if n == 0 then T.check('terminal shows ' .. text, false, true); return T.finish() end
  serpis.defer(100, function() wait_for(text, next, n - 1) end)
end

local function row()
  return (b.text():gsub('%s+$', ''):match('[^\n]*$'))
end

local function open()
  serpis.command.run('new-terminal')
  return b.current()
end

local function foreground_program()
  local command = [[python3 -uc 'import os, tty; tty.setraw(0); os.write(1, b"\x1b[?2004lRAW> READY"); b=os.read(0,1); os.write(1, b"\r\nGOT="+b.hex().encode()+b"\r\n")']]
  local id = b.create('terminal', 'raw input probe', {command = command})
  b.show(id)
  wait_for('RAW> READY', function()
    feed('ESC u i Q')
    wait_for('GOT=', function()
      T.check('copy-mode undo sends nothing to a raw-mode program', row(), 'GOT=51')
      T.finish()
    end)
  end)
end

local function latency()
  open()
  wait_for('% ', function()
    d.paste('echo ' .. string.rep('é', 500))
    wait_for(string.rep('é', 24), function()
      local l = 0
      for text in (b.text() .. '\n'):gmatch('(.-)\n') do
        l = l + 1
        if text:sub(1, 7) == '% echo ' then break end
      end
      feed('ESC')
      b.set_cursor(l, 3)
      local start = serpis.time()
      feed('i Q')
      T.check('moving into Insert across Unicode does not block the UI for a second', serpis.time() - start < 1, true)
      wait_for('% Qecho ', foreground_program)
    end)
  end)
end

local function no_bracketed_paste()
  open()
  wait_for('% ', function()
    b.insert('unset zle_bracketed_paste\r')
    serpis.defer(350, function()
      b.insert('echo original')
      wait_for('echo original', function()
        feed('ESC o')
        T.check('o without bracketed paste does not enter Insert', b.modes()[1], 'vim-normal')
        T.check('o without bracketed paste leaves command alone', row(), '% echo original')
        latency()
      end)
    end)
  end)
end

local first = open()
wait_for('% ', function()
  b.insert('echo before\r')
  wait_for('\nbefore', function()
    d.paste('e\204\129xyz')
    wait_for('e\204\129xyz', function()
      feed('ESC 0 f x r Z')
      serpis.defer(200, function()
        T.check('replace x after a decomposed e-acute', row(), '% e\204\129Zyz')
        feed('0 x')
        T.check('x deletes the whole grapheme', row(), '% Zyz')
        feed('g g V j')
        local line, col = b.cursor()
        local region = b.region()
        T.check('precondition: visual selection', region ~= nil, true)
        open()
        b.show(first)
        local new_line, new_col = b.cursor()
        T.check('opening a second terminal leaves the copy cursor', new_line == line and new_col == col, true)
        T.check('opening a second terminal leaves the visual selection', b.region() == region, true)
        d.paste('PASTED')
        wait_for('PASTED', function()
          T.check('pasting keeps the visual selection', b.region() == region, true)
          feed('ESC')
          serpis.keys.scheme('regular')
          feed('Q')
          serpis.defer(250, function()
            T.check('disabling Vim makes the terminal accept keys', row():find('PASTEDQ', 1, true) ~= nil, true)
            serpis.keys.scheme('vim')
            no_bracketed_paste()
          end)
        end)
      end)
    end)
  end)
end)
