"""AWS Marketplace Catalog inspector & ChangeSet builder for Runix FS Cloud Service.

Targets ONLY an existing Staging SaaS Contract product (configured via
`RUNIX_MARKETPLACE_SELLER_ACCOUNT` / `--seller-account` and `--product-id`)
and its linked Offer entity (`Offer@1.0`) in the AWS Marketplace Catalog (`us-east-1`).

Hard safety gates:
- Requires a positive-allowlist non-root IAM/STS identity ARN in the exact 12-digit
  Marketplace seller account and disables AWS endpoint URL env overrides.
- Pins region strictly to `us-east-1` (AWS Marketplace Catalog API endpoint).
- Never creates a duplicate Marketplace product; re-validates `Catalog`, `ChangeType`
  allowlists, `Entity.Type`/`Entity.Identifier`, and full `DetailsDocument` invariants
  (including `PricingModel == "Contract"`, `Constraints`, `Entitled` dimensions,
  delivery option IDs, and strictly positive monotonic USD prices <= $100M) inside
  `apply_changeset` BEFORE calling AWS.
- `--apply-offer` requires explicit `--contract-price` (never falls back to hardcoded
  rates) AND verifies live via `describe_entity` that the Offer belongs to `--product-id`
  and is NOT a buyer-targeted Private Offer (unless `--allow-private-offer` is passed).
- Uses deterministic `ClientRequestToken` computed over the exact normalized changes sent.
- Refuses non-HTTPS fulfillment URLs, ports, query/fragment, single-label hosts, and
  hyphenated hostnames.
- Refuses to silently drop `OfferPricingDraft` when `--apply` is called with
  `--contract-price`.
- `--apply` and `--apply-offer` validate ALL local safety gates BEFORE making any AWS
  network call and require BOTH `--confirm-product-id` / `--confirm-offer-id` AND
  `--approved-by-owner`.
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
from botocore.config import Config
from botocore.exceptions import BotoCoreError, ClientError

REQUIRED_REGION = "us-east-1"
DEFAULT_PRODUCT_ID = os.environ.get("RUNIX_MARKETPLACE_PRODUCT_ID", "prod-xw6kihs3wveu2")
DEFAULT_PRODUCT_CODE = os.environ.get("RUNIX_MARKETPLACE_PRODUCT_CODE", "m9i25gk20n1l4tvuild27fwd")
CATALOG = "AWSMarketplace"
ENTITY_TYPE = "SaaSProduct@1.0"
OFFER_ENTITY_TYPE = "Offer@1.0"
PRICING_MODEL_CONTRACT = "Contract"
DEFAULT_DIMENSION_KEY = "managed_cluster"
DEFAULT_DIMENSION_NAME = "Runix FS Enterprise Cluster"
DEFAULT_DIMENSION_DESCRIPTION = (
    "Prepaid BYOC enterprise cluster entitlement for Runix FS deployed in your "
    "AWS VPC with multi-tenant isolation, TLS/mTLS, hard quotas, and Runix support."
)
DEFAULT_DIMENSION_CHANGE_TYPE = "AddDimensions"
ALLOWED_DIMENSION_CHANGE_TYPES = frozenset({"AddDimensions", "UpdateDimensions"})
DEFAULT_DELIVERY_CHANGE_TYPE = "AddDeliveryOptions"
ALLOWED_DELIVERY_CHANGE_TYPES = frozenset({"AddDeliveryOptions", "UpdateDeliveryOptions"})
ALLOWED_PRODUCT_CHANGE_TYPES = frozenset({
    "UpdateInformation",
    "AddDeliveryOptions",
    "UpdateDeliveryOptions",
    "AddDimensions",
    "UpdateDimensions",
    "UpdateTargeting",
    "ReleaseProduct",
    "UpdateVisibility",
})
ALLOWED_OFFER_CHANGE_TYPES = frozenset({"UpdatePricingTerms"})
ALLOWED_CONTRACT_DURATIONS = ("P1M", "P12M", "P24M", "P36M")
ALLOWED_CONSTRAINT_VALUES = frozenset({"Allowed", "Disallowed"})
DEFAULT_CONTRACT_RATES = (("P1M", "2500.00"), ("P12M", "24000.00"))
DEFAULT_FULFILLMENT_URL = "https://fs.runixcloud.io/marketplace/register"
MAX_CONTRACT_PRICE_USD = Decimal("100000000.00")
MAX_BUYER_TARGETING_ACCOUNTS = 100
MAX_FULFILLMENT_URL_LEN = 2048
MAX_OFFER_PAGES = 50


class MarketplaceSubmitError(ValueError):
    pass


def _aws_client(service_name: str, region: str = REQUIRED_REGION):
    validate_region(region)
    return boto3.client(
        service_name,
        region_name=region,
        config=Config(
            connect_timeout=5,
            read_timeout=15,
            retries={"mode": "standard", "total_max_attempts": 2},
            ignore_configured_endpoint_urls=True,
        ),
    )


def validate_account_id(account_id: str, label: str = "AWS account ID") -> str:
    val = (account_id or "").strip() if isinstance(account_id, str) else ""
    if not re.fullmatch(r"[0-9]{12}", val):
        raise MarketplaceSubmitError(
            f"Invalid 12-digit {label}: {account_id!r}. "
            "Set RUNIX_MARKETPLACE_SELLER_ACCOUNT or pass --seller-account."
        )
    return val


def validate_product_id(product_id: str) -> str:
    if not isinstance(product_id, str) or not re.fullmatch(r"prod-[A-Za-z0-9]{8,32}", product_id):
        raise MarketplaceSubmitError(f"Invalid existing Marketplace product ID '{product_id}'")
    return product_id


def validate_offer_id(offer_id: str) -> str:
    if not isinstance(offer_id, str) or not re.fullmatch(r"offer-[A-Za-z0-9]{8,32}", offer_id):
        raise MarketplaceSubmitError(f"Invalid existing Marketplace offer ID '{offer_id}'")
    return offer_id


def validate_delivery_option_id(delivery_option_id: str) -> str:
    if not isinstance(delivery_option_id, str) or not re.fullmatch(
        r"do-[A-Za-z0-9]{1,33}", delivery_option_id
    ):
        raise MarketplaceSubmitError(
            f"Invalid Marketplace delivery option ID '{delivery_option_id}' (expected do-...)"
        )
    return delivery_option_id


def validate_dimension_key(dimension_key: str) -> str:
    if not isinstance(dimension_key, str) or not re.fullmatch(r"[A-Za-z][A-Za-z0-9_]{1,63}", dimension_key):
        raise MarketplaceSubmitError(f"Invalid Marketplace dimension key '{dimension_key}'")
    return dimension_key


def validate_region(region: str) -> str:
    if region != REQUIRED_REGION:
        raise MarketplaceSubmitError(
            f"AWS Marketplace Catalog API requires region '{REQUIRED_REGION}', got '{region}'"
        )
    return region


def _validate_identity_dict(identity, expected_account: str) -> dict:
    expected = validate_account_id(expected_account, "Marketplace seller account ID")
    if not isinstance(identity, dict):
        raise MarketplaceSubmitError("Verified seller identity must be a mapping")
    account = identity.get("account", identity.get("Account", ""))
    arn = identity.get("arn", identity.get("Arn", ""))
    if account != expected:
        raise MarketplaceSubmitError(
            f"Wrong AWS account: got '{account}', expected Marketplace seller '{expected}'"
        )
    allowed_arn_re = rf"^arn:aws:(iam|sts)::{expected}:(user|assumed-role|federated-user)/.+$"
    if not isinstance(arn, str) or not re.fullmatch(allowed_arn_re, arn):
        raise MarketplaceSubmitError(
            f"Refusing to run AWS Marketplace operations with non-IAM/root credentials ({arn!r}); "
            f"use a least-privilege IAM user or assumed role in seller account {expected}"
        )
    return {"account": account, "arn": arn, "user_id": identity.get("user_id", identity.get("UserId", ""))}


def validate_seller_identity(sts_client, expected_account: str) -> dict:
    """Verify positive-allowlist non-root IAM/STS identity in the exact Marketplace seller account."""
    expected = validate_account_id(expected_account, "Marketplace seller account ID")
    ident = sts_client.get_caller_identity()
    return _validate_identity_dict(ident, expected)


def validate_fulfillment_url(url: str) -> str:
    if not isinstance(url, str) or not url or len(url) > MAX_FULFILLMENT_URL_LEN:
        raise MarketplaceSubmitError(
            f"Fulfillment URL must be a non-empty string up to {MAX_FULFILLMENT_URL_LEN} characters"
        )
    if "?" in url or "#" in url or any(ch.isspace() for ch in url):
        raise MarketplaceSubmitError(
            "Fulfillment URL must not contain query strings, fragments, or whitespace"
        )
    parsed = urlsplit(url)
    try:
        port = parsed.port
    except ValueError:
        raise MarketplaceSubmitError("Fulfillment URL contains an invalid port") from None
    if (
        parsed.scheme != "https"
        or not parsed.hostname
        or "." not in parsed.hostname
        or port is not None
        or parsed.username
        or parsed.password
        or not parsed.path
        or parsed.path == "/"
    ):
        raise MarketplaceSubmitError(
            "Fulfillment URL must be an explicit HTTPS URL with a multi-label host, no port, "
            "and a registration path"
        )
    if "-" in parsed.hostname:
        raise MarketplaceSubmitError(
            f"Domain hostname '{parsed.hostname}' must not contain hyphens"
        )
    return url


def validate_positive_price(price_str: str) -> str:
    if not isinstance(price_str, str) or not price_str.strip():
        raise MarketplaceSubmitError(f"Invalid decimal price: {price_str!r}")
    try:
        dec = Decimal(price_str.strip())
    except (InvalidOperation, TypeError):
        raise MarketplaceSubmitError(f"Invalid decimal price: {price_str!r}") from None
    if not dec.is_finite() or dec <= Decimal("0"):
        raise MarketplaceSubmitError(
            "Price must be strictly > 0 (all-zero AWS Marketplace SaaS pricing "
            "permanently locks the listing as Free)"
        )
    if dec > MAX_CONTRACT_PRICE_USD:
        raise MarketplaceSubmitError(
            f"Contract USD price exceeds AWS Marketplace limit ({MAX_CONTRACT_PRICE_USD}): {price_str!r}"
        )
    try:
        quantized = dec.quantize(Decimal("0.01"))
    except InvalidOperation:
        raise MarketplaceSubmitError(f"Contract USD price out of decimal range: {price_str!r}") from None
    if quantized != dec:
        raise MarketplaceSubmitError(
            f"Contract USD price must have at most 2 decimal places, got {price_str!r}"
        )
    return format(quantized, "f")


def parse_contract_price_specs(specs: list[str]) -> list[tuple[str, str]]:
    """Parse repeatable CLI `--contract-price DURATION=USD` arguments."""
    parsed: list[tuple[str, str]] = []
    for raw in specs:
        if not isinstance(raw, str) or "=" not in raw:
            raise MarketplaceSubmitError(
                f"Invalid --contract-price spec {raw!r}; expected DURATION=USD (e.g. P12M=24000.00)"
            )
        dur, price = raw.split("=", 1)
        parsed.append((dur.strip().upper(), price.strip()))
    return validate_contract_rates(parsed)


def validate_contract_rates(
    rates: list[tuple[str, str]] | tuple[tuple[str, str], ...] | dict[str, str],
) -> list[tuple[str, str]]:
    items = list(rates.items()) if isinstance(rates, dict) else list(rates)
    if not items:
        raise MarketplaceSubmitError("At least one SaaS Contract duration rate is required")
    seen: set[str] = set()
    clean: list[tuple[str, str]] = []
    for duration, price in items:
        dur = duration.strip().upper() if isinstance(duration, str) else ""
        if dur not in ALLOWED_CONTRACT_DURATIONS:
            raise MarketplaceSubmitError(
                f"Unsupported contract duration {duration!r}; "
                f"expected one of {', '.join(ALLOWED_CONTRACT_DURATIONS)}"
            )
        if dur in seen:
            raise MarketplaceSubmitError(f"Duplicate contract duration {dur!r}")
        seen.add(dur)
        clean.append((dur, validate_positive_price(price)))
    order = {d: idx for idx, d in enumerate(ALLOWED_CONTRACT_DURATIONS)}
    clean.sort(key=lambda pair: order[pair[0]])
    # Enforce strict monotonic increasing total contract price across longer durations
    # so swapped P1M/P12M rates cannot accidentally underprice annual contracts.
    for (prev_dur, prev_price), (cur_dur, cur_price) in zip(clean, clean[1:]):
        if Decimal(cur_price) <= Decimal(prev_price):
            raise MarketplaceSubmitError(
                f"Contract price for longer duration {cur_dur} (${cur_price}) must be strictly "
                f"greater than shorter duration {prev_dur} (${prev_price})"
            )
    return clean


def validate_aws_account_list(accounts: list[str]) -> list[str]:
    clean = []
    for acc in accounts:
        val = validate_account_id(acc, "buyer test account ID")
        if val not in clean:
            clean.append(val)
    if len(clean) > MAX_BUYER_TARGETING_ACCOUNTS:
        raise MarketplaceSubmitError(
            f"Targeting BuyerAccounts exceeds AWS limit of {MAX_BUYER_TARGETING_ACCOUNTS} accounts"
        )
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


def build_contract_pricing_details(
    *,
    dimension_key: str = DEFAULT_DIMENSION_KEY,
    contract_rates: list[tuple[str, str]] | tuple[tuple[str, str], ...] | dict[str, str] = DEFAULT_CONTRACT_RATES,
    allow_quantity_configuration: bool = True,
) -> dict:
    """Build AWS Marketplace Offer@1.0 UpdatePricingTerms DetailsDocument for SaaS Contract."""
    dim = validate_dimension_key(dimension_key)
    validated_rates = validate_contract_rates(contract_rates)
    # AWS currently requires MultipleDimensionSelection and QuantityConfiguration to match.
    # "Allowed" enables buyer-selectable cluster quantities matching ContractGateway's IntegerValue.
    constraint_val = "Allowed" if allow_quantity_configuration else "Disallowed"
    return {
        "PricingModel": PRICING_MODEL_CONTRACT,
        "Terms": [
            {
                "Type": "ConfigurableUpfrontPricingTerm",
                "CurrencyCode": "USD",
                "RateCards": [
                    {
                        "Selector": {
                            "Type": "Duration",
                            "Value": duration,
                        },
                        "Constraints": {
                            "MultipleDimensionSelection": constraint_val,
                            "QuantityConfiguration": constraint_val,
                        },
                        "RateCard": [
                            {
                                "DimensionKey": dim,
                                "Price": price,
                            }
                        ],
                    }
                    for duration, price in validated_rates
                ],
            }
        ],
    }


def _validate_pricing_terms_document(details: dict) -> None:
    """Defense-in-depth re-validation of Offer@1.0 UpdatePricingTerms DetailsDocument."""
    if not isinstance(details, dict):
        raise MarketplaceSubmitError("UpdatePricingTerms DetailsDocument must be a JSON object")
    if details.get("PricingModel") != PRICING_MODEL_CONTRACT:
        raise MarketplaceSubmitError(
            f"Refusing non-Contract PricingModel {details.get('PricingModel')!r}; expected 'Contract'"
        )
    terms = details.get("Terms")
    if not isinstance(terms, list) or len(terms) != 1:
        raise MarketplaceSubmitError(
            "UpdatePricingTerms requires exactly one ConfigurableUpfrontPricingTerm"
        )
    for term in terms:
        if not isinstance(term, dict) or term.get("Type") != "ConfigurableUpfrontPricingTerm":
            raise MarketplaceSubmitError(
                "Only ConfigurableUpfrontPricingTerm is allowed for SaaS Contract pricing"
            )
        if term.get("CurrencyCode") != "USD":
            raise MarketplaceSubmitError(
                f"Expected CurrencyCode 'USD', got {term.get('CurrencyCode')!r}"
            )
        rate_cards = term.get("RateCards")
        if not isinstance(rate_cards, list) or not rate_cards:
            raise MarketplaceSubmitError("ConfigurableUpfrontPricingTerm requires non-empty RateCards")
        seen_durations: set[str] = set()
        by_dim: dict[str, list[tuple[str, str]]] = {}
        for rc in rate_cards:
            if not isinstance(rc, dict):
                raise MarketplaceSubmitError("Malformed RateCards entry")
            selector = rc.get("Selector")
            if not isinstance(selector, dict) or selector.get("Type") != "Duration":
                raise MarketplaceSubmitError("RateCard Selector must have Type 'Duration'")
            duration = selector.get("Value")
            if not isinstance(duration, str) or duration not in ALLOWED_CONTRACT_DURATIONS:
                raise MarketplaceSubmitError(f"Unsupported RateCard Duration {duration!r}")
            if duration in seen_durations:
                raise MarketplaceSubmitError(f"Duplicate RateCard Duration {duration!r}")
            seen_durations.add(duration)
            constraints = rc.get("Constraints")
            if not isinstance(constraints, dict):
                raise MarketplaceSubmitError("RateCard requires AWS Constraints object")
            mds = constraints.get("MultipleDimensionSelection")
            qc = constraints.get("QuantityConfiguration")
            # ContractGateway requires IntegerValue entitlements, which requires Allowed quantity configuration.
            if mds != "Allowed" or qc != "Allowed":
                raise MarketplaceSubmitError(
                    "RateCard Constraints must set MultipleDimensionSelection and "
                    "QuantityConfiguration to 'Allowed' for integer cluster entitlements"
                )
            items = rc.get("RateCard")
            if not isinstance(items, list) or not items:
                raise MarketplaceSubmitError("RateCard must contain at least one dimension rate")
            for item in items:
                if not isinstance(item, dict):
                    raise MarketplaceSubmitError("Malformed RateCard dimension entry")
                dim_key = validate_dimension_key(item.get("DimensionKey", ""))
                price = validate_positive_price(item.get("Price", ""))
                by_dim.setdefault(dim_key, []).append((duration, price))
        for pairs in by_dim.values():
            validate_contract_rates(pairs)


def _validate_change_entry(change_type: str, details, expected_entity_type: str) -> None:
    """Defense-in-depth validation of every ChangeType and DetailsDocument before submission."""
    allowed = (
        ALLOWED_PRODUCT_CHANGE_TYPES
        if expected_entity_type == ENTITY_TYPE
        else ALLOWED_OFFER_CHANGE_TYPES
    )
    if change_type not in allowed:
        raise MarketplaceSubmitError(
            f"ChangeType {change_type!r} is not allowed for {expected_entity_type}"
        )
    if change_type == "UpdatePricingTerms":
        _validate_pricing_terms_document(details)
    elif change_type in ALLOWED_DIMENSION_CHANGE_TYPES:
        if not isinstance(details, list) or not details:
            raise MarketplaceSubmitError(f"{change_type} requires a non-empty list of dimensions")
        for dim in details:
            if not isinstance(dim, dict):
                raise MarketplaceSubmitError("Malformed dimension entry")
            validate_dimension_key(dim.get("Key", ""))
            if dim.get("Types") != ["Entitled"]:
                raise MarketplaceSubmitError(
                    f"SaaS Contract dimension must use Types=['Entitled'], got {dim.get('Types')!r}"
                )
            if change_type == "AddDimensions":
                if dim.get("Unit") != "Units":
                    raise MarketplaceSubmitError("AddDimensions requires Unit='Units'")
            elif "Unit" in dim:
                raise MarketplaceSubmitError("UpdateDimensions must omit immutable Unit field")
    elif change_type in ALLOWED_DELIVERY_CHANGE_TYPES:
        if not isinstance(details, dict):
            raise MarketplaceSubmitError(f"{change_type} DetailsDocument must be an object")
        opts = details.get("DeliveryOptions")
        if not isinstance(opts, list) or not opts:
            raise MarketplaceSubmitError(f"{change_type} requires non-empty DeliveryOptions")
        for opt in opts:
            if not isinstance(opt, dict):
                raise MarketplaceSubmitError("Malformed delivery option entry")
            if change_type == "UpdateDeliveryOptions":
                validate_delivery_option_id(opt.get("Id", ""))
            elif "Id" in opt:
                raise MarketplaceSubmitError("AddDeliveryOptions must not include Id")
            opt_details = opt.get("Details")
            saas_details = opt_details.get("SaaSUrlDeliveryOptionDetails") if isinstance(opt_details, dict) else None
            url = saas_details.get("FulfillmentUrl", "") if isinstance(saas_details, dict) else ""
            validate_fulfillment_url(url)
    elif change_type == "UpdateTargeting":
        if not isinstance(details, dict):
            raise MarketplaceSubmitError("UpdateTargeting DetailsDocument must be an object")
        pt = details.get("PositiveTargeting")
        accts = pt.get("BuyerAccounts") if isinstance(pt, dict) else None
        if not isinstance(accts, list) or not accts:
            raise MarketplaceSubmitError("UpdateTargeting requires non-empty BuyerAccounts")
        validate_aws_account_list(accts)
    elif change_type == "ReleaseProduct":
        if details != {}:
            raise MarketplaceSubmitError("ReleaseProduct DetailsDocument must be an empty object {}")
    elif change_type == "UpdateVisibility":
        if not isinstance(details, dict) or details.get("TargetVisibility") not in {"Limited", "Public"}:
            raise MarketplaceSubmitError(
                "UpdateVisibility DetailsDocument must set TargetVisibility to 'Limited' or 'Public'"
            )


def build_changeset(
    *,
    fulfillment_url: str = DEFAULT_FULFILLMENT_URL,
    contract_rates: list[tuple[str, str]] | tuple[tuple[str, str], ...] | dict[str, str] | None = None,
    test_accounts: list[str] | None = None,
    product_id: str = DEFAULT_PRODUCT_ID,
    dimension_key: str = DEFAULT_DIMENSION_KEY,
    dimension_name: str = DEFAULT_DIMENSION_NAME,
    dimension_description: str = DEFAULT_DIMENSION_DESCRIPTION,
    dimension_change_type: str = DEFAULT_DIMENSION_CHANGE_TYPE,
    delivery_change_type: str = DEFAULT_DELIVERY_CHANGE_TYPE,
    delivery_option_id: str | None = None,
    support_email: str = "sales@runixcloud.io",
) -> dict:
    """Build a validated AWS Marketplace Catalog SaaS Contract ChangeSet for an existing SaaSProduct@1.0."""
    validate_product_id(product_id)
    dim = validate_dimension_key(dimension_key)
    if dimension_change_type not in ALLOWED_DIMENSION_CHANGE_TYPES:
        raise MarketplaceSubmitError(
            f"Unsupported dimension_change_type {dimension_change_type!r}; "
            f"expected one of {sorted(ALLOWED_DIMENSION_CHANGE_TYPES)}"
        )
    if delivery_change_type not in ALLOWED_DELIVERY_CHANGE_TYPES:
        raise MarketplaceSubmitError(
            f"Unsupported delivery_change_type {delivery_change_type!r}; "
            f"expected one of {sorted(ALLOWED_DELIVERY_CHANGE_TYPES)}"
        )
    if delivery_change_type == "UpdateDeliveryOptions":
        validated_do_id = validate_delivery_option_id(delivery_option_id or "")
    else:
        if delivery_option_id:
            raise MarketplaceSubmitError(
                "--delivery-option-id is only valid with --delivery-change-type UpdateDeliveryOptions"
            )
        validated_do_id = None

    url = validate_fulfillment_url(fulfillment_url)
    entity = {"Type": ENTITY_TYPE, "Identifier": product_id}

    dimension_doc = {
        "Key": dim,
        "Name": dimension_name,
        "Description": dimension_description,
        "Types": ["Entitled"],
    }
    if dimension_change_type == "AddDimensions":
        dimension_doc["Unit"] = "Units"

    delivery_option = {
        "Details": {
            "SaaSUrlDeliveryOptionDetails": {
                "FulfillmentUrl": url,
                "UsageInstructions": (
                    "After subscribing to a Runix FS SaaS Contract, complete "
                    "account registration at the fulfillment URL to verify your "
                    "AWS Marketplace entitlement, bind your Runix organization, "
                    "and receive your BYOC deployment package, scoped access "
                    "credentials, and onboarding support."
                ),
            }
        }
    }
    if validated_do_id is not None:
        delivery_option["Id"] = validated_do_id

    changes = [
        {
            "ChangeType": "UpdateInformation",
            "Entity": entity,
            "DetailsDocument": {
                "ProductTitle": "Runix FS Cloud Service",
                "ShortDescription": (
                    "BYOC enterprise distributed file system and multi-tier S3 cache "
                    "for AI training, inference, and Agent workspaces."
                ),
                "LongDescription": (
                    "Runix FS Cloud Service is an enterprise Bring-Your-Own-Cloud (BYOC) "
                    "distributed POSIX file system and multi-tier NVMe/memory cache over "
                    "Amazon S3, derived from Apache-2.0 Curvine (CNCF Sandbox). Each AWS "
                    "Marketplace SaaS Contract entitlement deploys into your AWS VPC with "
                    "1:1 S3 object key compatibility (zero lock-in), multi-tenant namespace "
                    "isolation, constant-time RPC/Web token authentication, optional TLS/mTLS "
                    "transport encryption, mount-table credential redaction, and enforced hard "
                    "byte/inode quotas. Contract entitlements are verified via AWS Marketplace "
                    "ResolveCustomer and GetEntitlements, with Private Offers available for "
                    "multi-cluster deployments."
                ),
                "Highlights": [
                    "BYOC multi-tier NVMe/memory cache and POSIX/CSI namespace over Amazon S3 with 1:1 key compatibility",
                    "Enterprise hardening: multi-tenant namespace isolation, hard byte/inode quotas, and redacted mount RPCs",
                    "Constant-time RPC/Web token auth, optional TLS/mTLS, and predictable AWS Marketplace SaaS Contract pricing",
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
                    f"Enterprise onboarding, BYOC deployment guidance, and commercial support via "
                    f"{support_email}. Documentation available at https://runixcloud.io/docs/fs."
                ),
            },
        },
        {
            "ChangeType": delivery_change_type,
            "Entity": entity,
            "DetailsDocument": {
                "DeliveryOptions": [delivery_option],
            },
        },
        {
            "ChangeType": dimension_change_type,
            "Entity": entity,
            "DetailsDocument": [dimension_doc],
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
        "ChangeSetName": f"RunixFS-SaaSContract-Update-{product_id}",
        "ChangeSet": changes,
    }
    if contract_rates is not None:
        summary["OfferPricingDraft"] = {
            "Note": (
                "Draft only — NOT submitted by SaaSProduct@1.0 ChangeSet. Apply to the "
                "linked Offer@1.0 entity via --build-offer-changeset / --apply-offer "
                "or in AWS Marketplace Partner Central before moving to Limited/Public."
            ),
            "EntityType": OFFER_ENTITY_TYPE,
            "ChangeType": "UpdatePricingTerms",
            "DetailsDocument": build_contract_pricing_details(
                dimension_key=dim,
                contract_rates=contract_rates,
            ),
        }
    return summary


def build_offer_pricing_changeset(
    *,
    offer_id: str,
    dimension_key: str = DEFAULT_DIMENSION_KEY,
    contract_rates: list[tuple[str, str]] | tuple[tuple[str, str], ...] | dict[str, str] = DEFAULT_CONTRACT_RATES,
) -> dict:
    """Build a validated AWS Marketplace Offer@1.0 SaaS Contract pricing ChangeSet."""
    validated_offer = validate_offer_id(offer_id)
    details = build_contract_pricing_details(
        dimension_key=dimension_key,
        contract_rates=contract_rates,
    )
    return {
        "Catalog": CATALOG,
        "ChangeSetName": f"RunixFS-SaaSContract-Pricing-{validated_offer}",
        "ChangeSet": [
            {
                "ChangeType": "UpdatePricingTerms",
                "Entity": {"Type": OFFER_ENTITY_TYPE, "Identifier": validated_offer},
                "DetailsDocument": details,
            }
        ],
    }


def build_visibility_changeset(
    *,
    product_id: str = DEFAULT_PRODUCT_ID,
    target_visibility: str = "Limited",
) -> dict:
    """Build a validated SaaSProduct@1.0 ReleaseProduct (Draft->Limited) or UpdateVisibility (Limited->Public)."""
    validate_product_id(product_id)
    entity = {"Type": ENTITY_TYPE, "Identifier": product_id}
    if target_visibility == "Limited":
        change = {
            "ChangeType": "ReleaseProduct",
            "Entity": entity,
            "DetailsDocument": {},
        }
    elif target_visibility == "Public":
        change = {
            "ChangeType": "UpdateVisibility",
            "Entity": entity,
            "DetailsDocument": {"TargetVisibility": "Public"},
        }
    else:
        raise MarketplaceSubmitError(
            f"Unsupported target_visibility {target_visibility!r}; expected 'Limited' or 'Public'"
        )
    return {
        "Catalog": CATALOG,
        "ChangeSetName": f"RunixFS-Visibility-{target_visibility}-{product_id}",
        "ChangeSet": [change],
    }


def inspect_product(catalog_client, product_id: str = DEFAULT_PRODUCT_ID) -> dict:
    """Read-only inspection of the target Marketplace SaaS product and recent ChangeSets."""
    validate_product_id(product_id)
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
        "targeting": details.get("Targeting"),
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


def inspect_offers(catalog_client, product_id: str = DEFAULT_PRODUCT_ID) -> list[dict]:
    """Read-only paginated listing of Offer entities linked to the target SaaS product."""
    validate_product_id(product_id)
    params = {
        "Catalog": CATALOG,
        "EntityType": "Offer",
        "EntityTypeFilters": {
            "OfferFilters": {
                "ProductId": {"ValueList": [product_id]},
            }
        },
        "MaxResults": 20,
    }
    offers: list[dict] = []
    seen_tokens: set[str] = set()
    for _ in range(MAX_OFFER_PAGES):
        resp = catalog_client.list_entities(**params)
        for item in resp.get("EntitySummaryList", []):
            offers.append(
                {
                    "entity_id": item.get("EntityId"),
                    "name": item.get("Name"),
                    "visibility": item.get("Visibility"),
                    "last_modified_date": item.get("LastModifiedDate"),
                    "offer_summary": item.get("OfferSummary"),
                }
            )
        next_token = resp.get("NextToken")
        if not next_token:
            return offers
        if next_token in seen_tokens:
            raise MarketplaceSubmitError("AWS Marketplace ListEntities pagination did not advance")
        seen_tokens.add(next_token)
        params["NextToken"] = next_token
    raise MarketplaceSubmitError("AWS Marketplace ListEntities exceeded pagination safety limit")


def verify_offer_ownership(
    catalog_client,
    offer_id: str,
    *,
    expected_product_id: str,
    allow_private_offer: bool = False,
) -> dict:
    """Verify live Offer@1.0 belongs to expected_product_id and guard against Private Offer overwrites."""
    validate_offer_id(offer_id)
    validate_product_id(expected_product_id)
    entity = catalog_client.describe_entity(Catalog=CATALOG, EntityId=offer_id)
    if entity.get("EntityType") != OFFER_ENTITY_TYPE:
        raise MarketplaceSubmitError(
            f"Entity {offer_id} has type {entity.get('EntityType')!r}; expected '{OFFER_ENTITY_TYPE}'"
        )
    raw_details = entity.get("Details")
    try:
        details = json.loads(raw_details) if isinstance(raw_details, str) else {}
    except ValueError:
        raise MarketplaceSubmitError(f"Malformed Offer details for {offer_id}") from None
    if not isinstance(details, dict):
        raise MarketplaceSubmitError(f"Malformed Offer details for {offer_id}")
    actual_product = details.get("ProductId")
    if actual_product != expected_product_id:
        raise MarketplaceSubmitError(
            f"Offer {offer_id} belongs to product {actual_product!r}, not expected {expected_product_id!r}"
        )
    rules = details.get("Rules")
    if rules is None:
        rules = []
    if not isinstance(rules, list):
        raise MarketplaceSubmitError(f"Malformed Offer rules for {offer_id}")
    is_private = bool(details.get("PreExistingAgreement"))
    for rule in rules:
        if not isinstance(rule, dict) or rule.get("Type") != "TargetingRule":
            continue
        pt = rule.get("PositiveTargeting")
        if isinstance(pt, dict) and bool(pt.get("BuyerAccounts")):
            is_private = True
            break
    if is_private and not allow_private_offer:
        raise MarketplaceSubmitError(
            f"Offer {offer_id} is a buyer-targeted Private Offer; refusing to overwrite without "
            "--allow-private-offer"
        )
    return {
        "offer_id": offer_id,
        "product_id": actual_product,
        "state": details.get("State"),
        "is_private_offer": is_private,
    }


def apply_changeset(
    sts_client,
    catalog_client,
    changeset_payload: dict,
    *,
    seller_account_id: str,
    confirm_product_id: str | None = None,
    confirm_entity_id: str | None = None,
    expected_entity_type: str = ENTITY_TYPE,
    approved_by_owner: bool,
    verified_identity: dict | None = None,
) -> dict:
    """Submit validated ChangeSet to AWS Marketplace Catalog after all hard gates pass."""
    if not approved_by_owner:
        raise MarketplaceSubmitError(
            "Live AWS Marketplace submission requires explicit --approved-by-owner confirmation"
        )
    if confirm_product_id is not None and confirm_entity_id is not None:
        raise MarketplaceSubmitError(
            "Pass only one of confirm_product_id or confirm_entity_id"
        )
    target_id = confirm_entity_id if confirm_entity_id is not None else (confirm_product_id or "")
    if expected_entity_type == ENTITY_TYPE:
        validate_product_id(target_id)
    elif expected_entity_type == OFFER_ENTITY_TYPE:
        validate_offer_id(target_id)
    else:
        raise MarketplaceSubmitError(f"Unsupported entity type '{expected_entity_type}'")

    if not isinstance(changeset_payload, dict):
        raise MarketplaceSubmitError("ChangeSet payload must be a JSON object")
    if "OfferPricingDraft" in changeset_payload:
        raise MarketplaceSubmitError(
            "Refusing to silently drop OfferPricingDraft during --apply: "
            "--contract-price builds a draft for the linked Offer@1.0 entity and is NOT "
            "applied by SaaSProduct@1.0 changes. Review with --build-changeset, then run "
            "--apply without --contract-price and submit pricing via --apply-offer."
        )
    if changeset_payload.get("Catalog") != CATALOG:
        raise MarketplaceSubmitError(
            f"Invalid Catalog '{changeset_payload.get('Catalog')}'; expected '{CATALOG}'"
        )
    change_set_name = changeset_payload.get("ChangeSetName")
    if not isinstance(change_set_name, str) or not change_set_name.strip():
        raise MarketplaceSubmitError("ChangeSetName must be a non-empty string")
    raw_changes = changeset_payload.get("ChangeSet")
    if not isinstance(raw_changes, list) or not raw_changes:
        raise MarketplaceSubmitError("ChangeSet must be a non-empty list")

    api_changes = []
    for ch in raw_changes:
        if not isinstance(ch, dict):
            raise MarketplaceSubmitError("Malformed change entry in ChangeSet")
        change_type = ch.get("ChangeType")
        if not isinstance(change_type, str) or not change_type:
            raise MarketplaceSubmitError("Change entry missing ChangeType")
        if "DetailsDocument" not in ch:
            raise MarketplaceSubmitError(f"Change entry '{change_type}' missing DetailsDocument")
        entity = ch.get("Entity")
        if (
            not isinstance(entity, dict)
            or entity.get("Type") != expected_entity_type
            or entity.get("Identifier") != target_id
        ):
            raise MarketplaceSubmitError(
                f"ChangeSet entry targets unexpected entity {entity!r}; "
                f"expected ({expected_entity_type}, {target_id})"
            )
        details_doc = ch["DetailsDocument"]
        _validate_change_entry(change_type, details_doc, expected_entity_type)
        api_changes.append(
            {
                "ChangeType": change_type,
                "Entity": {"Type": expected_entity_type, "Identifier": target_id},
                "DetailsDocument": details_doc,
            }
        )

    normalized_payload = {
        "Catalog": CATALOG,
        "ChangeSetName": change_set_name,
        "ChangeSet": api_changes,
    }
    token = compute_client_request_token(normalized_payload)
    identity = (
        _validate_identity_dict(verified_identity, seller_account_id)
        if verified_identity is not None
        else validate_seller_identity(sts_client, seller_account_id)
    )
    response = catalog_client.start_change_set(
        Catalog=CATALOG,
        ChangeSetName=change_set_name,
        ChangeSet=api_changes,
        ClientRequestToken=token,
    )
    return {
        "submitted_by": identity["arn"],
        "client_request_token": token,
        "change_set_id": response["ChangeSetId"],
        "change_set_arn": response["ChangeSetArn"],
    }


def _reject_disallowed_flags(mode: str, disallowed: list[tuple[str, bool]]) -> None:
    present = [flag for flag, is_set in disallowed if is_set]
    if present:
        raise MarketplaceSubmitError(
            f"Flags {', '.join(present)} are not valid with {mode}"
        )


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        description="Inspect or submit validated AWS Marketplace SaaS Contract updates for Runix FS."
    )
    parser.add_argument("--region", default=REQUIRED_REGION)
    parser.add_argument(
        "--seller-account",
        default=os.environ.get("RUNIX_MARKETPLACE_SELLER_ACCOUNT", ""),
        help="12-digit AWS Marketplace seller account ID (or env RUNIX_MARKETPLACE_SELLER_ACCOUNT)",
    )
    parser.add_argument("--product-id", default=DEFAULT_PRODUCT_ID)
    parser.add_argument("--offer-id", default="")
    parser.add_argument("--dimension-key", default=DEFAULT_DIMENSION_KEY)
    parser.add_argument(
        "--dimension-change-type",
        choices=("AddDimensions", "UpdateDimensions"),
        default=DEFAULT_DIMENSION_CHANGE_TYPE,
    )
    parser.add_argument(
        "--delivery-change-type",
        choices=("AddDeliveryOptions", "UpdateDeliveryOptions"),
        default=DEFAULT_DELIVERY_CHANGE_TYPE,
    )
    parser.add_argument("--delivery-option-id", default=None)
    parser.add_argument("--inspect", action="store_true", help="Read-only inspect target product and linked offers")
    parser.add_argument("--build-changeset", action="store_true", help="Print validated SaaSProduct@1.0 ChangeSet JSON")
    parser.add_argument("--build-offer-changeset", action="store_true", help="Print validated Offer@1.0 Contract pricing ChangeSet JSON")
    parser.add_argument(
        "--build-visibility-changeset",
        choices=("Limited", "Public"),
        default=None,
        help="Print validated ReleaseProduct (Limited) or UpdateVisibility (Public) ChangeSet JSON",
    )
    parser.add_argument("--apply", action="store_true", help="Submit SaaSProduct@1.0 ChangeSet to AWS Marketplace")
    parser.add_argument("--apply-offer", action="store_true", help="Submit Offer@1.0 Contract pricing ChangeSet to AWS Marketplace")
    parser.add_argument("--fulfillment-url", default=DEFAULT_FULFILLMENT_URL)
    parser.add_argument(
        "--contract-price",
        action="append",
        default=[],
        help="Repeatable SaaS Contract price in DURATION=USD format (e.g. P1M=2500.00 P12M=24000.00)",
    )
    parser.add_argument("--test-account", action="append", default=[])
    parser.add_argument("--confirm-product-id", default="")
    parser.add_argument("--confirm-offer-id", default="")
    parser.add_argument("--approved-by-owner", action="store_true")
    parser.add_argument(
        "--allow-private-offer",
        action="store_true",
        help="Explicitly allow --apply-offer to target a buyer-targeted Private Offer",
    )
    args = parser.parse_args(argv)

    modes = [
        args.inspect,
        args.build_changeset,
        args.build_offer_changeset,
        bool(args.build_visibility_changeset),
        args.apply,
        args.apply_offer,
    ]
    if sum(bool(m) for m in modes) != 1:
        parser.error(
            "Specify exactly one of --inspect, --build-changeset, --build-offer-changeset, "
            "--build-visibility-changeset, --apply, or --apply-offer"
        )

    try:
        validate_region(args.region)
        non_default_url = args.fulfillment_url != DEFAULT_FULFILLMENT_URL
        non_default_dim_ct = args.dimension_change_type != DEFAULT_DIMENSION_CHANGE_TYPE
        non_default_del_ct = args.delivery_change_type != DEFAULT_DELIVERY_CHANGE_TYPE

        if args.build_changeset:
            _reject_disallowed_flags(
                "--build-changeset",
                [
                    ("--offer-id", bool(args.offer_id)),
                    ("--confirm-offer-id", bool(args.confirm_offer_id)),
                    ("--allow-private-offer", args.allow_private_offer),
                ],
            )
            rates = parse_contract_price_specs(args.contract_price) if args.contract_price else None
            payload = build_changeset(
                fulfillment_url=args.fulfillment_url,
                contract_rates=rates,
                test_accounts=args.test_account or None,
                product_id=args.product_id,
                dimension_key=args.dimension_key,
                dimension_change_type=args.dimension_change_type,
                delivery_change_type=args.delivery_change_type,
                delivery_option_id=args.delivery_option_id,
            )
            print(json.dumps(payload, indent=2, sort_keys=True))
            return 0

        if args.build_offer_changeset:
            _reject_disallowed_flags(
                "--build-offer-changeset",
                [
                    ("--fulfillment-url", non_default_url),
                    ("--test-account", bool(args.test_account)),
                    ("--dimension-change-type", non_default_dim_ct),
                    ("--delivery-change-type", non_default_del_ct),
                    ("--delivery-option-id", bool(args.delivery_option_id)),
                    ("--confirm-product-id", bool(args.confirm_product_id)),
                ],
            )
            rates = (
                parse_contract_price_specs(args.contract_price)
                if args.contract_price
                else list(DEFAULT_CONTRACT_RATES)
            )
            payload = build_offer_pricing_changeset(
                offer_id=args.offer_id,
                dimension_key=args.dimension_key,
                contract_rates=rates,
            )
            print(json.dumps(payload, indent=2, sort_keys=True))
            return 0

        if args.build_visibility_changeset:
            _reject_disallowed_flags(
                "--build-visibility-changeset",
                [
                    ("--offer-id", bool(args.offer_id)),
                    ("--contract-price", bool(args.contract_price)),
                    ("--fulfillment-url", non_default_url),
                    ("--test-account", bool(args.test_account)),
                    ("--dimension-change-type", non_default_dim_ct),
                    ("--delivery-change-type", non_default_del_ct),
                    ("--delivery-option-id", bool(args.delivery_option_id)),
                    ("--allow-private-offer", args.allow_private_offer),
                ],
            )
            payload = build_visibility_changeset(
                product_id=args.product_id,
                target_visibility=args.build_visibility_changeset,
            )
            print(json.dumps(payload, indent=2, sort_keys=True))
            return 0

        # Validate ALL local safety gates BEFORE making any AWS network calls!
        seller_account = validate_account_id(args.seller_account, "Marketplace seller account ID")
        validate_product_id(args.product_id)

        if args.inspect:
            _reject_disallowed_flags(
                "--inspect",
                [
                    ("--contract-price", bool(args.contract_price)),
                    ("--test-account", bool(args.test_account)),
                    ("--fulfillment-url", non_default_url),
                    ("--delivery-option-id", bool(args.delivery_option_id)),
                    ("--approved-by-owner", args.approved_by_owner),
                ],
            )
            sts = _aws_client("sts", args.region)
            identity = validate_seller_identity(sts, seller_account)
            catalog = _aws_client("marketplace-catalog", args.region)
            report = {
                "identity": identity,
                "product": inspect_product(catalog, args.product_id),
                "offers": inspect_offers(catalog, args.product_id),
            }
            print(json.dumps(report, indent=2, sort_keys=True))
            return 0

        if args.apply:
            _reject_disallowed_flags(
                "--apply",
                [
                    ("--offer-id", bool(args.offer_id)),
                    ("--confirm-offer-id", bool(args.confirm_offer_id)),
                    ("--allow-private-offer", args.allow_private_offer),
                ],
            )
            if not args.approved_by_owner:
                raise MarketplaceSubmitError(
                    "Live AWS Marketplace submission requires explicit --approved-by-owner confirmation"
                )
            validate_product_id(args.confirm_product_id)
            if args.confirm_product_id != args.product_id:
                raise MarketplaceSubmitError(
                    f"--confirm-product-id ({args.confirm_product_id}) does not match --product-id ({args.product_id})"
                )
            if args.contract_price:
                raise MarketplaceSubmitError(
                    "Refusing to silently drop OfferPricingDraft during --apply: "
                    "omit --contract-price on --apply and submit Offer@1.0 pricing via --apply-offer."
                )
            payload = build_changeset(
                fulfillment_url=args.fulfillment_url,
                contract_rates=None,
                test_accounts=args.test_account or None,
                product_id=args.product_id,
                dimension_key=args.dimension_key,
                dimension_change_type=args.dimension_change_type,
                delivery_change_type=args.delivery_change_type,
                delivery_option_id=args.delivery_option_id,
            )
            sts = _aws_client("sts", args.region)
            identity = validate_seller_identity(sts, seller_account)
            catalog = _aws_client("marketplace-catalog", args.region)
            result = apply_changeset(
                sts,
                catalog,
                payload,
                seller_account_id=seller_account,
                confirm_product_id=args.confirm_product_id,
                expected_entity_type=ENTITY_TYPE,
                approved_by_owner=args.approved_by_owner,
                verified_identity=identity,
            )
            print(json.dumps(result, indent=2, sort_keys=True))
            return 0

        if args.apply_offer:
            _reject_disallowed_flags(
                "--apply-offer",
                [
                    ("--fulfillment-url", non_default_url),
                    ("--test-account", bool(args.test_account)),
                    ("--dimension-change-type", non_default_dim_ct),
                    ("--delivery-change-type", non_default_del_ct),
                    ("--delivery-option-id", bool(args.delivery_option_id)),
                    ("--confirm-product-id", bool(args.confirm_product_id)),
                ],
            )
            if not args.approved_by_owner:
                raise MarketplaceSubmitError(
                    "Live AWS Marketplace submission requires explicit --approved-by-owner confirmation"
                )
            validate_offer_id(args.offer_id)
            validate_offer_id(args.confirm_offer_id)
            if args.confirm_offer_id != args.offer_id:
                raise MarketplaceSubmitError(
                    f"--confirm-offer-id ({args.confirm_offer_id}) does not match --offer-id ({args.offer_id})"
                )
            if not args.contract_price:
                raise MarketplaceSubmitError(
                    "--apply-offer requires at least one explicit --contract-price DURATION=USD "
                    "(never falls back to hardcoded pricing on live submission)"
                )
            rates = parse_contract_price_specs(args.contract_price)
            payload = build_offer_pricing_changeset(
                offer_id=args.offer_id,
                dimension_key=args.dimension_key,
                contract_rates=rates,
            )
            sts = _aws_client("sts", args.region)
            identity = validate_seller_identity(sts, seller_account)
            catalog = _aws_client("marketplace-catalog", args.region)
            verify_offer_ownership(
                catalog,
                args.offer_id,
                expected_product_id=args.product_id,
                allow_private_offer=args.allow_private_offer,
            )
            result = apply_changeset(
                sts,
                catalog,
                payload,
                seller_account_id=seller_account,
                confirm_entity_id=args.confirm_offer_id,
                expected_entity_type=OFFER_ENTITY_TYPE,
                approved_by_owner=args.approved_by_owner,
                verified_identity=identity,
            )
            print(json.dumps(result, indent=2, sort_keys=True))
            return 0
    except MarketplaceSubmitError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2
    except ClientError as exc:
        code = (exc.response or {}).get("Error", {}).get("Code", "Unknown")
        print(f"AWS_ERROR: ClientError ({code})", file=sys.stderr)
        return 2
    except BotoCoreError as exc:
        print(f"AWS_ERROR: {type(exc).__name__}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
