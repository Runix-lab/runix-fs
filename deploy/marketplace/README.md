# Runix FS Cloud Service — AWS Marketplace Deployment & Launch Runbook

This directory contains the production deployment templates and submission
runbook for the existing AWS Marketplace Staging SaaS product:

- **Seller Account**: `712565469991` (Runix AI Inc, United States)
- **Product ID**: `prod-xw6kihs3wveu2`
- **Product Code**: `m9i25gk20n1l4tvuild27fwd`
- **Pricing Model**: AWS Marketplace SaaS Subscription (`storage_gib_hour`)
- **Fulfillment URL**: `https://fs.runixcloud.io/marketplace/register`

## 1. Least-Privilege IAM Policy (Account `712565469991`)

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

## 2. Pre-Launch Inspection & ChangeSet Submission

```bash
# 1) Read-only inspect existing Staging product prod-xw6kihs3wveu2
python3 scripts/runix/marketplace_submit.py --inspect

# 2) Build and review ChangeSet JSON locally (no AWS mutation)
python3 scripts/runix/marketplace_submit.py \
  --build-changeset \
  --fulfillment-url https://fs.runixcloud.io/marketplace/register \
  --price-per-gib-hour <APPROVED_USD_RATE> \
  --test-account <TEST_BUYER_ACCOUNT_ID>

# 3) Submit only after owner approves rate, test buyer allowlist, and KYC/bank status
python3 scripts/runix/marketplace_submit.py \
  --apply \
  --fulfillment-url https://fs.runixcloud.io/marketplace/register \
  --price-per-gib-hour <APPROVED_USD_RATE> \
  --test-account <TEST_BUYER_ACCOUNT_ID> \
  --confirm-product-id prod-xw6kihs3wveu2 \
  --approved-by-owner
```

> **AWS Pricing Lock Warning**: AWS Marketplace permanently locks the pricing
> model once a listing transitions to `Limited`, and all-zero pricing converts
> the listing to `Free`. Always verify the approved non-zero rate and test buyer
> account before applying Limited visibility.

## 3. Production Host Hardening Checklist

1. Generate TLS certificates for `master.fs.runixcloud.io` (internal CA) and
   `fs.runixcloud.io` (public ACME/Let's Encrypt).
2. Populate `/etc/runixfs/runix-enterprise.toml` (mode `0600`) from
   `etc/runix-enterprise.toml` with unique 256-bit random `admin_token` and
   `worker_token`.
3. Keep `master.web_port` (`9001`) private to the internal VPC/Docker network;
   never expose `:9001` directly to the public internet.
4. Store the control-plane SQLite database (`/var/lib/runixfs-cp/marketplace.db`)
   on a dedicated encrypted local EBS volume (mode `0600`, never NFS/EFS).
5. Configure an AWS EventBridge rule in `us-east-1` matching
   `source: ["aws.agreement-marketplace"]` routed to a private SQS queue with
   DLQ, feeding `marketplace_lifecycle.py` and `marketplace_runixfs_driver.py`
   `reconcile_revocations()`.
6. Schedule an hourly metering timer calling `sample_and_meter()` and
   `MeteringOutbox.send_batch()` (`BatchMeterUsage`).

## 4. Backup, Restore & Rollback

- **Metadata backup**: Snapshot EBS volume after `CreateLeaderSnapshot` (or
  SQLite `.backup` API for `marketplace.db`; never `cp` live WAL files).
- **Emergency rollback**: Keep previous container image digest pinned; switch
  `RUNIXFS_IMAGE` tag and restart `runixfs-master` / `runixfs-worker`. Tenant
  policies and tokens persist in RocksDB `CF_COMMON` (`PREFIX_TENANT`) and
  reconcile automatically on restart.
- **Cancellation behavior**: `reconcile_revocations()` calls
  `POST /api/admin/tenants/:tenant_id/suspend`, immediately blocking both new
  and already-open tenant RPC connections without deleting customer files,
  preserving data for export during the disclosed retention window.
