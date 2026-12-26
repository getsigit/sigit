#!/usr/bin/env bash
# shellcheck disable=SC2153 # NAME, VERSION and the other capitals come from /etc/os-release.
# Records what an image holds, while it is being built. Writes two files beside the Actions runner:
#
#   software.md   the list of included software, which the release workflow publishes
#   .setup_info   what the Actions runner prints in every job's "Set up job" step
#
# Usage: software-report.sh <image name>
# Reads IMAGE_VERSION and SOURCE_SHA. IMAGE_VERSION=dev, the default, is an unpublished build,
# which links nowhere. A tool that should be there and isn't fails the build.
set -euo pipefail

image="${1:?usage: software-report.sh <image name>}"
version="${IMAGE_VERSION:-dev}"
source_sha="${SOURCE_SHA:-}"
repo=https://github.com/getsigit/sigit
tag="sigit-cicd-runner-${version}"
runner_dir=/opt/actions-runner
# Written by the Dockerfile before its first apt-get, and by the tauri-driver and xcrs stages.
meta=/usr/local/share/sigit-cicd-runner

fail() {
    echo "software-report: $*" >&2
    exit 1
}

# item <label> <command...>: one list entry, with the first dotted version the command prints. A
# bare number such as the 64 in "64-bit" is not one.
item() {
    local label=$1 out
    shift
    out=$("$@" 2>&1) || fail "$label: '$*' failed: $out"
    [[ $out =~ [0-9]+(\.[0-9]+)+ ]] || fail "$label: no version in: $out"
    echo "- $label ${BASH_REMATCH[0]}"
}

package_version() {
    dpkg-query -W -f '${Version}' "$1"
}

# The version cargo recorded when it installed a binary in an earlier stage.
crate_version() {
    grep -m1 -oE "^\"$1 [^ ]+" "$meta/$1.crates.toml" | cut -d' ' -f2
}

# shellcheck source=/dev/null
. /etc/os-release
os_version=${VERSION%% (*}
os_version=${os_version% LTS}

report() {
    echo "# ${image}"
    echo
    echo "- OS: ${PRETTY_NAME}"
    echo "- Image version: ${version}"
    if [[ $version != dev ]]; then
        echo "- Source commit: [${source_sha:0:9}](${repo}/commit/${source_sha})"
    fi
    echo
    echo "## Installed software"
    echo
    echo "### Language and runtime"
    echo
    item Bash bash --version
    item Node.js node --version
    item Python python3 --version
    item Perl perl --version
    item GCC gcc -dumpfullversion
    item G++ g++ -dumpfullversion
    if [[ $image == sigit-cicd-runner ]]; then
        item Clang clang --version
    fi
    echo
    echo "### Package management"
    echo
    item npm npm --version
    item pnpm pnpm --version
    echo
    echo "### Tools"
    echo
    # The listener refuses to start as root without this.
    item "Actions runner" env RUNNER_ALLOW_RUNASROOT=1 "$runner_dir/bin/Runner.Listener" --version
    # Asking leaves a log behind, owned by root, where the job's user has to write.
    rm -rf "$runner_dir/_diag"
    item Git git --version
    item "GitHub CLI" gh --version
    item curl curl --version
    item jq jq --version
    item Make make --version
    item pkg-config pkg-config --version
    item OpenSSL openssl version
    item OpenSSH ssh -V
    item systemd package_version systemd
    item unzip unzip -v
    item xz xz --version
    item zstd zstd --version

    if [[ $image == sigit-cicd-runner ]]; then
        echo
        echo "### Databases"
        echo
        item PostgreSQL /usr/lib/postgresql/16/bin/postgres --version
        echo
        echo "PostgreSQL server binaries are in \`/usr/lib/postgresql/16/bin\`. No server runs."
        echo
        echo "### Libraries"
        echo
        item libyaml pkg-config --modversion yaml-0.1
        item WebKitGTK pkg-config --modversion webkit2gtk-4.1
        item librsvg pkg-config --modversion librsvg-2.0
        item patchelf patchelf --version
    fi

    if [[ $image == sigit-cicd-runner-qa ]]; then
        echo
        echo "### Browsers and desktop testing"
        echo
        : "${PLAYWRIGHT_VERSION:?}"
        echo "- Playwright ${PLAYWRIGHT_VERSION}"
        local browser builds=0
        for browser in /ms-playwright/{chromium,webkit}*; do
            [[ -d $browser ]] || fail "no Playwright browser at $browser"
            echo "- Playwright browser build \`${browser##*/}\`"
            builds=$((builds + 1))
        done
        ((builds >= 2)) || fail "expected chromium and webkit"
        item WebKitWebDriver package_version webkit2gtk-driver
        item Xvfb package_version xvfb
        item FFmpeg ffmpeg -version
        item bubblewrap bwrap --version
        item tauri-driver crate_version tauri-driver
        item xcrs crate_version xcrs
    fi

    echo
    echo "## Installed apt packages"
    echo
    echo "Packages installed on top of the \`${ID}:${VERSION_ID}\` base image."
    echo
    echo "| Name | Version |"
    echo "| ---- | ------- |"
    local name
    comm -13 "$meta/base-packages.txt" <(apt-mark showmanual | sort) | while read -r name; do
        echo "| ${name} | $(package_version "$name") |"
    done
}

report >"$runner_dir/software.md"

links=""
if [[ $version != dev ]]; then
    [[ $source_sha =~ ^[0-9a-f]{40}$ ]] || fail "SOURCE_SHA must be a commit SHA, got '$source_sha'"
    links="Included Software: ${repo}/blob/${tag}/${image}.md
Image Changes: ${repo}/commits/${tag}"
fi

# python3 writes the JSON, so nothing here has to be escaped by hand.
OS_DETAIL="${NAME}
${os_version}
$([[ $VERSION == *LTS* ]] && echo LTS)" \
    IMAGE_DETAIL="Image: ${image}
Version: ${version}
${links}" \
    python3 - "$runner_dir/.setup_info" <<'EOF'
import json, os, sys

groups = [("Operating System", "OS_DETAIL"), ("Runner Image", "IMAGE_DETAIL")]
with open(sys.argv[1], "w") as out:
    json.dump([{"group": g, "detail": os.environ[v].rstrip("\n")} for g, v in groups], out, indent=2)
EOF

chmod 0644 "$runner_dir/software.md" "$runner_dir/.setup_info"
