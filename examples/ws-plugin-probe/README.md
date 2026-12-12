# ws-plugin-probe

The dummy plugin. It moves no `ws` feature; it exists to prove the plugin host
and to be copied when writing a real plugin.

## Install

```sh
cargo build -p ws-plugin-probe
sha256sum target/debug/ws-plugin-probe
```

Save this as `probe.json`, then run `ws plugin install probe.json`:

```json
{
  "id": "probe",
  "name": "Probe",
  "version": "0.1.0",
  "protocol": 1,
  "entry": "/absolute/path/to/target/debug/ws-plugin-probe",
  "entry_sha256": "<output of sha256sum>",
  "autostart": true,
  "events": ["workspace.created", "workspace.ended"],
  "permissions": { "required": ["ws.workspaces.read", "ws.events"] }
}
```

The running daemon picks it up. See [Plugins](../../docs/plugins.md).
