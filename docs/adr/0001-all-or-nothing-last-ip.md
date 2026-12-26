# ADR-0001: All-or-Nothing `last_ip` Update Semantics

- Status: Accepted
- Date: 2026-10-27
- Deciders: Project maintainer

## Context and Problem Statement

When a host's public IPv4 address changes, `ddns-monitor` fans out the new IP to multiple configured DDNS subscribers. If 1 of N subscribers fails (e.g., transient provider outage), the monitor must decide whether to advance `last_ip` globally, track per-subscriber state, or keep `last_ip` unchanged.

## Decision Outcome

Chosen option: **All-or-nothing `last_ip` advancement** (implemented in `IpMonitorService`, `src/service.rs`).

`last_ip` advances only when every configured subscriber succeeds. On `PartialFailure` or `AllFailed`, `last_ip` remains at the previous value and the binary exits `1`, so the next scheduled run retries the update round.

## Consequences

- Positive:
  - Simple, single-field `MonitorState` (`last_ip`, `last_provider_index`) with no per-subscriber state drift or reconciliation bugs.
  - Guarantees no subscriber is silently left pointing at a stale IP after a transient failure.
- Negative:
  - On partial failure, subscribers that already succeeded receive a harmless duplicate update on the next cycle (Cloudflare skips `PATCH` when remote `content` already matches; Dynu returns `nochg`).

## Alternatives Considered

- **Per-subscriber `last_ip` map**: More accurate retry targeting, but increases schema/migration complexity and failure-state surface area. Deferred as a future enhancement only if duplicate updates become a real issue.
- **Advance `last_ip` if at least one subscriber succeeds**: Rejected because failed subscribers would silently stay stale until the next WAN IP change.

## Related Decisions

- [ADR-0003](0003-lazy-credentials-and-ex-tempfail.md)
