# rwm

Window-manager helpers for Regolith, for both i3 and sway: one resident daemon plus subcommands.

It replaces the separate resident helper scripts with a single program that keeps one IPC connection to the window manager. Each helper is a module that stays off until a drop-in configuration file enables it.

The scope is window-manager helpers for now. The project may grow into a more general Regolith command-line tool later.

## Commands

- `rwm daemon [--verbose]` runs the resident process for the window manager named by `I3SOCK` or `SWAYSOCK` (or, under i3, by the X root window). One daemon runs per window-manager socket; a second one exits at once. It exits when no module is enabled and when the window manager exits, and it survives an in-place i3 restart.
- `rwm focus` asks the daemon to focus the previously focused window. It fails when no daemon with the `focus` module enabled serves the window manager.
- `rwm gestures [--variable NAME=VALUE]... 'swipe:<fingers>:<direction>=<command>'...` hands touchpad swipe bindings to the daemon, whether it runs already or starts later.

Start the daemon from the window-manager configuration, with `exec` so that no shell stays behind:

```
exec --no-startup-id exec rwm daemon
```

## Configuration

Modules are switched on by TOML drop-ins named `*.toml` in, from lowest to highest precedence:

1. `/usr/share/regolith/rwm/conf.d` (packages)
2. `/etc/regolith/rwm/conf.d` (the administrator)
3. `$XDG_CONFIG_HOME/regolith/rwm/conf.d`, `~/.config/regolith/rwm/conf.d` by default (the user)

A file replaces the file of the same name in a lower directory. The remaining files are applied in name order, so a value set in a later file wins. The daemon reads them again on every window-manager reload and switches modules on and off without restarting. Problems are logged with the file they come from, and the rest of the configuration still applies.

```toml
[focus]
enabled = true
stay_in_workspace = false

[workspace-memory]
enabled = true

[gestures]
enabled = true
```

Log lines go to stderr as `rwm: <component>: <message>`. Only warnings and errors are logged unless the daemon runs with `--verbose`.

## Modules

### focus (i3 and sway)

Toggles between the two most recently focused windows, skipping windows marked `ignore_focus`; with `stay_in_workspace`, only windows on the focused workspace qualify. A toggle is requested by a binding whose command is `nop rwm focus` (no process starts per key press), by `rwm focus`, or by `SIGUSR1` to the process named in `$XDG_RUNTIME_DIR/swap_focus.pid`, which the daemon writes while the module is on:

```
bindsym $mod+period nop rwm focus
```

### workspace-memory (i3)

Moves workspaces back to their monitor when it returns after sleep, undocking or suspend, as sway does. Monitors are identified by their EDID (connector name as a fallback), so two monitors of the same model are told apart and a monitor that returns on another connector is recognised. Workspaces assigned to outputs in the i3 configuration are left to i3. Under sway the module stays off; sway does this itself.

### gestures (i3)

Runs window-manager commands for three- and four-finger (and more) touchpad swipes, as sway's `bindgesture` does, from XInput 2.4 gesture events. The bindings come from `rwm gestures`, typically run from the i3 configuration with `exec_always`:

```
exec_always --no-startup-id rwm gestures \
    'swipe:3:left=workspace next_on_output' \
    'swipe:3:right=workspace prev_on_output'
```

The direction is the axis the fingers moved furthest along; cancelled swipes are ignored. Commands go to i3 over the daemon's IPC connection. Under sway the module stays off; sway has `bindgesture`.

## Building

```
cargo build --release --locked
```

`debian/` builds the `rwm` package with `dpkg-buildpackage -b`.

## Licence

GPL-2.0-or-later (see `LICENSE`). The `focus` module is a port of [i3-swap-focus](https://github.com/regolith-linux/i3-swap-focus) (MIT, © 2021 Olivier Le Moal), and the `workspace-memory` and `gestures` modules are ports of `regolith-i3-workspace-memory` and `regolith-i3-touchpad-gestures` from [regolith-wm-config](https://github.com/regolith-linux/regolith-wm-config) (MIT); see `debian/copyright`.
