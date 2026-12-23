"""Botocore Stubber tests for marketplace_submit.py (zero live AWS calls)."""

import json
import unittest

import boto3
from botocore.stub import Stubber

from marketplace_submit import (
    CATALOG,
    PRODUCT_CODE,
    PRODUCT_ID,
    SELLER_ACCOUNT_ID,
    MarketplaceSubmitError,
    apply_changeset,
    build_changeset,
    inspect_product,
    validate_fulfillment_url,
    validate_positive_price,
    validate_seller_identity,
)


class MarketplaceSubmitTests(unittest.TestCase):
    def test_validate_seller_identity_blocks_root_and_wrong_account(self):
        sts = boto3.client("sts", region_name="us-east-1")
        with Stubber(sts) as stub:
            stub.add_response(
                "get_caller_identity",
                {
                    "Account": SELLER_ACCOUNT_ID,
                    "Arn": f"arn:aws:iam::{SELLER_ACCOUNT_ID}:root",
                    "UserId": SELLER_ACCOUNT_ID,
                },
            )
            with self.assertRaises(MarketplaceSubmitError):
                validate_seller_identity(sts)

        with Stubber(sts) as stub:
            stub.add_response(
                "get_caller_identity",
                {
                    "Account": "314694590859",
                    "Arn": "arn:aws:iam::314694590859:user/kiro",
                    "UserId": "AIDAEXAMPLE",
                },
            )
            with self.assertRaises(MarketplaceSubmitError):
                validate_seller_identity(sts)

        with Stubber(sts) as stub:
            stub.add_response(
                "get_caller_identity",
                {
                    "Account": SELLER_ACCOUNT_ID,
                    "Arn": f"arn:aws:iam::{SELLER_ACCOUNT_ID}:user/marketplace-deployer",
                    "UserId": "AIDAEXAMPLE",
                },
            )
            ident = validate_seller_identity(sts)
            self.assertEqual(ident["account"], SELLER_ACCOUNT_ID)

    def test_validation_rejects_bad_urls_hyphen_domains_and_zero_price(self):
        with self.assertRaises(MarketplaceSubmitError):
            validate_fulfillment_url("http://fs.runixcloud.io/marketplace/register")
        with self.assertRaises(MarketplaceSubmitError):
            validate_fulfillment_url("https://runix-fs.runixcloud.io/marketplace/register")
        with self.assertRaises(MarketplaceSubmitError):
            validate_positive_price("0")
        with self.assertRaises(MarketplaceSubmitError):
            validate_positive_price("-0.01")
        self.assertEqual(validate_positive_price("0.001"), "0.001")

    def test_build_changeset_targets_existing_staging_product_and_optional_targeting(self):
        cs = build_changeset(
            fulfillment_url="https://fs.runixcloud.io/marketplace/register",
            price_per_gib_hour="0.001",
            test_accounts=["210987654321"],
        )
        self.assertEqual(cs["Catalog"], CATALOG)
        change_types = [c["ChangeType"] for c in cs["ChangeSet"]]
        self.assertEqual(
            change_types,
            [
                "UpdateInformation",
                "UpdateDeliveryOptions",
                "UpdateDimensions",
                "UpdateTargeting",
            ],
        )
        for ch in cs["ChangeSet"]:
            self.assertEqual(ch["Entity"]["Identifier"], PRODUCT_ID)
        self.assertEqual(cs["OfferPricingDraft"]["RatePerUnit"], "0.001")

    def test_inspect_and_gated_apply_with_botocore_stubber(self):
        sts = boto3.client("sts", region_name="us-east-1")
        catalog = boto3.client("marketplace-catalog", region_name="us-east-1")
        details = json.dumps(
            {
                "Description": {
                    "ProductTitle": "Runix FS Cloud Service",
                    "ProductCode": PRODUCT_CODE,
                    "Visibility": "Draft",
                },
                "Dimensions": [],
                "Versions": [],
            }
        )
        with Stubber(catalog) as stub:
            stub.add_response(
                "describe_entity",
                {
                    "EntityType": "SaaSProduct@1.0",
                    "EntityIdentifier": f"{PRODUCT_ID}@2",
                    "EntityArn": f"arn:aws:aws-marketplace:us-east-1:{SELLER_ACCOUNT_ID}:AWSMarketplace/SaaSProduct/{PRODUCT_ID}",
                    "LastModifiedDate": "2026-10-26T03:17:00Z",
                    "Details": details,
                },
                {"Catalog": CATALOG, "EntityId": PRODUCT_ID},
            )
            stub.add_response(
                "list_change_sets",
                {"ChangeSetSummaryList": []},
                {
                    "Catalog": CATALOG,
                    "FilterList": [{"Name": "EntityId", "ValueList": [PRODUCT_ID]}],
                    "MaxResults": 10,
                },
            )
            report = inspect_product(catalog)
            self.assertEqual(report["product_code"], PRODUCT_CODE)
            self.assertEqual(report["visibility"], "Draft")

        payload = build_changeset()
        with self.assertRaises(MarketplaceSubmitError):
            apply_changeset(
                sts,
                catalog,
                payload,
                confirm_product_id=PRODUCT_ID,
                approved_by_owner=False,
            )

        with Stubber(sts) as sts_stub, Stubber(catalog) as cat_stub:
            sts_stub.add_response(
                "get_caller_identity",
                {
                    "Account": SELLER_ACCOUNT_ID,
                    "Arn": f"arn:aws:iam::{SELLER_ACCOUNT_ID}:role/marketplace-ops",
                    "UserId": "AROAEXAMPLE",
                },
            )
            cat_stub.add_response(
                "start_change_set",
                {
                    "ChangeSetId": "cs-test123",
                    "ChangeSetArn": f"arn:aws:aws-marketplace:us-east-1:{SELLER_ACCOUNT_ID}:AWSMarketplace/ChangeSet/cs-test123",
                },
            )
            result = apply_changeset(
                sts,
                catalog,
                payload,
                confirm_product_id=PRODUCT_ID,
                approved_by_owner=True,
            )
            self.assertEqual(result["change_set_id"], "cs-test123")


if __name__ == "__main__":
    unittest.main()
