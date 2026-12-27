# Runix FS

An AI filesystem maintained by **Runix Lab**, based on the Apache-2.0
[Curvine](https://github.com/CurvineIO/curvine) distributed filesystem and cache.

[Product website](https://runixcloud.io/fs) ·
[Quick start](https://runixcloud.io/docs/fs) ·
[Development specifications](specs/README.md) ·
[快速学习(中文)](QUICK-LEARN.zh-CN.md) ·
[Original Curvine README](README.upstream.md)

Runix FS provides the starting point for AI Agent workspaces, dataset access
and checkpoint storage over object storage. This public fork preserves the
upstream history and engine compatibility (synced to upstream `CurvineIO/curvine`
`5cac16ca`) and adds enterprise security hardening plus the AWS Marketplace SaaS
control-plane stack. Commercial SaaS availability remains gated on verified AWS
Marketplace visibility and deployment acceptance.

> [!WARNING]
> **Production Security Notice**: Upstream default development configurations
> run with RPC/Web authentication and TLS disabled. When any production control
> is left off, `curvine-server` emits explicit `[RUNIX SECURITY WARNING]` alerts
> at Master and Worker startup. For production deployments, start from the
> audited enterprise templates ([etc/runix-enterprise.toml](etc/runix-enterprise.toml),
> [deploy/marketplace/master.toml](deploy/marketplace/master.toml),
> [deploy/marketplace/worker.toml](deploy/marketplace/worker.toml)) and review
> [deploy/marketplace/README.md](deploy/marketplace/README.md).

## Enterprise security hardening (3 closed production gaps)

| Security gap | Runix FS hardening | Configuration / Entrypoint |
| --- | --- | --- |
| **1. Unauthenticated plaintext RPC & Web API** | Constant-time Bearer/`X-Runix-Token` & RPC handshake auth (`Admin`/`Worker`/`Tenant` roles), optional rustls TLS/mTLS, secret `skip_serializing` & redacted `Debug`, automatic TLS sendfile/splice disable, startup `[RUNIX SECURITY WARNING]` alerts | `[security]` in [etc/runix-enterprise.toml](etc/runix-enterprise.toml) |
| **2. Mount-table RPC credential exposure** | `GetMountTable` / `GetMountInfo` RPCs strip sensitive UFS credentials (S3/OSS/COSN/GCS/Azure/HDFS keys & keytabs) by default; privileged disclosure requires verified `Admin`/`Worker` auth + explicit opt-in | `master.redact_mount_secrets_in_rpc = true` (default) |
| **3. Multi-tenant isolation & hard quotas** | RocksDB-backed + Raft-replicated `TenantManager` enforcing strict tenant prefix isolation, Worker per-block authorization, atomic hard byte/inode quotas, and Admin-only `/api/admin/tenants*` lifecycle APIs with immediate token revocation | `POST /api/admin/tenants`, `scripts/runix/marketplace_runixfs_driver.py` |

## Start developing

```sh
git clone git@github.com:Runix-lab/runix-fs.git
cd runix-fs
git remote add upstream git@github.com:CurvineIO/curvine.git
```

Read [AGENTS.md](AGENTS.md) and [specs/README.md](specs/README.md) first. New to the
codebase? [QUICK-LEARN.zh-CN.md](QUICK-LEARN.zh-CN.md) covers the problem, the read/write and
caching paths with source pointers, and the gaps before production in one page (Chinese).
Use the pinned Rust channel in `rust-toolchain.toml` and the upstream Linux
build environment. See the [architecture and test gates](specs/architecture.md)
for dependencies and explicit cluster/FUSE/CSI checks. The internal crate names,
`cv` CLI, config keys and CSI provisioner retain their Curvine names for
compatibility. Upstream releases are not Runix FS releases.

## Project contracts

- [Migration, copyright and contribution policy](specs/migration.md)
- [Architecture and implementation boundaries](specs/architecture.md)
- [AWS service and billing design](specs/commercial-service.md)
- [Website and account integration](specs/website-integration.md)
- [Development roadmap](specs/roadmap.md)

Every backend API change needs unit tests. Every change must have a Git commit.
Only the owner has been configured as a direct collaborator for this migration;
future access grants will follow owner-provided GitHub usernames and roles.

## License and attribution

Licensed under [Apache-2.0](LICENSE). See [NOTICE](NOTICE) for attribution.
Original Curvine copyrights, including source notices naming OPPO, remain with
their respective owners. Runix-specific additions do not transfer ownership of
upstream work. Curvine names and links identify software origin and do not imply
upstream endorsement of Runix FS.

The original English README is preserved as `README.upstream.md`. Upstream
benchmark claims are attributed to upstream and have not been remeasured here.

Modification notice: Runix Lab replaced the product entry README on 2026-10-21
and preserved the original version separately; the quick-learn link was added on 2026-10-22.
