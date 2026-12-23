"""Botocore Stubber tests for marketplace_submit.py (zero live AWS calls)."""

import json
import unittest

import boto3
from botocore.stub import Stubber

from marketplace_submit import (
    CATALOG,
    DEFAULT_PRODUCT_CODE,
    DEFAULT_PRODUCT_ID,
    MarketplaceSubmitError,
    apply_changeset,
    build_changeset,
    compute_client_request_token,
    inspect_product,
    validate_fulfillment_url,
    validate_positive_price,
    validate_region,
    validate_seller_identity,
)

TEST_SELLER_ACCOUNT = "111122223333"


class MarketplaceSubmitTests(unittest.TestCase):
    def test_validate_seller_identity_blocks_root_and_wrong_account(self):
        sts = boto3.client("sts", region_name="us-east-1")
        with Stubber(sts) as stub:
            stub.add_response(
                "get_caller_identity",
                {
                    "Account": TEST_SELLER_ACCOUNT,
                    "Arn": f"arn:aws:iam::{TEST_SELLER_ACCOUNT}:root",
                    "UserId": TEST_SELLER_ACCOUNT,
                },
            )
            with self.assertRaises(MarketplaceSubmitError):
                validate_seller_identity(sts, TEST_SELLER_ACCOUNT)

        with Stubber(sts) as stub:
            stub.add_response(
                "get_caller_identity",
                {
                    "Account": "999988887777",
                    "Arn": "arn:aws:iam::999988887777:user/other",
                    "UserId": "AIDAEXAMPLE",
                },
            )
            with self.assertRaises(MarketplaceSubmitError):
                validate_seller_identity(sts, TEST_SELLER_ACCOUNT)

        with Stubber(sts) as stub:
            stub.add_response(
                "get_caller_identity",
                {
                    "Account": TEST_SELLER_ACCOUNT,
                    "Arn": f"arn:aws:iam::{TEST_SELLER_ACCOUNT}:user/marketplace-deployer",
                    "UserId": "AIDAEXAMPLE",
                },
            )
            ident = validate_seller_identity(sts, TEST_SELLER_ACCOUNT)
            self.assertEqual(ident["account"], TEST_SELLER_ACCOUNT)

    def test_validation_rejects_bad_urls_hyphen_domains_zero_price_and_wrong_region(self):
        with self.assertRaises(MarketplaceSubmitError):
            validate_fulfillment_url("http://fs.runixcloud.io/marketplace/register")
        with self.assertRaises(MarketplaceSubmitError):
            validate_fulfillment_url("https://runix-fs.runixcloud.io/marketplace/register")
        with self.assertRaises(MarketplaceSubmitError):
            validate_positive_price("0")
        with self.assertRaises(MarketplaceSubmitError):
            validate_positive_price("-0.01")
        with self.assertRaises(MarketplaceSubmitError):
            validate_region("us-west-2")
        self.assertEqual(validate_region("us-east-1"), "us-east-1")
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
            self.assertEqual(ch["Entity"]["Identifier"], DEFAULT_PRODUCT_ID)
        self.assertEqual(cs["OfferPricingDraft"]["RatePerUnit"], "0.001")

    def test_apply_rejects_offer_pricing_draft_tampered_entity_and_unapproved(self):
        sts = boto3.client("sts", region_name="us-east-1")
        catalog = boto3.client("marketplace-catalog", region_name="us-east-1")

        # Refuses to silently drop OfferPricingDraft on --apply!
        draft_with_price = build_changeset(price_per_gib_hour="0.002")
        with self.assertRaises(MarketplaceSubmitError):
            apply_changeset(
                sts,
                catalog,
                draft_with_price,
                seller_account_id=TEST_SELLER_ACCOUNT,
                confirm_product_id=DEFAULT_PRODUCT_ID,
                approved_by_owner=True,
            )

        # Refuses tampered Catalog or mismatched Entity.Identifier!
        tampered = build_changeset()
        tampered["ChangeSet"][0]["Entity"] = {
            "Type": "SaaSProduct@1.0",
            "Identifier": "prod-otherproduct123",
        }
        with self.assertRaises(MarketplaceSubmitError):
            apply_changeset(
                sts,
                catalog,
                tampered,
                seller_account_id=TEST_SELLER_ACCOUNT,
                confirm_product_id=DEFAULT_PRODUCT_ID,
                approved_by_owner=True,
            )

    def test_inspect_and_gated_apply_with_deterministic_client_request_token(self):
        sts = boto3.client("sts", region_name="us-east-1")
        catalog = boto3.client("marketplace-catalog", region_name="us-east-1")
        details = json.dumps(
            {
                "Description": {
                    "ProductTitle": "Runix FS Cloud Service",
                    "ProductCode": DEFAULT_PRODUCT_CODE,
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
                    "EntityIdentifier": f"{DEFAULT_PRODUCT_ID}@2",
                    "EntityArn": f"arn:aws:aws-marketplace:us-east-1:{TEST_SELLER_ACCOUNT}:AWSMarketplace/SaaSProduct/{DEFAULT_PRODUCT_ID}",
                    "LastModifiedDate": "2026-10-26T03:17:00Z",
                    "Details": details,
                },
                {"Catalog": CATALOG, "EntityId": DEFAULT_PRODUCT_ID},
            )
            stub.add_response(
                "list_change_sets",
                {"ChangeSetSummaryList": []},
                {
                    "Catalog": CATALOG,
                    "FilterList": [{"Name": "EntityId", "ValueList": [DEFAULT_PRODUCT_ID]}],
                    "MaxResults": 10,
                },
            )
            report = inspect_product(catalog)
            self.assertEqual(report["product_code"], DEFAULT_PRODUCT_CODE)
            self.assertEqual(report["visibility"], "Draft")

        payload = build_changeset()
        with self.assertRaises(MarketplaceSubmitError):
            apply_changeset(
                sts,
                catalog,
                payload,
                seller_account_id=TEST_SELLER_ACCOUNT,
                confirm_product_id=DEFAULT_PRODUCT_ID,
                approved_by_owner=False,
            )

        expected_token = compute_client_request_token(payload)
        self.assertEqual(expected_token, compute_client_request_token(payload))

        with Stubber(sts) as sts_stub, Stubber(catalog) as cat_stub:
            sts_stub.add_response(
                "get_caller_identity",
                {
                    "Account": TEST_SELLER_ACCOUNT,
                    "Arn": f"arn:aws:iam::{TEST_SELLER_ACCOUNT}:role/marketplace-ops",
                    "UserId": "AROAEXAMPLE",
                },
            )
            cat_stub.add_response(
                "start_change_set",
                {
                    "ChangeSetId": "cs-test123",
                    "ChangeSetArn": f"arn:aws:aws-marketplace:us-east-1:{TEST_SELLER_ACCOUNT}:AWSMarketplace/ChangeSet/cs-test123",
                },
                {
                    "Catalog": CATALOG,
                    "ChangeSetName": payload["ChangeSetName"],
                    "ChangeSet": payload["ChangeSet"],
                    "ClientRequestToken": expected_token,
                },
            )
            result = apply_changeset(
                sts,
                catalog,
                payload,
                seller_account_id=TEST_SELLER_ACCOUNT,
                confirm_product_id=DEFAULT_PRODUCT_ID,
                approved_by_owner=True,
            )
            self.assertEqual(result["change_set_id"], "cs-test123")
            self.assertEqual(result["client_request_token"], expected_token)


if __name__ == "__main__":
    unittest.main()
