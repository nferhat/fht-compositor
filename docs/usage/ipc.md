# IPC

`fht-compositor` features a inter-process communication system allowing you fetch data from the
compositor and modify the live compositor state.


You can communicate with this IPC with one of:
1. `fht-compositor ipc` subcommand in the CLI, `fht-compositor ipc --help` for more information

> [!NOTE]
> Version mismatches between the compositor and the CLI may cause errors parsing, so when updating
> make sure to restart your session to make sure both the CLI and compositor are up-to-date.
>
> `fht-compositor ipc version` prints both versions, you can use it to check for mismatches.
>
> ```sh
> $ fht-compositor ipc version
> # Here, both the versions are matching, no need to restart
> Compositor: 25.03.1 (a17380aa)
> CLI: 25.03.1 (a17380aa)
> ````

2. Programmatic access to the IPC, through its Unix socket, useful for scripting or integrating
  with other parts of your system:
    * If you are using Rust, use the `fht-compositor-ipc` library directly, as it has all the
    IPC types pre-defined with `(De)Serialize`.
    * You can do shell scripting using `socat`, though you'll have to figure out what to write
    inside the socket yourself.

> [!TIP]
> To see how the requests/responses are formatted, you can setup and temporary socket and link it
> with the real one using `socat`.
>
> ```sh
> socat -v UNIX-LISTEN:~/temp.sock,fork UNIX-CONNECT:${FHTC_SOCKET_PATH}
> # Then, in another terminal, you can connect to ~/temp.sock
> FHTC_SOCKET_PATH=~/temp.sock fht-compositor ipc version
> ```
>
> You can also use `fht-compositor ipc --json` to see JSON-formatted responses if you only care about
> that.

## State updates

Sometimes you want to have continuous updates from the IPC, for example, to display it inside some
sort of bar, or do some processing in some script. `fht-compositor` IPC socket can be subscribed to,
which will yield out events (state updates)

> [!TIP]
> You can get an idea of the available events using, however, reading<br>
> [`fht-compositor-ipc/src/lib.rs`](https://github.com/nferhat/fht-compositor/tree/main/fht-compositor-ipc/src/lib.rs)
> is always recommended for documentation about the passed in types
>
> ```sh
> fht-compositor ipc subscribe
> ```

### Events

Events are sent as newline-delimited JSON objects with two fields:

- `event`: the name of the event.
- `data`: the payload sent with the event. Its shape depends on the event (see the event list below).

```json
{"event":"focused-window-changed","data":{"id":3}}
```

When a client sends `subscribe`, the compositor immediately sends its current state using the
`windows`, `focused-window-changed`, `workspaces`, `active-workspace-changed`, `space` and
`layer-shells` events, in that order. Afterwards, updates are pushed as they happen. Note that
`windows` and `workspaces` are full snapshots and are only sent as part of the initial state;
subsequent changes are sent using `window-changed`, `window-closed`, `workspace-changed` and
`workspace-removed`.

#### Event list

| Event | Description | Data |
| ----- | ----------- | ---- |
| `windows` | Full list of mapped windows. Replaces any previously known windows. Only sent on subscription. | Map of window ID to [`Window`](#window) object |
| `focused-window-changed` | The focused window changed. | `{ "id": integer or null }` — ID of the newly focused window, or `null` if no window is focused |
| `window-changed` | A window was opened or one of its properties changed. Overrides the window with the same ID. | [`Window`](#window) object |
| `window-closed` | A window was closed. | `{ "id": integer }` — ID of the closed window |
| `workspaces` | Full list of workspaces across all outputs. Replaces any previously known workspaces. Only sent on subscription. | Map of workspace ID to [`Workspace`](#workspace) object |
| `active-workspace-changed` | The active workspace changed. | `{ "id": integer }` — ID of the active workspace |
| `workspace-changed` | A workspace was created or one of its properties changed. Overrides the workspace with the same ID. | [`Workspace`](#workspace) object |
| `workspace-removed` | A workspace was removed, for example when its output was disconnected. | `{ "id": integer }` — ID of the removed workspace |
| `space` | The layout of monitors in the space changed (monitors added/removed, active monitor or active workspace changed). | [`Space`](#space) object |
| `layer-shells` | The list of layer-shells. Currently only sent as part of the initial state. | Array of [`LayerShell`](#layer-shell) objects |

#### Payload types

##### Window

| Field | Type | Description |
| ----- | ---- | ----------- |
| `id` | integer | Unique ID of the window. Used to target it in requests and actions. |
| `title` | string or null | Title of the window. |
| `app-id` | string or null | Application ID of the window. Not guaranteed to be unique. |
| `workspace-id` | integer | ID of the workspace the window is on. |
| `size` | `[integer, integer]` | Effective `[width, height]` of the window (not the animated size). |
| `location` | `[integer, integer]` | Effective `[x, y]` position relative to its monitor/workspace (not the animated position). |
| `fullscreened` | boolean | Whether the window is fullscreened. |
| `maximized` | boolean | Whether the window is maximized. |
| `tiled` | boolean | Whether the window is tiled. |
| `activated` | boolean | Whether the window is the active window on its workspace. Multiple windows can be activated at once if they are on different workspaces. |
| `focused` | boolean | Whether the window is currently receiving keyboard input. At most one window is focused at a time. |
| `foreign-handle` | string or null | The `ext-foreign-toplevel-list-v1` handle identifier of this window, if available. |
| `pid` | integer or null | Process ID (PID) of the Wayland client that owns this window's surface, if available. |

##### Workspace

| Field | Type | Description |
| ----- | ---- | ----------- |
| `id` | integer | Unique ID of the workspace. |
| `output` | string | Name of the output this workspace belongs to. |
| `windows` | array of integers | IDs of the windows on this workspace, sorted by ID. |
| `active-window-idx` | integer or null | Index of the active window in `windows`, or `null` if the workspace has no windows. If there is a fullscreened window, this is equal to `fullscreen-window-idx`. |
| `fullscreen-window-idx` | integer or null | Index of the fullscreened window in `windows`, or `null` if there is none. |
| `mwfact` | number | Master width factor: how much horizontal space the master area takes relative to the slave stack. |
| `nmaster` | integer | Number of windows in the master area. Never 0. |

##### Monitor

| Field | Type | Description |
| ----- | ---- | ----------- |
| `output` | string | Name of the output associated with this monitor. |
| `workspaces` | array of 9 integers | IDs of the workspaces associated with this monitor. |
| `active-workspace-idx` | integer | Index of the active workspace in `workspaces`. |
| `active` | boolean | Whether this is the active/focused monitor. |

##### Space

| Field | Type | Description |
| ----- | ---- | ----------- |
| `monitors` | object | Map of output name to [`Monitor`](#monitor) object. |
| `primary-idx` | integer | Index of the primary monitor. |
| `active-idx` | integer | Index of the active monitor (the monitor with the pointer cursor in its bounds). |

##### Layer shell

| Field | Type | Description |
| ----- | ---- | ----------- |
| `namespace` | string | Namespace of the layer-shell, used to define its purpose (for example `waybar` or `notifications`). |
| `output` | string | Name of the output the layer-shell is mapped onto. |
| `layer` | string | One of `background`, `bottom`, `top`, `overlay`. |
| `keyboard-interactivity` | string | One of `none`, `exclusive`, `on-demand`. |

#### Event examples

```json
{"event":"windows","data":{"3":{"id":3,"title":"foot","app-id":"foot","workspace-id":1,"size":[800,600],"location":[0,0],"fullscreened":false,"maximized":false,"tiled":true,"activated":true,"focused":true,"foreign-handle":"window-3","pid":1234}}}
```

```json
{"event":"focused-window-changed","data":{"id":3}}
```

```json
{"event":"window-changed","data":{"id":3,"title":"htop","app-id":"foot","workspace-id":1,"size":[800,600],"location":[0,0],"fullscreened":false,"maximized":false,"tiled":true,"activated":true,"focused":true,"foreign-handle":"window-3","pid":1234}}
```

```json
{"event":"window-closed","data":{"id":3}}
```

```json
{"event":"workspaces","data":{"1":{"id":1,"output":"DP-1","windows":[3],"active-window-idx":0,"fullscreen-window-idx":null,"mwfact":0.55,"nmaster":1}}}
```

```json
{"event":"active-workspace-changed","data":{"id":1}}
```

```json
{"event":"workspace-changed","data":{"id":1,"output":"DP-1","windows":[3],"active-window-idx":0,"fullscreen-window-idx":null,"mwfact":0.55,"nmaster":1}}
```

```json
{"event":"workspace-removed","data":{"id":1}}
```

```json
{"event":"space","data":{"monitors":{"DP-1":{"output":"DP-1","workspaces":[1,2,3,4,5,6,7,8,9],"active-workspace-idx":0,"active":true}},"primary-idx":0,"active-idx":0}}
```

```json
{"event":"layer-shells","data":[{"namespace":"waybar","output":"DP-1","layer":"top","keyboard-interactivity":"none"}]}
```

> [!NOTE]
> JSON object keys are always strings, so the maps in `windows`, `workspaces` and
> `space.monitors` have stringified IDs/output names as keys (for example `"3"` or `"DP-1"`).

Here are some examples on how you can take advantage of it

> Hey, If your favourite shell/program is missing, feel free to contribute to the wiki!

<details>
<summary>Example with quickshell</summary>

```qml
pragma Singleton
pragma ComponentBehavior: Bound

import Quickshell
import Quickshell.Io

Singleton {
    id: root

    // The socket we connect to. This is the bridge between us and fht-compositor
    readonly property string socketPath: Quickshell.env("FHTC_SOCKET_PATH")

    // How things work here is that we store workspace and window data into separate maps,
    // and actual data structures (like Monitors, or even Workspaces) store IDs. The stored
    // maps are ID->Window/Workspace maps
    //
    // FIXME: Add typing to these.
    property var workspaces: ({})
    property var windows: ({})
    property var space: ({})

    // Focused window is the one that is currently receiving keyboard input. There can be multiple
    // active windows at once, but only one at max focused window can exist at a time.
    property int focusedWindowId: -1
    property var focusedWindow: null
    // The active workspace is the workspace that currently has the pointer on it. This usually means
    // the displayed workspace on the focused monitor.
    property int activeWorkspaceId: -1
    property var activeWorkspace: null

    Socket {
        id: subscribeSocket
        path: root.socketPath
        connected: true

        onConnectionStateChanged: {
            if (connected)
                // When we connect, start turn this socket immediatly into a subcribe
                // socket. Allowing us to actually use it.
                subscribeSocket.write('"subscribe"\n');
        }

        parser: SplitParser {
            onRead: line => {
                try {
                    root.handleEvent(JSON.parse(line));
                } catch (err) {
                    console.warn("FhtCompositor: failed to parse event: ", line, err);
                }
            }
        }
    }

    // The main event handler. The passed in `event` parameter is a fht-compositor-ipc::Event
    // https://github.com/nferhat/fht-compositor/blob/ff3d9f3b6549b38e99755d022f5343fda3d6a971/fht-compositor-ipc/src/lib.rs#L131
    function handleEvent(event) {
        switch (event.event) {
        case "windows":
            // Update the window list. The passed in data is a HashMap<usize, Window>
            root.windows = event.data;
            root.windowsChanged();
            break;
        case "focused-window-changed":
            var newId = event.data.id;
            if (newId == null) {
                root.focusedWindowId = -1;
                root.focusedWindow = null;
            } else {
                // FIXME: Maybe this event could be sent before a WindowChanged event, in this
                // case this could lead to invalid state.
                root.focusedWindowId = newId;
                root.focusedWindow = root.windows[newId];
            }

            root.focusedWindowChanged();
            root.focusedWindowIdChanged();

            break;
        case "window-closed":
            // NOTE: the compositor will sent us a focused-window-changed event, so we don't
            // have to update the focusedWindow here.
            var id = event.data.id;
            delete root.windows[id];

            root.windowsChanged();

            break;
        case "window-changed":
            // This event could either be an existing window changing, or a new window opening
            const win = event.data;
            root.windows[win.id] = win;

            root.windowsChanged();

            break;
        case "workspaces":
            // Update the workspace list. The passed in data is a HashMap<usize, Workspace>
            root.workspaces = event.data;
            root.workspacesChanged();
            break;
        case "active-workspace-changed":
            var activeId = event.data.id;
            if (activeId == null) {
                root.activeWorkspaceId = -1;
                root.activeWorkspace = null;
            } else {
                // FIXME: Maybe this event could be sent before a WorkspaceChanged event, in this
                // case this could lead to invalid state.
                root.activeWorkspaceId = activeId;
                root.activeWorkspace = root.workspaces[activeId];
            }

            root.activeWorkspaceChanged();
            root.activeWorkspaceIdChanged();

            break;
        case "workspace-changed":
            const ws = event.data;
            root.workspaces[ws.id] = ws;
            root.workspacesChanged();

            break;
        case "workspace-removed":
            var id = event.data.id;
            delete root.workspaces[id];

            root.workspacesChanged();

            break;
        case "space":
            root.space = event.data;
            root.spaceChanged();
            break;
        default:
            // console.warn("Unhandled fht-compositor event: ", event.event);
            break;
        }
    }
}
```

</details>
