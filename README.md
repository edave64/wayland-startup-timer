# Wayland startup timer

This program measures how long a program running in wayland takes to present a window to the compositor.

## Usage

```sh
wayland-startup-timer chromium
```

This would start the chromium, proxy its wayland communications, look for the relevant messages
to find when its windows are created and submitted to the compositor.

When the child program closes, it will tell you how long the biggest window took to open. (The
assumption being that smaller windows are things like splash screens. After learning more about
the protocol, this might be a bad assumption)

## Known issues

- Possibly does not yet work with GPU rendered buffers
- Lots of protocol issues prevent it from finding the propper window for firefox
- A lot of logging, especially in debug mode. I'm still trying to figure out the protocol.
