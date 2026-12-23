# Cait

Pick the smallest layer that owns the work you need. Only the server needs a running daemon; local completions and agents do not.

| Crate | Use it for |
| --- | --- |
| `cait-core` | `Model`, `CompletionRequest`, streaming, messages, async `Tool` and `ToolExecutor` |
| `cait-providers` | Typed inference providers, HTTP requests and streaming Responses / Chat Completions decoding |
| `cait-agent` | One step, a bounded run, or a live conversation with a mailbox and supervisor |
| `cait-tools` | `Read`, `ViewImage`, `Write`, `Edit` and sandboxed `Bash`, all implementing `cait_core::Tool` |
| `cait-sandbox` | Restricted subprocess execution independent of the agent and model |
| `cait-client` | A remote `Model` or an attachment to a server-managed conversation |
| `cait-protocol` | Shared HTTP, SSE and WebSocket messages |
| `cait-auth` | OS keychain access and Codex browser authentication |
| `cait-server` | Provider registry, approvals, SQLite storage and live threads |
| `cait-chat` | Ratatui chat client and multiline editor |

## Try it

`cait chat` and `cait provider` start the local server when necessary. Register a provider using its models.dev ID. Enter the key at the hidden prompt, not on the command line.

```sh
cargo run -- provider add deepseek
cargo run -- provider list
cargo run -- provider models deepseek
cargo run -- chat --provider deepseek --model deepseek-flash --reasoning high
```

Choose a current model ID from the list. `--catalog-only` refreshes the catalog without replacing credentials. For automation use `--key-stdin` with a pipe from a secret manager. Provider registration requires network access to models.dev; the server caches model IDs and available context limits in SQLite for offline use. Chat shows the latest request’s context usage as a percentage of the model’s context limit when the limit is available, falling back to the raw token total otherwise. Registered secrets are stored in the server account's OS keychain, not SQLite or `config.ron`. Catalog availability does not imply adapter support or access to a model.

`provider models` and the `/model` picker show non-deprecated agent models with confirmed text input, text output, tool calling and reasoning. `cait provider models mistral --details` shows limits and capabilities; add `--all` to include the rest of the catalog. Manually selected text models without reasoning are allowed. Models known to lack tool calling are for completions (`ask --server --model ...`), not agent sessions. Models with incomplete metadata remain explicitly selectable. Refresh older registrations with `cait provider add <id> --catalog-only` to populate the new metadata without changing credentials.

Both `cait provider add` and `/provider add` accept only the supported providers below, including when using `--catalog-only`. In chat, type `/provider add mistral` and press Enter, then paste the key **only in the masked prompt**. `/provider add codex` opens browser sign-in instead. Use `/provider add` without an ID for a searchable picker. Registration doesn’t switch the active model; use `/model` to choose one.

| Provider ID | Protocol | Direct `cait ask` credential |
|---|---|---|
| `openai` | Responses | `OPENAI_API_KEY` |
| `codex` | Responses (ChatGPT subscription) | Use `--server` after sign-in |
| `mistral` | Chat Completions | `MISTRAL_API_KEY` |
| `deepseek` | Chat Completions | `DEEPSEEK_API_KEY` |
| `openrouter` | Chat Completions | `OPENROUTER_API_KEY` or `OPEN_ROUTER_API_KEY` |
| `fireworks-ai` | Chat Completions | `FIREWORKS_API_KEY` |

For an OpenAI Codex subscription, use `provider add codex`. The CLI opens the browser for OpenAI sign-in on the loopback callback registered for Codex, then the server stores and refreshes the credential in the OS keychain. The `codex` provider uses the `openai` models.dev catalog and sends requests to the Codex backend with the Responses API; model availability depends on the subscription.

### Provider development

`ProviderId` selects a stateless `Provider` in `crates/cait-providers/src/providers/`. Add a provider there, register it in `provider.rs`, and supply trusted defaults, capabilities, request construction and a fresh `StreamDecoder`. Compose `protocol::chat::Dialect` or reuse `protocol::responses` where appropriate. Shared protocol code does not switch on vendor IDs. HTTP connection pooling, credential resolution, timeouts, and retries are in `transport.rs`. Only explicit 429/503 rejections with short numeric `Retry-After` headers are retried, at most twice, before accepting a stream.

`cargo test -p cait-providers` runs offline protocol, catalog and loopback HTTP tests. To opt into a billable three-completion test with synthetic tool results and serialized history (no filesystem access by the model), select one provider and model:

```bash
CAIT_LIVE_PROVIDER=mistral CAIT_LIVE_MODEL=mistral-small-latest \
  cargo test -p cait-providers --test conformance -- --ignored
```

### Chat controls

Run `cait chat -n` in the project directory to open a new session with an empty composer. Use `cait chat -n "Review my changes"` to prefill the composer. Edit the draft or press Enter to send it.

Run `cait chat` without `-n` to open the session list. The session list shows only sessions in the current workspace. Use `/workspaces` or click the yellow path in the header to switch workspaces. Up/Down selects a session, and Enter or Right opens its main thread. Left with an empty draft or `/back` returns to the list. Use `/new` to start a session in the active directory, or `/new Release notes` to give it a title instead of using automatic naming. Press X or D to delete the selected session and all its threads. Confirm with Y or cancel with N or Esc.

Each session has a main thread whose title appears in the session list. `/threads` opens the thread picker. Choose **+ New thread** for an empty conversation, Enter to switch, Ctrl-P to make the selection main, or Ctrl-D and then Y to delete it. Close other attachments and finish or cancel running work before deleting a thread. Deleting the main thread promotes the oldest remaining thread. Deleting the last thread leaves an empty session named `New session`.

Use `/fork` to ask a side question without interrupting a worker. It opens a new thread with a copy of the saved history, checkpoint and model settings at that instant. Later messages stay separate. Forks have the same workspace access as any other thread, and the files themselves are shared, not copied. Use `/threads` to switch back. Deleting the parent preserves the fork and its history.

Type `/title My project notes` to rename just the active thread without sending a message. A manual title survives restarts and always wins, even if automatic generation is still running. In an empty session, it names the future main thread.

Cait shows a provisional title from each thread's own prompts. As soon as the first user prompt is saved, the server requests a short title in the background without waiting for the assistant's reply. It requests low reasoning regardless of the chat setting and sends only the first 2,048 characters of prompt text, without attachments, tools or the chat system prompt. For forks, both steps ignore inherited messages. The title request may incur a provider charge. If generation fails or is disabled, the title follows the first and latest substantive prompts.

Press `/` on the session list or Ctrl-K on either screen to browse commands. Each screen only suggests the commands it can run: the session list leaves out chat-only commands such as `/title`, `/fork`, `/compact`, `/threads`, `/status`, `/steer`, `/retry` and `/queue`. In chat, type `/` at the start of the last line or after whitespace on that line. Use arrows to navigate suggestions, Tab to complete a command name, Enter to run it, or Esc to keep the slash literal. Tab adds a space for commands that take arguments.

Enter runs one command **or** sends one message. A successful command removes only the command and its arguments, leaving earlier text in the original thread's draft. Invalid arguments keep the entire draft for correction. While a turn is running, a message guides the current turn by default, as does `/steer <text>`: generation stops and the guidance is added before the next round, while a tool call already in flight finishes before the guidance is applied. Use `/queue <text>` to queue a message for the next turn instead; it starts once the current turn finishes.

New threads, forks and sessions start with an empty composer. Switching back restores that thread's draft and undo history until you quit `cait chat`.

| Draft | Result |
| --- | --- |
| `hello /title Fix /model selection` | Rename the active thread to `Fix /model selection` and keep `hello` unsent. |
| `/dump logs.ron` | Save the current thread snapshot, including full history and tool results, as readable RON. Use a new file in an existing workspace directory. Check for sensitive content before sharing. |
| `/compact Ignore the foo directory and keep the migration decisions` | Guide this checkpoint without sending a new chat message. |
| `hello /reasoning xhigh` | Set maximum effort and keep `hello` unsent. A positive token budget also works. |
| `hello /reasoning baz` | Show a validation error without sending anything. |
| `/provider add mistral` | Add or replace the key from a masked prompt. Esc cancels before submission. |
| `/provider add mistral --catalog-only` | Refresh the model catalog without replacing credentials. |
| `hello /model deepseek:deepseek-flash` | Check the model with the server, then switch. Omit the provider to use the current one. |
| `hello /back baz` | Send the whole message because `/back` takes no arguments. |

Bare `/model` and `/reasoning` open their pickers. Unknown commands, paths, pasted commands and commands inside Markdown code are ordinary text. Type `\/title` to send a literal `/title`. Commands do not chain: an argument-taking command consumes the rest of the line.

`/workspaces`, `/sessions`, `/threads` and `/new` organize conversations. `/auto-approve` toggles automatic approval for this session, or for the next new session when used on the list. It starts **off**. Run `/auto-approve` again, or click the label in the header, to turn it off immediately. When on, approval-gated calls are sent to a reviewer model: it can allow the call, ask you explicitly (showing its reason), or deny it. Reviewer failures or malformed answers fall back to asking you.

Tool calls and reasoning start collapsed. Each tool row stays on one line: a colored status symbol (`…` running or pending, `?` auto-approving, `✓` complete, `✗` failed, denied or cancelled), the tool name, and a dimmed preview of its target or command separated by `•`. Reasoning rows show `… computing` while active and `✓ computing` once committed. Compaction has the same lifecycle style: a `… compact` row while running becomes `✓ compact` or `✗ compact`, with `/compact` instructions available when expanded. `/status` shows a pending status row until the report replaces it. Click a tool or compaction row to show its details. Click `… computing` or `✓ computing` to see up to 10 lines of reasoning. Use the mouse wheel over the reasoning to scroll through it. At either end, the wheel scrolls the chat. Click anywhere in an expanded entry to collapse it.

The thread's SQLite history is one ordered stream of messages and items: compaction start/end records, model configuration changes and `/status` request/report records. The model only sees the message projection; items never enter a completion request or count towards context. Model and reasoning changes appear as notices rather than transcript rows. Turn lifecycle and the latest outcome are lightweight thread state used for `/retry`, not transcript items. Forks copy the item stream and keep the last outcome, but clear any active turn.

`/compact` asks the current model to summarize earlier work without tools. Add optional instructions after the command to guide this summary only. The model sees the checkpoint and recent messages on future requests. Instructions guide the summary, not a deletion or a filter on the messages kept verbatim. The full transcript stays in chat and SQLite. While compaction runs, a pending `… compact` row is visible in the transcript. Esc cancels it without replacing the previous checkpoint.

Cait also compacts automatically before a round approaches a known context limit. Compaction costs an extra model request, or more if the transcript must be processed in chunks. A failed summary leaves the previous context intact.

`/status` makes a separate model request using the latest saved conversation, not just the last completed turn. This includes the current turn's saved user prompt and completed tool rounds, but excludes streaming text and pending tool calls. The current checkpoint replaces the messages it covers. It shows a summary, completed and ongoing work, blockers and next steps. It cannot run tools, interrupt the main turn or add messages to its history. Its requested/received (or failed) records are part of the thread history, so the report stays in the chat, and the provider may charge for the additional request.

Queued and steering messages appear in a strip above the notice and composer. Click `[×]` on a row to drop it, or use bare `/queue` and select it with Delete/Enter. The server reports if an item has already started or been committed. Pending input is live server state and is lost on a server restart. `/retry` resumes the last cancelled, failed or interrupted turn from the saved history without duplicating the user prompt or rewinding tool results; clear pending messages first. A turn left open by a server restart is recorded as interrupted when the thread is next opened.

Enter submits. Ctrl-J inserts a newline. Select text with Shift and arrows or drag with the mouse. Pastes of four or more lines or over 1,024 bytes display as compact placeholders and expand when sent. Ctrl-C copies selected text while idle; during a turn it first cancels the turn with Ctrl-C again to quit. Ctrl-X cuts, Ctrl-V pastes and Ctrl-Z undoes. Esc cancels an active turn, `/reconnect` reattaches, and Ctrl-Q leaves chat immediately without stopping the server.

### Direct completions

`cait ask` without `--server` and the calendar example use local provider environment variables, not the server keychain. The default is `DEEPSEEK_API_KEY`. Direct and server-backed completions use the same streaming API.

```sh
cargo run -- ask 'Summarize how a Rust future works'
cargo run -p cait-agent --example calendar
cargo run -- server up
cargo run -- ask --server 'Summarize how a Rust future works'
cargo run -- server down
```

## Embed an agent

The [calendar example](crates/cait-agent/examples/calendar.rs) captures application state in a tool without a workspace. `Agent::step(&messages)` returns the authoritative assistant message and optional tool answers. Append both before the next step.

`Agent::run(prompt)` and spawned conversations allow 1,024 rounds per turn by default. If the model still needs another round, Cait asks for a final answer without tools, including any unfinished work. `Run::rounds` includes this extra request. The separate 10-minute timeout covers the entire turn. Use `AgentBuilder::limits` to change either default; `None` removes the limit. The server defaults both limits to unlimited and reads them from `max_turns` (rounds per turn) and `max_duration` (seconds) in `config.ron`.

`agent.spawn()` returns a conversation handle. Use `say` to queue a turn, `interject` to steer, `drop_queued` to remove a pending message by its `QueueId`, `retry` to resume the last interrupted turn, and `next` to read ordered events. `EventKind::QueueUpdated` carries the current pending list and `EventKind::TurnFinished` reports each turn's outcome. Persist committed messages, not streaming deltas. Children only receive tools explicitly named in `SpawnSpec::with_tools`.

Use `handle.compact("")` for a general checkpoint or `handle.compact("Keep the failing test names")` to add instructions. Remote sessions expose the same method asynchronously. Compaction and configuration are recorded in the same unified `History` as committed messages: persist `HistoryItem::Message` / `EventKind::Committed`, `HistoryItem::Compaction` / `EventKind::CompactionStarted` and `CompactionEnded`, and `HistoryItem::Configured` / `EventKind::Configured`. `Checkpoint::covered_messages` is an absolute count from the beginning of the model-message projection, not a delta. `History::latest_checkpoint` derives the active checkpoint from the latest completed compaction record. Restore with `agent.with_transcript(history)` or `agent.with_history(messages).with_checkpoint(checkpoint)`. `Run` returns both the full messages and the unified `history`.

`AgentBuilder::compaction` accepts a `CompactionPolicy` or your own `Compactor`. The latter can decide when to compact, which messages to show, and how to write the checkpoint. `compact` receives `None` for automatic requests and `Some(instructions)` for manual ones, including an empty string for bare `/compact`.

For an editor that owns its tools but delegates model access to Cait, substitute a remote model in the builder:

```rust
let client = cait_client::Client::local()?;
let model = client.model("deepseek", "deepseek-flash");
let agent = cait_agent::Agent::builder(std::sync::Arc::new(model))
    .tools(std::sync::Arc::new(editor_tools))
    .build();
let answer = agent.run("Explain this selection").await?;
```

The editor executes tools locally. The server receives the completion requests, including tool definitions and results, but does not create a session. To move the conversation and tool execution to the server instead:

```rust
let workspace = client.create_workspace(std::env::current_dir()?).await?;
let session = client.create_session(workspace.id, "Review").await?;
let options = cait_client::SessionOptions::new("deepseek", "deepseek-flash");
let mut thread = client.create_thread(session.id, options).await?;
let id = thread.id();
thread.say("Review today's notes").await?;
```

Use `thread.next_event().await?` for agent events and approval requests. Answer each approval with `thread.decide(approval.id, allow).await?`. Dropping the attachment does not cancel the thread. Use `client.threads(session.id).await?` to discover threads and `client.attach(id).await?` to reconnect. The attachment snapshot contains the unified history items and turn status at connection time; consume events for later changes. After restart the server restores saved history and model settings, not in-flight work; an interrupted turn is recorded as interrupted.

`client.fork_thread(id).await?` returns `ThreadInfo`; attach to its `id` to start asking questions. `fork_point` counts inherited messages. Use `client.set_thread_title(id, title)`, `client.promote_thread(id)` and `client.delete_thread(id)` to manage threads. `client.set_title(session.id, title)` targets the current main thread or the future main thread of an empty session. `ServerEvent::ThreadUpdated` carries thread title changes; `SessionUpdated` carries the main thread ID, derived title and approval setting.

## Give an agent workspace access

Choose capabilities when constructing the toolbox. Register only the tools the agent needs:

```rust
let workspace = cait_tools::Workspace::new(project_dir)?;
let read_only = cait_core::Toolbox::new().with(cait_tools::Read::new(workspace.clone()))?;
let file_tools = cait_tools::files(workspace.clone())?;
let coding_tools = cait_tools::coding(workspace)?;
```

`files` provides `read`, atomic writes and targeted edits. `read` detects text, PNG, JPEG, GIF, WebP and PDF by content. Images and native documents are stored with the tool result, so replay uses the original bytes even if the file changes. File tools accept relative paths, reject parent traversal and links, and open files relative to a pinned workspace directory on Unix. Text reads are limited to 64 MiB and images to 50 MiB. Choose the root yourself, not from model input. Use a dedicated project directory without secrets, sensitive mounts or untrusted concurrent writers.

`coding` also grants Bash. This lets the model modify or delete project files, including repository configuration. Review changes before running anything from that directory outside confinement. The standalone `cait_tools::bash` tool has no unsandboxed or background mode; the server wraps it with the unified `bash` tool that can request unsandboxed execution through approval. Calls default to 120 seconds and 40,000 captured bytes, with ceilings of 600 seconds and 1,000,000 bytes. Use `files` when a shell is unnecessary.

The shell uses `/usr/bin/sandbox-exec` on macOS and `/usr/bin/bwrap` on Linux. Linux requires Bubblewrap with `--bind-fd` and `--disable-userns`, working user namespaces, and kernel support for the descriptor and syscall restrictions. If the launcher or a required restriction is unavailable, the call fails rather than running directly. Other platforms do not offer Bash.

Each sandboxed command gets a private temporary directory, a minimal environment, no inherited standard input and no network access. Common toolchains and build inputs are visible read-only: Rust (`~/.cargo/bin`, `~/.rustup` and the Cargo registry/git caches), plus present system/compiler locations such as `/opt/homebrew`, `/usr/local`, `/Library/Developer/CommandLineTools` or Xcode, `/usr/include`, and Linux `/usr`, `/bin`, `/lib`, `/etc/ld.so.cache` and `/etc/alternatives`. `HOME` and a writable `CARGO_HOME` point into the private temporary directory so builds do not write to the host home or caches. Credentials, the rest of the home directory, other caches and environment variables remain hidden. The sandbox limits elapsed time and captured output, not memory, disk usage or process count. It is not a VM. Run `cargo test -p cait-sandbox` on each deployment host to verify its local confinement behavior.

## Server boundaries

The local server uses HTTP for resource operations, SSE for completions and WebSockets for live threads. It binds to IPv4 loopback. Authentication is not encryption: do not expose the port to the network. All authenticated clients share access. Keep `storage/server.ron` private; it contains the local authentication secret. Restart the server after upgrading so the client can find the file in its new location.

Under `$XDG_CONFIG_HOME/cait` or `~/.config/cait`, `storage/cait.sqlite3` holds provider registrations, keychain account references, cached model metadata, workspaces, sessions, auto-approval settings, thread settings, unified history items and turn status. This database is not encrypted. Provider updates write only to SQLite and the OS keychain. On first initialization the server imports legacy `sessions/*.json` transactionally and leaves the original files as backups. Upgrading preserves existing file data but removes access to legacy assets through the chat and API. Old unbound workspaces stay unbound. All prior approval modes, including read-only, become **auto-approval off**. This allows workspace changes without prompting but does not carry over grants for host access. Existing sessions keep their previous main thread (lowest ID), title and title lock. Other existing threads get independent, editable names. Restart the server after upgrading: the client and server must both use protocol v9.

The CLI server binds tools to each session's canonical workspace directory, never the daemon's working directory. Different paths resolving to the same directory share one workspace. Use a project directory separate from server configuration and storage. Embedders opt in via `with_configured_workspace()`. Legacy unbound sessions have no tools unless a fallback `read_only_workspace` or `coding_workspace` is configured.

In `config.ron`, `title_model: Current` uses the chat model (default). Use `title_model: Disabled` to avoid the extra request, or `Named` to send the prompt excerpt to a specific provider and model. `review_model` names the provider and model used to review approval-gated tool calls when auto-approval is on; when omitted, the thread's current provider and model are used. Review requests have no tools and are not added to the thread history. Restart the server after changing these settings.

`max_turns` and `max_duration` in `config.ron` cap the model rounds and wall-clock seconds of one turn. Both default to unlimited (`None`); set `Some(12)` or `Some(1800)` to restore a cap. Changes apply to threads opened after the server reloads configuration.

`compaction` in `config.ron` controls the server defaults. `automatic: false` leaves manual compaction available. `threshold_percent: Some(75)` overrides the automatic trigger (1 to 99). By default Cait reserves 20% of the window, or 20,000 tokens above 200,000. `tail_tokens` targets the amount kept verbatim, normally 15% of the window, capped at 25%. Short conversations can be summarized in full on request. `prune_tool_results` independently shortens older large tool outputs in model requests when history reaches 60% of the window. `prompt: Some("...")` replaces the checkpoint system prompt; `/compact` instructions are still appended separately.

Example `config.ron` with a separate title model, reviewer and optional host commands:

```ron
(
    title_model: Named(provider: "deepseek", model: "deepseek-flash"),
    review_model: Some((provider: "deepseek", model: "deepseek-flash")),
    compaction: (threshold_percent: Some(75), tail_tokens: Some(16000)),
    coding_workspace: Some("/absolute/project/path"),
    sandbox_paths: ["/opt/local/toolchain"],
    host_commands: {"platform": ["/usr/bin/uname", "-s"]},
)
```

`sandbox_paths` lists extra host directories exposed read-only in the workspace sandbox. Each entry must be an absolute existing path; the directory and its `bin` subdirectory (when present) are readable and executable, and `bin` (or the directory itself when it has no `bin`) is added to `PATH`. Credentials and the rest of the home directory stay hidden. `host_commands` enables named `uname` or `date` probes. It is disabled by default. The agent can select a name but cannot supply arguments; probes run outside the sandbox with a minimal fixed command.

### System prompts

`prompt.md` in the config directory replaces the system prompt for `cait chat`, and `ask.md` replaces the shorter one `cait ask` uses. Without them Cait uses its built-in prompts. An empty file means a deliberately blank prompt; a file that exists but cannot be read is an error rather than a silent fallback. A system prompt set by an API client (`SessionOptions.system`) wins over `prompt.md`.

A chat system prompt ends with a machine-written `<environment>` block naming the current UTC time and the model, rendered when the thread opens. While the thread lives, the model is kept current by the same `<environment>` block, added to the first request of a turn and only when the time or the model has changed since the model was last told. Neither copy is written to the history: the transcript and SQLite hold only what the user and the model said. Editing `prompt.md` affects the next thread opened, not a thread already running.

### Skills

Skills are folders holding a `SKILL.md` with instructions for a particular kind of task. Cait looks in `<config_dir>/skills` (by default `~/.config/cait/skills`) and, at the workspace root, in `.agents/skills` and `.skills`. Later roots win when names collide, so a workspace skill overrides a user skill and `.skills` overrides `.agents/skills`. Only the first `---` frontmatter block is read, and only `name` and `description` from it; without a name the folder name is used, and entries without a readable non-empty body are ignored.

The model sees the skill names and descriptions in the `skill` tool's description and loads a skill by name. The tool returns `SKILL.md` and, when passed a `file` path relative to the skill's folder, any other file in that folder. Reads stay inside the skill's folder and reject absolute paths, parent traversal and symlinks. The tool is read-only, needs no approval and is only offered when at least one skill is found. Discovery runs when a thread opens, so adding or editing skills applies to the next thread opened.

### Web tools

New sessions offer `web_fetch(url, max_chars?)` for public HTTP(S) pages. By default Cait fetches directly, converts HTML to Markdown and accepts text and JSON. It checks addresses at connection time, rejects non-public destinations, rechecks redirects (up to five) and does not use system proxies or browser credentials. No JavaScript is executed. The default output limit is 20,000 content characters (maximum 100,000). Web calls have a 30-second deadline and a 5 MiB response limit.

Run `cait provider add deepseek` with an API key **before creating a session** to use DeepSeek for both `web_fetch` and `web_search(query, count?)` with any chat model. Search returns ranked links and summaries (default 5, maximum 10). The URL or query goes to DeepSeek and may incur API charges. A catalog-only entry without a stored key does not enable these APIs. Keys are read from the keychain at execution time. DeepSeek errors never trigger a direct fetch.

The web tool set is fixed at session creation across threads, forks, `/model` changes and restarts. Start a new session after registering DeepSeek or upgrading from a version without web tools. No changes to the Bash sandbox are needed. Check URLs and queries for private data before approving: targets and returned content can appear in model requests and saved history. The automatic reviewer is instructed to allow routine task-related research and flag suspicious requests.

### Session permissions

| Server-managed coding tools | Auto-approval off (default) | Auto-approval on |
| --- | --- | --- |
| Read, view, write or edit workspace files | Allowed | Allowed |
| `bash` in the workspace sandbox | Allowed | Allowed |
| `web_fetch` and `web_search` | Ask each time | Reviewer decides: allow, ask, or deny |
| Read, view, write or edit outside the workspace | Ask each time | Reviewer decides: allow, ask, or deny |
| `bash` with `unsandboxed: true`, or a host probe | Ask each time | Reviewer decides: allow, ask, or deny |

Approval requests appear in a dialog over the chat. When the reviewer asks for confirmation, its reason is shown with the request. Review the path, command, URL or search query, using the arrow keys or mouse wheel to scroll long requests to the end. Click **Approve** or press Ctrl-Y to allow that call once. Click **Deny** or press Ctrl-N or Esc to refuse it. Unanswered requests expire after two minutes. The toggle applies to all threads in the session, survives restarts and does not approve pending requests. API clients can change it with `client.set_auto_approve(session.id, enabled)`.

The reviewer is told what the sandbox withholds: only the workspace and a private temporary directory are writable, only a fixed set of system paths and read-only toolchain locations (Rustup/Cargo toolchains and Cargo caches, plus present compiler prefixes) are readable, and the sandbox has no network access, no access to the rest of the home directory, credentials, other caches or inherited environment. A request to run `cargo` updates, package installs, network-dependent tests or other host-installed tools outside the sandbox is therefore not treated as suspicious by itself; the reviewer judges the command and its effects instead.

**Enable only for trusted work.** Unsandboxed commands run as your OS user and can read secrets, delete files and send data over the network. File contents and command output can reach the model and saved history. Turning auto-approval off does not stop a command already running or undo changes. A reviewer denial or a failure to reach the reviewer does not bypass these boundaries.

Server file tools accept absolute paths or paths relative to the workspace. External requests show the normalized absolute target. File tools reject symlinks and hard-linked files. `read` replaces `view_image`. It rejects images over 50 MiB or 50 megapixels and downsizes or re-encodes images over 3 MiB or 1568 pixels on the long edge. Re-encoding an animated GIF or WebP keeps only its first frame.

`read` accepts unencrypted PDFs up to 3 MiB and 32 pages. On OpenAI, Mistral and OpenRouter models with PDF input, the whole document is sent to the provider. Other models receive locally extracted text without visual layout. Use `offset: 1` to request text explicitly and `offset`/`limit` to page through lines. There is no OCR. The combined attachment limit per tool round is 8 MiB. Switching models omits unsupported attachments from requests without rewriting saved history.

Refresh an existing registration with `cait provider add <id> --catalog-only` to cache the model’s input modalities. Without catalog metadata, Cait uses endpoint defaults; DeepSeek requires an explicit image capability. Codex and Fireworks use text extraction for PDFs.

There is one `bash` tool: it runs in the workspace sandbox by default and accepts optional `timeout` (1 to 600 seconds, default 120). Setting `unsandboxed: true` is a **request** to run outside the sandbox, not a permission: it still goes through approval (a person or the reviewer) and can be denied. Sandboxed calls never fall back to unsandboxed execution. The unsandboxed runner pins the workspace root, inherits the server environment and limits each output stream to 40,000 bytes. Configuring `read_only_workspace` keeps that tree read-only and disables external file tools and unsandboxed `bash` requests across the server.

## Verification

`cargo test --workspace` runs offline-capable tests with scripted models. [The layer integration test](crates/cait-server/tests/layers.rs) exercises both a local calendar agent with a remote model and a persistent server agent with a read-only workspace. Live provider tests are ignored by default.
