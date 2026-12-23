//! Optional external tuning provider.
//!
//! Some laptops expose CPU and GPU power controls only through model-specific
//! tooling instead of the `asus-armoury` firmware attributes. Such tooling can
//! run a provider daemon on the system bus; when it is present, the provider
//! backs the regular power limit controls and adds a GPU page section for
//! cooling confirmation, status and GPU clocks. The provider follows the
//! platform profile and owns all validation and safety policy; the UI only
//! renders what it advertises. See `TUNING_PROVIDER.md`.

use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use log::{debug, warn};
use serde::Deserialize;
use slint::ComponentHandle;

use super::show_toast;
use crate::zbus_proxies::{AppState, get_system_conn};
use crate::{AttrMinMax, GPUPageData, MainWindow, SystemPageData};

const SERVICE: &str = "org.asuslinux.TuningProvider";
const PATH: &str = "/org/asuslinux/TuningProvider";
const INTERFACE: &str = "org.asuslinux.TuningProvider";

#[derive(Clone, Copy, Debug, Deserialize)]
struct Range {
    min: i32,
    max: i32,
    #[serde(default = "Range::default_step")]
    step: i32,
}

impl Range {
    fn default_step() -> i32 {
        1
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
struct GpuPowerCaps {
    base: Range,
    boost: Range,
    temperature: Range,
    /// Shared budget for base + boost, 0 when there is none.
    #[serde(default)]
    max_total: i32,
}

#[derive(Clone, Copy, Debug, Deserialize)]
struct CpuPowerCaps {
    sustained: Range,
    slow: Range,
    fast: Range,
}

#[derive(Clone, Copy, Debug, Deserialize)]
struct GpuClockCaps {
    core_offset: Range,
    memory_offset: Range,
    /// Upper graphics clock limit; 0 always means the driver default.
    limit: Range,
}

#[derive(Debug, Deserialize)]
struct Capabilities {
    name: String,
    #[serde(default)]
    requires_cooling_confirmation: bool,
    gpu_power: Option<GpuPowerCaps>,
    cpu_power: Option<CpuPowerCaps>,
    gpu_clocks: Option<GpuClockCaps>,
}

#[derive(Debug, Deserialize)]
struct GpuPower {
    base_w: i32,
    boost_w: i32,
    temperature_c: i32,
}

#[derive(Debug, Deserialize)]
struct CpuPower {
    sustained_w: i32,
    slow_w: i32,
    fast_w: i32,
}

#[derive(Debug, Deserialize)]
struct GpuClocks {
    core_offset_mhz: i32,
    memory_offset_mhz: i32,
    limit_mhz: i32,
}

#[derive(Debug, Default, Deserialize)]
struct Telemetry {
    gpu_power_w: Option<f32>,
    gpu_temperature_c: Option<f32>,
    gpu_clock_mhz: Option<f32>,
}

#[derive(Debug, Deserialize)]
struct State {
    active_profile: String,
    /// The platform profile the active profile was chosen for.
    #[serde(default)]
    mode: Option<String>,
    /// Whether the provider is still applying a change.
    #[serde(default)]
    applying: bool,
    /// Whether manual tuning is currently allowed.
    controls_ready: bool,
    #[serde(default)]
    blocked_reason: String,
    #[serde(default)]
    clocks_enabled: bool,
    #[serde(default)]
    cooling_confirmed: bool,
    #[serde(default)]
    cooling_confirmable: bool,
    gpu_power: Option<GpuPower>,
    cpu_power: Option<CpuPower>,
    gpu_clocks: Option<GpuClocks>,
    #[serde(default)]
    telemetry: Telemetry,
    #[serde(default)]
    last_error: String,
}

/// The provider values behind sliders, in slider order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Sliders {
    cpu: Option<[i32; 3]>,
    gpu: Option<[i32; 3]>,
    clocks: Option<[i32; 3]>,
}

impl State {
    fn blocked_reason(&self) -> &str {
        match (self.controls_ready, self.blocked_reason.as_str()) {
            (true, _) => "",
            (false, "") => "Tuning is currently unavailable.",
            (false, reason) => reason,
        }
    }

    fn status(&self) -> String {
        if !self.last_error.is_empty() {
            return self.last_error.clone();
        }
        let profile = match &self.mode {
            Some(mode) => format!("{} ({mode})", self.active_profile),
            None => self.active_profile.clone(),
        };
        if self.applying {
            return format!("{profile} | applying…");
        }
        let value = |value: Option<f32>, unit: &str| match value {
            Some(value) => format!("{value:.0} {unit}"),
            None => format!("? {unit}"),
        };
        let telemetry = &self.telemetry;
        format!(
            "{profile} | GPU {}, {}, {}",
            value(telemetry.gpu_power_w, "W"),
            value(telemetry.gpu_temperature_c, "C"),
            value(telemetry.gpu_clock_mhz, "MHz"),
        )
    }

    fn sliders(&self) -> Sliders {
        Sliders {
            cpu: self.cpu_power.as_ref().map(|cpu| {
                [
                    cpu.sustained_w, cpu.slow_w, cpu.fast_w,
                ]
            }),
            gpu: self.gpu_power.as_ref().map(|gpu| {
                [
                    gpu.base_w, gpu.boost_w, gpu.temperature_c,
                ]
            }),
            clocks: self.gpu_clocks.as_ref().map(|clocks| {
                [
                    clocks.core_offset_mhz,
                    clocks.memory_offset_mhz,
                    clocks.limit_mhz,
                ]
            }),
        }
    }
}

fn decode<T: for<'de> Deserialize<'de>>(raw: String) -> zbus::Result<T> {
    serde_json::from_str(&raw).map_err(|error| zbus::Error::Failure(error.to_string()))
}

fn to_attr(range: Range) -> AttrMinMax {
    AttrMinMax {
        min: range.min,
        max: range.max,
        current: range.min as f32,
    }
}

fn with_current(attr: AttrMinMax, value: i32) -> AttrMinMax {
    AttrMinMax {
        current: value as f32,
        ..attr
    }
}

fn current(attr: AttrMinMax) -> i32 {
    attr.current.round() as i32
}

/// Sets one of the ordered CPU limits (sustained <= slow <= fast) and moves
/// the others just enough to keep that order.
fn set_ordered(mut limits: [i32; 3], index: usize, value: i32) -> [i32; 3] {
    for (i, limit) in limits.iter_mut().enumerate() {
        *limit = match i.cmp(&index) {
            std::cmp::Ordering::Less => (*limit).min(value),
            std::cmp::Ordering::Equal => value,
            std::cmp::Ordering::Greater => (*limit).max(value),
        };
    }
    limits
}

/// Sets one of [base, boost, temperature]. When base + boost exceed the
/// shared budget, the value that was not changed gives way.
fn set_gpu_power(mut power: [i32; 3], index: usize, value: i32, caps: &GpuPowerCaps) -> [i32; 3] {
    power[index] = value;
    if caps.max_total > 0 && power[0] + power[1] > caps.max_total {
        match index {
            0 => power[1] = (caps.max_total - power[0]).max(caps.boost.min),
            1 => power[0] = (caps.max_total - power[1]).max(caps.base.min),
            _ => {}
        }
    }
    power
}

/// Snaps a requested clock limit to the advertised steps. Anything below the
/// minimum restores the driver default.
fn snap_clock_limit(requested: i32, range: Range) -> i32 {
    if requested < range.min {
        return 0;
    }
    let step = range.step.max(1);
    let snapped = range.min + (requested - range.min + step / 2) / step * step;
    snapped.min(range.max)
}

fn cpu_limits(system: &SystemPageData) -> [i32; 3] {
    [
        current(system.get_ppt_pl1_spl()),
        current(system.get_ppt_pl2_sppt()),
        current(system.get_ppt_pl3_fppt()),
    ]
}

fn gpu_power(system: &SystemPageData) -> [i32; 3] {
    [
        current(system.get_nv_tgp()),
        current(system.get_nv_dynamic_boost()),
        current(system.get_nv_temp_target()),
    ]
}

/// Writes a provider state to the UI.
///
/// Slider values are written only when the provider changed them since the
/// last state, so a refresh never moves a slider the user is dragging.
fn apply_state(ui: &MainWindow, state: &State, shown: &mut Sliders) {
    let gpu = ui.global::<GPUPageData>();
    let system = ui.global::<SystemPageData>();
    gpu.set_tuning_status(state.status().into());
    gpu.set_tuning_cooling_confirmed(state.cooling_confirmed);
    gpu.set_tuning_cooling_confirmable(state.cooling_confirmable);
    gpu.set_tuning_clocks_enabled(state.controls_ready && state.clocks_enabled);
    system.set_power_provider_blocked(state.blocked_reason().into());

    let sliders = state.sliders();
    if sliders.cpu != shown.cpu
        && let Some(
            [
                sustained,
                slow,
                fast,
            ],
        ) = sliders.cpu
    {
        system.set_ppt_pl1_spl(with_current(system.get_ppt_pl1_spl(), sustained));
        system.set_ppt_pl2_sppt(with_current(system.get_ppt_pl2_sppt(), slow));
        system.set_ppt_pl3_fppt(with_current(system.get_ppt_pl3_fppt(), fast));
    }
    if sliders.gpu != shown.gpu
        && let Some(
            [
                base,
                boost,
                temperature,
            ],
        ) = sliders.gpu
    {
        system.set_nv_tgp(with_current(system.get_nv_tgp(), base));
        system.set_nv_dynamic_boost(with_current(system.get_nv_dynamic_boost(), boost));
        system.set_nv_temp_target(with_current(system.get_nv_temp_target(), temperature));
    }
    if sliders.clocks != shown.clocks
        && let Some(
            [
                core,
                memory,
                limit,
            ],
        ) = sliders.clocks
    {
        gpu.set_tuning_core_offset(with_current(gpu.get_tuning_core_offset(), core));
        gpu.set_tuning_memory_offset(with_current(gpu.get_tuning_memory_offset(), memory));
        gpu.set_tuning_clock_limit(with_current(gpu.get_tuning_clock_limit(), limit));
    }
    *shown = sliders;
}

#[derive(Clone)]
struct Provider {
    proxy: Arc<zbus::Proxy<'static>>,
    ui: slint::Weak<MainWindow>,
    /// The slider values last written to the UI.
    shown: Arc<Mutex<Sliders>>,
}

impl Provider {
    /// Shows a state, or the error that replaced it. Returns false once the
    /// UI event loop is gone.
    fn show(&self, result: zbus::Result<State>, context: &'static str) -> bool {
        let shown = self.shown.clone();
        self.ui
            .upgrade_in_event_loop(move |ui| {
                let mut shown = shown.lock().unwrap_or_else(|error| error.into_inner());
                match result {
                    Ok(state) => apply_state(&ui, &state, &mut shown),
                    Err(error) => {
                        // A refused change leaves the sliders where the user
                        // put them; the next state puts them back.
                        *shown = Sliders::default();
                        ui.global::<GPUPageData>()
                            .set_tuning_status(format!("{context}: {error}").into());
                    }
                }
            })
            .is_ok()
    }

    async fn state(&self) -> zbus::Result<State> {
        self.proxy
            .call::<_, _, String>("GetState", &())
            .await
            .and_then(decode)
    }

    /// Calls a provider method; every method returns the resulting state.
    fn call<A>(&self, method: &'static str, args: A)
    where
        A: serde::Serialize + zbus::zvariant::DynamicType + Send + Sync + 'static,
    {
        let provider = self.clone();
        tokio::spawn(async move {
            let result = provider
                .proxy
                .call::<_, _, String>(method, &args)
                .await
                .and_then(decode::<State>);
            let refused = result.as_ref().err().cloned();
            provider.show(result, method);
            if let Some(error) = refused {
                // The next state replaces the status line at once.
                let message = format!("{method}: {error}").into();
                show_toast("".into(), message, provider.ui.clone(), Err(error));
                provider.show(provider.state().await, "GetState");
            }
        });
    }

    fn cpu_callback(&self, index: usize) -> impl Fn(i32) + 'static {
        let provider = self.clone();
        move |value| {
            let Some(ui) = provider.ui.upgrade() else {
                return;
            };
            let [
                sustained,
                slow,
                fast,
            ] = set_ordered(cpu_limits(&ui.global::<SystemPageData>()), index, value);
            provider.call("SetCpuPower", (sustained, slow, fast));
        }
    }

    fn gpu_callback(&self, index: usize, caps: GpuPowerCaps) -> impl Fn(i32) + 'static {
        let provider = self.clone();
        move |value| {
            let Some(ui) = provider.ui.upgrade() else {
                return;
            };
            let [
                base,
                boost,
                temperature,
            ] = set_gpu_power(
                gpu_power(&ui.global::<SystemPageData>()),
                index,
                value,
                &caps,
            );
            provider.call("SetGpuPower", (base, boost, temperature));
        }
    }

    fn reset_callback(&self) -> impl Fn() + 'static {
        let provider = self.clone();
        move || provider.call("Reset", ())
    }

    /// Applies every state change the provider announces.
    async fn follow_changes(&self) {
        let mut changes = match self.proxy.receive_signal("StateChanged").await {
            Ok(changes) => changes,
            Err(error) => {
                warn!("Tuning provider changes unavailable: {error}");
                return;
            }
        };
        while let Some(message) = changes.next().await {
            let result = message
                .body()
                .deserialize::<String>()
                .and_then(decode::<State>);
            self.show(result, "StateChanged");
        }
    }
}

fn apply_capabilities(ui: &MainWindow, caps: &Capabilities, provider: &Provider) {
    let gpu = ui.global::<GPUPageData>();
    let system = ui.global::<SystemPageData>();
    gpu.set_tuning_provider(caps.name.as_str().into());
    gpu.set_tuning_cooling_required(caps.requires_cooling_confirmation);
    let p = provider.clone();
    gpu.on_cb_tuning_confirm_cooling(move || p.call("ConfirmCooling", ()));

    if let Some(cpu) = caps.cpu_power {
        system.set_power_provider_active(true);
        system.set_ppt_pl1_spl(to_attr(cpu.sustained));
        system.set_ppt_pl2_sppt(to_attr(cpu.slow));
        system.set_ppt_pl3_fppt(to_attr(cpu.fast));
        system.on_cb_ppt_pl1_spl(provider.cpu_callback(0));
        system.on_cb_ppt_pl2_sppt(provider.cpu_callback(1));
        system.on_cb_ppt_pl3_fppt(provider.cpu_callback(2));
        system.on_cb_default_ppt_pl1_spl(provider.reset_callback());
        system.on_cb_default_ppt_pl2_sppt(provider.reset_callback());
        system.on_cb_default_ppt_pl3_fppt(provider.reset_callback());
    }

    if let Some(power) = caps.gpu_power {
        system.set_power_provider_active(true);
        system.set_nv_tgp(to_attr(power.base));
        system.set_nv_dynamic_boost(to_attr(power.boost));
        system.set_nv_temp_target(to_attr(power.temperature));
        system.on_cb_nv_tgp(provider.gpu_callback(0, power));
        system.on_cb_nv_dynamic_boost(provider.gpu_callback(1, power));
        system.on_cb_nv_temp_target(provider.gpu_callback(2, power));
        system.on_cb_default_nv_tgp(provider.reset_callback());
        system.on_cb_default_nv_dynamic_boost(provider.reset_callback());
        system.on_cb_default_nv_temp_target(provider.reset_callback());
    }

    if let Some(clocks) = caps.gpu_clocks {
        gpu.set_tuning_core_offset(to_attr(clocks.core_offset));
        gpu.set_tuning_memory_offset(to_attr(clocks.memory_offset));
        gpu.set_tuning_clock_limit(to_attr(clocks.limit));
        let p = provider.clone();
        gpu.on_cb_tuning_offsets(move |core, memory| p.call("SetGpuOffsets", (core, memory)));
        let p = provider.clone();
        gpu.on_cb_tuning_clock_limit(move |requested| {
            p.call(
                "SetGpuClockLimit",
                (snap_clock_limit(requested, clocks.limit),),
            )
        });
    }
}

pub fn setup_tuning_provider(ui: &MainWindow, app_state: Arc<Mutex<AppState>>) {
    let handle = ui.as_weak();
    tokio::spawn(async move {
        let proxy = match get_system_conn().await {
            Ok(conn) => zbus::Proxy::new(conn, SERVICE, PATH, INTERFACE).await,
            Err(error) => Err(error),
        };
        let caps = match &proxy {
            Ok(proxy) => proxy
                .call::<_, _, String>("GetCapabilities", &())
                .await
                .and_then(decode::<Capabilities>),
            Err(error) => Err(error.clone()),
        };
        // An absent provider is the normal case, not an error.
        let (proxy, caps) = match (proxy, caps) {
            (Ok(proxy), Ok(caps)) => (proxy, caps),
            (Err(error), _) | (_, Err(error)) => return debug!("No tuning provider: {error}"),
        };
        let provider = Provider {
            proxy: Arc::new(proxy),
            ui: handle.clone(),
            shown: Arc::default(),
        };
        let setup = provider.clone();
        handle
            .upgrade_in_event_loop(move |ui| apply_capabilities(&ui, &caps, &setup))
            .ok();

        let follower = provider.clone();
        tokio::spawn(async move { follower.follow_changes().await });

        // Changes arrive as signals; polling refreshes the telemetry while
        // the window is open.
        loop {
            let visible = app_state
                .try_lock()
                .map(|state| *state == AppState::MainWindowOpen)
                .unwrap_or(false);
            if visible && !provider.show(provider.state().await, "GetState") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const RANGE: Range = Range {
        min: 5,
        max: 25,
        step: 1,
    };

    fn power_caps(max_total: i32) -> GpuPowerCaps {
        GpuPowerCaps {
            base: Range {
                min: 80,
                max: 115,
                step: 1,
            },
            boost: RANGE,
            temperature: RANGE,
            max_total,
        }
    }

    fn state(json: &str) -> State {
        decode(json.into()).unwrap()
    }

    #[test]
    fn cpu_limits_stay_ordered() {
        assert_eq!(
            set_ordered(
                [
                    15, 20, 25
                ],
                0,
                30
            ),
            [
                30, 30, 30
            ]
        );
        assert_eq!(
            set_ordered(
                [
                    15, 20, 25
                ],
                1,
                10
            ),
            [
                10, 10, 25
            ]
        );
        assert_eq!(
            set_ordered(
                [
                    15, 20, 25
                ],
                2,
                18
            ),
            [
                15, 18, 18
            ]
        );
        assert_eq!(
            set_ordered(
                [
                    15, 20, 25
                ],
                1,
                22
            ),
            [
                15, 22, 25
            ]
        );
    }

    #[test]
    fn gpu_power_fits_the_budget() {
        let caps = power_caps(120);
        assert_eq!(
            set_gpu_power(
                [
                    95, 25, 87
                ],
                0,
                105,
                &caps
            ),
            [
                105, 15, 87
            ]
        );
        assert_eq!(
            set_gpu_power(
                [
                    105, 15, 87
                ],
                1,
                25,
                &caps
            ),
            [
                95, 25, 87
            ]
        );
        assert_eq!(
            set_gpu_power(
                [
                    115, 5, 87
                ],
                0,
                118,
                &caps
            ),
            [
                118, 5, 87
            ]
        );
        assert_eq!(
            set_gpu_power(
                [
                    95, 25, 87
                ],
                2,
                80,
                &caps
            ),
            [
                95, 25, 80
            ]
        );
        assert_eq!(
            set_gpu_power(
                [
                    95, 25, 87
                ],
                0,
                115,
                &power_caps(0)
            ),
            [
                115, 25, 87
            ]
        );
    }

    #[test]
    fn clock_limit_snaps_to_steps() {
        let range = Range {
            min: 210,
            max: 3105,
            step: 15,
        };
        assert_eq!(snap_clock_limit(0, range), 0);
        assert_eq!(snap_clock_limit(209, range), 0);
        assert_eq!(snap_clock_limit(210, range), 210);
        assert_eq!(snap_clock_limit(1507, range), 1500);
        assert_eq!(snap_clock_limit(1508, range), 1515);
        assert_eq!(snap_clock_limit(9999, range), 3105);
    }

    #[test]
    fn state_requires_only_profile_and_readiness() {
        let state = state(r#"{"active_profile": "Safe", "controls_ready": false}"#);
        assert_eq!(state.blocked_reason(), "Tuning is currently unavailable.");
        assert_eq!(state.status(), "Safe | GPU ? W, ? C, ? MHz");
        assert_eq!(state.sliders(), Sliders::default());
    }

    #[test]
    fn status_shows_mode_progress_and_errors() {
        let applying = state(
            r#"{"active_profile": "Gaming", "mode": "performance", "controls_ready": true,
                "applying": true}"#,
        );
        assert_eq!(applying.status(), "Gaming (performance) | applying…");
        let failed = state(
            r#"{"active_profile": "Gaming", "controls_ready": true,
                "blocked_reason": "ignored while ready", "last_error": "AC removed",
                "telemetry": {"gpu_power_w": 98.4}}"#,
        );
        assert_eq!(failed.blocked_reason(), "");
        assert_eq!(failed.status(), "AC removed");
    }

    #[test]
    fn sliders_compare_by_value() {
        let one = state(
            r#"{"active_profile": "Gaming", "controls_ready": true,
                "cpu_power": {"sustained_w": 30, "slow_w": 45, "fast_w": 55},
                "telemetry": {"gpu_power_w": 98.4}}"#,
        );
        let two = state(
            r#"{"active_profile": "Gaming", "controls_ready": true,
                "cpu_power": {"sustained_w": 30, "slow_w": 45, "fast_w": 55},
                "telemetry": {"gpu_power_w": 60.0}}"#,
        );
        assert_eq!(one.sliders(), two.sliders());
        assert_eq!(
            one.sliders().cpu,
            Some([
                30, 45, 55
            ])
        );
    }

    #[test]
    fn capabilities_omit_unsupported_groups() {
        let caps: Capabilities = decode(
            r#"{"name": "Example", "modes": {"balanced": ["Default"]},
                "cpu_power": {"sustained": {"min": 5, "max": 45},
                              "slow": {"min": 5, "max": 55},
                              "fast": {"min": 5, "max": 65}}}"#
                .into(),
        )
        .unwrap();
        assert!(caps.gpu_power.is_none() && caps.gpu_clocks.is_none());
        assert_eq!(caps.cpu_power.unwrap().fast.step, 1);
    }
}
