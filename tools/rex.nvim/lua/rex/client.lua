local M = {}

function M.notify(message, level)
  vim.notify("rex.nvim: " .. message, level or vim.log.levels.ERROR)
end

local function executable()
  if vim.env.REX_BIN_DIR then
    local bundled = vim.fs.joinpath(vim.env.REX_BIN_DIR, "rex")
    if vim.fn.executable(bundled) == 1 then return bundled end
  end
  return "rex"
end

-- Capture the endpoint and the initiating pane together for the life of this action.
function M.for_pane(config)
  local anchor = vim.env.REX_BLOCK
  if not anchor or anchor == "" then
    M.notify("Open Neovim in a Rex pane (REX_BLOCK is missing).")
    return
  end
  local prefix = { config.bin or executable(), "--autostart=false" }
  if config.server then vim.list_extend(prefix, { "-S", config.server }) end
  local function run(args, stdin, on_success)
    local argv = vim.list_extend(vim.list_slice(prefix), args)
    local ok, err = pcall(vim.system, argv, { text = true, stdin = stdin, timeout = 10000 },
      vim.schedule_wrap(function(result)
        if result.code ~= 0 then
          local detail = vim.trim(result.stderr or "")
          M.notify(args[1] .. " failed: " .. (detail ~= "" and detail or ("exit " .. result.code)))
        elseif on_success then
          on_success(result.stdout)
        end
      end))
    if not ok then M.notify("Cannot start Rex: " .. tostring(err)) end
  end
  return { anchor = anchor, run = run }
end

return M
