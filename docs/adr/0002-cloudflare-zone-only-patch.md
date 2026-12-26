# ADR-0002: Cloudflare `zone`-Only Lookup and Minimal `PATCH` Payload

- Status: Accepted
- Date: 2026-12-26
- Deciders: Project maintainer

## Context and Problem Statement

Initial planning (issues `#1` and `#2`) proposed optional `zone_id` (to skip `GET /zones?name=<zone>`) and `proxied: Option<bool>` (to overwrite proxy state on every update). The implementation landed in `364bfa5` / `cb81ff7` instead used `zone` (defaulting to `domain`) and sent `PATCH {"content": "<ip>"}` only.

## Decision Outcome

Chosen option: **Keep the leaner `zone`-only lookup and minimal `PATCH {"content": "<ip>"}` design** (omitting `zone_id` and `proxied` as YAGNI).

- `CloudflareUpdater` resolves `zone_id` via `GET /zones?name=<zone>` and enforces strict `result.len() == 1` for both zone and `A` record lookups.
- When the remote record's `content` already equals the discovered IP, `PATCH` is skipped.
- When updating, only `{"content": "<ip>"}` is sent, leaving `proxied` and `ttl` authoritative in Cloudflare.

## Consequences

- Positive:
  - Simpler human-readable configuration (no opaque hex `zone_id` required; apex records can omit `zone`).
  - Eliminates configuration drift with Cloudflare's UI and prevents accidentally enabling proxy mode on non-HTTP records (e.g., SSH/WireGuard).
  - Avoids extra validation matrices and unused NixOS module options.
- Negative:
  - Costs one extra `GET /zones` request when an actual IP change or `--check` runs.
  - Requires the Cloudflare API token to include `Zone:Read` permission in addition to `DNS:Edit`.

## Alternatives Considered

- **Restore `zone_id` and `proxied: Option<bool>`**: Deferred until a concrete need arises (e.g., tokens strictly scoped without `Zone:Read`, or declarative NixOS management of orange-cloud state).

## Related Decisions

- [ADR-0003](0003-lazy-credentials-and-ex-tempfail.md)
