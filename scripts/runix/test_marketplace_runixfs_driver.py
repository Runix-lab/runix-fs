"""Unit tests for marketplace_runixfs_driver.py (fencing, crash safety, metering, revocation)."""

import hashlib
import os
import tempfile
import unittest
from datetime import datetime, timedelta, timezone

from marketplace_adapter import MarketplaceDenied, MarketplaceUnavailable, Purchase
from marketplace_agreement import AgreementSnapshot
from marketplace_metering import MeteringOutbox
from marketplace_payg_license import PaygLicenseState
from marketplace_provisioning import LocalProfile, ProvisioningJournal
from marketplace_registration import Principal, RegistrationRegistry
from marketplace_runixfs_driver import (
    FencingConflict,
    RunixFsAdminClient,
    RunixFsProvisioningDriver,
    derive_tenant_id,
)
from marketplace_storage_usage import StorageUsageLedger

UTC = timezone.utc
SELLER = "111122223333"
BUYER = "210987654321"
PRODUCT_ID = "prod-xw6kihs3wveu2"
PRODUCT_CODE = "m9i25gk20n1l4tvuild27fwd"
ISSUER = "https://auth.runixcloud.io"
LICENSE = "arn:aws:license-manager::210987654321:license:l-driver001"
LICENSE_2 = "arn:aws:license-manager::210987654321:license:l-driver002"
AGREEMENT = "agmt-driver001"
AGREEMENT_2 = "agmt-driver002"
PROFILE = LocalProfile(
    name="local-e2e",
    image_id="sha256:" + "a" * 64,
    source_commit="b" * 40,
)


class _StubGateway:
    def __init__(self, purchases):
        self.seller_account = SELLER
        self.product_code = PRODUCT_CODE
        self._purchases = dict(purchases)

    def resolve_registration(self, token):
        return self._purchases[token]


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
    """Faithful in-memory mirror of Runix FS Master fencing, tombstone & HTTP 409 semantics."""

    def __init__(
        self,
        *,
        on_upsert=None,
        fail_suspend_for=None,
        lie_unsuspended_for=None,
        bad_request_suspend_for=None,
    ):
        self.tenants = {}
        self.suspend_calls = []
        self._on_upsert = on_upsert
        self._fail_suspend_for = set(fail_suspend_for or ())
        self._lie_unsuspended_for = set(lie_unsuspended_for or ())
        self._bad_request_suspend_for = set(bad_request_suspend_for or ())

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
        fencing_epoch=None,
    ):
        existing = self.tenants.get(tenant_id)
        if existing is not None:
            if existing["policy"]["suspended"] and not suspended:
                raise FencingConflict("suspended tenant cannot be reactivated via upsert_tenant")
            if fencing_epoch is not None and fencing_epoch < existing["policy"]["fencing_epoch"]:
                raise FencingConflict("stale fencing_epoch")
        root = root_prefix or f"/tenants/{tenant_id}"
        next_epoch = max(
            existing["policy"]["fencing_epoch"] if existing else 0,
            fencing_epoch or 0,
        )
        issued = token if token is not None else (None if existing is not None else f"rnx_gen_{tenant_id}")
        self.tenants[tenant_id] = {
            "policy": {
                "tenant_id": tenant_id,
                "root_prefix": root,
                "max_bytes": max_bytes,
                "max_inodes": max_inodes,
                "read_only": read_only,
                "suspended": suspended,
                "fencing_epoch": next_epoch,
            },
            "usage": dict(existing["usage"]) if existing else {"used_bytes": 0, "used_inodes": 0},
        }
        if self._on_upsert is not None:
            self._on_upsert(tenant_id)
        resp = {
            "policy": dict(self.tenants[tenant_id]["policy"]),
            "usage": dict(self.tenants[tenant_id]["usage"]),
        }
        if issued is not None:
            resp["token"] = issued
        return resp

    def get_tenant(self, tenant_id):
        if tenant_id not in self.tenants:
            raise KeyError(tenant_id)
        return {
            "policy": dict(self.tenants[tenant_id]["policy"]),
            "usage": dict(self.tenants[tenant_id]["usage"]),
        }

    def suspend_tenant(self, tenant_id, *, expected_epoch=None, min_epoch=None):
        self.suspend_calls.append((tenant_id, expected_epoch, min_epoch))
        if tenant_id in self._fail_suspend_for:
            raise MarketplaceUnavailable(f"simulated master timeout for {tenant_id}")
        if tenant_id in self._bad_request_suspend_for:
            raise ValueError(f"simulated HTTP 400 validation error for {tenant_id}")
        if tenant_id not in self.tenants:
            if min_epoch is not None:
                self.tenants[tenant_id] = {
                    "policy": {
                        "tenant_id": tenant_id,
                        "root_prefix": f"/tenants/{tenant_id}",
                        "max_bytes": 0,
                        "max_inodes": 0,
                        "read_only": True,
                        "suspended": True,
                        "fencing_epoch": min_epoch + 1,
                    },
                    "usage": {"used_bytes": 0, "used_inodes": 0},
                }
                return self.get_tenant(tenant_id)
            raise KeyError(tenant_id)
        pol = self.tenants[tenant_id]["policy"]
        if expected_epoch is not None and pol["fencing_epoch"] > expected_epoch:
            raise FencingConflict("stale rollback expected_epoch < current fencing_epoch")
        if tenant_id in self._lie_unsuspended_for:
            return self.get_tenant(tenant_id)
        pol["suspended"] = True
        pol["fencing_epoch"] = max(pol["fencing_epoch"], min_epoch or 0) + 1
        return self.get_tenant(tenant_id)


def _event(event_id, detail_type, at, *, status=None, agreement=AGREEMENT, license_arn=LICENSE):
    detail = {
        "catalog": "AWSMarketplace",
        "agreement": {"id": agreement},
        "acceptor": {"accountId": BUYER},
        "proposer": {"accountId": SELLER},
        "product": {"id": PRODUCT_ID, "code": PRODUCT_CODE},
    }
    if detail_type.startswith("License "):
        detail["license"] = {"arn": license_arn}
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
        "resources": [f"arn:aws:aws-marketplace::aws:agreement:{agreement}"],
        "detail": detail,
    }


class RunixFsDriverTests(unittest.TestCase):
    def setUp(self):
        self.tmpdir = tempfile.TemporaryDirectory()
        self.db_path = os.path.join(self.tmpdir.name, "marketplace.db")
        self.outbox = MeteringOutbox(self.db_path, SELLER, PRODUCT_CODE)
        self.purchase = Purchase(BUYER, LICENSE, PRODUCT_CODE, AGREEMENT)
        self.purchase_2 = Purchase(BUYER, LICENSE_2, PRODUCT_CODE, AGREEMENT_2)
        self.registry = RegistrationRegistry(
            self.outbox,
            _StubGateway({"tok-1": self.purchase, "tok-2": self.purchase_2}),
            ISSUER,
        )
        self.reader = _StubReader()
        self.licenses = PaygLicenseState(self.outbox, PRODUCT_ID, reader=self.reader)
        self.ledger = StorageUsageLedger(self.outbox)
        self.journal = ProvisioningJournal(self.licenses, PROFILE, max_slots=8)

    def tearDown(self):
        self.outbox.close()
        self.tmpdir.cleanup()

    def _prepare_lease(self, t0, *, reg_token="tok-1", agreement=AGREEMENT, license_arn=LICENSE, user="user-1", ev_id="11111111-1111-4111-8111-111111111111"):
        principal = Principal(ISSUER, user, t0 + timedelta(minutes=10))
        org = self.registry.create_personal_organization(principal, t0)
        claim = self.registry.register(reg_token, t0)
        intent = self.registry.bind(principal, org, claim, t0)
        self.licenses.record_update(
            _event(ev_id, "License Updated - Manufacturer", t0, agreement=agreement, license_arn=license_arn),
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
        _org, lease = self._prepare_lease(t0)
        fake_admin = _FakeAdminClient()
        driver = RunixFsProvisioningDriver(self.journal, self.ledger, fake_admin)

        provisioned = driver.provision(
            lease, max_bytes=10 * (1 << 30), max_inodes=100_000, clock=lambda: t0
        )
        self.assertEqual(provisioned.state, "active")
        self.assertTrue(provisioned.issued_token.startswith("rnx_"))
        self.assertEqual(
            provisioned.token_sha256,
            hashlib.sha256(provisioned.issued_token.encode()).hexdigest(),
        )
        # Raw token must NEVER appear anywhere in SQLite or repr!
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
        self.assertEqual(sample.manual_reconciliation_count, 0)

        usage_row = self.outbox.db.execute(
            "SELECT dimension, state, payload FROM usage WHERE license=?", (LICENSE,)
        ).fetchone()
        self.assertIsNotNone(usage_row)
        self.assertEqual(usage_row["dimension"], "storage_gib_hour")
        self.assertEqual(usage_row["state"], "pending")
        self.assertIn('"Quantity":2', usage_row["payload"])

        # Apply cancellation lifecycle event -> reconcile_revocations suspends tenant
        # on Master without deleting data and records final pre-cutoff snapshot.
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
        self.assertEqual(len(fake_admin.suspend_calls), 1)
        self.assertTrue(fake_admin.tenants[provisioned.tenant_id]["policy"]["suspended"])
        reconciliations = driver.list_manual_reconciliations(LICENSE)
        self.assertEqual(len(reconciliations), 1)
        self.assertEqual(reconciliations[0]["reason"], "final_revocation_settlement_snapshot")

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

        self.assertEqual(len(fake_admin.suspend_calls), 1)
        # Durable intent transitioned to suspended (no orphan), and storage_streams was NEVER activated.
        inspected = driver.inspect_tenant(LICENSE)
        self.assertIsNotNone(inspected)
        self.assertEqual(inspected.state, "suspended")
        self.assertTrue(fake_admin.tenants[inspected.tenant_id]["policy"]["suspended"])
        stream = self.outbox.db.execute(
            "SELECT * FROM storage_streams WHERE license=?", (LICENSE,)
        ).fetchone()
        self.assertIsNone(stream)

    def test_fenced_rollback_never_kills_newer_lease_and_crash_retry_succeeds(self):
        t0 = datetime(2026, 12, 23, 13, 0, 0, tzinfo=UTC)
        org, lease_1 = self._prepare_lease(t0)
        fake_admin = _FakeAdminClient()
        driver = RunixFsProvisioningDriver(self.journal, self.ledger, fake_admin)

        # Simulate a crash right after durable 'provisioning' intent + Master upsert at epoch 1:
        tid = derive_tenant_id(org, LICENSE)
        fake_admin.upsert_tenant(
            tid, max_bytes=1 << 30, max_inodes=1000, fencing_epoch=lease_1.epoch, token="rnx_old"
        )
        with self.outbox.transaction():
            self.db_exec_insert_provisioning(
                driver, lease_1.operation_key, org, tid, lease_1.epoch, int(t0.timestamp())
            )

        # Lease 1 expires; Worker 2 claims lease_2 (epoch = 2) and retries provision!
        t_later = t0 + timedelta(seconds=60)
        lease_2 = self.journal.claim(lease_1.operation_key, "worker-2", clock=lambda: t_later)
        self.assertGreater(lease_2.epoch, lease_1.epoch)

        # Retry succeeds idempotently with a fresh client-side token (never bricks on token=None)!
        active = driver.provision(lease_2, max_bytes=1 << 30, max_inodes=1000, clock=lambda: t_later)
        self.assertEqual(active.state, "active")
        self.assertTrue(active.issued_token.startswith("rnx_"))
        self.assertEqual(fake_admin.tenants[tid]["policy"]["fencing_epoch"], lease_2.epoch)

        # Now stale Worker 1 attempts a delayed rollback at lease_1.epoch -> MUST NOT kill Worker 2's active tenant!
        driver._fenced_rollback(LICENSE, tid, lease_1.epoch, int(t_later.timestamp()))
        self.assertFalse(fake_admin.tenants[tid]["policy"]["suspended"])
        self.assertEqual(driver.inspect_tenant(LICENSE).state, "active")

    def db_exec_insert_provisioning(self, driver, op, org, tid, epoch, ts):
        driver.db.execute(
            """INSERT INTO runixfs_tenants (
                operation, license, org, tenant_id, root_prefix,
                max_bytes, max_inodes, state, fencing_epoch,
                activated_at, suspended_at, last_sampled_at,
                last_sampled_bytes, token_sha256
            ) VALUES (?, ?, ?, ?, ?, ?, ?, 'provisioning', ?, ?, NULL, ?, 0, ?)""",
            (op, LICENSE, org, tid, f"/tenants/{tid}", 1 << 30, 1000, epoch, ts, ts, "0" * 64),
        )

    def test_outage_gap_never_fabricates_billing_and_recovers_past_24h_deadline(self):
        t0 = datetime(2026, 12, 23, 0, 0, 0, tzinfo=UTC)
        _org, lease = self._prepare_lease(t0)
        fake_admin = _FakeAdminClient()
        driver = RunixFsProvisioningDriver(self.journal, self.ledger, fake_admin)
        provisioned = driver.provision(
            lease, max_bytes=20 * (1 << 30), max_inodes=10_000, clock=lambda: t0
        )

        # Simulate a 30-hour sampler outage (> max_gap_seconds AND > AWS 24h deadline!),
        # with 5 GiB present when sampling resumes.
        fake_admin.tenants[provisioned.tenant_id]["usage"] = {
            "used_bytes": 5 * (1 << 30),
            "used_inodes": 50,
        }
        t_after_outage = t0 + timedelta(hours=30)
        res = driver.sample_and_meter(LICENSE, clock=lambda: t_after_outage)
        # Outage MUST NOT deadlock and MUST record manual reconciliation!
        self.assertGreater(res.manual_reconciliation_count, 0)
        self.assertEqual(res.sealed_through, int(t_after_outage.timestamp()))

        # All automated usage rows produced during the unmeasured gap MUST be Quantity:0 (zero fabricated overbill)!
        rows = self.outbox.db.execute("SELECT payload FROM usage WHERE license=?", (LICENSE,)).fetchall()
        for r in rows:
            self.assertIn('"Quantity":0', r["payload"])

        reconciliations = driver.list_manual_reconciliations(LICENSE)
        reasons = {r["reason"] for r in reconciliations}
        self.assertIn("sampler_gap_exceeded_zero_filled", reasons)
        self.assertIn("aws_reporting_deadline_passed", reasons)

        # Next normal 1-hour sample bills accurately (5 GiB-hours)!
        t_next = t_after_outage + timedelta(hours=1)
        res2 = driver.sample_and_meter(LICENSE, clock=lambda: t_next)
        self.assertEqual(res2.manual_reconciliation_count, 0)
        latest = self.outbox.db.execute(
            "SELECT payload FROM usage WHERE license=? ORDER BY rowid DESC LIMIT 1",
            (LICENSE,),
        ).fetchone()
        self.assertIn('"Quantity":5', latest["payload"])

    def test_reconcile_revocations_isolates_per_tenant_errors_and_verifies_suspended_flag(self):
        t0 = datetime(2026, 12, 23, 14, 0, 0, tzinfo=UTC)
        org1, lease1 = self._prepare_lease(
            t0, reg_token="tok-1", agreement=AGREEMENT, license_arn=LICENSE, user="u1",
            ev_id="44444444-4444-4444-8444-444444444441",
        )
        org2, lease2 = self._prepare_lease(
            t0, reg_token="tok-2", agreement=AGREEMENT_2, license_arn=LICENSE_2, user="u2",
            ev_id="44444444-4444-4444-8444-444444444442",
        )
        tid1 = derive_tenant_id(org1, LICENSE)
        tid2 = derive_tenant_id(org2, LICENSE_2)

        # Tenant 1's suspend fails transiently; Tenant 2 MUST still be revoked (zero HOL blocking)!
        fake_admin = _FakeAdminClient(fail_suspend_for={tid1})
        driver = RunixFsProvisioningDriver(self.journal, self.ledger, fake_admin)
        driver.provision(lease1, max_bytes=1 << 30, max_inodes=100, clock=lambda: t0)
        driver.provision(lease2, max_bytes=1 << 30, max_inodes=100, clock=lambda: t0)

        t1 = t0 + timedelta(minutes=10)
        self.licenses.negative.apply(
            _event("55555555-5555-4555-8555-555555555551", "Purchase Agreement Ended - Proposer", t1, status="CANCELLED", agreement=AGREEMENT, license_arn=LICENSE),
            t1,
        )
        self.licenses.negative.apply(
            _event("55555555-5555-4555-8555-555555555552", "Purchase Agreement Ended - Proposer", t1, status="CANCELLED", agreement=AGREEMENT_2, license_arn=LICENSE_2),
            t1,
        )

        revoked = driver.reconcile_revocations(clock=lambda: t1)
        self.assertEqual([r.tenant_id for r in revoked], [tid2])
        self.assertEqual(len(driver.last_revocation_errors), 1)
        self.assertEqual(driver.last_revocation_errors[0][0], tid1)
        self.assertEqual(driver.inspect_tenant(LICENSE).state, "active")
        self.assertEqual(driver.inspect_tenant(LICENSE_2).state, "suspended")

        # If Master returns suspended=False, driver MUST refuse to mark tenant suspended in SQLite!
        fake_admin._fail_suspend_for.clear()
        fake_admin._lie_unsuspended_for.add(tid1)
        revoked_lie = driver.reconcile_revocations(clock=lambda: t1)
        self.assertEqual(revoked_lie, [])
        self.assertEqual(len(driver.last_revocation_errors), 1)
        self.assertEqual(driver.inspect_tenant(LICENSE).state, "active")

        # Once Master genuinely confirms suspended=True, retry succeeds cleanly!
        fake_admin._lie_unsuspended_for.clear()
        revoked_retry = driver.reconcile_revocations(clock=lambda: t1)
        self.assertEqual([r.tenant_id for r in revoked_retry], [tid1])
        self.assertEqual(driver.last_revocation_errors, [])
        self.assertEqual(driver.inspect_tenant(LICENSE).state, "suspended")

    def test_fenced_rollback_distinguishes_http409_from_generic_http400_and_tombstone_blocks_delayed_upsert(self):
        t0 = datetime(2026, 12, 23, 15, 0, 0, tzinfo=UTC)
        org, lease = self._prepare_lease(t0)
        tid = derive_tenant_id(org, LICENSE)

        # 1. Generic ValueError (HTTP 400) during rollback MUST leave row in 'rollback_needed'
        #    so reconcile_revocations retries instead of silently assuming newer-lease ownership!
        fake_admin = _FakeAdminClient(bad_request_suspend_for={tid})
        driver = RunixFsProvisioningDriver(self.journal, self.ledger, fake_admin)
        with self.outbox.transaction():
            self.db_exec_insert_provisioning(
                driver, lease.operation_key, org, tid, lease.epoch, int(t0.timestamp())
            )
        driver._fenced_rollback(LICENSE, tid, lease.epoch, int(t0.timestamp()))
        self.assertEqual(driver.inspect_tenant(LICENSE).state, "rollback_needed")

        # 2. Now clear HTTP 400 and run reconcile_revocations BEFORE delayed upsert arrives:
        #    Master persists a durable tombstone at epoch = lease.epoch + 1!
        fake_admin._bad_request_suspend_for.clear()
        revoked = driver.reconcile_revocations(clock=lambda: t0)
        self.assertEqual([r.tenant_id for r in revoked], [tid])
        self.assertTrue(fake_admin.tenants[tid]["policy"]["suspended"])

        # Delayed upsert_tenant (even at higher epoch) MUST be rejected with FencingConflict!
        with self.assertRaises(FencingConflict):
            fake_admin.upsert_tenant(
                tid, max_bytes=1 << 30, max_inodes=100, suspended=False, fencing_epoch=99
            )

    def test_expired_hour_remainder_is_preserved_verbatim_in_manual_reconciliation(self):
        t0 = datetime(2026, 12, 23, 0, 0, 0, tzinfo=UTC)
        _org, lease = self._prepare_lease(t0)
        fake_admin = _FakeAdminClient()
        driver = RunixFsProvisioningDriver(self.journal, self.ledger, fake_admin)
        provisioned = driver.provision(
            lease, max_bytes=20 * (1 << 30), max_inodes=10_000, clock=lambda: t0
        )

        # Hour 0..1: store 0.5 GiB so sealing hour 0 produces 0 whole GiB-hours
        # and leaves remainder = 0.5 * 2^30 * 3600 byte-seconds carried forward!
        half_gib = 1 << 29
        fake_admin.tenants[provisioned.tenant_id]["usage"] = {
            "used_bytes": half_gib,
            "used_inodes": 1,
        }
        t1 = t0 + timedelta(hours=1)
        driver.sample_and_meter(LICENSE, clock=lambda: t1)
        before_stream = self.ledger.status(self.purchase)
        expected_remainder = half_gib * 3600
        self.assertEqual(int(before_stream["remainder"]), expected_remainder)

        # Now simulate a 30-hour outage so hour 1..2 expires past AWS's 24h deadline
        # while carrying `expected_remainder` into waived!
        t_after = t1 + timedelta(hours=30)
        driver.sample_and_meter(LICENSE, clock=lambda: t_after)
        after_stream = self.ledger.status(self.purchase)
        self.assertEqual(int(after_stream["waived"]), expected_remainder)

        deadline_rows = [
            r
            for r in driver.list_manual_reconciliations(LICENSE)
            if r["reason"] == "aws_reporting_deadline_passed"
        ]
        self.assertGreater(len(deadline_rows), 0)
        recorded_total = sum(int(r["byte_seconds"]) for r in deadline_rows)
        self.assertEqual(
            recorded_total,
            expected_remainder,
            "manual reconciliation byte_seconds must exactly account for swept remainder + expired hour bytes",
        )


if __name__ == "__main__":
    unittest.main()
