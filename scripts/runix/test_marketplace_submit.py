"""Botocore Stubber & CLI unit tests for marketplace_submit.py (SaaS Contract, zero live AWS calls)."""

import io
import json
import unittest
from contextlib import redirect_stderr, redirect_stdout
from unittest import mock

import boto3
from botocore.stub import Stubber

import marketplace_submit as ms
from marketplace_submit import (
    CATALOG,
    DEFAULT_CONTRACT_RATES,
    DEFAULT_DIMENSION_KEY,
    DEFAULT_PRODUCT_CODE,
    DEFAULT_PRODUCT_ID,
    ENTITY_TYPE,
    OFFER_ENTITY_TYPE,
    PRICING_MODEL_CONTRACT,
    MarketplaceSubmitError,
    apply_changeset,
    build_changeset,
    build_offer_pricing_changeset,
    build_visibility_changeset,
    compute_client_request_token,
    inspect_offers,
    inspect_product,
    main,
    parse_contract_price_specs,
    validate_aws_account_list,
    validate_contract_rates,
    validate_delivery_option_id,
    validate_fulfillment_url,
    validate_offer_id,
    validate_positive_price,
    validate_region,
    validate_seller_identity,
    verify_offer_ownership,
)

TEST_SELLER_ACCOUNT = "111122223333"
TEST_OFFER_ID = "offer-Abc123456789"
TEST_DELIVERY_OPT_ID = "do-12345abcde"


class MarketplaceSubmitTests(unittest.TestCase):
    def test_validate_seller_identity_positive_allowlist_blocks_root_empty_and_wrong_account(self):
        sts = boto3.client("sts", region_name="us-east-1")
        for bad_arn in (
            f"arn:aws:iam::{TEST_SELLER_ACCOUNT}:root",
            "malformed-arn-not-an-iam-identity",
            "arn:aws:iam::999988887777:user/cross-account",
        ):
            with Stubber(sts) as stub:
                stub.add_response(
                    "get_caller_identity",
                    {
                        "Account": TEST_SELLER_ACCOUNT,
                        "Arn": bad_arn,
                        "UserId": TEST_SELLER_ACCOUNT,
                    },
                )
                with self.assertRaises(MarketplaceSubmitError):
                    validate_seller_identity(sts, TEST_SELLER_ACCOUNT)

        # Also test empty/non-string Arn defensively (bypassing botocore's 20-char stub validator)
        for raw_arn in ("", None):
            fake_sts = mock.Mock()
            fake_sts.get_caller_identity.return_value = {
                "Account": TEST_SELLER_ACCOUNT,
                "Arn": raw_arn,
                "UserId": TEST_SELLER_ACCOUNT,
            }
            with self.assertRaises(MarketplaceSubmitError):
                validate_seller_identity(fake_sts, TEST_SELLER_ACCOUNT)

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

        for good_arn in (
            f"arn:aws:iam::{TEST_SELLER_ACCOUNT}:user/marketplace-deployer",
            f"arn:aws:sts::{TEST_SELLER_ACCOUNT}:assumed-role/marketplace-ops/session1",
        ):
            with Stubber(sts) as stub:
                stub.add_response(
                    "get_caller_identity",
                    {
                        "Account": TEST_SELLER_ACCOUNT,
                        "Arn": good_arn,
                        "UserId": "AIDAEXAMPLE",
                    },
                )
                ident = validate_seller_identity(sts, TEST_SELLER_ACCOUNT)
                self.assertEqual(ident["account"], TEST_SELLER_ACCOUNT)
                self.assertEqual(ident["arn"], good_arn)

    def test_validation_rejects_bad_urls_prices_durations_monotonicity_and_limits(self):
        for bad_url in (
            "http://fs.runixcloud.io/marketplace/register",
            "https://runix-fs.runixcloud.io/marketplace/register",
            "https://localhost/marketplace/register",
            "https://fs.runixcloud.io:8443/marketplace/register",
            "https://fs.runixcloud.io/marketplace/register?",
            "https://fs.runixcloud.io/marketplace/register#",
            "https://fs.runixcloud.io/",
            "https://fs.runixcloud.io/" + "a" * 2048,
        ):
            with self.assertRaises(MarketplaceSubmitError, msg=bad_url):
                validate_fulfillment_url(bad_url)

        for bad_price in ("0", "-0", "-2500", "2500.001", "NaN", "Infinity", "1e27", "100000000.01"):
            with self.assertRaises(MarketplaceSubmitError, msg=bad_price):
                validate_positive_price(bad_price)

        with self.assertRaises(MarketplaceSubmitError):
            validate_region("us-west-2")
        with self.assertRaises(MarketplaceSubmitError):
            validate_offer_id("prod-xw6kihs3wveu2")
        with self.assertRaises(MarketplaceSubmitError):
            validate_delivery_option_id("bad-id")
        with self.assertRaises(MarketplaceSubmitError):
            validate_contract_rates([])
        with self.assertRaises(MarketplaceSubmitError):
            validate_contract_rates([("P7D", "500.00")])
        with self.assertRaises(MarketplaceSubmitError):
            validate_contract_rates([("P1M", "2500.00"), ("P1M", "3000.00")])
        # Swapped/non-monotonic durations must fail!
        with self.assertRaises(MarketplaceSubmitError):
            validate_contract_rates([("P1M", "24000.00"), ("P12M", "2500.00")])
        with self.assertRaises(MarketplaceSubmitError):
            validate_contract_rates([("P1M", "2500.00"), ("P12M", "2500.00")])
        with self.assertRaises(MarketplaceSubmitError):
            parse_contract_price_specs(["P12M:24000"])
        with self.assertRaises(MarketplaceSubmitError):
            validate_aws_account_list([f"{i:012d}" for i in range(101)])

        self.assertEqual(validate_region("us-east-1"), "us-east-1")
        self.assertEqual(validate_positive_price("2500"), "2500.00")
        self.assertEqual(validate_positive_price("100000000"), "100000000.00")
        self.assertEqual(validate_offer_id(TEST_OFFER_ID), TEST_OFFER_ID)
        self.assertEqual(validate_delivery_option_id(TEST_DELIVERY_OPT_ID), TEST_DELIVERY_OPT_ID)
        self.assertEqual(
            parse_contract_price_specs(["P12M=24000", "P1M=2500.00"]),
            [("P1M", "2500.00"), ("P12M", "24000.00")],
        )

    def test_build_changeset_builds_saas_contract_with_constraints_and_delivery_modes(self):
        cs = build_changeset(
            fulfillment_url="https://fs.runixcloud.io/marketplace/register",
            contract_rates=DEFAULT_CONTRACT_RATES,
            test_accounts=["210987654321"],
        )
        self.assertEqual(cs["Catalog"], CATALOG)
        self.assertEqual(
            [c["ChangeType"] for c in cs["ChangeSet"]],
            [
                "UpdateInformation",
                "AddDeliveryOptions",
                "AddDimensions",
                "UpdateTargeting",
            ],
        )
        # AddDeliveryOptions omits Id
        self.assertNotIn("Id", cs["ChangeSet"][1]["DetailsDocument"]["DeliveryOptions"][0])

        # UpdateDeliveryOptions requires do-... Id
        with self.assertRaises(MarketplaceSubmitError):
            build_changeset(delivery_change_type="UpdateDeliveryOptions")
        with self.assertRaises(MarketplaceSubmitError):
            build_changeset(
                delivery_change_type="AddDeliveryOptions",
                delivery_option_id=TEST_DELIVERY_OPT_ID,
            )
        cs_upd = build_changeset(
            delivery_change_type="UpdateDeliveryOptions",
            delivery_option_id=TEST_DELIVERY_OPT_ID,
            dimension_change_type="UpdateDimensions",
        )
        self.assertEqual(cs_upd["ChangeSet"][1]["ChangeType"], "UpdateDeliveryOptions")
        self.assertEqual(
            cs_upd["ChangeSet"][1]["DetailsDocument"]["DeliveryOptions"][0]["Id"],
            TEST_DELIVERY_OPT_ID,
        )
        self.assertEqual(cs_upd["ChangeSet"][2]["ChangeType"], "UpdateDimensions")
        self.assertNotIn("Unit", cs_upd["ChangeSet"][2]["DetailsDocument"][0])

        dim = cs["ChangeSet"][2]["DetailsDocument"][0]
        self.assertEqual(dim["Key"], DEFAULT_DIMENSION_KEY)
        self.assertEqual(dim["Types"], ["Entitled"])
        self.assertEqual(dim["Unit"], "Units")

        draft = cs["OfferPricingDraft"]
        details = draft["DetailsDocument"]
        self.assertEqual(details["PricingModel"], PRICING_MODEL_CONTRACT)
        term = details["Terms"][0]
        self.assertEqual(term["Type"], "ConfigurableUpfrontPricingTerm")
        self.assertEqual(term["CurrencyCode"], "USD")
        self.assertEqual(
            term["RateCards"],
            [
                {
                    "Selector": {"Type": "Duration", "Value": "P1M"},
                    "Constraints": {
                        "MultipleDimensionSelection": "Allowed",
                        "QuantityConfiguration": "Allowed",
                    },
                    "RateCard": [{"DimensionKey": "managed_cluster", "Price": "2500.00"}],
                },
                {
                    "Selector": {"Type": "Duration", "Value": "P12M"},
                    "Constraints": {
                        "MultipleDimensionSelection": "Allowed",
                        "QuantityConfiguration": "Allowed",
                    },
                    "RateCard": [{"DimensionKey": "managed_cluster", "Price": "24000.00"}],
                },
            ],
        )

    def test_build_offer_pricing_and_visibility_changesets(self):
        offer_cs = build_offer_pricing_changeset(
            offer_id=TEST_OFFER_ID,
            contract_rates=[("P1M", "2500.00"), ("P12M", "24000.00")],
        )
        ch = offer_cs["ChangeSet"][0]
        self.assertEqual(ch["ChangeType"], "UpdatePricingTerms")
        self.assertEqual(ch["Entity"], {"Type": OFFER_ENTITY_TYPE, "Identifier": TEST_OFFER_ID})
        self.assertEqual(ch["DetailsDocument"]["PricingModel"], PRICING_MODEL_CONTRACT)
        self.assertEqual(
            ch["DetailsDocument"]["Terms"][0]["RateCards"][0]["Constraints"],
            {"MultipleDimensionSelection": "Allowed", "QuantityConfiguration": "Allowed"},
        )

        lim = build_visibility_changeset(product_id=DEFAULT_PRODUCT_ID, target_visibility="Limited")
        self.assertEqual(lim["ChangeSet"][0]["ChangeType"], "ReleaseProduct")
        self.assertEqual(lim["ChangeSet"][0]["DetailsDocument"], {})

        pub = build_visibility_changeset(product_id=DEFAULT_PRODUCT_ID, target_visibility="Public")
        self.assertEqual(pub["ChangeSet"][0]["ChangeType"], "UpdateVisibility")
        self.assertEqual(pub["ChangeSet"][0]["DetailsDocument"], {"TargetVisibility": "Public"})

    def test_apply_defense_in_depth_rejects_free_zero_missing_constraints_and_tampering(self):
        sts = boto3.client("sts", region_name="us-east-1")
        catalog = boto3.client("marketplace-catalog", region_name="us-east-1")

        # Refuses OfferPricingDraft on --apply
        with self.assertRaises(MarketplaceSubmitError):
            apply_changeset(
                sts,
                catalog,
                build_changeset(contract_rates=[("P12M", "24000.00")]),
                seller_account_id=TEST_SELLER_ACCOUNT,
                confirm_product_id=DEFAULT_PRODUCT_ID,
                approved_by_owner=True,
            )

        # Refuses both confirm_product_id and confirm_entity_id
        with self.assertRaises(MarketplaceSubmitError):
            apply_changeset(
                sts,
                catalog,
                build_changeset(),
                seller_account_id=TEST_SELLER_ACCOUNT,
                confirm_product_id=DEFAULT_PRODUCT_ID,
                confirm_entity_id=DEFAULT_PRODUCT_ID,
                approved_by_owner=True,
            )

        # Refuses tampered Free / $0.00 / missing or Disallowed Constraints / duplicate durations / forged identity
        for mutator in (
            lambda d: d.__setitem__("PricingModel", "Free"),
            lambda d: d["Terms"][0]["RateCards"][0]["RateCard"][0].__setitem__("Price", "0.00"),
            lambda d: d["Terms"][0]["RateCards"][0].pop("Constraints"),
            lambda d: d["Terms"][0]["RateCards"][0]["Constraints"].__setitem__("QuantityConfiguration", "Disallowed"),
            lambda d: d["Terms"][0]["RateCards"][0]["Constraints"].update(
                {"MultipleDimensionSelection": "Disallowed", "QuantityConfiguration": "Disallowed"}
            ),
            lambda d: d["Terms"][0]["RateCards"].append(dict(d["Terms"][0]["RateCards"][0])),
            lambda d: d["Terms"].append(dict(d["Terms"][0])),
        ):
            bad_offer = build_offer_pricing_changeset(offer_id=TEST_OFFER_ID)
            mutator(bad_offer["ChangeSet"][0]["DetailsDocument"])
            with self.assertRaises(MarketplaceSubmitError):
                apply_changeset(
                    sts,
                    catalog,
                    bad_offer,
                    seller_account_id=TEST_SELLER_ACCOUNT,
                    confirm_entity_id=TEST_OFFER_ID,
                    expected_entity_type=OFFER_ENTITY_TYPE,
                    approved_by_owner=True,
                )

        # Refuses forged verified_identity (root / wrong account) even if passed directly
        with self.assertRaises(MarketplaceSubmitError):
            apply_changeset(
                sts,
                catalog,
                build_changeset(),
                seller_account_id=TEST_SELLER_ACCOUNT,
                confirm_product_id=DEFAULT_PRODUCT_ID,
                approved_by_owner=True,
                verified_identity={"account": TEST_SELLER_ACCOUNT, "arn": f"arn:aws:iam::{TEST_SELLER_ACCOUNT}:root"},
            )

        # Refuses Restricted visibility & null PositiveTargeting cleanly (MarketplaceSubmitError, never AttributeError)
        bad_vis = build_visibility_changeset(product_id=DEFAULT_PRODUCT_ID, target_visibility="Public")
        bad_vis["ChangeSet"][0]["DetailsDocument"]["TargetVisibility"] = "Restricted"
        with self.assertRaises(MarketplaceSubmitError):
            apply_changeset(
                sts,
                catalog,
                bad_vis,
                seller_account_id=TEST_SELLER_ACCOUNT,
                confirm_product_id=DEFAULT_PRODUCT_ID,
                approved_by_owner=True,
            )

        bad_null_target = build_changeset(test_accounts=["210987654321"])
        bad_null_target["ChangeSet"][3]["DetailsDocument"]["PositiveTargeting"] = None
        with self.assertRaises(MarketplaceSubmitError):
            apply_changeset(
                sts,
                catalog,
                bad_null_target,
                seller_account_id=TEST_SELLER_ACCOUNT,
                confirm_product_id=DEFAULT_PRODUCT_ID,
                approved_by_owner=True,
            )

        # Refuses non-Entitled dimension directly injected
        bad_dim = build_changeset()
        bad_dim["ChangeSet"][2]["DetailsDocument"][0]["Types"] = ["Metered"]
        with self.assertRaises(MarketplaceSubmitError):
            apply_changeset(
                sts,
                catalog,
                bad_dim,
                seller_account_id=TEST_SELLER_ACCOUNT,
                confirm_product_id=DEFAULT_PRODUCT_ID,
                approved_by_owner=True,
            )

    def test_verify_offer_ownership_blocks_wrong_product_and_private_offers(self):
        catalog = boto3.client("marketplace-catalog", region_name="us-east-1")

        # Wrong product
        with Stubber(catalog) as stub:
            stub.add_response(
                "describe_entity",
                {
                    "EntityType": OFFER_ENTITY_TYPE,
                    "EntityIdentifier": f"{TEST_OFFER_ID}@1",
                    "Details": json.dumps({"ProductId": "prod-other123456", "State": "Draft", "Rules": []}),
                },
                {"Catalog": CATALOG, "EntityId": TEST_OFFER_ID},
            )
            with self.assertRaises(MarketplaceSubmitError):
                verify_offer_ownership(catalog, TEST_OFFER_ID, expected_product_id=DEFAULT_PRODUCT_ID)

        # Private Offer blocked unless allow_private_offer=True
        priv_details = json.dumps(
            {
                "ProductId": DEFAULT_PRODUCT_ID,
                "State": "Released",
                "Rules": [
                    {"Type": "TargetingRule", "PositiveTargeting": {"BuyerAccounts": ["222233334444"]}}
                ],
            }
        )
        with Stubber(catalog) as stub:
            stub.add_response(
                "describe_entity",
                {"EntityType": OFFER_ENTITY_TYPE, "EntityIdentifier": f"{TEST_OFFER_ID}@1", "Details": priv_details},
                {"Catalog": CATALOG, "EntityId": TEST_OFFER_ID},
            )
            with self.assertRaises(MarketplaceSubmitError):
                verify_offer_ownership(catalog, TEST_OFFER_ID, expected_product_id=DEFAULT_PRODUCT_ID)

        with Stubber(catalog) as stub:
            stub.add_response(
                "describe_entity",
                {"EntityType": OFFER_ENTITY_TYPE, "EntityIdentifier": f"{TEST_OFFER_ID}@1", "Details": priv_details},
                {"Catalog": CATALOG, "EntityId": TEST_OFFER_ID},
            )
            res = verify_offer_ownership(
                catalog, TEST_OFFER_ID, expected_product_id=DEFAULT_PRODUCT_ID, allow_private_offer=True
            )
            self.assertTrue(res["is_private_offer"])

    def test_inspect_paginates_offers_and_reports_targeting(self):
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
                "Targeting": {"PositiveTargeting": {"BuyerAccounts": ["222233334444"]}},
            }
        )
        with Stubber(catalog) as stub:
            stub.add_response(
                "describe_entity",
                {
                    "EntityType": ENTITY_TYPE,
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
            stub.add_response(
                "list_entities",
                {
                    "EntitySummaryList": [{"EntityId": TEST_OFFER_ID, "Name": "Offer 1", "Visibility": "Draft"}],
                    "NextToken": "page-2",
                },
                {
                    "Catalog": CATALOG,
                    "EntityType": "Offer",
                    "EntityTypeFilters": {"OfferFilters": {"ProductId": {"ValueList": [DEFAULT_PRODUCT_ID]}}},
                    "MaxResults": 20,
                },
            )
            stub.add_response(
                "list_entities",
                {
                    "EntitySummaryList": [{"EntityId": "offer-page200001", "Name": "Offer 2", "Visibility": "Public"}],
                },
                {
                    "Catalog": CATALOG,
                    "EntityType": "Offer",
                    "EntityTypeFilters": {"OfferFilters": {"ProductId": {"ValueList": [DEFAULT_PRODUCT_ID]}}},
                    "MaxResults": 20,
                    "NextToken": "page-2",
                },
            )
            report = inspect_product(catalog)
            self.assertEqual(report["targeting"], {"PositiveTargeting": {"BuyerAccounts": ["222233334444"]}})
            offers = inspect_offers(catalog)
            self.assertEqual([o["entity_id"] for o in offers], [TEST_OFFER_ID, "offer-page200001"])

    def test_cli_main_gates_before_aws_calls_and_executes_apply_offer_safely(self):
        # 1. --build-changeset succeeds with zero AWS calls
        out = io.StringIO()
        with mock.patch.object(ms, "_aws_client", side_effect=AssertionError("unexpected AWS call")):
            with redirect_stdout(out):
                rc = main(["--build-changeset", "--contract-price", "P1M=2500.00", "--contract-price", "P12M=24000.00"])
        self.assertEqual(rc, 0)
        parsed = json.loads(out.getvalue())
        self.assertEqual(parsed["ChangeSet"][1]["ChangeType"], "AddDeliveryOptions")
        self.assertIn("OfferPricingDraft", parsed)

        # 2. --apply-offer without --contract-price fails BEFORE touching AWS!
        err = io.StringIO()
        with mock.patch.object(ms, "_aws_client", side_effect=AssertionError("unexpected AWS call")):
            with redirect_stderr(err):
                rc = main([
                    "--apply-offer",
                    "--seller-account", TEST_SELLER_ACCOUNT,
                    "--offer-id", TEST_OFFER_ID,
                    "--confirm-offer-id", TEST_OFFER_ID,
                    "--approved-by-owner",
                ])
        self.assertEqual(rc, 2)
        self.assertIn("explicit --contract-price", err.getvalue())

        # 3. Cross-mode flag rejected cleanly before touching AWS
        err = io.StringIO()
        with mock.patch.object(ms, "_aws_client", side_effect=AssertionError("unexpected AWS call")):
            with redirect_stderr(err):
                rc = main([
                    "--inspect",
                    "--seller-account", TEST_SELLER_ACCOUNT,
                    "--contract-price", "P1M=2500.00",
                ])
        self.assertEqual(rc, 2)
        self.assertIn("not valid with --inspect", err.getvalue())

        # 4. --apply with --contract-price fails BEFORE touching AWS
        err = io.StringIO()
        with mock.patch.object(ms, "_aws_client", side_effect=AssertionError("unexpected AWS call")):
            with redirect_stderr(err):
                rc = main([
                    "--apply",
                    "--seller-account", TEST_SELLER_ACCOUNT,
                    "--confirm-product-id", DEFAULT_PRODUCT_ID,
                    "--contract-price", "P12M=24000.00",
                    "--approved-by-owner",
                ])
        self.assertEqual(rc, 2)
        self.assertIn("OfferPricingDraft", err.getvalue())

        # 5. Full --apply-offer happy path calls STS ONCE, checks Offer ownership, submits StartChangeSet
        sts = boto3.client("sts", region_name="us-east-1")
        catalog = boto3.client("marketplace-catalog", region_name="us-east-1")
        expected_payload = build_offer_pricing_changeset(
            offer_id=TEST_OFFER_ID,
            contract_rates=[("P1M", "2500.00"), ("P12M", "24000.00")],
        )
        expected_token = compute_client_request_token(expected_payload)
        out = io.StringIO()
        with Stubber(sts) as sts_stub, Stubber(catalog) as cat_stub:
            sts_stub.add_response(
                "get_caller_identity",
                {
                    "Account": TEST_SELLER_ACCOUNT,
                    "Arn": f"arn:aws:iam::{TEST_SELLER_ACCOUNT}:user/runixfs-marketplace-ops",
                    "UserId": "AIDAEXAMPLE",
                },
            )
            cat_stub.add_response(
                "describe_entity",
                {
                    "EntityType": OFFER_ENTITY_TYPE,
                    "EntityIdentifier": f"{TEST_OFFER_ID}@1",
                    "Details": json.dumps({"ProductId": DEFAULT_PRODUCT_ID, "State": "Draft", "Rules": []}),
                },
                {"Catalog": CATALOG, "EntityId": TEST_OFFER_ID},
            )
            cat_stub.add_response(
                "start_change_set",
                {
                    "ChangeSetId": "cs-offer789",
                    "ChangeSetArn": f"arn:aws:aws-marketplace:us-east-1:{TEST_SELLER_ACCOUNT}:AWSMarketplace/ChangeSet/cs-offer789",
                },
                {
                    "Catalog": CATALOG,
                    "ChangeSetName": expected_payload["ChangeSetName"],
                    "ChangeSet": expected_payload["ChangeSet"],
                    "ClientRequestToken": expected_token,
                },
            )
            with mock.patch.object(
                ms, "_aws_client", side_effect=lambda svc, _r=ms.REQUIRED_REGION: sts if svc == "sts" else catalog
            ):
                with redirect_stdout(out):
                    rc = main([
                        "--apply-offer",
                        "--seller-account", TEST_SELLER_ACCOUNT,
                        "--product-id", DEFAULT_PRODUCT_ID,
                        "--offer-id", TEST_OFFER_ID,
                        "--confirm-offer-id", TEST_OFFER_ID,
                        "--contract-price", "P1M=2500.00",
                        "--contract-price", "P12M=24000.00",
                        "--approved-by-owner",
                    ])
        self.assertEqual(rc, 0)
        res = json.loads(out.getvalue())
        self.assertEqual(res["change_set_id"], "cs-offer789")
        self.assertEqual(res["client_request_token"], expected_token)


if __name__ == "__main__":
    unittest.main()
