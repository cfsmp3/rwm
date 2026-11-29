# rwm

Window-manager helpers for Regolith, for both i3 and sway: one resident daemon plus subcommands.

It replaces the separate resident helper scripts with a single program that keeps one IPC connection to the window manager. Each helper is a module that stays off until a drop-in configuration file enables it.

The scope is window-manager helpers for now. The project may grow into a more general Regolith command-line tool later.
