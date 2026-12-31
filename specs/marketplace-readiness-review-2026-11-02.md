# Runix FS customer-readiness review

Review date: 2026-11-02 (America/Los_Angeles).

Decision: **customer-readiness acceptance remains incomplete**. Public customer
materials require alignment with the deployed offering before a broad launch.
This is not a finding that the owner's deployed service or AWS listing does
not exist. The owner reports deployment is complete; its AWS configuration and
purchase-to-service flow were not accessible in this session.

## Scope and method

- Read-only live HTTP GETs of the canonical product page, FS mirror, quick
  start, pricing, refund and cancellation pages. Canonical pages returned 200.
- Independent reviewer retrieved the canonical pages separately and confirmed
  the customer-facing statements below.
- GitHub API inspection of the current public fork README, recent commits and
  releases. Remote head was fbe0557c2f57a694bcd03af207a380e49a1c33fb.
- The public AWS search page loaded a JavaScript shell without product links;
  this does not establish whether the product is listed or publicly visible.
- No authenticated AWS browser-control tools were exposed. No local AWS CLI,
  shared config/credential profiles or AWS authentication environment variables
  were available. No browser cookies or credentials were extracted.
- No subscription, resource creation, billing change, cancellation, file write
  against customer storage, deployment or production configuration change.

## Confirmed public-material findings

### P1: Purchase guidance still says Marketplace purchasing is unavailable

Evidence: https://runixcloud.io/fs, including FAQ structured data, states that
Marketplace is not yet available and the listing is in preparation. The main
actions request early access by email. The FS mirror carries the same position.

Impact: a customer visiting the official site after receiving a Marketplace
offer is explicitly told that purchasing there is unavailable.

Action: after verifying the actual listing visibility and offer, update both
human-readable FAQ and structured data, add the appropriate product/offer link,
and synchronize the FS mirror. A limited/private offer needs wording that
accurately reflects its availability rather than an unqualified public claim.

### P1: Commercial descriptions have not been aligned with the reported launch

Evidence: https://runixcloud.io/fs describes early access, per-deployment quotes
and engineer-assisted deployment in the customer's cloud account.
https://runixcloud.io/plans describes sales-assisted purchasing, direct USD
payment/invoices and card payment links. Neither retrieved page links an FS
Marketplace offer or explains its rates.

Impact: customers cannot tell whether the commercial product is customer-hosted
software, a managed service, or an assisted deployment; nor which party pays
for EC2/EBS/S3, network and software/service fees.

Action: reconcile these pages with the actual delivery model, offer dimensions,
rates and infrastructure cost responsibility. Assisted onboarding and direct
sales can coexist with Marketplace, but both channels must be explained.

### P2: Quick start does not document the post-purchase journey

Evidence: https://runixcloud.io/docs/fs describes source builds or upstream
evaluation packages, localhost startup, S3 credentials, FUSE and a CSI
StorageClass. It distinguishes upstream artifacts correctly, but does not
describe Marketplace registration/account binding, service activation,
customer-specific endpoints, credential delivery, billing or cancellation.

Impact: the retrieved guide is an engine evaluation guide, not sufficient
instructions for a new Marketplace buyer. This is a documentation gap, not
proof that a separate fulfillment portal is absent.

Action: add a commercial buyer guide that starts at subscription, identifies
supported Linux/runtime versions and network/IAM prerequisites, provides
versioned artifacts or an installer, and walks through mounting and a checksum
read/write check against a new test namespace. Include upgrade, rollback,
backup/restore, unmount and cleanup instructions for the actual deployment.

### P2: Cancellation and refunds need a Marketplace-specific explanation

Evidence: https://runixcloud.io/cancellation describes email cancellation,
period-end access for subscriptions, and stopping requests for usage/prepaid
services. https://runixcloud.io/refund describes a generic original-payment
refund process. Neither retrieved page mentions AWS Marketplace.

Impact: a capacity-billed FS buyer could misunderstand when charges stop even
without file requests. The current offer, EULA and actual implementation are
needed to establish whether a substantive billing conflict exists.

Action: explain the relevant AWS agreement/subscription process, effective stop
time, billable retained/provisioned resources, refund request handling, customer
infrastructure charges and data export/retention. Do not assume every pricing
model cancels or refunds identically.

### P2: Public source entry still describes commerce as planned work

Evidence: the current remote README at the SHA above describes managed AWS
delivery, subscriptions and Marketplace integration as planned in the specs.
The releases API returned an empty array at review time.

Impact: customers following the official source link cannot locate a documented
relationship between this engine fork and the reported deployed commercial
service or a supported Runix distribution. A private build may exist elsewhere.

Action: document the commercial service boundary, deployed version and artifact
source without treating a website link or historical migration note as proof
of current service capabilities.

## Positive observations

- Curvine provenance and Apache-2.0 are clearly disclosed.
- Published performance figures are identified as upstream results, not Runix
  service guarantees.
- The quick start describes bucket deletion effects, asynchronous fs_mode
  writes and external object-change synchronization cautions.
- Support/contact information and legal-policy navigation are present.
- The examples walkthrough returned HTTP 401 to an anonymous GET, consistent
  with its published notice that access requires a team-provided key. This is
  not a demonstrated customer service outage.

## Required authenticated acceptance: all NOT VERIFIED

| Check | Evidence required before sign-off |
| --- | --- |
| Product and offer | Actual product ID, visibility, active offer, delivery model, registration URL and customer-facing description |
| Subscription | Exact rate, currency, dimension/unit, renewal/commitment terms, test/private/public rate distinction and infrastructure responsibility |
| Fulfillment | A buyer agreement bound to the correct Runix organization; duplicate registration does not duplicate provisioning |
| Deployment/use | Follow the published instructions in a fresh supported customer environment; mount, write, read/checksum, remount and verify persistence |
| Isolation | An unauthorized identity and a second organization cannot use the first organization's resources; management traffic stays private |
| Metering, if applicable | Actual deployment's usage-to-AWS records, units, rounding, deduplication, retries and reconciliation match the offer |
| Cancel/expire | Lifecycle changes stop the applicable charges and resource access at the stated time, preserving the disclosed export/retention behavior |
| Reliability | Actual deployed version, health, backup/restore evidence, capacity handling and monitoring meet advertised commitments |

Tests that purchase subscriptions, start paid resources or cancel existing
agreements require a specifically identified test account and approved cost/
impact. No existing customer agreement should be modified for this review.

## Resumption

The owner has already authorized read-only account inspection. Resume in a
session with authenticated AWS browser access or an existing least-privilege
AWS identity. Inspect the product, offer and fulfillment configuration before
selecting a buyer test plan. Backend source and deployment location must be
identified if separate from this public engine fork.

Do not report a Marketplace, subscription or deployment pass based on this
public-material review. The final release decision remains pending those
checks and resolution of the confirmed customer-documentation findings.
