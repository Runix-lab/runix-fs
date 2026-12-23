"""Unit tests for marketplace_runixfs_driver.py (fencing, metering, revocation, secret hygiene)."""

import hashlib
import os
import tempfile
import unittest
from datetime import datetime, timedelta, timezone

from marketplace_adapter import MarketplaceDenied, Purchase
from marketplace_agreement import AgreementSnapshot
from marketplace_metering import MeteringOutbox
from marketplace_payg_license import PaygLicenseState
from marketplace_provisioning import LocalProfile, ProvisioningJournal
from marketplace_registration import Principal, RegistrationRegistry
from marketplace_runixfs_driver import (
    RunixFsAdminClient,
    RunixFsProvisioningDriver,
    derive_tenant_id,
)
from marketplace_storage_usage import StorageUsageLedger

UTC = timezone.utc
SELLER = "712565469991"
BUYER = "210987654321"
PRODUCT_ID = "prod-xw6kihs3wveu2"
PRODUCT_CODE = "m9i25gk20n1l4tvuild27fwd"
ISSUER = "https://auth.runixcloud.io"
LICENSE = "arn:aws:license-manager::210987654321:license:l-driver001"
AGREEMENT = "agmt-driver001"
PROFILE = LocalProfile(
    name="local-e2e",
    image_id="sha256:" + "a" * 64,
    source_commit="b" * 40,
)


class _StubGateway:
    def __init__(self, purchase):
        self.seller_account = SELLER
        self.product_code = PRODUCT_CODE
        self._purchase = purchase

    def resolve_registration(self, _token):
        return self._purchase


class _StubReader:
    def __init__(self, status="ACTIVE"):
        self.seller_account = SELLER
        self.product_code = PRODUCT_CODE
        self.product_id = PRODUCT_ID
        self.status = status

    def describe(self, purchase, observed_at):
        return AgreementSnapshot(
            agreement_id=purchase.agreement_id,
            status=self.status,
            starts_at=observed_at - timedelta(hours=1),
            ends_at=None,
            observed_at=observed_at,
        )


class _FakeAdminClient:
    def __init__(self, *, on_upsert=None):
        self.tenants = {}
        self.suspend_calls = []
        self._on_upsert = on_upsert

    def upsert_tenant(
        self,
        tenant_id,
        *,
        max_bytes,
        max_inodes,
        root_prefix=None,
        read_only=False,
        suspended=False,
        token=None,
    ):
        root = root_prefix or f"/tenants/{tenant_id}"
        issued = token or f"rnx_fake_secret_{tenant_id}"
        self.tenants[tenant_id] = {
            "policy": {
                "tenant_id": tenant_id,
                "root_prefix": root,
                "max_bytes": max_bytes,
                "max_inodes": max_inodes,
                "read_only": read_only,
                "suspended": suspended,
            },
            "usage": {"used_bytes": 0, "used_inodes": 0},
        }
        if self._on_upsert is not None:
            self._on_upsert(tenant_id)
        return {
            "policy": dict(self.tenants[tenant_id]["policy"]),
            "usage": dict(self.tenants[tenant_id]["usage"]),
            "token": issued,
        }

    def get_tenant(self, tenant_id):
        return {
            "policy": dict(self.tenants[tenant_id]["policy"]),
            "usage": dict(self.tenants[tenant_id]["usage"]),
        }

    def suspend_tenant(self, tenant_id):
        self.suspend_calls.append(tenant_id)
        self.tenants[tenant_id]["policy"]["suspended"] = True
        return self.get_tenant(tenant_id)


def _event(event_id, detail_type, at, *, status=None):
    detail = {
        "catalog": "AWSMarketplace",
        "agreement": {"id": AGREEMENT},
        "acceptor": {"accountId": BUYER},
        "proposer": {"accountId": SELLER},
        "product": {"id": PRODUCT_ID, "code": PRODUCT_CODE},
    }
    if detail_type.startswith("License "):
        detail["license"] = {"arn": LICENSE}
    else:
        detail["agreement"]["status"] = status or "CANCELLED"
    return {
        "version": "0",
        "id": event_id,
        "detail-type": detail_type,
        "source": "aws.agreement-marketplace",
        "account": SELLER,
        "time": at.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "region": "us-east-1",
        "resources": [f"arn:aws:aws-marketplace::aws:agreement:{AGREEMENT}"],
        "detail": detail,
    }


class RunixFsDriverTests(unittest.TestCase):
    def setUp(self):
        self.tmpdir = tempfile.TemporaryDirectory()
        self.db_path = os.path.join(self.tmpdir.name, "marketplace.db")
        self.outbox = MeteringOutbox(self.db_path, SELLER, PRODUCT_CODE)
        self.purchase = Purchase(BUYER, LICENSE, PRODUCT_CODE, AGREEMENT)
        self.registry = RegistrationRegistry(self.outbox, _StubGateway(self.purchase), ISSUER)
        self.reader = _StubReader()
        self.licenses = PaygLicenseState(self.outbox, PRODUCT_ID, reader=self.reader)
        self.ledger = StorageUsageLedger(self.outbox)
        self.journal = ProvisioningJournal(self.licenses, PROFILE, max_slots=8)

    def tearDown(self):
        self.outbox.close()
        self.tmpdir.cleanup()

    def _prepare_lease(self, t0):
        principal = Principal(ISSUER, "user-1", t0 + timedelta(minutes=10))
        org = self.registry.create_personal_organization(principal, t0)
        claim = self.registry.register("aws-reg-token", t0)
        intent = self.registry.bind(principal, org, claim, t0)
        self.licenses.record_update(
            _event("11111111-1111-4111-8111-111111111111", "License Updated - Manufacturer", t0),
            t0,
        )
        work = self.journal.reserve(intent["id"], clock=lambda: t0)
        lease = self.journal.claim(work.operation_key, "worker-1", clock=lambda: t0)
        return org, lease

    def test_admin_client_rejects_non_loopback_cleartext_and_redacts_repr(self):
        with self.assertRaises(ValueError):
            RunixFsAdminClient("http://master.internal:9001", "secret-token")
        client = RunixFsAdminClient("https://master.internal:9001", "secret-token")
        self.assertNotIn("secret-token", repr(client))
        loopback = RunixFsAdminClient("http://127.0.0.1:9001", "secret-token")
        self.assertNotIn("secret-token", repr(loopback))

    def test_derive_tenant_id_separates_concurrent_licenses_for_same_org(self):
        t1 = derive_tenant_id("org-acme", LICENSE)
        t2 = derive_tenant_id("org-acme", LICENSE + "2")
        self.assertNotEqual(t1, t2)
        self.assertLessEqual(len(t1), 64)

    def test_provision_meter_and_cancel_suspends_without_storing_raw_token(self):
        t0 = datetime(2026, 12, 23, 10, 0, 0, tzinfo=UTC)
        org, lease = self._prepare_lease(t0)
        fake_admin = _FakeAdminClient()
        driver = RunixFsProvisioningDriver(self.journal, self.ledger, fake_admin)

        provisioned = driver.provision(
            lease, max_bytes=10 * (1 << 30), max_inodes=100_000, clock=lambda: t0
        )
        self.assertEqual(provisioned.state, "active")
        self.assertTrue(provisioned.issued_token.startswith("rnx_fake_secret_"))
        self.assertEqual(
            provisioned.token_sha256,
            hashlib.sha256(provisioned.issued_token.encode()).hexdigest(),
        )
        # Raw token must NEVER appear anywhere in the SQLite database file or repr!
        self.assertNotIn(provisioned.issued_token, repr(provisioned))
        with open(self.db_path, "rb") as fh:
            raw_db = fh.read()
        self.assertNotIn(provisioned.issued_token.encode("utf-8"), raw_db)

        # Simulate 2 GiB stored for 1 full UTC hour -> seals 2 storage_gib_hour units.
        fake_admin.tenants[provisioned.tenant_id]["usage"] = {
            "used_bytes": 2 * (1 << 30),
            "used_inodes": 12,
        }
        t1 = t0 + timedelta(hours=1)
        sample = driver.sample_and_meter(LICENSE, clock=lambda: t1)
        self.assertEqual(sample.used_bytes, 2 * (1 << 30))
        self.assertEqual(sample.appended_intervals, 1)
        self.assertEqual(sample.sealed_through, int(t1.timestamp()))

        usage_row = self.outbox.db.execute(
            "SELECT dimension, state, payload FROM usage WHERE license=?", (LICENSE,)
        ).fetchone()
        self.assertIsNotNone(usage_row)
        self.assertEqual(usage_row["dimension"], "storage_gib_hour")
        self.assertEqual(usage_row["state"], "pending")
        self.assertIn('"Quantity":2', usage_row["payload"])

        # Apply cancellation lifecycle event -> reconcile_revocations suspends tenant
        # on Master without deleting data and halts further metering.
        t2 = t1 + timedelta(minutes=5)
        self.licenses.negative.apply(
            _event(
                "22222222-2222-4222-8222-222222222222",
                "Purchase Agreement Ended - Proposer",
                t2,
                status="CANCELLED",
            ),
            t2,
        )
        with self.assertRaises(MarketplaceDenied):
            driver.sample_and_meter(LICENSE, clock=lambda: t2)

        revoked = driver.reconcile_revocations(clock=lambda: t2)
        self.assertEqual(len(revoked), 1)
        self.assertEqual(revoked[0].tenant_id, provisioned.tenant_id)
        self.assertEqual(revoked[0].final_used_bytes, 2 * (1 << 30))
        self.assertEqual(fake_admin.suspend_calls, [provisioned.tenant_id])
        self.assertTrue(fake_admin.tenants[provisioned.tenant_id]["policy"]["suspended"])

        # Idempotent second revocation pass is a clean no-op.
        self.assertEqual(driver.reconcile_revocations(clock=lambda: t2), [])

    def test_concurrent_cancellation_during_provision_fails_closed_and_suspends_master(self):
        t0 = datetime(2026, 12, 23, 12, 0, 0, tzinfo=UTC)
        _org, lease = self._prepare_lease(t0)

        def _cancel_mid_flight(_tenant_id):
            self.licenses.negative.apply(
                _event(
                    "33333333-3333-4333-8333-333333333333",
                    "License Deprovisioned - Manufacturer",
                    t0,
                ),
                t0,
            )

        fake_admin = _FakeAdminClient(on_upsert=_cancel_mid_flight)
        driver = RunixFsProvisioningDriver(self.journal, self.ledger, fake_admin)

        with self.assertRaises(MarketplaceDenied):
            driver.provision(lease, max_bytes=1 << 30, max_inodes=1000, clock=lambda: t0)

        # Fail-closed rollback must have suspended the newly created tenant on Master
        # and left ZERO rows in runixfs_tenants or storage_streams!
        self.assertEqual(len(fake_admin.suspend_calls), 1)
        self.assertIsNone(driver.inspect_tenant(LICENSE))
        stream = self.outbox.db.execute(
            "SELECT * FROM storage_streams WHERE license=?", (LICENSE,)
        ).fetchone()
        self.assertIsNone(stream)


if __name__ == "__main__":
    unittest.main()
