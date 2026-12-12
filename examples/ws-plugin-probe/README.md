# ws-plugin-probe

The dummy plugin. It moves no `ws` feature; it exists to prove the plugin host
and to be copied when writing a real plugin.

## Install by hand

```sh
cargo build -p ws-plugin-probe
sha256sum target/debug/ws-plugin-probe
```

Write `~/.config/ws/plugins/probe.json`:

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

The daemon starts it only once its permissions have been granted.
