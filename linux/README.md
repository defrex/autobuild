# Autobuild for Linux

The standalone desktop launcher is experimental and requires the opt-in
`desktop-launcher` Cargo feature, enabled automatically by `linux/install.sh`.

Product: Launch **Autobuild** from the desktop and choose a Git working
directory in the terminal. Click a recent folder or press Enter to open it
in the same window. Move the selection with the mouse, arrow keys or j/k.
Select **Open New…** (Ctrl+O) for the system folder picker. Canceling the
picker returns to the list. Escape closes the launcher.

The launcher remembers the last six distinct folders opened through the app,
most recent first. Missing folders disappear from the list. To clear the list,
delete `${XDG_STATE_HOME:-$HOME/.local/state}/autobuild/desktop/recent.json`.

Each window attaches to the repository’s existing dispatcher or starts
`ab up` with its normal first-run setup. Closing the window that started
the dispatcher shuts it down. Closing an attached window leaves it running.

The launcher uses a private copy of Ghostty's GTK executable and resources,
with a dedicated application ID and no shell prompt. It ignores personal
Ghostty settings. Use Ctrl+Shift+V to paste, Ctrl+= or Ctrl+- to zoom, and
Ctrl+Shift+W to close the window. The usual TUI controls still apply.

## Install for the current user

Build on Linux with Rust, Cargo, Bash, Zenity and Ghostty 1.4. The installer
expects the Arch Linux package layout under `/usr`. To use an unpacked copy
of the Ghostty, ghostty-shell-integration and ghostty-terminfo packages, set
`GHOSTTY_PREFIX` to their extracted `usr` directory. The host needs Git, Zenity
and the shared libraries required by that build of Ghostty.

```sh
./linux/install.sh
```

The install is independent of the checkout. To skip the picker, pass a folder
to the installed launcher, for example

```sh
"${XDG_DATA_HOME:-$HOME/.local/share}/autobuild/desktop/autobuild" "$PWD"
```

Re-run the installer to update the app. Run `./linux/test-launch.sh` to check
the launcher arguments without a display.
