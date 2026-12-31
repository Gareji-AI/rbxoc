# Open Cloud coverage

What `rbxoc` covers, what it deliberately does not, and how that was decided.

Original coverage survey: 2026-10-12. Source: `create.roblox.com/docs/cloud/openapi.json`
(3,105,191 bytes, 648 paths), read directly rather than through the docs pages.

## How to re-check

```bash
node scripts/check-coverage.mjs
```

The checker parses `src/catalog.rs` and the release binary, then asserts:

- catalog IDs are unique
- every implemented entry has a path and a summary
- HTTP paths start with `/` (local operations may name a file)
- every unimplemented entry states why
- no cookie-only endpoint is implemented
- the binary reports the same entry count as the source
- actual CLI endpoint commands map to implemented catalog entries, and vice versa
- mutation classifications and `api mutating` cover every implemented mutation

The command mapping is discovered recursively from CLI help. Local composite
`assets` commands reuse the asset endpoints; catalog discovery and the local
analytics metric list are excluded. Rust regression tests independently walk
the clap command tree and prove that same-count substitutions cannot hide a
missing command/endpoint mapping.

### Authentication and permission contract (2026-10-23)

`tests/fixtures/openapi-auth-contract.json` preserves security and scope excerpts
from the official document, with its source URL, date and SHA-256. It covers all
`catalog::ENDPOINTS` entries (`analytics.dimensions` now included), so the count
floats with the catalog instead of being restated here.
`cargo test catalog_contract_tests` compares auth, method, route and the union of
OAuth security scopes / `x-roblox-scopes`, and proves credential/scope drift is
detected. The same suite fails when an implemented catalog route disappears from
this snapshot. Refresh the fixture from the official operation, not from catalog
data.

API-key-only families: thumbnails, asset permissions, standard and ordered
DataStores, place publish/history. Both API keys and OAuth are documented for
analytics, server list/logs, cross-server messaging, asset APIs, configs, events,
badges and monetization. Cookie credentials remain excluded; empty anonymous
security alternatives do not add an anonymous execution path to this CLI.

These alternatives are enforced at dispatch. A resolved credential family the
target endpoint does not document fails locally with `auth_kind_unsupported`
before a request is built, and 401/403 hints describe the family that was
actually sent.

Standard DataStore permissions use `universe-datastores.objects:read`, `:update`,
`:delete` and `:list` per operation. Ordered DataStores use
`universe.ordered-data-store.scope.entry:read|write`. These names also drive
API-key hints. An empty documented permission set is not replaced with an
invented scope. Contract support is distinct from live verification and enrollment.

`datastore set` and `datastore delete` also read the entry first, so an API key
that can update or delete but not read fails with `datastore_read_forbidden`
rather than sending a blind write. The read is what makes the profile
session-lock pre-flight and the delete `If-Match` etag guard possible.

## Current state

64 catalog entries, 61 implemented.

| Domain | Implemented | Notes |
| --- | --- | --- |
| `asset` | 9 | create/update/get/versions/rollback/archive/operation + the local ID registry + explicit offline Image ID fallback |
| `config` | 7 | remote config and feature flags, draft/publish |
| `analytics` | 8 | metrics query, dimension values, async operation results, and alert configurations |
| `event` | 5 | virtual events v3 |
| `ordered-datastore` | 5 | leaderboards |
| `datastore` | 4 | standard DataStores |
| `thumbnail` | 4 | experimental API |
| `place` | 4 | publish, get, version history, metadata update |
| `server` | 4 | list, logs, restart, read-only restart forecast |
| `gamepass` | 3 | list/create/update |
| `badge` | 2 | create/update |
| `auth` | 1 | credential probe |
| `devproduct` | 2 | list/create |
| `universe` | 1 | metadata read |
| `messaging` | 1 | cross-server publish |
| `permissions` | 1 | asset permission grants |

## Where rbxoc adds coverage over rbxcloud

`rbxcloud` (139 stars) last shipped 2025-03-23. Everything below landed after
that, so it is not covered there.

| Area | rbxcloud | rbxoc |
| --- | --- | --- |
| Thumbnail replacement | no | yes |
| Game server logs | no | yes |
| Analytics queries | no | yes |
| Analytics dimension values | no | yes |
| Analytics alerts | no | yes |
| Place version history | no | yes |
| Remote config | no | yes |
| Ordered DataStores | no | yes |
| Virtual events | no | yes |
| Asset permissions | no | yes |
| Badges | no | yes |
| Game Pass / Developer Product | no | yes |
| Asset ID codegen | no | yes |
| Place publishing | yes | yes |
| Asset upload | yes | yes |
| DataStore v2 | yes | yes |

## Rollback wire contract

`asset rollback` sends the documented `RollbackAssetVersionRequest` as
`Content-Type: application/json`. The current OpenAPI document declares only
`application/json` for this operation, and its code sample posts the same
object; an earlier document declared `multipart/form-data`, which rbxoc no
longer sends. `assetVersion` is the complete
`assets/{assetId}/versions/{versionNumber}` resource, built from the route asset
ID so the body cannot name a different asset. The command parses the documented
AssetVersion response, not an asynchronous Operation, and the POST stays
send-once. Offline wire tests cover the JSON body and send-once failures; they
are not live provider verification.

## Numeric bounds

Documented numeric bounds on caller-supplied values are checked before any
request is built, so an out-of-range value sends nothing. Valid values reach
the wire unchanged (no conversion, no clamping).

| Input | Official bound | Local check |
| --- | --- | --- |
| `analytics metrics` / `analytics dimensions` `limit` | `int32`, `minimum: 1`, `maximum: 2147483647`, nullable | Present non-null value must be an integer in range; otherwise `invalid_query` |
| `place update --server-size` | `Place.serverSize` `int32` | 1 to 2147483647; otherwise `invalid_value` |
| `asset versions --max-page-size` | `maxPageSize` 1–50 inclusive | Otherwise `invalid_page_size` |
| `server list` / `server logs --limit` | `MaxPageSize` 0–100 / 1–100 | 1–100, or 0 / `--full` to follow pages; otherwise `invalid_limit` |
| `place history --limit`, `event list --page-size`, `datastore list --max-page-size`, `ordered-datastore list --page-size` | `int32` | 0 to 2147483647 (argument parser, `usage_error`) |
| `server restart --delay-minutes` | `bleedOffDurationMinutes` 1–60 | 1 to 60 (argument parser, `usage_error`) |
| `server restart --place-id` | `placeIds` items `int64` | 1 to 9223372036854775807 (argument parser, `usage_error`) |
| `gamepass create/update --price`, `devproduct create --price`, `badge create --expected-cost` | `int64` | 0 to 9223372036854775807 (argument parser, `usage_error`) |
| `ordered-datastore set --value`, `ordered-datastore increment --amount` | `int64` | The argument type is `i64`, so every accepted value is in range |
| `asset update --asset-id` | `{assetId}` route parameter `int64` | 1 to 9223372036854775807; otherwise `invalid_asset_id` |

Deliberately unbounded locally: route identifiers other than `asset update
--asset-id` (`--universe-id`, `--place-id`, `--game-pass-id`, `--asset-id` on
read commands, ...) are `int64` in the official routes but accepted as any
`u64` and placed in the path as typed. A value above 9223372036854775807 reaches
the provider, which rejects it; no ID is invented or clamped. Creator IDs are
decimal strings (`AssetsUploadApi.Creator`), so they have no numeric bound.

## Deliberately out of scope

| Area | Why |
| --- | --- |
| Everything under `roblox-legacy-cookie` auth | Browser-session cookies do not suit automation, and the credential cannot be minted per task. |
| `/v2/games/{universeId}/media` | Cookie-only, so the same reason. |
| Mesh upload (`model/x-file-mesh-data`) | Publisher's API only accepts content downloaded from the asset delivery API. Studio's Importer is the real route. |
| 3D importer settings | Open Cloud does not expose them. This is a provider limit, not a CLI gap. |

Unimplemented entries stay visible in the catalog with `implemented: false`
and a reason, so an agent does not spend attempts on a command that does not
exist.

## Considered and deferred

| Area | Paths | Why deferred |
| --- | --- | --- |
| Ads management | 8 | Only relevant to teams buying ads. |
| Matchmaking | 15 | Narrows to games using custom matchmaking. |
| Creator Store / toolbox | 4 | Browse-shaped, and the useful parts need a cookie. |
| Localization tables | 42 | Large legacy family; no current demand. |
| `legacy-develop` / `legacy-publish` | 11 | Superseded by the v2 families already covered. |

## A note on GitHub search

Searching GitHub for a Roblox Open Cloud CLI surfaces several repositories
titled "Best ... 2026" with around 70 stars. Five of them share an identical
creation date (2026-09-22), an identical last-push date, zero forks, and the
same star count, with templated descriptions. They are SEO artifacts rather
than maintained projects.

The only substantial prior work is `Sleitnick/rbxcloud`. Judge an option by
commit history and forks, not stars alone.
