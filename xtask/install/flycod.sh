#!/bin/sh
set -eu

# Two machines, one installer.
#
#   flycod.sh                     the session image cloud-init builds: the
#                                 daemon, its harnesses, and flycod.service.
#   flycod.sh host enroll <token> a machine the user owns: rootless Podman,
#                                 the flyco user, `flycod host enroll` against
#                                 the control plane, and flycod-host.service.
#
# The second is the one line the enrollment wizard hands out:
#   curl -fsSL https://dev.flyco.dev/install/flycod.sh | sudo sh -s -- host enroll fh_…

if [ "$(id -u)" -ne 0 ]; then
  echo "flycod installer must run as root" >&2
  exit 1
fi

usage() {
  echo "usage: flycod.sh [--asset-base URL] [--control-plane URL]                     set this machine up as a flyco session VM" >&2
  echo "       flycod.sh [--asset-base URL] [--control-plane URL] image-runtime       install the session container base runtime without flycod" >&2
  echo "       flycod.sh [--asset-base URL] [--control-plane URL] build-tools         install the hash-pinned tools a release build needs (bun)" >&2
  echo "       flycod.sh [--asset-base URL] [--control-plane URL] host enroll <token> enrol this machine as a flyco host" >&2
  exit 64
}

asset_base_arg=
control_plane_arg=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --asset-base)
      [ "$#" -ge 2 ] || usage
      asset_base_arg=${2%/}
      shift 2
      ;;
    --asset-base=*)
      asset_base_arg=${1#--asset-base=}
      asset_base_arg=${asset_base_arg%/}
      shift
      ;;
    --control-plane)
      [ "$#" -ge 2 ] || usage
      control_plane_arg=${2%/}
      shift 2
      ;;
    --control-plane=*)
      control_plane_arg=${1#--control-plane=}
      control_plane_arg=${control_plane_arg%/}
      shift
      ;;
    --)
      shift
      break
      ;;
    *)
      break
      ;;
  esac
done

if [ -n "$asset_base_arg" ]; then
  asset_base=$asset_base_arg
elif [ -n "$control_plane_arg" ] && [ -z "${FLYCO_ASSET_BASE:-}" ]; then
  asset_base="$control_plane_arg/install"
else
  asset_base=${FLYCO_ASSET_BASE:-https://dev.flyco.dev/install}
fi
asset_base=${asset_base%/}
binary_base=${FLYCO_BINARY_BASE:-$asset_base}
binary_base=${binary_base%/}
# The control plane a host enrols with is the origin serving this installer:
# a machine is enrolled into the deployment whose wizard printed the command,
# and there is nothing else on the machine that could know which that is.
control_plane=${control_plane_arg:-${FLYCO_CONTROL_PLANE:-${asset_base%/install}}}
control_plane=${control_plane%/}
install_root=/usr/local/bin
service_root=/etc/systemd/system
runtime_user=flyco
runtime_group=flyco
runtime_home=/home/flyco
host_config_dir=/etc/flyco
host_config=$host_config_dir/host.toml
# Where rootless Podman keeps this machine's containers and volumes. Its free
# space is what the control plane schedules sessions against.
volume_root=$runtime_home/.local/share/containers
# One subordinate id range per user, 65536 wide, as useradd itself allocates
# them. Rootless Podman maps the container's users into it.
subid_count=65536
subid_base=100000

case "$(uname -m)" in
  x86_64) artifact=flycod-linux-x86_64 ;;
  aarch64|arm64) artifact=flycod-linux-aarch64 ;;
  *)
    echo "flycod does not publish a binary for architecture $(uname -m)" >&2
    exit 1
    ;;
esac

download() {
  curl --fail --silent --show-error --location --retry 3 --output "$2" "$1"
}

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT HUP INT TERM
chmod 0755 "$scratch"

# The flyco user, with the login shell the caller's machine actually has.
create_runtime_user() {
  login_shell=$1
  if ! getent group "$runtime_group" >/dev/null; then
    groupadd --system "$runtime_group"
  fi
  if ! id "$runtime_user" >/dev/null 2>&1; then
    useradd --system --gid "$runtime_group" --create-home --home-dir "$runtime_home" --shell "$login_shell" "$runtime_user"
  fi
}

# The daemon binary, checked against the checksum published beside it.
# These names do not pick a version: the control plane serving this URL
# resolves each of them to the daemon build that speaks its own wire
# protocol, so a machine can never install a flycod its control plane
# refuses at attach — and a protocol nothing was ever published for answers
# 404, which fails this script the same way a missing release always did.
install_flycod() {
  download "$binary_base/$artifact.sha256" "$scratch/$artifact.sha256"
  expected_sha256=$(awk '{ print $1; exit }' "$scratch/$artifact.sha256")
  if [ -z "$expected_sha256" ]; then
    echo "checksum file $artifact.sha256 is empty" >&2
    exit 1
  fi
  download "$binary_base/$artifact?sha256=$expected_sha256" "$scratch/$artifact"
  (cd "$scratch" && sha256sum --check "$artifact.sha256")
  install -m 0755 "$scratch/$artifact" "$install_root/flycod"
}

# The hash-pinned Bun archive, downloaded and verified under
# `$scratch/bun`. Shared by the session runtime (where the release build
# drops it into the agent's home) and `build-tools` (where it lands on
# PATH for May's embedded-UI build) — the pins above are the one table.
fetch_bun() {
  case "$artifact" in
    flycod-linux-x86_64)
      bun_archive=bun-linux-x64.zip
      expected_bun_hash=$bun_sha256_x64
      ;;
    flycod-linux-aarch64)
      bun_archive=bun-linux-aarch64.zip
      expected_bun_hash=$bun_sha256_aarch64
      ;;
  esac
  download "https://github.com/oven-sh/bun/releases/download/bun-v$bun_version/$bun_archive" "$scratch/$bun_archive"
  printf '%s  %s\n' "$expected_bun_hash" "$scratch/$bun_archive" | sha256sum --check -
  unzip -q "$scratch/$bun_archive" -d "$scratch/bun"
}
# The ARM64 image also preinstalls the Chrome for Testing ARM64 zip:
# pinned May's managed-browser provisioner has no linux-aarch64
# artifact, so the daemon finds this one instead of downloading.
install_may_arm_browser() {
  [ "$artifact" = flycod-linux-aarch64 ] || return 0
  download "https://storage.googleapis.com/chrome-for-testing-public/$chrome_arm_version/linux-arm64/chrome-linux-arm64.zip" "$scratch/chrome-arm.zip"
  printf '%s  %s\n' "$chrome_arm_sha256" "$scratch/chrome-arm.zip" | sha256sum --check -
  install -d -o root -g root -m 0755 /opt/flyco/may-browser
  unzip -qo "$scratch/chrome-arm.zip" -d /opt/flyco/may-browser
  test -x /opt/flyco/may-browser/chrome-linux-arm64/chrome
}

# The May archive — built by the same publish that ships `flycod`, served
# under the same versioned names. Session images bind-mount the staged
# archive and checksum (`FLYCO_MAY_ARCHIVE`/`FLYCO_MAY_CHECKSUM`) because
# they build before the upload exists; every other machine downloads the
# pair exactly the way install_flycod does. The decompressed binary is what
# `$install_root/may` becomes.
install_may() {
  case "$artifact" in
    flycod-linux-x86_64) may_artifact=may-linux-x86_64.xz ;;
    flycod-linux-aarch64) may_artifact=may-linux-aarch64.xz ;;
  esac
  if [ -n "${FLYCO_MAY_ARCHIVE:-}" ] && [ -n "${FLYCO_MAY_CHECKSUM:-}" ]; then
    cp "$FLYCO_MAY_ARCHIVE" "$scratch/$may_artifact"
    cp "$FLYCO_MAY_CHECKSUM" "$scratch/$may_artifact.sha256"
  else
    download "$binary_base/$may_artifact.sha256" "$scratch/$may_artifact.sha256"
    expected_may_sha256=$(awk '{ print $1; exit }' "$scratch/$may_artifact.sha256")
    if [ -z "$expected_may_sha256" ]; then
      echo "checksum file $may_artifact.sha256 is empty" >&2
      exit 1
    fi
    download "$binary_base/$may_artifact?sha256=$expected_may_sha256" "$scratch/$may_artifact"
  fi
  (cd "$scratch" && sha256sum --check "$may_artifact.sha256")
  xz -dc "$scratch/$may_artifact" > "$scratch/may"
  install -m 0755 "$scratch/may" "$install_root/may"
}

# One systemd unit, downloaded and installed under its published name.
install_unit() {
  download "$asset_base/$1" "$scratch/$1"
  install -m 0644 "$scratch/$1" "$service_root/$1"
}

# The first free subordinate id range in `$1`, so two users on one machine
# never share a range.
next_subid() {
  [ -f "$1" ] || : >"$1"
  awk -F: -v base="$subid_base" '
    { end = $2 + $3; if (end > base) base = end }
    END { print base }
  ' "$1"
}

# ── The session image ──

# Pinned session-runtime tool versions and SHA-256 digests.
# Pinning versions and verifying hardcoded digests avoids per-boot unauthenticated
# GitHub API lookups and guarantees reproducible VM and container builds.
bun_version=1.3.4
bun_sha256_x64=33c6996049e8d37e8b815959b14b05e5b6f496121352bf11bae7d047193c28bf
bun_sha256_aarch64=c46e841fed85347521915b1b3904d6d175d8e2fd915e18e01c111318219115a4

claude_version=2.1.331
claude_dist_base=https://storage.googleapis.com/claude-code-dist-86c565f3-f756-42ad-8dfa-d59b1c096819/claude-code-releases
claude_sha256_x64=4c00839cf46beb2b38ec310105f2d538f7f9321fe46c636299b74bcab94626b1
claude_sha256_arm64=3e5afea76cf6ed53f42076d8b175c4ee3d9ab34cd9b90452da115d21ad0d5d31

codex_version=rust-v0.172.0
codex_sha256_x64=a2342a8f7f68f088be30620ccfe9cb84162c93a6b56177855961cda3ed6be392
codex_sha256_aarch64=0b99526c185a4425fe96a2214fb7b6a6a7f7c1471883b7afbebe97e15e83e79e

agy_version=1.5.16
agy_build=1.5.16-5250855658717184
agy_dist_base=https://storage.googleapis.com/antigravity-public/antigravity-cli
agy_sha256_x64=9bdab234d06bad1a61be2321072652eb06be78baff1acbfae47331da5a090abc
agy_sha256_aarch64=7ddeec790084e550af18adb04a5b6c5fdf2db3e1026854f49901a04cb4265c7e

pi_version=1.10.0
pi_sha256_x64=9d3ab63c88f9974b74526b206592f50b2ef6e5858a5016d174a0234b28a6bd82
pi_sha256_arm64=8a481b3a167f8442813e2263b1f6025a99480ac39b1d02f841b4627a8b2aaaba

pi_acp_version=0.0.36
# The npm registry's `dist.integrity` entry — sha512, base64.
pi_acp_sha512_base64='/v+bzVxkHApmPWMbd1lVlN2DlgoWZ1mB/nYp3KqSvEkTpT0hT3ydv5c/5zsi6pCc5pjXKGN/nav/8hks6k8Dqg=='

# pi-acp needs a real Node >= 20; the `node`/`npx` aliases on this runtime
# resolve to bun and stay resolving to bun — this one lives only for it.
node_version=22.24.0
node_sha256_x64=d97f6cf3dcda8aac8401ffc168b0e6b6debb387a10816752e40e4bc88de33fa2
node_sha256_arm64=2c80687029b236cb3db838be270e061391b6cee0bf32ac9aa303a3f15c405152

# The managed browser May drives on ARM64 images — chromiumoxide's
# provisioner returns no Linux ARM64 binary, so the image preinstalls
# the official Chrome for Testing ARM64 zip beside it.
chrome_arm_version=159.0.8154.112
chrome_arm_sha256=e843c235a8544e90d5db31d8113d49b3cffc40e57e3701280791a455c2994b5d

# Everything a session runs on, whether the machine is a VM or a container:
# the packages, the runtime user, the directories the daemon writes, bun for
# MCP server aliases (`bunx`/`npx`/`node`), native `claude`, `codex`, `devin`,
# and the shell the terminal opens. The two callers differ only in where
# `flycod` comes from and whether there is a systemd to hand it to, so this is
# the one list and they add their own line.
install_session_runtime() {
  export DEBIAN_FRONTEND=noninteractive
  apt-get update
  # xvfb + openbox + xfonts-base are the desktop a `computer_use` session
  # drives: Xvfb is the screen the daemon captures, openbox the window
  # manager its tools open windows under, and the fonts are what X clients
  # draw text with. They ship in every image because the daemon runs
  # unprivileged and cannot install them per-session.
  # The rest are the shared libraries the pinned May's managed headless
  # Chrome links against on Ubuntu 24.04, plus `lsof` for the stale-port
  # cleanup — the daemon provisions the binary itself on first start.
  apt-get install --yes --no-install-recommends ca-certificates curl fish git openssh-client unzip xz-utils python3 xvfb openbox xfonts-base lsof libnss3 libatk-bridge2.0-0 libgbm1 libasound2t64 libxkbcommon0 libcups2 libdrm2 libxcomposite1 libxdamage1 libxrandr2 libpango-1.0-0 libxfixes3 libxcb1 libcairo2 fonts-liberation
  rm -rf /var/lib/apt/lists/*

  create_runtime_user /usr/bin/fish

  # Dual-UID directory layout:
  # - Daemon-only secrets and state (`0700 root:root`): unreachable by the
  #   unprivileged agent user (`flyco`).
  # - Managed policy trees (`0755 root:root`): readable by the harnesses, never
  #   writable or replaceable by the agent user.
  # - Local Unix-socket runtime directory (`0750 root:flyco`): daemon binds the
  #   MCP broker and desktop IPC sockets; agent connects.
  # - Agent workspace and writable harness state (`flyco:flyco`).
  install -d -o root -g root -m 0700 /etc/flycod /var/lib/flyco/transcripts /var/lib/flyco/daemon-home
  install -d -o root -g root -m 0755 /var/lib/flyco /var/lib/flyco/codex /var/lib/flyco/devin-config /var/lib/flyco/antigravity /var/lib/flyco/antigravity/config /etc/claude-code
  install -d -o root -g root -m 1777 /tmp/.X11-unix
  install -d -o root -g "$runtime_group" -m 0750 /var/lib/flyco/run
  install -d -o "$runtime_user" -g "$runtime_group" -m 0755 /srv/flyco/work
  install -d -o "$runtime_user" -g "$runtime_group" -m 0750 /var/lib/flyco/claude /var/lib/flyco/devin /var/lib/flyco/antigravity/antigravity-cli /var/lib/flyco/may-home /var/lib/flyco/pi-agent

  # Bun, kept for `bunx`/`npx`/`node` MCP server registrations.
  fetch_bun
  install -d -o "$runtime_user" -g "$runtime_group" /home/flyco/.bun/bin
  install -m 0755 "$scratch/bun"/*/bun /home/flyco/.bun/bin/bun
  chown -R "$runtime_user:$runtime_group" /home/flyco/.bun

  # Native Claude Code CLI, driven directly in-process by `flycod` via `claude-acp`.
  case "$artifact" in
    flycod-linux-x86_64)
      claude_platform=linux-x64
      expected_claude_hash=$claude_sha256_x64
      ;;
    flycod-linux-aarch64)
      claude_platform=linux-arm64
      expected_claude_hash=$claude_sha256_arm64
      ;;
  esac
  download "$claude_dist_base/$claude_version/$claude_platform/claude" "$scratch/claude"
  printf '%s  %s\n' "$expected_claude_hash" "$scratch/claude" | sha256sum --check -
  install -m 0755 "$scratch/claude" "$install_root/claude"

  # Native Codex CLI, driven directly in-process by `flycod` via `codex-acp`
  # over `codex app-server` (no external Node/Bun ACP adapter package).
  case "$artifact" in
    flycod-linux-x86_64)
      codex_target=x86_64-unknown-linux-musl
      expected_codex_hash=$codex_sha256_x64
      ;;
    flycod-linux-aarch64)
      codex_target=aarch64-unknown-linux-musl
      expected_codex_hash=$codex_sha256_aarch64
      ;;
  esac
  download "https://github.com/openai/codex/releases/download/$codex_version/codex-$codex_target.tar.gz" "$scratch/codex.tar.gz"
  printf '%s  %s\n' "$expected_codex_hash" "$scratch/codex.tar.gz" | sha256sum --check -
  tar xzf "$scratch/codex.tar.gz" -C "$scratch"
  install -m 0755 "$scratch/codex-$codex_target" "$install_root/codex"

  # Devin, from the manifest its own installer reads: the bundle is a
  # tarball carrying bin/devin, and the manifest carries its sha256.
  case "$artifact" in
    flycod-linux-x86_64) devin_target=x86_64-unknown-linux ;;
    flycod-linux-aarch64) devin_target=aarch64-unknown-linux ;;
  esac
  download https://static.devin.ai/cli/current/manifest.json "$scratch/devin-manifest.json"
  devin_meta=$(DEVIN_MANIFEST_JSON="$scratch/devin-manifest.json" DEVIN_TARGET="$devin_target" "$runtime_home/.bun/bin/bun" -e '
const manifest = JSON.parse(require("fs").readFileSync(process.env.DEVIN_MANIFEST_JSON, "utf8"));
const platform = manifest.platforms?.[process.env.DEVIN_TARGET];
if (!platform?.url || !platform.sha256) process.exit(1);
console.log(platform.url, platform.sha256);
')
  read devin_url devin_sha256 <<EOF
$devin_meta
EOF
  download "$devin_url" "$scratch/devin.tar.gz"
  printf '%s  %s\n' "$devin_sha256" "$scratch/devin.tar.gz" | sha256sum --check -
  mkdir "$scratch/devin"
  tar xzf "$scratch/devin.tar.gz" -C "$scratch/devin" bin/devin
  install -m 0755 "$scratch/devin/bin/devin" "$install_root/devin"

  # Native Antigravity CLI (`agy`), pinned to verified release tarballs.
  case "$artifact" in
    flycod-linux-x86_64)
      agy_archive=linux-x64/cli_linux_x64.tar.gz
      expected_agy_hash=$agy_sha256_x64
      ;;
    flycod-linux-aarch64)
      agy_archive=linux-arm/cli_linux_arm64.tar.gz
      expected_agy_hash=$agy_sha256_aarch64
      ;;
  esac
  download "$agy_dist_base/$agy_build/$agy_archive" "$scratch/agy.tar.gz"
  printf '%s  %s\n' "$expected_agy_hash" "$scratch/agy.tar.gz" | sha256sum --check -
  mkdir "$scratch/agy"
  tar xzf "$scratch/agy.tar.gz" -C "$scratch/agy" antigravity
  install -m 0755 "$scratch/agy/antigravity" "$install_root/agy"

  # May — the session-local daemon `flycod` supervises over its unix socket.
  install_may
  install_may_arm_browser

  # Pi — the whole release folder under /opt/flyco/pi, its binary linked
  # onto the daemon's PATH.
  case "$artifact" in
    flycod-linux-x86_64)
      pi_arch=x64
      expected_pi_hash=$pi_sha256_x64
      ;;
    flycod-linux-aarch64)
      pi_arch=arm64
      expected_pi_hash=$pi_sha256_arm64
      ;;
  esac
  download "https://github.com/earendil-works/pi/releases/download/v$pi_version/pi-linux-$pi_arch.tar.gz" "$scratch/pi.tar.gz"
  printf '%s  %s\n' "$expected_pi_hash" "$scratch/pi.tar.gz" | sha256sum --check -
  install -d -o root -g root -m 0755 /opt/flyco
  tar xzf "$scratch/pi.tar.gz" -C /opt/flyco --no-same-owner
  chmod -R a+rX /opt/flyco/pi
  ln -sfn /opt/flyco/pi/pi "$install_root/pi"

  # Node — pi-acp's runtime only. Installed under /opt/flyco/node so the
  # `node`/`npx` aliases that resolve to bun stay resolving to bun.
  case "$artifact" in
    flycod-linux-x86_64)
      node_arch=x64
      expected_node_hash=$node_sha256_x64
      ;;
    flycod-linux-aarch64)
      node_arch=arm64
      expected_node_hash=$node_sha256_arm64
      ;;
  esac
  # The pinned sha is checked against the release's own metadata — the
  # pin must BE the line upstream published for this tarball.
  download "https://nodejs.org/dist/v$node_version/node-v$node_version-linux-$node_arch.tar.xz" "$scratch/node.tar.xz"
  download "https://nodejs.org/dist/v$node_version/SHASUMS256.txt" "$scratch/SHASUMS256.txt"
  dist_node_hash=$(awk -v archive="node-v$node_version-linux-$node_arch.tar.xz" '$2 == archive { print $1 }' "$scratch/SHASUMS256.txt")
  if [ "$dist_node_hash" != "$expected_node_hash" ]; then
    echo "pinned node sha256 does not match the v$node_version dist metadata" >&2
    exit 1
  fi
  printf '%s  %s\n' "$expected_node_hash" "$scratch/node.tar.xz" | sha256sum --check -
  # --strip-components=1 keeps the install repeatable: a second run
  # overwrites /opt/flyco/node in place rather than nesting or failing
  # a rename onto an existing tree.
  install -d -o root -g root -m 0755 /opt/flyco/node
  tar xJf "$scratch/node.tar.xz" -C /opt/flyco/node --strip-components=1 --no-same-owner

  # pi-acp — the npm tarball verified against the registry's published
  # sha512 before it is untarred, dependencies installed production-style
  # into its isolated package dir, launched through the pinned Node.
  download "https://registry.npmjs.org/pi-acp/-/pi-acp-$pi_acp_version.tgz" "$scratch/pi-acp.tgz"
  expected_pi_acp_hex=$(printf '%s' "$pi_acp_sha512_base64" | base64 -d | od -An -tx1 | tr -d ' \n')
  actual_pi_acp_hex=$(sha512sum "$scratch/pi-acp.tgz" | awk '{ print $1 }')
  if [ "$actual_pi_acp_hex" != "$expected_pi_acp_hex" ]; then
    echo "pi-acp tarball sha512 mismatch" >&2
    exit 1
  fi
  install -d -o root -g root -m 0755 /opt/flyco/pi-acp/package
  tar xzf "$scratch/pi-acp.tgz" -C /opt/flyco/pi-acp/package --strip-components=1 --no-same-owner
  # The dependency install runs the bun this script just downloaded and
  # hash-checked in scratch — never the agent-owned copy in
  # /home/flyco/.bun, which the session's own uid could have replaced.
  (cd /opt/flyco/pi-acp/package && "$scratch/bun"/*/bun install --ignore-scripts --production)
  printf '#!/bin/sh\nexec /opt/flyco/node/bin/node /opt/flyco/pi-acp/package/dist/index.js "$@"\n' >"$install_root/pi-acp"
  chmod 0755 "$install_root/pi-acp"

  # `node` and `npx` are the commands MCP server registrations name, and
  # there is no Node on this runtime: bunx runs the same packages, so the
  # aliases keep those servers working.
  ln -sf "$runtime_home/.bun/bin/bun" "$install_root/bunx"
  printf '#!/bin/sh\ncase "${1-}" in -y|--yes) shift ;; esac\nexec %s "$@"\n' "$install_root/bunx" >"$install_root/npx"
  printf '#!/bin/sh\nexec %s "$@"\n' "$runtime_home/.bun/bin/bun" >"$install_root/node"
  chmod 0755 "$install_root/npx" "$install_root/node"
}

verify_session_tools() {
  command -v fish >/dev/null
  runuser -u "$runtime_user" -- env HOME=/home/flyco /home/flyco/.bun/bin/bun --version
  runuser -u "$runtime_user" -- env HOME=/home/flyco "$install_root/claude" --version
  runuser -u "$runtime_user" -- env HOME=/home/flyco "$install_root/codex" --version
  runuser -u "$runtime_user" -- env HOME=/home/flyco "$install_root/devin" --version
  runuser -u "$runtime_user" -- env HOME=/home/flyco "$install_root/agy" --version
  runuser -u "$runtime_user" -- env HOME=/home/flyco "$install_root/pi" --version
  # May replaces the daemon it finds under HOME — even for --version —
  # so the smoke runs against a throwaway home, never the real one.
  runuser -u "$runtime_user" -- sh -c 'export HOME="$(mktemp -d)"; exec "$1" --version' -- "$install_root/may"
  # `pi-acp` is a stdio ACP adapter — `--version` would hang waiting for a
  # handshake, so the probe *is* the handshake: one `initialize` request,
  # and the run is verified by the adapter's answer.
  runuser -u "$runtime_user" -- env HOME=/home/flyco PI_ACP_PI_COMMAND="$install_root/pi" python3 - "$install_root/pi-acp" <<'PROBE'
import json
import select
import subprocess
import sys

request = {
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
        "protocolVersion": 1,
        "clientCapabilities": {},
        "clientInfo": {"name": "flycod-installer", "version": "0"},
    },
}
process = subprocess.Popen(
    [sys.argv[1]], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL
)
try:
    process.stdin.write(json.dumps(request).encode() + b"\n")
    process.stdin.flush()
    # The adapter answers on its own clock — the probe is bounded by a
    # fifteen-second window on the live stream, and the child is reaped
    # in `finally` whether it answered or not.
    ready, _, _ = select.select([process.stdout], [], [], 15)
    if not ready:
        print("pi-acp never answered the initialize probe", file=sys.stderr)
        sys.exit(1)
    answer = json.loads(process.stdout.readline())
    assert answer.get("id") == 1 and "result" in answer, answer
finally:
    process.kill()
    process.wait()
PROBE
}

verify_session_runtime() {
  "$install_root/flycod" --version
  verify_session_tools
}

install_session() {
  install_session_runtime
  # cloud-init wrote the configuration as root before this ran; keep it
  # daemon-only (`0600 root:root`) so the unprivileged agent user (`flyco`)
  # can never read `daemon_token`, `github.token`, or harness credentials.
  chown root:root /etc/flycod/config.toml
  chmod 0600 /etc/flycod/config.toml
  install_flycod
  install_unit flycod.service
  systemctl daemon-reload
  verify_session_runtime
}

# Base runtime layer of the session container image: everything a session needs
# except `flycod` itself, which the Containerfile copies into a later layer so
# daemon code changes keep this layer cached. There is no systemd and no
# config.toml yet; the entrypoint writes `0600 /etc/flycod/config.toml` at
# start as root and `flycod run` drops to `flyco` for harnesses, shells, and PTYs.
install_image_runtime() {
  install_session_runtime
  install -d -o root -g root -m 0700 /etc/flycod
  verify_session_tools
}

# ── A machine the user owns ──

install_host() {
  enrollment_token=$1

  export DEBIAN_FRONTEND=noninteractive
  apt-get update
  apt-get install --yes --no-install-recommends ca-certificates curl
  # Podman, and the two packages rootless containers need beside it:
  # `uidmap` provides newuidmap/newgidmap, `dbus-user-session` is what gives
  # the flyco user a session bus for its own systemd instance.
  if ! command -v podman >/dev/null 2>&1; then
    apt-get install --yes --no-install-recommends podman uidmap dbus-user-session
  fi

  # No login shell: this account exists to own containers, not to be logged
  # into, and the host is somebody's real machine.
  create_runtime_user /usr/sbin/nologin

  if ! grep -q "^$runtime_user:" /etc/subuid 2>/dev/null; then
    start=$(next_subid /etc/subuid)
    usermod --add-subuids "$start-$((start + subid_count - 1))" "$runtime_user"
  fi
  if ! grep -q "^$runtime_user:" /etc/subgid 2>/dev/null; then
    start=$(next_subid /etc/subgid)
    usermod --add-subgids "$start-$((start + subid_count - 1))" "$runtime_user"
  fi

  # Linger is what keeps the flyco user's systemd instance and its
  # /run/user/<uid> alive with nobody logged in, which is where rootless
  # Podman keeps its runtime state.
  loginctl enable-linger "$runtime_user"
  install -d -o "$runtime_user" -g "$runtime_group" -m 0755 "$volume_root"

  install_flycod

  # Root-only: the file `flycod host enroll` writes carries this machine's
  # host token.
  install -d -m 0700 "$host_config_dir"
  "$install_root/flycod" host enroll \
    --token "$enrollment_token" \
    --control-plane "$control_plane" \
    --volume-root "$volume_root" \
    --config "$host_config"

  install_unit flycod-host.service
  systemctl daemon-reload
  systemctl enable --now flycod-host.service

  "$install_root/flycod" --version
  runuser -u "$runtime_user" -- env HOME="$runtime_home" podman --version
  systemctl is-active flycod-host.service >/dev/null
}

# The tools a release build of May needs that apt does not carry: bun on
# `PATH` for the `ui` feature's web-ui build, verified against the same
# hashes the session runtime uses.
install_build_tools() {
  fetch_bun
  install -m 0755 "$scratch/bun"/*/bun "$install_root/bun"
}

case "${1:-}" in
  "") install_session ;;
  image-runtime)
    shift
    [ "$#" -eq 0 ] || usage
    install_image_runtime
    ;;
  build-tools)
    shift
    [ "$#" -eq 0 ] || usage
    install_build_tools
    ;;
  host)
    shift
    [ "${1:-}" = "enroll" ] || usage
    shift
    [ -n "${1:-}" ] || usage
    install_host "$1"
    ;;
  *) usage ;;
esac
