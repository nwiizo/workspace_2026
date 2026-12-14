-- Run from the plugin root with nvim --headless -u NONE -i NONE -l tests/live.lua
vim.opt.runtimepath:prepend(vim.fn.getcwd())
vim.cmd.runtime("plugin/rex.lua")
assert(vim.fn.exists(":RexReference") == 2, ":RexReference must be available before setup")

local bin = vim.fn.exepath(vim.env.REX_TEST_BIN or "rex")
assert(bin ~= "", "Set REX_TEST_BIN to the full path of the Rex CLI")
local tmp = assert(vim.uv.fs_mkdtemp("/tmp/rex-nvim-XXXXXX"))
local dir = assert(vim.uv.fs_realpath(tmp))
local endpoint = "unix://" .. dir .. "/server.sock"
local env = { HOME = dir, PATH = "/usr/bin:/bin", SHELL = "/bin/sh", TMPDIR = dir }
local server = vim.system({
  bin, "server", "run", "--listen", endpoint, "--config", "/dev/null",
  "--state-dir", dir, "--restore=false",
}, { clear_env = true, env = env })

local function cli(args)
  local argv = vim.list_extend({ bin, "--autostart=false", "-S", endpoint }, args)
  local result = vim.system(argv, { clear_env = true, env = env, text = true }):wait(4000)
  assert(result.code == 0, result.stderr)
  return result.stdout
end

local function eventually(predicate, message)
  assert(vim.wait(4000, predicate, 25), message)
end

local function exercise()
  eventually(function() return vim.uv.fs_stat(dir .. "/server.sock") ~= nil end, "server start")
  local received = dir .. "/received"
  local session = vim.json.decode(cli({ "new", "--json", "--shell=none", "--", "/usr/bin/tee", received }))
  local anchor = session.initial_windows[1].block_ids[1]
  local other = vim.json.decode(cli({ "new", "--json", "--shell=none", "--", "/bin/cat" }))
  local rex = require("rex")
  rex.setup({ bin = bin, server = endpoint })
  local messages = {}
  vim.notify = function(msg) table.insert(messages, msg) end
  vim.env.REX_BLOCK = nil
  vim.cmd.RexSplit("right")
  assert((messages[1] or ""):find("REX_BLOCK", 1, true), "explain missing pane context")
  vim.env.REX_BLOCK = anchor
  local function blocks()
    return vim.json.decode(cli({ "block", "ls", "-s", anchor, "--json" })).blocks
  end
  vim.cmd.RexSplit("below")
  eventually(function() return #blocks() == 2 end, "split in the source session")
  local target
  for _, block in ipairs(blocks()) do
    if block.block_id ~= anchor then target = block.block_id end
  end
  assert(#vim.json.decode(cli({ "block", "ls", "-s", other.session_id, "--json" })).blocks == 1)

  -- list_blocks includes live blocks that have no pane to select.
  local hidden = vim.json.decode(cli({ "run", "-s", anchor, "--json", "--shell=none", "--", "/bin/cat" }))
  local detached_id = hidden.block_ids[1]
  cli({ "api", "call", "-s", anchor, "session.detach_block", vim.json.encode({ block_id = detached_id }) })
  assert(vim.iter(blocks()):any(function(block)
    return block.block_id == detached_id and block.placement == "detached"
  end), "detached block remains in the session inventory")

  local choose, items, opts
  vim.ui.select = function(list, options, callback) items, opts, choose = list, options, callback end
  local function picker(command, expected)
    choose = nil
    vim.cmd(command)
    eventually(function() return choose ~= nil end, command .. " did not open its picker")
    assert(#items == 1 and items[1].block_id == expected, "only the other eligible pane")
    assert(opts.format_item(items[1]):find("shell", 1, true), "display the pane's label")
  end
  cli({ "focus", "-s", anchor, anchor })
  local function focused()
    return vim.json.decode(cli({ "session", "inspect", session.session_id, "--json" })).windows[1].focused_block_id
  end
  picker("RexFocus", target)
  choose(nil)
  assert(focused() == anchor)
  picker("RexFocus", target)
  choose(items[1])
  eventually(function() return focused() == target end, "focus the selected pane")

  vim.cmd.edit(vim.fn.fnameescape(dir .. "/source $example.lua"))
  vim.api.nvim_buf_set_lines(0, 0, -1, false, { "one", "two", "three" })
  vim.env.REX_BLOCK = target
  picker("2,3RexReference", anchor)
  vim.cmd.enew({ bang = true })
  choose(items[1])
  eventually(function()
    return cli({ "capture", "-s", anchor, "-b", anchor, "--trim", "--unwrap" })
      :find(dir .. "/source $example.lua:2-3", 1, true) ~= nil
  end, "paste the original buffer and range into the chosen terminal")
  assert(vim.fn.getfsize(received) == 0, "pasting must leave the line unsubmitted")
  cli({ "send-key", "-s", anchor, "-b", anchor, "enter" })
  eventually(function()
    return vim.deep_equal(vim.fn.readfile(received), { dir .. "/source $example.lua:2-3" })
  end, "the terminal receives exactly the reference")
  local before = #messages
  vim.cmd.RexReference()
  assert(#messages > before and messages[#messages]:find("file"), "explain unnamed buffer")
  vim.api.nvim_buf_set_name(0, dir .. "/two\nlines.lua")
  before = #messages
  vim.cmd.RexReference()
  assert(#messages > before and messages[#messages]:find("printable path", 1, true),
    "reject a newline before offering a terminal paste")

  vim.env.REX_BLOCK = anchor
  picker("RexFocus", target)
  cli({ "block", "close", "-s", anchor, target })
  before = #messages
  choose(items[1])
  eventually(function() return #messages > before end, "report the closed pane")
  assert(messages[#messages]:find("focus failed", 1, true))
  before = #messages
  vim.cmd.RexFocus()
  eventually(function() return #messages > before end, "explain empty picker")
  assert(messages[#messages]:find("No other eligible pane", 1, true))

  local tab = vim.json.decode(cli({ "run", "-s", anchor, "--json", "--shell=none", "--", "/bin/cat" }))
  cli({ "focus", "-s", anchor, anchor })
  picker("RexFocus", tab.block_ids[1])
  choose(items[1])
  eventually(function()
    return vim.json.decode(cli({ "session", "inspect", session.session_id, "--json" })).active_window_id
      == tab.window_id
  end, "select the window containing the chosen pane")
end

local ok, err = xpcall(exercise, debug.traceback)
if not ok and vim.fn.filereadable(dir .. "/received") == 1 then
  print("Terminal input:", vim.inspect(vim.fn.readfile(dir .. "/received", "b")))
end
server:kill(15)
server:wait(4000)
vim.fn.delete(dir, "rf")
assert(ok, err)
print("rex.nvim live tests passed")
