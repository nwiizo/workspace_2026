if vim.g.loaded_herdr_app then
	return
end
vim.g.loaded_herdr_app = true

vim.api.nvim_create_user_command("HerdrApp", function(args)
	local view = args.args == "" and "ls" or args.args
	if view ~= "ls" and view ~= "status" then
		error("Usage: HerdrApp [ls|status]")
	end
	require("herdr_app").open(view)
end, {
	nargs = "?",
	complete = function(prefix)
		return vim.tbl_filter(function(view)
			return vim.startswith(view, prefix)
		end, { "ls", "status" })
	end,
	desc = "Inspect the Herdr desktop window",
})
