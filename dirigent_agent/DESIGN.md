# dirigent_agent

Dirigent's agent: what turns a thread's history and a message into a model's replies and tool
calls. A library the service embeds, with no process, protocol or config scopes of its own.

## What it is, and is not

- One way to a model: a CLIProxyAPI the user runs. Two wires behind it: Anthropic Messages
  for Claude, Codex Responses for every other model.
- The loop (steer, follow-up, abort, retry), compaction, `read` / `bash` / `edit` / `write`,
  `async_bash`, `ask_user`, codemode (QuickJS: `tools`, `store` / `load`, `searchTools`), MCP
  servers (stdio and HTTP, OAuth), computer use, skills, `AGENTS.md`, images.
- Not there, on purpose: a terminal UI, extensions or packages, providers to sign in to,
  per-project configuration (a repo's own skills, MCP servers or settings), prompt templates
  and `/skill:name`. What a user sets is the app's Settings or `agent.toml`.

## The crates

```
dirigent_protocol   wire types, and `transcript`: Entry, Block, Event (one format: memory, db, wire, UI)
dirigent_agent      this crate
dirigent_service    threads, storage, workspaces, hosts, the ws server; embeds dirigent_agent
dirigent_desktop    the app
```

`dirigent_agent` depends on `dirigent_protocol` only. What it needs of the service it asks
through the `Host` trait, and the model through `Llm` (both `lib.rs`), so it runs without
either: `examples/run.rs` is a session with a printer for a host, the tests script the model
(`testing.rs`).

## Modules

| module     | what                                                                                                         |
| ---------- | ------------------------------------------------------------------------------------------------------------ |
| `proxy`    | the CLIProxyAPI client: the models and their prices, the two wires (`anthropic`, `codex`), what a failure is |
| `session`  | a live thread: its branch, queues (steer / follow-up / notices), jobs, MCP servers; `prompt`, `abort`, …     |
| `run`      | the loop of one run: request, stream, tool calls side by side, queues, compaction, retry                     |
| `context`  | a branch as request messages; compaction                                                                     |
| `warm`     | keeps the prompt cache warm while a thread waits on a tool call, a job or a sub-agent                        |
| `prompt`   | the system prompt: the model and effort, tools, rules, `AGENTS.md` files, skills                             |
| `tool`     | `Tool`, `ToolSpec`, `ToolOutput`                                                                             |
| `tools`    | `read`, `bash`, `edit`, `write`, `async_bash` (jobs), `ask_user`, `computer`                                 |
| `codemode` | the QuickJS sandbox and the `codemode` tool                                                                  |
| `mcp`      | the MCP client, a session's servers as tools, what Settings does to them                                     |
| `config`   | `agent.toml` and `proxy.json`                                                                                |

## How a run goes

```
Host (service)                          dirigent_agent
  ensure_loaded ───────────────► Agent::load(thread: id, cwd, entries, model, effort, tools)
  prompt ──────────────────────► Session::prompt(text, images, mode, …)
                                   the message in → Out::Entry
                                   run: loop {
                                     steers / notices in  → Out::Entry
                                     compact if the context is near the window
                                     llm.stream(request) → Out::Event (deltas) → Out::Entry (the reply)
                                     tool calls, side by side → Out::Event, Out::Entry (results)
                                     nothing left to do and no follow-up → Event::RunEnd
                                   }
  Host::emit(thread, Out) ◄─────
```

- An entry exists once the host has it (`Out::Entry`): the session appends to its own branch
  and hands the entry over in the same step. What a session puts out goes through one
  channel, so the host gets it in order, and no session lock is held while it does.
- A client keeps a reply's deltas only while it has the thread open. For one that opens it,
  `Session::resend_stream` sends the reply streaming so far again: a `MessageStart`, then each
  block whole. While the reply's tool calls run it sends a `ToolEnd` for each that is done, as
  their results become entries only once all are. The session folds what it emits into that copy (`Streaming`) under the lock
  it sends with, so a resend never holds a delta that also goes out after it.
- `Session::prepare` runs while the user still writes a message (`ClientMessage::PrepareThread`), so
  that its run waits for nothing: the session is loaded, which starts the capture of the dev shell,
  the images of its context are read and its MCP servers connect. None of it shows, and the thread
  may not exist yet. The system prompt's files are read with the first request instead, so an
  `AGENTS.md` changed in the meantime counts.
- A request is built from the branch every turn (`context`): notices become user messages,
  images are loaded from the host's blobs, a tool call left without a result (a crash, an
  abort) gets one saying so, in the request and not in the stored history.
- An image is made small once, when it enters the thread (`tools/images.rs`), and its blob stays
  as it is from then on: other bytes would miss Claude's prompt cache and end the message thread.
  A PNG becomes a JPEG of the same width and height when that is smaller, unless it has
  transparency, which JPEG lacks. A JPEG, WebP or GIF stays as it came. Every other format, and
  whatever is past 2000 px a side or 4.5 MB of base64, is encoded as the smaller of PNG and JPEG.
  An image that had to be scaled for that gets a note with the factor.
  An image that does not decode, such as a screenshot read while it is still being written, stays
  out of the thread, and a text says so in its place. The type of an image comes from its bytes, not
  from who sent it. Claude's API fails every request that has a broken or a mislabelled image.
- A run that never ended (the app or the service was killed or quit while it ran) gets its end
  when the next run starts: a failed stand-in reply, dated at the branch's last entry, goes in
  before the message (`Session::start`, `transcript::open_run`). Without it the new run reads
  as more of the dead one.
- Thinking is replayed only to the model that made it, on the wire that made it
  (`Assistant::api`), and only when signed.
- Steers go in after the current tool calls, all that are queued at once; follow-ups once
  the model would stop. Notices (a job ended, a sub-agent ended, the user's answers) ride
  the same queues and start a run when the model is idle. Until the model has one, the
  user can take back, drop or steer a queued message of theirs, by the id `Event::Queue`
  gives it.
- Abort cancels a `CancellationToken`: the request ends with what it had (`Stop::Aborted`),
  tools end what they started.
- A failed request is retried when the proxy says it is worth it (`Failure::Transient`);
  one too long for the window compacts and goes again (`Failure::Overflow`).
- Compaction: with the thread's `server_compaction` on, a Claude request asks the API to
  compact past the window less the reserve (`Request::compact_at`). The API then answers with a
  summary in place of a reply. The summary becomes a `Compaction` entry that keeps nothing before
  it: no recent messages verbatim, and no read and modified file lists, which the local summary
  has. The next request, at once, gets the reply to it. A model that turns that down
  (`Failure::NoServerCompaction`) or writes no summary, the other wire, and an overflow compact
  here instead: a model summarizes what is before the newest `keep_recent` tokens.
- Message threads (`proxy/message_thread.rs`, beta): with the thread's `message_threads` on,
  Claude's API holds the conversation for some minutes, and a request sends its last message
  alone. The session keeps the id of the last reply and a digest of what was sent. A request that
  isn't what was sent, the reply and one message more (an edit, a compaction, another model,
  effort, tool or system prompt, a reply that failed) goes out whole and starts a new thread, and
  so does one the API turns down, mostly because it holds the conversation no more. None of it is
  stored. CLIProxyAPI, up to 8.1.37 at the least, adds today's date to every message it
  forwards to a thread behind a Claude login, so the whole conversation, sent again, misses the
  prompt cache: Seb's fork of it has the fix.
- Claude's prompt cache keeps a thread's context for an hour after its last request. While a
  thread goes on without the user (a tool call runs, it waits for a job or a sub-agent), `warm`
  sends its last request again every 55 minutes with `max_output: 1`: a cache read, at a
  twentieth or less of the write it saves, which restarts the hour. At most 8 times after a
  real request: a thread that waited that long likely waits on the user after all (a
  sub-agent that asked them something, a job that hangs). One that wrote the cache found it
  gone and is the last, so a cache that does not last the hour costs one write per wait. What
  they use counts for the thread (`Out::Spent`); none of them enters its history. A session
  whose sub-agents are busy is not unloaded as idle.
- A session in a project with a `flake.nix` captures its nix dev shell as it loads. The model is
  asked meanwhile, and a command it runs waits until the shell is there (`Session::spawn`), or goes
  without it and warns the user if the capture failed. A script's `timeout_ms` runs on during that wait.
- Every command is a job with a log (`tools/shell.rs`): `bash` waits for its own, and hands
  one that takes long to the background when the thread allows it; `async_bash` starts them
  there. A job's end is a notice. The job stops itself at its timeout, so no command that hangs
  keeps a thread waiting for good: `bash` has a default, `async_bash` starts nothing without one.
  Only a job left running (`notify: "never"`: a server, a watcher) has none, and nothing waits on it.
- Out of memory on Linux (`oom.rs`): a command's shell raises its `oom_score_adj` above the
  service's before it runs the command, so the kernel kills there first. Where the process may
  divide its cgroup (a unit with `Delegate=yes`, or the scope a desktop makes for itself), each
  command gets one of its own. Together they get 90% of the memory and no swap. The kernel then
  kills one command with all it started, and its result says how much it used. Elsewhere a
  command that failed while the kernel killed in the service's cgroup says so.
  That the kill doesn't stop the service's systemd unit is the unit's `OOMPolicy=continue`.
- A run that hits a bug (it panics) ends its session (`Out::Died`), and the host goes on in a new
  one from what it stored.
- An MCP server's tools are tools like the others. Those of a server set to reach the model
  through codemode are left out of what the model is told while the thread has codemode
  (`ToolSpec::deferred`), and a script calls them. A session connects to a server when it
  needs its tools: before a request that declares them, or when a script names the server
  (`describeNamespace`, a call of one of its tools). A failure goes to what needed the
  tools, never to the user: a script's call rejects with the reason, and a request goes
  without them, its system prompt saying why. Settings › MCP servers is where the user sees
  a server's state.

## Storage (the service's)

`<data dir>/service.db`: `entries(thread_id, seq, id, parent_id, at, kind, json)` with `json`
the `transcript::Body`. Usage, spend and the search index are filled as entries are appended;
a request that left no entry counts with `Out::Spent`.
A thread's model is its id alone (`claude-opus-5-5`); usage rows keep a `provider` column,
which is who makes the model (`anthropic`, `openai`).

`threads.resumes` is set while a thread works (a run, or jobs it waits on). What still has it
when the service starts was cut off, and is resumed once the proxy answers (`resume.rs`). It
counts the resumes, until the service has been up for an hour: after 3 the thread stays stopped.
A copy of the data dir resumes nothing (`meta.data_dir`).

## Files

```
<config dir>/agent.toml        compaction, per-model settings, MCP servers (0600); no key of ours, so it can be shared
<config dir>/AGENTS.md         the user's instructions for every thread
<config dir>/skills/<name>/SKILL.md
<data dir>/proxy.json          the proxy's url, API key and management key (Usage) (0600); a test instance gets no management key
<data dir>/mcp-auth.json       MCP OAuth tokens (0600)
<data dir>/models.json, prices.json   what the proxy serves and what it costs, as last seen
<data dir>/jobs/<thread>/      the logs of commands
<data dir>/attachments/        images and files sent with prompts, as files the model can use
<data dir>/screens/<thread>/   a thread's screen (computer use)
```

`agent.toml` and `proxy.json` are read when they are asked for, so an edit applies to the next request. Project
instructions are the `AGENTS.md` (or `CLAUDE.md`) files from the thread's directory up.
Lowercase `agents.md` and `skill.md` are read too.

## Working on it

- Tools keep the names, inputs and result texts models know from other coding harnesses:
  change them like an interface, not like a string.
- A real proxy spends a real subscription: `claude-haiku-5-5` and short prompts. Never
  print its key or write it into the repo. Tests that need it, the network or a driver are
  `#[ignore]`d and say how to run them; everything else runs offline in `cargo test`.
- `cargo run -p dirigent_agent --example run -- --cwd /tmp/x "…"` is the agent without a
  service; `--example ask` is one request to the proxy.
- Checks: `cargo fmt --all`, `cargo clippy -p dirigent_agent --all-targets`, `cargo test -p dirigent_agent`.
