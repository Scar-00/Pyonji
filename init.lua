---@alias Os
---| 'windows'
---| 'linux'
---| 'macos'
---| 'unknown'

---@return Os
function Os()
    local current_os = os.getenv("OS") or "";
    if string.match(current_os, "Windows") then
        return 'windows';
    end
    return 'unknown';
end

local function replace_root(dir)
    local active = py.active_session;
    local main = py:create_session(dir, 1);
    py:close(active);
    py:switch_tab(1);
    py:detach();
    py:attach(main, 0);
    return main;
end

function Def()
    if py.tab_count > 1 then
        print("already workspace active");
        return
    end

    local dirs = {
        ['windows'] = "C:/dev/learning",
        ['unix'] = "~/dev",
        ['macos'] = "~/dev",
    };

    local dir = dirs[Os()];

    local main = replace_root(dir);
    py:rename(main, "main");
end

function Work(current)
    local main = nil;
    if current then
        main = replace_root("C:/aimline/src/dfm-git3");
    else
        local next_tab = NextFreeTab();
        if next_tab == nil then
            return;
        end
        main = py:create_session("C:/aimline/src/dfm-git3", next_tab);
    end
    py:rename(main, "aimline-main");
end

function PY(current)
    local main = nil;
    if current then
        main = replace_root("C:/dev/learning/pyonji");
    else
        local next_tab = NextFreeTab();
        if next_tab == nil then
            return;
        end
        main = py:create_session("C:/dev/learning/pyonji", next_tab)
    end
    py:rename(main, "nvim-py");
    py:write(main, "nvim .\r");
end

local function open(path)
    local tab = NextFreeTab();
    if tab == nil then
        return;
    end
    local session = py:create_session(path, tab);
    py:switch_tab(tab);
    return session;
end

py:register("open", open);

py:config({
    font_family = "Iosevka Term",
    font_size = 30.0,
    line_height = 1.1,
    fullscreen = false,
    ssh_sessions = {
        { name = "ive", ip = "192.168.178.20", },
        { name = "box", user_name = "ahri", ip = "192.168.178.49", },
    },
    status_height = 0.75,
    shell = "bash",
});

function NextFreeTab()
    local tab_count = #py.sessions;
    if tab_count < 9 then
        return tab_count;
    end
    return nil;
end

py:bind('<ctrl-b> l', py.open_lua());
py:bind('<ctrl-b> r', py.open_rename());
py:bind('<ctrl-b> f', py.open_sessions());
py:bind('<ctrl-b> o', function ()
    local session = open("/home/ahri/dev/core/");
    if session ~= nil then
        py:write(session, "nvim core.h\r");
    end
end);

for i = 1, 9 do
    py:bind('<ctrl-b> ' .. i, py.switch_tab(i - 1));
end

py:config({
    editor = "nvim",
});

py:bind('<alt-shift> q', function()
    py:close(py.active_session);
end)

py:bind('<ctrl-b> v', py.split('v'));
py:bind('<ctrl-b> h', py.split('h'));
py:bind('<ctrl-b> w', py.focus_next_pane());

DetachedSessions = {};

py:bind('<ctrl-b> d', function()
    local session = py.active_session;
    if py:detach() then
        table.insert(DetachedSessions, session);
    end
end)

py:bind('<ctrl-b> a', function ()
    local session = table.remove(DetachedSessions);
    if session ~= nil then
        py:attach(session, math.min(py.current_tab + 1, 9));
    end
end)

py:bind('<ctrl-b> p', py.open_palette());
py:bind('<ctrl-b> right', function()
    local tab = NextFreeTab();
    if tab == nil then return; end
    py:move_to(tab);
end)

py:bind('<ctrl-b> left', function()
    local tab = math.max(py.current_tab - 1, 0);
    py:move_to(tab);
end)

function CleanUpWorkspace()
    local tabs = {};

    for _, tab in pairs(py.sessions) do
        for _, session in pairs(tab) do
            table.insert(tabs, session);
        end
    end

    local tab = 0;
    for _, session in pairs(tabs) do
        py:attach(session, tab);
        tab = math.min(tab + 1, 8);
    end
end

py:register('clean', CleanUpWorkspace);

local themes = require("lua.themes");

py:register('theme', function(name)
    if themes[name] == nil then
        local names = {};
        for theme in pairs(themes) do
            table.insert(names, theme);
        end
        table.sort(names);
        print("themes: " .. table.concat(names, ", "));
        return;
    end
    py:config({ colors = themes[name] });
end);
