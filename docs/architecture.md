# 🏛️ Architecture & System Internals

`ws` is designed as a high-performance, 100% native Rust system that combines
the safety of Git worktrees with an enterprise-grade process supervision daemon
and headless terminal screen emulator.

---

## 🏗️ System Architecture Diagram

```mermaid
graph TD
    User["👤 Developer (CLI / Subshell)"]
    CLI["🦀 ws CLI (Rust)"]
    Config["📄 ws-project.yml / workspace.yml"]

    subgraph "Git Storage Layer"
        BareStore["📦 Bare Store (bares/*.git)"]
        Worktrees["🌲 Workspaces (@develop, @feat-auth)"]
    end

    subgraph "Runtime Supervision Layer"
        Daemon["⚡ Background Daemon (ws-daemon)"]
        UnixSock["🔌 Unix Domain Socket (.ws/session.sock)"]
        PTY["📟 Master PTYs (Child Processes)"]
        RingBuffer["📜 Rust Lossless Ring Buffer (10,000 Lines)"]
        VT100["🖥️ Rust VT100 / ANSI Screen Parser"]
    end

    subgraph "Presentation Layer"
        TUI["🎨 Native Rust TUI (crossterm / ratatui)"]
        Tmux["📑 Tmux Vertical Panes"]
        Zellij["🔲 Zellij Split Grid"]
        Stream["🌊 Raw Stream / Native Terminal"]
    end

    User --> CLI
    CLI --> Config
    CLI --> BareStore
    BareStore --> Worktrees

    CLI -->|Spawn / Attach| Daemon
    Daemon --> UnixSock
    Daemon --> PTY
    PTY --> RingBuffer
    RingBuffer --> VT100

    Daemon -->|Zero-Downtime IPC| TUI
    Daemon -->|Direct Mode| Tmux
    Daemon -->|Direct Mode| Zellij
    Daemon -->|Stream Mode| Stream
```

---

## 1. Git Storage Model: Bare Store & Worktrees

Traditional multi-repository management either duplicates clones (`git clone`)
or relies on Git submodules. Both approaches suffer from substantial downsides:

- **Duplicate Clones**: Wastes gigabytes of disk space and requires re-cloning
  for every branch or feature test.
- **Git Submodules**: Notoriously fragile, hard to branch simultaneously, and
  painful during merge conflicts.

### The `ws` Worktree Model

1. **Single Bare Clone (`bares/<repo>.git`)**:
   - Each repository is cloned once with `--bare`.
   - The bare repository holds the complete Git object database and commit
     graph.
2. **Instant Worktree Creation (`workspaces/<name>/<checkout>`)**:
   - Creating a workspace executes `git worktree add -b <branch> <path>`.
   - Worktree checkouts take **under 100 milliseconds** and consume zero
     duplicate object storage.
   - Worktrees can be deleted and recreated freely without risking committed
     history in the bare store.

---

## 2. Background Supervision Daemon & Unix Socket IPC

When services are started with `ws start`, `ws` spawns a detached background
supervisor daemon.

### Key Characteristics:

- **Dedicated Unix Domain Socket**: Bound to `.ws/session.sock` inside the
  workspace directory.
- **JSON-RPC Protocol**: Enables instantaneous status queries (`ws info`), log
  tailing (`ws logs`), service restarts (`ws restart`), and presentation
  switching (`ws attach`).
- **Master PTY Allocation**: Each child process is spawned inside a real
  pseudo-terminal (`openpty`), preserving ANSI colors, cursor positioning, and
  interactive inputs.

### Supported IPC Requests:

```json
// Example: Query workspace state
{"type": "GetState"}

// Example: Restart a service
{"type": "RestartService", "service": "server"}

// Example: Switch presentation engine
{"type": "SwitchEngine", "engine": "tui"}
```

---

## 3. High-Performance Rust Native Engine (`_native` & `vt100`)

The core terminal emulation and buffer engine is written in Rust for
sub-millisecond rendering and minimal memory overhead.

### Components:

- **`crates/vt100`**: Custom headless VT100 and ANSI escape sequence parser.
  Maintains virtual screen dimensions, cursor coordinates, and text styling
  attributes in memory.
- **`crates/ws-tui`**: Interactive terminal user interface built with `ratatui`
  and `crossterm`.
- **Lossless Line Ring Buffer (10,000 Lines)**:
  - Maintains 10,000 lines of scrollback per service.
  - Correctly preserves interactive carriage returns (`\r`) from progress bars
    and spinners (such as `npm install` and `docker build`) without exploding
    buffer length.
  - Preserves complex terminal layouts (e.g. Expo QR codes and ASCII banners).

---

## 4. Zero-Downtime Presentation Engine Switching

A unique feature of `ws` is the ability to decouple process execution from the
presentation frontend.

### How it Works:

1. Child processes remain alive inside their Master PTYs under the daemon.
2. When switching from **Tmux** to **Rust TUI** (or **Zellij**):
   - `ws attach @<workspace> --switch` sends a `SwitchEngine` request to the
     daemon.
   - The daemon updates its presentation state.
   - The new presentation interface connects to the live ring buffer and renders
     the current screen state instantly.
3. **No service restarts, no port re-bindings, and no lost output.**

---

## 5. Atomic Rollback Engine

When creating a multi-repository workspace (`ws create @feat %repo1 %repo2`), a
network failure or branch conflict on `%repo2` could leave `%repo1`
half-initialized.

`ws` includes an **Atomic Rollback Stack**:

- Every filesystem directory creation, branch creation, and worktree checkout
  registers a compensating undo action.
- If any step fails, the rollback engine executes the compensation stack in
  reverse order:
  1. Removes partial worktrees (`git worktree remove --force`).
  2. Deletes newly created Git branches (`git branch -D`).
  3. Deletes partial workspace folders.
- The project is guaranteed to return to a clean, pristine state with clear
  error diagnostics.

---

## 6. Workspace-Scoped Service Discovery & Dynamic Port Auto-Healing

When managing microservices across concurrent workspaces, `ws` enforces strict
network isolation and collision auto-healing:

```mermaid
graph TD
    subgraph "Workspace @develop (Slot 0)"
        DevServer["%server (Port 8080)"]
        DevMobile["%mobile (Port 8081)"]
        DevMobile -.->|"Connects to local server"| DevServer
    end

    subgraph "Workspace @feat-auth (Slot 1)"
        AuthServer["%server (Port 8090)"]
        AuthMobile["%mobile (Port 8091)"]
        AuthMobile -.->|"Connects to isolated slot 1 server"| AuthServer
    end
```

### Key Subsystems:

1. **Multi-Network Host Resolver (`ws/network.py`)**:
   - Probes the system routing table to discover the host's LAN Wi-Fi IP address
     (e.g. `192.168.1.45`) without contacting external networks.
   - Resolves `${SERVICE_URL_LAN:<repo>}` and
     `${SERVICE_URL_LAN:<repo>:<subport>}` for mobile testing on physical
     devices.
2. **Multi-Port Allocation & Pre-Flight Real-Time Socket Probing**:
   - For every service, `ws` inspects all declared base ports (`port` or
     `ports: {http: 8080, ws: 8081}`) and computes deterministic workspace slot
     offsets (`base_port + slot * 10`).
   - On `ws start` and `ws setup`, `ws` tests socket binding (`0.0.0.0:<port>`)
     in real-time across all service ports.
   - If an external process seized a port assigned during setup, `ws`
     automatically allocates the next available free port without colliding with
     other services in the workspace.
3. **Just-In-Time (JIT) `.env` Re-Synchronization**:
   - If any port shifts during launch, `ws` automatically re-synchronizes
     worktree `.env` files and updates `.ws/services.json` and
     `.ws/services.env` before starting processes.

---

## 4. Activity Tracking & Time Accounting

`ws` includes an optional local activity tracking subsystem (integrated into the
daemon/collector loop) that:

- watches registered workspaces and records file/git/heartbeat/terminal-command
  events (command name, cwd, duration, exit code only; no arguments or file
  contents),
- derives active-time sessions and hourly UTC buckets (idle
  gap/cap/tail/heartbeat window) in a global SQLite WAL database
  (`~/.local/share/ws/activity.db`),
- can incrementally sync **aggregates only**
  (time/counts/project/repo/workspace/ device) to `wshub` for per-user reporting
  in `wshub-web`.

Raw events are retained locally according to configuration; synced payloads
never include paths, command names, command arguments, or contents. The UI
surfaces consume the same SQLite/WAL data through `ws-core`:
`ws activity status --waybar` for the Waybar module,
`ws activity snapshot --range today|week|month --json` for the Quickshell hover
panel (`~/.config/quickshell/ws-activity/`, overlay anchored to the fixed Waybar
`custom/ws` slot), and `ws activity dashboard` for the optional GTK4/libadwaita
`ws-dashboard` crate.

Presence tracking (`ext-idle-notify-v1` + logind) records
active/idle/away/locked/asleep intervals in `presence_buckets`. Focus
attribution resolves the active Hyprland window through tmux pane cwd/session,
browser domain (Firefox sessionstore/history/title, local-only), `/proc`
cwd/process tree, and class/title/domain rules. It records `focus_intervals`/
`focus_buckets` with work/leisure/neutral categories. Precedence is manual
override > project mapping > explicit work rule > explicit leisure rule >
default neutral; unmapped windows default to neutral.

Work metrics are kept separate: **Event work** is the headline metric: the
deduped union of credited event-session spans (file/git/command/heartbeats, tail
credit, and presence-confirmed extensions). Overlapping sessions across projects
are counted once, so event work cannot exceed elapsed wall clock; it is not
capped by presence. **Raw session sum** is diagnostic: the pre-dedupe
per-session total. **Active work** is input-active time while focused on a work
context. **Focus work** is present (active+idle) time while focused on a work
context. Never add event seconds to presence seconds. When `extend_sessions` is
enabled, open event sessions can be extended only while presence is active/idle
and focus category is `work` on the same project/repo, or on an unmapped focus
with the same work-capable app (terminal/editor/office). Use
`ws activity presence explain` to debug classification;
`ws activity recompute --range today` rebuilds today's buckets/spans from raw
events. Hub sync for presence/work is still pending. See `ws activity --help`
and [Configuration](configuration.md#activity-tracking-configwsactivityyml).

---

## Plugin host

```mermaid
graph LR
    Daemon["ws daemon"] -->|fd 3, one JSON object per line| P["Sandboxed plugin"]
    CLI["ws <plugin-command>"] -->|same launcher and sandbox| P
    Daemon --> Core["Core API"]
    Core -->|mutations run as ws inside the caller's sandbox| P
    Core -->|approved remotes only| Mirror["Host-only git mirror"]
```

- `ws-plugin-api`: manifest, permissions, protocol.
- `ws-plugin-host`: consent and grants, sandbox (Landlock, seccomp, namespaces),
  supervisor, core API, events.

The trust model and the protocol are in [Plugins](plugins.md).
