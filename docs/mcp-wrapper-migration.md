# Migrating MCP wrappers to mcpLazyProxy

Migrate one MCP at a time. Keep its existing entry point and tool contract. Move
generic process lifetime and discovery caching to mcpLazyProxy, which already
sits between the client and the wrapper. Record the checks below before moving to
the next integration.

## Responsibilities

| Move to mcpLazyProxy | Keep in the wrapper or server |
| --- | --- |
| Generic idle and sleep timers, discovery-only shutdown, and restart on the next request. | Launch the actual MCP server when the wrapper starts. Preserve executable resolution, required runtime setup, working directory, environment forwarding, and argument handling. |
| Shared disk cache for complete MCP results from `initialize`, `server/discover`, and `tools/list`. | Produce accurate discovery and catalog responses, including tool schemas, pagination, capabilities, cache hints, and change notifications where supported. Keep application caches and storage. |
| Generic response deadline, fallback process-tree cleanup, and idle status/control via `mcp_process_status`. | Clean up gracefully on stdin EOF or cancellation. Keep timeouts and cleanup specific to a tool or API, such as browser shutdown or a service request deadline. |
| Reestablishing the MCP transport and replaying the initialization handshake when applicable. | Authentication, permission checks, approvals, argument validation, tool adaptation, and application-session recovery. Keep meaningful progress notifications and errors. |

A wrapper should remain a working stdio MCP command when run directly. It
should start its backend as part of normal startup and exit cleanly when its
client closes stdin. A pure launcher can forward the streams directly. Keep
protocol handling where the wrapper adds tools, translates messages, or enforces
policy. Send diagnostics to stderr so stdout contains MCP messages.

## Migration steps

1. **Capture the current contract.** Record the package or command, public
   configuration and overrides, the tool names and schemas, and one representative
   call. Find the code for the inner idle timer, cached discovery, process
   restart, and cleanup. Check whether each part only duplicates the proxy or
   also owns application state or enforces a policy.
2. **Remove the verified duplicates.** Start with the inner MCP metadata cache
   and generic idle timer. Remove generic respawn, duplicate idle status tools,
   and configuration that only supports those paths when they have no remaining
   callers. Keep the server's graceful shutdown and application cleanup. If a
   public option still has callers, document its replacement or retain it for a
   transition. Keep the existing launcher's package channel and version policy.
3. **Check restart safety.** List the state that lives only in the process, such
   as an unsaved document, browser context, task, subscription, or connection
   identifier. Verify what a fresh process can reopen or reattach to and what
   must be saved or kept alive. Keep retries at the layer that knows whether an
   operation is safe to repeat. A lost response can follow a completed write.
4. **Deploy with the existing outer command.** Put any proxy options before
   `--`. Keep the existing backend command and arguments after it, with the
   integration's current working directory, environment and client permissions.
   Preserve Windows launcher quoting when the backend is a `.cmd` file.

## State and cache settings

- Default backend retention is 30 minutes after a real operation. For a longer
  gap, a client can use `mcp_process_status` with a positive `keep_alive_sec`.
  `keep_alive_sec: 0` requests shutdown after outstanding work finishes.
- Use `--idle-ms 0` when automatic idle shutdown would disrupt stateful work
  after a real call. A process used only for discovery still exits as soon as
  its outstanding requests finish. Background jobs and long-lived subscriptions
  need a separate check because they can outlive the call that created them.
- Use `--cache-ttl-ms 0` if discovery metadata contains IDs tied to the server
  process or cannot be reused across launches. A fresh catalog does not keep
  the discovery process alive. If initialization itself creates indispensable
  state, resolve how to recover that state or keep the current path for that
  integration before switching.

See [Cache and lifetime](../README.md#cache-and-lifetime) for the proxy settings.

## Acceptance checks

- Run the candidate directly. Initialize, list tools, run a safe representative
  operation, and close stdin. Confirm a clean exit and cleanup of owned children.
- Run through mcpLazyProxy with an empty test cache, then start another proxy
  with the same command, working directory, and environment. Confirm the
  expected catalog and schemas, including identifiers on later pages and just
  one `mcp_process_status` in the combined catalog. Check that a warm discovery
  call leaves the backend stopped when the cache is enabled.
- Run a representative call, wait for idle expiry or request
  `keep_alive_sec: 0`, and verify that the owned process tree exits. Confirm
  that the original MCP connection stays open and the next regular call
  successfully starts a fresh backend. Use a short idle period for this test.
  The status-only call returns `logFilePath` when a proxy log is available.
- If the server uses in-memory state or sends notifications, test the affected
  workflow across restart. Test cancellation and concurrent requests if the
  wrapper used to supervise them. Report any safety or state checks that moved
  and where they now run.
- Report which functions and options were removed or retained, which tests
  passed, and which previously tested command or package version can be restored.
