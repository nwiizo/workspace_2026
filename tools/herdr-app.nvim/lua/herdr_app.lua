local M = {}
local api = vim.api
local buffer
local request = 0

local function label(value)
	if type(value) == "string" and value ~= "" then
		return (value:gsub("%c", " "))
	end
end

local function list(value, field)
	assert(vim.islist(value), "expected an array for " .. field)
	return value
end

local function row(item, fallback)
	local name = label(item.name) or label(item.id) or fallback
	return (item.active == true and "* " or "  ") .. name
end

local function spaces_lines(data)
	local lines = { "Herdr App   (* active)", "" }
	for _, space in ipairs(list(data.spaces, "spaces")) do
		table.insert(lines, row(space, "Space"))
		for _, tab in ipairs(list(space.tabs, "tabs")) do
			table.insert(lines, "  " .. row(tab, "Tab"))
			for _, term in ipairs(list(tab.terminals, "terminals")) do
				local fields = {}
				for _, key in ipairs({ "terminal", "pane", "app", "name", "status" }) do
					local value = label(term[key])
					if value then
						table.insert(fields, value)
					end
				end
				table.insert(lines, "      " .. table.concat(fields, "  "))
			end
		end
	end
	if #data.spaces == 0 then
		table.insert(lines, "No open spaces")
	end
	return lines
end

local function status_lines(data)
	assert(type(data) == "table" and not vim.islist(data), "expected a status object")
	local lines = { "Herdr App   window status", "" }
	for _, key in ipairs(vim.fn.sort(vim.tbl_keys(data))) do
		local value = data[key]
		-- Keep structured errors and overlays, including fields added by newer clients.
		local display = type(value) == "string" and label(value) or vim.json.encode(value)
		table.insert(lines, key .. ": " .. display)
	end
	return lines
end

local function write(buf, lines)
	vim.bo[buf].modifiable = true
	api.nvim_buf_set_lines(buf, 0, -1, false, lines)
	vim.bo[buf].modifiable = false
end

local function refresh(buf, view)
	request = request + 1
	local current = request
	local argv = { vim.g.herdr_app_cmd or "herdr-app", view }
	local function on_result(result)
		if request ~= current or not api.nvim_buf_is_valid(buf) then
			return
		end
		if result.code ~= 0 then
			local detail = vim.trim(result.stderr or "")
			if detail == "" then
				detail = "exit code " .. result.code
			end
			write(buf, vim.split("herdr-app " .. view .. " failed: " .. detail, "\n", { plain = true }))
			return
		end
		local render = view == "ls" and spaces_lines or status_lines
		local parsed, lines = pcall(function()
			return render(vim.json.decode(result.stdout))
		end)
		if not parsed then
			lines = { "Invalid herdr-app " .. view .. " response: " .. tostring(lines):gsub("%c", " ") }
		end
		write(buf, lines)
	end
	local ok, err = pcall(vim.system, argv, { text = true, timeout = 3000 }, vim.schedule_wrap(on_result))
	if not ok then
		write(buf, { "Could not start herdr-app: " .. tostring(err):gsub("%c", " ") })
	end
end

function M.open(view)
	if not buffer or not api.nvim_buf_is_valid(buffer) then
		buffer = api.nvim_create_buf(false, true)
		vim.bo[buffer].bufhidden = "wipe"
		api.nvim_buf_set_name(buffer, "herdr-app://window")
		vim.bo[buffer].filetype = "herdr-app"
		vim.keymap.set("n", "r", function()
			refresh(buffer, vim.b[buffer].herdr_app_view)
		end, { buffer = buffer, desc = "Refresh Herdr App" })
		vim.keymap.set("n", "q", function()
			if #api.nvim_list_wins() == 1 then
				vim.cmd.bdelete()
			else
				vim.cmd.close()
			end
		end, { buffer = buffer, desc = "Close Herdr App viewer" })
	end
	local win = vim.fn.bufwinid(buffer)
	if win == -1 then
		win = api.nvim_open_win(buffer, true, { split = "below" })
	else
		api.nvim_set_current_win(win)
	end
	vim.wo[win].wrap = view == "status"
	vim.b[buffer].herdr_app_view = view
	write(buffer, { "Loading herdr-app " .. view .. "…" })
	refresh(buffer, view)
end

return M
