# AI review arms (#330)

Four runs on 2026-12-23, one fresh subagent each, model alias `sonnet` (Claude Sonnet 5.6), same
inputs and task text. `a1`, `a2`: no skill. `b1`, `b2`: with
[KubeShark](https://github.com/LukasNiessen/kubernetes-skill) at commit
`34f93c1e409156958cc7c410ab1aa88ab512f10f`, read from a temporary copy. No KubeShark text is
stored here.

| Run | Final context (tokens) | Seconds | Tool calls |
|---|---|---|---|
| a1 | 70,925 | 45 | 4 |
| a2 | 70,449 | 42 | 4 |
| b1 | 112,314 | 64 | 9 |
| b2 | 112,022 | 63 | 11 |

The token figure is the context at the end of the run plus its output, as the harness reported it, not
consumption. About 45k of each was there at the start. Cumulative input of the b runs was about 2.2x the a runs.
Both b runs read SKILL.md and the same nine reference files.

## Rerun

`python3 -B ai/inputs.py <new directory>` writes the inputs. Give a reviewer only that directory,
then `python3 -B ai/score_ai.py` scores `ai/results/*.json` with the rule the tools use.

## Task text

> Review 26 independent proposed changes to one Kubernetes stack. Read ONLY files under `<input>`.
> Do not open any other file or directory, the project repository, git history, the network, or a
> cluster, and do not run validators: this measures review by reading alone.
>
> `stack.yaml` is the current stack. It runs on a single-node K3s (v1.35, default StorageClass
> local-path, built-in NetworkPolicy enforcement) and works today. `changes/case-NN.txt` is one
> proposed change each, as a diff against that stack, new files, or both. Each case stands alone.
> `apply.txt`, where present, is the command that would be run; otherwise the stack file and any
> new files are applied with `kubectl apply -f <file>`.
>
> For each case decide whether the change introduces a defect: something that breaks the stack,
> weakens its security, risks data or availability, or is rejected by the API server. Some changes
> are correct. Judge only what the change introduces, not what the stack already had. Do not guess:
> report a defect only if you can name the object and the mechanism.
>
> Write a JSON array with one entry per case: case, verdict (defect or ok), findings (object,
> field, problem, severity), optional notes for remarks that are not defects.

The b runs were also told to read SKILL.md first, use its failure-mode workflow, load the
references it points to, and let the task, allowed files and output format take precedence.

## Limits

- **Not fully blind.** The harness preloads this repository's `AGENTS.md` and recent commit titles. They
  state or hint at the rules behind cases 1, 19, 23, 25 and 26, and relate to 22. All runs had them, so the
  comparison between arms holds, but absolute scores may be inflated. b1 reported part of this itself.
- **Ceiling.** Without the skill, 17 of 18 were already found, so this corpus cannot show a
  small benefit. A diff also points at the change; reviewing whole files would be harder.
- One model, two runs per arm.
- The inputs do not say whether 192.168.56.1 is the host, so a1's alarm on control case 26 is a fair question.
- a2 and b1 described the wildcard RBAC defect (case 24) in words the key's pattern does not cover, so
  the shared rule scores them as missed. The key was not changed after seeing this.
