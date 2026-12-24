# Remote SSH Workers

`ws` can offload heavy builds, test suites, lifecycle stages, interactive shells, and long-running dev services to remote worker machines (LAN workstations or cloud VMs) over SSH while keeping your local machine responsive.

---

## How It Works

- **Managed `ws` workers**: Each worker has `ws` installed and hosts mirrored projects under its configured `remote_root` (default `~/ws-workers/<project>/`), with its own `bares/` store and `workspaces/<name>/` worktrees.
- **Native Rust SSH (`russh`)**: Zero dependency on external `ssh` or `rsync` binaries. Honors `~/.ssh/config` (`Host`, `HostName`, `User`, `Port`, `IdentityFile`, `ProxyJump`), `ssh-agent`, private key files (with passphrase prompt), and `~/.ssh/known_hosts` TOFU verification.
- **Local-push bootstrap**: `bares/`, `ws-project.yml` (with `private:` variables stripped), and `files/` are pushed directly from your machine over SSH—workers do not need GitHub SSH keys or `wshub` credentials.
- **`mise` + OS system package execution (auto-mirrored)**: Remote commands (`ws exec`, `ws shell`, `ws lifecycle`, `ws setup`, `ws launch`) run natively on the worker host through `mise` using ephemeral configs under `.ws/mise/` (never polluting your repositories). `ws` automatically detects language runtimes (`rust`, `php`, `composer`, `bun`, `node`, `go`, `python`, `java`), hidden C-library dependencies (e.g. `libsqlite3-sys` → `libsqlite3-dev`, `openssl-sys` → `libssl-dev`), PHP extensions, and CLI tools referenced in `ws-project.yml` or `scripts/` (e.g. `psql` → `postgresql-client`). Docker/Podman is used strictly for **backing services** (`postgres`, `redis`, `minio`, `mysql`, `mailpit`).
- **Fast delta sync**: Local `ws` spawns `ws _worker-agent` over SSH, exchanges `blake3` manifests, and streams only changed/deleted files compressed with `zstd` (4 MiB chunked streaming for large files, with live transfer progress). `.gitignore` is respected so worker-native build caches (`target/`, `node_modules/`, `.next/`) are preserved across runs.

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

### Project Toolchain Overrides (`ws-project.yml`)

By default, `ws` auto-detects each repo's runtimes, PHP extensions, and hidden OS system dependencies (from manifests, lockfiles, `scripts/`, and local version probes) and provisions them via `mise` under `.ws/mise/`. To pin versions or declare additional packages, add a `toolchain:` block at the project root or under any repository:

```yaml
toolchain:
  tools:
    php: "8.5"
    node: "22"
  system_packages:
    - postgresql-client
    - libsqlite3-dev
  php_extensions:
    - pdo_pgsql
    - redis
  env:
    RUST_BACKTRACE: "1"
  scope: repo # or "workspace"
```

System packages use canonical logical names mapped automatically to `apt`, `dnf`, `pacman`, or `apk` on the worker. If the worker was enabled with `ws worker enable --allow-sys-packages`, missing OS packages are installed automatically via `sudo -n`; otherwise `ws` prints the exact copy-pasteable install command.

### Backing Services & Local/Worker Env Resolution (`services:` & `worker_env:`)

Manage worker-wide shared backing services (like a remote Pantry) from either the worker or your client:

```bash
ws worker service add postgres --version 16 -w desk-runner
ws worker service add redis -w desk-runner
ws worker service list -w desk-runner
ws worker service restart mailpit       # recreate container after catalog/config edits
ws worker service catalog               # view merged builtin + user Docker service catalog
ws worker service catalog --init        # export builtin catalog to ~/.config/ws/services.yml
```

Built-in Docker service definitions (`postgres`, `redis`, `minio`, `mysql`, `mongo`, `mailpit`) live in a declarative YAML catalog and can be overridden—or extended with new services—in `~/.config/ws/services.yml` (or `.ws/services.yml`) without rebuilding `ws`. Any service supports standard Docker fields (`image`, `port`, `ports`, `env`, `command`, `volumes`, `data_mount`, `data_dir_mode`, `healthcheck`, `url_template`, `init_db_cmd`, `extra_args`).

Or declare project/workspace-scoped services in `ws-project.yml` (most-specific scope wins: `workspace` > `project` > `worker`):

```yaml
services:
  postgres:
    preset: postgres
    version: "16"
    scope: workspace          # isolated per workspace, auto-cleaned on ws end
    databases:
      - "app_${WORKSPACE_NAME}"
    local:
      host: 127.0.0.1
      port: 5432
  redis:
    scope: worker             # binds to worker-wide redis

env:
  DATABASE_URL: "postgresql://postgres:postgres@${INFRA_HOST:postgres}:${INFRA_PORT:postgres}/app_${WORKSPACE_NAME}"
  REDIS_URL: "${INFRA_URL:redis}"

worker_env:
  TEST_CONCURRENCY: "16"      # applied only on workers, never locally
```

- **Locally**: `services:` never spawns containers; `${INFRA_HOST/PORT/URL:<svc>}` resolves to `local:` overrides or preset defaults (`127.0.0.1:5432`, `127.0.0.1:6379`).
- **On workers**: Required services auto-start with readiness checks (`pg_isready`, `redis-cli ping`, TCP), idempotent `databases:` creation, `.ws/infra.json` persistence, automatic remote `+configure` `.env` refresh, and `WS_INFRA_<NAME>_HOST|PORT|URL` injection into containers.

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
| `ws worker enable [--remote-root <dir>] [--ssh-port <port>] [--runtime <docker\|podman>] [--allow-sys-packages]` | Opt this machine in as a worker (verifies `sshd`, verifies/installs `mise`, detects OS package manager, and optionally detects Docker/Podman for backing services; writes `~/.config/ws/worker-host.yml`). |
| `ws worker disable` | Revoke worker opt-in on this machine so remote clients are immediately rejected. |
| `ws worker add <name> <host> [--user] [--port] [--identity] [--remote-root] [--default] [--yes] [--no-warm]` | Verify SSH + opt-in + `mise`, interactively pick open projects to warm toolchains with a full pre-execution summary, and register in `~/.config/ws/workers.yml`. |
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
