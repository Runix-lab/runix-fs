# Runix FS Cloud Service — AWS Marketplace Deployment & Launch Runbook

This directory contains the production deployment templates and submission
runbook for the existing AWS Marketplace Staging SaaS product:

- **Seller Account**: configured via `RUNIX_MARKETPLACE_SELLER_ACCOUNT`
- **Product ID**: `prod-xw6kihs3wveu2` (override via `RUNIX_MARKETPLACE_PRODUCT_ID`)
- **Product Code**: `m9i25gk20n1l4tvuild27fwd` (override via `RUNIX_MARKETPLACE_PRODUCT_CODE`)
- **Pricing Model**: AWS Marketplace **SaaS Contract** (`managed_cluster`, `Types: ["Entitled"]`, `ConfigurableUpfrontPricingTerm`: `P1M` / `P12M` + Private Offers)
- **Fulfillment URL**: `https://fs.runixcloud.io/marketplace/register`

## 1. Least-Privilege IAM Policy (Marketplace Seller Account)

Never use root credentials for Marketplace API calls, metering, or listing
updates. Create a dedicated IAM role or user (e.g. `runixfs-marketplace-ops`)
with only the required Marketplace permissions:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Sid": "MarketplaceCatalogForRunixFS",
      "Effect": "Allow",
      "Action": [
        "aws-marketplace:DescribeEntity",
        "aws-marketplace:ListEntities",
        "aws-marketplace:ListChangeSets",
        "aws-marketplace:DescribeChangeSet",
        "aws-marketplace:StartChangeSet"
      ],
      "Resource": "*"
    },
    {
      "Sid": "MarketplaceMeteringAndAgreements",
      "Effect": "Allow",
      "Action": [
        "aws-marketplace:ResolveCustomer",
        "aws-marketplace:BatchMeterUsage",
        "aws-marketplace:GetEntitlements",
        "aws-marketplace:DescribeAgreement",
        "aws-marketplace:GetAgreementTerms"
      ],
      "Resource": "*"
    }
  ]
}
```

## 2. Pre-Launch Inspection & Two-Step ChangeSet Submission

All AWS Marketplace Catalog API operations run strictly in `us-east-1`.

```bash
export RUNIX_MARKETPLACE_SELLER_ACCOUNT="<12_DIGIT_SELLER_ACCOUNT_ID>"

# 1) Read-only inspect existing Staging product prod-xw6kihs3wveu2, existing DeliveryOptions/Dimensions/Targeting, and linked Offer ID
python3 scripts/runix/marketplace_submit.py --inspect

# 2) Build and review SaaS Contract ChangeSet JSON + Offer@1.0 pricing draft locally (no AWS mutation)
python3 scripts/runix/marketplace_submit.py \
  --build-changeset \
  --fulfillment-url https://fs.runixcloud.io/marketplace/register \
  --contract-price P1M=2500.00 \
  --contract-price P12M=24000.00 \
  --test-account <SEPARATE_TEST_BUYER_ACCOUNT_ID>

# 3) Submit SaaSProduct@1.0 metadata/AddDeliveryOptions/AddDimensions(Entitled)/targeting ChangeSet
#    (omit --contract-price here; --apply refuses to silently drop OfferPricingDraft;
#     if --inspect shows an existing delivery option or dimension, pass
#     --delivery-change-type UpdateDeliveryOptions --delivery-option-id do-...
#     and/or --dimension-change-type UpdateDimensions)
python3 scripts/runix/marketplace_submit.py \
  --apply \
  --fulfillment-url https://fs.runixcloud.io/marketplace/register \
  --test-account <SEPARATE_TEST_BUYER_ACCOUNT_ID> \
  --confirm-product-id prod-xw6kihs3wveu2 \
  --approved-by-owner
# WAIT for DescribeChangeSet(change_set_id) == SUCCEEDED before proceeding!

# 4) Preview & submit Offer@1.0 ConfigurableUpfrontPricingTerm (with AWS Constraints: Allowed)
#    on the linked Public Offer ID (explicit --contract-price is required; verifies Offer ProductId
#    and blocks overwriting Private Offers unless --allow-private-offer is passed)
python3 scripts/runix/marketplace_submit.py \
  --build-offer-changeset \
  --offer-id <OFFER_ID_FROM_INSPECT> \
  --contract-price P1M=2500.00 \
  --contract-price P12M=24000.00

python3 scripts/runix/marketplace_submit.py \
  --apply-offer \
  --product-id prod-xw6kihs3wveu2 \
  --offer-id <OFFER_ID_FROM_INSPECT> \
  --contract-price P1M=2500.00 \
  --contract-price P12M=24000.00 \
  --confirm-offer-id <OFFER_ID_FROM_INSPECT> \
  --approved-by-owner
# WAIT for DescribeChangeSet == SUCCEEDED, then re-run --inspect to verify live Offer terms!

# 5) Generate Draft -> Limited (ReleaseProduct) and Limited -> Public (UpdateVisibility) payloads:
python3 scripts/runix/marketplace_submit.py --build-visibility-changeset Limited
python3 scripts/runix/marketplace_submit.py --build-visibility-changeset Public
# IMPORTANT: In Limited visibility, NEVER test-purchase the $2,500 Public Offer (SaaS Contracts
# are prepaid and NOT self-cancellable). Instead create a $0.01/$1.00 Private Offer targeted to
# a separate test buyer AWS account, verify ResolveCustomer + GetEntitlements(managed_cluster),
# then promote Limited -> Public so buyers can search it in the AWS Marketplace catalog.
```

> **AWS Pricing Lock Warning**: AWS Marketplace permanently locks the pricing
> model once a listing transitions to `Limited`, and all-zero pricing converts
> the listing to `Free`. Always verify `DescribeChangeSet == SUCCEEDED`,
> `Types: ["Entitled"]`, `PricingModel: "Contract"`, `Constraints: Allowed`,
> and non-zero `P1M`/`P12M` USD contract rates on the live Offer before running
> `ReleaseProduct`.

## 3. Production Host Topologies & Secret Isolation Checklist

The Marketplace **control plane** (`control_plane_wsgi.py`) is intentionally
decoupled from the Rust **data plane** (`runixfs-master` / `runixfs-worker`) so
the fulfillment endpoint can run with near-zero fixed overhead while storage
clusters are provisioned on demand (or BYOC inside each customer's AWS account).

### Topology A (Recommended — Zero-Idle-Cost Shared Host with systemd + Nginx)

Suitable for co-hosting `fs.runixcloud.io` on an existing low-load Linux host
without dedicating an idle storage VM:

1. Install a Python 3.12 virtualenv in `/opt/runixfs-cp/.venv` with
   `scripts/runix/requirements-marketplace.txt` plus `gunicorn==23.0.0`, and
   preserve the repository relative layout under `/opt/runixfs-cp/`:
   - `/opt/runixfs-cp/scripts/runix/` (runtime modules + `static/`)
   - `/opt/runixfs-cp/images/marketplace/runix-logo-320.png`
2. Create `/etc/runixfs/controlplane/` (owned by `runixfs:runixfs`, mode `0700`)
   containing mode-`0600` `config.json` (from `controlplane.config.example.json`,
   keeping `"trusted_proxies": ["127.0.0.1/32", "::1/128"]`) and optional
   `controlplane.env` (AWS Marketplace IAM credentials when not using an EC2
   instance role). Create `/var/lib/runixfs-cp` (`0700`) for SQLite `marketplace.db`.
3. Install `deploy/marketplace/runixfs-controlplane.service` (`MemoryMax=512M`,
   `CPUQuota=50%`, `UMask=0077`, Gunicorn `--forwarded-allow-ips=` binding
   `127.0.0.1:8795` only).
4. Install `deploy/marketplace/nginx-fs-shared-host.conf` (never uses
   `default_server`, isolates `runixfs_cp_api`/`runixfs_cp_health` rate-limit
   zones, strips query strings from access logs via `runixfs_noquery`, clears
   spoofable forwarded headers, proxies `/marketplace/register`, `/account*`,
   `/api/*`, `/health/*` to `127.0.0.1:8795`, and redirects `GET /` via `302` to
   `https://runixcloud.io/fs` so no third-party marketing scripts share the
   control-plane origin or receive `__Host-runix-fs-*` cookies). Validate with
   `nginx -t` before reloading and verify `https://fs.runixcloud.io/health/live`
   returns `200` and `https://fs.runixcloud.io/` returns `302 -> https://runixcloud.io/fs`.

### Topology B (Dedicated Host with Docker Compose)

- **Prepare unprivileged proxy TLS directory** (UID `101`, since `proxy` runs
  `nginxinc/nginx-unprivileged` and cannot read root-only `/etc/letsencrypt`):
  configure a Certbot `--deploy-hook` that copies the active `fullchain.pem` and
  `privkey.pem` into `/etc/runixfs/proxy/tls/` (directory `101:101 0700`,
  `privkey.pem` `101:101 0600`, `fullchain.pem` `101:101 0644`), without
  exposing historical Certbot `archive/` keys to the container.
- **Control plane only (default)**:
  `docker compose -f deploy/marketplace/docker-compose.marketplace.yml up -d --build`
  Set `"trusted_proxies": ["127.0.0.1/32", "::1/128", "172.30.240.2/32"]` in
  `/etc/runixfs/controlplane/config.json` so `TrustedProxyMiddleware` accepts
  `X-Forwarded-Proto: https` strictly from loopback healthchecks and the pinned
  `proxy` container IP (`172.30.240.2`) on `runixfs_edge`, never from data-plane
  containers on the separate `internal: true` `runixfs_dataplane` network.
- **Control plane + local multi-tenant data plane**:
  `docker compose -f deploy/marketplace/docker-compose.marketplace.yml --profile dataplane up -d --build`

### Data-Plane & Metering Hardening Checklist

1. Create separate least-privilege host directories owned by `1000:1000` (mode `0700`):
   - `/etc/runixfs/master/`: `master.toml` (mode `0600`) + `tls/{ca.crt,server.crt,server.key,web.crt,web.key}`
   - `/etc/runixfs/worker/`: `worker.toml` (mode `0600`, contains ONLY `worker_token`, NEVER `admin_token`) + `tls/{ca.crt,worker.crt,worker.key}`
   - `/etc/runixfs/controlplane/`: `config.json` (`0600`), `controlplane.env` (`0600`) + `ca.crt`
2. Ensure Master TLS certificate SANs include `master.fs.runixcloud.io`,
   `runixfs-master`, and `127.0.0.1` (for healthchecks and SNI verification).
   Public fulfillment TLS (`fs.runixcloud.io`) is terminated by `proxy`/Nginx with
   ACME/Let's Encrypt.
3. Expose tenant RPC ports (`8995` Master RPC, `8997` Worker RPC) ONLY through
   dedicated TLS-protected private VPC/NLB ingress with `auth_enabled = true`
   and `tls_enabled = true`. Keep Master Web Admin (`9001`), Worker Web (`9002`),
   and Raft (`8996`) strictly internal to the private network.
4. Store the control-plane SQLite database (`/var/lib/runixfs-cp/marketplace.db`)
   on a dedicated encrypted local EBS volume (mode `0600`, never NFS/EFS).
5. Configure an AWS EventBridge rule in `us-east-1` matching
   `source: ["aws.agreement-marketplace"]` routed to a private SQS queue with
   DLQ, feeding `marketplace_lifecycle.py` and `marketplace_runixfs_driver.py`
   `reconcile_revocations()`.
6. In `config.json`, set `"pricing_model": "contract"` and
   `"contract_dimension": "managed_cluster"` so `control_plane_wsgi.py`
   instantiates `ContractGateway` and enforces live
   `marketplace-entitlement:GetEntitlements` (`ContractGateway.contract_entitlement()`)
   during `POST /marketplace/register` (both API and browser flows), persists
   `(dimension, quantity, verified_at, expires_at)` in `contract_entitlements`,
   and enforces non-expired entitlement validity during `POST /api/marketplace/bind`,
   `POST /account/bind`, and `GET /api/fs/purchases` (omitting `entitled_quantity`
   once stopped or expired). Do NOT enable the PAYG `MeteringOutbox` timer on a
   pure Contract listing unless an `ExternallyMetered` overage dimension is
   added later.

## 4. Backup, Restore & Rollback

- **Metadata backup**: Snapshot EBS volume after `CreateLeaderSnapshot` (or
  SQLite `.backup` API for `marketplace.db`; never `cp` live WAL files).
- **Emergency rollback**: Keep previous container image digest pinned; switch
  `RUNIXFS_IMAGE` tag and restart `runixfs-master` / `runixfs-worker`. Tenant
  policies and SHA-256 token hashes replicate through Raft and persist in
  RocksDB `CF_COMMON` (`PREFIX_TENANT`), reconciling automatically on restart.
- **Cancellation behavior**: `reconcile_revocations()` calls fenced
  `POST /api/admin/tenants/:tenant_id/suspend`, immediately blocking Master RPCs
  and Worker data-plane operations without deleting customer files, preserving
  data for export during the disclosed retention window.
