# Kubernetes manifest validation experiment (#330)

Compares ways of finding manifest defects before anything is adopted. Nothing here is a CI
gate, touches product code, or contacts a cluster. Conclusions:
`docs/22-k8s-manifest-validation-evaluation.md`. AI review arms: `ai/README.md`.

> **Never apply `cases/` to a cluster.** The files are deliberately broken and insecure
> manifests, including cluster-wide wildcard RBAC. They carry no marker of their own, to keep
> reviewers blind.

Location: `research/README.md` reserves `research/experiments/<experiment-id>/` for this.
`evidence/` holds product-run artifacts and `docs/` numbering is for design documents. No row
was added to `research/evidence/*.jsonl`: its validator requires a revision already on `main`.
The tests sit in `tests/kagent/`, an existing `make test` discovery directory, so no Makefile
change or new gate was needed; they read `base.yaml`, not `scripts/k8s/`.

## Blinding

Hand a reviewer a **copy of `cases/` only**. Everything else here names the answers:
`corpus.py`, `answer-key.json`, `results/`, the test file and this directory's name. A reviewer
with access to the repository can also read `docs/mistakes-log.md`, which describes several of
the defects; run AI arms outside the checkout.

## Rerun

From this directory. Needs `kubectl` (only for `--render`), `kubeconform`, `trivy`, `rustc`,
and Python 3 (stdlib only).

```sh
python3 -B corpus.py              # cases/ and answer-key.json from the committed base.yaml
python3 -B corpus.py --render     # same, after refreshing base.yaml from render.sh

# kube-linter is not installed; fetch and verify into a new directory
dir=$(mktemp -d /tmp/kube-linter.XXXXXX)
gh release download v0.8.3 -R stackrox/kube-linter -D "$dir" \
  -p kube-linter-darwin_arm64 -p kube-linter-darwin_arm64.sigstore.json
gh api repos/stackrox/kube-linter/contents/kubelinter-cosign.pub -q .content | base64 -d > "$dir/cosign.pub"
cosign verify-blob --key "$dir/cosign.pub" \
  --bundle "$dir/kube-linter-darwin_arm64.sigstore.json" "$dir/kube-linter-darwin_arm64"
chmod +x "$dir/kube-linter-darwin_arm64"    # only after "Verified OK"

python3 -B runner.py --kube-linter "$dir/kube-linter-darwin_arm64"
python3 -B -m unittest discover -s ../../../tests/kagent -p test_k8s_validation_330.py
```

The public key comes from the same GitHub repository as the release, so the signature check
is only as independent as that repository. Keyless verification of this bundle does not apply
(it carries a public key, not a certificate).

kubeconform downloads schemas into `$TMPDIR/k8s-validation-330-schemas` on the first run.
trivy runs with `--skip-check-update` against whatever check bundle is cached; its digest is in
`results/trivy.json`.

## Arms and scoring

| Result file | What runs |
|---|---|
| `existing.json` | Repo tests that assert manifest content, extracted verbatim and compiled against the case's object. Only when the case changes that object; otherwise `not_applicable`. |
| `kubeconform.json` | `-strict`, schema 1.35.0 (k3s version measured in ADR-0003) |
| `trivy.json` | `trivy config`, one object per file (its line numbers drift in multi-document files) |
| `kube-linter.json` | default checks |
| `kube-linter-all.json` | `--add-all-built-in` |
| `crosscheck.json` | `crosscheck.py`, references between objects |

A case is **detected** only if a finding is new compared with the unmodified stack and is
about the injected defect (expected object and pattern, both in the key): see `score.py`.
Noise is reported separately: findings on the unmodified stack, new findings on controls, and
new off-target findings on defect cases. `summary.json` has the verdicts; per-arm files keep
every raw finding so a verdict can be re-scored.

## Limits to keep in mind

- **The key's patterns were adjusted after seeing results.** Added: `readiness|httpget` (probe
  defect, kube-linter names its check `readiness-port`) and `unknown.*secret` (kube-linter's
  wording). Removed: `Kustomization/` as an expected object for the directory-apply case,
  because kubeconform reports the identical "no schema" error on the correct `apply -k` control.
- `crosscheck.py` was written by the same author as the corpus, in the same session. Its
  score shows what these rules can reach, not how they generalise to unseen defects.
- One corpus of one-line mutations of one small stack; 18 defects, 8 controls, one run.
  `externalname-ports` is a repo convention rather than a runtime failure,
  `rollingupdate-rwo` was not measured for SeaweedFS (ADR-0003 records it live for Prefect), and no defect was re-injected into
  a cluster. `confirmed` in the key says which is which.
- Arms run in parallel, so per-case times include some contention.
