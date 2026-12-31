"""Unit and live-socket tests for control_plane_wsgi reverse-proxy bridge."""

import http.client
import io
import json
import os
import tempfile
import threading
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest.mock import Mock
from urllib.parse import urlencode
from wsgiref.util import setup_testing_defaults

import boto3
import jwt
from botocore.stub import Stubber
from cryptography.hazmat.primitives.asymmetric import rsa
from jwt.algorithms import RSAAlgorithm

from control_plane_auth import AccessTokenVerifier
from control_plane_browser import BrowserAccountApp
from control_plane_http import ControlPlaneApp, QuietRequestHandler
from control_plane_oidc import CodeTokenClient, OidcProvider
from control_plane_wsgi import (
    ThreadingWSGIServer,
    TrustedProxyMiddleware,
    build_wsgi_app,
    create_app,
    main as wsgi_main,
    parse_trusted_proxies,
    read_private_json_config,
)
from marketplace_adapter import ContractGateway, RegistrationGateway
from marketplace_metering import MeteringOutbox
from marketplace_registration import RegistrationRegistry

ISSUER = "https://identity.example.test"
ORIGIN = "https://fs.example.test"
SELLER = "999999999999"
PRODUCT = "synthetic-product"
PURCHASE = dict(
    CustomerAWSAccountId="123456789012",
    LicenseArn="arn:aws:license-manager:us-east-1:999999999999:license:wsgi-test",
    ProductCode=PRODUCT,
    Metadata={"AgreementId": "agmt-wsgi"},
)


class TrustedProxyMiddlewareTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.private = rsa.generate_private_key(public_exponent=65537, key_size=2048)
        public = json.loads(RSAAlgorithm.to_jwk(cls.private.public_key()))
        public.update(kid="wsgi-test-key", use="sig", alg="RS256")
        cls.jwks = {"keys": [public]}
        cls.verifier = AccessTokenVerifier(ISSUER, "runix-fs-api", ["console-test"], cls.jwks)

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        os.chmod(self.temp.name, 0o700)
        self.database = str(Path(self.temp.name) / "control.sqlite")
        self.client = boto3.client(
            "meteringmarketplace",
            region_name="us-east-1",
            aws_access_key_id="test-only",
            aws_secret_access_key="test-only",
        )
        sts = Mock()
        sts.get_caller_identity.return_value = {"Account": SELLER}
        self.gateway = RegistrationGateway(sts, self.client, SELLER, PRODUCT)
        self.api = ControlPlaneApp(self.database, SELLER, PRODUCT, self.verifier, ORIGIN, self.gateway)
        self.wrapped = TrustedProxyMiddleware(self.api)

    def tearDown(self):
        self.temp.cleanup()

    def _call(self, app, path, method="GET", body=b"", content_type="application/json", **overrides):
        environ = {}
        setup_testing_defaults(environ)
        route, _, query = path.partition("?")
        environ.update(
            PATH_INFO=route,
            QUERY_STRING=query,
            REQUEST_METHOD=method,
            HTTP_HOST="fs.example.test",
            REMOTE_ADDR="127.0.0.1",
            CONTENT_TYPE=content_type,
            CONTENT_LENGTH=str(len(body)),
            **{"wsgi.url_scheme": "http", "wsgi.input": io.BytesIO(body)},
        )
        environ.update(overrides)
        resp = {}

        def start(status, headers):
            resp["status"] = int(status.split(" ")[0])
            resp["headers"] = headers

        resp["raw"] = b"".join(app(environ, start))
        resp["environ"] = environ
        return resp

    def test_rejects_wildcard_overbroad_nonstrict_and_mapped_trusted_proxies(self):
        invalid_cases = [
            [],
            ["0.0.0.0/0"],
            ["::/0"],
            ["0.0.0.0/1"],
            ["128.0.0.0/1"],
            ["::/1"],
            ["172.30.240.2/24"],  # non-strict host bits
            ["::ffff:127.0.0.1/128"],  # IPv4-mapped IPv6 CIDR
            ["::ffff:0:0/96"],
            ["0.0.0.0/32"],  # unspecified
            ["::/128"],  # unspecified
            [""],
            "127.0.0.1/32",
            [f"127.0.0.{i}/32" for i in range(1, 18)],  # exceeds max 16
        ]
        for bad in invalid_cases:
            with self.assertRaises(ValueError, msg=f"Should reject {bad!r}"):
                parse_trusted_proxies(bad)

    def test_trusted_loopback_proxy_promotes_https_and_serves_live_and_register(self):
        live = self._call(self.wrapped, "/health/live", HTTP_X_FORWARDED_PROTO="https")
        self.assertEqual(live["status"], 200)
        self.assertEqual(json.loads(live["raw"]), {"status": "running"})

        with Stubber(self.client) as stub:
            stub.add_response("resolve_customer", PURCHASE, {"RegistrationToken": "tok-1"})
            reg = self._call(
                self.wrapped,
                "/marketplace/register",
                method="POST",
                body=urlencode({"x-amzn-marketplace-token": "tok-1"}).encode(),
                content_type="application/x-www-form-urlencoded",
                HTTP_X_FORWARDED_PROTO="https",
            )
            stub.assert_no_pending_responses()
        self.assertEqual(reg["status"], 202)
        self.assertEqual(json.loads(reg["raw"])["status"], "pending_account_binding")

    def test_ipv6_loopback_scope_id_and_ipv4_mapped_handling(self):
        for trusted_peer in ("::1", "::1%lo0", "::ffff:127.0.0.1", "::ffff:7f00:1"):
            resp = self._call(
                self.wrapped,
                "/health/live",
                REMOTE_ADDR=trusted_peer,
                HTTP_X_FORWARDED_PROTO="https",
            )
            self.assertEqual(resp["status"], 200, f"Expected 200 for trusted peer {trusted_peer!r}")

        for bad_peer in (
            "",
            None,
            "[::1]",
            "127.0.0.1%garbage",
            "203.0.113.10",
            "::ffff:203.0.113.10",
            "fe80::1%eth0",
        ):
            resp = self._call(
                self.wrapped,
                "/health/live",
                REMOTE_ADDR=bad_peer,
                HTTP_X_FORWARDED_PROTO="https",
            )
            self.assertEqual(resp["status"], 426, f"Expected 426 for untrusted peer {bad_peer!r}")

    def test_pre_promoted_wsgi_url_scheme_is_reset_fail_closed(self):
        # Simulates a WSGI server pre-setting wsgi.url_scheme=https before middleware.
        untrusted = self._call(
            self.wrapped,
            "/health/live",
            REMOTE_ADDR="203.0.113.10",
            HTTP_X_FORWARDED_PROTO="https",
            HTTP_X_FORWARDED_SSL="on",
            HTTP_X_FORWARDED_PROTOCOL="ssl",
            HTTP_X_FORWARDED_HOST="evil.example",
            HTTP_FORWARDED="proto=https",
            HTTP_X_FORWARDED_FOR="1.2.3.4",
            **{"wsgi.url_scheme": "https"},
        )
        self.assertEqual(untrusted["status"], 426)
        for stripped in (
            "HTTP_X_FORWARDED_PROTO",
            "HTTP_X_FORWARDED_FOR",
            "HTTP_X_FORWARDED_SSL",
            "HTTP_X_FORWARDED_PROTOCOL",
            "HTTP_X_FORWARDED_HOST",
            "HTTP_FORWARDED",
        ):
            self.assertNotIn(stripped, untrusted["environ"])

        # Even from a trusted peer, missing or ambiguous X-Forwarded-Proto resets pre-set https.
        ambiguous = self._call(
            self.wrapped,
            "/health/live",
            REMOTE_ADDR="127.0.0.1",
            HTTP_X_FORWARDED_PROTO="https, http",
            HTTP_X_FORWARDED_SSL="on",
            **{"wsgi.url_scheme": "https"},
        )
        self.assertEqual(ambiguous["status"], 426)
        self.assertNotIn("HTTP_X_FORWARDED_SSL", ambiguous["environ"])

    def test_ambiguous_or_missing_forwarded_proto_rejected_fail_closed(self):
        for proto in (None, "https, http", "http, https", "javascript", ""):
            overrides = {} if proto is None else {"HTTP_X_FORWARDED_PROTO": proto}
            resp = self._call(self.wrapped, "/health/live", **overrides)
            self.assertEqual(resp["status"], 426, f"Expected 426 for proto={proto!r}")

    def test_pinned_proxy_ip_trust_boundary(self):
        pinned_app = TrustedProxyMiddleware(self.api, trusted_proxies=["172.30.240.2/32"])
        ok = self._call(pinned_app, "/health/live", REMOTE_ADDR="172.30.240.2", HTTP_X_FORWARDED_PROTO="https")
        self.assertEqual(ok["status"], 200)
        sibling = self._call(pinned_app, "/health/live", REMOTE_ADDR="172.30.240.4", HTTP_X_FORWARDED_PROTO="https")
        self.assertEqual(sibling["status"], 426)

    def test_browser_account_app_works_behind_https_proxy(self):
        provider = OidcProvider(
            ISSUER,
            "console-test",
            ISSUER + "/authorize",
            ISSUER + "/token",
            ORIGIN + "/account/callback",
        )
        browser = BrowserAccountApp(
            self.api,
            provider,
            self.jwks,
            CodeTokenClient(provider, "test-client-secret"),
            clock=lambda: datetime(2026, 12, 28, tzinfo=timezone.utc),
        )
        wrapped = TrustedProxyMiddleware(browser)
        resp = self._call(wrapped, "/account/signin", HTTP_X_FORWARDED_PROTO="https")
        self.assertEqual(resp["status"], 200)
        header_map = dict(resp["headers"])
        self.assertIn("Strict-Transport-Security", header_map)
        cookies = [v for k, v in resp["headers"] if k == "Set-Cookie"]
        self.assertTrue(any(c.startswith("__Host-runix-fs-prelogin=") and "; Secure" in c for c in cookies))

    def _valid_config(self):
        return {
            "database": self.database,
            "seller_account": SELLER,
            "product_code": PRODUCT,
            "issuer": ISSUER,
            "audience": "runix-fs-api",
            "client_ids": ["console-test"],
            "jwks": self.jwks,
            "public_origin": ORIGIN,
            "trusted_proxies": ["127.0.0.1/32"],
        }

    def test_read_private_json_config_security_checks_and_factory(self):
        cfg_path = Path(self.temp.name) / "config.json"
        cfg_path.write_text(json.dumps(self._valid_config()), encoding="utf-8")
        os.chmod(cfg_path, 0o644)
        with self.assertRaises(ValueError):
            read_private_json_config(str(cfg_path))

        os.chmod(cfg_path, 0o600)
        # Relative path rejected.
        with self.assertRaises(ValueError):
            read_private_json_config("config.json")
        # Symlink rejected (O_NOFOLLOW).
        link = Path(self.temp.name) / "link.json"
        link.symlink_to(cfg_path)
        with self.assertRaises(OSError):
            read_private_json_config(str(link))
        # Empty file rejected.
        empty = Path(self.temp.name) / "empty.json"
        empty.write_bytes(b"")
        os.chmod(empty, 0o600)
        with self.assertRaises(ValueError):
            read_private_json_config(str(empty))
        # Duplicate JSON key rejected.
        dup = Path(self.temp.name) / "dup.json"
        dup.write_text('{"a": 1, "a": 2}', encoding="utf-8")
        os.chmod(dup, 0o600)
        with self.assertRaises(ValueError):
            read_private_json_config(str(dup))
        # NaN constant rejected.
        nan_cfg = Path(self.temp.name) / "nan.json"
        nan_cfg.write_text('{"database": NaN}', encoding="utf-8")
        os.chmod(nan_cfg, 0o600)
        with self.assertRaises(ValueError):
            read_private_json_config(str(nan_cfg))
        # Unknown key rejected.
        bad_key = Path(self.temp.name) / "bad_key.json"
        payload = self._valid_config()
        payload["unexpected"] = True
        bad_key.write_text(json.dumps(payload), encoding="utf-8")
        os.chmod(bad_key, 0o600)
        with self.assertRaises(ValueError):
            read_private_json_config(str(bad_key))

        loaded = read_private_json_config(str(cfg_path))
        app = build_wsgi_app(loaded, gateway=self.gateway)
        self.assertEqual(self._call(app, "/health/live", HTTP_X_FORWARDED_PROTO="https")["status"], 200)

        # Factory create_app() works via explicit path (restore process umask after test).
        prev_umask = os.umask(0o022)
        os.umask(prev_umask)
        self.addCleanup(os.umask, prev_umask)
        factory_app = create_app(str(cfg_path), gateway=self.gateway)
        self.assertEqual(self._call(factory_app, "/health/live", HTTP_X_FORWARDED_PROTO="https")["status"], 200)

        # World-writable parent directory and symlink parent directory are rejected.
        wide_dir = Path(self.temp.name) / "wide"
        wide_dir.mkdir()
        wide_cfg = wide_dir / "config.json"
        wide_cfg.write_text(json.dumps(self._valid_config()), encoding="utf-8")
        os.chmod(wide_cfg, 0o600)
        os.chmod(wide_dir, 0o777)
        try:
            with self.assertRaises(ValueError):
                read_private_json_config(str(wide_cfg))
        finally:
            os.chmod(wide_dir, 0o700)

        sym_dir = Path(self.temp.name) / "symdir"
        sym_dir.symlink_to(Path(self.temp.name))
        with self.assertRaises(ValueError):
            read_private_json_config(str(sym_dir / "config.json"))

        # CLI main() refuses non-loopback bind without --allow-non-loopback.
        with self.assertRaises(SystemExit) as ctx:
            wsgi_main(["--config", str(cfg_path), "--host", "0.0.0.0"])
        self.assertIn("allow-non-loopback", str(ctx.exception))

    def test_live_threading_wsgi_server_over_loopback(self):
        server = ThreadingWSGIServer(("127.0.0.1", 0), QuietRequestHandler)
        server.set_app(self.wrapped)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            conn.request(
                "GET",
                "/health/live",
                headers={"Host": "fs.example.test", "X-Forwarded-Proto": "https"},
            )
            res = conn.getresponse()
            body = json.loads(res.read().decode("utf-8"))
            self.assertEqual(res.status, 200)
            self.assertEqual(body, {"status": "running"})

            # Without X-Forwarded-Proto, direct HTTP must fail closed with 426.
            conn.request("GET", "/health/live", headers={"Host": "fs.example.test"})
            res2 = conn.getresponse()
            res2.read()
            self.assertEqual(res2.status, 426)
            conn.close()
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)


    def test_saas_contract_mode_enforces_entitlements_and_records_quantity(self):
        cfg = self._valid_config()
        cfg["pricing_model"] = "contract"
        cfg["contract_dimension"] = "managed_cluster"

        # Invalid pricing_model, empty/malformed contract_dimension, or payg+contract_dimension fails closed at startup
        for bad in (
            dict(cfg, pricing_model="invalid"),
            dict(cfg, pricing_model="payg"),
            dict(cfg, contract_dimension=""),
            dict(cfg, contract_dimension="managed-cluster"),
        ):
            with self.assertRaises(ValueError):
                build_wsgi_app(bad, gateway=self.gateway)
        # Plain RegistrationGateway without contract_entitlement is rejected in contract mode
        with self.assertRaises(ValueError):
            build_wsgi_app(cfg, gateway=self.gateway)

        entitlements = boto3.client(
            "marketplace-entitlement",
            region_name="us-east-1",
            aws_access_key_id="test-only",
            aws_secret_access_key="test-only",
        )
        sts = Mock()
        sts.get_caller_identity.return_value = {"Account": SELLER}
        contract_gw = ContractGateway(sts, self.client, entitlements, SELLER, PRODUCT)
        app = build_wsgi_app(cfg, gateway=contract_gw)

        # 1) Denied when buyer has NO active managed_cluster entitlement
        with Stubber(self.client) as meter_stub, Stubber(entitlements) as ent_stub:
            meter_stub.add_response("resolve_customer", PURCHASE, {"RegistrationToken": "tok-no-ent"})
            ent_stub.add_response(
                "get_entitlements",
                {"Entitlements": []},
                {
                    "ProductCode": PRODUCT,
                    "Filter": {
                        "CUSTOMER_AWS_ACCOUNT_ID": [PURCHASE["CustomerAWSAccountId"]],
                        "LICENSE_ARN": [PURCHASE["LicenseArn"]],
                        "DIMENSION": ["managed_cluster"],
                    },
                    "MaxResults": 25,
                },
            )
            resp = self._call(
                app,
                "/marketplace/register",
                method="POST",
                body=urlencode({"x-amzn-marketplace-token": "tok-no-ent"}).encode("utf-8"),
                content_type="application/x-www-form-urlencoded",
                REMOTE_ADDR="127.0.0.1",
                HTTP_X_FORWARDED_PROTO="https",
            )
        self.assertEqual(resp["status"], 403)
        self.assertEqual(json.loads(resp["raw"].decode("utf-8"))["error"], "purchase_or_organization_denied")

        # 2) Accepted when buyer holds active managed_cluster entitlement (quantity=3, AWS millisecond timestamp), persisted & returned
        future_exp = datetime.now(timezone.utc).replace(microsecond=999000) + timedelta(days=30)
        with Stubber(self.client) as meter_stub, Stubber(entitlements) as ent_stub:
            meter_stub.add_response("resolve_customer", PURCHASE, {"RegistrationToken": "tok-ok"})
            ent_stub.add_response(
                "get_entitlements",
                {
                    "Entitlements": [
                        {
                            "ProductCode": PRODUCT,
                            "Dimension": "managed_cluster",
                            "CustomerAWSAccountId": PURCHASE["CustomerAWSAccountId"],
                            "LicenseArn": PURCHASE["LicenseArn"],
                            "Value": {"IntegerValue": 3},
                            "ExpirationDate": future_exp,
                        }
                    ]
                },
                {
                    "ProductCode": PRODUCT,
                    "Filter": {
                        "CUSTOMER_AWS_ACCOUNT_ID": [PURCHASE["CustomerAWSAccountId"]],
                        "LICENSE_ARN": [PURCHASE["LicenseArn"]],
                        "DIMENSION": ["managed_cluster"],
                    },
                    "MaxResults": 25,
                },
            )
            resp = self._call(
                app,
                "/marketplace/register",
                method="POST",
                body=urlencode({"x-amzn-marketplace-token": "tok-ok"}).encode("utf-8"),
                content_type="application/x-www-form-urlencoded",
                REMOTE_ADDR="127.0.0.1",
                HTTP_X_FORWARDED_PROTO="https",
            )
        self.assertEqual(resp["status"], 202)
        claim = json.loads(resp["raw"].decode("utf-8"))["claim"]

        # Bootstrap org membership and bind via authenticated API
        box = MeteringOutbox(self.database, SELLER, PRODUCT)
        try:
            reg = RegistrationRegistry(box, contract_gw, ISSUER, contract_dimension="managed_cluster")
            reg.set_membership("org-contract", "user-1", "owner")
        finally:
            box.close()

        now_ts = int(datetime.now(timezone.utc).timestamp())
        bearer = jwt.encode(
            {
                "iss": ISSUER,
                "sub": "user-1",
                "aud": "runix-fs-api",
                "client_id": "console-test",
                "jti": "jti-contract-test-1",
                "scope": "runix:fs",
                "iat": now_ts,
                "exp": now_ts + 300,
            },
            self.private,
            algorithm="RS256",
            headers={"kid": "wsgi-test-key", "typ": "at+jwt"},
        )
        b_resp = self._call(
            app,
            "/api/marketplace/bind",
            method="POST",
            body=json.dumps({"organization_id": "org-contract", "claim": claim}).encode("utf-8"),
            REMOTE_ADDR="127.0.0.1",
            HTTP_X_FORWARDED_PROTO="https",
            HTTP_AUTHORIZATION=f"Bearer {bearer}",
        )
        self.assertEqual(b_resp["status"], 200)
        self.assertEqual(json.loads(b_resp["raw"].decode("utf-8"))["organization_id"], "org-contract")

        p_resp = self._call(
            app,
            "/api/fs/purchases?organization_id=org-contract",
            method="GET",
            REMOTE_ADDR="127.0.0.1",
            HTTP_X_FORWARDED_PROTO="https",
            HTTP_AUTHORIZATION=f"Bearer {bearer}",
        )
        self.assertEqual(p_resp["status"], 200)
        p_payload = json.loads(p_resp["raw"].decode("utf-8"))
        self.assertEqual(len(p_payload["purchases"]), 1)
        self.assertEqual(p_payload["purchases"][0]["contract_dimension"], "managed_cluster")
        self.assertEqual(p_payload["purchases"][0]["entitled_quantity"], 3)
        self.assertIn("entitled_expires_at", p_payload["purchases"][0])

        # 3) Expired contract entitlement is denied on bind() and marked entitlement_expired on list_purchases()
        box = MeteringOutbox(self.database, SELLER, PRODUCT)
        try:
            with box.transaction():
                box.db.execute(
                    "UPDATE registration_claims SET issued = ? WHERE license = ?",
                    (now_ts - 30, PURCHASE["LicenseArn"]),
                )
                box.db.execute(
                    "UPDATE contract_entitlements SET verified_at = ?, expires_at = ? WHERE license = ?",
                    (now_ts - 20, now_ts - 10, PURCHASE["LicenseArn"]),
                )
        finally:
            box.close()

        expired_bind = self._call(
            app,
            "/api/marketplace/bind",
            method="POST",
            body=json.dumps({"organization_id": "org-contract", "claim": claim}).encode("utf-8"),
            REMOTE_ADDR="127.0.0.1",
            HTTP_X_FORWARDED_PROTO="https",
            HTTP_AUTHORIZATION=f"Bearer {bearer}",
        )
        self.assertEqual(expired_bind["status"], 403)

        p_exp = self._call(
            app,
            "/api/fs/purchases?organization_id=org-contract",
            method="GET",
            REMOTE_ADDR="127.0.0.1",
            HTTP_X_FORWARDED_PROTO="https",
            HTTP_AUTHORIZATION=f"Bearer {bearer}",
        )
        self.assertEqual(p_exp["status"], 200)
        exp_purchase = json.loads(p_exp["raw"].decode("utf-8"))["purchases"][0]
        self.assertEqual(exp_purchase["state"], "entitlement_expired")
        self.assertNotIn("entitled_quantity", exp_purchase)

    def test_browser_account_app_enforces_saas_contract_entitlements(self):
        entitlements = boto3.client(
            "marketplace-entitlement",
            region_name="us-east-1",
            aws_access_key_id="test-only",
            aws_secret_access_key="test-only",
        )
        sts = Mock()
        sts.get_caller_identity.return_value = {"Account": SELLER}
        contract_gw = ContractGateway(sts, self.client, entitlements, SELLER, PRODUCT)
        contract_api = ControlPlaneApp(
            self.database,
            SELLER,
            PRODUCT,
            self.verifier,
            ORIGIN,
            contract_gw,
            contract_dimension="managed_cluster",
        )
        provider = OidcProvider(
            ISSUER,
            "console-test",
            ISSUER + "/authorize",
            ISSUER + "/token",
            ORIGIN + "/account/callback",
        )
        now = datetime(2026, 12, 30, 12, 0, tzinfo=timezone.utc)
        browser = BrowserAccountApp(
            contract_api,
            provider,
            self.jwks,
            CodeTokenClient(provider, "test-client-secret"),
            clock=lambda: now,
        )
        wrapped = TrustedProxyMiddleware(browser)

        # Browser POST /marketplace/register MUST deny buyer with no active entitlement
        with Stubber(self.client) as meter_stub, Stubber(entitlements) as ent_stub:
            meter_stub.add_response("resolve_customer", PURCHASE, {"RegistrationToken": "tok-browser-deny"})
            ent_stub.add_response(
                "get_entitlements",
                {"Entitlements": []},
                {
                    "ProductCode": PRODUCT,
                    "Filter": {
                        "CUSTOMER_AWS_ACCOUNT_ID": [PURCHASE["CustomerAWSAccountId"]],
                        "LICENSE_ARN": [PURCHASE["LicenseArn"]],
                        "DIMENSION": ["managed_cluster"],
                    },
                    "MaxResults": 25,
                },
            )
            deny_resp = self._call(
                wrapped,
                "/marketplace/register",
                method="POST",
                body=urlencode({"x-amzn-marketplace-token": "tok-browser-deny"}).encode("utf-8"),
                content_type="application/x-www-form-urlencoded",
                REMOTE_ADDR="127.0.0.1",
                HTTP_X_FORWARDED_PROTO="https",
            )
        self.assertEqual(deny_resp["status"], 403)

        # Browser POST /marketplace/register succeeds with active entitlement and persists quantity+expiry
        future_exp = now + timedelta(days=365)
        with Stubber(self.client) as meter_stub, Stubber(entitlements) as ent_stub:
            meter_stub.add_response("resolve_customer", PURCHASE, {"RegistrationToken": "tok-browser-ok"})
            ent_stub.add_response(
                "get_entitlements",
                {
                    "Entitlements": [
                        {
                            "ProductCode": PRODUCT,
                            "Dimension": "managed_cluster",
                            "CustomerAWSAccountId": PURCHASE["CustomerAWSAccountId"],
                            "LicenseArn": PURCHASE["LicenseArn"],
                            "Value": {"IntegerValue": 2},
                            "ExpirationDate": future_exp,
                        }
                    ]
                },
                {
                    "ProductCode": PRODUCT,
                    "Filter": {
                        "CUSTOMER_AWS_ACCOUNT_ID": [PURCHASE["CustomerAWSAccountId"]],
                        "LICENSE_ARN": [PURCHASE["LicenseArn"]],
                        "DIMENSION": ["managed_cluster"],
                    },
                    "MaxResults": 25,
                },
            )
            ok_resp = self._call(
                wrapped,
                "/marketplace/register",
                method="POST",
                body=urlencode({"x-amzn-marketplace-token": "tok-browser-ok"}).encode("utf-8"),
                content_type="application/x-www-form-urlencoded",
                REMOTE_ADDR="127.0.0.1",
                HTTP_X_FORWARDED_PROTO="https",
            )
        self.assertEqual(ok_resp["status"], 303)
        box = MeteringOutbox(self.database, SELLER, PRODUCT)
        try:
            row = box.db.execute(
                "SELECT dimension, quantity, expires_at FROM contract_entitlements WHERE license=?",
                (PURCHASE["LicenseArn"],),
            ).fetchone()
            self.assertEqual((row["dimension"], row["quantity"]), ("managed_cluster", 2))
            self.assertEqual(row["expires_at"], int(future_exp.timestamp()))
        finally:
            box.close()


if __name__ == "__main__":
    unittest.main()
