on run argv
    set suffix to "/" & (item 1 of argv)
    tell application id "com.superlogical.rex"
        repeat 30 times
            set targets to (every session whose id ends with suffix)
            if (count targets) = 1 then
                show (item 1 of targets)
                activate
                return
            end if
            delay 0.1
        end repeat
    end tell
    error "Rex.app could not find the session on its connected hosts."
end run
