-- Managed by Namedrop. `namedrop install` rewrites this file, so edits here are lost.
-- A key bound later in init.lua wins over the same key below.
local NAMEDROP = __LAUNCHER__
local STATE = __STATE__

local JSON_NULL = {}

local function trim(s)
	if type(s) ~= "string" then return "" end
	return (s:match("^%s*(.-)%s*$"))
end

local function utf8_char(cp)
	if cp <= 0x7F then
		return string.char(cp)
	elseif cp <= 0x7FF then
		return string.char(0xC0 + math.floor(cp / 0x40), 0x80 + (cp % 0x40))
	elseif cp <= 0xFFFF then
		return string.char(
			0xE0 + math.floor(cp / 0x1000),
			0x80 + (math.floor(cp / 0x40) % 0x40),
			0x80 + (cp % 0x40)
		)
	else
		return string.char(
			0xF0 + math.floor(cp / 0x40000),
			0x80 + (math.floor(cp / 0x1000) % 0x40),
			0x80 + (math.floor(cp / 0x40) % 0x40),
			0x80 + (cp % 0x40)
		)
	end
end

local function json_decode_pure(str)
	local pos = 1
	local len = #str
	local function skip_ws()
		local _, e = str:find("^[ \t\r\n]+", pos)
		if e then pos = e + 1 end
	end
	local parse_value
	local function parse_string()
		pos = pos + 1
		local parts = {}
		while pos <= len do
			local c = str:sub(pos, pos)
			if c == '"' then
				pos = pos + 1
				return table.concat(parts)
			elseif c == "\\" then
				local esc = str:sub(pos + 1, pos + 1)
				if esc == '"' or esc == "\\" or esc == "/" then
					parts[#parts + 1] = esc
					pos = pos + 2
				elseif esc == "b" then
					parts[#parts + 1] = "\b"; pos = pos + 2
				elseif esc == "f" then
					parts[#parts + 1] = "\f"; pos = pos + 2
				elseif esc == "n" then
					parts[#parts + 1] = "\n"; pos = pos + 2
				elseif esc == "r" then
					parts[#parts + 1] = "\r"; pos = pos + 2
				elseif esc == "t" then
					parts[#parts + 1] = "\t"; pos = pos + 2
				elseif esc == "u" then
					local hex = str:sub(pos + 2, pos + 5)
					local code = tonumber(hex, 16)
					if code == nil then error("bad unicode escape") end
					pos = pos + 6
					if code >= 0xD800 and code <= 0xDBFF and str:sub(pos, pos + 1) == "\\u" then
						local low = tonumber(str:sub(pos + 2, pos + 5), 16)
						if low and low >= 0xDC00 and low <= 0xDFFF then
							code = 0x10000 + (code - 0xD800) * 0x400 + (low - 0xDC00)
							pos = pos + 6
						end
					end
					parts[#parts + 1] = utf8_char(code)
				else
					error("bad escape")
				end
			else
				local nxt = str:find('["\\]', pos)
				if nxt == nil then error("unterminated string") end
				parts[#parts + 1] = str:sub(pos, nxt - 1)
				pos = nxt
			end
		end
		error("unterminated string")
	end
	local function parse_array()
		pos = pos + 1
		local arr = {}
		skip_ws()
		if str:sub(pos, pos) == "]" then
			pos = pos + 1
			return arr
		end
		while true do
			skip_ws()
			arr[#arr + 1] = parse_value()
			skip_ws()
			local c = str:sub(pos, pos)
			if c == "]" then
				pos = pos + 1
				return arr
			elseif c == "," then
				pos = pos + 1
			else
				error("expected , or ]")
			end
		end
	end
	local function parse_object()
		pos = pos + 1
		local obj = {}
		skip_ws()
		if str:sub(pos, pos) == "}" then
			pos = pos + 1
			return obj
		end
		while true do
			skip_ws()
			if str:sub(pos, pos) ~= '"' then error("expected string key") end
			local k = parse_string()
			skip_ws()
			if str:sub(pos, pos) ~= ":" then error("expected :") end
			pos = pos + 1
			skip_ws()
			obj[k] = parse_value()
			skip_ws()
			local c = str:sub(pos, pos)
			if c == "}" then
				pos = pos + 1
				return obj
			elseif c == "," then
				pos = pos + 1
			else
				error("expected , or }")
			end
		end
	end
	parse_value = function()
		skip_ws()
		local c = str:sub(pos, pos)
		if c == '"' then
			return parse_string()
		elseif c == "{" then
			return parse_object()
		elseif c == "[" then
			return parse_array()
		elseif str:sub(pos, pos + 3) == "true" then
			pos = pos + 4
			return true
		elseif str:sub(pos, pos + 4) == "false" then
			pos = pos + 5
			return false
		elseif str:sub(pos, pos + 3) == "null" then
			pos = pos + 4
			return nil
		else
			local s, e = str:find("^-?%d+%.?%d*[eE]?[+-]?%d*", pos)
			if s == nil then error("unexpected token at " .. tostring(pos)) end
			local num = tonumber(str:sub(s, e))
			if num == nil then error("bad number") end
			pos = e + 1
			return num
		end
	end
	local val = parse_value()
	return val
end

local function json_decode(str)
	if type(str) ~= "string" or trim(str) == "" then return nil end
	if type(rex) == "table" and type(rex.json) == "table" and type(rex.json.decode) == "function" then
		local ok, val = pcall(rex.json.decode, str)
		if ok then return val end
	end
	local ok, val = pcall(json_decode_pure, str)
	if ok then return val end
	return nil
end

local function json_escape(s)
	return (s:gsub('[%z\1-\31\\"]', function(c)
		if c == '"' then return '\\"'
		elseif c == "\\" then return "\\\\"
		elseif c == "\b" then return "\\b"
		elseif c == "\f" then return "\\f"
		elseif c == "\n" then return "\\n"
		elseif c == "\r" then return "\\r"
		elseif c == "\t" then return "\\t"
		else return string.format("\\u%04x", string.byte(c))
		end
	end))
end

local function json_encode(v)
	if v == nil or v == JSON_NULL then return "null" end
	local t = type(v)
	if t == "boolean" then return v and "true" or "false" end
	if t == "number" then return tostring(v) end
	if t == "string" then return '"' .. json_escape(v) .. '"' end
	if t == "table" then
		local count = 0
		local is_arr = true
		for k in pairs(v) do
			count = count + 1
			if type(k) ~= "number" or k < 1 or math.floor(k) ~= k then is_arr = false end
		end
		if is_arr and count == #v and count > 0 then
			local parts = {}
			for i = 1, #v do parts[i] = json_encode(v[i]) end
			return "[" .. table.concat(parts, ",") .. "]"
		end
		local parts = {}
		for k, val in pairs(v) do
			parts[#parts + 1] = '"' .. json_escape(tostring(k)) .. '":' .. json_encode(val)
		end
		return "{" .. table.concat(parts, ",") .. "}"
	end
	return "null"
end

local function endpoint()
	local status, err = rex.call("server.status")
	if status == nil then error("Namedrop could not ask Rex for its server: " .. tostring(err), 0) end
	for _, listener in ipairs(status.listeners or {}) do
		if listener.primary and listener.transport == "unix" then return "rex:" .. listener.addresses[1] end
	end
	error("Namedrop needs a Rex server that listens on a Unix socket", 0)
end

local function launcher_error(err)
	if tostring(err):find("no such file or directory", 1, true) then
		return "Namedrop's launcher " .. NAMEDROP .. " is missing. Run sh scripts/install.sh again."
	end
	return "Namedrop's launcher " .. NAMEDROP .. " could not start: " .. tostring(err) .. ". Run sh scripts/install.sh again."
end

local function run_cli_action(name, title, ctx)
	if ctx.session_id == nil or ctx.block_id == nil then error("Run this from a Rex pane", 0) end
	local argv = { NAMEDROP, "rex", "action", name, "--endpoint", endpoint(),
		"--space", ctx.session_id, "--pane", ctx.block_id }
	local result, err = rex.exec(argv, { env = { NAMEDROP_STATE_DIR = STATE }, timeout = 25 })
	if result == nil then error(launcher_error(err), 0) end
	if result.ok then return end
	if result.timed_out then
		error(title .. " did not finish within 25 s, so Rex stopped it. If Namedrop is updating, try again when the update is done.", 0)
	end
	if result.stderr ~= nil and result.stderr ~= "" then error(result.stderr, 0) end
	if result.signal ~= nil then error(title .. " stopped on " .. tostring(result.signal) .. " before it finished.", 0) end
	error(title .. " exited with status " .. tostring(result.code) .. " and printed no reason.", 0)
end

local function run_namedrop_json(argv)
	local result, err = rex.exec(argv, { env = { NAMEDROP_STATE_DIR = STATE }, timeout = 25 })
	if result == nil then return nil, launcher_error(err) end
	if result.timed_out then return nil, "Namedrop did not finish within 25 s." end
	local decoded = json_decode(result.stdout)
	if type(decoded) == "table" then
		if decoded.status == "ok" then return decoded.data, nil end
		if decoded.status == "rejected" and type(decoded.error) == "table" and decoded.error.message ~= nil then
			return nil, tostring(decoded.error.message)
		end
		if result.ok then return decoded, nil end
	end
	if result.ok then return {}, nil end
	local stderr = trim(result.stderr)
	if stderr ~= "" then return nil, stderr end
	local stdout = trim(result.stdout)
	if stdout ~= "" then return nil, stdout end
	return nil, "Namedrop exited with status " .. tostring(result.code)
end

local function is_key_unbound(key)
	local mode, subkey = key:match("^([^/]+)/(.+)$")
	if mode ~= nil then
		local ok, list = pcall(rex.bindings, { mode = mode, key = subkey })
		if ok and type(list) == "table" then return #list == 0 end
	end
	local ok, list = pcall(rex.bindings, { key = key })
	if ok and type(list) == "table" then return #list == 0 end
	return true
end

local function picked_id(selected)
	if type(selected) == "string" then return selected end
	if type(selected) == "table" then
		if type(selected.id) == "string" then return selected.id end
		if type(selected[1]) == "string" then return selected[1] end
		if type(selected[1]) == "table" and type(selected[1].id) == "string" then return selected[1].id end
	end
	return nil
end

local function is_ui_fallback(why)
	return why == "unsupported" or why == "no_client"
end

local function slugify(text)
	if type(text) ~= "string" then return "" end
	local slug = text:lower():gsub("[^a-z0-9]+", "-"):gsub("^%-+", ""):gsub("%-+$", "")
	return slug
end

local function next_free_alias(base, used, number_first)
	local stem = slugify(base)
	if stem == "" then stem = "pane" end
	if not number_first and not used[stem] then return stem end
	local n = used[stem] and 2 or 1
	while used[stem .. "-" .. tostring(n)] do
		n = n + 1
	end
	return stem .. "-" .. tostring(n)
end

local function set_pane_label(session_id, block_id, label)
	if session_id == nil or block_id == nil then return end
	pcall(rex.call, "session.set_block_label", {
		session_id = session_id,
		block_id = block_id,
		label = label,
	})
end

local function fetch_sessions(ep)
	local data = run_namedrop_json({ NAMEDROP, "--json", "rex", "sessions", "--endpoint", ep })
	local by_block = {}
	local spaces = {}
	local seen_space = {}
	if type(data) == "table" and type(data.panes) == "table" then
		for _, p in ipairs(data.panes) do
			if type(p) == "table" and type(p.block) == "string" then
				by_block[p.block] = p
				if type(p.space) == "string" and not seen_space[p.space] then
					seen_space[p.space] = true
					spaces[#spaces + 1] = { space = p.space, block = p.block }
				end
			end
		end
	end
	return by_block, spaces
end

local function fetch_space_addresses(ep, session_id, block_id)
	return run_namedrop_json({
		NAMEDROP, "--json", "--endpoint", ep,
		"--space", session_id, "--pane", block_id,
		"address", "list",
	})
end

local function fetch_all_workspaces(ep, ctx, spaces)
	local data, err = run_namedrop_json({
		NAMEDROP, "--json", "--endpoint", ep,
		"--space", ctx.session_id, "--pane", ctx.block_id,
		"address", "list", "--input-json", '{"workspaces":"all"}',
	})
	if data ~= nil then return data, nil end
	for _, entry in ipairs(spaces or {}) do
		if entry.space ~= ctx.session_id then
			local other = run_namedrop_json({
				NAMEDROP, "--json", "--endpoint", ep,
				"--space", entry.space, "--pane", entry.block,
				"address", "list", "--input-json", '{"workspaces":"all"}',
			})
			if other ~= nil then return other, nil end
		end
	end
	return nil, err
end

local function load_settings()
	local home = os.getenv("HOME")
	if home == nil or home == "" then return {} end
	local file = io.open(home .. "/.config/namedrop/settings.json", "r")
	if file == nil then return {} end
	local text = file:read("*a")
	file:close()
	local parsed = json_decode(text)
	if type(parsed) == "table" then return parsed end
	return {}
end

local function command_override(settings, key, fallback)
	local list = settings[key]
	if type(list) == "table" and #list > 0 then
		local argv = {}
		for i = 1, #list do
			if type(list[i]) ~= "string" or list[i] == "" then return fallback end
			argv[i] = list[i]
		end
		return argv
	end
	return fallback
end

local function build_subtitle(parts)
	local out = {}
	for _, p in ipairs(parts) do
		if type(p) == "string" and p ~= "" then out[#out + 1] = p end
	end
	return table.concat(out, " · ")
end

local function ui_available()
	return type(rex.ui) == "table"
		and type(rex.ui.input) == "function"
		and type(rex.ui.pick) == "function"
end

local function run_namedrop_name(ctx)
	if ctx.session_id == nil or ctx.block_id == nil then error("Run this from a Rex pane", 0) end
	if not ui_available() then return run_cli_action("name", "Name this pane", ctx) end
	local ep = endpoint()
	local used = {}
	local existing_alias = nil
	local addrs = fetch_space_addresses(ep, ctx.session_id, ctx.block_id)
	if type(addrs) == "table" then
		for _, addr in ipairs(addrs) do
			if type(addr) == "table" and not addr.retired and type(addr.alias) == "string" then
				used[addr.alias] = true
				if addr.pane_id == ctx.block_id then existing_alias = addr.alias end
			end
		end
	end
	local default_alias = existing_alias
	if default_alias == nil then
		local by_block = fetch_sessions(ep)
		local pane = by_block[ctx.block_id]
		local base = nil
		if pane ~= nil and type(pane.agent) == "string" and pane.agent ~= "" then
			base = pane.agent
		elseif type(ctx.cwd) == "string" and ctx.cwd ~= "" then
			base = ctx.cwd:match("([^/]+)/?$")
		end
		default_alias = next_free_alias(base or "term", used, false)
	end
	local text, why = rex.ui.input{
		title = "Name this pane",
		placeholder = "alias (e.g. reviewer, pi, build)",
		value = default_alias,
		confirm = "Name",
	}
	if is_ui_fallback(why) then return run_cli_action("name", "Name this pane", ctx) end
	if text == nil then return end
	local alias = trim(text):gsub("^@+", "")
	if alias == "" then return end
	local argv = {
		NAMEDROP, "--json", "--endpoint", ep,
		"--space", ctx.session_id, "--pane", ctx.block_id,
		"name", alias,
	}
	local data, err = run_namedrop_json(argv)
	if data == nil and err ~= nil and err:find("--type terminal", 1, true) then
		local picked, pwhy = rex.ui.pick{
			title = "Pane type for @" .. alias,
			placeholder = "Choose agent or terminal...",
			items = {
				{ id = "agent", title = "Agent", subtitle = "AI coding agent pane (pi or agy)", icon = "bot" },
				{ id = "terminal", title = "Terminal", subtitle = "Shell command pane", icon = "terminal" },
			},
			multiple = false,
			allow_other = false,
			confirm = "Name",
		}
		if is_ui_fallback(pwhy) then return run_cli_action("name", "Name this pane", ctx) end
		local kind = picked_id(picked)
		if kind == nil then return end
		argv[#argv + 1] = "--type"
		argv[#argv + 1] = kind
		data, err = run_namedrop_json(argv)
	end
	if data == nil then error(tostring(err), 0) end
	local final_alias = (type(data) == "table" and type(data.alias) == "string" and data.alias ~= "")
		and data.alias or alias
	set_pane_label(ctx.session_id, ctx.block_id, "@" .. final_alias)
end

local function run_namedrop_manage(ctx)
	if ctx.session_id == nil or ctx.block_id == nil then error("Run this from a Rex pane", 0) end
	if not ui_available() then return run_cli_action("manage", "Manage Namedrop names and agents", ctx) end
	local ep = endpoint()
	local addrs, err = fetch_space_addresses(ep, ctx.session_id, ctx.block_id)
	if addrs == nil then error(tostring(err), 0) end
	local by_block = fetch_sessions(ep)
	local items = {}
	local by_id = {}
	for _, addr in ipairs(addrs) do
		if type(addr) == "table" and not addr.retired and type(addr.id) == "string" and type(addr.alias) == "string" then
			by_id[addr.id] = addr
			local info = addr.pane_id and by_block[addr.pane_id] or nil
			local rt = (info and info.agent) or addr.occupant_label or addr.pane_type or "pane"
			local st = (info and info.status) or addr.agent_status or addr.lifecycle or ""
			local sub = build_subtitle({
				rt,
				st,
				addr.collaboration_disabled and "delivery off" or nil,
				addr.pane_id == ctx.block_id and "here" or nil,
			})
			local detail = (type(addr.persona) == "string" and addr.persona ~= "")
				and addr.persona or addr.selection
			items[#items + 1] = {
				id = addr.id,
				title = "@" .. addr.alias,
				subtitle = sub,
				icon = (addr.pane_type == "terminal") and "terminal" or "bot",
				detail = detail,
			}
		end
	end
	if #items == 0 then
		error("No named panes in this session yet. Press ctrl+alt+n i to name this pane.", 0)
	end
	local picked, why = rex.ui.pick{
		title = "Manage Namedrop names",
		placeholder = "Select a named pane...",
		items = items,
		multiple = false,
		allow_other = false,
		confirm = "Select",
	}
	if is_ui_fallback(why) then return run_cli_action("manage", "Manage Namedrop names and agents", ctx) end
	local addr_id = picked_id(picked)
	if addr_id == nil then return end
	local addr = by_id[addr_id]
	if addr == nil then return end
	local ops = {
		{ id = "rename", title = "Rename", subtitle = "Change @" .. addr.alias .. " to another alias", icon = "edit" },
	}
	if addr.pane_type ~= "terminal" then
		ops[#ops + 1] = {
			id = "persona",
			title = "Edit persona",
			subtitle = (type(addr.persona) == "string" and addr.persona ~= "") and addr.persona or "Currently Generic",
			icon = "user",
		}
	end
	if addr.collaboration_disabled then
		ops[#ops + 1] = { id = "enable", title = "Enable delivery", subtitle = "Resume @mention delivery to @" .. addr.alias, icon = "check" }
	else
		ops[#ops + 1] = { id = "disable", title = "Disable delivery", subtitle = "Pause @mention delivery to @" .. addr.alias, icon = "alert" }
	end
	if type(addr.pane_id) == "string" and addr.pane_id ~= "" then
		ops[#ops + 1] = { id = "jump", title = "Jump to pane", subtitle = "Focus @" .. addr.alias, icon = "arrow-right" }
	end
	ops[#ops + 1] = { id = "remove", title = "Remove name", subtitle = "Release @" .. addr.alias .. " (keeps pane and history)", icon = "trash" }
	local op_picked, op_why = rex.ui.pick{
		title = "@" .. addr.alias,
		placeholder = "Choose action...",
		items = ops,
		multiple = false,
		allow_other = false,
		confirm = "Apply",
	}
	if is_ui_fallback(op_why) then return run_cli_action("manage", "Manage Namedrop names and agents", ctx) end
	local op = picked_id(op_picked)
	if op == nil then return end
	if op == "jump" then
		local ok, ferr = rex.call("session.focus_block", { session_id = ctx.session_id, block_id = addr.pane_id })
		if ok == nil and ferr ~= nil then error("Could not focus @" .. addr.alias .. ": " .. tostring(ferr), 0) end
		return
	end
	if op == "rename" then
		local new_name, nwhy = rex.ui.input{
			title = "Rename @" .. addr.alias,
			placeholder = "new alias",
			value = addr.alias,
			confirm = "Rename",
		}
		if is_ui_fallback(nwhy) then return run_cli_action("manage", "Manage Namedrop names and agents", ctx) end
		if new_name == nil then return end
		local renamed = trim(new_name):gsub("^@+", "")
		if renamed == "" or renamed == addr.alias then return end
		local res, rerr = run_namedrop_json({
			NAMEDROP, "--json", "--endpoint", ep,
			"--space", ctx.session_id, "--pane", ctx.block_id,
			"address", "rename", "--input-json",
			json_encode({ address_id = addr.id, alias = renamed }),
		})
		if res == nil then error(tostring(rerr), 0) end
		local final_alias = (type(res) == "table" and type(res.alias) == "string" and res.alias ~= "")
			and res.alias or renamed
		if type(addr.pane_id) == "string" and addr.pane_id ~= "" then
			set_pane_label(ctx.session_id, addr.pane_id, "@" .. final_alias)
		end
		return
	end
	if op == "persona" then
		local desc, pwhy = rex.ui.input{
			title = "Persona for @" .. addr.alias,
			placeholder = "Leave empty for Generic",
			value = (type(addr.persona) == "string") and addr.persona or "",
			confirm = "Save",
		}
		if is_ui_fallback(pwhy) then return run_cli_action("manage", "Manage Namedrop names and agents", ctx) end
		if desc == nil then return end
		local cleaned = trim(desc)
		local res, perr = run_namedrop_json({
			NAMEDROP, "--json", "--endpoint", ep,
			"--space", ctx.session_id, "--pane", ctx.block_id,
			"address", "persona", "--input-json",
			json_encode({ address_id = addr.id, description = (cleaned == "" and JSON_NULL or cleaned) }),
		})
		if res == nil then error(tostring(perr), 0) end
		return
	end
	if op == "enable" or op == "disable" then
		local res, terr = run_namedrop_json({
			NAMEDROP, "--json", "--endpoint", ep,
			"--space", ctx.session_id, "--pane", ctx.block_id,
			"address", op, "--input-json",
			json_encode({ address_id = addr.id }),
		})
		if res == nil then error(tostring(terr), 0) end
		return
	end
	if op == "remove" then
		local res, derr = run_namedrop_json({
			NAMEDROP, "--json", "--endpoint", ep,
			"--space", ctx.session_id, "--pane", ctx.block_id,
			"address", "remove", "--input-json",
			json_encode({ address_id = addr.id }),
		})
		if res == nil then error(tostring(derr), 0) end
		if type(addr.pane_id) == "string" and addr.pane_id ~= "" then
			set_pane_label(ctx.session_id, addr.pane_id, "")
		end
		return
	end
end

local function run_namedrop_jump(ctx)
	if ctx.session_id == nil or ctx.block_id == nil then error("Run this from a Rex pane", 0) end
	if not ui_available() then return run_cli_action("jump", "Jump to agent", ctx) end
	local ep = endpoint()
	local by_block, spaces = fetch_sessions(ep)
	local listing, err = fetch_all_workspaces(ep, ctx, spaces)
	if listing == nil then
		error(tostring(err or "No active Namedrop sessions found."), 0)
	end
	local items = {}
	local targets = {}
	local workspaces = (type(listing) == "table" and type(listing.workspaces) == "table") and listing.workspaces or {}
	for _, ws in ipairs(workspaces) do
		if type(ws) == "table" and type(ws.addresses) == "table" then
			local ws_label = type(ws.label) == "string" and ws.label or ""
			for _, addr in ipairs(ws.addresses) do
				if type(addr) == "table" and not addr.retired and type(addr.pane_id) == "string" and addr.pane_id ~= "" then
					local info = by_block[addr.pane_id]
					local target_session = (info and info.space) or (ws.current and ctx.session_id) or nil
					if target_session ~= nil then
						local key = target_session .. "\t" .. addr.pane_id
						local rt = (info and info.agent) or addr.occupant_label or addr.pane_type or "pane"
						local st = (info and info.status) or addr.agent_status or addr.lifecycle or "ready"
						local pending = tonumber(addr.pending_count or addr.waiting_messages)
						local sub = build_subtitle({
							rt,
							st,
							ws_label ~= "" and ("#" .. ws_label) or nil,
							(pending ~= nil and pending > 0) and (tostring(pending) .. " pending") or nil,
							addr.pane_id == ctx.block_id and "here" or nil,
						})
						local detail = (type(addr.persona) == "string" and addr.persona ~= "")
							and addr.persona or addr.selection
						targets[key] = {
							session_id = target_session,
							block_id = addr.pane_id,
							alias = addr.alias or addr.pane_id,
						}
						items[#items + 1] = {
							id = key,
							title = "@" .. (addr.alias or addr.pane_id),
							subtitle = sub,
							icon = (addr.pane_type == "terminal") and "terminal" or "bot",
							detail = detail,
						}
					end
				end
			end
		end
	end
	if #items == 0 then
		error("No named panes found across Rex sessions. Press ctrl+alt+n i to name a pane.", 0)
	end
	local picked, why = rex.ui.pick{
		title = "Jump to agent",
		placeholder = "Filter by @alias, runtime, or session...",
		items = items,
		multiple = false,
		allow_other = false,
		confirm = "Jump",
	}
	if is_ui_fallback(why) then return run_cli_action("jump", "Jump to agent", ctx) end
	local id = picked_id(picked)
	if id == nil then return end
	local target = targets[id]
	if target ~= nil then
		local ok, ferr = rex.call("session.focus_block", {
			session_id = target.session_id,
			block_id = target.block_id,
		})
		if ok == nil and ferr ~= nil then
			error("Could not focus @" .. target.alias .. ": " .. tostring(ferr), 0)
		end
	end
end

local function run_namedrop_spawn(ctx)
	if ctx.session_id == nil or ctx.block_id == nil then error("Run this from a Rex pane", 0) end
	if not ui_available() then return run_cli_action("spawn", "Spawn named agent", ctx) end
	local rt_picked, rt_why = rex.ui.pick{
		title = "Spawn named agent (1/3): Runtime",
		placeholder = "Choose agent or terminal...",
		items = {
			{ id = "pi", title = "pi", subtitle = "Coding agent (pi)", icon = "bot" },
			{ id = "agy", title = "Antigravity (agy)", subtitle = "Coding agent (agy)", icon = "bot" },
			{ id = "terminal", title = "Terminal", subtitle = "Named shell pane", icon = "terminal" },
		},
		multiple = false,
		allow_other = false,
		confirm = "Next",
	}
	if is_ui_fallback(rt_why) then return run_cli_action("spawn", "Spawn named agent", ctx) end
	local runtime_choice = picked_id(rt_picked)
	if runtime_choice == nil then return end

	local pl_picked, pl_why = rex.ui.pick{
		title = "Spawn named agent (2/3): Placement",
		placeholder = "Where should the new pane open?",
		items = {
			{ id = "right", title = "Split right", subtitle = "Open beside this pane", icon = "arrow-right" },
			{ id = "down", title = "Split down", subtitle = "Open below this pane", icon = "plus" },
			{ id = "window", title = "New tab", subtitle = "Open in a new Rex window", icon = "folder" },
		},
		multiple = false,
		allow_other = false,
		confirm = "Next",
	}
	if is_ui_fallback(pl_why) then return run_cli_action("spawn", "Spawn named agent", ctx) end
	local placement = picked_id(pl_picked)
	if placement == nil then return end

	local ep = endpoint()
	local used = {}
	local addrs = fetch_space_addresses(ep, ctx.session_id, ctx.block_id)
	if type(addrs) == "table" then
		for _, addr in ipairs(addrs) do
			if type(addr) == "table" and not addr.retired and type(addr.alias) == "string" then
				used[addr.alias] = true
			end
		end
	end
	local stem = runtime_choice == "terminal" and "term" or runtime_choice
	local suggested = next_free_alias(stem, used, true)
	local alias_in, awhy = rex.ui.input{
		title = "Spawn named agent (3/3): Name",
		placeholder = "alias (without @)",
		value = suggested,
		confirm = runtime_choice == "terminal" and "Spawn" or "Next",
	}
	if is_ui_fallback(awhy) then return run_cli_action("spawn", "Spawn named agent", ctx) end
	if alias_in == nil then return end
	local alias = trim(alias_in):gsub("^@+", "")
	if alias == "" then return end

	local persona = nil
	if runtime_choice ~= "terminal" then
		local p_in, pwhy = rex.ui.input{
			title = "Persona for @" .. alias .. " (optional)",
			placeholder = "Press Enter to skip (Generic)",
			value = "",
			confirm = "Spawn",
		}
		if is_ui_fallback(pwhy) then return run_cli_action("spawn", "Spawn named agent", ctx) end
		if p_in == nil then return end
		local cleaned = trim(p_in)
		if cleaned ~= "" then persona = cleaned end
	end

	local settings = load_settings()
	local command = nil
	if runtime_choice == "pi" then
		command = command_override(settings, "pi_command", { "pi" })
	elseif runtime_choice == "agy" then
		command = command_override(settings, "agy_command", { "agy" })
	end

	local spawn_args = {
		session_id = ctx.session_id,
		label = "@" .. alias,
	}
	if type(ctx.cwd) == "string" and ctx.cwd ~= "" then spawn_args.cwd = ctx.cwd end
	if command ~= nil then spawn_args.command = command end

	local spawned, spawn_err
	if placement == "window" then
		spawned, spawn_err = rex.call("session.new_window", spawn_args)
	else
		spawn_args.block_id = ctx.block_id
		spawn_args.direction = placement
		spawned, spawn_err = rex.call("session.new_split", spawn_args)
	end
	if spawned == nil then
		error("Could not spawn @" .. alias .. ": " .. tostring(spawn_err), 0)
	end

	local new_block_id = nil
	if type(spawned) == "table" then
		if type(spawned.block_id) == "string" then
			new_block_id = spawned.block_id
		elseif type(spawned.block_ids) == "table" and type(spawned.block_ids[1]) == "string" then
			new_block_id = spawned.block_ids[1]
		elseif type(spawned.block) == "table" and type(spawned.block.id) == "string" then
			new_block_id = spawned.block.id
		end
	end
	if new_block_id == nil then return end

	local pane_type = runtime_choice == "terminal" and "terminal" or "agent"
	local bind_argv = {
		NAMEDROP, "--json", "--endpoint", ep,
		"--space", ctx.session_id, "--pane", new_block_id,
		"name", alias, "--type", pane_type,
	}
	if persona ~= nil then
		bind_argv[#bind_argv + 1] = "--persona"
		bind_argv[#bind_argv + 1] = persona
	end
	local bound, bind_err = run_namedrop_json(bind_argv)
	if bound == nil then
		error("Spawned pane, but Namedrop could not bind @" .. alias .. ": " .. tostring(bind_err), 0)
	end
	local final_alias = (type(bound) == "table" and type(bound.alias) == "string" and bound.alias ~= "")
		and bound.alias or alias
	set_pane_label(ctx.session_id, new_block_id, "@" .. final_alias)
end

if type(rex.mode) == "function" then
	rex.mode("namedrop", { exclusive = true })
end
if is_key_unbound("ctrl+alt+n") then
	rex.bind("ctrl+alt+n", "client.mode.enter", { name = "namedrop", once = true })
end

local native_handlers = {
	name = run_namedrop_name,
	manage = run_namedrop_manage,
	jump = run_namedrop_jump,
	spawn = run_namedrop_spawn,
}

__ACTIONS__

for _, a in ipairs(actions) do
	local name, title, key = a[1], a[2], a[3]
	local handler = native_handlers[name]
	rex.action{
		name = "namedrop_" .. name,
		title = title,
		category = "Namedrop",
		keywords = "namedrop mention agent " .. name,
		run = handler or function(ctx)
			run_cli_action(name, title, ctx)
		end,
	}
	if key ~= nil and is_key_unbound(key) then rex.bind(key, "namedrop_" .. name) end
end

rex.action{ name = "namedrop_about", title = "About Namedrop", category = "Namedrop",
	description = "Which Namedrop install this Rex configuration loaded",
	run = function()
		local env = {}
		for _, k in ipairs({ "HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR", "REX_SERVER" }) do
			env[k] = os.getenv(k)
		end
		return { module = debug.getinfo(1, "S").source, launcher = NAMEDROP, state = STATE, env = env }
	end }

rex.exec.start({ NAMEDROP, "rex", "ensure", "--from-server" },
	{ env = { NAMEDROP_STATE_DIR = STATE }, detach = true, stdout = false, stderr = false })
