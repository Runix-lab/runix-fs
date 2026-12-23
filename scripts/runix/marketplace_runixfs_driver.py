"""Real Runix FS tenant provisioning, authoritative usage metering, and revocation driver.

Bridges the fenced Marketplace provisioning journal (`marketplace_provisioning`),
exact byte-time storage ledger (`marketplace_storage_usage`), and PAYG metering
outbox (`marketplace_metering`) to the secured Runix FS Master Admin Web API
(`/api/admin/tenants*`).

Security & funds-safety invariants:
- Raw tenant access tokens are NEVER persisted in SQLite or logged; only their
  SHA-256 digest is recorded for audit/rotation tracking.
- Provisioning records a durable `'provisioning'` row with `fencing_epoch` BEFORE
  calling Master, and generates a fresh 256-bit client-side token so retries are
  idempotent and crashes never orphan an unbilled active tenant on Master.
- Every Master `upsert_tenant` and rollback `suspend_tenant` carries monotonic
  `fencing_epoch` / `expected_epoch` guards so a stale worker can neither
  reactivate a cancelled tenant nor kill a newer lease's active tenant.
- HTTP redirects are rejected so Admin Bearer credentials can never leak to a
  redirect target; cleartext HTTP is restricted strictly to local loopback.
- Network calls to Runix FS Master never hold a SQLite write transaction lock.
- Sampling gaps exceeding `max_gap_seconds` (default 3600s) are NEVER fabricated
  from a single point-in-time usage reading; unmeasured outage gaps and expired
  AWS reporting windows are durably recorded in `metering_manual_reconciliation`
  so billing neither overbills nor permanently deadlocks.
- Cancellation/revocation isolates per-tenant failures (no head-of-line blocking),
  verifies `policy.suspended is True`, and suspends tenant access without
  deleting customer data.
"""

import hashlib
import json
import re
import secrets
import ssl
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from datetime import datetime, timezone
from urllib.parse import quote, urlsplit

from marketplace_adapter import MarketplaceDenied, MarketplaceUnavailable, Purchase
from marketplace_metering import MeteringConflict, deadline_for, instant
from marketplace_payg_license import utc_now

UTC = timezone.utc
MAX_RESPONSE_BYTES = 1024 * 1024
DEFAULT_TIMEOUT_SECONDS = 10.0
DEFAULT_MAX_GAP_SECONDS = 3600


class FencingConflict(MarketplaceDenied):
    """Raised when Runix FS Master rejects a mutation with HTTP 409 due to a newer fencing epoch or suspended tombstone."""


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise MarketplaceUnavailable("Admin API redirect rejected to protect credentials")


@dataclass(frozen=True)
class ProvisionedTenant:
    operation_key: str
    organization_id: str
    license_arn: str
    tenant_id: str
    root_prefix: str
    max_bytes: int
    max_inodes: int
    state: str
    activated_at: datetime
    token_sha256: str
    fencing_epoch: int = 0
    issued_token: str | None = field(default=None, repr=False)


@dataclass(frozen=True)
class SampleResult:
    tenant_id: str
    license_arn: str
    used_bytes: int
    used_inodes: int
    appended_intervals: int
    sealed_through: int
    observed: int
    manual_reconciliation_count: int = 0


@dataclass(frozen=True)
class RevocationResult:
    tenant_id: str
    license_arn: str
    suspended_at: datetime
    final_used_bytes: int
    final_used_inodes: int


def derive_tenant_id(organization_id: str, license_arn: str) -> str:
    """Derive a collision-free, Rust-valid tenant_id per (org, license).

    Supports AWS Marketplace Concurrent Agreements where one organization can
    hold multiple licenses without colliding on a single namespace root.
    """
    if not isinstance(organization_id, str) or not re.fullmatch(
        r"[A-Za-z0-9][A-Za-z0-9_-]{0,63}", organization_id
    ):
        raise ValueError("Invalid organization identifier")
    if not isinstance(license_arn, str) or not license_arn.strip():
        raise ValueError("Invalid license ARN")
    suffix = hashlib.sha256(license_arn.encode("utf-8")).hexdigest()[:12]
    prefix = organization_id[:48].rstrip("_-")
    if not prefix:
        prefix = "org"
    return f"{prefix}_{suffix}"


def _validate_usage_snapshot(snapshot: object) -> tuple[int, int]:
    if not isinstance(snapshot, dict):
        raise MarketplaceUnavailable("Runix FS Master returned malformed tenant snapshot")
    usage = snapshot.get("usage")
    if not isinstance(usage, dict):
        raise MarketplaceUnavailable("Runix FS Master returned malformed usage snapshot")
    used_bytes = usage.get("used_bytes")
    used_inodes = usage.get("used_inodes")
    if (
        type(used_bytes) is not int
        or not 0 <= used_bytes <= (1 << 63) - 1
        or type(used_inodes) is not int
        or used_inodes < 0
    ):
        raise MarketplaceUnavailable("Runix FS Master returned invalid usage counters")
    return used_bytes, used_inodes


class RunixFsAdminClient:
    """Authenticated HTTP/HTTPS client for Runix FS Master `/api/admin/tenants*`."""

    def __init__(
        self,
        base_url: str,
        admin_token: str,
        *,
        ca_file: str | None = None,
        cert_file: str | None = None,
        key_file: str | None = None,
        timeout: float = DEFAULT_TIMEOUT_SECONDS,
    ):
        parsed = urlsplit(base_url)
        if (
            parsed.scheme not in {"http", "https"}
            or not parsed.hostname
            or parsed.username
            or parsed.password
            or parsed.query
            or parsed.fragment
        ):
            raise ValueError("Fixed Runix FS Master Admin URL required")
        if parsed.scheme == "http" and parsed.hostname not in {"127.0.0.1", "::1", "localhost"}:
            raise ValueError("Cleartext Admin URL is permitted only on local loopback")
        if not isinstance(admin_token, str) or not admin_token.strip():
            raise ValueError("Non-empty Admin Bearer token required")
        if timeout <= 0 or timeout > 60:
            raise ValueError("Timeout must be in (0, 60] seconds")
        if (cert_file is None) != (key_file is None):
            raise ValueError("cert_file and key_file must both be provided or both omitted")

        self.base_url = base_url.rstrip("/")
        self._admin_token = admin_token
        self.timeout = float(timeout)
        self._ssl_ctx = None
        if parsed.scheme == "https":
            self._ssl_ctx = ssl.create_default_context(cafile=ca_file)
            self._ssl_ctx.minimum_version = ssl.TLSVersion.TLSv1_2
            if cert_file is not None and key_file is not None:
                self._ssl_ctx.load_cert_chain(certfile=cert_file, keyfile=key_file)

        handlers = [_NoRedirectHandler()]
        if self._ssl_ctx is not None:
            handlers.append(urllib.request.HTTPSHandler(context=self._ssl_ctx))
        self._opener = urllib.request.build_opener(*handlers)

    def __repr__(self) -> str:
        return f"RunixFsAdminClient(base_url={self.base_url!r}, admin_token='***')"

    def _request(self, method: str, path: str, payload: dict | None = None) -> dict:
        url = f"{self.base_url}{path}"
        headers = {
            "Authorization": f"Bearer {self._admin_token}",
            "Accept": "application/json",
        }
        data = None
        if payload is not None:
            data = json.dumps(payload, separators=(",", ":"), sort_keys=True).encode("utf-8")
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            with self._opener.open(req, timeout=self.timeout) as resp:
                raw = resp.read(MAX_RESPONSE_BYTES + 1)
                if len(raw) > MAX_RESPONSE_BYTES:
                    raise MarketplaceUnavailable("Runix FS Master Admin response exceeded size cap")
                return json.loads(raw.decode("utf-8"))
        except urllib.error.HTTPError as exc:
            status = exc.code
            if status in (401, 403):
                raise MarketplaceDenied(f"Runix FS Master Admin rejected credentials ({status})") from None
            if status == 409:
                raise FencingConflict(f"Runix FS Master Admin reported fencing conflict ({status})") from None
            if status == 400:
                raise ValueError(f"Runix FS Master Admin rejected invalid request ({status})") from None
            if status == 404:
                raise KeyError(f"Runix FS tenant resource not found ({path})") from None
            raise MarketplaceUnavailable(f"Runix FS Master Admin returned HTTP {status}") from None
        except urllib.error.URLError as exc:
            raise MarketplaceUnavailable(f"Runix FS Master Admin unreachable: {exc.reason}") from None
        except (TimeoutError, OSError, json.JSONDecodeError) as exc:
            raise MarketplaceUnavailable(f"Runix FS Master Admin I/O failure: {type(exc).__name__}") from None

    def healthz(self) -> dict:
        return self._request("GET", "/healthz")

    def upsert_tenant(
        self,
        tenant_id: str,
        *,
        max_bytes: int,
        max_inodes: int,
        root_prefix: str | None = None,
        read_only: bool = False,
        suspended: bool = False,
        token: str | None = None,
        fencing_epoch: int | None = None,
    ) -> dict:
        body = {
            "tenant_id": tenant_id,
            "max_bytes": max_bytes,
            "max_inodes": max_inodes,
            "read_only": read_only,
            "suspended": suspended,
        }
        if root_prefix is not None:
            body["root_prefix"] = root_prefix
        if token is not None:
            body["token"] = token
        if fencing_epoch is not None:
            body["fencing_epoch"] = fencing_epoch
        return self._request("POST", "/api/admin/tenants", body)

    def get_tenant(self, tenant_id: str) -> dict:
        return self._request("GET", f"/api/admin/tenants/{quote(tenant_id, safe='')}")

    def suspend_tenant(
        self,
        tenant_id: str,
        *,
        expected_epoch: int | None = None,
        min_epoch: int | None = None,
    ) -> dict:
        body = {}
        if expected_epoch is not None:
            body["expected_epoch"] = expected_epoch
        if min_epoch is not None:
            body["min_epoch"] = min_epoch
        return self._request("POST", f"/api/admin/tenants/{quote(tenant_id, safe='')}/suspend", body)

    def resume_tenant(self, tenant_id: str, *, token: str | None = None) -> dict:
        body = {"token": token} if token is not None else {}
        return self._request("POST", f"/api/admin/tenants/{quote(tenant_id, safe='')}/resume", body)


class RunixFsProvisioningDriver:
    """Connects Marketplace control plane journal/ledger to live Runix FS Master."""

    def __init__(self, journal, ledger, admin_client: RunixFsAdminClient):
        if journal.outbox is not ledger.outbox or journal.db is not ledger.db:
            raise ValueError("ProvisioningJournal and StorageUsageLedger must share one MeteringOutbox DB")
        self.journal = journal
        self.ledger = ledger
        self.outbox = journal.outbox
        self.db = journal.db
        self.admin = admin_client
        self.last_revocation_errors: list[tuple[str, str]] = []
        with self.outbox.transaction():
            self.db.execute(
                """CREATE TABLE IF NOT EXISTS runixfs_tenants (
                    operation TEXT PRIMARY KEY,
                    license TEXT NOT NULL UNIQUE,
                    org TEXT NOT NULL,
                    tenant_id TEXT NOT NULL UNIQUE,
                    root_prefix TEXT NOT NULL,
                    max_bytes INTEGER NOT NULL CHECK(max_bytes >= 0),
                    max_inodes INTEGER NOT NULL CHECK(max_inodes >= 0),
                    state TEXT NOT NULL CHECK(state IN ('provisioning', 'active', 'rollback_needed', 'suspended')),
                    fencing_epoch INTEGER NOT NULL DEFAULT 0,
                    activated_at INTEGER NOT NULL,
                    suspended_at INTEGER,
                    last_sampled_at INTEGER NOT NULL,
                    last_sampled_bytes INTEGER NOT NULL DEFAULT 0,
                    token_sha256 TEXT NOT NULL
                )"""
            )
            self.db.execute(
                """CREATE TABLE IF NOT EXISTS metering_manual_reconciliation (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    license TEXT NOT NULL,
                    tenant_id TEXT NOT NULL,
                    gap_start INTEGER NOT NULL,
                    gap_end INTEGER NOT NULL,
                    observed_bytes INTEGER NOT NULL,
                    byte_seconds TEXT NOT NULL DEFAULT '0',
                    reason TEXT NOT NULL,
                    recorded_at INTEGER NOT NULL,
                    UNIQUE(license, gap_start, gap_end, reason)
                )"""
            )
            reconcile_cols = {
                row[1]
                for row in self.db.execute(
                    "PRAGMA table_info(metering_manual_reconciliation)"
                ).fetchall()
            }
            if "byte_seconds" not in reconcile_cols:
                self.db.execute(
                    "ALTER TABLE metering_manual_reconciliation ADD COLUMN byte_seconds TEXT NOT NULL DEFAULT '0'"
                )

    def _purchase_for_license(self, license_arn: str) -> Purchase:
        row = self.db.execute(
            "SELECT account, agreement FROM licenses WHERE license=?",
            (license_arn,),
        ).fetchone()
        if row is None:
            raise MarketplaceDenied("Unknown Marketplace license")
        return Purchase(row["account"], license_arn, self.outbox.product_code, row["agreement"])

    def _to_provisioned(self, row, *, issued_token: str | None = None) -> ProvisionedTenant:
        return ProvisionedTenant(
            operation_key=row["operation"],
            organization_id=row["org"],
            license_arn=row["license"],
            tenant_id=row["tenant_id"],
            root_prefix=row["root_prefix"],
            max_bytes=row["max_bytes"],
            max_inodes=row["max_inodes"],
            state=row["state"],
            activated_at=datetime.fromtimestamp(row["activated_at"], UTC),
            token_sha256=row["token_sha256"],
            fencing_epoch=row["fencing_epoch"],
            issued_token=issued_token,
        )

    def _record_manual_reconciliation(
        self,
        license_arn: str,
        tenant_id: str,
        gap_start: int,
        gap_end: int,
        observed_bytes: int,
        reason: str,
        now_sec: int,
        *,
        byte_seconds: int = 0,
    ) -> bool:
        cur = self.db.execute(
            """INSERT OR IGNORE INTO metering_manual_reconciliation (
                license, tenant_id, gap_start, gap_end, observed_bytes,
                byte_seconds, reason, recorded_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)""",
            (
                license_arn,
                tenant_id,
                gap_start,
                gap_end,
                observed_bytes,
                str(byte_seconds),
                reason,
                now_sec,
            ),
        )
        return cur.rowcount > 0

    def list_manual_reconciliations(self, license_arn: str | None = None) -> list[dict]:
        if license_arn is None:
            rows = self.db.execute(
                "SELECT * FROM metering_manual_reconciliation ORDER BY id ASC"
            ).fetchall()
        else:
            rows = self.db.execute(
                "SELECT * FROM metering_manual_reconciliation WHERE license=? ORDER BY id ASC",
                (license_arn,),
            ).fetchall()
        return [dict(r) for r in rows]

    def inspect_tenant(self, license_arn: str) -> ProvisionedTenant | None:
        row = self.db.execute(
            "SELECT * FROM runixfs_tenants WHERE license=?", (license_arn,)
        ).fetchone()
        return self._to_provisioned(row) if row is not None else None

    def _fenced_rollback(
        self,
        license_arn: str,
        tenant_id: str,
        lease_epoch: int,
        now_sec: int,
    ) -> None:
        """Roll back a failed provision without ever clobbering a newer lease."""
        try:
            with self.outbox.transaction():
                self.db.execute(
                    """UPDATE runixfs_tenants
                       SET state='rollback_needed'
                       WHERE license=?
                         AND state IN ('provisioning', 'rollback_needed')
                         AND fencing_epoch <= ?""",
                    (license_arn, lease_epoch),
                )
        except Exception:
            pass

        try:
            snap = self.admin.suspend_tenant(tenant_id, expected_epoch=lease_epoch)
        except FencingConflict:
            # Master rejected rollback with HTTP 409 because a newer lease epoch
            # already owns this tenant — leave the newer lease untouched!
            return
        except KeyError:
            # Tenant never existed on Master.
            snap = {"policy": {"suspended": True}, "usage": {"used_bytes": 0, "used_inodes": 0}}
        except Exception:
            # Transient error or unexpected HTTP 400: leave row in
            # 'rollback_needed' so reconcile_revocations retries cleanly.
            return

        if isinstance(snap, dict) and isinstance(snap.get("policy"), dict) and snap["policy"].get("suspended") is True:
            try:
                with self.outbox.transaction():
                    self.db.execute(
                        """UPDATE runixfs_tenants
                           SET state='suspended', suspended_at=?
                           WHERE license=?
                             AND state IN ('provisioning', 'rollback_needed')
                             AND fencing_epoch <= ?""",
                        (now_sec, license_arn, lease_epoch),
                    )
            except Exception:
                pass

    def provision(
        self,
        lease,
        *,
        max_bytes: int,
        max_inodes: int,
        clock=utc_now,
    ) -> ProvisionedTenant:
        """Provision an isolated Runix FS tenant for a fenced lease and start metering."""
        if type(max_bytes) is not int or max_bytes <= 0:
            raise ValueError("Positive hard max_bytes quota required")
        if type(max_inodes) is not int or max_inodes <= 0:
            raise ValueError("Positive hard max_inodes quota required")

        work = self.journal.assert_current(lease, clock=clock)
        lease_epoch = lease.epoch
        tenant_id = derive_tenant_id(work.organization_id, work.license_arn)
        root_prefix = f"/tenants/{tenant_id}"
        now = clock()
        now_sec = instant(now)

        # Generate a fresh 256-bit client-side bearer token so retries after a
        # mid-flight crash rotate cleanly and never wedge on `token: None`.
        candidate_token = f"rnx_{secrets.token_hex(32)}"
        token_sha256 = hashlib.sha256(candidate_token.encode("utf-8")).hexdigest()

        # Durable pre-call intent: guarantees crashes after Master upsert are
        # always visible to `reconcile_revocations()` (zero orphaned unbilled tenants).
        with self.outbox.transaction():
            self.journal._assert_lease(lease, now)
            purchase = self._purchase_for_license(work.license_arn)
            self.outbox.assert_not_stopped(purchase)
            existing = self.db.execute(
                "SELECT * FROM runixfs_tenants WHERE license=?", (work.license_arn,)
            ).fetchone()
            if existing is not None:
                if existing["state"] == "active":
                    if (existing["operation"], existing["org"], existing["tenant_id"]) != (
                        work.operation_key,
                        work.organization_id,
                        tenant_id,
                    ):
                        raise MeteringConflict("Existing Runix FS tenant mapping differs from work item")
                    return self._to_provisioned(existing)
                if existing["state"] == "suspended":
                    raise MarketplaceDenied("Tenant is already suspended and cannot be reactivated via provision")
                if (existing["operation"], existing["org"], existing["tenant_id"]) != (
                    work.operation_key,
                    work.organization_id,
                    tenant_id,
                ):
                    raise MeteringConflict("Existing Runix FS tenant mapping differs from work item")
                if lease_epoch < existing["fencing_epoch"]:
                    raise MarketplaceDenied("Stale provisioning lease epoch")
                self.db.execute(
                    """UPDATE runixfs_tenants
                       SET state='provisioning',
                           fencing_epoch=?,
                           max_bytes=?,
                           max_inodes=?,
                           token_sha256=?
                       WHERE license=? AND state IN ('provisioning', 'rollback_needed')""",
                    (lease_epoch, max_bytes, max_inodes, token_sha256, work.license_arn),
                )
            else:
                self.db.execute(
                    """INSERT INTO runixfs_tenants (
                        operation, license, org, tenant_id, root_prefix,
                        max_bytes, max_inodes, state, fencing_epoch,
                        activated_at, suspended_at, last_sampled_at,
                        last_sampled_bytes, token_sha256
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, 'provisioning', ?, ?, NULL, ?, 0, ?)""",
                    (
                        work.operation_key,
                        work.license_arn,
                        work.organization_id,
                        tenant_id,
                        root_prefix,
                        max_bytes,
                        max_inodes,
                        lease_epoch,
                        now_sec,
                        now_sec,
                        token_sha256,
                    ),
                )

        # Call Runix FS Master Admin Web API OUTSIDE SQLite transaction lock.
        # Wrap everything from remote upsert through atomic SQLite activation
        # in one fenced rollback guard.
        master_called = False
        try:
            resp = self.admin.upsert_tenant(
                tenant_id,
                max_bytes=max_bytes,
                max_inodes=max_inodes,
                root_prefix=root_prefix,
                read_only=False,
                suspended=False,
                token=candidate_token,
                fencing_epoch=lease_epoch,
            )
            master_called = True
            if not isinstance(resp, dict):
                raise MarketplaceUnavailable("Runix FS Master returned malformed tenant response")
            policy = resp.get("policy")
            issued_token = resp.get("token")
            if not isinstance(policy, dict) or policy.get("tenant_id") != tenant_id:
                raise MarketplaceUnavailable("Runix FS Master returned malformed tenant response")
            if policy.get("root_prefix") != root_prefix:
                raise MeteringConflict("Runix FS Master assigned unexpected tenant root_prefix")
            if policy.get("suspended") is not False:
                raise MarketplaceDenied("Runix FS Master refused activation because tenant is suspended")
            if not isinstance(issued_token, str) or issued_token != candidate_token:
                raise MarketplaceUnavailable("Runix FS Master did not confirm issued tenant token")

            # Re-verify lease & stop fence AFTER network call.
            self.journal.assert_current(lease, clock=clock)

            commit_now = clock()
            commit_sec = instant(commit_now)
            with self.outbox.transaction():
                self.journal._assert_lease(lease, commit_now)
                purchase = self._purchase_for_license(work.license_arn)
                self.outbox.assert_not_stopped(purchase)
                cur_row = self.db.execute(
                    "SELECT state, fencing_epoch FROM runixfs_tenants WHERE license=?",
                    (work.license_arn,),
                ).fetchone()
                if cur_row is None or cur_row["state"] not in ("provisioning", "rollback_needed"):
                    raise MeteringConflict("Tenant state transitioned concurrently before activation")
                if cur_row["fencing_epoch"] > lease_epoch:
                    raise MarketplaceDenied("Provisioning lease superseded by newer epoch")
                self.ledger.activate(purchase, commit_now, commit_now)
                self.db.execute(
                    """UPDATE runixfs_tenants
                       SET state='active',
                           fencing_epoch=?,
                           activated_at=?,
                           suspended_at=NULL,
                           last_sampled_at=?,
                           token_sha256=?
                       WHERE license=?""",
                    (lease_epoch, commit_sec, commit_sec, token_sha256, work.license_arn),
                )
                row = self.db.execute(
                    "SELECT * FROM runixfs_tenants WHERE license=?", (work.license_arn,)
                ).fetchone()
                return self._to_provisioned(row, issued_token=candidate_token)
        except BaseException:
            if master_called:
                self._fenced_rollback(work.license_arn, tenant_id, lease_epoch, instant(clock()))
            else:
                # Even if Master timed out ambiguously, mark rollback_needed and
                # issue a fenced suspend so a slow Master reply cannot leave an
                # unbilled active tenant behind.
                self._fenced_rollback(work.license_arn, tenant_id, lease_epoch, instant(clock()))
            raise

    def _seal_bounded_with_deadline_recovery(
        self,
        purchase: Purchase,
        tenant_id: str,
        now: datetime,
        now_sec: int,
    ) -> tuple[dict, int]:
        """Seal completed UTC hours in <=24h slices without deadlocking on expired AWS windows."""
        manual_count = 0
        stream = self.ledger.status(purchase)
        completed_hour = (stream["observed"] // 3600) * 3600
        while completed_hour > stream["sealed"]:
            hour_idx = stream["sealed"] // 3600
            next_hour = (hour_idx + 1) * 3600
            stamp_sec = max(hour_idx * 3600, stream["started"])
            if now_sec >= deadline_for(stamp_sec):
                # AWS reporting deadline already passed for this hour; preserve
                # exact byte_seconds for manual Finance reconciliation and
                # advance the seal cursor to the next UTC hour boundary so live
                # hours never deadlock.
                hour_row = self.db.execute(
                    "SELECT byte_seconds FROM storage_hours WHERE license=? AND hour=?",
                    (purchase.license_arn, hour_idx),
                ).fetchone()
                byte_secs = int(hour_row[0]) if hour_row else 0
                carry_remainder = int(stream["remainder"])
                total_byte_secs = carry_remainder + byte_secs
                approx_bytes = total_byte_secs // 3600
                if self._record_manual_reconciliation(
                    purchase.license_arn,
                    tenant_id,
                    stream["sealed"],
                    next_hour,
                    approx_bytes,
                    "aws_reporting_deadline_passed",
                    now_sec,
                    byte_seconds=total_byte_secs,
                ):
                    manual_count += 1
                new_waived = int(stream["waived"]) + total_byte_secs
                self.db.execute(
                    """UPDATE storage_streams
                       SET sealed=?, remainder='0', waived=?
                       WHERE license=?""",
                    (next_hour, str(new_waived), purchase.license_arn),
                )
                stream = self.ledger.status(purchase)
                continue

            # Seal a contiguous batch of unexpired completed UTC hours (<=24h),
            # aligned strictly to UTC hour boundaries even when activation was mid-hour.
            max_slice = ((stream["sealed"] + 86400) // 3600) * 3600
            slice_end = min(completed_hour, max_slice)
            target = stream["sealed"]
            candidate = next_hour
            while candidate <= slice_end:
                h_stamp_sec = max(candidate - 3600, stream["started"])
                if now_sec >= deadline_for(h_stamp_sec):
                    break
                target = candidate
                candidate += 3600
            if target > stream["sealed"]:
                stream = self.ledger.seal(
                    purchase,
                    datetime.fromtimestamp(target, UTC),
                    now,
                )
            else:
                break
        return stream, manual_count

    def sample_and_meter(
        self,
        license_arn: str,
        *,
        clock=utc_now,
        max_gap_seconds: int = DEFAULT_MAX_GAP_SECONDS,
    ) -> SampleResult:
        """Poll authoritative reconciled usage from Runix FS Master and seal completed UTC hours.

        If sampler downtime exceeds `max_gap_seconds`, the unmeasured gap is NEVER
        backfilled with fabricated billable usage: a zero-byte continuity interval
        is appended and an explicit `metering_manual_reconciliation` audit row is
        recorded so billing remains accurate and deadlock-free.
        """
        if type(max_gap_seconds) is not int or not 1 <= max_gap_seconds <= 3600:
            raise ValueError("max_gap_seconds must be an integer in 1..=3600")
        now = clock()
        now_sec = instant(now)
        with self.outbox.transaction():
            row = self.db.execute(
                "SELECT * FROM runixfs_tenants WHERE license=?", (license_arn,)
            ).fetchone()
            if row is None:
                raise MarketplaceDenied("Tenant is not provisioned")
            if row["state"] != "active":
                raise MarketplaceDenied("Tenant is suspended; metering halted")
            purchase = self._purchase_for_license(license_arn)
            if self.outbox.stop_info(license_arn) is not None:
                raise MarketplaceDenied("Subscription stopped; run reconcile_revocations before metering")
            tenant_id = row["tenant_id"]
            last_sampled = row["last_sampled_at"]

        if now_sec < last_sampled:
            raise MarketplaceUnavailable("Metering clock moved backwards")

        # Authoritative reconciled usage from Master FsDir (outside SQLite lock).
        snapshot = self.admin.get_tenant(tenant_id)
        used_bytes, used_inodes = _validate_usage_snapshot(snapshot)
        policy = snapshot.get("policy")
        if not isinstance(policy, dict) or policy.get("suspended") is not False:
            raise MarketplaceDenied("Tenant is suspended on Runix FS Master; metering halted")

        appended = 0
        manual_count = 0
        with self.outbox.transaction():
            # Re-check stop state atomically before appending billable intervals.
            purchase = self._purchase_for_license(license_arn)
            self.outbox.assert_not_stopped(purchase)
            row = self.db.execute(
                "SELECT * FROM runixfs_tenants WHERE license=?", (license_arn,)
            ).fetchone()
            if row is None or row["state"] != "active":
                raise MarketplaceDenied("Tenant state changed during usage sample")
            cursor = row["last_sampled_at"]
            gap = now_sec - cursor
            if gap > max_gap_seconds:
                # Outage gap exceeded trusted sampling interval: NEVER fabricate
                # hours of point-in-time usage. Record for manual reconciliation
                # and advance observed cursor with 0-byte intervals so future
                # live hours continue metering cleanly.
                if self._record_manual_reconciliation(
                    license_arn,
                    tenant_id,
                    cursor,
                    now_sec,
                    used_bytes,
                    "sampler_gap_exceeded_zero_filled",
                    now_sec,
                ):
                    manual_count += 1
                interval_bytes = 0
            else:
                interval_bytes = used_bytes

            while cursor < now_sec:
                step_end = min(now_sec, cursor + 3600)
                event_id = f"runixfs:{tenant_id}:{cursor}:{step_end}"
                did_append = self.ledger.append(
                    purchase,
                    event_id,
                    datetime.fromtimestamp(cursor, UTC),
                    datetime.fromtimestamp(step_end, UTC),
                    interval_bytes,
                    now,
                )
                if did_append:
                    appended += 1
                cursor = step_end

            stream, sealed_manual = self._seal_bounded_with_deadline_recovery(
                purchase, tenant_id, now, now_sec
            )
            manual_count += sealed_manual
            self.db.execute(
                "UPDATE runixfs_tenants SET last_sampled_at=?, last_sampled_bytes=? WHERE license=?",
                (cursor, used_bytes, license_arn),
            )
            return SampleResult(
                tenant_id=tenant_id,
                license_arn=license_arn,
                used_bytes=used_bytes,
                used_inodes=used_inodes,
                appended_intervals=appended,
                sealed_through=stream["sealed"],
                observed=stream["observed"],
                manual_reconciliation_count=manual_count,
            )

    def reconcile_revocations(self, *, clock=utc_now) -> list[RevocationResult]:
        """Suspend every stopped/cancelled/rollback_needed tenant on Runix FS Master without deleting data.

        Per-tenant errors are isolated so one unreachable/failing tenant never
        blocks revoking other cancelled subscriptions (failures are recorded in
        `self.last_revocation_errors` and retried on the next sweep).
        """
        now = clock()
        now_sec = instant(now)
        self.journal.reconcile_stops(now)
        self.last_revocation_errors = []

        with self.outbox.transaction():
            candidate_rows = self.db.execute(
                """SELECT t.operation, t.license, t.tenant_id, t.state,
                          t.fencing_epoch, t.last_sampled_at, w.state AS work_state
                   FROM runixfs_tenants t
                   LEFT JOIN provisioning_work w ON w.operation = t.operation
                   WHERE t.state IN ('provisioning', 'active', 'rollback_needed')"""
            ).fetchall()

        targets = []
        for row in candidate_rows:
            stop = self.outbox.stop_info(row["license"])
            should_revoke = (
                row["state"] == "rollback_needed"
                or row["work_state"] == "stop_requested"
                or stop is not None
                or (
                    row["state"] == "provisioning"
                    and row["work_state"] in ("stop_requested", "stopped", "failed", "expired")
                )
            )
            if should_revoke:
                targets.append(dict(row))

        revoked = []
        for target in targets:
            license_arn = target["license"]
            tenant_id = target["tenant_id"]
            min_epoch = target["fencing_epoch"]
            try:
                try:
                    snap = self.admin.suspend_tenant(tenant_id, min_epoch=min_epoch)
                except KeyError:
                    # Tenant was never created on Master (e.g. crash before Master upsert).
                    snap = None

                if snap is None:
                    final_bytes = 0
                    final_inodes = 0
                    confirmed_epoch = min_epoch + 1
                else:
                    policy = snap.get("policy") if isinstance(snap, dict) else None
                    if not isinstance(policy, dict) or policy.get("suspended") is not True:
                        raise MarketplaceUnavailable(
                            f"Runix FS Master did not confirm suspended=true for '{tenant_id}'"
                        )
                    final_bytes, final_inodes = _validate_usage_snapshot(snap)
                    raw_epoch = policy.get("fencing_epoch", min_epoch + 1)
                    confirmed_epoch = raw_epoch if type(raw_epoch) is int and raw_epoch >= 0 else min_epoch + 1

                with self.outbox.transaction():
                    if target["state"] == "active" and now_sec > target["last_sampled_at"]:
                        # Capture final pre-cutoff reconciled usage snapshot for
                        # Finance settlement audit (MeteringOutbox forbids normal
                        # enqueue once lifecycle stop is recorded).
                        self._record_manual_reconciliation(
                            license_arn,
                            tenant_id,
                            target["last_sampled_at"],
                            now_sec,
                            final_bytes,
                            "final_revocation_settlement_snapshot",
                            now_sec,
                        )
                    self.db.execute(
                        """UPDATE runixfs_tenants
                           SET state='suspended',
                               suspended_at=?,
                               last_sampled_bytes=?,
                               fencing_epoch=MAX(fencing_epoch, ?)
                           WHERE license=?
                             AND state IN ('provisioning', 'active', 'rollback_needed')""",
                        (now_sec, final_bytes, confirmed_epoch, license_arn),
                    )
                revoked.append(
                    RevocationResult(
                        tenant_id=tenant_id,
                        license_arn=license_arn,
                        suspended_at=datetime.fromtimestamp(now_sec, UTC),
                        final_used_bytes=final_bytes,
                        final_used_inodes=final_inodes,
                    )
                )
            except Exception as exc:
                self.last_revocation_errors.append((tenant_id, f"{type(exc).__name__}: {exc}"))
                continue
        return revoked
