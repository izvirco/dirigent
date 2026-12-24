## 0.0.13 (draft)

- A thread connects to an MCP server when it first uses it, not when it starts. A server that can't connect tells the agent why, not you with a toast ([#267])
- An agent can spawn a sub-agent on another host. It hears back when that one finishes, as from a local one, and the sub-agent shows in its tree with the host's name ([#273])
- Fixed: when Dirigent stopped while a thread worked (killed, quit or updated), your next message there showed twice and joined the stopped work as a steer ([#274])
- A thread that waits over an hour on a sub-agent, a job or a tool call no longer pays to write its whole context to Claude's prompt cache again when it goes on. It reads the cache every 55 minutes while it waits, at a twentieth of the price or less ([#275])
- Fixed: a thread opened in the middle of a reply, such as a sub-agent you switch back to, showed none of the reasoning or text streamed before ([#271])
- Fixed: on a Linux remote host, one command that ran out of memory stopped the service, and every agent's work with it. Now the kernel kills that command alone, its agent is told how much memory it used, and the others go on. All commands together get 90% of the memory and no swap. A systemd unit you wrote yourself needs `OOMPolicy=continue` and `Delegate=yes`, and the app needs systemd 253 ([#276], [#297])
- Agents that were working when Dirigent stopped go on by themselves when it is back: after a crash, a reboot, an update or quitting the app. An agent whose run hits a bug is started again too. After three times in an hour it stays stopped ([#297])
- Fixed: a desktop open on a machine that also runs the service took its port while it restarted, and the service then failed every 5 seconds ([#297])
- Claude keeps a thread's prompt cache for an hour whatever account your proxy uses. Behind an API key it was five minutes, and a thread that went on after a longer wait wrote its whole context again. There, writing to the cache now costs twice the input price, not 1.25 times ([#283])
- Switching to a thread no longer downloads its whole transcript: the host sends only the entries the desktop lacks, usually none. On a long thread that was 8 MB per switch ([#284])
- Fixed: switching to a long thread showed its queued messages a second or more late ([#284])
- Fixed: with several linked directories on one host, a click in a new thread's host menu worked only on the first ([#286])
- Copying a link, a path or a thread ID from a menu no longer shows a notification ([#289])
- Windows and Linux installs ship Cua Driver 0.83.0. On Windows, typing over a selection no longer types the text twice, and Chrome and Electron windows scroll in the background. On Linux the driver also needs `libXtst`. A desktop has it, and a headless remote host may need it installed for computer use (`libxtst6` on Debian and Ubuntu) ([#285])
- Right-click a thread in the inbox, the workpool or a project's list for the menu its sidebar card has: rename it, regenerate its title, copy its link or ID ([#287])
- LaTeX formulas in messages show as math: `$…$` and `\(…\)` in the line, `$$…$$` and `\[…\]` on their own. Copying one gives its source ([#282])
- Settings › Notifications: while Dirigent isn't in focus, it can flash its taskbar icon or send a system notification when an agent asks you something, a thread finishes, or something goes wrong. A click on the notification opens the thread, and a finished one can be archived, snoozed or pinned from there (not on macOS). Only the icon, for questions, is on by default. On Wayland there are notifications but no flashing icon ([#288])
- Fixed: a running tool call lost its timer and timeout when you switched to another thread and back. A call on its tool's default timeout shows that too ([#292])
- Every command an agent runs has a timeout, so one that hangs no longer keeps its thread in the workpool for good: 10 minutes for `bash` unless the agent sets another, and one the agent must set for `async_bash`. Only the servers and watchers it leaves running have none ([#293])
- Fixed: in a project with a `flake.nix`, a thread an agent started showed no message until its nix dev shell was active ([#294])
- Click "context compacted" in a thread to read the summary its agent goes on with. Past compactions have it too ([#296])
- Fixed: after a compaction on Anthropic's side, the work log stayed on the work before it ([#296])
- Fixed: the work log went blank after a reply that called no tools ([#296])
- Settings › Agent › Send Claude only the new messages (beta, off by default): Claude's API holds a thread's conversation for some minutes, and a request sends what is new instead of all of it. Token counts and prices stay the same. Behind a Claude login, leave it off while your proxy is CLIProxyAPI 8.1.37 or older: after a pause of 5 minutes or more, a thread could write its whole context to the prompt cache again ([#298])
- After a compaction on Anthropic's side, the reply is a request of its own, about half a second later. A connection that breaks in between no longer loses the summary ([#298])
- Screenshots take much less room in what is sent to the model: a PNG goes into a thread as a JPEG of the same width and height when that is smaller, about a fifth of the size for a game capture or a render. In the thread you see that JPEG too. The file on disk and the pictures in replies stay as they are, and a PNG with transparency is sent as before ([#299])
- Fixed: a message from one agent to another often came too late, once the other one had finished its work. A working agent now always gets it after its current tool calls ([#300])
- Fixed: an agent that waited for a command in the same reply that started it was told "Nothing to wait for", and had to call `wait` again ([#301])
- Settings that your nix config sets (a config file that links into the nix store, or to a sops-nix or agenix secret) are shown, but can't be edited in the app: a change there failed, or was gone after the next switch. The app also notices a switch while it runs ([#302])
- A desktop gets only the threads that changed, not the whole list each time one does. With 635 threads that list was 515 KB for every step an agent took. After a lost connection it gets only what it missed ([#303])
- What goes between a desktop and a remote host, and between hosts, is compressed: a transcript to about a fifth. Both sides need this version ([#304])
- A remote host sends a reply as it is written only to a desktop that has the thread open. The finished messages of every thread still arrive as they happen, so any thread opens at once and reads offline ([#305])
- An agent that reads a thread on another host downloads what was said there, not the whole transcript and the list of every thread ([#306])
- A thread's images load as you scroll to them, not all when it opens. Until one is there, a box of its size keeps its place, so nothing moves ([#307])
- Fixed: editing or forking a message before its image had loaded left the image out ([#307])

[#267]: https://forge.sebba.dev/izvir/dirigent/changes/267
[#271]: https://forge.sebba.dev/izvir/dirigent/changes/271
[#273]: https://forge.sebba.dev/izvir/dirigent/changes/273
[#274]: https://forge.sebba.dev/izvir/dirigent/changes/274
[#275]: https://forge.sebba.dev/izvir/dirigent/changes/275
[#276]: https://forge.sebba.dev/izvir/dirigent/changes/276
[#282]: https://forge.sebba.dev/izvir/dirigent/issues/282
[#283]: https://forge.sebba.dev/izvir/dirigent/changes/283
[#284]: https://forge.sebba.dev/izvir/dirigent/changes/284
[#285]: https://forge.sebba.dev/izvir/dirigent/changes/285
[#286]: https://forge.sebba.dev/izvir/dirigent/changes/286
[#287]: https://forge.sebba.dev/izvir/dirigent/changes/287
[#288]: https://forge.sebba.dev/izvir/dirigent/changes/288
[#289]: https://forge.sebba.dev/izvir/dirigent/changes/289
[#292]: https://forge.sebba.dev/izvir/dirigent/changes/292
[#293]: https://forge.sebba.dev/izvir/dirigent/changes/293
[#294]: https://forge.sebba.dev/izvir/dirigent/changes/294
[#296]: https://forge.sebba.dev/izvir/dirigent/changes/296
[#297]: https://forge.sebba.dev/izvir/dirigent/changes/297
[#298]: https://forge.sebba.dev/izvir/dirigent/changes/298
[#299]: https://forge.sebba.dev/izvir/dirigent/changes/299
[#300]: https://forge.sebba.dev/izvir/dirigent/changes/300
[#301]: https://forge.sebba.dev/izvir/dirigent/changes/301
[#302]: https://forge.sebba.dev/izvir/dirigent/changes/302
[#303]: https://forge.sebba.dev/izvir/dirigent/changes/303
[#304]: https://forge.sebba.dev/izvir/dirigent/changes/304
[#305]: https://forge.sebba.dev/izvir/dirigent/changes/305
[#306]: https://forge.sebba.dev/izvir/dirigent/changes/306
[#307]: https://forge.sebba.dev/izvir/dirigent/changes/307

## 0.0.12

Faster with many agents at work, compaction on Anthropic's side, and queued messages you can edit.

- Opening a thread no longer waits for jj, which took 3 to 9 seconds with 60 sub-agents ([#239])
- Scrolling a thread with 60 sub-agents takes 8 ms a frame, not 27 ([#241])
- While agents work, the window draws about 20 frames a second, not at the display's rate ([#239])
- Streamed text arrives as it is written, not in 40 ms batches ([#239])
- `Ctrl+Shift+P` shows a performance overlay: each frame's time and what it went to ([#238], [#258])
- Claude models compact their context on Anthropic's side; Settings › Agent › Compaction turns it off ([#245])
- Settings › Agent tools is now Settings › Agent ([#245])
- Edit a queued message, send it now as a steer, or remove it ([#252])
- While a thread runs, the send arrow offers Steer or Queue, with the stop button beside it ([#248])
- Right click a link to copy it, or a thread's card to copy its link or ID ([#249])
- A thread opens again where you left it ([#247])
- A pinned thread stays under the pinned projects while it works, waits or is snoozed ([#246])
- Usage › Proxy draws a line per provider, not per account, with the resets to come ([#244])
- Nix: an overlay, the desktop's menu entry, and a NixOS module that runs a remote host ([#250], [#251])
- Cua Driver 0.62.1: typing on Windows no longer stalls for 2 seconds ([#254])
- Update checks count installs, with no ID; the Telemetry switch, which did nothing, is gone ([#253])
- Fixed: with the sidebar hidden, the archive prompt and the update menu closed under the pointer ([#259])
- Fixed: projects whose `flake.nix` has no dev shell warned "nix develop failed" ([#240])
- Fixed: the model saw none of a command's output that ended in a very long line ([#256])
- Fixed: an MCP tool with a Draft 7 tuple schema (`items` as a list) made every request of a Claude thread fail ([#256])
- Fixed: MCP servers that send request IDs back as strings timed out ([#256])
- Fixed: on Windows, commands ran in WSL or found no shell when Git was outside Program Files ([#256])

[#238]: https://forge.sebba.dev/izvir/dirigent/changes/238
[#239]: https://forge.sebba.dev/izvir/dirigent/changes/239
[#240]: https://forge.sebba.dev/izvir/dirigent/changes/240
[#241]: https://forge.sebba.dev/izvir/dirigent/changes/241
[#244]: https://forge.sebba.dev/izvir/dirigent/changes/244
[#245]: https://forge.sebba.dev/izvir/dirigent/changes/245
[#246]: https://forge.sebba.dev/izvir/dirigent/changes/246
[#247]: https://forge.sebba.dev/izvir/dirigent/changes/247
[#248]: https://forge.sebba.dev/izvir/dirigent/changes/248
[#249]: https://forge.sebba.dev/izvir/dirigent/changes/249
[#250]: https://forge.sebba.dev/izvir/dirigent/changes/250
[#251]: https://forge.sebba.dev/izvir/dirigent/changes/251
[#252]: https://forge.sebba.dev/izvir/dirigent/changes/252
[#253]: https://forge.sebba.dev/izvir/dirigent/changes/253
[#254]: https://forge.sebba.dev/izvir/dirigent/changes/254
[#256]: https://forge.sebba.dev/izvir/dirigent/changes/256
[#258]: https://forge.sebba.dev/izvir/dirigent/changes/258
[#259]: https://forge.sebba.dev/izvir/dirigent/changes/259

## 0.0.11

Remote hosts that start by themselves and update from the app, visuals in replies, and computer use on Wayland.

- `install.sh --headless` makes a Linux machine or a Mac a remote host that starts by itself ([#213])
- The Windows installer can make a PC a remote host that starts at sign-in ([#213])
- Update a remote host from the update button: at once, or when its agents are done ([#213])
- The update button shows as soon as a version is found, with the download's progress in its menu ([#209])
- Visuals: agents draw charts and diagrams into their replies, in your theme's colours ([#210])
- Private screens run on sway, not Xvfb: install `sway` and `wtype`; apps that need X11 don't open there ([#214])
- On a Wayland desktop, computer use operates Wayland apps; on sway it types with `wtype` ([#214])
- On a sway desktop with an X11 app open, computer use aims at the screen's pixels, not at windows ([#214])
- `CUA_DRIVER_RS_ENABLE_WAYLAND=0` in Dirigent's environment keeps computer use to X11 apps, as in 0.0.10 ([#214])
- From 0.0.9 or older, start 0.0.10 once before updating: the migration from pi is gone ([#200])
- The proxy moved from `agent.toml` to `proxy.json` in the data dir, so machines on 0.0.11 can share `agent.toml` ([#201])
- If you published an `agent.toml` of 0.0.10, change your proxy's API key: it was in that file ([#201])
- A warning when a host's CLIProxyAPI is 10 releases behind ([#204])
- Archive, rename, pin, snooze or delete a thread, or remove a project, while its host is offline ([#203])
- The Projects list says which hosts are offline ([#203])
- A new thread starts with the project, model and reasoning you last picked for one ([#207])
- Esc unfocuses the composer instead of closing the right panel; `i` focuses the composer again ([#208])
- Toasts: repeats count up, a click dismisses one, the sidebar keeps the session's history ([#211])
- Running timers tick together, once a second ([#205])
- Lowercase `agents.md` and `skill.md` are read too ([#199])
- Fixed: editing a host's address or key dropped its drafts ([#203])
- Fixed: shortcuts did nothing once a message you were editing scrolled out of view ([#212])

[#199]: https://forge.sebba.dev/izvir/dirigent/changes/199
[#200]: https://forge.sebba.dev/izvir/dirigent/changes/200
[#201]: https://forge.sebba.dev/izvir/dirigent/changes/201
[#203]: https://forge.sebba.dev/izvir/dirigent/changes/203
[#204]: https://forge.sebba.dev/izvir/dirigent/changes/204
[#205]: https://forge.sebba.dev/izvir/dirigent/changes/205
[#207]: https://forge.sebba.dev/izvir/dirigent/changes/207
[#208]: https://forge.sebba.dev/izvir/dirigent/changes/208
[#209]: https://forge.sebba.dev/izvir/dirigent/changes/209
[#210]: https://forge.sebba.dev/izvir/dirigent/changes/210
[#211]: https://forge.sebba.dev/izvir/dirigent/changes/211
[#212]: https://forge.sebba.dev/izvir/dirigent/changes/212
[#213]: https://forge.sebba.dev/izvir/dirigent/changes/213
[#214]: https://forge.sebba.dev/izvir/dirigent/changes/214

## 0.0.10

Pi was irrational, so we wrote our own agent: MCP servers, codemode and computer use.

- Dirigent's own agent is built in: pi, bun and the bundled runtime are gone ([#191])
- The first start brings your threads, `AGENTS.md`, skills, MCP servers and proxy over, after a backup to `dirigent.bck` ([#191])
- Update the app and every host together: older versions can't talk to this one; Settings › Hosts says which to update ([#191])
- Models come through your CLIProxyAPI alone, set up in Settings › Proxy; Settings › Providers is gone ([#191])
- Gone with pi: `dirigent pi`, packages and extensions, `/skill:name`, prompt templates, `.pi/` settings, `/mcp` ([#191])
- The agent's settings are Settings and `agent.toml` in the config dir ([#191])
- Computer use: agents run and operate GUI apps, on a private screen (Linux, with Xvfb installed) or your desktop ([#178])
- The right panel shows the window an agent works in, with its cursor; click to enlarge ([#178])
- Computer use needs Cua Driver: Windows and Linux installs ship it, on macOS install it yourself ([#178])
- Settings › Agent tools turns computer use and codemode off ([#172], [#178])
- Settings › MCP servers: add, edit and turn off servers, see their tools or why one fails, sign in with OAuth ([#176])
- Settings › MCP servers: a client name, for a URL server that only lets clients it knows sign in, like Figma's ([#180])
- Codemode, on by default: agents batch tool calls in one script ([#165], [#172])
- Dirigent Nightly: the nightly channel is an app of its own, next to a stable Dirigent ([#183])
- Agents can add a project: "clone this repo and add it to dirigent" ([#160])
- Projects: expand one to see its hosts and paths; link with a search, unlink one directory at a time ([#162])
- Several new threads can start at once ([#173])
- A message for a model the host's proxy doesn't serve comes back to the composer, with how to fix it ([#173])
- Warnings show as toasts: an MCP server that won't connect, a failed nix shell or title ([#165])
- Usage and spend count what compacting a thread's context cost ([#191])
- Drag the sidebar and the right panel as wide as you like ([#177])
- Screenshots load when you open them, so a slow connection stays responsive ([#178])
- Fixed: a thread scrolled up while loading jumped to its top ([#159])
- Fixed: adding a folder that already is a project made a second one ([#160])
- Fixed: a stopped thread started again when one of its jobs ended; stop ends them too ([#164])
- Fixed: a steer sent mid-reply showed above that reply in the work log ([#166])
- Fixed: a run started by a job or sub-agent ending kept the last run's work log and timer ([#167], [#191])
- Fixed: on Wayland, ctrl or shift pressed while a key was held did nothing ([#169])
- Fixed: on a remote host, a thread picked up after 30 idle minutes missed the prompt cache ([#170])
- Fixed: a sub-agent whose model refused its first message was never heard of again ([#173])
- Fixed: Settings froze on an MCP server with its tools unfolded ([#184])

[#159]: https://forge.sebba.dev/izvir/dirigent/changes/159
[#160]: https://forge.sebba.dev/izvir/dirigent/changes/160
[#162]: https://forge.sebba.dev/izvir/dirigent/changes/162
[#164]: https://forge.sebba.dev/izvir/dirigent/changes/164
[#165]: https://forge.sebba.dev/izvir/dirigent/changes/165
[#166]: https://forge.sebba.dev/izvir/dirigent/changes/166
[#167]: https://forge.sebba.dev/izvir/dirigent/changes/167
[#169]: https://forge.sebba.dev/izvir/dirigent/changes/169
[#170]: https://forge.sebba.dev/izvir/dirigent/changes/170
[#172]: https://forge.sebba.dev/izvir/dirigent/changes/172
[#173]: https://forge.sebba.dev/izvir/dirigent/changes/173
[#176]: https://forge.sebba.dev/izvir/dirigent/changes/176
[#177]: https://forge.sebba.dev/izvir/dirigent/changes/177
[#178]: https://forge.sebba.dev/izvir/dirigent/changes/178
[#180]: https://forge.sebba.dev/izvir/dirigent/changes/180
[#183]: https://forge.sebba.dev/izvir/dirigent/changes/183
[#184]: https://forge.sebba.dev/izvir/dirigent/changes/184
[#191]: https://forge.sebba.dev/izvir/dirigent/changes/191

## 0.0.9

The CLIProxyAPI provider extension works on installs.

- Fixed: models behind the CLIProxyAPI provider extension failed with "Codex protocol stream is unavailable" on installs ([#156])
- The model picker lists saved presets by model, then effort ([#155])

[#155]: https://forge.sebba.dev/izvir/dirigent/changes/155
[#156]: https://forge.sebba.dev/izvir/dirigent/changes/156

## 0.0.8

A newer pi, and your CLIProxyAPI accounts' limits.

- Pi 1.5.1: Claude Fable 5.2, warmer prompt caches ([#151])
- Extension providers show before a thread opens ([#152])
- Usage › Proxy: your CLIProxyAPI accounts' limits, set up in Settings › Proxy ([#153])
- Usage: a taller chart ([#153])
- Leave the leaderboard in Settings › Forge providers ([#153])

[#151]: https://forge.sebba.dev/izvir/dirigent/changes/151
[#152]: https://forge.sebba.dev/izvir/dirigent/changes/152
[#153]: https://forge.sebba.dev/izvir/dirigent/changes/153

## 0.0.7

Hosts over ssh or the internet, a forge sign-in, and long commands that don't block.

- `ssh://` hosts, tunneled with your own ssh ([#140])
- Public hosts behind a TLS proxy, with API keys or your forge account ([#140], [#144])
- Settings › Hosts: add and edit hosts, hover a failing one for why ([#140])
- Sign in to the forge in Settings › Forge providers, or with `dirigent login` ([#144])
- The leaderboard uses that sign-in: sign in and Join again, your place and usage stay ([#144])
- Long `bash` commands move to the background after 10 s, so the agent hears you mid-build ([#145])
- Show or hide the lineage and the work log in the right panel ([#148])
- The window reopens where you left it ([#116])
- Windows: `dirigent` is on your PATH ([#142])
- Shift+Backspace deletes like Backspace ([#143])

[#140]: https://forge.sebba.dev/izvir/dirigent/changes/140
[#144]: https://forge.sebba.dev/izvir/dirigent/changes/144
[#145]: https://forge.sebba.dev/izvir/dirigent/changes/145
[#148]: https://forge.sebba.dev/izvir/dirigent/changes/148
[#116]: https://forge.sebba.dev/izvir/dirigent/changes/116
[#142]: https://forge.sebba.dev/izvir/dirigent/changes/142
[#143]: https://forge.sebba.dev/izvir/dirigent/changes/143

## 0.0.6

A first-run setup, offline hosts you can see, and quieter copy buttons.

- A setup on first launch: theme, provider and project ([#136])
- The transparent theme is Linux-only for now ([#136])
- Send shows `host offline` while the host is down, and keeps your message ([#135])
- The workspace chip stays put while a thread runs ([#134])
- The project picker lists names, with their hosts on the right ([#133])
- Inbox and Workpool chevrons always show, counts beside them ([#131])
- Copy buttons show a check instead of a toast ([#138])
- No more toasts for images the host doesn't have ([#130])
- Usage chart values no longer wrap ([#137])

[#136]: https://forge.sebba.dev/izvir/dirigent/changes/136
[#135]: https://forge.sebba.dev/izvir/dirigent/changes/135
[#134]: https://forge.sebba.dev/izvir/dirigent/changes/134
[#133]: https://forge.sebba.dev/izvir/dirigent/changes/133
[#131]: https://forge.sebba.dev/izvir/dirigent/changes/131
[#138]: https://forge.sebba.dev/izvir/dirigent/changes/138
[#130]: https://forge.sebba.dev/izvir/dirigent/changes/130
[#137]: https://forge.sebba.dev/izvir/dirigent/changes/137

## 0.0.5

Keyboard-driven menus and inputs, a ruler for long threads, and no more stray dev servers.

- Threads that leave a dev server running land in the Inbox; archiving stops it ([#112])
- Copy button on code blocks ([#117])
- A pill to jump back to the latest output when scrolled up ([#115])
- Move and select by word in text inputs ([#113])
- Every menu works from the keyboard ([#125], [#126])
- Project search lists name matches first ([#125])
- Drag the thread ruler to scrub; long threads keep it readable ([#123])
- One `ask_user` form at a time ([#124])
- Sidebar card popups wrap long lines instead of cutting them ([#127])
- Images in replies survive reopening a thread ([#128])

[#112]: https://forge.sebba.dev/izvir/dirigent/changes/112
[#117]: https://forge.sebba.dev/izvir/dirigent/changes/117
[#115]: https://forge.sebba.dev/izvir/dirigent/changes/115
[#113]: https://forge.sebba.dev/izvir/dirigent/changes/113
[#125]: https://forge.sebba.dev/izvir/dirigent/changes/125
[#126]: https://forge.sebba.dev/izvir/dirigent/changes/126
[#123]: https://forge.sebba.dev/izvir/dirigent/changes/123
[#124]: https://forge.sebba.dev/izvir/dirigent/changes/124
[#127]: https://forge.sebba.dev/izvir/dirigent/changes/127
[#128]: https://forge.sebba.dev/izvir/dirigent/changes/128

## 0.0.4

Provider sign-in without a terminal, ordered projects, and a usage leaderboard.

- Sign in to model providers in Settings › Providers, per host ([#96])
- `dirigent pi …` runs the bundled pi ([#105])
- Pi's settings move to `<config dir>/agent` ([#105])
- Messages sent as a thread finishes no longer get stuck or doubled ([#106])
- Drag to reorder projects ([#107])
- Search in the new-thread project menu ([#107])
- Pi 1.5.0: faster streaming, GPT-6.1 Terra ([#109])
- Usage leaderboard: race everyone on cost and tokens ([#110])
- Usage charts by cost, tokens, output or messages ([#110])

[#96]: https://forge.sebba.dev/izvir/dirigent/changes/96
[#105]: https://forge.sebba.dev/izvir/dirigent/changes/105
[#106]: https://forge.sebba.dev/izvir/dirigent/changes/106
[#107]: https://forge.sebba.dev/izvir/dirigent/changes/107
[#109]: https://forge.sebba.dev/izvir/dirigent/changes/109
[#110]: https://forge.sebba.dev/izvir/dirigent/changes/110

## 0.0.3

Edit and fork threads, a macOS build, and better handling of images.

- Edit a sent message and rerun the thread from there ([#101])
- Fork a thread from any message ([#101])
- macOS build for Apple silicon ([#95])
- This changelog after updates; click the version to reopen it ([#100])
- Stable and nightly release channels ([#100])
- Attached images are saved as files for the agent ([#97])
- Threads with many images load in about a second ([#99])
- Images load reliably over slow or dropped connections ([#99])
- Queued messages show and keep their images ([#98])
- Context compaction shows on the work line with a timer; a failed one leaves its error in the thread ([#104])

[#101]: https://forge.sebba.dev/izvir/dirigent/changes/101
[#95]: https://forge.sebba.dev/izvir/dirigent/changes/95
[#100]: https://forge.sebba.dev/izvir/dirigent/changes/100
[#97]: https://forge.sebba.dev/izvir/dirigent/changes/97
[#99]: https://forge.sebba.dev/izvir/dirigent/changes/99
[#98]: https://forge.sebba.dev/izvir/dirigent/changes/98
[#104]: https://forge.sebba.dev/izvir/dirigent/changes/104

## 0.0.2

Tidier threads: rename them, fold away archived sub-agents, and archive only finished work.

- Right-click a thread to rename it or regenerate its title ([#94])
- Only idle threads archive; a new message unarchives ([#87])
- The agent tree folds archived sub-agents into one line ([#93])
- `async_bash` waits for jobs and sub-agents ([#91])
- The work log remembers where you left it ([#88])
- Long text in one-line fields scrolls sideways ([#94])
- The version shows beside the sidebar's title ([#92])

[#94]: https://forge.sebba.dev/izvir/dirigent/changes/94
[#87]: https://forge.sebba.dev/izvir/dirigent/changes/87
[#93]: https://forge.sebba.dev/izvir/dirigent/changes/93
[#91]: https://forge.sebba.dev/izvir/dirigent/changes/91
[#88]: https://forge.sebba.dev/izvir/dirigent/changes/88
[#92]: https://forge.sebba.dev/izvir/dirigent/changes/92

## 0.0.1

Dirigent comes to Linux.

- Linux build (x86_64) that updates itself ([#85])
- ctrl+Backspace and ctrl+Delete delete a word ([#86])
- Renewing pi sign-ins works in the installed app ([#84])

[#85]: https://forge.sebba.dev/izvir/dirigent/changes/85
[#86]: https://forge.sebba.dev/izvir/dirigent/changes/86
[#84]: https://forge.sebba.dev/izvir/dirigent/changes/84

## 0.0.0

The best way to combobulate your codebase.
