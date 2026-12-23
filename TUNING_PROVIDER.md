# Tuning provider API

ROG Control Center can use an external *tuning provider*: a daemon on the
system bus that controls CPU and GPU power on laptops where the
`asus-armoury` firmware attributes do not work. Without a provider the UI is
unchanged.

The provider owns all validation and safety policy. It follows the platform
profile: whatever selects the profile (Fn+F5, the profile list in ROG Control
Center, `asusctl`, asusd's switching on AC and battery) also selects the
provider's limits. The UI renders only what the provider advertises and
forwards user input back to it:

- CPU and GPU power limits use the regular controls on the System page. The
  provider must advertise only the groups the firmware attributes do not
  already provide.
- Cooling confirmation, status and GPU clocks are shown in a separate section
  on the GPU page.

## Endpoint

| Service                        | Object path                     | Interface                      |
| ------------------------------ | ------------------------------- | ------------------------------ |
| `org.asuslinux.TuningProvider` | `/org/asuslinux/TuningProvider` | `org.asuslinux.TuningProvider` |

Every method returns a JSON string: `GetCapabilities` returns the
capabilities, all other methods return the resulting state. A rejected request
is a D-Bus error, and its message is shown as a notification in the window.

| Method             | Arguments                                   |
| ------------------ | ------------------------------------------- |
| `GetCapabilities`  |                                             |
| `GetState`         |                                             |
| `Reset`            | restore the active profile's own limits     |
| `ConfirmCooling`   |                                             |
| `SetCpuPower`      | `i` sustained W, `i` slow W, `i` fast W     |
| `SetGpuPower`      | `i` base W, `i` boost W, `i` temperature °C |
| `SetGpuOffsets`    | `i` core MHz, `i` memory MHz                |
| `SetGpuClockLimit` | `i` MHz, `0` restores the driver default    |

The `StateChanged(s)` signal carries the state whenever it changes.

Only methods matching an advertised group are called. The UI keeps
`sustained <= slow <= fast` and fits base + boost into `max_total` before
calling, but the provider must still validate every request.

### Responsiveness

Methods must return promptly. A provider that needs slow steps, such as
restarting `nvidia-powerd`, applies what it can at once, returns the state
with `applying` set, and emits `StateChanged` when the work is done. The UI
writes a slider only when the provider's value for it changes, so a state that
arrives while the user drags a slider does not move it. `GetState` is polled
every two seconds while the main window is open, for the telemetry.

## Capabilities

`name` is required. Each group is optional and omitted when the provider does
not control it. A range is `{"min": int, "max": int, "step": int}`, where
`step` defaults to 1. Unknown fields are ignored.

```json
{
  "name": "PX13 Power",
  "requires_cooling_confirmation": false,
  "cpu_power": {
    "sustained": {"min": 5, "max": 45},
    "slow": {"min": 5, "max": 55},
    "fast": {"min": 5, "max": 65}
  },
  "gpu_power": {
    "base": {"min": 55, "max": 95},
    "boost": {"min": 5, "max": 25},
    "temperature": {"min": 75, "max": 87},
    "max_total": 120
  },
  "gpu_clocks": {
    "core_offset": {"min": -1000, "max": 1000},
    "memory_offset": {"min": -2000, "max": 6000},
    "limit": {"min": 210, "max": 3105, "step": 15}
  }
}
```

- `gpu_power.base` is the absolute GPU power before Dynamic Boost.
- `max_total` caps base + boost; `0` means there is no shared cap.
- A clock control is hidden when its range is empty.

## State

`active_profile` and `controls_ready` are required. Each power or clock group
is present when the matching capability is advertised.

```json
{
  "active_profile": "Gaming",
  "mode": "performance",
  "applying": false,
  "controls_ready": false,
  "blocked_reason": "Changing limits requires cooling confirmation.",
  "clocks_enabled": true,
  "cooling_confirmed": false,
  "cooling_confirmable": true,
  "cpu_power": {"sustained_w": 30, "slow_w": 45, "fast_w": 55},
  "gpu_power": {"base_w": 80, "boost_w": 15, "temperature_c": 85},
  "gpu_clocks": {"core_offset_mhz": 0, "memory_offset_mhz": 0, "limit_mhz": 0},
  "telemetry": {"gpu_power_w": 98.4, "gpu_temperature_c": 72, "gpu_clock_mhz": 2610},
  "last_error": ""
}
```

- `mode` is the platform profile the active profile was chosen for.
- `controls_ready` enables the power and clock controls. While it is false,
  `blocked_reason` is shown above them.
- `clocks_enabled` additionally gates the clock controls, for example while
  the provider itself manages the clock limit.
- `cooling_confirmable` enables the *Confirm cooling* button, shown only when
  `requires_cooling_confirmation` is set.
- `last_error`, when not empty, replaces the telemetry in the status line.
- Unknown fields are ignored, so a provider may report more for its own tools.
