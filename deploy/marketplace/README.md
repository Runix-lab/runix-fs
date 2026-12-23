# Runix FS Cloud Service — AWS Marketplace Deployment & Launch Runbook

This directory contains the production deployment templates and submission
runbook for the existing AWS Marketplace Staging SaaS product:

- **Seller Account**: configured via `RUNIX_MARKETPLACE_SELLER_ACCOUNT`
- **Product ID**: `prod-xw6kihs3wveu2` (override via `RUNIX_MARKETPLACE_PRODUCT_ID`)
- **Product Code**: `m9i25gk20n1l4tvuild27fwd` (override via `RUNIX_MARKETPLACE_PRODUCT_CODE`)
- **Pricing Model**: AWS Marketplace SaaS Subscription (`storage_gib_hour`)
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

# 1) Read-only inspect existing Staging product prod-xw6kihs3wveu2
python3 scripts/runix/marketplace_submit.py --inspect

# 2) Build and review ChangeSet JSON + Offer pricing draft locally (no AWS mutation)
python3 scripts/runix/marketplace_submit.py \
  --build-changeset \
  --fulfillment-url https://fs.runixcloud.io/marketplace/register \
  --price-per-gib-hour <APPROVED_USD_RATE> \
  --test-account <TEST_BUYER_ACCOUNT_ID>

# 3) Submit SaaSProduct@1.0 metadata/delivery/dimension/targeting ChangeSet
#    (omit --price-per-gib-hour here; --apply refuses to silently drop OfferPricingDraft)
python3 scripts/runix/marketplace_submit.py \
  --apply \
  --fulfillment-url https://fs.runixcloud.io/marketplace/register \
  --test-account <TEST_BUYER_ACCOUNT_ID> \
  --confirm-product-id prod-xw6kihs3wveu2 \
  --approved-by-owner

# 4) Configure the approved non-zero USD rate on the linked Offer entity in
#    AWS Marketplace Management Portal / Offer API before moving to Limited.
```

> **AWS Pricing Lock Warning**: AWS Marketplace permanently locks the pricing
> model once a listing transitions to `Limited`, and all-zero pricing converts
> the listing to `Free`. Always verify the approved non-zero rate and test buyer
> account before applying Limited visibility.

## 3. Production Host & Secret Isolation Checklist

1. Create separate least-privilege host directories owned by `1000:1000` (mode `0700`):
   - `/etc/runixfs/master/`: `master.toml` (mode `0600`) + `tls/{ca.crt,server.crt,server.key,web.crt,web.key}`
   - `/etc/runixfs/worker/`: `worker.toml` (mode `0600`, contains ONLY `worker_token`, NEVER `admin_token`) + `tls/{ca.crt,worker.crt,worker.key}`
   - `/etc/runixfs/controlplane/`: `controlplane.env` (mode `0600`) + `ca.crt`
2. Ensure Master TLS certificate SANs include `master.fs.runixcloud.io`,
   `runixfs-master`, and `127.0.0.1` (for healthchecks and SNI verification).
   Public fulfillment TLS (`fs.runixcloud.io`) is terminated by `proxy` with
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
6. Schedule an hourly metering timer calling `sample_and_meter()` and
   `MeteringOutbox.send_batch()` (`BatchMeterUsage`), and monitor
   `metering_manual_reconciliation` for any outage gaps or expired windows.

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
