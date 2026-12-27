# Runix FS Website & Documentation Alignment Draft (Closing 2026-11-02 Readiness Review)

> **Status**: Staged draft in repository ONLY. Do **NOT** deploy to live
> `https://runixcloud.io` or `https://fs.runixcloud.io` until AWS Marketplace
> product `prod-xw6kihs3wveu2` reaches verified `Limited` / `Public` visibility
> and owner approves the final published rate and EULA/retention window.

This document closes every P1 and P2 public-material finding identified in
`specs/marketplace-readiness-review-2026-11-02.md`.

---

## Finding 1 & 2 (P1) — `https://runixcloud.io/fs` & `https://runixcloud.io/plans`

### Replacement Overview & Commercial Boundary Copy
- **Delivery model**: Runix FS Cloud Service is a managed multi-tenant
  distributed file system and S3-backed cache operated by Runix AI Inc, built on
  the Apache-2.0 Curvine engine (`Runix-lab/runix-fs`).
- **Two purchasing channels**:
  1. **AWS Marketplace SaaS Subscription** (`prod-xw6kihs3wveu2`, metered hourly
     in `storage_gib_hour` — exact USD rate inserted at Limited/Public launch):
     self-service subscription via AWS Marketplace with automated organization
     binding at `https://fs.runixcloud.io/marketplace/register`, isolated
     tenant namespace (`/tenants/<tenant_id>`), enforced hard storage/inode
     quotas, and hourly AWS Marketplace billing.
  2. **Enterprise / Self-Hosted & Dedicated Clusters** (`sales@runixcloud.io`):
     optional engineer-assisted deployment in the customer's AWS account or
     dedicated cluster contract with custom invoicing.
- **Infrastructure cost responsibility**:
  - **AWS Marketplace SaaS Subscription**: Runix FS service fees are billed
    through your AWS account via AWS Marketplace (`storage_gib_hour`). Any
    external S3 buckets, EC2 compute clients, NAT/cross-AZ data transfer, or
    PrivateLink endpoints inside the customer's own AWS account remain billed
    directly by AWS to the customer.
  - **Self-Hosted Open Source (Apache-2.0)**: Free to build and run from
    `https://github.com/Runix-lab/runix-fs`; customer pays AWS directly for all
    underlying compute, disk, and S3 infrastructure.

### Replacement FAQ Structured Data (`application/ld+json` on `/fs`)
```json
{
  "@context": "https://schema.org",
  "@type": "FAQPage",
  "mainEntity": [
    {
      "@type": "Question",
      "name": "How can I subscribe to Runix FS Cloud Service?",
      "acceptedAnswer": {
        "@type": "Answer",
        "text": "Subscribe through AWS Marketplace (Runix FS Cloud Service) for usage-based SaaS billing in GiB-hours, or contact sales@runixcloud.io for dedicated clusters and enterprise contracts."
      }
    },
    {
      "@type": "Question",
      "name": "How is tenant data isolated?",
      "acceptedAnswer": {
        "@type": "Answer",
        "text": "Every subscription provisions a dedicated namespace root (/tenants/<tenant_id>) enforced by constant-time token authentication, optional TLS/mTLS transport encryption, redacted mount-table RPCs, and hard byte/inode quotas."
      }
    },
    {
      "@type": "Question",
      "name": "What happens to my data if I cancel my AWS Marketplace subscription?",
      "acceptedAnswer": {
        "@type": "Answer",
        "text": "Upon cancellation, tenant API/RPC access is suspended immediately and new metered charge accumulation halts. Customer data is NOT immediately deleted; contact support within the disclosed retention window to request data export."
      }
    }
  ]
}
```

---

## Finding 3 (P2) — Post-Purchase Commercial Buyer Quick Start (`https://runixcloud.io/docs/fs`)

Add a dedicated **"AWS Marketplace Buyer Quick Start"** section ahead of the
open-source source-build guide:

1. **Subscribe on AWS Marketplace**: Accept the Runix FS Cloud Service offer in
   your AWS account and click **Set up your account**, which redirects via HTTP
   POST to `https://fs.runixcloud.io/marketplace/register`.
2. **Authenticate & Bind Organization**: Sign in to your Runix account and bind
   the registration claim to your Runix organization (`POST /api/marketplace/bind`).
   Duplicate registrations are idempotent and never create duplicate clusters or
   double charges.
3. **Receive Tenant Credentials**: Once AWS confirms the active agreement,
   Runix provisions your isolated tenant namespace (`/tenants/<tenant_id>`) with
   hard storage and inode quotas and delivers your scoped access token once.
   Store the token in a `0600` config file or secret manager.
4. **Configure Client & Run End-to-End Checksum Verification**:
   ```toml
   [client]
   master_addrs = [{ hostname = "master.fs.runixcloud.io", port = 8995 }]

   [security]
   client_auth_token = "<YOUR_SCOPED_TENANT_TOKEN>"
   client_tls_ca_path = "/etc/runixfs/ca.crt"
   client_tls_server_name = "master.fs.runixcloud.io"
   ```
   ```bash
   curvine-cli --conf /etc/runixfs/client.toml fs mkdir /tenants/<tenant_id>/smoke
   dd if=/dev/urandom of=/tmp/check.bin bs=1M count=4
   sha256sum /tmp/check.bin
   curvine-cli --conf /etc/runixfs/client.toml fs put /tmp/check.bin /tenants/<tenant_id>/smoke/check.bin
   curvine-cli --conf /etc/runixfs/client.toml fs get /tenants/<tenant_id>/smoke/check.bin /tmp/check.out
   sha256sum /tmp/check.out
   curvine-cli --conf /etc/runixfs/client.toml fs rm /tenants/<tenant_id>/smoke/check.bin
   ```
5. **Quotas, Metering & Operations**:
   - View your tenant capacity and current usage via `curvine-cli fs df` (scoped
     strictly to your tenant's hard byte/inode quota).
   - Metered usage is reconciled directly from authoritative Master metadata and
     reported hourly to AWS Marketplace (`storage_gib_hour`).
   - Deleting files inside a tenant namespace skips global trash and reclaims
     storage/inode quota immediately.

---

## Finding 4 (P2) — AWS Marketplace Cancellation & Refund Addendum (`/cancellation` & `/refund`)

Add an explicit **"AWS Marketplace Subscriptions"** section to both pages:
- **How to cancel**: Cancel directly in the AWS Marketplace Console under
  *Manage Subscriptions* (email cancellation is not required for AWS Marketplace
  subscriptions).
- **Effective stop time**: When AWS delivers the cancellation/deprovision event,
  Runix FS immediately suspends tenant RPC/Web access and halts new metered
  usage accumulation. Final reconciled usage accrued prior to the cancellation
  cutoff is submitted within AWS Marketplace's final metering window.
- **Data retention & export**: Cancelling an AWS Marketplace subscription
  revokes access without immediately deleting tenant data. Customers retain an
  export window (recommended: **14 days** — confirm final period with owner) by
  contacting `sales@runixcloud.io` before permanent purge.
- **Refunds**: AWS Marketplace usage charges are billed and collected by AWS.
  Refund requests for AWS Marketplace invoices are handled through AWS
  Marketplace Seller Support in accordance with AWS Marketplace refund rules.
  AWS infrastructure charges incurred in the buyer's own AWS account (EC2, S3,
  network transfer) are governed solely by AWS's customer agreement.

---

## Finding 5 (P2) — `README.md` Open-Source vs Commercial Service Boundary

Once `prod-xw6kihs3wveu2` is live and verified, update `README.md` to clearly
state:
- Engine base commit (currently synced to upstream `CurvineIO/curvine` `5cac16ca`)
  plus Runix enterprise security additions (RPC/Web constant-time token auth,
  optional rustls TLS/mTLS, mount-table RPC secret redaction, multi-tenant
  namespace isolation, and hard byte/inode quotas).
- Exact separation between the Apache-2.0 open-source engine in this repository
  and the managed AWS Marketplace SaaS control plane operated by Runix AI Inc.
- Versioned release tags & container images once published.
