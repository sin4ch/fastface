#!/usr/bin/env bash
# Download and SHA-256 verify official InsightFace buffalo_sc ONNX models
# (SCRFD-500M detector + ArcFace MobileFaceNet recognizer).
set -euo pipefail

DEST_DIR="${1:-/usr/local/share/fastface/models}"
ZIP_URL="https://github.com/deepinsight/insightface/releases/download/v0.7/buffalo_sc.zip"
ZIP_SHA256="57d31b56b6ffa911c8a73cfc1707c73cab76efe7f13b675a05223bf42de47c72"
DET_SHA256="5e4447f50245bbd7966bd6c0fa52938c61474a04ec7def48753668a9d8b4ea3a"
REC_SHA256="9cc6e4a75f0e2bf0b1aed94578f144d15175f357bdc05e815e5c4a02b319eb4f"

have_valid_models() {
    [ -f "${DEST_DIR}/det_500m.onnx" ] && [ -f "${DEST_DIR}/w600k_mbf.onnx" ] || return 1
    printf '%s  %s\n%s  %s\n' \
        "${DET_SHA256}" "${DEST_DIR}/det_500m.onnx" \
        "${REC_SHA256}" "${DEST_DIR}/w600k_mbf.onnx" | sha256sum -c --status -
}

if have_valid_models; then
    echo "Models already present and SHA-256 verified in ${DEST_DIR}."
    exit 0
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

echo "Downloading InsightFace buffalo_sc.zip..."
if command -v curl >/dev/null 2>&1; then
    curl -fL --retry 3 -o "${TMP_DIR}/buffalo_sc.zip" "${ZIP_URL}"
elif command -v wget >/dev/null 2>&1; then
    wget -O "${TMP_DIR}/buffalo_sc.zip" "${ZIP_URL}"
else
    echo "Error: curl or wget is required to download models." >&2
    exit 1
fi

echo "Verifying archive SHA-256..."
echo "${ZIP_SHA256}  ${TMP_DIR}/buffalo_sc.zip" | sha256sum -c -

echo "Extracting det_500m.onnx and w600k_mbf.onnx..."
if command -v unzip >/dev/null 2>&1; then
    unzip -o -j "${TMP_DIR}/buffalo_sc.zip" '*det_500m.onnx' '*w600k_mbf.onnx' -d "${TMP_DIR}" >/dev/null
elif command -v python3 >/dev/null 2>&1; then
    python3 - "${TMP_DIR}/buffalo_sc.zip" "${TMP_DIR}" <<'PY'
import os, sys, zipfile
with zipfile.ZipFile(sys.argv[1]) as zf:
    for name in zf.namelist():
        base = os.path.basename(name)
        if base in ("det_500m.onnx", "w600k_mbf.onnx"):
            with zf.open(name) as src, open(os.path.join(sys.argv[2], base), "wb") as dst:
                dst.write(src.read())
PY
else
    echo "Error: unzip or python3 is required to extract buffalo_sc.zip." >&2
    exit 1
fi

echo "Verifying extracted model SHA-256 checksums..."
printf '%s  %s\n%s  %s\n' \
    "${DET_SHA256}" "${TMP_DIR}/det_500m.onnx" \
    "${REC_SHA256}" "${TMP_DIR}/w600k_mbf.onnx" | sha256sum -c -

install -d -m 0755 "${DEST_DIR}"
install -m 0644 "${TMP_DIR}/det_500m.onnx" "${DEST_DIR}/det_500m.onnx"
install -m 0644 "${TMP_DIR}/w600k_mbf.onnx" "${DEST_DIR}/w600k_mbf.onnx"
echo "Installed verified ONNX models to ${DEST_DIR}."
