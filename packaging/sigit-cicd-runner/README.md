# sigit-cicd-runner

Guest image for GitHub Actions jobs that run in a microVM. See the Dockerfile header for the
two targets.

## What the image holds

- The Actions runner at `/opt/actions-runner`, pinned by version and sha256. Bump
  `RUNNER_VERSION` and `RUNNER_SHA256` together; the digest is in the release notes.
  Node is pinned the same way (`NODE_VERSION` with `NODE_SHA256` from `SHASUMS256.txt`),
  and pnpm to an exact version.
- git, node, pnpm, jq, gh, python3 and a C toolchain.
- In `sigit-cicd-runner` only: PostgreSQL 16 server binaries, libyaml headers and clang, for jobs
  that build and test Ruby or Rust services, and the libraries a Tauri app links. No server runs;
  a job starts its own cluster.
- `sigit-cicd-runner` runs as `runner` (uid 1001), which has no `sudo`. A job cannot install system
  packages, so add what it needs to the image.
- systemd as init. The microVM boots it, and the guest agent that talks to the host is installed
  as a unit when the root filesystem is baked.

It holds no credentials. The runner starts with `run.sh --jitconfig`, using a one-job
configuration that arrives with the job, takes that job and exits.

## Included software

The exact versions in the latest published images:

- [sigit-cicd-runner](https://github.com/getsigit/sigit/blob/sigit-cicd-runner-software/sigit-cicd-runner.md)
- [sigit-cicd-runner-qa](https://github.com/getsigit/sigit/blob/sigit-cicd-runner-software/sigit-cicd-runner-qa.md)

`software-report.sh` writes each list from inside the image while it builds, because the apt
packages are not pinned. It also writes `/opt/actions-runner/.setup_info`, which the Actions
runner prints in a job's "Set up job" step, with links to the list for that image and to what
changed since the one before. When you add a tool to the Dockerfile, add its line to the script:
apt packages appear in the list's package table by themselves, but their headline entries and
anything installed another way do not.

## Published images

`.github/workflows/release-sigit-cicd-runner-image.yml` builds both targets for `linux/amd64` and
publishes them when a push to `development` changes this directory:

- `ghcr.io/getsigit/sigit-cicd-runner`
- `ghcr.io/getsigit/sigit-cicd-runner-qa`

Each is tagged `latest`, with the commit it was built from, and with its version
(`YYYYMMDD.<run>.<attempt>`). After both are pushed, the workflow commits their software lists to
the `sigit-cicd-runner-software` branch and tags that commit `sigit-cicd-runner-<version>`.

## Making a root filesystem

From a published image, on a host with `crane` and no container runtime:

```sh
mkdir rootfs
crane export --platform linux/amd64 ghcr.io/getsigit/sigit-cicd-runner:latest - \
  | sudo tar -xpf - -C rootfs
truncate -s 8G sigit-cicd-runner.ext4
sudo mkfs.ext4 -F -d rootfs sigit-cicd-runner.ext4
```

From a local build:

```sh
docker build --target sigit-cicd-runner -t sigit-cicd-runner packaging/sigit-cicd-runner
cid=$(docker create sigit-cicd-runner /bin/true)
docker export "$cid" | (mkdir rootfs && tar -x -C rootfs)
docker rm "$cid"
truncate -s 8G sigit-cicd-runner.ext4
mkfs.ext4 -F -d rootfs sigit-cicd-runner.ext4
```

The host-side tooling then installs the guest agent into the image and snapshots it. That step
lives with the runner, not here.

## Egress

Inside the microVM the runner reaches the network only through the host's allowlisting proxy,
through `HTTPS_PROXY`. A workflow that needs a host beyond the allowlist fails at connect time.
