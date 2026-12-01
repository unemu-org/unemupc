#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
set -euo pipefail
bash "$(dirname "$0")/bench.sh" --self-test
