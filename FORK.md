# About this fork

This is [asusctl](https://github.com/OpenGamingCollective/asusctl) with one
addition to ROG Control Center: support for an external
[tuning provider](TUNING_PROVIDER.md). It lets model-specific tools, such as
[px13-linux-power](https://github.com/sinu0/px13-linux-power), drive the
regular CPU and GPU power controls on laptops where the `asus-armoury`
firmware attributes do not work yet.

The provider follows the platform profile, so Fn+F5, the profile list and
asusd's switching on AC and battery select its limits too. Everything else is
upstream. Without a running provider the UI behaves exactly like upstream.

## What the fork changes

The `tuning-provider` branch is upstream `main` plus:

1. a fix that keeps the power limit sliders in sync after dragging them, which
   also affects upstream and could be proposed there;
2. the tuning provider support;
3. two fixes that also affect upstream: a second instance no longer takes over
   the bus name of the first, and on battery the dGPU is read once a minute, so
   an open window does not keep it awake;
4. this documentation.

The files they touch:

| Path                                                 | Change                                        |
| ---------------------------------------------------- | --------------------------------------------- |
| `rog-control-center/src/ui/setup_tuning_provider.rs` | the provider client (new file)                |
| `rog-control-center/ui/pages/gpu.slint`              | provider section on the GPU page              |
| `rog-control-center/ui/pages/system.slint`           | slider binding fix, provider gating           |
| `rog-control-center/src/ui/mod.rs`                   | starts the provider client                    |
| `rog-control-center/src/zbus_proxies.rs`             | shares the system bus connection in the crate |
| `rog-control-center/src/main.rs`                     | single instance fix                           |
| `rog-control-center/src/ui/setup_system.rs`          | dGPU telemetry interval on battery            |
| `rog-control-center/Cargo.toml`                      | `serde_json` dependency                       |
| `FORK.md`, `TUNING_PROVIDER.md`                      | this documentation                            |

Changes to upstream files are small and local, so rebasing rarely conflicts.

## Building

```bash
cargo build --release -p rog-control-center
sudo install -m755 target/release/rog-control-center /usr/local/bin/rog-control-center
```

The desktop entry starts `rog-control-center` through `PATH`, where
`/usr/local/bin` comes before `/usr/bin`, so the fork's binary survives
updates of the distribution package. Keep `asusd` itself from the package.
To return to the packaged GUI, delete `/usr/local/bin/rog-control-center`.

## Updating to a new upstream version

```bash
git remote add upstream https://github.com/OpenGamingCollective/asusctl.git  # once
git fetch upstream
git switch tuning-provider
git rebase upstream/main        # or a release tag, e.g. 6.5.0
cargo test -p rog-control-center
```

If the rebase stops on a conflict, it is almost always in `gpu.slint` or
`system.slint`. Keep the upstream version and re-apply the marked provider
blocks (`tuning_*` properties and `power_provider_*` gating) on top. Then push
with `git push --force-with-lease`.
