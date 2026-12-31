---@meta

---@class SshSession
---@field name string The name the palette lists it under.
---@field user_name ?string Login name (your local one if left out).
---@field ip string Host name or address.

---@class Server
---@field name string The name the palette lists it under.
---@field address string Host name or address, with a port if not 7717.

---@alias Value<T> T | fun(): T

---A colour: "#rrggbb", "#rgb", "#rrggbbaa", or an integer like 0x1e1e2e.
---@alias Color string | integer

---@class TerminalColors
---@field foreground ?Value<Color> Text drawn in the default colour.
---@field background ?Value<Color> The grid's default background.
---@field cursor ?Value<Color> The cursor.
---@field selection_foreground ?Value<Color> Text of selected cells.
---@field selection_background ?Value<Color> Fill behind selected cells.
---@field ansi ?Value<Color>[] The 16 ANSI colours in order: black, red, ..., bright_white.
---@field black ?Value<Color>
---@field red ?Value<Color>
---@field green ?Value<Color>
---@field yellow ?Value<Color>
---@field blue ?Value<Color>
---@field magenta ?Value<Color>
---@field cyan ?Value<Color>
---@field white ?Value<Color>
---@field bright_black ?Value<Color>
---@field bright_red ?Value<Color>
---@field bright_green ?Value<Color>
---@field bright_yellow ?Value<Color>
---@field bright_blue ?Value<Color>
---@field bright_magenta ?Value<Color>
---@field bright_cyan ?Value<Color>
---@field bright_white ?Value<Color>

---@alias BindFn
---| fun(self: Pyonji, binding: string, action: function)

---@class Config
---@field font_family ?Value<string> An installed font family for the grid.
---@field font_size ?Value<number> Grid font size in points.
---@field line_height ?Value<number> Line height as a multiple of font_size.
---@field ligatures ?Value<boolean> Join character sequences like -> into the font's ligatures (default true).
---@field status_height ?Value<number> Status bar height as a multiple of line_height (default 1.0).
---@field fullscreen ?Value<boolean> Start in fullscreen.
---@field shell ?Value<string> Shell this machine's sessions run, by name or path (the user's own if left out).
---@field default_cwd ?Value<string> Directory this machine's sessions start in, from the home directory if relative.
---@field ssh_sessions ?SshSession[] SSH targets to offer in the palette.
---@field servers ?Server[] Pyonji servers on other machines to offer in the palette.
---@field server_listen ?Value<string> Address to let other machines connect to this one's sessions at, like "0.0.0.0". Anyone on the local network or Tailscale can then use them. Read when the server starts.
---@field colors ?TerminalColors The terminal's colours; any left out keep their current value.

---@class Pyonji
---@field current_tab integer Index of the tab in front (0-based).
---@field font_size number Grid font size in points.
---@field line_height number Grid line height as a multiple of font_size.
---@field font_family ?string Grid font family, if one is set.
---@field ligatures boolean Whether the grid's font joins ligatures.
---@field rows integer Rows in the grid.
---@field cols integer Columns in the grid.
---@field active_session ?integer Session id of the focused pane.
---@field tab_count integer Number of non-empty tabs.
---@field detached_sessions integer[] Ids of detached (hidden) sessions.
---@field server ?string Name of the other machine the focused session is on; nil when it is on this one.
---@field ssh_sessions SshSession[] SSH targets from the config.
---@field sessions table<integer, table<integer, integer>> Session ids of each tab's panes, by tab.
---@field bind BindFn Run `action` when the key sequence `binding` is pressed.
---@field register fun(self: Pyonji, name: string, action: function) Add `action` to the command palette as `name`.
---@field config fun(self: Pyonji, config: Config) Apply settings: font, size, cwd, SSH targets.
---@field connect fun(self: Pyonji?, name: string?, place: ("tab" | "split")?) Open a session on a server from `servers` or at an address, or on this machine if none is given.
---@field open_palette fun(self: Pyonji?) Command palette: filter, pick, run.
---@field open_sessions fun(self: Pyonji?) List running and detached sessions to switch to.
---@field open_servers fun(self: Pyonji?) Open a session on another machine, or one it already has.
---@field open_detached fun(self: Pyonji?) List hidden sessions to attach again.
---@field open_releases fun(self: Pyonji?) Check GitHub for a newer Pyonji build.
---@field open_opener fun(self: Pyonji?) Pick a file or directory to open in a new session.
---@field open_lua fun() Open the lua prompt in the status bar.
---@field open_rename fun(self: Pyonji?) Rename the focused session in the status bar.
---@field rename (fun(self: Pyonji, session: integer, name: string): boolean) | (fun(self: Pyonji, name: string): boolean) Rename a session (the focused one if none is given).
---@field detach fun(self: Pyonji): boolean Hide the focused session without closing it.
---@field attach fun(self: Pyonji, session: integer, tab: integer?): boolean Put a detached session back in a tab (the current one by default).
---@field close fun(self: Pyonji, session: integer?): boolean Close a session (the focused one if none is given).
---@field move_to fun(self: Pyonji, tab: integer): boolean Move the focused session into another tab.
---@field split fun(self: Pyonji, direction: string): integer? Split the focused pane ("h" or "v"); returns the new session id.
---@field create_session fun(self: Pyonji, dir: string?, tab: integer?, direction: string?, parent: integer?): integer Start a session, optionally in `dir`, a tab, or split off `parent`.
---@field switch_tab fun(self: Pyonji?, tab: integer): boolean Go to a tab, opening a session if that slot is empty.
---@field next_tab fun(self: Pyonji): integer Go to the next tab; returns its index.
---@field prev_tab fun(self: Pyonji): integer Go to the previous tab; returns its index.
---@field focus_next_pane fun(self: Pyonji): integer? Move focus to the next pane; returns its session id.
---@field focus_pane fun(self: Pyonji): boolean Toggle focus mode: the focused pane fills the tab and the others wait in the background. Returns whether it is on.
---@field pane_focused boolean Whether the current tab is in focus mode.
---@field write fun(self: Pyonji, session: integer, text: string): boolean Send `text` to a session as if typed.
---@field reload_config fun(self: Pyonji) Read init.lua from disk again.
---@field toggle_fullscreen fun(self: Pyonji): boolean Enter or leave fullscreen; returns the new state.
---@field toggle_decorations fun(self: Pyonji) Show or hide the window's title bar and borders.
---@field toggle_status_bar fun(self: Pyonji) Show or hide the status bar.
---@field quit fun(self: Pyonji) Close every session and exit.

---@type Pyonji
py = py or {};

py:config({
    -- An installed font family. Left out, the platform's monospace is used.
    -- font_family = "Iosevka",
    font_size = 24,
    line_height = 1.1,
    -- Join sequences like -> and != when the font has ligatures for them.
    ligatures = true,
    fullscreen = false,
    default_cwd = nil,
    ssh_sessions = {
        -- { name = "server", user_name = "root", ip = "192.168.1.100" }
    },
    -- Machines running `pyonji-server`. Their sessions keep running while
    -- nobody is connected. Ones on the local network or Tailscale are found
    -- without being named here; see `py.open_servers()`.
    servers = {
        -- { name = "pi", address = "192.168.1.101" }
    },
    -- Terminal colours. Set any subset; the rest keep their defaults.
    -- Bundled schemes: colors = require("lua.themes").catppuccin_mocha
    -- (also tokyo_night, gruvbox_dark, dracula, nord, one_dark,
    -- solarized_dark, rose_pine, catppuccin_latte, pyonji).
    -- colors = {
    --     foreground = "#c6d0f5",
    --     background = "#181818",
    --     cursor = "#dcdcdc",
    --     selection_foreground = "#181818",
    --     selection_background = "#c9a7e8",
    --     red = "#d46c8a",
    --     bright_blue = "#6c8cd8",
    --     -- or all 16 at once, black through bright_white:
    --     -- ansi = { "#36384a", "#d46c8a", ... },
    -- },
});

-- Open Commands with this shortcut. Remap it here.
py:bind('<ctrl-shift>p', py.open_palette());

--[[
-- Methods are callable two ways:
--  * py:method(...) runs the action immediately and returns a real value
--    (e.g. py:create_session() returns the new session id)
--  * py.method(...) returns a callback instead, which can be used with py:bind
py:bind({ "ctrl", "shift" }, "F", py.open_palette());
py:bind({ "ctrl", "shift" }, "S", py.open_sessions());

-- Focus mode: the focused pane takes the whole tab, the others wait behind
-- it. Moving to the next pane brings that one to the front instead.
py:bind('<ctrl-b> z', py.focus_pane());

-- Commands, copy, and paste have default shortcuts. Add a sequence if preferred:
py:bind('<ctrl-b> p', py.open_palette());

-- py:register adds a command to the palette. The
-- argument names are read off the function, so they show up as <placeholders>:
py:register("open", function (...)
    print(...);
end);
--]]
