# Publishing platform plan — capability targets and priority order

Date: 2026-12-03
Status: accepted for implementation (first slice in progress)
Builds on: `docs/DIRECTION.md` (D-1…D-6), `docs/PROPOSAL-RUST-REBUILD.md` (P0–P6),
`docs/design/2026-11-17-xpst-product-design.md`, `docs/PLATFORM-CAPABILITY-MATRIX.md`.

## 1. Why this document exists

A hosted cross-posting API product (referred to here as *the reference product*)
has been recommended to the maintainer as the best-in-class implementation of the
job xPST exists to do. Its public documentation describes a coherent, complete
publishing platform: one request envelope for twelve destinations, asynchronous
publishing with a submission id, a schedule queue with a posting-slot calendar,
per-platform daily caps, media by URL or presigned upload, post analytics, a REST
API and a hosted MCP server, and a metered AI content layer.

This document is the honest teardown of that surface as a **build target list**:
what the reference product does, which of those behaviours xPST should replicate,
in what order, and — for each one — what xPST's structural advantage is. It is a
plan, not a comparison for marketing. Nothing here is copied: the reference is
publicly documented *behaviour and API shape*, and every implementation below is
xPST's own, written against xPST's own contracts.

Two rules govern the whole plan:

- **Replicate behaviour, never code.** No source, copy, asset or schema from the
  reference product enters this repository. Where its API shape is a good idea
  (one envelope, a platform field, a job id), xPST adopts the *idea* and designs
  its own types.
- **Never claim a capability the engine cannot execute.** xPST's existing rule —
  a surface may not advertise what the engine cannot do — applies to every row
  below. A planned row is documented as planned; a shipped row is behind tests.

## 2. Design principles (the "beat it" list)

These are the properties xPST must hold that a hosted, metered, polling API
structurally cannot. They are not features to schedule; they are constraints on
every feature that is scheduled. A slice that violates one is rejected even if it
matches the reference product.

### P-1 — Local first, self-hostable, no third party in the path

The reference product is a hosted service: it holds the operator's OAuth tokens,
its media, and its post history, and every publish is a request to its servers.
xPST runs on the operator's machine. Credentials live in the local encrypted
store, media never leaves the machine except to the destination platform itself,
and the whole product works with no account anywhere.

*Consequence for every slice:* a feature that requires a hosted component is
either redesigned to run locally or explicitly marked as an optional hosted tier.
The default path has no server.

### P-2 — Completion events, not polling

The reference product publishes asynchronously and exposes a submission id that
the caller must poll for status; it has no publish webhooks. That is a hosted
architecture's compromise — the caller cannot see inside the service, so it must
ask repeatedly.

xPST owns the process that publishes. A publish job therefore emits a **durable
completion event** the moment it settles: a local event log the CLI, the MCP
server, the HTTP API and the desktop shell all read, plus a subscription surface
so an agent or a script can wait on a job instead of polling it. Polling remains
available (it is the lowest common denominator for a remote client), but it is
never the only way to learn an outcome.

*Consequence:* every job state transition is written to a durable record before
it is reported, and the record is the event. A caller that reconnects after a
crash can replay from the last event it saw.

### P-3 — Analytics beyond own posts

The reference product ranks and tracks posts **only for content published
through it**, and one of its destinations returns no metrics at all. That is a
consequence of the hosted model: it can only see what it posted.

xPST already collects metrics for content it did not publish (the YouTube
uploads-playlist discovery path exists precisely because a channel's existing
uploads are not in `state.json`). The target is to make that the normal case:
analytics over the account's whole timeline, with an explicit ownership gate so
the engine never claims a post it cannot prove is the operator's.

*Consequence:* a metrics row always carries its provenance — `published_by_xpst`,
`discovered`, or `unknown` — and a ranking never mixes proven and unproven rows
without saying so.

### P-4 — Surface parity: REST, MCP and CLI are one capability

The reference product ships a REST API and a hosted MCP server with a large named
tool set, and the two are separate implementations of the same capability. xPST's
rule is stronger: a capability is implemented **once**, in a crate below every
surface, and each surface is a thin projection of it. The CLI, the MCP tool, the
HTTP route and the desktop UI must answer the same question the same way, and a
test must prove it.

*Consequence:* a new capability lands with its payload builder in `xpst-surface`
(or lower), its MCP projection in `xpst-mcp`, and its CLI projection in
`xpst-cli` — never with a second copy of the logic in any of them.

### P-5 — Unmetered local generation

The reference product's AI layer (a trained writer, templates, a source
repurposing engine, design rendering, faceless video) is credit-metered: every
generation is a billable call to its servers.

xPST's generation is local and unmetered. The deterministic generators already
ship (`xpst_suggest_caption`, `xpst_generate_ideas`); the target is to extend
that to local model inference the operator runs themselves, with the same
contract: a generation is a local computation with a deterministic fallback, and
nothing is billed per call.

*Consequence:* a generation feature must work with no network at all, and must
degrade to its deterministic path rather than failing when no local model is
configured.

### P-6 — Privacy: no third party ever holds tokens or data

This is P-1 stated as a security property, because it is the one the reference
product cannot offer at any price. Tokens are encrypted at rest on the operator's
machine; media is staged locally; the post ledger is a local file; the analytics
ledger is a local SQLite database. The only outbound traffic is to the
destination platforms themselves.

*Consequence:* every new integration is reviewed against "what does this send,
to whom, and can it be turned off". A feature that phones home is opt-in and
documented as such.

## 3. Capability map

Priority is **P0** (the first slice, in this change), **P1** (next, ordered),
**P2** (after P1), **P3** (deliberate later), **—** (not planned, with the
reason). "Reference behaviour" is what the public documentation describes;
"xPST target" is what this repository will build.

### 3.1 Publishing core

| # | Reference behaviour | xPST target | Priority | Notes |
|---|---|---|---|---|
| 1 | One request envelope; the destination is a field, not a separate endpoint | **Unified publish job model**: one `PublishRequest` with a typed destination target, per-target validation, and a durable job record | **P0** | This change. See §4. |
| 2 | Asynchronous publish with a submission id and status polling; no webhooks | **Durable job state machine** (`queued` → `scheduled` → `publishing` → `published` / `failed`) with the platform error preserved, plus a **completion event** (P-2) | **P0** | The state machine ships in P0; the event subscription surface is P1. |
| 3 | Per-platform daily caps enforced by the service, stricter than the platform's own limits | **Per-platform daily caps enforced in the scheduler path**, from the existing `xpst-limits` envelope table, with the operator's `config.rate_limits` override | **P0** | The envelope table already exists and is policy-tested; P0 wires it into the job path. |
| 4 | Schedule queue plus a posting-slot calendar with "next free slot" | **Slot calendar**: given the caps and the queue, answer the next instant a destination may publish, and offer it as a scheduling default | P1 | Builds directly on P0's cap arithmetic. |
| 5 | Media by URL or presigned upload | **Media by local path (already shipped) plus a public-URL transport for destinations that fetch their own media** | P1 | xPST's `MediaTransport` already distinguishes local upload from public URL; the gap is a URL staging path. |
| 6 | Twelve destinations through one envelope | **Destination breadth on the existing capability matrix**, in the order the matrix already ranks them | P2 | Breadth is worth less than honesty: a destination lands only when its provider crate can really publish. |
| 7 | Per-route documented rate limits | **Per-destination envelope with the vendor ceiling recorded next to the operator cap** (already shipped in `xpst-limits`) | — | Already done; the reference product's version is a subset. |

### 3.2 Scheduling and queueing

| # | Reference behaviour | xPST target | Priority | Notes |
|---|---|---|---|---|
| 8 | A queue that survives a restart and never double-posts | **Durable queue with an atomic claim** (`pending` → `processing` under a cross-process lock) | — | Already shipped in the Python engine and in `xpst-state`; the job model reuses it. |
| 9 | Pause / resume the whole queue | **Queue pause with a kill switch** | — | Already shipped (`xpst_schedule_pause` / `_resume`, `schedule.posting_paused`). |
| 10 | Repeat rules (daily / weekly / monthly) | **Repeat rules on a job** | P2 | The queue already stores the rule; the job model must carry it through the state machine. |

### 3.3 Analytics

| # | Reference behaviour | xPST target | Priority | Notes |
|---|---|---|---|---|
| 11 | Rank posts by engagement, per post history, for content published through the service only | **Ranking over the whole account timeline**, with provenance on every row (P-3) | P1 | The ownership gate and the discovery path already exist; the ranking surface is the gap. |
| 12 | One destination returns no metrics | **Per-destination metric availability stated in the payload**, never an empty row that reads as zero | P1 | Same principle as the capability matrix: say what is unknown. |
| 13 | Cross-post group analytics (one piece of content, many destinations) | **Cross-post group report** | — | Already shipped (`xpst_cross_post_analytics`). |

### 3.4 Engagement (comments, DMs, replies)

| # | Reference behaviour | xPST target | Priority | Notes |
|---|---|---|---|---|
| 14 | Comment and DM automation on two destinations only | **Messaging automation on the destinations whose APIs allow it**, opt-in and disabled by default | P3 | The Python engine's Messenger adapter already ships disabled by default (the Rust engine has no Messenger provider crate); broadening it is a per-platform API question, not a design question. |
| 15 | Reply-only DM automation | **Rule-based auto-reply with an explicit rule store** | P3 | Same adapter; the rule store already exists. |

### 3.5 Generation

| # | Reference behaviour | xPST target | Priority | Notes |
|---|---|---|---|---|
| 16 | A trained "viral" writer, credit-metered | **Local caption and idea generation, unmetered, with a deterministic fallback** (P-5) | P2 | The deterministic generators ship; the local-model path is the extension. |
| 17 | Templates | **Caption and post templates stored locally** | P2 | A template is a local document; no service needed. |
| 18 | Source repurposing (video, article, PDF, audio → platform-native drafts) | **Local source ingestion → draft**, reusing the existing source and transcript layers | P3 | The transcript and source layers exist; the draft composition is the gap. |
| 19 | Template design rendering | **Local image composition** | P3 | Needs a rendering dependency; a licence and size decision first. |
| 20 | Faceless video | **Local video assembly** | P3 | Same: a media-pipeline decision, and `ffmpeg` stays an external child process. |

### 3.6 Developer surface

| # | Reference behaviour | xPST target | Priority | Notes |
|---|---|---|---|---|
| 21 | REST API plus a hosted MCP server with a large named tool set | **REST, MCP and CLI as one capability** (P-4), with the MCP surface as the primary agent contract | **P0** (the job model's MCP tool) / P1 (the REST projection) | The MCP registry is the contract; a new capability lands there first. |
| 22 | One API key | **Local credential store, no shared key** | — | Already shipped; structurally better (P-6). |
| 23 | Official automation-platform nodes | **A documented HTTP surface stable enough for an automation platform to call** | P2 | Follows from the REST projection; no bespoke node is needed if the API is honest. |

## 4. First slice: the unified publish job model (P0)

### 4.1 What it is

One type describes "publish this content to these destinations", and one durable
record describes what happened to it. Today the engine has the pieces — a route
plan, a confirmed plan, a schedule queue, a limits envelope — but no single
object an agent can create, watch and read back by id. The job model is that
object.

### 4.2 The request

```
PublishRequest {
    content:  text | media (local path or public URL) | carousel
    caption:  string
    targets:  [PublishTarget]        // typed, validated per destination
    schedule: now | at(instant) | next_free_slot
}

PublishTarget {
    destination: Destination         // the platform enum
    caption:     Option<string>      // per-destination override
    visibility:  Option<Visibility>  // refused when the route cannot honour it
}
```

Validation is per target and happens **before** anything is written or sent:

- an unknown destination is refused by name, never defaulted;
- a content type the destination cannot publish is refused with the reason the
  capability matrix already produces;
- a caption over the destination's limit is refused with the number that caused
  it (never truncated);
- a visibility the route cannot honour is refused, not silently downgraded;
- a target list that validates to nothing is refused as a whole, so a job is
  never created that can publish nowhere.

### 4.3 The state machine

```
queued ──► scheduled ──► publishing ──► published
   │            │             │
   │            │             └──► failed   (platform error preserved)
   │            └──► cancelled
   └──► cancelled
```

Rules that are contract, not implementation detail:

- **Every transition is durable before it is reported.** A crash between the
  provider call and the state write leaves the job `publishing`, which is the
  honest answer: the outcome is unknown, and the reconcile path resolves it
  before any retry. It is never silently reset to `queued`.
- **`failed` preserves the platform's own error** — code, message and the
  destination that produced it — verbatim. A failure a human cannot read is a
  failure they will retry blindly.
- **`published` requires evidence.** A destination id, or an explicit
  `submitted_unconfirmed` marker. A job is never `published` on the strength of
  "the call returned".
- **A terminal state is terminal.** Re-running a job publishes only the
  destinations that are not yet settled, which is what makes a partially
  completed job safe to retry.

### 4.4 Per-platform daily caps in the scheduler path

The cap is the operator's, not the platform's: `xpst-limits` already carries the
documented vendor ceiling next to a deliberately lower operator cap, and
`config.rate_limits` overrides it. The scheduler path asks the cap question
**before** it claims a job for publishing, and a job that would exceed the cap is
deferred to the next instant the cap allows — never failed, never dropped.

The count is over a rolling 24-hour window of settled publishes per destination,
read from the job ledger, so a restart cannot hand the account a fresh budget.

### 4.5 The MCP surface

One tool, following the existing registry pattern:

- `xpst_publish_job` — create a job (`action: "create"`), read one by id
  (`action: "status"`), list the queue (`action: "list"`), or cancel one
  (`action: "cancel"`). Mutating actions carry the existing consent tier; the
  read actions are read-only.

The payload is the job document itself, so an agent that creates a job and an
agent that reads it back are looking at the same shape.

### 4.6 What this slice deliberately does not do

- It does not publish to a live account. The provider call is behind the
  existing `DestinationPublisher` seam, and the tests drive it with a fake. A
  live publish is a separate, explicitly authorised step.
- It does not add a REST route. The HTTP projection is P1, and it will be a thin
  view over the same builder.
- It does not add a completion-event subscription. The durable record is the
  event source; the subscription surface is P1.

## 5. Priority order and rationale

1. **P0 — the job model.** Everything else in this plan is a property of a job:
   caps apply to jobs, slots schedule jobs, analytics read jobs, events report
   jobs. Building the other rows first would mean building them twice.
2. **P1 — completion events, the slot calendar, analytics provenance, the REST
   projection.** These are the four rows where xPST's structural advantage is
   largest and the reference product's architecture is the binding constraint.
3. **P2 — destination breadth, repeat rules, local generation, templates,
   automation-platform readiness.** Valuable, but each depends on a P0/P1
   foundation or on a provider crate that does not exist yet.
4. **P3 — engagement automation, source repurposing, design rendering, faceless
   video.** Real features, but each is a new subsystem with its own licence,
   media-pipeline and API-review questions. They are scheduled last on purpose:
   they are the rows where "we can" and "we should" are furthest apart.

## 6. What "better" means, concretely

For each principle, the measurable claim this plan is held to:

| Principle | Measurable claim |
|---|---|
| P-1 local first | The full publish path runs with no account on any server; a test proves a job completes with the network stubbed to a dead endpoint. |
| P-2 completion events | A caller learns a job's outcome without polling: the event log carries every transition, and a replay from any point reconstructs the final state. |
| P-3 analytics beyond own posts | A ranking includes a post xPST did not publish, and the row says so. |
| P-4 surface parity | The same job document is served by the CLI, the MCP tool and the HTTP route, byte-compared in a test. |
| P-5 unmetered generation | A generation completes with no network and no per-call accounting. |
| P-6 privacy | No token, media byte or post record leaves the machine except to the destination platform. |

## 7. Non-goals

- **A hosted tier.** The default path is local. A hosted tier is a separate
  product decision (D-9…D-13 in `docs/PROPOSAL-PRODUCT-RESET.md`), not part of
  this plan.
- **Matching the reference product's destination count for its own sake.** A
  destination lands when its provider crate can publish honestly.
- **A credit or billing system.** Generation is local and unmetered (P-5).
- **Copying the reference product's API schema.** The shapes below are xPST's
  own; where they resemble the reference product it is because both describe the
  same job, not because either was transcribed.
