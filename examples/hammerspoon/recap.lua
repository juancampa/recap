-- recap.lua
-- A global hotkey that opens the triage web UI of recap, and the
-- recapNotify() function that triagent calls through `hs -c`.
--
-- Install: copy this file to ~/.hammerspoon/, then add this line to init.lua:
--   require("recap").bind({ "cmd", "alt" }, "q")
--
-- Options (the third argument of bind):
--   url  The URL of the recap server. The default is "http://127.0.0.1:7717/".

-- Triagent runs `hs -c`, which needs the IPC module.
require("hs.ipc")

local M = {}

local opts = {}

-- Open the triage web UI in the default browser. `path` is the address of a
-- view or of an object, for example "/items#<item id>". Without `path`, the
-- function opens the Items view.
function M.openTriage(path)
    local base = (opts.url or "http://127.0.0.1:7717/"):gsub("/+$", "")
    hs.urlevent.openURL(base .. (path or "/"))
end

-- Show a notification. A click on the notification opens `path` in the
-- triage web UI.
function recapNotify(title, text, path)
    hs.notify.new(function() M.openTriage(path) end, {
        title = title,
        informativeText = text,
        withdrawAfter = 0,
    }):send()
end

-- require("recap").bind({ "cmd", "alt" }, "q")
function M.bind(mods, key, options)
    opts = options or {}
    return hs.hotkey.bind(mods, key, function() M.openTriage() end)
end

return M
