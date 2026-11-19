# Runtime Checkpoint Control

This document records the current control-plane model for runtime checkpoint and
checkout.

## Layering

The external API is runtime-oriented. Callers control a runtime object by using
`runtime_id` and `checkpoint_id`; they do not need to know which session or
backend instance is carrying that runtime.

Internally, the implementation uses this layering:

| Layer | Current role | External exposure |
| --- | --- | --- |
| Runtime | Control-plane object used for checkpoint and checkout | Exposed as `runtime_id` and `RuntimeRecord` |
| Session | Gateway execution state, conversation identity, lifecycle state, handle state, and resolved agent runtime snapshot | Mostly hidden behind runtime APIs; `runtime_id` equals `session_id` |
| Backend | Operation substrate for file, exec, search, export, and provider snapshots | Internal; backend ids are not returned by `RuntimeRecord` |

`RuntimeRecord` is derived from `SessionRecord`:

```rust
pub struct RuntimeRecord {
    pub runtime_id: String,
    pub conversation_id: String,
    pub sender_id: String,
    pub status: SessionLifecycleStatus,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}
```

`runtime_id` is the same value as `SessionRecord.session_id`. The
backend binding is kept inside `SessionRecord.backend_instance` and the
`BackendManager` session index, which maps a session/runtime id to a backend id.
This keeps backend placement and provider-native ids out of the public runtime
record.

## Public Runtime API

The daemon exposes runtime checkpoint control through the protected HTTP API.
Bearer authentication applies when `[http]` auth is configured.

| Endpoint | Request | Response | Meaning |
| --- | --- | --- | --- |
| `GET /api/v1/runtimes/checkpoints` | — | `Vec<RuntimeCheckpointSummary>` | List every checkpoint known to the process-local store |
| `POST /api/v1/runtimes/checkpoint` | `RuntimeCheckpointRequest` | `RuntimeCheckpointResult` | Capture the current idle runtime as a checkpoint |
| `POST /api/v1/runtimes/checkpoint/delete-snapshot` | `RuntimeCheckpointSnapshotDeleteRequest` | `RuntimeCheckpointSnapshotDeleteResult` | Delete the provider snapshot/template referenced by a checkpoint |
| `POST /api/v1/runtimes/checkout` | `RuntimeCheckoutRequest` | `RuntimeCheckoutResult` | Create a new runtime from an existing checkpoint |
| `POST /api/v1/runtimes/pause` | `RuntimePauseRequest` | `RuntimePauseResult` | Snapshot an idle runtime and release its live backend |
| `POST /api/v1/runtimes/resume` | `RuntimeResumeRequest` | `RuntimeResumeResult` | Restore a paused runtime with the same runtime id |

The catalog endpoint is registered alongside the mutating routes
(`apps/serverside/src/httpserver/router.rs`) and is protected by the same
bearer authentication. Each returned `RuntimeCheckpointSummary` carries
`has_provider_snapshot`, which tells you whether the checkpoint can currently back a
provider-side checkout without a fresh snapshot
(`apps/shared/src/runtime_checkpoint.rs`; computed at
`apps/shared/src/runtime_checkpoint.rs`). It is `true` only when a
`BackendCheckpointRef` exists *and* still holds a provider snapshot id; after
`checkpoint/delete-snapshot` clears that id the flag becomes `false` while the checkpoint
record itself remains (`apps/shared/src/runtime_checkpoint.rs`).

### Lease fields on mutating requests

The checkpoint, pause, and resume request bodies each accept an optional `client_id`
that identifies the lease holder:

| Request | Field | Source |
| --- | --- | --- |
| `RuntimeCheckpointRequest` | `client_id: Option<String>` | `crates/protocol/src/wire.rs` |
| `RuntimePauseRequest` | `client_id: Option<String>` | `crates/protocol/src/wire.rs` |
| `RuntimeResumeRequest` | `client_id: Option<String>` | `crates/protocol/src/wire.rs` |

`RuntimeCheckoutRequest` instead accepts `options: Option<Value>` for backend-specific
checkout options (`crates/protocol/src/wire.rs`); it does not carry a `client_id`.

Lease enforcement is **opt-in** and driven by the `XIAOO_ENFORCE_LEASE` environment
variable (`apps/shared/src/gateway/bootstrap.rs`). Accepted truthy values are
`1`, `true`, `yes`, and `on` (case-insensitive, trimmed); anything else — including unset —
leaves enforcement off for gradual rollout.

- **Default (off):** mutating RPCs that carry no `client_id` bypass the lease check
  (`apps/serverside/src/httpserver/router.rs`).
- **`XIAOO_ENFORCE_LEASE=on`:** mutating RPCs without a `client_id` are rejected with
  `LeaseRequired` (HTTP 401) (`apps/shared/src/gateway/session_service_impl.rs`).

Anonymous callers are the target of the check; clients that already hold a lease are
unaffected (`apps/shared/src/gateway/session_service_impl.rs`).

`RuntimeCheckpointRequest` contains `runtime_id`, optional `name`, and optional
`metadata`. The result returns a generated `checkpoint_id`, the public
`RuntimeRecord`, and the previous checkpoint head for the same runtime when one
exists.

`RuntimeCheckoutRequest` contains `checkpoint_id`, optional `conversation_id`,
optional `sender_id`, and optional `metadata`. Checkout always creates a new
runtime branch. The caller cannot provide the child runtime id; the service
generates it from the source runtime id plus a UUID suffix.

`RuntimeCheckpointSnapshotDeleteRequest` contains `checkpoint_id`. The service
looks up the checkpoint's internal `BackendCheckpointRef` and deletes only the
provider snapshot recorded there; callers cannot provide an arbitrary provider
template id. The checkpoint record remains in the process-local store, but its
provider snapshot id is cleared after successful or already-deleted provider
cleanup.

`RuntimePauseRequest` contains `runtime_id`, optional `name`, and optional
`metadata`. Pause requires the runtime to be idle. For E2B-backed runtimes it
creates or reuses a provider snapshot/template, deletes the live sandbox through
the backend release path, clears the runtime's backend binding, and stores the
paused checkpoint in memory.

`RuntimeResumeRequest` contains `runtime_id` and optional `metadata`. Resume
requires the runtime to be `paused`; it creates a new backend from the paused
checkpoint and keeps the same `runtime_id`.

## Runtime Checkpoint Shape

The in-memory checkpoint store records:

- `checkpoint_id`
- `runtime_id`
- `parent_checkpoint_id`
- a `SessionRecord` snapshot
- an optional `BackendCheckpointRef`
- creation time, name, and metadata

Alongside the checkpoint records it keeps two runtime-scoped head indexes
(`apps/shared/src/runtime_checkpoint.rs`):

- `runtime_heads` — maps a runtime id to its latest (current) checkpoint id
  (`apps/shared/src/runtime_checkpoint.rs`);
- `paused_runtime_heads` — maps a paused runtime id to the checkpoint it should resume from
  (`apps/shared/src/runtime_checkpoint.rs`).

Closing a runtime removes both index entries together with every checkpoint record for that
runtime (`apps/shared/src/runtime_checkpoint.rs`).

The store is process-local: restarting the daemon loses runtime checkpoints.

Checkpoint and checkout require the source runtime to be idle. A running or busy
session returns `SessionBusy` because the session snapshot and backend snapshot
must describe a stable point in time.

## Backend Checkpoint Behavior

Backend checkpointing is internal to runtime checkpointing.

`BackendManager::checkpoint_backend` accepts either a `backend_id` or a
`session_id`. Runtime checkpoint uses the session/runtime id path so it can stay
above the backend layer.

For E2B backends, checkpoint creates a provider snapshot by calling the E2B
snapshot API and stores the returned provider snapshot id inside
`BackendCheckpointRef.provider_snapshot_id`. Checkout uses that snapshot id to
create a new E2B-backed backend for the child runtime.

Providers without snapshot checkout support return `UnsupportedBackend` for
checkout. Local restore is not implemented.

## E2B Sandbox Timing

E2B runtime checkpoint and checkout include provider-side sandbox work:

| Operation | Provider work | Notes |
| --- | --- | --- |
| `POST /api/v1/runtimes/checkpoint` | Calls the E2B snapshot API for the source sandbox when the backend is dirty or has no reusable checkpoint | Clean backends with an existing checkpoint can reuse the prior `BackendCheckpointRef` and avoid a new provider snapshot |
| `POST /api/v1/runtimes/checkout` | Starts a new E2B sandbox from the provider snapshot and binds it to the child runtime id | The child runtime receives a generated id; callers cannot provide it |
| `POST /api/v1/runtimes/checkpoint/delete-snapshot` | Deletes the E2B snapshot/template by calling the E2B delete-template API | This is explicit cleanup for snapshots the caller no longer needs for future checkout |
| `POST /api/v1/runtimes/close` | Releases the runtime backend and deletes the E2B sandbox when no runtimes remain bound to that backend | Close time is separate from checkpoint/checkout timing |
| `POST /api/v1/runtimes/pause` | Calls the E2B snapshot API, then deletes the live sandbox | The checkpoint template remains available for resume |
| `POST /api/v1/runtimes/resume` | Starts a new E2B sandbox from the paused checkpoint template | Resume is subject to the active E2B sandbox limit |

Use `curl -w '%{time_total}'` around the checkpoint and checkout requests when
measuring from a client. That value is end-to-end HTTP latency as observed by the
caller; it includes daemon bookkeeping and E2B provider calls, but not the LLM
turns needed to prepare or validate the runtime state.

As an order of magnitude, checkpoint takes roughly 1-2 seconds and checkout
roughly 2-3 seconds against an E2B backend. These are operational examples
rather than SLA values. They can vary with E2B service latency, network path,
snapshot size, template cold/warm state, and daemon host load.

## Dirty Tracking

Backend dirty tracking lives in `apps/shared/src/backend/dirty_write.rs`. It is
a conservative operation-level invalidation wrapper, not a file diff engine.

The backend is marked dirty after these successful operations:

- `write_bytes`
- `create_dir_all`
- `create_dir_all_with_extra`
- `temp_path`
- `exec`, once it returns `Ok(ExecResult)`, even if the process exit code is
  non-zero

`exec_streaming` intentionally does not mark the backend dirty: streaming stdout
is read-only and does not change the workspace
(`apps/shared/src/backend/dirty_write.rs`).

Read-only operations do not mark the backend dirty:

- `stat`
- `read_bytes`
- `search`
- `export`

If a backend is clean and already has a `BackendCheckpointRef`, a new backend
checkpoint reuses that ref. If it is dirty or has no previous checkpoint ref,
the manager creates a new backend checkpoint and clears the dirty flag.

## Checkout Versus Resume

`checkout_runtime` and `resume_session` are different operations:

| Operation | Input | Creates new id | Backend action | Use case |
| --- | --- | --- | --- | --- |
| `checkout_runtime` | `checkpoint_id` | Yes, a generated child `runtime_id` | Optional backend checkout from `BackendCheckpointRef` | Branch from a stable checkpoint |
| `pause_runtime` | existing `runtime_id` | No | Snapshot then release the live backend | Free provider resources while preserving runtime state |
| `resume_runtime` | paused `runtime_id` | No | Backend checkout from the paused checkpoint | Continue a paused runtime |
| `resume_session` | existing `session_id` | No | No checkpoint or backend checkout | Reattach to an existing live session handle |

Checkout is non-destructive. It copies the checkpointed session context,
optionally overrides `conversation_id` and `sender_id`, binds a checked-out
backend when the checkpoint has one, saves the child session, and registers the
checkpoint as the child runtime head.

Resume only returns the current snapshot of an existing session handle. It does
not create a checkpoint, does not create a branch, and does not change backend
placement.

## ACP conversation attachment

The [ACP portable state](acp.md#portable-conversation-state) is a versioned
conversation attachment saved by the client. It contains model context,
visible replay history, and todos. Each import creates a fresh runtime and
resolves the model from the launcher configuration.

The client owns the matching workspace snapshot and its checkout. Freeze
writes and prompts from ACP export through workspace snapshot completion.
Present the original logical root in each restored workspace; the client
maps that root to the separate physical checkout. The attachment contains no
backend checkpoint reference or runtime credentials.

## Module Layout

- Runtime checkpoint API types live at `apps/shared/src/runtime_checkpoint.rs`
  and are re-exported from `xiaoo_shared` crate root.
- Session-scoped runtime assembly and resolution live under
  `apps/shared/src/gateway/session_runtime/`.
- Backend manager types live under `apps/shared/src/backend/`; shared backend
  request/result shapes are grouped in `apps/shared/src/backend/base.rs`.
- Provider-specific code may still use provider-native words such as sandbox
  when talking to E2B or Conch. The xiaoO manager-facing layer uses backend and
  runtime terminology.
