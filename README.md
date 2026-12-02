# mcp-lazy-proxy

Keep MCP tools available while releasing their backend processes between uses. This small native Rust proxy caches discovery responses, starts servers for live requests, and cleans up their process trees when work is finished.

## Why this exists

Opening chats, windows, and subagents can multiply MCP runtimes. Servers started to list their tools may then stay resident for the rest of the session. A separate cleanup problem appears when a launcher exits while its children keep running, consuming memory and sometimes holding ports or database locks.

These problems have been reported across popular agent applications:

| Application | Reported behavior | Source |
| --- | --- | --- |
| Codex | Duplicate MCP process trees accumulate across sessions; terminating a launcher misses descendants on Windows | [openai/codex #34614](https://github.com/openai/codex/issues/34614) |
| Codex | Local stdio MCP servers are repeatedly spawned and retained within one task | [openai/codex #38754](https://github.com/openai/codex/issues/38754) |
| Cursor | Reloading or restarting leaves orphan MCP processes, increasing memory use and keeping ports occupied on macOS | [Cursor community report](https://forum.cursor.com/t/mcp-process-leak-orphaned-children-on-restart/156478) |
| Claude Code | MCP children accumulate after session exit on Windows | [anthropics/claude-code #58918](https://github.com/anthropics/claude-code/issues/58918) |
| MCP TypeScript SDK | Closing stdio terminates the immediate child while descendants launched through tools such as npx or uvx survive | [typescript-sdk #2023](https://github.com/modelcontextprotocol/typescript-sdk/issues/2023) |

The reports describe particular versions and environments. They provide concrete examples of the two lifecycle problems this project addresses: **keeping unused backends resident** and **leaving descendants behind during shutdown**. Windows x64 is the tested release target; the Cursor report illustrates the same broader cleanup problem on macOS.

## What changes with the proxy

| Situation | Proxy behavior |
| --- | --- |
| A client asks for a catalog already fetched by another process | Serve the cached response from a shared directory in the user's temporary folder |
| A cold discovery request starts a backend | Fetch its response, cache successful metadata, and close the discovery-only backend as soon as outstanding requests finish |
| Client or server sends a ping | Answer locally, leaving the backend lifecycle unchanged |
| A tool is called | Start the backend, complete its handshake, and forward the live request |
| Work finishes | Keep the backend for the configured idle period, then close its process tree |
| Client exits or the proxy is killed | Clean up the owned backend tree using Windows Job Objects |
| A request stops responding | Apply an independent response deadline, return an error, and clean up the backend |

The client keeps its connection to the lightweight proxy while the heavier backend comes and goes. Each proxy instance owns its backend processes; discovery responses are shared through the disk cache. Concurrent cold misses may briefly start separate backends.

## Install and run

Install or update the latest release to `%LOCALAPPDATA%\Programs\mcp-lazy-proxy`:

```powershell
irm https://raw.githubusercontent.com/kucharskill/mcpLazyProxy/main/install.ps1 | iex
```

Or [download the Windows x64 executable](https://github.com/kucharskill/mcpLazyProxy/releases/latest/download/mcp-lazy-proxy.exe) directly. It is a standalone native binary; install the runtime required by your chosen backend, such as Node.js or Python, separately.

```powershell
.\mcp-lazy-proxy.exe -- node server.mjs
.\mcp-lazy-proxy.exe -- uvx example-mcp
.\mcp-lazy-proxy.exe --version
```

Put the proxy in the MCP client's `command` field and move the original command and arguments after `--`. Retain the server's environment and working directory:

```json
{
  "mcpServers": {
    "example": {
      "command": "C:/tools/mcp-lazy-proxy.exe",
      "args": ["--", "node", "C:/servers/example/server.mjs"]
    }
  }
}
```

For Windows `.cmd` launchers, use `cmd.exe /d /s /c` with quoting appropriate for the backend command.

The installer updates the executable at the same path. Running sessions keep
their current version. If Windows blocks replacement, close the application
holding the file and retry.

The Windows proxy checks for updates at startup. GitHub checks run at most
once every ten minutes and skip freshly installed copies during that interval.

## Cache and lifetime

Successful `initialize`, `server/discover`, `tools/list`, `resources/list`, and `resources/templates/list` results are cached for **10 minutes**. The first proxy instance for a cache identity discards metadata left by previous runs. Concurrent instances share fresh responses until the last instance exits; the next start refreshes metadata even within the TTL. The cache preserves their full results, including schemas, extension fields, numeric precision, and server metadata such as `ttlMs`. The local cache TTL is configured independently. Resource list-change and client root-change notifications invalidate both resource catalogs. The proxy adds its process control tool when serving the catalog, including from cache.

`mcp_process_status` reports the local backend state, its configured idle limit,
and the seconds before it is eligible to stop. Outstanding requests can delay
shutdown. A status-only call also returns `logFilePath` when the instance has a
log. The path points to the local file and the response contains no log entries.

- Omit `keep_alive_sec` to check status without changing the deadline.
- Set it to a positive integer up to 86400 to keep a running backend alive at
  least that long from now. A later existing deadline stays in effect.
- Set it to `0` to stop the backend once current requests finish, even when
  automatic idle shutdown is disabled. Save work kept in process memory first.

This tool leaves stopped backends asleep. The next regular tool call starts the
backend again. `mcp_process_status` is reserved for the proxy.

**Discovery-only backends close immediately after their outstanding requests finish.** This applies with any cache TTL and also with `--idle-ms 0`. Separate cold legacy initialization and tool-list requests may each start a backend; the proxy replays the handshake as needed.

After a real client operation, the default idle allowance is **30 minutes**, renewed when the request is sent and when its response arrives. Discovery, pings, and background server callbacks leave that deadline unchanged. Pending requests in either direction protect the process until their responses or deadlines arrive.

When replicas request the same uncached metadata, one fetches it while the others wait up to **30 seconds** for the shared result. Waiting leaves pings responsive. If the owner exits, another replica can take over; after 30 seconds a waiting replica can start its own backend. Separate commands, environments, working directories, and metadata requests have separate locks.

Discovery and initialization (`server/discover`, `initialize`, and replayed handshakes) have a **120-second startup timeout**. If the client abandons pending discovery and falls back to legacy initialization, the proxy starts a fresh backend for that handshake.

Other requests have a separate **1-hour response timeout**. A timeout ends the backend and returns error `-32000` to outstanding client requests, including concurrent operations. Their effects may already have happened, so the client receives the error and decides how to proceed. A later request can start a fresh backend.

## Options

| Option | Default | Purpose |
| --- | --- | --- |
| `--cache-dir DIR` | `<OS temp>/mcp-lazy-proxy` | Discovery cache location; Windows uses the user's `%TEMP%` |
| `--cache-ttl-ms N` | `600000` | Metadata lifetime from write time; `0` requests fresh metadata each time |
| `--idle-ms N` | `1800000` | Backend idle allowance after real operations; `0` retains it until the client exits or a failure occurs |
| `--shutdown-ms N` | `2000` | Graceful shutdown allowance before forced tree cleanup |
| `--response-timeout-ms N` | `3600000` | Independent deadline for each forwarded request |
| `--group NAME` | Private to each process | Share one lazy backend between matching local proxy instances |

Durations are in milliseconds, up to 86400000. Cache TTL and idle accept zero.

### Choosing an idle period for stateful tools

Application state held in backend RAM lasts for that process's lifetime. For an editor or another workflow that relies on an in-memory session, choose a retention period that fits the work and save persistent state before it expires. For example, `--idle-ms 10800000` keeps the backend for three hours after the last real response. Use `--idle-ms 0` when the session should last until the client disconnects. Discovery-only processes still close immediately.

For process-bound identifiers inside a handshake or tool catalog, use `--cache-ttl-ms 0` to retrieve fresh metadata. Bridges to a separate desktop application should be checked for successful reconnection to that application's existing state.

### Sharing a backend

Put `--group NAME` before `--` in each proxy command that should share a backend:

```text
mcp-lazy-proxy --group ffmpeg -- npx.cmd -y mcp-ffmpeg-runtime@latest
```

The name, backend command, working directory, environment, and proxy settings determine which instances can share. A project with a different working directory gets its own backend. Set a common working directory only when the server's behavior and input paths allow it.

Use a group for tools whose state can be shared across clients. Grouped clients share idle and sleep controls. Choose separate groups or omit the option for workflows that need separate process state or legacy client callbacks, resource subscriptions, or session logging controls.

If the owner exits, the next request can elect a surviving proxy and reconnect. Calls interrupted by the exit return an error. Each MCP message is limited to 16 MiB.

## Diagnostics

Use `mcp_process_status` to find the log for the current proxy. The log can
contain environment values and MCP messages, so review it before sharing.
