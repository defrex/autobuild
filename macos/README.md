# Autobuild for macOS

The standalone desktop launcher is experimental and requires the opt-in
`desktop-launcher` Cargo feature, enabled automatically by `macos/build.sh`.

Product: Autobuild.app opens the existing terminal UI in an embedded Ghostty
window. It includes the CLI and standard adapters. No separate installation
of Ghostty or Autobuild is needed.

## Build and open

On a Mac with macOS 13 or newer, install full Xcode with the Metal toolchain,
Rust with Cargo, and Zig 0.17.0. From the repository root run

```sh
./macos/build.sh
open target/Autobuild.app
```

The first build downloads Ghostty 1.4.0 and its build dependencies. The script
builds for the current Mac's architecture and signs the app locally. It does
not notarize it for distribution. To keep the app after cleaning the build
directory, copy it into Applications and drag it to the Dock. Rebuild and
replace the bundle to update its copy of Autobuild.

## Open a project

Choose a Git working directory in the system picker. Selecting a subdirectory
uses the same repository discovery as running `ab ui` there. Use **File →
Open Folder…** (⌘O) for a second window. Cancel leaves open windows alone.
Use ⌘W to close one window or ⌘Q to quit. Each window attaches to the existing
dispatcher or starts one with normal `ab up` setup. Closing the owner shuts
the dispatcher down. Attached windows can close independently.

## Verification

Run `./macos/test-launch.sh` on macOS or Linux to check path handling and the
exact CLI arguments. On macOS, also launch from the Dock, cancel the picker,
then reopen and select a repository. Check the board against `ab ui`, resize,
scroll, and paste into a draft. Open a different repository with ⌘O, verify
that its board is independent, and close it with the TUI quit key. Confirm
that the first window remains usable.
