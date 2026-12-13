# Remote SSH Workers

`ws` can offload heavy builds, test suites, lifecycle stages, interactive shells, and long-running dev services to remote worker machines (LAN workstations or cloud VMs) over SSH while keeping your local machine responsive.

---

## How It Works

- **Managed `ws` workers**: Each worker has `ws` installed and hosts mirrored projects under its configured `remote_root` (default `~/ws-workers/<project>/`), with its own `bares/` store and `workspaces/<name>/` worktrees.
- **Native Rust SSH (`russh`)**: Zero dependency on external `ssh` or `rsync` binaries. Honors `~/.ssh/config` (`Host`, `HostName`, `User`, `Port`, `IdentityFile`, `ProxyJump`), `ssh-agent`, private key files (with passphrase prompt), and `~/.ssh/known_hosts` TOFU verification.
- **Local-push bootstrap**: `bares/`, `ws-project.yml` (with `private:` variables stripped), and `files/` are pushed directly from your machine over SSH—workers do not need GitHub SSH keys or `wshub` credentials.
- **Fast delta sync**: Local `ws` spawns `ws _worker-agent` over SSH, exchanges `blake3` manifests, and streams only changed/deleted files compressed with `zstd`. `.gitignore` is respected so worker-native build caches (`target/`, `node_modules/`, `.next/`) are preserved across runs.

---

## Quick Start

```bash
# 1. On the WORKER machine: opt in as a worker (verifies sshd is running & listening)
ws worker enable

# 2. On your LOCAL machine: register the worker (connects over SSH & verifies opt-in before saving)
ws worker add buildbox buildbox.local --default

# 3. Check connectivity, remote ws version, CPU, RAM, and disk
ws worker status

# 4. Run heavy tests or builds on the worker (auto-bootstraps & syncs on first use)
ws exec -w buildbox %manager -- cargo test
# Or using the default worker:
ws exec --remote %manager -- cargo test

# 5. Pull build artifacts back after a remote build
ws exec --remote %manager --pull target/release/ws -- cargo build --release

# 6. Start long-running services on the worker with automatic localhost port forwarding
ws start @feat -w buildbox -d
ws info @feat -w buildbox
ws stop @feat -w buildbox
```

---

## Configuration

### Global Worker Definitions (`~/.config/ws/workers.yml`)

```yaml
default_worker: buildbox
workers:
  buildbox:
    host: buildbox            # hostname, IP, or ~/.ssh/config Host alias
    user: kyete               # optional override over ~/.ssh/config
    port: 22                  # optional override
    identity_file: ~/.ssh/id_ed25519
    remote_root: ~/ws-workers
    ws_bin: ws
    env:                      # optional per-worker env overrides merged into ws-project.yml
      CARGO_BUILD_JOBS: "16"
    sync:
      exclude:
        - "*.log"
      include: []             # force-include paths even if gitignored
```

### Local Project Overrides (`.ws/workers.yml`)

Never published to `wshub`. Use it to override the default worker or add project-specific sync globs:

```yaml
default_worker: cloud-gpu
project_name: my-project
sync:
  exclude:
    - "tmp/**"
  include:
    - ".env.test"
```

---

## CLI Reference

### Management (`ws worker ...`)

| Command | Description |
| :--- | :--- |
| `ws worker enable [--remote-root <dir>] [--ssh-port <port>]` | Opt this machine in as a worker (verifies `sshd` is running and listening, writes `~/.config/ws/worker-host.yml`). |
| `ws worker disable` | Revoke worker opt-in on this machine so remote clients are immediately rejected. |
| `ws worker add <name> <host> [--user] [--port] [--identity] [--remote-root] [--default]` | Connect over SSH, verify worker opt-in, and register in `~/.config/ws/workers.yml` only on success. |
| `ws worker list` (`ls`) | List configured workers. |
| `ws worker remove <name>` (`rm`) | Remove a configured worker. |
| `ws worker status [name]` | Check SSH connectivity, remote `ws` version, CPU/load, RAM, and disk. |
| `ws worker bootstrap [name]` | Push `bares/`, sanitized `ws-project.yml`, and `files/` to the worker. |
| `ws worker sync [@ws] [%repos...] [-w <name> \| --remote] [--git]` | Sync working-tree deltas (pass `--git` to also refresh bare refs). |
| `ws worker pull [@ws] [%repo] [-w <name> \| --remote] <paths...>` | Pull files or directories back from the worker. |
| `ws worker watch [@ws] [-w <name> \| --remote] [-d] [--stop]` | Watch local edits and stream deltas to the worker in realtime. |
| `ws worker clean [@ws] [-w <name> \| --remote]` | Stop tunnels/watchers and remove the mirrored workspace on the worker. |

### Remote Execution Flags (`-w <name>` / `--remote`)

Local execution remains the default unless `-w <name>` or `--remote` is passed:

- `ws exec [@ws] [%repos...] -w <name> [--no-sync] [--pull <path>...] -- <cmd...>`
- `ws setup [@ws] [%repos... | --all] -w <name> [--no-sync]`
- `ws lifecycle [@ws] [%repos...] run|status [+stages...] -w <name> [--no-sync]`
- `ws shell [@ws] [%repo] -w <name> [--no-sync]`
- `ws start [@ws] [%repos... | --all] -w <name> [-d] [--no-sync]` (forwards all ports from remote `.ws/services.json` to `127.0.0.1`)
- `ws attach` / `ws logs` / `ws restart` / `ws info` / `ws stop` with `-w <name>` or `--remote`

When you run `ws end @<ws>`, `ws` stops any local worker tunnels/watchers and performs best-effort cleanup of the mirrored workspace on every worker that hosted it.
