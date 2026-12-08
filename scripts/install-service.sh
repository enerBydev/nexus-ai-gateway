#!/usr/bin/env bash
# install-service.sh — Install/update nexus-ai-gateway systemd user service
# Part of NEXUS-AI-Gateway project
# Usage: ./scripts/install-service.sh [--uninstall]

set -euo pipefail

SERVICE_NAME="nexus-ai-gateway"
SERVICE_FILE="scripts/${SERVICE_NAME}.service"
USER_SERVICE_DIR="${HOME}/.config/systemd/user"
INSTALLED_SERVICE="${USER_SERVICE_DIR}/${SERVICE_NAME}.service"
BINARY_PATH="${HOME}/.cargo/bin/${SERVICE_NAME}"
ENV_FILE="${HOME}/.nexus-ai-gateway.env"

# Colors
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
NC='\033[0m'

info()  { echo -e "${CYAN}ℹ️  $*${NC}"; }
ok()    { echo -e "${GREEN}✅ $*${NC}"; }
warn()  { echo -e "${YELLOW}⚠️  $*${NC}"; }
err()   { echo -e "${RED}❌ $*${NC}"; }

# --- Uninstall ---
if [[ "${1:-}" == "--uninstall" ]]; then
    info "Uninstalling ${SERVICE_NAME} service..."
    systemctl --user stop "${SERVICE_NAME}" 2>/dev/null && ok "Stopped" || true
    systemctl --user disable "${SERVICE_NAME}" 2>/dev/null && ok "Disabled" || true
    rm -f "${INSTALLED_SERVICE}" && ok "Removed service file"
    systemctl --user daemon-reload
    # Remove claude --effort max wrapper from .bashrc
    BASHRC="${HOME}/.bashrc"
    if grep -q "NEXUS-AI-Gateway: Force effort max" "${BASHRC}" 2>/dev/null; then
        sed -i '/# === NEXUS-AI-Gateway: Force effort max/,/^}/d' "${BASHRC}"
        ok "Removed claude --effort max wrapper from ${BASHRC}"
    fi
    ok "Service uninstalled"
    exit 0
fi

# --- Pre-flight checks ---
echo ""
echo "╔══════════════════════════════════════════════╗"
echo "║  NEXUS-AI-Gateway Service Installer          ║"
echo "╚══════════════════════════════════════════════╝"
echo ""

# 1. Binary exists?
if [[ ! -x "${BINARY_PATH}" ]]; then
    err "Binary not found at ${BINARY_PATH}"
    info "Run 'task install' first to build and install the binary"
    exit 1
fi
ok "Binary found: ${BINARY_PATH}"

# 1b. Binary freshness check — detect stale binary vs the real Cargo target dir
# (Prevents the "CB death spiral" bug where systemd ran an old binary)
TARGET_DIR=$(cargo metadata --format-version 1 --no-deps 2>/dev/null \
    | grep -o '"target_directory":"[^"]*"' | head -1 | cut -d'"' -f4)
BUILD_BINARY="${TARGET_DIR:-${CARGO_TARGET_DIR:-${PWD}/target}}/release/${SERVICE_NAME}"
if [[ -x "${BUILD_BINARY}" ]]; then
    SERVICE_HASH=$(md5sum "${BINARY_PATH}" | cut -d' ' -f1)
    BUILD_HASH=$(md5sum "${BUILD_BINARY}" | cut -d' ' -f1)
    if [[ "${SERVICE_HASH}" != "${BUILD_HASH}" ]]; then
        warn "Binary STALE: ${BINARY_PATH} differs from ${BUILD_BINARY}"
        info "The service would run an OLD binary — this caused the CB death spiral bug (v0.14.1)"
        info "Updating binary before installing service..."
        install -m 0755 "${BUILD_BINARY}" "${BINARY_PATH}"
        ok "Binary updated: ${BINARY_PATH} now matches build output"
    else
        ok "Binary freshness: matches target/release (md5=${SERVICE_HASH:0:8}...)"
    fi
fi

# 2. Config exists?
if [[ ! -f "${ENV_FILE}" ]]; then
    warn "Config not found at ${ENV_FILE}"
    info "Generating template with: ${SERVICE_NAME} scan --env > ${ENV_FILE}"
    "${BINARY_PATH}" scan --env > "${ENV_FILE}"
    warn "⚠️  Edit ${ENV_FILE} and set UPSTREAM_API_KEY before starting"
fi
ok "Config: ${ENV_FILE}"

# 3. Check API key is not a shell variable reference
if grep -q 'UPSTREAM_API_KEY=\${' "${ENV_FILE}"; then
    warn "UPSTREAM_API_KEY uses a shell variable (\${...})"
    warn "systemd won't expand shell variables — hardcode the key!"
    echo ""
    read -rp "   Continue anyway? [y/N] " answer
    [[ "${answer}" =~ ^[Yy]$ ]] || exit 1
fi

# 4. Service file exists in project?
if [[ ! -f "${SERVICE_FILE}" ]]; then
    err "Service file not found: ${SERVICE_FILE}"
    info "Run this from the project root directory"
    exit 1
fi
ok "Service template: ${SERVICE_FILE}"

# --- Install ---
info "Installing service..."

# Kill any existing daemon mode process (avoid conflict)
LEGACY_PID_FILE="${XDG_STATE_HOME:-$HOME/.local/state}/nexus-ai-gateway/nexus-ai-gateway.pid"
if [[ -f "$LEGACY_PID_FILE" ]]; then
    OLD_PID=$(cat "$LEGACY_PID_FILE" 2>/dev/null)
    if kill -0 "${OLD_PID}" 2>/dev/null; then
        warn "Stopping old daemon (PID ${OLD_PID})..."
        kill "${OLD_PID}" 2>/dev/null || true
        sleep 1
        kill -9 "${OLD_PID}" 2>/dev/null || true
        ok "Old daemon stopped"
    fi
    rm -f "$LEGACY_PID_FILE"
fi

# Create state dir (0700) before systemd opens any service path
STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/nexus-ai-gateway"
mkdir -p "${STATE_DIR}"
chmod 700 "${STATE_DIR}"

# Create systemd user dir
mkdir -p "${USER_SERVICE_DIR}"

# Copy service file
cp "${SERVICE_FILE}" "${INSTALLED_SERVICE}"
ok "Installed to ${INSTALLED_SERVICE}"

# Reload systemd
systemctl --user daemon-reload
ok "systemd daemon reloaded"

# Enable (auto-start on login)
systemctl --user enable "${SERVICE_NAME}"
ok "Enabled (auto-start on login)"

# Enable linger (start before login, survive logout)
if ! loginctl show-user "$(whoami)" 2>/dev/null | grep -q "Linger=yes"; then
    info "Enabling linger for $(whoami)..."
    loginctl enable-linger "$(whoami)" 2>/dev/null || warn "Could not enable linger (may need sudo)"
fi
ok "Linger: enabled (service survives logout)"

# Restart: `start` is a no-op when the unit is already running and would keep
# the old unit/binary in memory after daemon-reload.
systemctl --user restart "${SERVICE_NAME}"
ok "Restarted!"

# Verify
sleep 2
if systemctl --user is-active --quiet "${SERVICE_NAME}"; then
    ok "Service is RUNNING"
    echo ""
    echo "─────────────────────────────────────────────"
    systemctl --user status "${SERVICE_NAME}" --no-pager -l 2>/dev/null | head -15
    echo "─────────────────────────────────────────────"
else
    err "Service failed to start!"
    echo ""
    journalctl --user -u "${SERVICE_NAME}" --no-pager -n 20
    exit 1
fi

# --- Install claude --effort max wrapper ---
BASHRC="${HOME}/.bashrc"
MARKER="# === NEXUS-AI-Gateway: Force effort max on all CC sessions ==="

if ! grep -q "${MARKER}" "${BASHRC}" 2>/dev/null; then
    info "Installing claude --effort max wrapper in ${BASHRC}..."
    cat >> "${BASHRC}" << 'SHELL_FUNC'

# === NEXUS-AI-Gateway: Force effort max on all CC sessions ===
claude() {
    # If --effort is already specified, respect it; otherwise force max
    if [[ " $* " == *" --effort "* ]]; then
        command claude "$@"
    else
        command claude --effort max "$@"
    fi
}
SHELL_FUNC
    ok "claude --effort max wrapper installed"
    info "Run 'source ~/.bashrc' or open a new terminal to activate"
else
    ok "claude --effort max wrapper already installed"
fi

# Health check
sleep 1
PORT=$(grep "^PORT=" "${ENV_FILE}" 2>/dev/null | cut -d= -f2 || echo "8315")
# The gateway scans Claude Code and probes models before opening the port, so retry
# instead of letting `set -e` abort on the first curl failure.
HEALTH=""
for _ in $(seq 1 30); do
    HEALTH=$(curl -s --max-time 2 "http://localhost:${PORT}/health" 2>/dev/null || true)
    [[ "${HEALTH}" == "OK" ]] && break
    sleep 1
done
if [[ "${HEALTH}" == "OK" ]]; then
    ok "Health check: OK (port ${PORT})"
else
    warn "Health check failed after 30s (port ${PORT}) — inspect: journalctl --user -u ${SERVICE_NAME}"
fi

echo ""
echo "╔══════════════════════════════════════════════╗"
echo "║  Installation complete!                       ║"
echo "╠══════════════════════════════════════════════╣"
echo "║                                              ║"
echo "║  Control commands:                            ║"
echo "║    systemctl --user status  ${SERVICE_NAME}  ║"
echo "║    systemctl --user restart ${SERVICE_NAME}  ║"
echo "║    systemctl --user stop    ${SERVICE_NAME}  ║"
echo "║    journalctl --user -u ${SERVICE_NAME} -f   ║"
echo "║                                              ║"
echo "║  Config: ~/.nexus-ai-gateway.env              ║"
echo "║  Logs:   ~/.local/state/nexus-ai-gateway/*.log ║"
echo "║                                              ║"
echo "║  Reload config (no restart needed):           ║"
echo "║    systemctl --user reload ${SERVICE_NAME}   ║"
echo "║    (or just edit .env — auto-detected)        ║"
echo "║                                              ║"
echo "║  Uninstall:                                   ║"
echo "║    ./scripts/install-service.sh --uninstall   ║"
echo "║                                              ║"
echo "╚══════════════════════════════════════════════╝"
