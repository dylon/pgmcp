# pgmcp MCP Capabilities

The five MCP capabilities pgmcp registers (Tools, Resources, Completions,
Logging, Tasks). For tool semantics see [tool-catalog.md](tool-catalog.md).


pgmcp advertises 5 of 8 MCP capabilities:

| Capability      | Description                                                                   |
|-----------------|-------------------------------------------------------------------------------|
| **Tools**       | 71 tools across 9 capability tiers                                            |
| **Resources**   | 2 static resources + 3 resource templates with URI parameters                 |
| **Completions** | Auto-completion for resource template parameters (`{name}`, `{path}`)         |
| **Logging**     | Server-to-client log push with dynamic verbosity control via `set_level()`    |
| **Tasks**       | Long-running async operations (reindex) with progress tracking & cancellation |

### MCP Resources

| URI                | Description                        |
|--------------------|------------------------------------|
| `pgmcp://stats`    | Current indexing statistics (JSON) |
| `pgmcp://projects` | List of indexed projects (JSON)    |

### MCP Resource Templates

| URI Template                  | Parameter | Completable | Description                  |
|-------------------------------|-----------|-------------|------------------------------|
| `pgmcp://project/{name}`      | `name`    | Yes         | Project details by name      |
| `pgmcp://project/{name}/tree` | `name`    | Yes         | File tree for a project      |
| `pgmcp://file/{path}`         | `path`    | Yes         | Read an indexed file by path |

### Logging

The server pushes log messages to connected clients at the configured verbosity level.
Clients can change the level at any time via `logging/setLevel` (one of: `debug`, `info`,
`notice`, `warning`, `error`, `critical`, `alert`, `emergency`). Log events include
indexer progress, errors, and reindex lifecycle.

### Tasks

Every `reindex` invocation is a long-running daemon task, including ordinary
`tools/call`, MCP task creation, REST, and the CLI. The initial response returns
`taskId` immediately; the daemon queues concurrent reindexes behind one shared
mutation lock and performs bounded, timeout-lifted deletion batches. Clients can
poll `tasks/get` for progress, retrieve results via `tasks/result`, list tasks
with `tasks/list`, or cancel with `tasks/cancel`. REST clients use the equivalent
`/api/tasks/{taskId}` routes, and CLI clients use `pgmcp task`.

Reindex never truncates the database. A file/project/language request deletes
only that indexed slice before rebuilding it; a full request clears only
daemon-derived file and git index rows. Tracker, session, memory, configuration,
and other service data remain intact. Tracked file work uses a bounded priority
lane with weighted fairness over startup/reconcile indexing.

`completed` is an end-to-end guarantee: the workspace walk finished and every
submitted file worker acknowledged successful indexing. Merely admitting work
to the embedding queue does not complete the task. Explicit reindexes retry
files even when the normal reconcile failure bound has been reached; worker
failures make the task fail with affected-path evidence and refresh the ledger.

---
