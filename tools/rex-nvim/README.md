# rex-nvim

Open Neovim beside your shell with `rex do nvim`. Rex splits the current terminal pane in half and moves focus to the editor. Neovim starts in the working directory of the foreground process, so you can `cd` into a project and start editing there.

At **160 columns or wider**, Neovim opens on the right. In a narrower pane, it opens below the shell so you keep the full width for editing.

![Running rex do nvim in a 160-column shell opens Neovim on the right, where the user opens nvim.lua.](assets/rex-nvim.gif)

## Installation

You need Rex and Neovim. By default, Rex looks for `nvim` on its login shell's `PATH`. Tested on macOS with Rex 1.0.1 (API revision 31) and Neovim 0.12.7.

From the directory containing [nvim.lua](nvim.lua), copy the plugin and its license into your Rex configuration directory.

```sh
mkdir -p "$HOME/.config/rex/plugins/rex-nvim"
cp nvim.lua LICENSE "$HOME/.config/rex/plugins/rex-nvim/"
```

Add the following lines to your Rex configuration (normally `~/.config/rex/init.lua`). The second line enables the optional keyboard shortcut.

```lua
dofile(os.getenv("HOME") .. "/.config/rex/plugins/rex-nvim/nvim.lua")
rex.bind("ctrl+q>ctrl+v", "nvim")
```

Apply the configuration from a Rex terminal.

```sh
rex config check && rex config reload
```

## Usage

Run `rex do nvim` in the pane you want to split. If you enabled the shortcut, press **Ctrl+Q**, then **Ctrl+V** in that pane. Each invocation opens a new Neovim instance.

To uninstall, remove the lines you added to your Rex configuration, run `rex config reload`, then remove the `rex-nvim` directory you copied into `plugins`.

## Editor configuration

By default, Neovim starts with its usual configuration. To choose an executable or pass startup arguments, replace the `dofile(...)` line in your Rex configuration with the following example. Adjust the paths for your installation.

```lua
local home = os.getenv("HOME")
local load_nvim = assert(loadfile(home .. "/.config/rex/plugins/rex-nvim/nvim.lua"))
load_nvim({ "/opt/homebrew/bin/nvim", "-u", home .. "/.config/nvim/work.lua" })
```

The first entry is the executable name or absolute path. Each remaining entry is one argument, so a path containing spaces belongs in a single string. Omit `"-u"` and its path to use Neovim's usual configuration. Run `rex config check && rex config reload` after editing. Both the command and the keyboard shortcut use the new settings the next time you open a pane.

## Testing

Run the integration test from the plugin source directory.

```sh
nvim --headless -u NONE -i NONE -l tests/live.lua
```

If `rex` is outside your `PATH`, set `REX_TEST_BIN` to the absolute path of the Rex CLI. The test starts a Rex server in a temporary home directory and runs the action in 159- and 160-column panes. It checks the split direction, focus, and working directory, then reloads the Rex configuration and starts Neovim with a custom executable and init file.

## License

[Friend License (MIT-equivalent)](LICENSE)
