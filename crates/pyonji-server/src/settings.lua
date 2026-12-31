-- Stands in for the app while a server reads the config. Of all it can say
-- only a few settings are the server's business; everything else is let be.
-- Returns what `py:config` is told of those.

local dir = ...
local wanted = { "shell", "default_cwd", "server_listen" }
local found = {}

-- Whatever a config asks of the app: something it can index, call, count and
-- compare without getting anywhere.
local nothing = {}
local function itself() return nothing end
local function zero() return 0 end
local function no() return false end
local meta = {
    -- Nothing at any number, so that going through it with `ipairs` ends.
    __index = function(_, key)
        if type(key) == "string" then return nothing end
    end,
    __newindex = function() end,
    __call = itself,
    __add = zero, __sub = zero, __mul = zero, __div = zero, __mod = zero,
    __idiv = zero, __pow = zero, __unm = zero,
    __lt = no, __le = no,
    __concat = function() return "" end,
    __tostring = function() return "" end,
}
setmetatable(nothing, meta)

py = setmetatable({
    config = function(_, settings)
        for _, key in ipairs(wanted) do
            local value = settings[key]
            if value ~= nil then
                if type(value) == "function" then value = value() end
                found[key] = value
            end
        end
    end,
}, meta)

print = function() end
Keybind = itself
package.path = dir .. "/?.lua;" .. package.path
-- The app brings modules of its own.
table.insert(package.searchers, function() return itself end)

return found
