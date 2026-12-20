---Terminal colour schemes to hand to `py:config({ colors = ... })`.
---
---    local themes = require("lua.themes")
---    py:config({ colors = themes.catppuccin_mocha })
---
---`ansi` lists the 16 colours in order: black, red, green, yellow, blue,
---magenta, cyan, white, then the bright variants of each.

---@type table<string, TerminalColors>
local themes = {}

themes.pyonji = {
    foreground = "#c6d0f5",
    background = "#181818",
    cursor = "#dcdcdc",
    selection_foreground = "#181818",
    selection_background = "#c9a7e8",
    ansi = {
        "#36384a", "#d46c8a", "#82b87e", "#d9b88a", "#6c8cd8", "#c896c8", "#72b4a8", "#949cb4",
        "#484b5e", "#d46c8a", "#82b87e", "#d9b88a", "#6c8cd8", "#c896c8", "#72b4a8", "#888fa8",
    },
}

themes.catppuccin_mocha = {
    foreground = "#cdd6f4",
    background = "#1e1e2e",
    cursor = "#f5e0dc",
    selection_foreground = "#cdd6f4",
    selection_background = "#585b70",
    ansi = {
        "#45475a", "#f38ba8", "#a6e3a1", "#f9e2af", "#89b4fa", "#f5c2e7", "#94e2d5", "#bac2de",
        "#585b70", "#f38ba8", "#a6e3a1", "#f9e2af", "#89b4fa", "#f5c2e7", "#94e2d5", "#a6adc8",
    },
}

themes.catppuccin_latte = {
    foreground = "#4c4f69",
    background = "#eff1f5",
    cursor = "#dc8a78",
    selection_foreground = "#4c4f69",
    selection_background = "#acb0be",
    ansi = {
        "#5c5f77", "#d20f39", "#40a02b", "#df8e1d", "#1e66f5", "#ea76cb", "#179299", "#acb0be",
        "#6c6f85", "#d20f39", "#40a02b", "#df8e1d", "#1e66f5", "#ea76cb", "#179299", "#bcc0cc",
    },
}

themes.tokyo_night = {
    foreground = "#c0caf5",
    background = "#1a1b26",
    cursor = "#c0caf5",
    selection_foreground = "#c0caf5",
    selection_background = "#283457",
    ansi = {
        "#15161e", "#f7768e", "#9ece6a", "#e0af68", "#7aa2f7", "#bb9af7", "#7dcfff", "#a9b1d6",
        "#414868", "#f7768e", "#9ece6a", "#e0af68", "#7aa2f7", "#bb9af7", "#7dcfff", "#c0caf5",
    },
}

themes.gruvbox_dark = {
    foreground = "#ebdbb2",
    background = "#282828",
    cursor = "#ebdbb2",
    selection_foreground = "#ebdbb2",
    selection_background = "#504945",
    ansi = {
        "#282828", "#cc241d", "#98971a", "#d79921", "#458588", "#b16286", "#689d6a", "#a89984",
        "#928374", "#fb4934", "#b8bb26", "#fabd2f", "#83a598", "#d3869b", "#8ec07c", "#ebdbb2",
    },
}

themes.dracula = {
    foreground = "#f8f8f2",
    background = "#282a36",
    cursor = "#f8f8f2",
    selection_foreground = "#f8f8f2",
    selection_background = "#44475a",
    ansi = {
        "#21222c", "#ff5555", "#50fa7b", "#f1fa8c", "#bd93f9", "#ff79c6", "#8be9fd", "#f8f8f2",
        "#6272a4", "#ff6e6e", "#69ff94", "#ffffa5", "#d6acff", "#ff92df", "#a4ffff", "#ffffff",
    },
}

themes.nord = {
    foreground = "#d8dee9",
    background = "#2e3440",
    cursor = "#d8dee9",
    selection_foreground = "#d8dee9",
    selection_background = "#434c5e",
    ansi = {
        "#3b4252", "#bf616a", "#a3be8c", "#ebcb8b", "#81a1c1", "#b48ead", "#88c0d0", "#e5e9f0",
        "#4c566a", "#bf616a", "#a3be8c", "#ebcb8b", "#81a1c1", "#b48ead", "#8fbcbb", "#eceff4",
    },
}

themes.one_dark = {
    foreground = "#abb2bf",
    background = "#282c34",
    cursor = "#528bff",
    selection_foreground = "#abb2bf",
    selection_background = "#3e4451",
    ansi = {
        "#282c34", "#e06c75", "#98c379", "#e5c07b", "#61afef", "#c678dd", "#56b6c2", "#abb2bf",
        "#5c6370", "#e06c75", "#98c379", "#e5c07b", "#61afef", "#c678dd", "#56b6c2", "#ffffff",
    },
}

themes.solarized_dark = {
    foreground = "#839496",
    background = "#002b36",
    cursor = "#93a1a1",
    selection_foreground = "#93a1a1",
    selection_background = "#073642",
    ansi = {
        "#073642", "#dc322f", "#859900", "#b58900", "#268bd2", "#d33682", "#2aa198", "#eee8d5",
        "#002b36", "#cb4b16", "#586e75", "#657b83", "#839496", "#6c71c4", "#93a1a1", "#fdf6e3",
    },
}

themes.rose_pine = {
    foreground = "#e0def4",
    background = "#191724",
    cursor = "#524f67",
    selection_foreground = "#e0def4",
    selection_background = "#403d52",
    ansi = {
        "#26233a", "#eb6f92", "#31748f", "#f6c177", "#9ccfd8", "#c4a7e7", "#ebbcba", "#e0def4",
        "#6e6a86", "#eb6f92", "#31748f", "#f6c177", "#9ccfd8", "#c4a7e7", "#ebbcba", "#e0def4",
    },
}

return themes
