"""Production WSGI runner and fail-closed reverse-proxy middleware for Runix FS control plane.

Bridges a TLS-terminating reverse proxy (Nginx) to ControlPlaneApp / BrowserAccountApp
without weakening ControlPlaneApp's strict HTTPS scheme check:
- Every request unconditionally resets `wsgi.url_scheme` to `http` before checking peer trust
  (so an upstream WSGI server cannot accidentally pre-promote `https`).
- `X-Forwarded-Proto: https` is honored ONLY when `REMOTE_ADDR` belongs to an explicitly
  configured trusted proxy CIDR (default: loopback `127.0.0.1/32` and `::1/128`) and the
  header carries a single unambiguous scheme value.
- Spoofable proxy headers (`X-Forwarded-Ssl`, `X-Forwarded-Protocol`, `X-Forwarded-Host`,
  `Forwarded`, `X-Real-IP`) are always stripped before reaching the application.
- Wildcard, overly broad, non-canonical, or IPv4-mapped IPv6 proxy CIDRs are refused.
"""

import argparse
import ipaddress
import json
import logging
import os
import signal
import stat
import sys
from pathlib import Path
from socketserver import ThreadingMixIn
from wsgiref.simple_server import WSGIServer

import boto3

from control_plane_auth import AccessTokenVerifier
from control_plane_http import ControlPlaneApp, QuietRequestHandler, reject_constant, unique_object
from marketplace_adapter import ContractGateway, MarketplaceDenied, MarketplaceUnavailable, RegistrationGateway

DEFAULT_TRUSTED_PROXIES = ("127.0.0.1/32", "::1/128")
MAX_TRUSTED_PROXIES = 16
MIN_IPV4_PREFIXLEN = 8
MIN_IPV6_PREFIXLEN = 32
ALLOWED_SCHEMES = frozenset({"http", "https"})
SPOOFABLE_PROXY_HEADERS = (
    "HTTP_X_FORWARDED_SSL",
    "HTTP_X_FORWARDED_PROTOCOL",
    "HTTP_X_FORWARDED_HOST",
    "HTTP_FORWARDED",
    "HTTP_X_REAL_IP",
)
UNTRUSTED_EXTRA_HEADERS = ("HTTP_X_FORWARDED_PROTO", "HTTP_X_FORWARDED_FOR")
REQUIRED_CONFIG_KEYS = frozenset({
    "database",
    "seller_account",
    "product_code",
    "issuer",
    "audience",
    "client_ids",
    "jwks",
    "public_origin",
})
OPTIONAL_CONFIG_KEYS = frozenset({"browser", "trusted_proxies", "pricing_model", "contract_dimension"})
ALLOWED_PRICING_MODELS = frozenset({"contract", "payg"})
DEFAULT_CONTRACT_DIMENSION = "managed_cluster"
IPV4_MAPPED_PREFIX = ipaddress.IPv6Network("::ffff:0:0/96")


def parse_trusted_proxies(entries):
    """Validate and compile strict trusted reverse-proxy CIDRs (fail-closed)."""
    if not isinstance(entries, (list, tuple)) or not entries:
        raise ValueError("trusted_proxies must be a non-empty list of IP/CIDR strings")
    if len(entries) > MAX_TRUSTED_PROXIES:
        raise ValueError(f"trusted_proxies exceeds maximum of {MAX_TRUSTED_PROXIES} entries")
    networks = []
    for raw in entries:
        if not isinstance(raw, str) or not raw.strip():
            raise ValueError("Invalid trusted proxy entry")
        net = ipaddress.ip_network(raw.strip(), strict=True)
        if net.is_unspecified:
            raise ValueError("Unspecified proxy CIDR is forbidden")
        if isinstance(net, ipaddress.IPv4Network):
            if net.prefixlen < MIN_IPV4_PREFIXLEN:
                raise ValueError(f"IPv4 proxy CIDR /{net.prefixlen} is overly broad")
        else:
            if net.prefixlen < MIN_IPV6_PREFIXLEN:
                raise ValueError(f"IPv6 proxy CIDR /{net.prefixlen} is overly broad")
            if net.overlaps(IPV4_MAPPED_PREFIX):
                raise ValueError("Use native IPv4 CIDRs instead of IPv4-mapped IPv6 CIDRs")
        networks.append(net)
    return tuple(networks)


class TrustedProxyMiddleware:
    """Promote wsgi.url_scheme from X-Forwarded-Proto only for explicitly trusted proxies."""

    def __init__(self, app, trusted_proxies=DEFAULT_TRUSTED_PROXIES):
        self.app = app
        self.trusted_networks = parse_trusted_proxies(trusted_proxies)

    def _is_trusted_peer(self, remote_addr):
        if not isinstance(remote_addr, str) or not remote_addr:
            return False
        try:
            # Python 3.12 natively parses IPv6 scope IDs and rejects invalid IPv4 suffixes.
            addr = ipaddress.ip_address(remote_addr.strip())
        except ValueError:
            return False
        if isinstance(addr, ipaddress.IPv6Address):
            if addr.scope_id is not None:
                addr = ipaddress.IPv6Address(int(addr))
            if addr.ipv4_mapped is not None:
                addr = addr.ipv4_mapped
        return any(addr in net for net in self.trusted_networks)

    def __call__(self, environ, start_response):
        # Always reset scheme fail-closed so an upstream WSGI server cannot bypass peer trust.
        environ["wsgi.url_scheme"] = "http"
        for header in SPOOFABLE_PROXY_HEADERS:
            environ.pop(header, None)

        peer = environ.get("REMOTE_ADDR", "")
        forwarded_proto = environ.get("HTTP_X_FORWARDED_PROTO")
        if self._is_trusted_peer(peer):
            environ["runix.proxy_peer"] = peer
            if isinstance(forwarded_proto, str):
                candidate = forwarded_proto.strip().lower()
                # Reject comma-separated/ambiguous header chains fail-closed.
                if "," not in candidate and candidate in ALLOWED_SCHEMES:
                    environ["wsgi.url_scheme"] = candidate
        else:
            for header in UNTRUSTED_EXTRA_HEADERS:
                environ.pop(header, None)
        return self.app(environ, start_response)


def read_private_json_config(config_path):
    """Read a bounded 0600 owner-only JSON configuration file without following symlinks."""
    if not isinstance(config_path, str) or not config_path:
        raise ValueError("Absolute configuration file path required")
    path = Path(config_path)
    if not path.is_absolute():
        raise ValueError("Absolute configuration file path required")
    parent_info = os.lstat(path.parent)
    if not stat.S_ISDIR(parent_info.st_mode) or stat.S_IMODE(parent_info.st_mode) & 0o022:
        raise ValueError("Configuration directory must not be group/world writable")
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            raise ValueError("Configuration path must be a regular file")
        if info.st_uid != os.geteuid():
            raise ValueError("Configuration file must be owned by the service user")
        if stat.S_IMODE(info.st_mode) & 0o077:
            raise ValueError("Configuration file must not be group/world accessible (require mode 0600)")
        if info.st_size == 0 or info.st_size > 131072:
            raise ValueError("Configuration file size out of bounds")
        with os.fdopen(fd, "rb", closefd=False) as handle:
            raw = handle.read(131073)
        if len(raw) > 131072:
            raise ValueError("Configuration file too large")
    finally:
        os.close(fd)
    config = json.loads(
        raw.decode("utf-8"),
        object_pairs_hook=unique_object,
        parse_constant=reject_constant,
    )
    if not isinstance(config, dict):
        raise ValueError("Configuration root must be a JSON object")
    keys = set(config)
    if not REQUIRED_CONFIG_KEYS.issubset(keys) or not keys.issubset(REQUIRED_CONFIG_KEYS | OPTIONAL_CONFIG_KEYS):
        raise ValueError("Unexpected or missing configuration keys")
    return config


def build_wsgi_app(config, gateway=None):
    """Build ControlPlaneApp (+ optional BrowserAccountApp) wrapped in TrustedProxyMiddleware."""
    verifier = AccessTokenVerifier(
        config["issuer"],
        config["audience"],
        config["client_ids"],
        config["jwks"],
    )
    pricing_model = config.get("pricing_model")
    has_contract_dim = "contract_dimension" in config
    contract_dimension = config.get("contract_dimension")
    if pricing_model is not None and pricing_model not in ALLOWED_PRICING_MODELS:
        raise ValueError(f"Unsupported pricing_model {pricing_model!r}")
    if pricing_model == "payg" and has_contract_dim:
        raise ValueError("contract_dimension is forbidden when pricing_model is 'payg'")
    if has_contract_dim:
        if not isinstance(contract_dimension, str) or not contract_dimension:
            raise ValueError("contract_dimension must be a non-empty dimension API name")
    elif pricing_model == "contract":
        contract_dimension = DEFAULT_CONTRACT_DIMENSION
    if gateway is None:
        for name in ("botocore", "boto3", "urllib3"):
            logging.getLogger(name).setLevel(logging.WARNING)
        if contract_dimension is not None:
            gateway = ContractGateway.from_session(
                boto3.Session(),
                config["seller_account"],
                config["product_code"],
            )
        else:
            gateway = RegistrationGateway.from_session(
                boto3.Session(),
                config["seller_account"],
                config["product_code"],
            )
    api = ControlPlaneApp(
        config["database"],
        config["seller_account"],
        config["product_code"],
        verifier,
        config["public_origin"],
        gateway,
        contract_dimension=contract_dimension,
    )
    app = api
    if "browser" in config:
        from control_plane_browser import from_config
        app = from_config(api, config["browser"])
    trusted = config.get("trusted_proxies", list(DEFAULT_TRUSTED_PROXIES))
    return TrustedProxyMiddleware(app, trusted_proxies=trusted)


def create_app(config_path=None, gateway=None):
    """Gunicorn/WSGI factory enforcing 0077 umask (keeps SQLite WAL/SHM mode 0600)."""
    os.umask(0o077)
    resolved = config_path or os.environ.get("RUNIXFS_CONTROLPLANE_CONFIG", "")
    if not resolved:
        raise ValueError("Set RUNIXFS_CONTROLPLANE_CONFIG or pass config_path")
    config = read_private_json_config(resolved)
    return build_wsgi_app(config, gateway=gateway)


class ThreadingWSGIServer(ThreadingMixIn, WSGIServer):
    daemon_threads = True
    allow_reuse_address = True


def _is_loopback_bind(host):
    if host == "localhost":
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


def main(argv=None):
    os.umask(0o077)
    parser = argparse.ArgumentParser(description="Runix FS Marketplace control-plane WSGI server")
    parser.add_argument("--config", required=True, help="Absolute path to mode-0600 JSON config")
    parser.add_argument("--host", default="127.0.0.1", help="Bind address (default: 127.0.0.1)")
    parser.add_argument("--port", type=int, default=8795, help="Bind port (default: 8795)")
    parser.add_argument(
        "--allow-non-loopback",
        action="store_true",
        help="Explicitly allow binding a non-loopback interface (prefer Gunicorn in production)",
    )
    args = parser.parse_args(argv)
    if not 1 <= args.port <= 65535:
        raise SystemExit("Control plane not started: invalid bind port.")
    if not _is_loopback_bind(args.host) and not args.allow_non_loopback:
        raise SystemExit("Control plane not started: non-loopback bind requires --allow-non-loopback.")
    try:
        config = read_private_json_config(args.config)
        app = build_wsgi_app(config)
    except (ValueError, OSError, MarketplaceDenied, MarketplaceUnavailable):
        raise SystemExit("Control plane not started: verified configuration/AWS identity unavailable.") from None

    server = ThreadingWSGIServer((args.host, args.port), QuietRequestHandler)
    server.set_app(app)

    def _shutdown(_signum, _frame):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, _shutdown)
    signal.signal(signal.SIGINT, _shutdown)
    print(f"Runix FS control-plane WSGI listening on {args.host}:{args.port}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


if __name__ == "__main__":
    main(sys.argv[1:])
