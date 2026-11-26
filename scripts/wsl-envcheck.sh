#!/usr/bin/env bash
set -uo pipefail
sudo -n true && echo SUDO_OK || echo SUDO_NEEDS_PASSWORD
which cmake || true
dpkg -l | grep -E 'libclang|cmake' | head -20 || true
