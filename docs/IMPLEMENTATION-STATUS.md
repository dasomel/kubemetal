# Current Implementation Status

Last verified: 2026-12-11 against `main` (app version 0.3.8).

This file summarizes capabilities that are implemented in the current repository state. Roadmap/design items remain authoritative in the numbered design documents and GitHub Issues.

## Product boundary

KubeMetal is an Apple Silicon-only hybrid MLOps desktop application built with Tauri v2 + React/TypeScript. It separates Kubernetes-based control-plane services from native macOS MLX/Metal compute.

```text
Kubernetes / Colima / K3s
  -> MLflow, SeaweedFS, Prefect 3, manifests, services

macOS host
  -> MLX fine-tuning, model serving, hardware-aware compute
```

The split is intentional: Apple Silicon Metal GPU compute is not passed through to the Linux VM used for Kubernetes.

## Implemented desktop workspaces

- Dashboard
- kagent Ops
- Pipeline
- Model Hub
- MLX Studio
- Data
- Access Console
- Air-Gap Management

## Implemented local MLOps path

- Colima/K3s lifecycle from the desktop app
- MLflow, SeaweedFS and Prefect 3 provisioning from one manifest list (`scripts/k8s/kustomization.yaml`)
  - SeaweedFS (`seaweedfs-data`, D59) and Prefect (`prefect-data`) keep their data on PVCs
  - MLflow's backend store is SQLite at `/tmp/mlflow.db` on an `emptyDir`, so run/registry metadata does not survive a pod restart; artifacts go to SeaweedFS (`s3://mlflow/`)
- model search/download flow with per-attempt staging under `~/.kubemetal/model-downloads/`, resume of a failed download, and a staging list with per-attempt removal (D53/D56/D61)
- host-side MLX environment setup on the newest installed Python 3.11 or later, with a rebuild that keeps the previous environment as a backup
- LoRA fine-tuning for text (mlx-lm) and vision (mlx-vlm, `mlx_vlm.train`) models (D29)
- model serving via host process (`mlx_lm.server` as the base/fallback runtime, oMLX as an optional runtime adapter, D35)
- MLflow model registration
- Prefect 3 `evaluate` (lm-eval) and `ingest` flows run by a host runner (`scripts/prefect/host_runner.py`); fine-tuning itself runs through the app's MLX path
- service access and port-forward controls
- Data workspace: ingestion DAG, chunking, LanceDB RAG and DVC dataset versioning cards; SeaweedFS backup

## External cluster integration

The default external-cluster path is agent-only integration (D30): install kagent into the target cluster and use KubeMetal as an observation/diagnostics/operations surface without redeploying the full local MLOps stack.

An opt-in full-stack external deployment path (D26) is also implemented with preflight checks for kubeconfig context, StorageClass, GitOps ownership, Kyverno policy and host bridge reachability.

The local kagent can diagnose an external cluster through a single read-only ServiceAccount on that cluster (D34, `scripts/k8s/remote-reader/`). The system health summary (`get_system_health_summary`) also judges a saved external deploy target.

## Kubernetes security baseline

MLflow, SeaweedFS and Prefect run as non-root UID/GID 65532 with a read-only root filesystem, all capabilities dropped and no privilege escalation, plus app-scoped NetworkPolicies (`scripts/k8s/network-policies.yaml`) (D38, `docs/adr/0003-k8s-security-baseline.md`). The one root exception is Prefect's `volume-permissions` init container, which fixes ownership of the `prefect-data` PVC with only `CHOWN`/`FOWNER`/`DAC_OVERRIDE`.

## Diagnostics and maintenance

- Support bundle creation and verification with redaction (`create_support_bundle` / `verify_support_bundle`)
- Launch-time update check against GitHub Releases that only offers a newer stable release; nothing is installed in place (D54)
- CuMetal detection (`get_cumetal_status`, read-only, D50) and a CuMetal setup that runs only on an explicit button press (D58)
- Scheduling-only simulated NVIDIA GPU on the app's own k3s node (`make sim-gpu-up|down|status|verify`, D52)

## macOS operating constraints

The project treats code signing and local-network permission as functional runtime boundaries. A stable signing identity is required for reliable LAN cluster access from a packaged application.

Hardware guardrails include memory-pressure/battery/sleep handling, thermal-state protection and Metal GPU monitoring using a sudo-free IOAccelerator path.

## Air-gap and release evidence

The application includes an Air-Gap Management surface for container images, charts, binaries and version verification. Release tooling also generates third-party notices and CycloneDX/SPDX SBOM artifacts for bundled dependencies. The release workflow publishes the `.dmg` as `KubeMetal-<tag>-aarch64.dmg` with `LICENSE`, `NOTICE`, `THIRD-PARTY-NOTICES.md`, both SBOMs and a `release-manifest.json` holding every asset's sha256.

**2026-09-28 (#98):** `make airgap-sbom` / `make verify-airgap-sbom` ran end to end for the
first time with a real `syft` (1.52.0) against a freshly downloaded 12-image bundle — all
12 images produced valid SPDX-2.3 SBOMs, `verify-airgap-sbom` passed, and a one-byte tamper
of a published SPDX file was correctly rejected. The run also exposed a real bug: on Docker
Desktop's containerd-backed image store (default since 4.34), `docker image inspect .Id`
returns the pulled manifest(-list) digest instead of the config blob digest classic dockerd
returned, which `scripts/airgap/sbom.py`'s archive-binding check assumed. The first fix
(accept any self-verified OCI `index.json` manifest digest) was bypassable: nothing tied that
blob to the `manifest.json` Config/Layers syft scans, and an approval review's forged tar
passed. The final `check_archive()` (`scripts/airgap/archive_identity.py`) walks lock digest →
re-hashed manifest list → exactly one linux/arm64 manifest → re-hashed Config and Layers, and
checks every layer against the config's `rootfs.diff_ids` on both store types. All 12 real
archives pass it; `digests.lock`'s shared format and issue #5's install-time verification are
unchanged. zstd layers and symlinked layer members are rejected, not supported. Evidence:
`evidence/airgap-sbom/20260928/`.

## Measured reference

The README records packaged-app measurements on Apple M4 Pro / 64GB hardware, including VLM throughput/TTFT, LoRA memory behavior and the VM resource profile. These are reference measurements rather than universal performance guarantees.

## Related evidence

- `README.md`
- `docs/04-architecture.md`
- `docs/07-e2e-test-scenario.md`
- `docs/11-kagent-mlops-integration.md`
- `docs/13-agent-coding-review.md`
- `docs/14-idp-integration-review.md`

Refresh this snapshot when a design decision becomes implemented or when the control/compute boundary changes.