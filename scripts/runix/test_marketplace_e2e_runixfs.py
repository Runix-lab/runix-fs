"""Real full-stack loopback E2E acceptance test against compiled Runix FS binaries.

Starts REAL compiled `curvine-server` (Master + Worker) with enterprise
authentication, mount redaction, and multi-tenant hard quotas enabled, drives
onboarding through `ControlPlaneApp` + `ProvisioningJournal` +
`RunixFsProvisioningDriver`, executes real `curvine-cli` reads/writes/checksums,
verifies cross-tenant denial and hard-quota rejection, seals authoritative
`used_bytes` into `MeteringOutbox` (`BatchMeterUsage`), and verifies real-time
revocation on cancellation while preserving customer data for export.
"""

import hashlib
import io
import json
import os
import signal
import socket
import subprocess
import tempfile
import time
import unittest
import urllib.error
import urllib.request
from datetime import datetime, timedelta, timezone
from pathlib import Path
from urllib.parse import urlencode

import jwt
from cryptography.hazmat.primitives.asymmetric import rsa

from control_plane_auth import AccessTokenVerifier
from control_plane_http import ControlPlaneApp
from marketplace_adapter import MarketplaceDenied, Purchase
from marketplace_agreement import AgreementSnapshot
from marketplace_metering import MeteringOutbox
from marketplace_payg_license import PaygLicenseState
from marketplace_provisioning import LocalProfile, ProvisioningJournal
from marketplace_registration import Principal, RegistrationRegistry
from marketplace_runixfs_driver import RunixFsAdminClient, RunixFsProvisioningDriver
from marketplace_storage_usage import StorageUsageLedger

UTC = timezone.utc
REPO_ROOT = Path(__file__).resolve().parents[2]
SERVER_BIN = REPO_ROOT / "target" / "debug" / "curvine-server"
CLI_BIN = REPO_ROOT / "target" / "debug" / "curvine-cli"

SELLER = "712565469991"
BUYER = "210987654321"
PRODUCT_ID = "prod-xw6kihs3wveu2"
PRODUCT_CODE = "m9i25gk20n1l4tvuild27fwd"
ISSUER = "https://auth.runixcloud.io"
AUDIENCE = "https://fs.runixcloud.io"
LICENSE = "arn:aws:license-manager::210987654321:license:l-livee2e001"
AGREEMENT = "agmt-livee2e001"
PROFILE = LocalProfile(
    name="live-loopback-e2e",
    image_id="sha256:" + "e" * 64,
    source_commit="f" * 40,
)


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def _make_rs256_jwk_and_token(kid: str, sub: str, now: datetime) -> tuple[dict, str]:
    priv = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    pub_jwk = json.loads(jwt.algorithms.RSAAlgorithm.to_jwk(priv.public_key()))
    pub_jwk.update({"kid": kid, "alg": "RS256", "use": "sig", "key_ops": ["verify"]})
    token = jwt.encode(
        {
            "iss": ISSUER,
            "aud": AUDIENCE,
            "sub": sub,
            "client_id": "runix-console",
            "jti": "jti-live-e2e-001",
            "scope": "runix:fs",
            "iat": int(now.timestamp()),
            "exp": int((now + timedelta(minutes=10)).timestamp()),
        },
        priv,
        algorithm="RS256",
        headers={"typ": "at+jwt", "kid": kid},
    )
    return {"keys": [pub_jwk]}, token


class _StubGateway:
    def __init__(self, purchase):
        self.seller_account = SELLER
        self.product_code = PRODUCT_CODE
        self._purchase = purchase

    def resolve_registration(self, _token):
        return self._purchase


class _StubReader:
    def __init__(self):
        self.seller_account = SELLER
        self.product_code = PRODUCT_CODE
        self.product_id = PRODUCT_ID

    def describe(self, purchase, observed_at):
        return AgreementSnapshot(
            agreement_id=purchase.agreement_id,
            status="ACTIVE",
            starts_at=observed_at - timedelta(hours=1),
            ends_at=None,
            observed_at=observed_at,
        )


def _wsgi_call(app, method: str, path: str, *, body: bytes = b"", content_type: str = "", auth: str = ""):
    status_box = {}
    environ = {
        "REQUEST_METHOD": method,
        "PATH_INFO": path,
        "QUERY_STRING": "",
        "SERVER_NAME": "127.0.0.1",
        "SERVER_PORT": "8080",
        "HTTP_HOST": "127.0.0.1:8080",
        "REMOTE_ADDR": "127.0.0.1",
        "wsgi.url_scheme": "http",
        "wsgi.input": io.BytesIO(body),
        "CONTENT_LENGTH": str(len(body)) if body else "",
    }
    if content_type:
        environ["CONTENT_TYPE"] = content_type
    if auth:
        environ["HTTP_AUTHORIZATION"] = auth

    def start_response(status, headers):
        status_box["code"] = int(status.split(" ", 1)[0])
        status_box["headers"] = headers

    raw = b"".join(app(environ, start_response))
    return status_box["code"], json.loads(raw.decode("utf-8"))


def _wait_http_ok(url: str, timeout_s: float = 20.0):
    deadline = time.monotonic() + timeout_s
    last_err = None
    while time.monotonic() < deadline:
        try:
            with urllib.request.urlopen(url, timeout=1.0) as resp:
                if resp.status == 200:
                    return
        except Exception as exc:
            last_err = exc
        time.sleep(0.2)
    raise RuntimeError(f"Timed out waiting for {url}: {last_err}")


def _wait_worker_registered(admin_url: str, admin_token: str, timeout_s: float = 20.0):
    deadline = time.monotonic() + timeout_s
    req = urllib.request.Request(
        f"{admin_url}/api/workers",
        headers={"Authorization": f"Bearer {admin_token}"},
    )
    while time.monotonic() < deadline:
        try:
            with urllib.request.urlopen(req, timeout=1.0) as resp:
                data = json.loads(resp.read().decode("utf-8"))
                live = data.get("live_workers") if isinstance(data, dict) else data
                if isinstance(live, list) and len(live) >= 1:
                    return
        except Exception:
            pass
        time.sleep(0.25)
    raise RuntimeError("Timed out waiting for Runix FS Worker to register with Master")


@unittest.skipUnless(
    SERVER_BIN.exists() and CLI_BIN.exists(),
    "Compiled curvine-server and curvine-cli binaries required for live E2E test",
)
class LiveRunixFsMarketplaceE2ETests(unittest.TestCase):
    def test_full_marketplace_to_live_runixfs_cluster_lifecycle(self):
        with tempfile.TemporaryDirectory(prefix="runixfs-live-e2e-") as tmp:
            tmp_path = Path(tmp)
            rpc_port = _free_port()
            raft_port = _free_port()
            web_port = _free_port()
            worker_rpc = _free_port()
            worker_web = _free_port()

            admin_token = "e2e_admin_super_secret_0123456789abcdef"
            worker_token = "e2e_worker_super_secret_0123456789abcdef"

            meta_dir = tmp_path / "meta"
            journal_dir = tmp_path / "journal"
            worker_data = tmp_path / "worker_data"
            worker_data.mkdir(parents=True)

            server_conf = tmp_path / "cluster.toml"
            server_conf.write_text(
                f"""
format_master = true
format_worker = true
testing = false
cluster_id = "runixfs-e2e"

[master]
hostname = "127.0.0.1"
rpc_port = {rpc_port}
web_port = {web_port}
io_threads = 2
worker_threads = 2
meta_dir = "{meta_dir}"
redact_mount_secrets_in_rpc = true
allow_privileged_mount_secrets_in_rpc = true
web_write_enabled = false

[master.log]
level = "warn"
log_dir = "stdout"

[journal]
enable = true
hostname = "127.0.0.1"
rpc_port = {raft_port}
journal_dir = "{journal_dir}"
journal_addrs = [{{ id = 1, hostname = "127.0.0.1", port = {raft_port} }}]

[worker]
hostname = "127.0.0.1"
rpc_port = {worker_rpc}
web_port = {worker_web}
io_threads = 2
worker_threads = 2
data_dir = ["[DISK]{worker_data}"]

[worker.log]
level = "warn"
log_dir = "stdout"

[client]
hostname = "127.0.0.1"
master_addrs = [{{ hostname = "127.0.0.1", port = {rpc_port} }}]
replicas = 1
short_circuit = false
rpc_retry_max_duration_ms = 2000
conn_retry_max_duration_ms = 2000
rpc_timeout_ms = 3000
conn_timeout_ms = 3000

[security]
auth_enabled = true
web_auth_enabled = true
admin_token = "{admin_token}"
worker_token = "{worker_token}"
client_auth_token = "{worker_token}"
""",
                encoding="utf-8",
            )

            master_log = open(tmp_path / "master.log", "wb")
            worker_log = open(tmp_path / "worker.log", "wb")
            master_proc = None
            worker_proc = None
            try:
                master_proc = subprocess.Popen(
                    [str(SERVER_BIN), "--service", "master", "--conf", str(server_conf)],
                    stdout=master_log,
                    stderr=subprocess.STDOUT,
                )
                admin_url = f"http://127.0.0.1:{web_port}"
                _wait_http_ok(f"{admin_url}/healthz", timeout_s=25.0)

                worker_proc = subprocess.Popen(
                    [str(SERVER_BIN), "--service", "worker", "--conf", str(server_conf)],
                    stdout=worker_log,
                    stderr=subprocess.STDOUT,
                )
                _wait_worker_registered(admin_url, admin_token, timeout_s=25.0)

                # 1. Verify Master Web API rejects unauthenticated access (401).
                with self.assertRaises(urllib.error.HTTPError) as ctx:
                    urllib.request.urlopen(f"{admin_url}/api/admin/tenants", timeout=2.0)
                self.assertEqual(ctx.exception.code, 401)

                # 2. Run Marketplace ControlPlaneApp registration + org binding.
                db_path = str(tmp_path / "marketplace.db")
                now = datetime.now(UTC).replace(microsecond=0)
                jwks, jwt_tok = _make_rs256_jwk_and_token("k1", "buyer-sub-1", now)
                verifier = AccessTokenVerifier(
                    issuer=ISSUER,
                    audience=AUDIENCE,
                    client_ids=["runix-console"],
                    jwks=jwks,
                )
                purchase = Purchase(BUYER, LICENSE, PRODUCT_CODE, AGREEMENT)
                gateway = _StubGateway(purchase)
                app = ControlPlaneApp(
                    db_path, SELLER, PRODUCT_CODE, verifier, "http://127.0.0.1:8080", gateway=gateway
                )

                # Bootstrap personal organization for authenticated buyer.
                outbox = MeteringOutbox(db_path, SELLER, PRODUCT_CODE)
                try:
                    registry = RegistrationRegistry(outbox, gateway, ISSUER)
                    org_id = registry.create_personal_organization(
                        Principal(ISSUER, "buyer-sub-1", now + timedelta(minutes=10)), now
                    )
                finally:
                    outbox.close()

                # POST /marketplace/register
                code, reg_resp = _wsgi_call(
                    app,
                    "POST",
                    "/marketplace/register",
                    body=urlencode({"x-amzn-marketplace-token": "aws-live-token"}).encode(),
                    content_type="application/x-www-form-urlencoded",
                )
                self.assertEqual(code, 202, reg_resp)
                claim = reg_resp["claim"]

                # POST /api/marketplace/bind with signed RS256 RFC 9068 JWT
                code, bind_resp = _wsgi_call(
                    app,
                    "POST",
                    "/api/marketplace/bind",
                    body=json.dumps({"organization_id": org_id, "claim": claim}).encode(),
                    content_type="application/json",
                    auth=f"Bearer {jwt_tok}",
                )
                self.assertEqual(code, 200, bind_resp)
                intent_id = bind_resp["intent_id"]

                # 3. License update + fenced lease + real provisioning on LIVE Rust Master!
                outbox = MeteringOutbox(db_path, SELLER, PRODUCT_CODE)
                try:
                    licenses = PaygLicenseState(outbox, PRODUCT_ID, reader=_StubReader())
                    ledger = StorageUsageLedger(outbox)
                    journal = ProvisioningJournal(licenses, PROFILE, max_slots=8)
                    admin_client = RunixFsAdminClient(admin_url, admin_token)
                    driver = RunixFsProvisioningDriver(journal, ledger, admin_client)

                    t0 = now.replace(minute=0, second=0)
                    if t0 > now:
                        t0 -= timedelta(hours=1)
                    licenses.record_update(
                        {
                            "version": "0",
                            "id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                            "detail-type": "License Updated - Manufacturer",
                            "source": "aws.agreement-marketplace",
                            "account": SELLER,
                            "time": t0.strftime("%Y-%m-%dT%H:%M:%SZ"),
                            "region": "us-east-1",
                            "resources": [f"arn:aws:aws-marketplace::aws:agreement:{AGREEMENT}"],
                            "detail": {
                                "catalog": "AWSMarketplace",
                                "agreement": {"id": AGREEMENT},
                                "acceptor": {"accountId": BUYER},
                                "proposer": {"accountId": SELLER},
                                "product": {"id": PRODUCT_ID, "code": PRODUCT_CODE},
                                "license": {"arn": LICENSE},
                            },
                        },
                        now,
                    )
                    work = journal.reserve(intent_id, clock=lambda: now)
                    lease = journal.claim(work.operation_key, "e2e-worker", clock=lambda: now)

                    # Hard cap: 8192 bytes, 10 inodes.
                    tenant = driver.provision(
                        lease, max_bytes=8192, max_inodes=10, clock=lambda: now
                    )
                    self.assertEqual(tenant.state, "active")
                    self.assertTrue(tenant.issued_token.startswith("rnx_"))

                    # Also create a second tenant to verify real cross-tenant denial via CLI!
                    admin_client.upsert_tenant("other_tenant", max_bytes=8192, max_inodes=10)

                    def write_client_conf(name: str, token: str) -> Path:
                        p = tmp_path / f"{name}.toml"
                        p.write_text(
                            f"""
[client]
hostname = "127.0.0.1"
master_addrs = [{{ hostname = "127.0.0.1", port = {rpc_port} }}]
replicas = 1
short_circuit = false
rpc_retry_max_duration_ms = 2000
conn_retry_max_duration_ms = 2000
rpc_timeout_ms = 3000
conn_timeout_ms = 3000

[security]
client_auth_token = "{token}"
""",
                            encoding="utf-8",
                        )
                        return p

                    tenant_conf = write_client_conf("tenant_a", tenant.issued_token)
                    admin_conf = write_client_conf("admin", admin_token)

                    def run_cli(conf_path: Path, *args: str) -> subprocess.CompletedProcess:
                        return subprocess.run(
                            [str(CLI_BIN), "--conf", str(conf_path), *args],
                            capture_output=True,
                            text=True,
                            timeout=15,
                        )

                    # 4. Real CLI write + read + SHA-256 checksum inside tenant namespace!
                    r = run_cli(tenant_conf, "fs", "mkdir", f"{tenant.root_prefix}/work")
                    self.assertEqual(r.returncode, 0, f"mkdir failed: {r.stdout} {r.stderr}")

                    src_data = b"RunixFS-Enterprise-Marketplace-Payload!" * 100  # 3900 bytes
                    src_file = tmp_path / "payload.bin"
                    dst_file = tmp_path / "payload_out.bin"
                    src_file.write_bytes(src_data)
                    remote_path = f"{tenant.root_prefix}/work/payload.bin"

                    r = run_cli(tenant_conf, "fs", "put", str(src_file), remote_path)
                    self.assertEqual(r.returncode, 0, f"put failed: {r.stdout} {r.stderr}")

                    r = run_cli(tenant_conf, "fs", "get", remote_path, str(dst_file))
                    self.assertEqual(r.returncode, 0, f"get failed: {r.stdout} {r.stderr}")
                    self.assertEqual(
                        hashlib.sha256(dst_file.read_bytes()).hexdigest(),
                        hashlib.sha256(src_data).hexdigest(),
                    )

                    # 5. Cross-tenant CLI access DENIED!
                    cross = run_cli(tenant_conf, "fs", "ls", "/tenants/other_tenant")
                    self.assertNotEqual(
                        cross.returncode,
                        0,
                        f"cross-tenant ls MUST fail: {cross.stdout} {cross.stderr}",
                    )

                    # 6. Hard storage quota (8192 bytes) blocks over-quota write (3900 + 6000 > 8192)!
                    big_file = tmp_path / "too_big.bin"
                    big_file.write_bytes(b"X" * 6000)
                    over = run_cli(
                        tenant_conf,
                        "fs",
                        "put",
                        str(big_file),
                        f"{tenant.root_prefix}/work/too_big.bin",
                    )
                    self.assertNotEqual(
                        over.returncode,
                        0,
                        f"over-quota put MUST fail: {over.stdout} {over.stderr}",
                    )

                    # 7. Authoritative metering sample from LIVE Rust Master -> seals UTC hour into outbox!
                    t_next = (now.replace(minute=0, second=0) + timedelta(hours=1))
                    sample = driver.sample_and_meter(LICENSE, clock=lambda: t_next)
                    self.assertEqual(sample.used_bytes, len(src_data))
                    self.assertGreaterEqual(sample.appended_intervals, 1)
                    self.assertEqual(sample.sealed_through, int(t_next.timestamp()))
                    usage_row = outbox.db.execute(
                        "SELECT dimension, state FROM usage WHERE license=?", (LICENSE,)
                    ).fetchone()
                    self.assertIsNotNone(usage_row)
                    self.assertEqual(usage_row["dimension"], "storage_gib_hour")
                    self.assertEqual(usage_row["state"], "pending")

                    # 8. Cancellation event -> real-time suspension on LIVE Rust Master!
                    t_cancel = t_next + timedelta(minutes=2)
                    licenses.negative.apply(
                        {
                            "version": "0",
                            "id": "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                            "detail-type": "Purchase Agreement Ended - Proposer",
                            "source": "aws.agreement-marketplace",
                            "account": SELLER,
                            "time": t_cancel.strftime("%Y-%m-%dT%H:%M:%SZ"),
                            "region": "us-east-1",
                            "resources": [f"arn:aws:aws-marketplace::aws:agreement:{AGREEMENT}"],
                            "detail": {
                                "catalog": "AWSMarketplace",
                                "agreement": {"id": AGREEMENT, "status": "CANCELLED"},
                                "acceptor": {"accountId": BUYER},
                                "proposer": {"accountId": SELLER},
                                "product": {"id": PRODUCT_ID, "code": PRODUCT_CODE},
                            },
                        },
                        t_cancel,
                    )
                    revoked = driver.reconcile_revocations(clock=lambda: t_cancel)
                    self.assertEqual(len(revoked), 1)
                    self.assertEqual(revoked[0].final_used_bytes, len(src_data))

                    # Suspended tenant CLI stat IMMEDIATELY fails!
                    denied = run_cli(tenant_conf, "fs", "stat", remote_path)
                    self.assertNotEqual(
                        denied.returncode,
                        0,
                        f"suspended tenant MUST be rejected: {denied.stdout} {denied.stderr}",
                    )
                    with self.assertRaises(MarketplaceDenied):
                        driver.sample_and_meter(LICENSE, clock=lambda: t_cancel)

                    # Customer data is PRESERVED on disk for export (verified via Admin CLI)!
                    preserved = run_cli(admin_conf, "fs", "stat", remote_path)
                    self.assertEqual(
                        preserved.returncode,
                        0,
                        f"admin stat on preserved data failed: {preserved.stdout} {preserved.stderr}",
                    )
                finally:
                    outbox.close()
            finally:
                for proc in (worker_proc, master_proc):
                    if proc is not None and proc.poll() is None:
                        proc.send_signal(signal.SIGTERM)
                        try:
                            proc.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            proc.kill()
                            proc.wait(timeout=5)
                master_log.close()
                worker_log.close()


if __name__ == "__main__":
    unittest.main()
