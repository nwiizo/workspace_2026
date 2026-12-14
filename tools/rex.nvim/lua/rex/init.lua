local client = require("rex.client")
local M = { directions = { "right", "below", "left", "above" } }
local config = {}

function M.setup(opts)
  opts = opts or {}
  vim.validate("bin", opts.bin, "string", true)
  vim.validate("server", opts.server, "string", true)
  config = { bin = opts.bin, server = opts.server }
end

local function pick(pane, prompt, terminal_only, on_choice)
  pane.run({ "block", "ls", "-s", pane.anchor, "--json" }, nil, function(stdout)
    local ok, result = pcall(vim.json.decode, stdout)
    if not ok or type(result) ~= "table" or not vim.islist(result.blocks) then
      client.notify("Unexpected response from rex block ls.")
      return
    end
    local items = {}
    for _, block in ipairs(result.blocks) do
      if type(block) == "table" and type(block.block_id) == "string" and block.block_id ~= ""
          and block.block_id ~= pane.anchor and block.placement == "placed"
          and (not terminal_only or block.creator_name == "com.superlogical.terminal") then
        table.insert(items, block)
      end
    end
    if #items == 0 then
      client.notify("No other eligible pane in this session.", vim.log.levels.INFO)
      return
    end
    vim.ui.select(items, {
      prompt = prompt,
      format_item = function(block)
        return ("%s  [%s]"):format(block.label or block.flavor or "pane", block.block_id:sub(-8))
      end,
    }, function(block)
      if block then on_choice(block.block_id) end
    end)
  end)
end

function M.focus()
  local pane = client.for_pane(config)
  if not pane then return end
  pick(pane, "Focus Rex pane", false, function(id)
    pane.run({ "focus", "-s", pane.anchor, id })
  end)
end

function M.split(direction)
  if direction == nil or direction == "" then direction = "right" end
  if not vim.list_contains(M.directions, direction) then
    client.notify("Choose a split direction: " .. table.concat(M.directions, ", "))
    return
  end
  local pane = client.for_pane(config)
  if pane then
    pane.run({ "split", "-s", pane.anchor, "-b", pane.anchor, "--split=" .. direction, "-c", vim.fn.getcwd() })
  end
end

function M.reference(first, last)
  local path = vim.api.nvim_buf_get_name(0)
  if vim.bo.buftype ~= "" or path == "" or path:find("%c") or path:match("^%a[%w+.-]*://") then
    client.notify("Open a named file with a printable path to paste a reference.")
    return
  end
  first = first or vim.api.nvim_win_get_cursor(0)[1]
  last = last or first
  local ref = path .. ":" .. first
  if last ~= first then ref = ref .. "-" .. last end
  local pane = client.for_pane(config)
  if not pane then return end
  pick(pane, "Paste " .. ref .. " into Rex terminal", true, function(id)
    local input = { block_id = id, event = { type = "paste", payload = { text = ref } } }
    pane.run({ "api", "call", "-s", pane.anchor, "block.event", "-" }, vim.json.encode(input))
  end)
end

return M
