-- Run from the plugin directory with nvim --headless -u NONE -i NONE -l tests/live.lua
local rex = vim.fn.exepath(vim.env.REX_TEST_BIN or "rex")
assert(rex ~= "", "Set REX_TEST_BIN to the Rex CLI path")
local root = assert(vim.uv.fs_realpath(assert(vim.uv.fs_mkdtemp("/tmp/rex-nvim-XXXXXX"))))
local project = root .. "/project with spaces"
vim.fn.mkdir(project)
local endpoint = "unix://" .. root .. "/server.sock"
local plugin = vim.fn.getcwd() .. "/nvim.lua"
local config = root .. "/init.lua"
vim.fn.writefile({ ("dofile(%q)"):format(plugin) }, config)
local env = {
  HOME = root, TMPDIR = root, SHELL = "/bin/sh", REX_CONFIG = config, REX_SERVER = endpoint,
  PATH = vim.fs.dirname(vim.fn.exepath("nvim")) .. ":/usr/bin:/bin",
  XDG_CONFIG_HOME = root .. "/config", XDG_DATA_HOME = root .. "/data",
}
local server = vim.system({
  rex, "server", "run", "--listen", endpoint, "--config", config, "--state-dir", root, "--restore=false",
}, { clear_env = true, env = env })

local function cli(...)
  local argv = { rex, "--autostart=false", ... }
  local result = vim.system(argv, { clear_env = true, env = env, text = true }):wait(5000)
  assert(result.code == 0, result.stderr)
  return vim.json.decode(result.stdout)
end

local function check(columns, direction)
  local session = cli("new", "--json", "-c", project, "--shell=none", "--", "/bin/cat")
  local anchor = session.initial_windows[1].block_ids[1]
  env.REX_BLOCK = anchor
  env.REX_SESSION = session.session_id

  cli("block", "call", "resize", vim.json.encode({ columns = columns, rows = 40 }))

  local opened = cli("do", "nvim", "--json")
  local target = assert(opened.block_ids[1])
  local window = cli("api", "call", "-s", anchor, "session.view", "{}").windows[1]
  local split = window.layers[1].layout.split
  assert(split.direction == direction and split.before.block_id == anchor and split.after.block_id == target,
    "split the original pane in the expected direction")
  assert(window.focused_block_id == target, "focus Neovim")
  assert(vim.wait(5000, function()
    local process = cli("block", "call", "-b", target, "process").foreground
    return process and process.name == "nvim" and process.cwd == project
  end, 50), "Neovim should run in the source directory")
end

local ok, err = xpcall(function()
  assert(vim.wait(5000, function() return vim.uv.fs_stat(root .. "/server.sock") ~= nil end))
  assert(cli("whoami", "--json").pid == server.pid, "use the isolated Rex server")
  check(160, "horizontal")
  check(159, "vertical")

  local binary = root .. "/custom nvim"
  assert(vim.uv.fs_symlink(vim.fn.exepath("nvim"), binary))
  local init = root .. "/editor profile.lua"
  local marker = root .. "/editor-started"
  vim.fn.writefile({ ("vim.fn.writefile({ vim.v.argv[1] }, %q)"):format(marker) }, init)
  vim.fn.writefile({
    ("local load_nvim = assert(loadfile(%q))"):format(plugin),
    ("load_nvim({ %q, '-u', %q })"):format(binary, init),
  }, config)
  cli("config", "reload", "--json")
  check(160, "horizontal")
  assert(vim.wait(3000, function() return vim.fn.filereadable(marker) == 1 end),
    "Neovim should load the configured init file")
  assert(vim.fn.readfile(marker)[1] == binary, "Neovim should start via the configured executable")
end, debug.traceback)
server:kill(15)
server:wait(5000)
vim.fn.delete(root, "rf")
assert(ok, err)
print("rex-nvim live tests passed")
