"""Real Runix FS tenant provisioning, authoritative usage metering, and revocation driver.

Bridges the fenced Marketplace provisioning journal (`marketplace_provisioning`),
exact byte-time storage ledger (`marketplace_storage_usage`), and PAYG metering
outbox (`marketplace_metering`) to the secured Runix FS Master Admin Web API
(`/api/admin/tenants*`).

Security & funds-safety invariants:
- Raw tenant access tokens are NEVER persisted in SQLite or logged; only their
  SHA-256 digest is recorded for audit/rotation tracking.
- HTTP redirects are rejected so Admin Bearer credentials can never leak to a
  redirect target; cleartext HTTP is restricted strictly to local loopback.
- Network calls to Runix FS Master never hold a SQLite write transaction lock.
- If a license stop/cancellation arrives while provisioning is in flight, the
  driver immediately suspends the tenant on Runix FS Master (fail-closed) and
  refuses to activate billable metering.
- Cancellation/revocation suspends tenant RPC & Web access immediately WITHOUT
  deleting customer data, preserving data for export/retention.
"""

import hashlib
import json
import re
import ssl
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from datetime import datetime, timezone
from urllib.parse import quote, urlsplit

from marketplace_adapter import MarketplaceDenied, MarketplaceUnavailable, Purchase
from marketplace_metering import MeteringConflict, instant
from marketplace_payg_license import utc_now

UTC = timezone.utc
MAX_RESPONSE_BYTES = 1024 * 1024
DEFAULT_TIMEOUT_SECONDS = 10.0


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


class RunixFsAdminClient:
    """Authenticated HTTP/HTTPS client for Runix FS Master `/api/admin/tenants*`."""

    def __init__(
        self,
        base_url: str,
        admin_token: str,
        *,
        ca_file: str | None = None,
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

        self.base_url = base_url.rstrip("/")
        self._admin_token = admin_token
        self.timeout = float(timeout)
        self._ssl_ctx = None
        if parsed.scheme == "https":
            self._ssl_ctx = ssl.create_default_context(cafile=ca_file)
            self._ssl_ctx.minimum_version = ssl.TLSVersion.TLSv1_2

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
        return self._request("POST", "/api/admin/tenants", body)

    def get_tenant(self, tenant_id: str) -> dict:
        return self._request("GET", f"/api/admin/tenants/{quote(tenant_id, safe='')}")

    def suspend_tenant(self, tenant_id: str) -> dict:
        return self._request("POST", f"/api/admin/tenants/{quote(tenant_id, safe='')}/suspend", {})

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
                    state TEXT NOT NULL CHECK(state IN ('active', 'suspended')),
                    activated_at INTEGER NOT NULL,
                    suspended_at INTEGER,
                    last_sampled_at INTEGER NOT NULL,
                    last_sampled_bytes INTEGER NOT NULL DEFAULT 0,
                    token_sha256 TEXT NOT NULL
                )"""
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
            issued_token=issued_token,
        )

    def inspect_tenant(self, license_arn: str) -> ProvisionedTenant | None:
        row = self.db.execute(
            "SELECT * FROM runixfs_tenants WHERE license=?", (license_arn,)
        ).fetchone()
        return self._to_provisioned(row) if row is not None else None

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
        tenant_id = derive_tenant_id(work.organization_id, work.license_arn)
        root_prefix = f"/tenants/{tenant_id}"

        with self.outbox.transaction():
            existing = self.db.execute(
                "SELECT * FROM runixfs_tenants WHERE license=?", (work.license_arn,)
            ).fetchone()
            if existing is not None:
                if existing["state"] != "active":
                    raise MarketplaceDenied("Tenant is already suspended and cannot be reactivated via provision")
                if (existing["operation"], existing["org"], existing["tenant_id"]) != (
                    work.operation_key,
                    work.organization_id,
                    tenant_id,
                ):
                    raise MeteringConflict("Existing Runix FS tenant mapping differs from work item")
                return self._to_provisioned(existing)

        # Call Runix FS Master Admin Web API OUTSIDE SQLite transaction lock.
        resp = self.admin.upsert_tenant(
            tenant_id,
            max_bytes=max_bytes,
            max_inodes=max_inodes,
            root_prefix=root_prefix,
            read_only=False,
            suspended=False,
        )
        policy = resp.get("policy")
        issued_token = resp.get("token")
        if not isinstance(policy, dict) or policy.get("tenant_id") != tenant_id:
            raise MarketplaceUnavailable("Runix FS Master returned malformed tenant response")
        if policy.get("root_prefix") != root_prefix:
            raise MeteringConflict("Runix FS Master assigned unexpected tenant root_prefix")
        if not isinstance(issued_token, str) or not issued_token:
            raise MarketplaceUnavailable("Runix FS Master did not return initial tenant token")
        token_sha256 = hashlib.sha256(issued_token.encode("utf-8")).hexdigest()

        # Re-verify lease & stop fence AFTER network call. If a cancellation
        # landed concurrently while provisioning was in flight, immediately
        # suspend the newly created tenant on Runix FS Master (fail-closed!).
        try:
            self.journal.assert_current(lease, clock=clock)
        except BaseException:
            try:
                self.admin.suspend_tenant(tenant_id)
            except Exception:
                pass
            raise

        now = clock()
        now_sec = instant(now)
        try:
            with self.outbox.transaction():
                # Re-check lease & stop state inside the atomic commit transaction.
                self.journal._assert_lease(lease, now)
                purchase = self._purchase_for_license(work.license_arn)
                self.outbox.assert_not_stopped(purchase)
                self.ledger.activate(purchase, now, now)
                self.db.execute(
                    """INSERT INTO runixfs_tenants (
                        operation, license, org, tenant_id, root_prefix,
                        max_bytes, max_inodes, state, activated_at, suspended_at,
                        last_sampled_at, last_sampled_bytes, token_sha256
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, 'active', ?, NULL, ?, 0, ?)""",
                    (
                        work.operation_key,
                        work.license_arn,
                        work.organization_id,
                        tenant_id,
                        root_prefix,
                        max_bytes,
                        max_inodes,
                        now_sec,
                        now_sec,
                        token_sha256,
                    ),
                )
                row = self.db.execute(
                    "SELECT * FROM runixfs_tenants WHERE license=?", (work.license_arn,)
                ).fetchone()
                return self._to_provisioned(row, issued_token=issued_token)
        except BaseException:
            # Fail closed on Master if the atomic SQLite commit aborted.
            try:
                self.admin.suspend_tenant(tenant_id)
            except Exception:
                pass
            raise

    def sample_and_meter(self, license_arn: str, *, clock=utc_now) -> SampleResult:
        """Poll authoritative reconciled usage from Runix FS Master and seal completed UTC hours."""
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

        appended = 0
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
            while cursor < now_sec:
                step_end = min(now_sec, cursor + 3600)
                event_id = f"runixfs:{tenant_id}:{cursor}:{step_end}"
                did_append = self.ledger.append(
                    purchase,
                    event_id,
                    datetime.fromtimestamp(cursor, UTC),
                    datetime.fromtimestamp(step_end, UTC),
                    used_bytes,
                    now,
                )
                if did_append:
                    appended += 1
                cursor = step_end

            stream = self.ledger.status(purchase)
            completed_hour = (stream["observed"] // 3600) * 3600
            if completed_hour > stream["sealed"]:
                stream = self.ledger.seal(
                    purchase,
                    datetime.fromtimestamp(completed_hour, UTC),
                    now,
                )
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
            )

    def reconcile_revocations(self, *, clock=utc_now) -> list[RevocationResult]:
        """Suspend every stopped/cancelled tenant on Runix FS Master without deleting data."""
        now = clock()
        now_sec = instant(now)
        self.journal.reconcile_stops(now)

        with self.outbox.transaction():
            active_rows = self.db.execute(
                """SELECT t.operation, t.license, t.tenant_id, w.state AS work_state
                   FROM runixfs_tenants t
                   LEFT JOIN provisioning_work w ON w.operation = t.operation
                   WHERE t.state = 'active'"""
            ).fetchall()

        targets = []
        for row in active_rows:
            if row["work_state"] == "stop_requested" or self.outbox.stop_info(row["license"]) is not None:
                targets.append((row["license"], row["tenant_id"]))

        revoked = []
        for license_arn, tenant_id in targets:
            # Immediately revoke tenant access on Runix FS Master (data preserved).
            snap = self.admin.suspend_tenant(tenant_id)
            usage = snap.get("usage") if isinstance(snap, dict) else {}
            final_bytes = int(usage.get("used_bytes", 0)) if isinstance(usage, dict) else 0
            final_inodes = int(usage.get("used_inodes", 0)) if isinstance(usage, dict) else 0
            with self.outbox.transaction():
                self.db.execute(
                    """UPDATE runixfs_tenants
                       SET state='suspended', suspended_at=?, last_sampled_bytes=?
                       WHERE license=? AND state='active'""",
                    (now_sec, final_bytes, license_arn),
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
        return revoked
