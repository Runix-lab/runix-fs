"""AWS Marketplace Catalog inspector & ChangeSet builder for Runix FS Cloud Service.

Targets ONLY an existing Staging SaaS product (configured via
`RUNIX_MARKETPLACE_SELLER_ACCOUNT` / `--seller-account` and `--product-id`)
in the AWS Marketplace Catalog (`us-east-1`).

Hard safety gates:
- Refuses root AWS credentials (`:root` ARN); requires a least-privilege IAM user/role
  in the configured 12-digit Marketplace seller account.
- Pins region strictly to `us-east-1` (AWS Marketplace Catalog API endpoint).
- Never creates a duplicate Marketplace product; re-validates `Catalog` and every
  `Entity.Identifier` inside `apply_changeset`.
- Uses deterministic `ClientRequestToken` for idempotent ChangeSet retries.
- Refuses non-HTTPS fulfillment URLs and hyphenated hostnames.
- Refuses zero/negative unit prices (AWS permanently converts all-zero SaaS listings to Free).
- Refuses to silently drop `OfferPricingDraft` when `--apply` is called with
  `--price-per-gib-hour` (Offer pricing must be submitted separately on the Offer entity).
- `--apply` requires BOTH `--confirm-product-id <product_id>` AND `--approved-by-owner`.
"""

import argparse
import hashlib
import json
import os
import re
import sys
from decimal import Decimal, InvalidOperation
from urllib.parse import urlsplit

import boto3

REQUIRED_REGION = "us-east-1"
DEFAULT_PRODUCT_ID = os.environ.get("RUNIX_MARKETPLACE_PRODUCT_ID", "prod-xw6kihs3wveu2")
DEFAULT_PRODUCT_CODE = os.environ.get("RUNIX_MARKETPLACE_PRODUCT_CODE", "m9i25gk20n1l4tvuild27fwd")
CATALOG = "AWSMarketplace"
ENTITY_TYPE = "SaaSProduct@1.0"
DEFAULT_DIMENSION_KEY = "storage_gib_hour"
DEFAULT_FULFILLMENT_URL = "https://fs.runixcloud.io/marketplace/register"


class MarketplaceSubmitError(ValueError):
    pass


def validate_account_id(account_id: str, label: str = "AWS account ID") -> str:
    val = (account_id or "").strip()
    if not re.fullmatch(r"[0-9]{12}", val):
        raise MarketplaceSubmitError(
            f"Invalid 12-digit {label}: {account_id!r}. "
            "Set RUNIX_MARKETPLACE_SELLER_ACCOUNT or pass --seller-account."
        )
    return val


def validate_region(region: str) -> str:
    if region != REQUIRED_REGION:
        raise MarketplaceSubmitError(
            f"AWS Marketplace Catalog API requires region '{REQUIRED_REGION}', got '{region}'"
        )
    return region


def validate_seller_identity(sts_client, expected_account: str) -> dict:
    """Verify non-root IAM identity in the exact Marketplace seller account."""
    expected = validate_account_id(expected_account, "Marketplace seller account ID")
    ident = sts_client.get_caller_identity()
    account = ident.get("Account", "")
    arn = ident.get("Arn", "")
    if account != expected:
        raise MarketplaceSubmitError(
            f"Wrong AWS account: got '{account}', expected Marketplace seller '{expected}'"
        )
    if ":root" in arn or arn.endswith(":root"):
        raise MarketplaceSubmitError(
            f"Refusing to run AWS Marketplace operations with root credentials; "
            f"create a least-privilege IAM user/role in seller account {expected}"
        )
    return {"account": account, "arn": arn, "user_id": ident.get("UserId", "")}


def validate_fulfillment_url(url: str) -> str:
    parsed = urlsplit(url)
    if (
        parsed.scheme != "https"
        or not parsed.hostname
        or parsed.username
        or parsed.password
        or parsed.query
        or parsed.fragment
        or not parsed.path
        or parsed.path == "/"
    ):
        raise MarketplaceSubmitError(
            "Fulfillment URL must be an explicit HTTPS URL with a registration path"
        )
    if "-" in parsed.hostname:
        raise MarketplaceSubmitError(
            f"Domain hostname '{parsed.hostname}' must not contain hyphens"
        )
    return url


def validate_positive_price(price_str: str) -> str:
    try:
        dec = Decimal(price_str)
    except (InvalidOperation, TypeError):
        raise MarketplaceSubmitError(f"Invalid decimal price: {price_str!r}") from None
    if not dec.is_finite() or dec <= Decimal("0"):
        raise MarketplaceSubmitError(
            "Price must be strictly > 0 (all-zero AWS Marketplace SaaS pricing "
            "permanently locks the listing as Free)"
        )
    normalized = format(dec.normalize(), "f")
    if "." not in normalized:
        normalized += ".00"
    return normalized


def validate_aws_account_list(accounts: list[str]) -> list[str]:
    clean = []
    for acc in accounts:
        val = validate_account_id(acc, "buyer test account ID")
        if val not in clean:
            clean.append(val)
    return clean


def compute_client_request_token(changeset_payload: dict) -> str:
    canonical = json.dumps(
        {
            "Catalog": changeset_payload["Catalog"],
            "ChangeSetName": changeset_payload["ChangeSetName"],
            "ChangeSet": changeset_payload["ChangeSet"],
        },
        sort_keys=True,
        separators=(",", ":"),
    ).encode("utf-8")
    return "rnx-" + hashlib.sha256(canonical).hexdigest()[:48]


def build_changeset(
    *,
    fulfillment_url: str = DEFAULT_FULFILLMENT_URL,
    price_per_gib_hour: str | None = None,
    test_accounts: list[str] | None = None,
    product_id: str = DEFAULT_PRODUCT_ID,
    dimension_key: str = DEFAULT_DIMENSION_KEY,
    support_email: str = "sales@runixcloud.io",
) -> dict:
    """Build a validated AWS Marketplace Catalog ChangeSet payload for an existing SaaS product."""
    if not isinstance(product_id, str) or not re.fullmatch(r"prod-[a-z0-9]{8,32}", product_id):
        raise MarketplaceSubmitError(
            f"Invalid existing Marketplace product ID '{product_id}'"
        )
    url = validate_fulfillment_url(fulfillment_url)
    entity = {"Type": ENTITY_TYPE, "Identifier": product_id}
    changes = [
        {
            "ChangeType": "UpdateInformation",
            "Entity": entity,
            "DetailsDocument": {
                "ProductTitle": "Runix FS Cloud Service",
                "ShortDescription": (
                    "Enterprise multi-tenant distributed file system and S3-backed cache "
                    "for AI datasets, model checkpoints, and Agent workspaces."
                ),
                "LongDescription": (
                    "Runix FS Cloud Service is a managed distributed file system and S3-backed "
                    "metadata/data cache derived from Apache-2.0 Curvine. Each AWS Marketplace "
                    "subscription provisions an isolated tenant namespace with constant-time "
                    "token authentication, optional TLS/mTLS transport encryption, mount-table "
                    "credential redaction, and hard storage/inode quota enforcement. Usage is "
                    "metered hourly in GiB-hours via AWS Marketplace BatchMeterUsage. "
                    "Cancellation immediately revokes access while preserving tenant data for "
                    "export per the Runix FS retention policy."
                ),
                "Highlights": [
                    "S3-backed distributed cache and namespace for AI training, inference, and Agent workspaces",
                    "Multi-tenant namespace isolation with enforced hard byte and inode quotas",
                    "Constant-time RPC/Web token authentication, optional TLS/mTLS, and redacted mount RPCs",
                ],
                "AdditionalResources": [
                    {
                        "Text": "Runix FS product overview",
                        "Url": "https://runixcloud.io/fs",
                    },
                    {
                        "Text": "Runix FS documentation and quick start",
                        "Url": "https://runixcloud.io/docs/fs",
                    },
                ],
                "SupportDescription": (
                    f"Technical onboarding and commercial support via {support_email}. "
                    "Documentation available at https://runixcloud.io/docs/fs."
                ),
            },
        },
        {
            "ChangeType": "UpdateDeliveryOptions",
            "Entity": entity,
            "DetailsDocument": {
                "DeliveryOptions": [
                    {
                        "Details": {
                            "SaaSUrlDeliveryOptionDetails": {
                                "FulfillmentUrl": url,
                                "UsageInstructions": (
                                    "After subscribing, complete account registration at the "
                                    "fulfillment URL to bind your Runix organization and receive "
                                    "your isolated tenant namespace prefix, endpoint, and scoped "
                                    "access token."
                                ),
                            }
                        }
                    }
                ]
            },
        },
        {
            "ChangeType": "UpdateDimensions",
            "Entity": entity,
            "DetailsDocument": [
                {
                    "Name": "Storage (GiB-hour)",
                    "Description": (
                        "Metered logical storage in GiB-hours across isolated Runix FS "
                        "tenant namespaces, reported hourly via AWS Marketplace Metering."
                    ),
                    "Key": dimension_key,
                    "Unit": "Units",
                    "Types": ["Metered"],
                }
            ],
        },
    ]

    if test_accounts:
        validated_accounts = validate_aws_account_list(test_accounts)
        changes.append(
            {
                "ChangeType": "UpdateTargeting",
                "Entity": entity,
                "DetailsDocument": {
                    "PositiveTargeting": {
                        "BuyerAccounts": validated_accounts,
                    }
                },
            }
        )

    summary = {
        "Catalog": CATALOG,
        "ChangeSetName": f"RunixFS-Staging-Update-{product_id}",
        "ChangeSet": changes,
    }
    if price_per_gib_hour is not None:
        validated_rate = validate_positive_price(price_per_gib_hour)
        summary["OfferPricingDraft"] = {
            "Note": (
                "Draft only — NOT submitted by SaaSProduct@1.0 ChangeSet. Apply to the "
                "linked Offer entity in AWS Marketplace Portal/Offer API once confirmed."
            ),
            "DimensionKey": dimension_key,
            "CurrencyCode": "USD",
            "RatePerUnit": validated_rate,
        }
    return summary


def inspect_product(catalog_client, product_id: str = DEFAULT_PRODUCT_ID) -> dict:
    """Read-only inspection of the target Marketplace SaaS product and recent ChangeSets."""
    entity = catalog_client.describe_entity(Catalog=CATALOG, EntityId=product_id)
    details = json.loads(entity.get("Details", "{}")) if isinstance(entity.get("Details"), str) else {}
    changesets = catalog_client.list_change_sets(
        Catalog=CATALOG,
        FilterList=[{"Name": "EntityId", "ValueList": [product_id]}],
        MaxResults=10,
    ).get("ChangeSetSummaryList", [])
    return {
        "product_id": product_id,
        "entity_type": entity.get("EntityType"),
        "entity_arn": entity.get("EntityArn"),
        "last_modified_date": entity.get("LastModifiedDate"),
        "visibility": details.get("Description", {}).get("Visibility"),
        "product_title": details.get("Description", {}).get("ProductTitle"),
        "product_code": details.get("Description", {}).get("ProductCode"),
        "dimensions": details.get("Dimensions", []),
        "versions": details.get("Versions", []),
        "recent_change_sets": [
            {
                "id": cs.get("ChangeSetId"),
                "name": cs.get("ChangeSetName"),
                "status": cs.get("Status"),
                "start_time": cs.get("StartTime"),
                "failure_code": cs.get("FailureCode"),
            }
            for cs in changesets
        ],
    }


def apply_changeset(
    sts_client,
    catalog_client,
    changeset_payload: dict,
    *,
    seller_account_id: str,
    confirm_product_id: str,
    approved_by_owner: bool,
) -> dict:
    """Submit validated ChangeSet to AWS Marketplace Catalog after all hard gates pass."""
    if not approved_by_owner:
        raise MarketplaceSubmitError(
            "Live AWS Marketplace submission requires explicit --approved-by-owner confirmation"
        )
    if not isinstance(confirm_product_id, str) or not re.fullmatch(
        r"prod-[a-z0-9]{8,32}", confirm_product_id
    ):
        raise MarketplaceSubmitError(
            f"Invalid --confirm-product-id: {confirm_product_id!r}"
        )
    if "OfferPricingDraft" in changeset_payload:
        raise MarketplaceSubmitError(
            "Refusing to silently drop OfferPricingDraft during --apply: "
            "--price-per-gib-hour builds a draft for the linked Offer entity and is NOT "
            "applied by SaaSProduct@1.0 changes. Review with --build-changeset, then run "
            "--apply without --price-per-gib-hour and configure Offer pricing separately."
        )
    if changeset_payload.get("Catalog") != CATALOG:
        raise MarketplaceSubmitError(
            f"Invalid Catalog '{changeset_payload.get('Catalog')}'; expected '{CATALOG}'"
        )
    raw_changes = changeset_payload.get("ChangeSet")
    if not isinstance(raw_changes, list) or not raw_changes:
        raise MarketplaceSubmitError("ChangeSet must be a non-empty list")

    api_changes = []
    for ch in raw_changes:
        if not isinstance(ch, dict):
            raise MarketplaceSubmitError("Malformed change entry in ChangeSet")
        entity = ch.get("Entity")
        if (
            not isinstance(entity, dict)
            or entity.get("Type") != ENTITY_TYPE
            or entity.get("Identifier") != confirm_product_id
        ):
            raise MarketplaceSubmitError(
                f"ChangeSet entry targets unexpected entity {entity!r}; "
                f"expected ({ENTITY_TYPE}, {confirm_product_id})"
            )
        api_changes.append(
            {
                "ChangeType": ch["ChangeType"],
                "Entity": entity,
                "DetailsDocument": ch["DetailsDocument"],
            }
        )

    identity = validate_seller_identity(sts_client, seller_account_id)
    token = compute_client_request_token(changeset_payload)
    response = catalog_client.start_change_set(
        Catalog=CATALOG,
        ChangeSetName=changeset_payload["ChangeSetName"],
        ChangeSet=api_changes,
        ClientRequestToken=token,
    )
    return {
        "submitted_by": identity["arn"],
        "client_request_token": token,
        "change_set_id": response["ChangeSetId"],
        "change_set_arn": response["ChangeSetArn"],
    }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        description="Inspect or submit validated AWS Marketplace updates for Runix FS Cloud Service."
    )
    parser.add_argument("--region", default=REQUIRED_REGION)
    parser.add_argument(
        "--seller-account",
        default=os.environ.get("RUNIX_MARKETPLACE_SELLER_ACCOUNT", ""),
        help="12-digit AWS Marketplace seller account ID (or env RUNIX_MARKETPLACE_SELLER_ACCOUNT)",
    )
    parser.add_argument("--product-id", default=DEFAULT_PRODUCT_ID)
    parser.add_argument("--inspect", action="store_true", help="Read-only inspect target product")
    parser.add_argument("--build-changeset", action="store_true", help="Print validated ChangeSet JSON")
    parser.add_argument("--apply", action="store_true", help="Submit ChangeSet to AWS Marketplace")
    parser.add_argument("--fulfillment-url", default=DEFAULT_FULFILLMENT_URL)
    parser.add_argument("--price-per-gib-hour", default=None)
    parser.add_argument("--test-account", action="append", default=[])
    parser.add_argument("--confirm-product-id", default="")
    parser.add_argument("--approved-by-owner", action="store_true")
    args = parser.parse_args(argv)

    if not (args.inspect or args.build_changeset or args.apply):
        parser.error("Specify one of --inspect, --build-changeset, or --apply")

    try:
        validate_region(args.region)
        if args.build_changeset and not args.apply and not args.inspect:
            payload = build_changeset(
                fulfillment_url=args.fulfillment_url,
                price_per_gib_hour=args.price_per_gib_hour,
                test_accounts=args.test_account or None,
                product_id=args.product_id,
            )
            print(json.dumps(payload, indent=2, sort_keys=True))
            return 0

        seller_account = validate_account_id(args.seller_account, "Marketplace seller account ID")
        sts = boto3.client("sts", region_name=REQUIRED_REGION)
        identity = validate_seller_identity(sts, seller_account)
        catalog = boto3.client("marketplace-catalog", region_name=REQUIRED_REGION)

        if args.inspect:
            report = {"identity": identity, "product": inspect_product(catalog, args.product_id)}
            print(json.dumps(report, indent=2, sort_keys=True))
            return 0

        if args.apply:
            payload = build_changeset(
                fulfillment_url=args.fulfillment_url,
                price_per_gib_hour=args.price_per_gib_hour,
                test_accounts=args.test_account or None,
                product_id=args.product_id,
            )
            result = apply_changeset(
                sts,
                catalog,
                payload,
                seller_account_id=seller_account,
                confirm_product_id=args.confirm_product_id,
                approved_by_owner=args.approved_by_owner,
            )
            print(json.dumps(result, indent=2, sort_keys=True))
            return 0
    except MarketplaceSubmitError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
