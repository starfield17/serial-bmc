#!/usr/bin/env bash
set -euo pipefail

SKILL_NAME="serial-bmc"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MODE="global"
WORKSPACE_DIR=""
ACTION="install"
DRY_RUN=0

usage() {
  cat <<'EOF'
Usage: install.sh [OPTIONS]

Opt-in installer for the serial-bmc Antigravity Agent Skill.
Creates a symlink pointing to this skill directory (never modifies files unless invoked).

Options:
  --global             Install into ~/.gemini/config/skills/serial-bmc (default)
  --workspace <dir>    Install into <dir>/.agents/skills/serial-bmc
  --uninstall          Remove the installed symlink
  --dry-run            Show planned action without modifying the filesystem
  -h, --help           Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --global)
      MODE="global"
      shift
      ;;
    --workspace)
      [[ $# -ge 2 ]] || { echo "Error: --workspace requires a directory path" >&2; exit 2; }
      MODE="workspace"
      WORKSPACE_DIR="$2"
      shift 2
      ;;
    --uninstall)
      ACTION="uninstall"
      shift
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Error: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ ! -f "${SCRIPT_DIR}/SKILL.md" ]]; then
  echo "Error: SKILL.md not found in ${SCRIPT_DIR}" >&2
  exit 1
fi

if [[ "${MODE}" == "global" ]]; then
  TARGET_ROOT="${HOME}/.gemini/config/skills"
else
  TARGET_ROOT="$(cd "${WORKSPACE_DIR}" && pwd)/.agents/skills"
fi

TARGET_LINK="${TARGET_ROOT}/${SKILL_NAME}"

if [[ "${ACTION}" == "uninstall" ]]; then
  if [[ -L "${TARGET_LINK}" ]]; then
    if [[ "${DRY_RUN}" -eq 1 ]]; then
      echo "[dry-run] rm '${TARGET_LINK}'"
    else
      rm "${TARGET_LINK}"
      echo "Removed skill symlink: ${TARGET_LINK}"
    fi
  elif [[ -e "${TARGET_LINK}" ]]; then
    echo "Refusing to remove non-symlink path: ${TARGET_LINK}" >&2
    exit 1
  else
    echo "Not installed at: ${TARGET_LINK}"
  fi
  exit 0
fi

if [[ -e "${TARGET_LINK}" && ! -L "${TARGET_LINK}" ]]; then
  echo "Error: ${TARGET_LINK} exists and is not a symlink; move it aside first." >&2
  exit 1
fi

if [[ "${DRY_RUN}" -eq 1 ]]; then
  echo "[dry-run] mkdir -p '${TARGET_ROOT}'"
  echo "[dry-run] ln -sfn '${SCRIPT_DIR}' '${TARGET_LINK}'"
  exit 0
fi

mkdir -p "${TARGET_ROOT}"
ln -sfn "${SCRIPT_DIR}" "${TARGET_LINK}"
echo "Installed ${SKILL_NAME} skill: ${TARGET_LINK} -> ${SCRIPT_DIR}"
