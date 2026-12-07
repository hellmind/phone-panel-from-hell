# phone-panel-from-hell

Turn an old Android phone (Android 5+, tested on an LG G3 Stylus with WebView 95) into an always-on status panel for
a Linux PC: CPU/GPU/RAM/network graphs, processes, notifications, now playing, weather, buttons that run commands,
a dark "PC is off / elsewhere" screen with power-on, and a doorbell view with live cameras (Home Assistant + go2rtc).

Rust agent (~4 MB RAM, ~0 % CPU when nobody watches), single-file HTML/ES5 client, 12 KB Android app.

This repository is written for AI coding agents: start with [AGENTS.md](AGENTS.md).

License: MIT (code, see LICENSE). Embedded font: IBM Plex Mono subset renamed PanelMono, SIL OFL 1.1 (see web/FONT-NOTICE, web/OFL.txt).
