vim.opt.runtimepath:prepend(vim.fn.getcwd())
vim.cmd("runtime plugin/herdr_app.lua")
assert(vim.fn.exists(":HerdrApp") == 2, "expected :HerdrApp to be available at startup")

local requests = {}
vim.system = function(argv, opts, callback)
	assert(argv[1] == "herdr-app" and #argv == 2)
	assert(argv[2] == "ls" or argv[2] == "status")
	assert(opts.timeout > 0)
	table.insert(requests, { command = argv[2], finish = callback })
end

local function content()
	return table.concat(vim.api.nvim_buf_get_lines(0, 0, -1, false), "\n")
end

local function expect_text(expected)
	assert(
		vim.wait(1000, function()
			return content():find(expected, 1, true) ~= nil
		end),
		"expected " .. expected .. " in " .. content()
	)
end

local function reply(index, command, value)
	assert(requests[index].command == command)
	requests[index].finish({ code = 0, stdout = vim.json.encode(value) })
end

local origin = vim.api.nvim_get_current_win()
vim.cmd.HerdrApp()
local board = vim.api.nvim_get_current_win()
assert(origin ~= board)
reply(1, "ls", {
	spaces = {
		{
			id = "s1",
			name = "project",
			active = true,
			tabs = {
				{
					id = "tab1",
					name = "",
					active = true,
					terminals = { { pane = "p4", terminal = "t9", app = "codex", name = vim.NIL, status = "working" } },
				},
			},
		},
	},
})
for _, label in ipairs({ "* project", "* tab1", "t9", "p4", "codex", "working" }) do
	expect_text(label)
end
assert(not vim.bo.modifiable)

vim.cmd.normal("r")
vim.cmd.HerdrApp("status")
assert(vim.api.nvim_get_current_win() == board)
reply(3, "status", { layout = "main", focused_pane = "p4", errors = { { message = "broken layout" } } })
expect_text("broken layout")
reply(2, "ls", { spaces = {} })
vim.wait(20)
expect_text("focused_pane")
expect_text("p4")

vim.cmd.normal("r")
assert(requests[4].command == "status")
requests[4].finish({ code = 1, stderr = "no running window" })
expect_text("no running window")
vim.cmd.HerdrApp()
requests[5].finish({ code = 0, stdout = "not JSON" })
expect_text("Invalid")
vim.cmd.normal("r")
reply(6, "ls", { spaces = {} })
expect_text("No open spaces")

vim.cmd.normal("r")
vim.cmd.normal("q")
assert(vim.api.nvim_get_current_win() == origin)
reply(7, "ls", { spaces = {} })
vim.wait(20)
assert(content() == "")
print("herdr-app.nvim viewer tests passed")
