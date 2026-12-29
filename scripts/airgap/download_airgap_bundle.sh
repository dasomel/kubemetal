#!/usr/bin/env bash
# ==============================================================================
# KubeMetal Air-Gap Bundle Downloader
# 컨테이너 이미지·차트·바이너리를 .tar.gz로 오프라인 보관한다.
#
# 규칙: 부분 수신 파일을 최종 경로에 남기지 않는다. `curl ... || true`로 실패를 삼키면
# 0바이트/HTML 에러 페이지가 남고, 상태 조회(get_airgap_status)가 그것을 "보유 완료"로
# 보고하게 된다. 모든 산출물은 .part로 받아 성공했을 때만 최종 이름으로 옮긴다.
# 하나라도 실패하면 마지막에 목록을 출력하고 0이 아닌 코드로 종료한다.
# ==============================================================================

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
# shellcheck source=scripts/airgap/lib.sh
. "${SCRIPT_DIR}/lib.sh"
AIRGAP_DIR="${AIRGAP_DIR:-${HOME}/.kubemetal/airgap}"
# D42: bundle generation cannot succeed without the required SBOM tool.
resolve_cli_path syft >/dev/null || exit 1
# render.sh needs it for the stack manifest (#352): ask before the downloads, not after.
resolve_cli_path kubectl >/dev/null || exit 1
mkdir -p "${AIRGAP_DIR}/charts" "${AIRGAP_DIR}/images" "${AIRGAP_DIR}/binaries" "${AIRGAP_DIR}/manifests"

FAILED=()

# get_airgap_status(Rust)의 MIN_VALID_ASSET_BYTES와 같은 하한. `-s`(0바이트 아님)만으로
# 판정하면 9바이트짜리 "Not Found" 본문 같은 실패 응답을 "이미 보유"로 보고 건너뛴다
# (실기기에서 binaries/kubescape가 이 상태였다, 2026-07-25).
MIN_VALID_BYTES=1024

# 번들 무결성 목록. 업스트림이 체크섬을 게시하는 자산은 받은 즉시 그것과 대조하고,
# 우리가 만드는 아카이브(`docker save | gzip`은 바이트 재현성이 없다)는 생성 시점 해시를
# 여기에 기록해 두어 설치 시 이송 중 손상·변조를 잡는다.
MANIFEST="${AIRGAP_DIR}/manifest.sha256"
DIGESTS_LOCK="${AIRGAP_DIR}/digests.lock"
DIGESTS_TMP="$(mktemp -t kubemetal-airgap-digests)"
trap 'rm -f "${DIGESTS_TMP:-}"' EXIT

is_valid() {
  local f="$1"
  [ -f "$f" ] || return 1
  [ "$(wc -c < "$f" | tr -d ' ')" -ge "$MIN_VALID_BYTES" ]
}

sha256_of() { shasum -a 256 "$1" | awk '{print $1}'; }

# digests.lock 변경 여부를 이 실행 전/후로 비교해, 실제로 이미지가 바뀐 경우에만 오래된
# sbom/ 증거를 지운다(#98 후속). SBOM evidence는 생성 시점 digests.lock과 짝지어 있어서,
# 재수집으로 digest가 달라지면 그 evidence는 더 이상 유효하지 않은데도 이 스크립트가 그걸
# 그대로 manifest.sha256에 재해시해 넣으면 install 단계에서야 "SBOM digest differs"로
# 뒤늦게 드러난다 — 수집 시점에 곧바로 지우고 알리는 편이 D22에 맞다.
OLD_DIGESTS_LOCK_SHA=""
[ -f "$DIGESTS_LOCK" ] && OLD_DIGESTS_LOCK_SHA="$(sha256_of "$DIGESTS_LOCK")"

# 옛 sbom/ 증거는 lock이 처음 바뀌기 **전에** 지운다: 그 뒤에 끊기면 다음 실행은 바뀐
# lock을 "이전" 값으로 읽어 알아채지 못한다.
drop_stale_sbom() {
  if [ -d "${AIRGAP_DIR}/sbom" ]; then
    echo "  -> digests.lock이 바뀌어 오래된 sbom/ 증거를 제거합니다 — 현재 digest로 다시 생성합니다."
    rm -rf "${AIRGAP_DIR}/sbom"
  fi
}

# #412: archive 하나의 lock 항목을 바꾼다(항목 인자가 없으면 뺀다).
record_digest() {
  local archive_name="$1" record="${2:-}"
  if [ -n "$record" ] || digest_lock_record_for_archive "$DIGESTS_LOCK" "$archive_name" >/dev/null 2>&1; then
    drop_stale_sbom
    replace_digest_lock_record "$DIGESTS_LOCK" "$archive_name" "$record"
  fi
}

# 업스트림이 게시한 기대 해시를 가져온다.
#   bare  : 파일 전체가 sha256 한 줄 (kubescape의 `<asset>.sha256`)
#   list  : `<sha>  <파일명>` 목록에서 해당 항목 (k3s의 `sha256sum-arm64.txt`)
fetch_expected_sha() {
  local kind="$1" url="$2" entry="${3:-}"
  case "$kind" in
    bare) curl -fsSL -m 30 "$url" 2>/dev/null | tr -d '[:space:]' ;;
    list) curl -fsSL -m 30 "$url" 2>/dev/null | awk -v e="$entry" '$2 == e {print $1; exit}' ;;
  esac
}

# 업스트림 체크섬이 있으면 반드시 대조한다 — 불일치 파일은 남기지 않고 폐기한다.
# 기대 해시 조회 자체가 실패하면 검증 없이 통과시키지 않고 실패로 처리한다.
fetch_binary() {
  local name="$1" url="$2" sha_kind="$3" sha_url="$4" sha_entry="${5:-}"
  local dest="${AIRGAP_DIR}/binaries/${name}"

  local expected
  expected="$(fetch_expected_sha "$sha_kind" "$sha_url" "$sha_entry")"
  if [ -z "$expected" ]; then
    echo "  !! ${name}: 업스트림 체크섬을 가져오지 못했습니다 — 검증 없이 저장하지 않습니다." >&2
    FAILED+=("checksum-unavailable:${name}")
    return 0
  fi

  if is_valid "$dest" && [ "$(sha256_of "$dest")" = "$expected" ]; then
    echo "  -> 이미 보유(체크섬 일치): ${name}"
    return 0
  fi
  if [ -f "$dest" ]; then
    echo "  -> 무효 파일 폐기 후 재수집: ${name} ($(wc -c < "$dest" | tr -d ' ')B)"
    rm -f "$dest"
  fi

  echo "  -> 다운로드: ${name}"
  # -f: HTTP 에러를 실패로 처리(에러 페이지를 파일로 저장하지 않는다)
  if ! curl -fsSL "$url" -o "${dest}.part"; then
    rm -f "${dest}.part"
    FAILED+=("binary:${name}")
    return 0
  fi

  local actual
  actual="$(sha256_of "${dest}.part")"
  if [ "$actual" != "$expected" ]; then
    echo "  !! ${name}: 체크섬 불일치 (기대 ${expected}, 실제 ${actual}) — 폐기합니다." >&2
    rm -f "${dest}.part"
    FAILED+=("checksum-mismatch:${name}")
    return 0
  fi

  chmod +x "${dest}.part"
  mv "${dest}.part" "$dest"
  echo "     체크섬 검증 통과: ${expected}"
}

echo "[1/5] K3s & Kubescape 바이너리 수집..."
K3S_BASE="https://github.com/k3s-io/k3s/releases/download/v1.28.2%2Bk3s1"
# Apple Silicon 전용 프로젝트다 — K3s는 Colima(vz)의 **arm64 리눅스 VM**에서 돈다.
# 자산 `k3s`는 amd64라 이 VM에서 실행될 수 없다(실기기 확인 2026-07-25: 수집돼 있던
# 파일이 `ELF 64-bit x86-64`였다). arm64 자산은 `k3s-arm64`이며, 로컬 파일명은
# get_airgap_status가 기대하는 `binaries/k3s`를 유지한다.
fetch_binary "k3s" "${K3S_BASE}/k3s-arm64" list "${K3S_BASE}/sha256sum-arm64.txt" "k3s-arm64"
# 자산명은 `kubescape-arm64-macos-latest` — `kubescape-macos-arm64`는 존재하지 않는 이름이라
# 404를 돌려주며, 구버전 스크립트는 그 "Not Found" 본문을 바이너리로 저장했다(D23, 2026-07-25).
KS_BASE="https://github.com/kubescape/kubescape/releases/download/v3.0.0"
fetch_binary "kubescape" "${KS_BASE}/kubescape-arm64-macos-latest" \
  bare "${KS_BASE}/kubescape-arm64-macos-latest.sha256"

echo "[2/5] Helm 차트 오프라인 번들링..."
# CRD 차트가 본 차트의 선행 조건이다(D33 개정 2) — 이것 없이 본 차트만 받아두면 폐쇄망
# 최초 설치가 `no matches for kind "Agent"`로 죽는다. colima는 수동 설치분 CRD가 남아
# 있어 이 누락이 드러나지 않았다(narwhal 실측 2026-08-05).
# 최종 이름에는 다 받은 차트만 둔다: helm이 끊기면 별도 디렉터리에 남고, 다음 실행이 지운다.
CHART_TMP="${AIRGAP_DIR}/charts/.pull.part"
rm -rf "$CHART_TMP"
pull_chart() {
  local chart="$1" file="$1-0.9.12.tgz"
  if is_valid "${AIRGAP_DIR}/charts/${file}"; then
    echo "  -> 이미 보유: ${file}"
    return 0
  fi
  if ! { mkdir -p "$CHART_TMP" \
         && helm pull "oci://ghcr.io/kagent-dev/kagent/helm/${chart}" \
              --version 0.9.12 --destination "$CHART_TMP" \
         && mv "${CHART_TMP}/${file}" "${AIRGAP_DIR}/charts/${file}"; }; then
    FAILED+=("chart:${chart}-0.9.12")
  fi
  rm -rf "$CHART_TMP"
}
pull_chart kagent-crds
pull_chart kagent

echo "[3/5] 컨테이너 이미지 수집 및 .tar.gz 압축..."
# 매니페스트가 요구하는 이미지는 **매니페스트에서 직접 뽑는다**. 목록을 여기에 손으로
# 적어두면 매니페스트가 올라갈 때 조용히 어긋난다 — 실제로 mlflow(v2.10.0 vs v3.14.0)·
# seaweedfs(3.60 vs 4.40)가 구버전으로 굳어 있었고 prefect·curl은 아예 빠져 있어서,
# 폐쇄망 설치 시 세 파드가 ImagePullBackOff로 죽는 상태였다(2026-07-25).
# 매니페스트가 선언하지 않는 이미지는 verify_offline_images.sh와 공유하는 파일에서 읽는다
# — 두 스크립트에 각각 적어두면 그 사이에서 또 어긋난다. 읽는 규칙도 lib.sh 하나에 둔다.
# bash 3.2(macOS 기본)에는 mapfile이 없다 — while-read로 채운다.
HELM_IMAGES=()
while IFS= read -r img; do
  HELM_IMAGES+=("$img")
done < <(read_image_list "${SCRIPT_DIR}/images-helm.txt")

MANIFEST_IMAGES=()
while IFS= read -r img; do
  [ -n "$img" ] && MANIFEST_IMAGES+=("$img")
done < <(manifest_images "$PROJECT_ROOT")

if [ ${#MANIFEST_IMAGES[@]} -eq 0 ]; then
  echo "  !! 매니페스트에서 이미지를 하나도 찾지 못했습니다 — 경로/형식을 확인하세요." >&2
  FAILED+=("manifest-images-empty")
fi
echo "  -> 매니페스트 유래 ${#MANIFEST_IMAGES[@]}개 + Helm/도구 ${#HELM_IMAGES[@]}개"

# 중복 제거(매니페스트와 Helm 목록이 겹칠 수 있다).
IMAGES=()
for img in "${HELM_IMAGES[@]}" "${MANIFEST_IMAGES[@]}"; do
  dup=0
  for seen in ${IMAGES[@]+"${IMAGES[@]}"}; do [ "$seen" = "$img" ] && dup=1 && break; done
  [ "$dup" -eq 0 ] && IMAGES+=("$img")
done

if ! command -v docker >/dev/null 2>&1; then
  echo "  !! docker CLI가 없어 이미지 수집을 건너뜁니다." >&2
  FAILED+=("images:docker-missing")
else
  for img in "${IMAGES[@]}"; do
    safe_name="$(image_archive_name "$img")"
    targz_path="${AIRGAP_DIR}/images/${safe_name}.tar.gz"
    tar_path="${AIRGAP_DIR}/images/${safe_name}.tar"

    # 이전 버전이 남긴 비압축 .tar가 있으면 .tar.gz로 전환한다. .tar가 남아 있는 한 그것이
    # 원본이다(옛 `gzip -f`가 끊기면 반쪽 .tar.gz가 함께 남는다).
    if is_valid "$tar_path"; then
      echo "  -> .tar → .tar.gz 전환: $(basename "$tar_path")"
      if gzip -c "$tar_path" > "${targz_path}.part" && mv "${targz_path}.part" "$targz_path"; then
        rm -f "$tar_path"
      else
        rm -f "${targz_path}.part"
        FAILED+=("gzip:${safe_name}")
        continue
      fi
    fi

    # 5c022a1 회귀: 캐시 hit에서 재-pull하지 않으므로 새 digest를 관측할 수 없다. 기존 lock의
    # 항목을 이어받고, 항목이 없는 archive는 믿지 않고 다시 받는다(provenance를 지어내지 않는다).
    if is_valid "$targz_path"; then
      if preserve_digest_lock_record "$DIGESTS_LOCK" "${safe_name}.tar.gz" "$DIGESTS_TMP" 2>/dev/null; then
        echo "  -> 이미 보유: ${safe_name}.tar.gz"
        continue
      fi
      echo "  -> digests.lock 항목이 없는 archive는 믿지 않고 다시 받습니다: ${safe_name}.tar.gz"
    fi
    # 옛 파일은 새 것을 다 받기 전에는 지우지 않는다: 받지 못하면(오프라인, Colima 정지) 다시
    # 구할 수 없다. 항목이 없으니 설치는 그것을 믿지 않는다.

    echo "  -> 수집: $img"
    if ! docker --context "$COLIMA_CONTEXT" pull "$img"; then
      FAILED+=("pull:${img}")
      continue
    fi
    if ! repo_digest="$(image_repo_digest_lock_value "$img")"; then
      echo "  !! ${img}: pull 뒤 RepoDigest를 조회하지 못했습니다." >&2
      FAILED+=("repo-digest-inspect:${img}")
      continue
    fi
    if ! image_id="$(image_id_lock_value "$img")" || [ -z "$image_id" ]; then
      echo "  !! ${img}: pull 뒤 image ID를 조회하지 못했습니다." >&2
      FAILED+=("image-id-inspect:${img}")
      continue
    fi
    record="$img $repo_digest $image_id"
    # 최종 이름을 주기 전에 옛 항목을 먼저 뺀다 — 새 archive가 옛 항목과 짝지어지면 안 된다.
    if docker --context "$COLIMA_CONTEXT" save "$img" | gzip > "${targz_path}.part" \
         && record_digest "${safe_name}.tar.gz" \
         && mv "${targz_path}.part" "$targz_path" \
         && record_digest "${safe_name}.tar.gz" "$record"; then
      printf '%s\n' "$record" >> "$DIGESTS_TMP"
    else
      rm -f "${targz_path}.part"
      FAILED+=("save:${img}")
    fi
  done
fi

# 이 실행에서 archive로 확인한 항목만 lock에 남긴다. 일부 항목이 빠지면 설치가 그
# 불완전성을 fail-closed로 드러낸다.
if ! write_digest_lock "$DIGESTS_TMP" "$DIGESTS_LOCK"; then
  rm -f "$DIGESTS_LOCK" "${DIGESTS_LOCK}.part"
  FAILED+=("digests-lock")
fi

NEW_DIGESTS_LOCK_SHA=""
[ -f "$DIGESTS_LOCK" ] && NEW_DIGESTS_LOCK_SHA="$(sha256_of "$DIGESTS_LOCK")"
if [ "$NEW_DIGESTS_LOCK_SHA" != "$OLD_DIGESTS_LOCK_SHA" ]; then
  drop_stale_sbom
fi

echo "[4/5] K8s 매니페스트 렌더링..."
# CWD가 프로젝트 루트라는 보장이 없다 — 스크립트 위치 기준으로 해석한다.
# 추가만 하면 소스에서 지워지거나 옮겨진 파일이 번들에 남아 설치 때 되살아난다
# (kagent-values.yaml을 scripts/helm/으로 옮긴 뒤 실제로 재현됐다) — 매번 비우고 채운다.
# 비우는 것은 렌더에 성공한 **뒤**다: 먼저 비우면 렌더 실패나 중단이 멀쩡한 번들을 망가뜨린다.
# 원본 yaml을 복사하지 않는다(#352). 디렉터리에는 kustomization.yaml과 스택 밖 리소스가
# 섞여 있다. `make provision`·앱의 관리 colima 대상과 같은 인자로 render.sh를 거친다.
STACK_MANIFEST="${AIRGAP_DIR}/${BUNDLE_STACK_MANIFEST}"
if ! { bash "${PROJECT_ROOT}/scripts/k8s/render.sh" --namespace default --keep-bridge \
         > "${STACK_MANIFEST}.part" \
       && find "${AIRGAP_DIR}/manifests" -name '*.yaml' ! -path "$STACK_MANIFEST" -delete \
       && mv "${STACK_MANIFEST}.part" "$STACK_MANIFEST"; }; then
  rm -f "${STACK_MANIFEST}.part"
  FAILED+=("manifests")
fi

echo "[5/5] 번들 무결성 목록 생성..."
# 끊긴 SBOM 생성이 남긴 작업 디렉터리는 번들의 일부가 아니다.
rm -rf "${AIRGAP_DIR}"/.sbom.*
# Only publish a completed bundle after every locked image has a validated SBOM.
if [ ${#FAILED[@]} -eq 0 ]; then
  if ! AIRGAP_DIR="$AIRGAP_DIR" bash "${SCRIPT_DIR}/generate_sbom.sh"; then
    FAILED+=("required-sbom")
  fi
fi
# SBOM generation may have failed after producing no usable evidence. Do not write a
# success-shaped transport manifest for an incomplete bundle.
if [ ${#FAILED[@]} -ne 0 ]; then
  echo "실패 항목 ${#FAILED[@]}건: ${FAILED[*]}" >&2
  echo "부분 수집 상태 — ${AIRGAP_DIR}" >&2
  exit 1
fi
# 이송(외장 매체 → 폐쇄망) 중 손상·변조를 설치 시점에 잡기 위한 목록.
# 경로는 AIRGAP_DIR 기준 상대경로여야 `shasum -c`가 그대로 검증할 수 있다.
# 작성 중인 임시 파일은 **스캔 대상 밖**에 둔다 — AIRGAP_DIR 안에 두면 find가 그것까지
# 목록에 넣고, 곧 rename으로 사라져 검증이 항상 깨진다(실측으로 확인).
if ! MANIFEST_TMP="$(mktemp -t kubemetal-airgap-manifest)"; then
  FAILED+=("manifest-temp")
fi
trap 'rm -f "$MANIFEST_TMP" "${DIGESTS_TMP:-}"' EXIT
if [ ${#FAILED[@]} -eq 0 ] && ! (
  cd "${AIRGAP_DIR}" || exit 1
  find . -type f ! -name "$(basename "$MANIFEST")" ! -name '*.part' -print0 \
    | sort -z \
    | xargs -0 shasum -a 256
) > "$MANIFEST_TMP"; then
  FAILED+=("manifest-write")
fi
if [ ${#FAILED[@]} -eq 0 ] && ! mv "$MANIFEST_TMP" "$MANIFEST"; then
  FAILED+=("manifest-publish")
fi
# D23: publishing hashes is insufficient evidence; read them back against the
# bundle before reporting success. Keep the collect-all-failures shell policy.
if [ ${#FAILED[@]} -eq 0 ] && ! (cd "$AIRGAP_DIR" && shasum -a 256 -c manifest.sha256); then
  FAILED+=("manifest-verify")
fi
if [ ${#FAILED[@]} -eq 0 ]; then
  echo "  -> $(wc -l < "$MANIFEST" | tr -d ' ')개 파일 해시 기록: ${MANIFEST}"
fi

echo ""
if [ ${#FAILED[@]} -eq 0 ]; then
  echo "완료: 모든 자원 수집 성공 — ${AIRGAP_DIR}"
  exit 0
fi

echo "실패 항목 ${#FAILED[@]}건: ${FAILED[*]}" >&2
echo "부분 수집 상태 — ${AIRGAP_DIR}" >&2
exit 1
