# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.3.9] - 2026-12-28

After updating: rebuild any air-gap bundle made with an earlier version, re-test fine-tuned adapters served with mlx-lm and re-run evaluations recorded earlier. A Prefect runner started before the update may still be running although the app no longer shows it: end its `host_runner.py` process, then start the runner again.

### Added

- Serving revert, which before only returned to the last known-good MLX configuration, now has a history of the last 20 server starts that is kept across app restarts. You can also choose any entry in it, and oMLX is covered too. Each revert asks for confirmation.
- MLX Studio tells you when a running mlx-lm or mlx-vlm model server stops answering. It only notifies: the app does not stop or restart the server by itself. A server that has not answered a test request within about 3 minutes of starting is not watched, and oMLX servers are not watched.
- The playground now stops a request that hangs, with adjustable limits for the first response, a stalled stream and a non-streaming reply, and marks requests that are much slower than usual for that model.
- The dashboard health summary shows each component as ready, pending, warning, failed, stopped or unknown with the cause, and includes a saved external deploy target.
- A download staging attempt can be removed from the Model Hub after a confirmation; attempts in use by a KubeMetal download are refused.
- The GPU benchmark result shows the machine it was measured on: chip, GPU cores, macOS version, MLX version and device.
- At startup the app looks for MLX processes left over from an earlier session and records the result in the guardrail history (it does not stop them). The history also records orphaned-process termination, MLflow run cleanup and unexpected training exits.

### Changed

- From the app, evaluation now runs only against the mlx-lm server the app itself started, with exactly the model and adapter it serves; otherwise it fails and records nothing. Servers started by hand or left from an earlier app session, oMLX and mlx-vlm cannot be evaluated this way; restart serving from MLX Studio.
- A fine-tuning run now counts as finished only when all of its processes have exited. Until then it shows as stopping and a new run, an environment rebuild and the GPU benchmark are refused. If a leftover process cannot be identified, the app shows the error and waits until it exits or you end it outside the app.

### Fixed

- Serving a fine-tuned adapter with mlx-lm could answer with the base model while showing the adapter as served. The adapter is now applied, and serving fails if the app cannot show that it was. Test again anything you judged from adapter answers in earlier versions.
- Evaluation could measure a different model from the one being served. Re-run evaluations recorded with earlier versions before relying on their numbers. A Prefect runner started before the update may still be running although the app shows it as not running and cannot stop it: end the `host_runner.py` process (for example with `pkill -f 'scripts/prefect/host_runner\.py'` in Terminal), then start the runner again from the app.
- Stopping fine-tuning, or the end of its launcher process, could report the run as over while training was still running, which let a second run start and ended the memory, battery and thermal guardrails.
- Installing from an air-gap bundle applied files that are not part of the stack, such as a test deployment and a kagent agent, and always reported a failure. It now applies only the KubeMetal stack. Bundles made with earlier versions are refused before anything is changed: download the packages again on the internet-connected machine, which needs `kubectl`. If you installed from an old bundle, check the cluster it was installed into (context `colima-kubemetal`, or `colima` if you installed with 0.2.x or earlier) for the Deployment `e2e-broken-nginx` in namespace `default` and remove it, and for the Agent `security-agent` in namespace `kagent`: if you had enabled that agent in the app, turn it off and on again to restore the app's definition; otherwise remove it with `kubectl --context <context> delete agent.kagent.dev security-agent -n kagent`.
- A refused cluster connection could be reported as an expired login, hiding the real error. Login errors now keep the original `kubectl` message.
- A component card on the dashboard health summary showed a green dot whenever its check returned a result, even if Colima was stopped or kagent had pod problems, and a failed Colima deployment query showed MLflow and SeaweedFS as not ready instead of an error.
- After the Mac wakes from sleep, the training and serving tabs now say when a process has not been confirmed yet.
- Korean document search in lexical and hybrid modes now finds identifiers followed by particles (for example `D26은`) and matches decomposed Hangul and full-width letters; dense search is unchanged. Auto mode also sends more forms of Korean questions to hybrid search.

### Security

- Update serde_json for RUSTSEC-2026-0649 and RUSTSEC-2026-0650.

## [0.3.8] - 2026-12-07

### Added

- If the app was closed in the middle of rebuilding the MLX environment, the environment card says so and the next setup or rebuild restores the previous environment instead of starting from nothing.

### Changed

- After an MLX environment rebuild the card shows the Python interpreter that was actually used, and the rebuild hint no longer promises more than a newer mlx-lm can do.

### Fixed

- Downloading a model again right after a failed download could start from zero instead of resuming the files already fetched.
- Stopping a vision (mlx-vlm) fine-tuning run now cleans up its temporary files, and Stop also works on a run that is paused.
- When a fine-tuning run is stopped but its training process keeps running, the app can now find and stop that process.

## [0.3.7] - 2026-11-30

### Changed

- New app icon: a cube of stacked metal plates replaces the "KM" letters in the Dock, the sidebar and the browser tab icon.
- The kagent install and model-connection results are now one line with the release status and revision, instead of the whole Helm output.

### Fixed

- A long result or error message can no longer make the app unresponsive: the kagent model-connection result opened a dialog taller than the screen, its OK button could not be reached and nothing else could be clicked. Dialog text is now limited in length and says how much was cut.

## [0.3.6] - 2026-11-30

### Added

- The MLX environment card shows the environment's Python version and checks it: an environment on Python older than 3.11 gets a warning and a "Rebuild environment" action, and a newer installed Python is offered as an optional rebuild. A rebuild is refused while training or serving is running, replaces the environment only after the new one is verified, and keeps the previous one as a backup.

### Changed

- The MLX environment is now built with the newest installed Python 3.11 or later instead of whatever `python3` resolves to. If none is installed, setup stops with what it found and how to install one.
- Vision (mlx-vlm) fine-tuning now uses `mlx_vlm.train` and needs mlx-vlm 0.8.1 or newer; the dataset hint describes the format it reads (`train.jsonl`, optional `valid.jsonl`, images by path).

### Fixed

- Serving a recent model no longer fails with "Model type … not supported" because the environment was silently built on the system Python 3.9, which caps mlx-lm at an old release. If it still happens on an old environment, the error now points to the rebuild.
- Vision fine-tuning works again on current mlx-vlm, which removed the `mlx_vlm.lora` command the app used to call.

## [0.3.5] - 2026-11-29

### Changed

- SeaweedFS now stores its data on a persistent volume instead of temporary pod storage, so uploaded models and MLflow artifacts survive a pod restart and no longer fill the node's small root disk. Re-run provisioning to apply it; data in the old temporary storage is not carried over.

### Fixed

- Uploading a multi-GB model to SeaweedFS from the Model Hub no longer fails with "upload failed (HTTP )": files are streamed instead of loaded into memory, and SeaweedFS no longer runs out of memory during large uploads. A failed upload now reports the HTTP status and the reason.

## [0.3.4] - 2026-11-29

### Added

- Guided setup for the experimental CuMetal feature in MLX Studio: the card shows what is missing step by step, with buttons to open the Xcode page in the App Store, install the Metal Toolchain and install CuMetal with Homebrew. Each install asks for confirmation first, shows its output, can be cancelled, and is marked done only after a re-check confirms it. The app never runs `sudo`; when the selected developer tools need switching it shows the command for you to run.

### Fixed

- The CuMetal card no longer says the smoke test can be used when CuMetal itself is not installed; it now gives the setup order that applies to what is actually missing.
- CuMetal detection now finds an installed Xcode even while Command Line Tools are still the selected developer tools.

## [0.3.3] - 2026-11-29

### Changed

- Releases publish only the `.dmg` as the app download — the `.zip` duplicated the same app and is no longer published. The license notices (LICENSE, NOTICE, THIRD-PARTY-NOTICES.md) and the SBOMs (CycloneDX, SPDX) are now separate release assets, and `release-manifest.json` still lists the sha256 of every asset.
- Optional runtimes on the MLX Studio environment tab that are not installed (experimental CuMetal, oMLX) now show as "Optional · not installed" or "Optional · prerequisites missing" with a note that MLX training and serving don't need them, instead of a red "Unavailable"; real failures stay red. The CuMetal cards are labelled "Experimental" instead of "MLX".
- The runtime readiness card on the MLX Studio environment tab is now available in Korean.

## [0.3.2] - 2026-11-29

### Added

- Releases now include a `.dmg` installer: open `KubeMetal-<version>-aarch64.dmg` and drag KubeMetal to Applications. The `.zip` with the same app and the license notices and SBOMs is still published alongside it.

## [0.3.1] - 2026-11-29

### Added

- Check the fine-tune dataset before training starts — MLX Studio shows whether the data folder exists and has the required `train.jsonl` (and `valid.jsonl` for mlx-lm), and Start is refused with a clear reason instead of a raw "Path not found … os error 2".
- Create a small sample dataset at the default path `~/.kubemetal/datasets/smoke` from MLX Studio to try the mlx-lm fine-tune path on a fresh machine; it is a pipeline smoke sample, not real training data, and an existing folder is never overwritten.
- Show the real total size of a model download once it starts, and refuse to start when the disk does not have room for it.
- Resume an interrupted model download: a failed download keeps the files it already fetched, and downloading the same model again continues from them.

### Changed

- The MLX Studio inference runtime tab (runtime, bridge, ops and benchmark cards) is now available in Korean.
- Model Hub search results label the listed size as a weights estimate, and show nothing instead of "0MB" when it cannot be estimated.
- The dashboard's host endpoint shortcuts no longer include the SeaweedFS S3 API, which shows nothing useful in a browser; its URL and credentials stay in the Access console.

### Fixed

- Model downloads now report why a file failed (curl exit code, HTTP status and error text) instead of an empty message, retry and resume each file across network drops, and no longer delete everything already downloaded when one file fails.

## [0.3.0] - 2026-11-27

### Added

- Check for a newer stable GitHub release at launch and from a new "Check for Updates…" app-menu item — when one exists, the release page opens in your browser; nothing is downloaded or installed automatically, and the check is one unauthenticated request to GitHub per launch.
- Run local inference on oMLX as the preferred managed runtime, with `mlx_lm.server` kept as the fallback — start/stop it from MLX Studio (always bound to `127.0.0.1`), load and unload models in its model pool, and see diagnostics, connection profiles, and readiness and air-gap readiness checks.
- Add a local inference benchmark panel that measures reproducible runs including streaming time-to-first-token, and exports the results as an evidence manifest.
- Add a private bridge from the app's K3s cluster to the host inference runtime, started and stopped from MLX Studio, so pods can call the local model without it listening beyond loopback.
- Inspect KV cache disk usage and cache compatibility, and clean up inference caches through a guarded cleanup action.
- Check host resources before starting a model load, a fine-tune or model serving — the app refuses to start new work under critical or unreadable memory pressure, or under serious thermal state when thermal pause is enabled.
- Stage, verify and promote fine-tune output — an adapter becomes available only after its file manifest is verified, model serving refuses an adapter whose manifest no longer matches, and a read-only staging card shows every attempt and its state.
- Save verified checkpoints during mlx-lm fine-tuning and resume an interrupted run from the last one (vision fine-tuning with mlx-vlm shows that resume is unavailable).
- Delete adapter checkpoints from the app after the app re-checks that they are not in use or protected.
- Roll model serving back to the last configuration that passed its health check.
- Detect MLX training or serving processes left behind after the app exits, list them, and terminate one after it is re-verified; MLflow runs of stopped trainings are marked as killed.
- Show recent guardrail pause, resume and wake events in the guardrail card.
- Add a GPU benchmark card that measures matrix-multiply throughput, refuses to run while training or serving uses the GPU, and copies or exports the result as JSON.
- Add a health panel to the dashboard showing the status of every component, labelled as stale when a refresh fails.
- Generate support bundles from the health panel, with secrets redacted, a file manifest, a capture of the host's capabilities, and an offline verifier (`make verify-support-bundle`).
- Show the resolved cluster context, namespace and risk before provisioning, stopping the cluster or installing kagent, and require an explicit confirmation; a second cluster change while one is running is rejected.
- Add lexical (BM25), hybrid, exact and automatic retrieval modes to RAG search — automatic mode explains why it picked a mode, and routes Korean questions to hybrid search.
- Add opt-in heading-aware and Python-source-aware document chunking, and an opt-in local query rewrite that falls back to the original query on timeout; files skipped or unreadable during indexing are reported.
- Write a provenance manifest for every dataset ingestion, recording source hashes, chunking settings, the embedding model and the device used.
- Stage Model Hub downloads and promote them only when complete, with a card listing staged downloads.
- Add an installable rca-agent that proposes root-cause hypotheses only from cited cluster evidence, and otherwise answers "insufficient evidence".
- Add optional CuMetal detection and a CUDA smoke test in MLX Studio (experimental; requires CuMetal to be installed).
- Advertise a simulated NVIDIA GPU on the app's own K3s node for scheduling tests (`make sim-gpu-up` / `make sim-gpu-down`) — it allocates no real GPU and runs no compute in the cluster.

### Changed

- Run the managed VM in a dedicated `kubemetal` Colima profile (context `colima-kubemetal`) — an existing `default` VM is left untouched and not migrated; remove it yourself with `colima delete` if you no longer need it, which deletes its data.
- Pin the K3s API port to 36443 on new VMs, and add `make cluster-repair` to fix clusters that crash-looped after a stored port change.
- Start fine-tuning from the Orchestration card through the same verified path as MLX Studio.
- Split MLX Studio into sub-tabs.
- Replace the blank Dock tile with the KubeMetal app icon.

### Removed

- Remove the Prefect fine-tune flow; Prefect still runs evaluation and ingestion.

### Fixed

- Fix the downloaded `.app` being refused by macOS as "damaged" — release builds are now ad-hoc signed as a whole bundle, so the first launch shows the usual unidentified-developer prompt (right-click → Open). The app is still not notarized.
- Fix RAG search reporting every collection as "not found" with the bundled LanceDB, and hybrid search mixing up chunks from files with the same name.
- Fix GPU memory always showing 0 — an unreadable GPU value is now shown as unavailable instead of 0.
- Fix stopping a training run — the app no longer shows "termination failed" or "exited abnormally" after a successful stop, the panel no longer stays on "training", and a training that dies while paused no longer stays "paused".
- Fix fine-tuning and evaluation results going to an unserved address when MLflow moved off port 5001.
- Fix agent diagnostics on external clusters reporting 0 pods by looking in the cluster's own namespace.
- Fix the health panel reporting unmeasured, incomplete, or installed-but-not-ready components as healthy.
- Fix the header showing v0.1.0 instead of the app's version.
- Reject quantized models for vision fine-tuning before the run starts, instead of failing mid-training.
- Fix the promql, observability and security agents claiming capabilities their tools do not have.

### Security

- Run MLflow, SeaweedFS and Prefect pods as non-root with a read-only root filesystem, all capabilities dropped, and a default-deny network policy.
- Lock air-gap bundle images to their registry digests, require an SBOM for every bundled image, and refuse to install a bundle that has no manifest.
- Ship release archives with SBOMs, third-party license notices and a verified manifest, gated on license policy and HIGH/CRITICAL vulnerabilities.
- Update Rust dependencies for RUSTSEC-2026-0386 (tokio), RUSTSEC-2026-0592/0594 (url, cookie) and GHSA-7fx9-626j-vqph (zerovec).

## [0.2.0] - 2026-08-09

### Added

- Support remote Kubernetes cluster diagnosis using local AI agents without deploying workloads on the target cluster — returned 6 nodes and discovered 124 tools via remote server, and successfully queried a second cluster over an SSH tunnel.
- Add host port conflict detection that automatically avoids occupied ports when starting port forwarding or model serving — shifted MLflow from 5001 to 5002 while four other services retained their ports, and shifted model serving from 8080 to 8081.
- Enable in-app AI ops agent installation and connect its backend to local MLX model serving — verified execution with the local agent returning responses using 3,970 tokens.

### Fixed

- Pre-install Custom Resource Definition charts before main agent deployment — resolves installation failures on new clusters.
- Automatically supply provider API key secrets during agent setup — resolves container configuration errors and brings agent pods to 1/1 Running state.
- Correct the namespace target for the agent UI port forward — resolves the active forward counter sitting at 4/5.
- Require strict HTTP 200 responses for service health checks — eliminates false positives where unrelated containers returning 404 were marked healthy.
- Include missing Custom Resource Definition charts and update Postgres tags in air-gap bundles — fixes bundle completeness reports and offline installation failures.

## [0.1.0] - 2026-07-30

### Added

- Release initial version of KubeMetal for Apple Silicon host-native MLX compute paired with Colima K3s control plane.
- Support automated provisioning of MLflow, SeaweedFS S3 storage, and Prefect orchestration stacks.
- Provide local MLX model fine-tuning and OpenAI-compatible inference serving for text and vision models.
- Support multi-modal document ingestion and local RAG capabilities.
- Add air-gap packaging tools and offline deployment validation probes.
- Support AI ops cluster diagnostics and multi-cluster deployment target abstractions.
- Support bilingual user interface in English and Korean.

[0.3.9]: https://github.com/dasomel/kubemetal/compare/v0.3.8...v0.3.9
[0.3.8]: https://github.com/dasomel/kubemetal/compare/v0.3.7...v0.3.8
[0.3.7]: https://github.com/dasomel/kubemetal/compare/v0.3.6...v0.3.7
[0.3.6]: https://github.com/dasomel/kubemetal/compare/v0.3.5...v0.3.6
[0.3.5]: https://github.com/dasomel/kubemetal/compare/v0.3.4...v0.3.5
[0.3.4]: https://github.com/dasomel/kubemetal/compare/v0.3.3...v0.3.4
[0.3.3]: https://github.com/dasomel/kubemetal/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/dasomel/kubemetal/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/dasomel/kubemetal/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/dasomel/kubemetal/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/dasomel/kubemetal/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/dasomel/kubemetal/releases/tag/v0.1.0
