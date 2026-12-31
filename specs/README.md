# Runix FS specifications

Status: migration baseline, 2026-10-21 (America/Los_Angeles).

Runix FS is the Runix Lab derivative of Curvine. Read these contracts before
changing code. Design describes planned work unless a section explicitly gives
implementation and verification evidence.

| Contract | Purpose |
| --- | --- |
| [Migration](migration.md) | Repository, branding, licensing, CI and ownership |
| [Architecture](architecture.md) | Source map and verified implementation boundaries |
| [Commercial service](commercial-service.md) | AWS delivery, identity, entitlement and metering design |
| [Marketplace listing](marketplace-listing.md) | Seller evidence, draft identity, publication gates and outstanding commercial decisions |
| [Initial commercial draft](marketplace-launch-commercial-draft.md) | Delegated reference-based pricing, exact units, cost gap and proposed policies |
| [Metering and storage ledger](marketplace-metering.md) | Exact byte-time conversion, durable sealed-record dispatch, leases, SDK responses and verification limits |
| [Registration binding](marketplace-registration.md) | SDK resolution, private pending claims, durable organization authorization and unimplemented SSO/HTTP boundaries |
| [Access-token verification](control-plane-auth.md) | Actual RSA access-token verification and the remaining identity-provider/browser-login setup |
| [OIDC login foundation](control-plane-oidc.md) | Durable code/PKCE correlation, separate ID-token verification and real disposable-provider protocol evidence; production SSO remains unconfigured |
| [Browser account](control-plane-browser.md) | Local OIDC/session UI, CSRF, personal organizations and pending-purchase handoff; no production deployment |
| [Control-plane HTTP](control-plane-http.md) | Real local API routes, signed identities, registration handoff and tested readiness limits |
| [Negative lifecycle events](marketplace-lifecycle.md) | Durable stop guards, held final usage, event replay and live-transport limitations |
| [Agreement evidence](marketplace-agreement.md) | Read-only seller agreement identity/status checks and unresolved positive license verification |
| [PAYG license check](marketplace-payg-license.md) | Trusted update-event records, monotone stops and fresh internal agreement checks; no deployed activation |
| [Event queue worker](marketplace-event-worker.md) | SDK polling, pinned deployment-profile checks, durable acknowledgement and archive replay handling; not deployed |
| [Provisioning work journal](marketplace-provisioning.md) | Durable internal slot reservations and short epoch-fenced work leases; no resource grant or provider driver |
| [Gateway research](marketplace-gateway-research.md) | Verified AI/API gateway listings and future product packaging, separate from FS launch |
| [Engine artifact](engine-artifact.md) | Source-pinned offline image build, non-root isolated runtime gate and actual artifact receipts; not a production release |
| [Local engine smoke](marketplace-local-smoke.md) | Write/read, historical crash failure, WAL fix, local S3-compatible write-through and recovery evidence |
| [Offline backup restore](marketplace-backup-smoke.md) | Actual stopped-state and object export restored into a fresh local boundary; production backup remains unimplemented |
| [Website](website-integration.md) | Public website and future authenticated console integration |
| [Roadmap](roadmap.md) | Dependency order and acceptance gates for subsequent development |
| [Verification](verification.md) | Actual migration tests, CI results and publication boundaries |

Every backend API change must include unit tests for success, validation,
authorization, failure and applicable replay/concurrency behavior. Every change
must be committed. Runtime evidence must be reported separately from source
inspection. Upstream crate, binary, protocol and config names remain compatible
until a separately specified migration is tested.
- [Marketplace customer readiness review (2026-11-02)](marketplace-readiness-review-2026-11-02.md)
