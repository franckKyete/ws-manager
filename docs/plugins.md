# 🔌 Plugins

A plugin is a separate program that extends `ws`: it can read project state, run
in the background, add commands and call other plugins. It runs in a kernel
sandbox and gets only what you grant it. Plugins need Linux with Landlock ABI v4
(kernel 6.7 or newer) and unprivileged user namespaces; without them nothing
starts.

## Trust model

Read this before installing anything.

- Plugins are meant to be **first-party code**. The sandbox limits mistakes and
  compromised plugins, but they share your kernel and your user account.
- `fs.write` over a project amounts to **running code as you**: git config,
  project setup commands and scripts written there are later run by you, or by
  the auto-save daemon, outside any sandbox. It is rated highest for that
  reason.
- `ws.process.input` types into your services' terminals, which is as good as a
  shell.
- `ws.git.write` together with a `net:port:<n>` grant uses your git credentials,
  only against remotes you approved for that plugin. The plugin never sees them.
- `ws.plugin.call:<id>` gives a plugin everything `<id>` offers through its
  methods, and through whatever `<id>` calls. The consent prompt lists what is
  installed at that moment. A plugin installed or updated later can widen what
  an earlier caller reaches without asking the caller's consent again; the
  prompt for the later one names its callers.
- Other programs running as your user can edit the grant store directly. That is
  out of scope.

## Managing plugins

| Command                                 | What it does                                   |
| :-------------------------------------- | :--------------------------------------------- |
| `ws plugin install <manifest.json>`     | Validate, ask for consent, install             |
| `ws plugin list`                        | Installed plugins, their state and commands    |
| `ws plugin status <id>`                 | Permissions, binary check, last start          |
| `ws plugin grant <id>`                  | Ask for consent again, approve new git remotes |
| `ws plugin revoke <id> <permission>...` | Take permissions back                          |
| `ws plugin disable <id>`                | Take everything back, keep it installed        |
| `ws plugin uninstall <id>`              | Remove it; asks before deleting its data       |
| `ws plugin audit [<id>] [--limit N]`    | What plugins did and were refused              |
| `ws plugin doctor`                      | Why a plugin would not start                   |

`ws plugin` always works, but is only listed in `ws --help` once a plugin is
installed. Consent is only given at a terminal.

Required permissions are accepted together or not at all, optional ones one by
one, and highest-risk ones need you to type `yes`. When a plugin is updated and
asks for no new permission, the grant carries over, even if it adds commands,
methods or `autostart`; asking for more stops it until you consent again.
`ws plugin install` shows all of these.

With `ws.git.write`, consent also asks, per repository, whether the plugin may
push to and pull from its `origin`. URLs holding a password or token are never
approved. `ws plugin status` lists what you approved; disabling, uninstalling or
revoking `ws.git.write` forgets it. Run `ws plugin grant <id>` after adding a
project or repository.

`ws plugin doctor` checks kernel support, manifests, binaries and grants. It
does not explain a plugin that starts and then fails; see the audit log.

## Writing a plugin

Start from [`examples/ws-plugin-probe`](../examples/ws-plugin-probe).

### Manifest

```json
{
  "id": "notes",
  "name": "Notes",
  "version": "0.1.0",
  "protocol": 1,
  "entry": "/opt/notes/notes",
  "entry_sha256": "<sha256sum of the entry>",
  "autostart": false,
  "commands": [{ "name": "notes", "about": "Workspace notes" }],
  "events": [],
  "rpc_methods": ["notes.search"],
  "permissions": {
    "required": ["ws.workspaces.read"],
    "optional": ["fs.write:${PROJECT_ROOTS}"]
  },
  "limits": { "address_space_mb": 2048 }
}
```

The id and command names match `^[a-z][a-z0-9-]*$`. A command may not take a
core command's name or alias.

### Permissions

| Permission            | Allows                                                | Risk    |
| :-------------------- | :---------------------------------------------------- | :------ |
| `ws.workspaces.read`  | Projects, workspaces, repos, git and lifecycle status | low     |
| `ws.workspaces.write` | Create and end workspaces, manage repos, sync env     | high    |
| `ws.git.write`        | `git.push`, `git.pull`                                | high    |
| `ws.exec.run`         | `workspace.exec`, `lifecycle.run`                     | highest |
| `ws.process.read`     | List processes and their state                        | low     |
| `ws.process.output`   | Read terminal output                                  | medium  |
| `ws.process.control`  | Start, stop, restart, attach                          | high    |
| `ws.process.input`    | Type into a service                                   | highest |
| `ws.events`           | Subscribe to events                                   | low     |
| `ws.plugin.call:<id>` | Call that plugin's declared methods                   | medium  |
| `fs.read:<path>`      | Read below a path                                     | medium  |
| `fs.write:<path>`     | Read and write below a path                           | highest |
| `net:port:<n>`        | Outbound TCP to that port, on any host                | high    |
| `exec:<path>`         | Run a binary outside the system directories           | high    |

Paths are absolute, or start with `${PROJECT_ROOTS}` for every registered
project. Changing the project also needs `fs.write` on it: the API never does
for a plugin what its sandbox would refuse.

### The sandbox

A plugin sees the system directories, everything in the folder holding its
binary (so give it a folder of its own), its data directory, a private `/tmp`,
and what `fs.*` and `exec:` grant. It has no network unless granted a port (and
no DNS even then), no environment of yours, and cannot reach the `ws` config
directory, other plugins' data, the Docker socket or your session's runtime
directory. Symlinks are not followed below anything it can write.

### Protocol

One JSON object per line over the socket inherited as **fd 3**. Register first:

```json
{ "id": 1, "method": "register", "params": { "id": "notes", "protocol": 1 } }
```

Then call methods (`core.*`, `project.*`, `workspace.*`, `repo.*`, `git.*`,
`env.*`, `lifecycle.*`, `process.*`, `plugin.*`, `log.write`,
`event.subscribe`). Parameters name a `project` (needed only with several),
`workspace`, `repo` or `service`. A failure is
`{"id": 1, "error": {"code": "...", "message": "..."}}`. Events arrive as
messages with a `method` and no `id`; `shutdown` asks you to exit.

`project.register` and `project.unregister` are reserved for the user.
`project.add` and `project.fetch` run without your credentials, so private
remotes fail. `git.pull` only fast-forwards.

### How it is started

`WS_PLUGIN_MODE` says why:

- `daemon`: `autostart` plugins, supervised by `ws daemon` with restart backoff.
- `command`: `ws <command> args...`. Arguments are passed as given, stdio is
  your terminal and the exit code is yours. The current directory's path is
  kept, but grants nothing.
- `call`: one `plugin.call`. Answer the request (it has `id`, `method`, `params`
  and `caller`) with a `result` or an `error`. Each call is a fresh instance, so
  keep state in `WS_PLUGIN_DATA_DIR`. A call times out after 30 seconds, chains
  go eight deep and may not loop.

Also set: `WS_PLUGIN_NAME`, `WS_PLUGIN_PROTOCOL`, `WS_PLUGIN_DATA_DIR`,
`WS_PLUGIN_INSTALL_DIR` and, for commands, `WS_PLUGIN_COMMAND`. In daemon mode,
standard error goes to the daemon log; a command writes to your terminal.

## Where things are

| Path                               | Content                             |
| :--------------------------------- | :---------------------------------- |
| `~/.config/ws/plugins/<id>.json`   | Manifests                           |
| `~/.config/ws/plugin-grants.json`  | What you granted                    |
| `~/.config/ws/plugin-remotes.json` | Git remotes you approved            |
| `~/.config/ws/plugins/audit.jsonl` | Audit log, rotated                  |
| `~/.local/share/ws/plugins/<id>/`  | A plugin's own data                 |
| `~/.config/ws/plugin-bin/<id>/`    | The verified copy that is run       |
| `~/.config/ws/remotes/`            | Host-only mirrors for push and pull |
| `~/.local/share/ws/sandbox/<id>/`  | Sandbox scratch space               |
