local terminal = "com.superlogical.terminal"
local command = ...
if command == nil then command = { "nvim" } end

assert(type(command) == "table" and type(command[1]) == "string" and command[1] ~= "",
  "rex-nvim: the command must be a list starting with an executable name or path")
local count = 0
for index, value in pairs(command) do
  assert(type(index) == "number" and index >= 1 and index % 1 == 0 and type(value) == "string",
    "rex-nvim: each command argument must be a string in an ordered list")
  count = count + 1
end
for index = 1, count do
  assert(command[index] ~= nil, "rex-nvim: the command list must not contain gaps")
end

rex.action{
  name = "nvim",
  title = "Open Neovim in a split",
  run = function(ctx)
    local source = { block_id = assert(ctx.block_id, "Select a Rex terminal pane first") }
    local size = assert(rex.block.call(terminal, "size", source))
    local process = assert(rex.block.call(terminal, "process", source))
    local cwd = (process.foreground or {}).cwd or (process.child or {}).cwd
    return assert(rex.session.new_split{
      anchor_id = source.block_id,
      direction = size.columns >= 160 and "horizontal" or "vertical",
      side = "after",
      focus = true,
      layout = rex.layout.block{
        flavor = terminal .. ".shell",
        label = "Neovim",
        options = { command = command, cwd = assert(cwd, "Cannot read the terminal's working directory") },
      },
    })
  end,
}
