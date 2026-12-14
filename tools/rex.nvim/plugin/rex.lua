if vim.g.loaded_rex_nvim_plugin then return end
vim.g.loaded_rex_nvim_plugin = true

local command = vim.api.nvim_create_user_command
command("RexFocus", function() require("rex").focus() end, {
  desc = "Focus another Rex pane in this session",
})
command("RexReference", function(opts)
  require("rex").reference(opts.line1, opts.line2)
end, { range = true, desc = "Paste the file and line range into a Rex terminal" })
command("RexSplit", function(opts) require("rex").split(opts.args) end, {
  nargs = "?", desc = "Split the Rex pane containing Neovim",
  complete = function(prefix)
    return vim.tbl_filter(function(dir) return vim.startswith(dir, prefix) end, require("rex").directions)
  end,
})
