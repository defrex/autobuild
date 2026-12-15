# Autobuild for Linux

Product: Launch **Autobuild** from the desktop and choose a Git working
directory. Launch it again for another repository. Each window runs its own
`ab ui`. Run `ab up` separately if you want a dispatcher.

The launcher uses a private copy of Ghostty's GTK executable and resources,
with a dedicated application ID and no shell prompt. It ignores personal
Ghostty settings. Use Ctrl+Shift+V to paste, Ctrl+= or Ctrl+- to zoom, and
Ctrl+Shift+W to close the window. The usual TUI controls still apply.

## Install for the current user

Build on Linux with Rust, Cargo, Bash, Zenity and Ghostty 1.4. The installer
expects the Arch Linux package layout under `/usr`. To use an unpacked copy
of the Ghostty, ghostty-shell-integration and ghostty-terminfo packages, set
`GHOSTTY_PREFIX` to their extracted `usr` directory. The host needs Zenity,
Git and the shared libraries required by that build of Ghostty.

```sh
./linux/install.sh
```

The install is independent of the checkout. To skip the picker, pass a folder
to the installed launcher, for example

```sh
"${XDG_DATA_HOME:-$HOME/.local/share}/autobuild/desktop/autobuild" "$PWD"
```

Re-run the installer to update the app. Run `./linux/test-launch.sh` to check
folder selection, cancellation and argument handling without a display.
