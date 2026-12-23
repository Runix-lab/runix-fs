"""AWS Marketplace Catalog inspector & ChangeSet builder for Runix FS Cloud Service.

Targets ONLY the existing Staging SaaS product (`prod-xw6kihs3wveu2`, product code
`m9i25gk20n1l4tvuild27fwd`) in seller account `712565469991` (Runix AI Inc).

Hard safety gates:
- Refuses root AWS credentials (`:root` ARN); requires a least-privilege IAM user/role
  in account `712565469991`.
- Never creates a duplicate Marketplace product.
- Refuses non-HTTPS fulfillment URLs and hyphenated hostnames.
- Refuses zero/negative unit prices (AWS permanently converts all-zero SaaS listings to Free).
- `--apply` requires BOTH `--confirm-product-id prod-xw6kihs3wveu2` AND `--approved-by-owner`.
"""

import argparse
import json
import re
import sys
from decimal import Decimal, InvalidOperation
from urllib.parse import urlsplit

import boto3

SELLER_ACCOUNT_ID = "712565469991"
PRODUCT_ID = "prod-xw6kihs3wveu2"
PRODUCT_CODE = "m9i25gk20n1l4tvuild27fwd"
CATALOG = "AWSMarketplace"
ENTITY_TYPE = "SaaSProduct@1.0"
DEFAULT_DIMENSION_KEY = "storage_gib_hour"
DEFAULT_FULFILLMENT_URL = "https://fs.runixcloud.io/marketplace/register"


class MarketplaceSubmitError(ValueError):
    pass


def validate_seller_identity(sts_client, expected_account: str = SELLER_ACCOUNT_ID) -> dict:
    """Verify non-root IAM identity in the exact Marketplace seller account."""
    ident = sts_client.get_caller_identity()
    account = ident.get("Account", "")
    arn = ident.get("Arn", "")
    if account != expected_account:
        raise MarketplaceSubmitError(
            f"Wrong AWS account: got '{account}', expected Marketplace seller '{expected_account}'"
        )
    if ":root" in arn or arn.endswith(":root"):
        raise MarketplaceSubmitError(
            "Refusing to run AWS Marketplace operations with root credentials; "
            "create a least-privilege IAM user/role in account 712565469991"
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
    # Normalize without scientific notation while preserving meaningful precision.
    normalized = format(dec.normalize(), "f")
    if "." not in normalized:
        normalized += ".00"
    return normalized


def validate_aws_account_list(accounts: list[str]) -> list[str]:
    clean = []
    for acc in accounts:
        val = acc.strip()
        if not re.fullmatch(r"[0-9]{12}", val):
            raise MarketplaceSubmitError(f"Invalid 12-digit AWS account ID: {acc!r}")
        if val not in clean:
            clean.append(val)
    return clean


def build_changeset(
    *,
    fulfillment_url: str = DEFAULT_FULFILLMENT_URL,
    price_per_gib_hour: str | None = None,
    test_accounts: list[str] | None = None,
    product_id: str = PRODUCT_ID,
    dimension_key: str = DEFAULT_DIMENSION_KEY,
    support_email: str = "sales@runixcloud.io",
) -> dict:
    """Build a validated AWS Marketplace Catalog ChangeSet payload for prod-xw6kihs3wveu2."""
    if product_id != PRODUCT_ID:
        raise MarketplaceSubmitError(
            f"Refusing unexpected product ID '{product_id}'; expected existing staging product '{PRODUCT_ID}'"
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
                "Apply to the linked Offer entity once AWS Seller Console confirms "
                "offer ID and owner approves final Limited/Public rate."
            ),
            "DimensionKey": dimension_key,
            "CurrencyCode": "USD",
            "RatePerUnit": validated_rate,
        }
    return summary


def inspect_product(catalog_client, product_id: str = PRODUCT_ID) -> dict:
    """Read-only inspection of prod-xw6kihs3wveu2 and recent ChangeSets."""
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
    confirm_product_id: str,
    approved_by_owner: bool,
) -> dict:
    """Submit validated ChangeSet to AWS Marketplace Catalog after all hard gates pass."""
    if not approved_by_owner:
        raise MarketplaceSubmitError(
            "Live AWS Marketplace submission requires explicit --approved-by-owner confirmation"
        )
    if confirm_product_id != PRODUCT_ID:
        raise MarketplaceSubmitError(
            f"--confirm-product-id must exactly match '{PRODUCT_ID}'"
        )
    identity = validate_seller_identity(sts_client, SELLER_ACCOUNT_ID)
    api_changes = [
        {
            "ChangeType": ch["ChangeType"],
            "Entity": ch["Entity"],
            "DetailsDocument": ch["DetailsDocument"],
        }
        for ch in changeset_payload["ChangeSet"]
    ]
    response = catalog_client.start_change_set(
        Catalog=changeset_payload["Catalog"],
        ChangeSetName=changeset_payload["ChangeSetName"],
        ChangeSet=api_changes,
    )
    return {
        "submitted_by": identity["arn"],
        "change_set_id": response["ChangeSetId"],
        "change_set_arn": response["ChangeSetArn"],
    }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        description="Inspect or submit validated AWS Marketplace updates for prod-xw6kihs3wveu2."
    )
    parser.add_argument("--region", default="us-east-1")
    parser.add_argument("--inspect", action="store_true", help="Read-only inspect prod-xw6kihs3wveu2")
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
        if args.build_changeset and not args.apply and not args.inspect:
            payload = build_changeset(
                fulfillment_url=args.fulfillment_url,
                price_per_gib_hour=args.price_per_gib_hour,
                test_accounts=args.test_account or None,
            )
            print(json.dumps(payload, indent=2, sort_keys=True))
            return 0

        sts = boto3.client("sts", region_name=args.region)
        identity = validate_seller_identity(sts, SELLER_ACCOUNT_ID)
        catalog = boto3.client("marketplace-catalog", region_name=args.region)

        if args.inspect:
            report = {"identity": identity, "product": inspect_product(catalog, PRODUCT_ID)}
            print(json.dumps(report, indent=2, sort_keys=True))
            return 0

        if args.apply:
            payload = build_changeset(
                fulfillment_url=args.fulfillment_url,
                price_per_gib_hour=args.price_per_gib_hour,
                test_accounts=args.test_account or None,
            )
            result = apply_changeset(
                sts,
                catalog,
                payload,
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
