// SPDX-License-Identifier: GPL-3.0-or-later
//! Fan curve engine: a control loop that, per assigned fan, interpolates a
//! target duty from the curve against its sensor and writes it via
//! `CoolingCapability::set_cooling_duty`. Each channel's `FanCurveStatus` is published to
//! the cooling engine's status cache for retained bus topic production. Any condition
//! preventing safe closed-loop control drives the fan to the failsafe duty.

use crate::application::run_loop::EngineConfig;
use crate::config::CoolingConfig;
use halod_shared::bus::{topic, BusValue};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

use crate::application::notifications;
use crate::application::run_loop::EngineConfigReceiver;
use crate::application::state::AppState;
use crate::application::usecases::cooling::runtime;
use crate::domain::cooling::model::FanCurveRecord;
use crate::domain::cooling::state::curve_key;
use halod_shared::ids::DeviceId;
use halod_shared::types::FanCurveStatus;

pub struct PresetCurve {
    pub id: &'static str,
    pub name: &'static str,
    pub points: &'static [(f32, f32)],
}

impl PresetCurve {
    pub fn serialize(&self) -> halod_shared::types::WirePresetCurve {
        halod_shared::types::WirePresetCurve {
            id: self.id.to_string(),
            name: self.name.to_string(),
            points: self.points.iter().map(|&(t, d)| [t, d]).collect(),
        }
    }
}

const PRESETS: &[PresetCurve] = &[
    PresetCurve {
        id: "balanced",
        name: "Balanced",
        points: &[
            (20.0, 25.0),
            (40.0, 30.0),
            (55.0, 50.0),
            (70.0, 80.0),
            (80.0, 100.0),
        ],
    },
    PresetCurve {
        id: "silent",
        name: "Silent",
        points: &[
            (20.0, 20.0),
            (45.0, 25.0),
            (60.0, 40.0),
            (75.0, 70.0),
            (85.0, 100.0),
        ],
    },
    PresetCurve {
        id: "performance",
        name: "Performance",
        points: &[
            (20.0, 40.0),
            (40.0, 55.0),
            (55.0, 75.0),
            (65.0, 90.0),
            (75.0, 100.0),
        ],
    },
    PresetCurve {
        id: "full_speed",
        name: "Full Speed",
        points: &[(0.0, 100.0), (100.0, 100.0)],
    },
    PresetCurve {
        id: "fifty_percent",
        name: "50%",
        points: &[(0.0, 50.0), (100.0, 50.0)],
    },
];

pub fn preset_curves() -> &'static [PresetCurve] {
    PRESETS
}

/// Rising tracks immediately; falling is held until it drops more than `band`.
fn hysteresis_temp(last: Option<f32>, current: f32, band: f32) -> f32 {
    match last {
        Some(prev) if current < prev && current > prev - band => prev,
        _ => current,
    }
}

fn smoothed_temp(
    samples: &mut VecDeque<(Instant, f32)>,
    now: Instant,
    window: Duration,
    value: f32,
) -> f32 {
    if window.is_zero() {
        samples.clear();
        return value;
    }
    samples.push_back((now, value));
    while samples
        .front()
        .is_some_and(|(at, _)| now.duration_since(*at) > window)
    {
        samples.pop_front();
    }
    samples.iter().map(|(_, v)| v).sum::<f32>() / samples.len() as f32
}

/// Smallest step a limited ramp takes, so slow rates still move an integer duty.
const MIN_RAMP_STEP: f32 = 1.0;

fn ramp_toward(origin: Option<f32>, target: f32, up: f32, down: f32, dt_s: f32) -> f32 {
    let Some(origin) = origin else {
        return target;
    };
    let delta = target - origin;
    let rate = if delta > 0.0 { up } else { down };
    if rate <= 0.0 {
        return target;
    }
    let step = (rate * dt_s).max(MIN_RAMP_STEP);
    origin + delta.clamp(-step, step)
}

/// Returns the updated last-change marker and whether `value` has been flat
/// for at least `window` (a zero window never reports stale).
fn sensor_stale(
    last_change: Option<(f32, Instant)>,
    now: Instant,
    value: f32,
    window: Duration,
) -> ((f32, Instant), bool) {
    let since = match last_change {
        Some((prev, at)) if prev.to_bits() == value.to_bits() => at,
        _ => now,
    };
    let stale = !window.is_zero() && now.duration_since(since) >= window;
    ((value, since), stale)
}

fn secs(v: f32) -> Duration {
    Duration::try_from_secs_f32(v).unwrap_or_default()
}

fn default_curve() -> FanCurveRecord {
    let points = PRESETS
        .iter()
        .find(|p| p.id == "balanced")
        .map(|p| p.points.to_vec())
        .unwrap_or_default();
    FanCurveRecord {
        sensor_id: None,
        points,
    }
}

struct StallState {
    since: tokio::time::Instant,
    notified: bool,
}

/// Physical-fan presence for a controllable header. `Unknown` until the first
/// RPM reading; a header that reads 0 is `Probing` (driven to full duty to see
/// if a fan spins up) and then resolves to `Connected` or `Absent`.
#[derive(Default, Clone, Copy, PartialEq, Debug)]
enum Presence {
    #[default]
    Unknown,
    Probing,
    Connected,
    Absent,
}

#[derive(Clone, Copy)]
struct ProbeState {
    saved_duty: u8,
    started: tokio::time::Instant,
}

#[derive(Default)]
struct PerFanState {
    missing_device_ticks: u32,
    stall: Option<StallState>,
    control_temp: Option<f32>,
    failsafe_error_logged: bool,
    presence: Presence,
    probe: Option<ProbeState>,
    sensor_missing_since: Option<tokio::time::Instant>,
    samples: VecDeque<(Instant, f32)>,
    last_change: Option<(f32, Instant)>,
    last_tick: Option<Instant>,
}

/// How long a curve keeps its last duty while its sensor is absent, so a
/// sensor that is still starting or briefly drops out does not flap the fan.
const SENSOR_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

pub struct FanCurveEngine {
    app_state: Arc<AppState>,
    per_fan: parking_lot::Mutex<HashMap<String, PerFanState>>,
}

#[derive(Clone)]
struct CurveTarget {
    device_id: DeviceId,
    channel_id: String,
}

fn suppress_initial_no_sensor(
    previous: &HashMap<String, FanCurveStatus>,
    current: &mut HashMap<String, FanCurveStatus>,
) {
    for (key, status) in current {
        if matches!(status, FanCurveStatus::NoSensor) && !previous.contains_key(key) {
            *status = FanCurveStatus::Ok;
        }
    }
}

fn log_status_changes(
    previous: &HashMap<String, FanCurveStatus>,
    current: &HashMap<String, FanCurveStatus>,
    curves: &HashMap<String, (CurveTarget, FanCurveRecord)>,
) {
    for (key, status) in current {
        let old = previous.get(key);
        if old == Some(status) {
            continue;
        }
        let Some((target, record)) = curves.get(key) else {
            continue;
        };
        let sensor = record.sensor_id.as_deref().unwrap_or("none");
        if matches!(status, FanCurveStatus::Ok) {
            if let Some(old) = old {
                log::info!(
                    "Cooling recovered for {}:{} from {old:?} (sensor: {sensor})",
                    target.device_id,
                    target.channel_id
                );
            }
        } else {
            log::warn!(
                "Cooling warning for {}:{}: {status:?} (previous: {old:?}, sensor: {sensor})",
                target.device_id,
                target.channel_id
            );
        }
    }
}

impl FanCurveEngine {
    /// `None` when the sensor has been flat past the stale window.
    fn control_temp(&self, fan_id: &str, raw: f32, cfg: &CoolingConfig) -> Option<f32> {
        let now = Instant::now();
        let mut map = self.per_fan.lock();
        let state = map.entry(fan_id.to_string()).or_default();
        state.sensor_missing_since = None;
        let (last_change, stale) =
            sensor_stale(state.last_change, now, raw, secs(cfg.fan_sensor_stale_secs));
        state.last_change = Some(last_change);
        if stale {
            return None;
        }
        let smoothed = smoothed_temp(&mut state.samples, now, secs(cfg.fan_smoothing_secs), raw);
        let eff = hysteresis_temp(state.control_temp, smoothed, cfg.fan_hysteresis_c);
        state.control_temp = Some(eff);
        Some(eff)
    }

    fn elapsed_since_last_tick(&self, fan_id: &str, tick_ms: u64) -> f32 {
        let now = Instant::now();
        let mut map = self.per_fan.lock();
        let state = map.entry(fan_id.to_string()).or_default();
        let dt = state
            .last_tick
            .map_or(Duration::from_millis(tick_ms), |at| now.duration_since(at));
        state.last_tick = Some(now);
        dt.as_secs_f32()
    }

    fn sensor_missing_within_grace(&self, fan_id: &str) -> bool {
        let now = tokio::time::Instant::now();
        let mut map = self.per_fan.lock();
        let state = map.entry(fan_id.to_string()).or_default();
        let since = *state.sensor_missing_since.get_or_insert(now);
        now.duration_since(since) < SENSOR_GRACE
    }

    fn clear_missing_device(&self, fan_id: &str) {
        self.per_fan
            .lock()
            .entry(fan_id.to_string())
            .or_default()
            .missing_device_ticks = 0;
    }

    fn record_missing_device(&self, fan_id: &str) {
        let mut map = self.per_fan.lock();
        let state = map.entry(fan_id.to_string()).or_default();
        state.missing_device_ticks += 1;
        if should_log_missing_device(state.missing_device_ticks) {
            log::debug!("Fan/pump device not found or not controllable: {fan_id}");
        }
    }

    /// Record a stall tick; returns `(should_notify, elapsed_secs)`.
    fn record_stall(&self, fan_id: &str) -> (bool, u64) {
        const STALL_SECS: u64 = 10;
        let mut map = self.per_fan.lock();
        let entry = map
            .entry(fan_id.to_string())
            .or_default()
            .stall
            .get_or_insert_with(|| StallState {
                since: tokio::time::Instant::now(),
                notified: false,
            });
        let elapsed = entry.since.elapsed().as_secs();
        let should_notify = elapsed >= STALL_SECS && !entry.notified;
        if should_notify {
            entry.notified = true;
        }
        (should_notify, elapsed)
    }

    fn clear_stall(&self, fan_id: &str) {
        if let Some(state) = self.per_fan.lock().get_mut(fan_id) {
            state.stall = None;
        }
    }

    fn clear_failsafe_error(&self, fan_id: &str) {
        if let Some(state) = self.per_fan.lock().get_mut(fan_id) {
            state.failsafe_error_logged = false;
        }
    }

    /// Returns `true` if this is the first error of the current episode
    /// (caller should log the warning).
    fn mark_failsafe_error(&self, fan_id: &str) -> bool {
        let mut map = self.per_fan.lock();
        let state = map.entry(fan_id.to_string()).or_default();
        let first = !state.failsafe_error_logged;
        state.failsafe_error_logged = true;
        first
    }

    fn presence_snapshot(&self, key: &str) -> (Presence, Option<ProbeState>) {
        self.per_fan
            .lock()
            .get(key)
            .map_or((Presence::Unknown, None), |state| {
                (state.presence, state.probe)
            })
    }

    fn set_presence(&self, key: &str, presence: Presence) {
        let mut map = self.per_fan.lock();
        let state = map.entry(key.to_string()).or_default();
        state.presence = presence;
        state.probe = None;
    }

    fn begin_probe(&self, key: &str, saved_duty: u8) {
        let mut map = self.per_fan.lock();
        let state = map.entry(key.to_string()).or_default();
        state.presence = Presence::Probing;
        state.probe = Some(ProbeState {
            saved_duty,
            started: tokio::time::Instant::now(),
        });
    }

    #[cfg(test)]
    fn seed_presence(&self, fan_id: &DeviceId, presence: Presence, probe: Option<ProbeState>) {
        let mut map = self.per_fan.lock();
        let state = map.entry(curve_key(fan_id, "default")).or_default();
        state.presence = presence;
        state.probe = probe;
    }

    #[cfg(test)]
    fn seed_stall(&self, fan_id: &str, since: tokio::time::Instant, notified: bool) {
        self.per_fan
            .lock()
            .entry(fan_id.to_string())
            .or_default()
            .stall = Some(StallState { since, notified });
    }

    #[cfg(test)]
    fn expire_sensor_grace(&self, fan_id: &str) {
        self.per_fan
            .lock()
            .entry(fan_id.to_string())
            .or_default()
            .sensor_missing_since = tokio::time::Instant::now().checked_sub(SENSOR_GRACE);
    }

    #[cfg(test)]
    fn missing_ticks(&self, fan_id: &str) -> u32 {
        self.per_fan
            .lock()
            .get(fan_id)
            .map_or(0, |state| state.missing_device_ticks)
    }
}

/// Log the "device not found" warning only on the first miss of an episode,
/// since devices reconnect transiently and per-tick logging would flood.
fn should_log_missing_device(consecutive_misses: u32) -> bool {
    consecutive_misses == 1
}

impl FanCurveEngine {
    pub fn new(app_state: Arc<AppState>) -> Arc<Self> {
        Arc::new(Self {
            app_state,
            per_fan: parking_lot::Mutex::new(HashMap::new()),
        })
    }

    pub fn start(
        self: Arc<Self>,
        cfg_rx: EngineConfigReceiver<CoolingConfig>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            crate::application::run_loop::engine_run_loop_idle(
                "FanCurve",
                cfg_rx,
                tokio::time::MissedTickBehavior::Skip,
                FanCurveLoop { engine: self },
            )
            .await;
        })
    }

    async fn tick(&self, cfg: &CoolingConfig) {
        let curves: HashMap<String, (CurveTarget, FanCurveRecord)> = {
            let devices = self.app_state.get_active_devices().await;
            let cfg = self.app_state.config.read().await;
            let mut map = HashMap::new();
            for device in devices {
                if let Some(cooling) = device.as_cooling() {
                    for channel in cooling.cooling_channels() {
                        if !channel.controllable
                            || !cfg.channel_enabled(
                                device.id(),
                                halod_shared::types::ChannelKind::Cooling,
                                &channel.id,
                            )
                        {
                            continue;
                        }
                        let curve = cooling.curve(&channel.id).unwrap_or_else(|| {
                            let default = default_curve();
                            cooling.set_curve(channel.id.clone(), default.clone());
                            self.app_state.config.persistence().notify.notify_one();
                            default
                        });
                        let target = CurveTarget {
                            device_id: device.id().clone(),
                            channel_id: channel.id,
                        };
                        map.insert(
                            curve_key(&target.device_id, &target.channel_id),
                            (target, curve),
                        );
                    }
                }
            }
            map
        };

        let sensors = self.app_state.data_bus.sensors();
        let mut new_statuses = HashMap::with_capacity(curves.len());
        for (key, (target, record)) in &curves {
            let device = self.app_state.find_device_by_id(&target.device_id).await;
            let status = match device {
                Some(ref dev) if dev.is_live() => {
                    match self.advance_presence(key, dev, &target.channel_id).await {
                        Presence::Absent => {
                            let _ = self.drive_curve(key, target, record, &sensors, cfg).await;
                            FanCurveStatus::Disconnected
                        }
                        Presence::Probing => {
                            self.clear_missing_device(key);
                            FanCurveStatus::Ok
                        }
                        Presence::Connected | Presence::Unknown => {
                            self.process_curve(key, target, record, &sensors, cfg).await
                        }
                    }
                }
                _ => self.process_curve(key, target, record, &sensors, cfg).await,
            };
            new_statuses.insert(key.clone(), status);
        }

        let changed = {
            let mut statuses = self.app_state.cooling.statuses.lock().await;
            suppress_initial_no_sensor(&statuses, &mut new_statuses);
            if *statuses == new_statuses {
                false
            } else {
                log_status_changes(&statuses, &new_statuses, &curves);
                *statuses = new_statuses;
                true
            }
        };
        if changed {
            runtime::status_changed(&self.app_state).await;
        }
    }

    async fn process_curve(
        &self,
        key: &str,
        curve_target: &CurveTarget,
        record: &FanCurveRecord,
        sensors: &HashMap<String, halod_shared::types::Sensor>,
        cfg: &CoolingConfig,
    ) -> FanCurveStatus {
        match self
            .drive_curve(key, curve_target, record, sensors, cfg)
            .await
        {
            Ok((device, target)) => {
                self.check_stall_channel(key, &device, &curve_target.channel_id, target)
                    .await
            }
            Err(status) => status,
        }
    }

    async fn drive_curve(
        &self,
        key: &str,
        curve_target: &CurveTarget,
        record: &FanCurveRecord,
        sensors: &HashMap<String, halod_shared::types::Sensor>,
        cfg: &CoolingConfig,
    ) -> Result<(Arc<dyn crate::domain::device::Device>, f32), FanCurveStatus> {
        let failsafe_duty = cfg.fan_failsafe_duty;
        let dt_s = self.elapsed_since_last_tick(key, cfg.fan_curve_tick_ms);
        if let Err(e) = record.validate() {
            log::warn!(
                "Invalid curve for {}:{}: {e:#}",
                curve_target.device_id,
                curve_target.channel_id
            );
            self.apply_failsafe(key, curve_target, failsafe_duty).await;
            return Err(FanCurveStatus::WriteError(format!(
                "invalid fan curve configuration: {e}"
            )));
        }
        let constant_duty = record.points.first().map(|point| point.1).filter(|first| {
            record
                .points
                .iter()
                .all(|point| (point.1 - *first).abs() <= f32::EPSILON)
        });
        let target = if let Some(duty) = constant_duty {
            duty
        } else {
            let Some(sensor_id) = &record.sensor_id else {
                self.apply_failsafe(key, curve_target, failsafe_duty).await;
                return Err(FanCurveStatus::NoSensor);
            };
            let Some(sensor) = sensors.get(sensor_id) else {
                log::debug!("Sensor not found: {sensor_id}");
                if !self.sensor_missing_within_grace(key) {
                    self.apply_failsafe(key, curve_target, failsafe_duty).await;
                }
                return Err(FanCurveStatus::NoSensor);
            };
            if sensor.sensor_type != halod_shared::types::SensorType::Temperature {
                log::warn!("Sensor {sensor_id} is not a temperature sensor");
                self.apply_failsafe(key, curve_target, failsafe_duty).await;
                return Err(FanCurveStatus::NoSensor);
            }
            if !sensor.value.is_finite() {
                log::warn!("Sensor {sensor_id} returned a non-finite temperature");
                if !self.sensor_missing_within_grace(key) {
                    self.apply_failsafe(key, curve_target, failsafe_duty).await;
                }
                return Err(FanCurveStatus::NoSensor);
            }
            let Some(temp) = self.control_temp(key, sensor.value as f32, cfg) else {
                self.apply_failsafe(key, curve_target, failsafe_duty).await;
                return Err(FanCurveStatus::SensorMalfunction);
            };
            interpolate(&record.points, temp)
        };
        let fan_device = self
            .app_state
            .find_device_by_id(&curve_target.device_id)
            .await;
        if let Some(device) = &fan_device {
            // Offline but present — treat as missing so we stop writing to a dead socket.
            if !device.is_live() {
                self.record_missing_device(key);
                return Err(FanCurveStatus::NoDevice);
            }
            self.clear_missing_device(key);
            let reported = current_duty(device, &curve_target.channel_id).await;
            let origin = self
                .app_state
                .cooling
                .applied_duty(key)
                .await
                .map(f32::from)
                .or(reported);
            let next = ramp_toward(
                origin,
                target,
                cfg.fan_ramp_up_pct_per_s,
                cfg.fan_ramp_down_pct_per_s,
                dt_s,
            );
            if (reported.unwrap_or(0.0) - target).abs() > 1.0 {
                let duty = next.round().clamp(0.0, 100.0) as u8;
                if let Err(e) = apply_duty(device, &curve_target.channel_id, duty).await {
                    log::warn!(
                        "Failed to set duty for {}:{}: {e}",
                        curve_target.device_id,
                        curve_target.channel_id
                    );
                    return Err(FanCurveStatus::WriteError(e.to_string()));
                }
                runtime::duty_applied(
                    &self.app_state,
                    &curve_target.device_id,
                    &curve_target.channel_id,
                    duty,
                )
                .await;
            }
            return Ok((device.clone(), target));
        }
        self.record_missing_device(key);
        Err(FanCurveStatus::NoDevice)
    }

    // Single-output shim over `process_curve`, used only by tests.
    #[cfg(test)]
    async fn process_fan(
        &self,
        fan_id: &DeviceId,
        record: &FanCurveRecord,
        sensors: &HashMap<String, halod_shared::types::Sensor>,
        cfg: &CoolingConfig,
    ) -> FanCurveStatus {
        self.process_curve(
            &curve_key(fan_id, "default"),
            &CurveTarget {
                device_id: fan_id.clone(),
                channel_id: "default".to_string(),
            },
            record,
            sensors,
            cfg,
        )
        .await
    }

    /// Resolve whether a physical fan is on this controllable header. A header
    /// reading 0 RPM is driven to full duty (`Probing`) briefly: at 100% every
    /// present fan spins, so a sustained 0 means nothing is connected. The prior
    /// duty is restored once the verdict is in. Tach-less headers (pumps) can't
    /// be measured and are always `Connected`. An `Absent` header keeps following
    /// its curve and re-connects the moment it reports any RPM.
    async fn advance_presence(
        &self,
        key: &str,
        device: &Arc<dyn crate::domain::device::Device>,
        channel_id: &str,
    ) -> Presence {
        const PROBE_DUTY: u8 = 100;
        const PROBE_SECS: u64 = 5;

        let (presence, probe) = self.presence_snapshot(key);
        if presence == Presence::Connected {
            return Presence::Connected;
        }

        let rpm = match current_rpm(device, channel_id).await {
            Some(rpm) => rpm,
            None => {
                self.set_presence(key, Presence::Connected);
                return Presence::Connected;
            }
        };

        match presence {
            Presence::Connected => Presence::Connected,
            Presence::Absent => {
                if rpm > 0 {
                    self.set_presence(key, Presence::Connected);
                    Presence::Connected
                } else {
                    Presence::Absent
                }
            }
            Presence::Probing => {
                let done = probe.is_none_or(|p| p.started.elapsed().as_secs() >= PROBE_SECS);
                let saved = probe.map_or(0, |p| p.saved_duty);
                if rpm > 0 {
                    let _ = apply_duty(device, channel_id, saved).await;
                    self.set_presence(key, Presence::Connected);
                    Presence::Connected
                } else if done {
                    let _ = apply_duty(device, channel_id, saved).await;
                    self.set_presence(key, Presence::Absent);
                    Presence::Absent
                } else {
                    Presence::Probing
                }
            }
            Presence::Unknown => {
                if rpm > 0 {
                    self.set_presence(key, Presence::Connected);
                    Presence::Connected
                } else {
                    let saved = current_duty(device, channel_id)
                        .await
                        .unwrap_or(0.0)
                        .round()
                        .clamp(0.0, 100.0) as u8;
                    self.begin_probe(key, saved);
                    let _ = apply_duty(device, channel_id, PROBE_DUTY).await;
                    Presence::Probing
                }
            }
        }
    }

    // Single-output shim over `advance_presence`, used only by tests.
    #[cfg(test)]
    async fn probe_presence(
        &self,
        fan_id: &DeviceId,
        device: &Arc<dyn crate::domain::device::Device>,
    ) -> Presence {
        self.advance_presence(&curve_key(fan_id, "default"), device, "default")
            .await
    }

    /// Stalled (0 RPM at >20% target duty) for more than 10s fires a one-shot
    /// warning and returns `FanStalled`; pumps (no RPM) always return `Ok`.
    async fn check_stall_channel(
        &self,
        key: &str,
        device: &Arc<dyn crate::domain::device::Device>,
        channel_id: &str,
        target: f32,
    ) -> FanCurveStatus {
        const STALL_SECS: u64 = 10;
        const DUTY_THRESHOLD: f32 = 20.0;

        let rpm = match current_rpm(device, channel_id).await {
            Some(r) => r,
            None => return FanCurveStatus::Ok,
        };

        let stalled = rpm == 0 && target > DUTY_THRESHOLD;

        if stalled {
            let (should_notify, elapsed) = self.record_stall(key);

            if should_notify {
                let fan_name = device
                    .as_cooling()
                    .and_then(|cooling| {
                        cooling
                            .cooling_channels()
                            .into_iter()
                            .find(|channel| channel.id == channel_id)
                            .map(|channel| channel.name)
                    })
                    .unwrap_or_else(|| device.name().to_owned());
                notifications::send(
                    &self.app_state,
                    halod_shared::types::NotificationCode::FanStalled { fan: fan_name },
                )
                .await;
            }

            if elapsed >= STALL_SECS {
                FanCurveStatus::FanStalled
            } else {
                FanCurveStatus::Ok
            }
        } else {
            self.clear_stall(key);
            FanCurveStatus::Ok
        }
    }

    // Single-output shim over `check_stall_channel`, used only by tests.
    #[cfg(test)]
    async fn check_stall(
        &self,
        fan_id: &str,
        device: &Arc<dyn crate::domain::device::Device>,
        target: f32,
    ) -> FanCurveStatus {
        self.check_stall_channel(fan_id, device, "default", target)
            .await
    }

    async fn apply_failsafe(&self, key: &str, target: &CurveTarget, duty: u8) {
        let fan_device = self.app_state.find_device_by_id(&target.device_id).await;
        if let Some(device) = &fan_device {
            if !device.is_live() {
                self.record_missing_device(key);
                return;
            }
            match apply_duty(device, &target.channel_id, duty).await {
                Ok(()) => {
                    self.clear_failsafe_error(key);
                    runtime::duty_applied(
                        &self.app_state,
                        &target.device_id,
                        &target.channel_id,
                        duty,
                    )
                    .await;
                }
                Err(e) => {
                    if self.mark_failsafe_error(key) {
                        log::warn!(
                            "Failsafe set_duty failed for {}:{}: {e}",
                            target.device_id,
                            target.channel_id
                        );
                    }
                }
            }
        }
    }
}

async fn current_duty(
    device: &Arc<dyn crate::domain::device::Device>,
    channel_id: &str,
) -> Option<f32> {
    device
        .as_cooling()?
        .get_cooling_status(channel_id)
        .await
        .ok()?
        .duty
        .map(f32::from)
}

async fn current_rpm(
    device: &Arc<dyn crate::domain::device::Device>,
    channel_id: &str,
) -> Option<u32> {
    if let Some(cooling) = device.as_cooling() {
        return cooling
            .get_cooling_status(channel_id)
            .await
            .ok()
            .and_then(|s| s.rpm);
    }
    None
}

async fn apply_duty(
    device: &Arc<dyn crate::domain::device::Device>,
    channel_id: &str,
    duty: u8,
) -> anyhow::Result<()> {
    if let Some(cooling) = device.as_cooling() {
        cooling.set_cooling_duty(channel_id, duty).await
    } else {
        Err(anyhow::anyhow!("device has no duty capability"))
    }
}

fn interpolate(points: &[(f32, f32)], temp: f32) -> f32 {
    debug_assert!(
        points.windows(2).all(|w| w[0].0 <= w[1].0),
        "interpolate requires ascending temperatures, got {points:?}"
    );
    halod_shared::curve::duty_at_tuples(points, temp)
}

struct FanCurveLoop {
    engine: Arc<FanCurveEngine>,
}

impl crate::application::run_loop::IdleEngine for FanCurveLoop {
    type Config = CoolingConfig;

    async fn tick(&mut self, cfg: CoolingConfig) {
        self.engine.tick(&cfg).await;
    }

    async fn wait_for_work(&mut self) {
        std::future::pending::<()>().await;
    }

    async fn has_work(&mut self) -> bool {
        true
    }

    async fn on_disabled(&mut self) {}
}

impl EngineConfig for CoolingConfig {
    const TOPIC: &'static str = topic::COOLING;

    fn enabled(&self) -> bool {
        self.fan_curve_enabled
    }

    fn tick_ms(&self) -> u64 {
        self.fan_curve_tick_ms
    }

    fn from_bus(value: &BusValue) -> Option<Self> {
        match value {
            BusValue::Cooling(state) => Some(state.config.clone()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::usecases::device::telemetry::observe;
    use crate::config::Config;
    use crate::domain::cooling::model::FanCurveRecord;
    use crate::domain::device::{CoolingCapability, CoolingStateSlot, Device};
    use crate::test_support::{app_with, MockDevice};

    #[test]
    fn missing_device_logs_only_on_first_miss() {
        assert!(should_log_missing_device(1), "first miss logs");
        assert!(!should_log_missing_device(2), "second miss is silent");
        assert!(!should_log_missing_device(100), "later misses stay silent");
    }

    #[test]
    fn initial_no_sensor_is_suppressed_for_one_cycle() {
        let previous = HashMap::new();
        let mut current = HashMap::from([("pump".to_owned(), FanCurveStatus::NoSensor)]);

        suppress_initial_no_sensor(&previous, &mut current);

        assert_eq!(current["pump"], FanCurveStatus::Ok);
    }

    #[test]
    fn persistent_no_sensor_is_reported() {
        let previous = HashMap::from([("pump".to_owned(), FanCurveStatus::Ok)]);
        let mut current = HashMap::from([("pump".to_owned(), FanCurveStatus::NoSensor)]);

        suppress_initial_no_sensor(&previous, &mut current);

        assert_eq!(current["pump"], FanCurveStatus::NoSensor);
    }

    #[test]
    fn hysteresis_first_reading_uses_current_temp() {
        assert_eq!(hysteresis_temp(None, 50.0, 3.0), 50.0);
    }

    #[test]
    fn hysteresis_rising_temp_tracks_immediately() {
        assert_eq!(hysteresis_temp(Some(50.0), 55.0, 3.0), 55.0);
    }

    #[test]
    fn hysteresis_small_fall_holds_previous_temp() {
        assert_eq!(hysteresis_temp(Some(50.0), 48.0, 3.0), 50.0);
    }

    #[test]
    fn zero_hysteresis_tracks_every_fall() {
        assert_eq!(hysteresis_temp(Some(50.0), 49.9, 0.0), 49.9);
    }

    #[test]
    fn hysteresis_large_fall_tracks_new_temp() {
        assert_eq!(hysteresis_temp(Some(50.0), 46.0, 3.0), 46.0);
    }

    #[test]
    fn hysteresis_at_band_edge_tracks_new_temp() {
        assert_eq!(hysteresis_temp(Some(50.0), 47.0, 3.0), 47.0);
    }

    #[test]
    fn default_curve_matches_balanced_preset() {
        let balanced = preset_curves()
            .iter()
            .find(|p| p.id == "balanced")
            .expect("balanced preset exists");
        let expected: Vec<(f32, f32)> = balanced.points.to_vec();
        assert_eq!(
            default_curve().points,
            expected,
            "default curve must be the Balanced preset"
        );
    }

    #[test]
    fn interpolate_within_range() {
        let points = vec![(30.0, 20.0), (60.0, 60.0), (85.0, 100.0)];
        // 45 is halfway between 30..60 → duty = 20 + (60-20)*0.5 = 40
        let result = interpolate(&points, 45.0);
        assert!((result - 40.0).abs() < 0.01, "got {result}");
    }

    #[test]
    fn interpolate_below_range_clamps_to_first_point() {
        let points = vec![(30.0, 20.0), (60.0, 60.0)];
        assert!((interpolate(&points, 10.0) - 20.0).abs() < 0.01);
    }

    #[test]
    fn interpolate_above_range_clamps_to_last_point() {
        let points = vec![(30.0, 20.0), (60.0, 60.0)];
        assert!((interpolate(&points, 90.0) - 60.0).abs() < 0.01);
    }

    #[test]
    fn interpolate_single_point_always_returns_that_duty() {
        let points = vec![(50.0, 75.0)];
        for temp in [0.0f32, 50.0, 100.0] {
            assert!((interpolate(&points, temp) - 75.0).abs() < 0.01);
        }
    }

    #[test]
    fn interpolate_empty_returns_zero() {
        assert_eq!(interpolate(&[], 50.0), 0.0);
    }

    #[test]
    fn interpolate_duplicate_adjacent_temps_avoids_nan() {
        // Zero span between the two 60.0 points must not divide by zero.
        let points = vec![(30.0, 20.0), (60.0, 60.0), (60.0, 90.0), (85.0, 100.0)];
        let result = interpolate(&points, 60.0);
        assert!(result.is_finite(), "got {result}");
    }

    // A curve restored from a hand-edited / corrupted config bypasses the API's
    // validate_points. The slot setter must normalize it so the engine never
    // interpolates over unsorted points.
    #[test]
    fn set_fan_curve_normalizes_unsorted_points() {
        let slot = CoolingStateSlot::default();
        slot.set_curve(
            "default".to_string(),
            FanCurveRecord {
                sensor_id: None,
                points: vec![(80.0, 100.0), (30.0, 20.0), (55.0, 50.0)],
            },
        );
        let points = slot.curve("default").unwrap().points;
        assert!(
            points.windows(2).all(|w| w[0].0 <= w[1].0),
            "stored points must be ascending, got {points:?}"
        );
        // interpolate now agrees with the intended sorted curve:
        // 45 °C lies in (30,20)→(55,50): 20 + 30*(15/25) = 38%.
        assert!((interpolate(&points, 45.0) - 38.0).abs() < 0.01);
    }

    fn instant_cfg(failsafe: u8) -> CoolingConfig {
        CoolingConfig {
            fan_failsafe_duty: failsafe,
            fan_ramp_up_pct_per_s: 0.0,
            fan_ramp_down_pct_per_s: 0.0,
            ..Default::default()
        }
    }

    fn fan(id: &str) -> MockDevice {
        MockDevice::new(id).with_fan_rpm(1000).with_fan_duty(20)
    }

    fn sensor(id: &str, temp: f64) -> Arc<dyn Device> {
        Arc::new(MockDevice::new(&format!("device_{id}")).with_temp(id, temp))
    }

    #[tokio::test]
    async fn sensor_bus_indexes_all_sensors_by_id() {
        let fan = Arc::new(fan("fan_0"));
        let sensor = sensor("sensor_0", 42.0);
        let app = app_with(vec![fan, sensor]);
        observe(&app).await;
        let sensors = app.data_bus.sensors();
        assert_eq!(sensors.get("sensor_0").map(|s| s.value), Some(42.0));
    }

    #[tokio::test]
    async fn tick_calls_set_duty_when_temp_triggers_change() {
        // At temp=70, interpolated between (60,60)→(90,100): 60 + 40*(10/30) ≈ 73%
        // current_duty=20, |20-73| > 1.0 → set_duty fires
        let record = FanCurveRecord {
            sensor_id: Some("sensor_0".to_string()),
            points: vec![(30.0, 20.0), (60.0, 60.0), (90.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_curve(record));
        let sensor = sensor("sensor_0", 70.0);
        let app = app_with(vec![fan.clone(), sensor]);
        observe(&app).await;
        let engine = FanCurveEngine::new(app);
        engine.tick(&instant_cfg(75)).await;
        assert_ne!(fan.fan_duty(), 20, "duty should have been updated from 20");
    }

    #[tokio::test]
    async fn tick_does_not_write_when_delta_is_exactly_one() {
        // Duty 20, flat curve at 21 → delta exactly 1.0. The guard is strict
        // (`abs() > 1.0`), so no write. Pins the `>` boundary and the subtraction.
        let record = FanCurveRecord {
            sensor_id: Some("sensor_0".to_string()),
            points: vec![(0.0, 21.0), (100.0, 21.0)],
        };
        let fan = Arc::new(fan("fan_0").with_curve(record));
        let sensor = sensor("sensor_0", 50.0);
        let app = app_with(vec![fan.clone(), sensor]);
        observe(&app).await;
        let engine = FanCurveEngine::new(app);
        engine.tick(&instant_cfg(75)).await;
        assert_eq!(
            fan.fan_duty(),
            20,
            "delta of exactly 1.0 must not trigger a duty write"
        );
    }

    #[tokio::test]
    async fn record_missing_device_increments_per_call() {
        let app = Arc::new(AppState::new(Config::default()));
        let engine = FanCurveEngine::new(app);
        assert_eq!(engine.missing_ticks("fan_0"), 0);
        engine.record_missing_device("fan_0");
        assert_eq!(engine.missing_ticks("fan_0"), 1, "first miss counts");
        engine.record_missing_device("fan_0");
        engine.record_missing_device("fan_0");
        assert_eq!(
            engine.missing_ticks("fan_0"),
            3,
            "each miss increments by one"
        );
    }

    #[tokio::test]
    async fn tick_sets_failsafe_when_sensor_not_found() {
        let record = FanCurveRecord {
            sensor_id: Some("missing_sensor".to_string()),
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_curve(record));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        engine.expire_sensor_grace(&curve_key(&"fan_0".parse().unwrap(), "default"));
        engine.tick(&instant_cfg(75)).await;
        assert_eq!(fan.fan_duty(), 75);
    }

    #[tokio::test]
    async fn missing_sensor_keeps_duty_during_grace() {
        let record = FanCurveRecord {
            sensor_id: Some("late_sensor".to_string()),
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_curve(record));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        engine.tick(&instant_cfg(75)).await;
        engine.tick(&instant_cfg(75)).await;
        assert_eq!(fan.fan_duty(), 20);
    }

    #[tokio::test]
    async fn sensor_reading_restarts_grace() {
        let key = curve_key(&"fan_0".parse().unwrap(), "default");
        let app = Arc::new(AppState::new(Config::default()));
        let engine = FanCurveEngine::new(app);
        engine.expire_sensor_grace(&key);
        engine.control_temp(&key, 40.0, &instant_cfg(75));
        assert!(engine.sensor_missing_within_grace(&key));
    }

    #[tokio::test]
    async fn tick_sets_failsafe_for_non_finite_temperature() {
        let record = FanCurveRecord {
            sensor_id: Some("sensor_0".to_string()),
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_curve(record));
        let sensor = sensor("sensor_0", f64::NAN);
        let app = app_with(vec![fan.clone(), sensor]);
        observe(&app).await;

        let engine = FanCurveEngine::new(app.clone());
        engine.expire_sensor_grace(&curve_key(&"fan_0".parse().unwrap(), "default"));
        engine.tick(&instant_cfg(75)).await;

        assert_eq!(fan.fan_duty(), 75);
        assert_eq!(
            app.cooling.statuses.lock().await[&curve_key(&"fan_0".parse().unwrap(), "default")],
            FanCurveStatus::Ok
        );
        engine.tick(&instant_cfg(75)).await;
        assert_eq!(
            app.cooling.statuses.lock().await[&curve_key(&"fan_0".parse().unwrap(), "default")],
            FanCurveStatus::NoSensor
        );
    }

    #[tokio::test]
    async fn tick_applies_failsafe_when_no_sensor_assigned() {
        let record = FanCurveRecord {
            sensor_id: None,
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_curve(record));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app.clone());
        engine.tick(&instant_cfg(75)).await;
        assert_eq!(fan.fan_duty(), 75);
        assert_eq!(
            app.cooling.statuses.lock().await[&curve_key(&"fan_0".parse().unwrap(), "default")],
            FanCurveStatus::Ok
        );
        engine.tick(&instant_cfg(75)).await;
        let statuses = app.cooling.statuses.lock().await;
        assert_eq!(
            statuses[&curve_key(&"fan_0".parse().unwrap(), "default")],
            FanCurveStatus::NoSensor
        );
    }

    #[tokio::test]
    async fn constant_duty_curve_does_not_need_a_sensor() {
        let record = FanCurveRecord {
            sensor_id: Some("disabled_hwmon_sensor".to_string()),
            points: vec![(0.0, 100.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_curve(record));
        let app = app_with(vec![fan.clone()]);

        FanCurveEngine::new(app).tick(&instant_cfg(75)).await;

        assert_eq!(fan.fan_duty(), 100);
    }

    #[tokio::test]
    async fn failsafe_does_not_write_to_offline_fan() {
        let record = FanCurveRecord {
            sensor_id: None,
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_curve(record).offline());
        let initial_duty = fan.fan_duty();
        let app = app_with(vec![fan.clone()]);

        FanCurveEngine::new(app).tick(&instant_cfg(75)).await;

        assert_eq!(fan.fan_duty(), initial_duty);
    }

    #[tokio::test]
    async fn tick_seeds_default_curve_for_unconfigured_fan() {
        // Fan has no curve pre-loaded — tick should auto-seed one into its slot.
        let fan = Arc::new(fan("fan_0"));
        assert!(
            fan.cooling_state().curve("default").is_none(),
            "starts with no curve"
        );

        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app.clone());
        engine.tick(&instant_cfg(75)).await;

        assert!(
            fan.cooling_state().curve("default").is_some(),
            "fan_0 should have been seeded on the first tick"
        );
    }

    #[tokio::test]
    async fn tick_seeded_curve_has_no_sensor_and_applies_failsafe() {
        let fan = Arc::new(fan("fan_0"));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app.clone());
        engine.tick(&instant_cfg(75)).await;

        assert_eq!(fan.fan_duty(), 75);
        assert_eq!(
            app.cooling.statuses.lock().await[&curve_key(&"fan_0".parse().unwrap(), "default")],
            FanCurveStatus::Ok
        );
        engine.tick(&instant_cfg(75)).await;
        let statuses = app.cooling.statuses.lock().await;
        assert_eq!(
            statuses[&curve_key(&"fan_0".parse().unwrap(), "default")],
            FanCurveStatus::NoSensor
        );
    }

    #[tokio::test]
    async fn tick_does_not_reseed_existing_curve() {
        let custom_record = FanCurveRecord {
            sensor_id: None,
            points: vec![(0.0, 42.0), (100.0, 42.0)],
        };
        let fan = Arc::new(fan("fan_0").with_curve(custom_record));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app.clone());
        engine.tick(&instant_cfg(75)).await;

        // The original custom points should be preserved, not replaced by balanced defaults
        let record = fan
            .cooling_state()
            .curve("default")
            .expect("curve should still be set");
        assert_eq!(
            record.points[0].1, 42.0,
            "existing curve should not be overwritten"
        );
    }

    async fn mark_active_state(
        app: &Arc<AppState>,
        device_id: &str,
        state: halod_shared::types::VisibilityState,
    ) {
        use crate::domain::registry::model::DeviceRecord;
        let mut cfg = app.config.write().await;
        cfg.known_devices.insert(
            device_id.parse().unwrap(),
            DeviceRecord {
                name: device_id.to_string(),
                vendor: "test".into(),
                model: "test".into(),
                active_state: state,
            },
        );
    }

    #[tokio::test]
    async fn tick_skips_disabled_fan_and_does_not_seed_curve() {
        let fan = Arc::new(fan("fan_0"));
        let app = app_with(vec![fan.clone()]);
        mark_active_state(
            &app,
            "fan_0",
            halod_shared::types::VisibilityState::Disabled,
        )
        .await;
        let initial_duty = fan.fan_duty();

        let engine = FanCurveEngine::new(app.clone());
        engine.tick(&instant_cfg(75)).await;

        assert!(
            fan.cooling_state().curve("default").is_none(),
            "disabled fan must not get a default curve seeded"
        );
        assert_eq!(
            fan.fan_duty(),
            initial_duty,
            "disabled fan must not receive a duty write"
        );
        let statuses = app.cooling.statuses.lock().await;
        assert!(
            !statuses.contains_key("fan_0"),
            "disabled fan must not appear in fan_curve_statuses"
        );
    }

    #[tokio::test]
    async fn tick_skips_disabled_channel_and_does_not_seed_curve() {
        let fan = Arc::new(fan("fan_0"));
        let app = app_with(vec![fan.clone()]);
        {
            let mut cfg = app.config.write().await;
            cfg.channel_visibility
                .entry("fan_0".parse().unwrap())
                .or_default()
                .insert(
                    halod_shared::types::ChannelKind::Cooling.key("default"),
                    halod_shared::types::VisibilityState::Disabled,
                );
        }
        let initial_duty = fan.fan_duty();

        FanCurveEngine::new(app.clone())
            .tick(&instant_cfg(75))
            .await;

        assert!(fan.cooling_state().curve("default").is_none());
        assert_eq!(fan.fan_duty(), initial_duty);
        assert!(app.cooling.statuses.lock().await.is_empty());
    }

    #[tokio::test]
    async fn tick_drives_a_hidden_channel() {
        let record = FanCurveRecord {
            sensor_id: Some("sensor_0".to_string()),
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_curve(record));
        let app = app_with(vec![fan.clone(), sensor("sensor_0", 80.0)]);
        {
            let mut cfg = app.config.write().await;
            cfg.channel_visibility
                .entry("fan_0".parse().unwrap())
                .or_default()
                .insert(
                    halod_shared::types::ChannelKind::Cooling.key("default"),
                    halod_shared::types::VisibilityState::Hidden,
                );
        }
        observe(&app).await;

        FanCurveEngine::new(app.clone())
            .tick(&instant_cfg(75))
            .await;

        assert_ne!(
            fan.fan_duty(),
            0,
            "Hidden only hides the channel in the UI; the curve keeps driving it"
        );
    }

    #[tokio::test]
    async fn tick_skips_hidden_fan() {
        let record = FanCurveRecord {
            sensor_id: Some("sensor_0".to_string()),
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_curve(record));
        let sensor = sensor("sensor_0", 80.0);
        let app = app_with(vec![fan.clone(), sensor]);
        mark_active_state(&app, "fan_0", halod_shared::types::VisibilityState::Hidden).await;
        let initial_duty = fan.fan_duty();

        let engine = FanCurveEngine::new(app);
        engine.tick(&instant_cfg(75)).await;

        assert_eq!(
            fan.fan_duty(),
            initial_duty,
            "hidden fan must not receive a duty write"
        );
    }

    #[tokio::test]
    async fn process_fan_reports_no_device_when_fan_device_missing() {
        // Sensor present but the fan device is gone: must not report Ok, and
        // must be NoDevice rather than WriteError (no write was attempted).
        let app = app_with(vec![sensor("s", 50.0)]);
        let engine = FanCurveEngine::new(app.clone());
        observe(&app).await;
        let sensors = app.data_bus.sensors();
        let record = FanCurveRecord {
            sensor_id: Some("s".to_string()),
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let status = engine
            .process_fan(
                &"ghost_fan".parse().unwrap(),
                &record,
                &sensors,
                &instant_cfg(75),
            )
            .await;
        assert_eq!(status, FanCurveStatus::NoDevice);
    }

    #[tokio::test]
    async fn process_fan_skips_an_offline_device() {
        // An offline fan (e.g. an integration whose server dropped) is present
        // but unreachable: no duty write, and reported as NoDevice so the engine
        // stops hammering the dead socket.
        let record = FanCurveRecord {
            sensor_id: Some("sensor_0".to_string()),
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_curve(record.clone()).offline());
        let sensor = sensor("sensor_0", 80.0);
        let app = app_with(vec![fan.clone(), sensor]);
        let initial_duty = fan.fan_duty();
        let engine = FanCurveEngine::new(app.clone());
        observe(&app).await;
        let sensors = app.data_bus.sensors();

        let status = engine
            .process_fan(
                &"fan_0".parse().unwrap(),
                &record,
                &sensors,
                &instant_cfg(75),
            )
            .await;

        assert_eq!(status, FanCurveStatus::NoDevice);
        assert_eq!(
            fan.fan_duty(),
            initial_duty,
            "an offline fan must not receive a duty write"
        );
    }

    #[tokio::test]
    async fn check_stall_returns_ok_when_fan_is_spinning() {
        let record = FanCurveRecord {
            sensor_id: Some("s".to_string()),
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_curve(record));
        // rpm defaults to 1000 — fan is spinning
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        let device: Arc<dyn crate::domain::device::Device> = fan;
        let status = engine.check_stall("fan_0", &device, 50.0).await;
        assert_eq!(status, FanCurveStatus::Ok);
    }

    #[tokio::test]
    async fn check_stall_returns_ok_during_grace_period() {
        let record = FanCurveRecord {
            sensor_id: Some("s".to_string()),
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_fan_rpm(0).with_curve(record));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        let device: Arc<dyn crate::domain::device::Device> = fan;
        // Stall just started — within 10 s grace period
        let status = engine.check_stall("fan_0", &device, 50.0).await;
        assert_eq!(status, FanCurveStatus::Ok);
    }

    #[tokio::test]
    async fn check_stall_returns_fan_stalled_after_grace_period() {
        let record = FanCurveRecord {
            sensor_id: Some("s".to_string()),
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_fan_rpm(0).with_curve(record));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        engine.seed_stall(
            "fan_0",
            tokio::time::Instant::now() - std::time::Duration::from_secs(15),
            false,
        );
        let device: Arc<dyn crate::domain::device::Device> = fan;
        let status = engine.check_stall("fan_0", &device, 50.0).await;
        assert_eq!(status, FanCurveStatus::FanStalled);
    }

    #[tokio::test]
    async fn check_stall_returns_ok_when_duty_below_threshold() {
        let record = FanCurveRecord {
            sensor_id: Some("s".to_string()),
            points: vec![(0.0, 10.0), (100.0, 10.0)],
        };
        let fan = Arc::new(fan("fan_0").with_fan_rpm(0).with_curve(record));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        engine.seed_stall(
            "fan_0",
            tokio::time::Instant::now() - std::time::Duration::from_secs(15),
            false,
        );
        let device: Arc<dyn crate::domain::device::Device> = fan;
        // target = 10% ≤ 20% → not considered a stall
        let status = engine.check_stall("fan_0", &device, 10.0).await;
        assert_eq!(status, FanCurveStatus::Ok);
        assert!(engine.per_fan.lock()["fan_0"].stall.is_none());
    }

    #[tokio::test]
    async fn check_stall_notifies_only_once_per_episode() {
        let record = FanCurveRecord {
            sensor_id: Some("s".to_string()),
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_fan_rpm(0).with_curve(record));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        engine.seed_stall(
            "fan_0",
            tokio::time::Instant::now() - std::time::Duration::from_secs(15),
            true, // already notified
        );
        let device: Arc<dyn crate::domain::device::Device> = fan;
        let status = engine.check_stall("fan_0", &device, 50.0).await;
        assert_eq!(status, FanCurveStatus::FanStalled);
        // notified flag must stay true
        assert!(
            engine.per_fan.lock()["fan_0"]
                .stall
                .as_ref()
                .unwrap()
                .notified
        );
    }

    #[tokio::test]
    async fn check_stall_clears_when_fan_recovers() {
        let record = FanCurveRecord {
            sensor_id: Some("s".to_string()),
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_curve(record));
        // rpm = 1000 (spinning)
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        engine.seed_stall(
            "fan_0",
            tokio::time::Instant::now() - std::time::Duration::from_secs(15),
            true,
        );
        let device: Arc<dyn crate::domain::device::Device> = fan;
        let status = engine.check_stall("fan_0", &device, 50.0).await;
        assert_eq!(status, FanCurveStatus::Ok);
        assert!(engine.per_fan.lock()["fan_0"].stall.is_none());
    }

    #[tokio::test]
    async fn check_stall_target_at_threshold_is_not_a_stall() {
        // Exactly DUTY_THRESHOLD (20%) is not a stall (`> 20.0` is strict): even a
        // long-stalled fan returns Ok and clears tracking. Pins `>` against `>=`.
        let record = FanCurveRecord {
            sensor_id: Some("s".to_string()),
            points: vec![(0.0, 20.0), (100.0, 20.0)],
        };
        let fan = Arc::new(fan("fan_0").with_fan_rpm(0).with_curve(record));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        engine.seed_stall(
            "fan_0",
            tokio::time::Instant::now() - std::time::Duration::from_secs(15),
            false,
        );
        let device: Arc<dyn crate::domain::device::Device> = fan;
        let status = engine.check_stall("fan_0", &device, 20.0).await;
        assert_eq!(status, FanCurveStatus::Ok);
        assert!(engine.per_fan.lock()["fan_0"].stall.is_none());
    }

    #[tokio::test]
    async fn check_stall_sets_notified_flag_after_grace_period() {
        // Past the grace period a not-yet-notified stall fires once and sets
        // `notified`. Pins `elapsed >= STALL_SECS && !entry.notified`.
        let record = FanCurveRecord {
            sensor_id: Some("s".to_string()),
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_fan_rpm(0).with_curve(record));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        engine.seed_stall(
            "fan_0",
            tokio::time::Instant::now() - std::time::Duration::from_secs(15),
            false,
        );
        let device: Arc<dyn crate::domain::device::Device> = fan;
        let _ = engine.check_stall("fan_0", &device, 50.0).await;
        assert!(
            engine.per_fan.lock()["fan_0"]
                .stall
                .as_ref()
                .unwrap()
                .notified,
            "crossing the grace period must fire the notification and set the flag"
        );
    }

    #[tokio::test]
    async fn check_stall_does_not_notify_within_grace_period() {
        // Within the grace period nothing fires and `notified` stays false.
        // Pins the `&&` against `||`.
        let record = FanCurveRecord {
            sensor_id: Some("s".to_string()),
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let fan = Arc::new(fan("fan_0").with_fan_rpm(0).with_curve(record)); // fresh stall, elapsed ≈ 0
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        let device: Arc<dyn crate::domain::device::Device> = fan;
        let status = engine.check_stall("fan_0", &device, 50.0).await;
        assert_eq!(status, FanCurveStatus::Ok);
        assert!(
            !engine.per_fan.lock()["fan_0"]
                .stall
                .as_ref()
                .unwrap()
                .notified,
            "must not notify during the grace period"
        );
    }

    #[tokio::test]
    async fn probe_of_spinning_fan_is_connected() {
        let fan = Arc::new(fan("fan_0")); // rpm 1000, duty 20
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        let device: Arc<dyn crate::domain::device::Device> = fan.clone();
        assert_eq!(
            engine
                .probe_presence(&"fan_0".parse().unwrap(), &device)
                .await,
            Presence::Connected
        );
        assert_eq!(fan.fan_duty(), 20, "a spinning fan is never probed");
    }

    #[tokio::test]
    async fn probe_drives_full_duty_when_header_reads_zero() {
        let fan = Arc::new(fan("fan_0").with_fan_rpm(0));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        let device: Arc<dyn crate::domain::device::Device> = fan.clone();
        assert_eq!(
            engine
                .probe_presence(&"fan_0".parse().unwrap(), &device)
                .await,
            Presence::Probing
        );
        assert_eq!(
            fan.fan_duty(),
            100,
            "a stopped header is driven to full duty to test for a fan"
        );
    }

    #[tokio::test]
    async fn probe_concludes_absent_after_timeout_and_restores_duty() {
        let fan = Arc::new(fan("fan_0").with_fan_rpm(0).with_fan_duty(100));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        engine.seed_presence(
            &"fan_0".parse().unwrap(),
            Presence::Probing,
            Some(ProbeState {
                saved_duty: 20,
                started: tokio::time::Instant::now() - std::time::Duration::from_secs(5),
            }),
        );
        let device: Arc<dyn crate::domain::device::Device> = fan.clone();
        assert_eq!(
            engine
                .probe_presence(&"fan_0".parse().unwrap(), &device)
                .await,
            Presence::Absent
        );
        assert_eq!(fan.fan_duty(), 20, "probe restores the pre-probe duty");
    }

    #[tokio::test]
    async fn probe_concludes_connected_when_fan_spins_up() {
        let fan = Arc::new(fan("fan_0").with_fan_rpm(400).with_fan_duty(100));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        engine.seed_presence(
            &"fan_0".parse().unwrap(),
            Presence::Probing,
            Some(ProbeState {
                saved_duty: 30,
                started: tokio::time::Instant::now(),
            }),
        );
        let device: Arc<dyn crate::domain::device::Device> = fan.clone();
        assert_eq!(
            engine
                .probe_presence(&"fan_0".parse().unwrap(), &device)
                .await,
            Presence::Connected
        );
        assert_eq!(
            fan.fan_duty(),
            30,
            "probe restores duty once a fan is found"
        );
    }

    #[tokio::test]
    async fn absent_fan_reconnects_when_rpm_returns() {
        let fan = Arc::new(fan("fan_0").with_fan_rpm(800));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        engine.seed_presence(&"fan_0".parse().unwrap(), Presence::Absent, None);
        let device: Arc<dyn crate::domain::device::Device> = fan.clone();
        assert_eq!(
            engine
                .probe_presence(&"fan_0".parse().unwrap(), &device)
                .await,
            Presence::Connected
        );
    }

    #[tokio::test]
    async fn absent_fan_stays_absent_while_zero() {
        let fan = Arc::new(fan("fan_0").with_fan_rpm(0));
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app);
        engine.seed_presence(&"fan_0".parse().unwrap(), Presence::Absent, None);
        let device: Arc<dyn crate::domain::device::Device> = fan.clone();
        assert_eq!(
            engine
                .probe_presence(&"fan_0".parse().unwrap(), &device)
                .await,
            Presence::Absent
        );
    }

    #[tokio::test]
    async fn tick_keeps_driving_a_header_judged_absent() {
        let fan = Arc::new(
            fan("fan_0")
                .with_fan_rpm(0)
                .with_fan_duty(0)
                .with_curve(flat_curve(60.0)),
        );
        let app = app_with(vec![fan.clone()]);
        let engine = FanCurveEngine::new(app.clone());
        let key = curve_key(&"fan_0".parse().unwrap(), "default");
        engine.seed_presence(&"fan_0".parse().unwrap(), Presence::Absent, None);

        engine.tick(&instant_cfg(75)).await;

        assert_eq!(fan.fan_duty(), 60);
        assert!(
            engine.per_fan.lock()[&key].stall.is_none(),
            "an empty header is not a stalled fan"
        );
        assert_eq!(
            app.cooling.statuses.lock().await[&key],
            FanCurveStatus::Disconnected
        );
    }

    fn flat_curve(duty: f32) -> FanCurveRecord {
        FanCurveRecord {
            sensor_id: None,
            points: vec![(0.0, duty), (100.0, duty)],
        }
    }

    #[tokio::test(start_paused = true)]
    async fn spin_down_is_rate_limited_while_spin_up_is_instant() {
        let cfg = CoolingConfig {
            fan_ramp_up_pct_per_s: 0.0,
            fan_ramp_down_pct_per_s: 5.0,
            fan_curve_tick_ms: 2000,
            ..Default::default()
        };
        let down = Arc::new(fan("fan_0").with_fan_duty(100).with_curve(flat_curve(30.0)));
        let up = Arc::new(fan("fan_1").with_fan_duty(20).with_curve(flat_curve(80.0)));
        let engine = FanCurveEngine::new(app_with(vec![down.clone(), up.clone()]));

        engine.tick(&cfg).await;
        assert_eq!(down.fan_duty(), 90);
        assert_eq!(up.fan_duty(), 80);

        tokio::time::advance(Duration::from_secs(4)).await;
        engine.tick(&cfg).await;
        assert_eq!(down.fan_duty(), 70);

        tokio::time::advance(Duration::from_secs(60)).await;
        engine.tick(&cfg).await;
        assert_eq!(down.fan_duty(), 30);
    }

    #[tokio::test(start_paused = true)]
    async fn flat_sensor_past_stale_window_reports_malfunction_and_failsafe() {
        let cfg = CoolingConfig {
            fan_sensor_stale_secs: 10.0,
            ..instant_cfg(75)
        };
        let record = FanCurveRecord {
            sensor_id: Some("sensor_0".to_string()),
            points: vec![(0.0, 30.0), (100.0, 30.0 + 1.0)],
        };
        let fan = Arc::new(fan("fan_0").with_curve(record));
        let app = app_with(vec![fan.clone(), sensor("sensor_0", 40.0)]);
        observe(&app).await;
        let engine = FanCurveEngine::new(app.clone());
        let key = curve_key(&"fan_0".parse().unwrap(), "default");

        engine.tick(&cfg).await;
        assert_eq!(app.cooling.statuses.lock().await[&key], FanCurveStatus::Ok);

        tokio::time::advance(Duration::from_secs(11)).await;
        observe(&app).await;
        engine.tick(&cfg).await;
        assert_eq!(fan.fan_duty(), 75);
        assert_eq!(
            app.cooling.statuses.lock().await[&key],
            FanCurveStatus::SensorMalfunction
        );
    }

    #[test]
    fn sensor_stale_tracks_flat_values_only() {
        let t0 = Instant::now();
        let window = Duration::from_secs(10);
        let later = t0 + Duration::from_secs(11);
        let (mark, stale) = sensor_stale(None, t0, 40.0, window);
        assert!(!stale);
        assert!(sensor_stale(Some(mark), later, 40.0, window).1);
        assert!(!sensor_stale(Some(mark), later, 41.0, window).1);
        assert!(!sensor_stale(Some(mark), later, 40.0, Duration::ZERO).1);
    }

    #[test]
    fn smoothing_drops_samples_older_than_the_window() {
        let t0 = Instant::now();
        let window = Duration::from_secs(5);
        let mut samples = VecDeque::new();
        smoothed_temp(&mut samples, t0, window, 90.0);
        assert_eq!(
            smoothed_temp(&mut samples, t0 + Duration::from_secs(1), window, 50.0),
            70.0
        );
        assert_eq!(
            smoothed_temp(&mut samples, t0 + Duration::from_secs(7), window, 50.0),
            50.0
        );
        assert_eq!(smoothed_temp(&mut samples, t0, Duration::ZERO, 33.0), 33.0);
        assert!(samples.is_empty());
    }

    fn pump(record: FanCurveRecord) -> Arc<MockDevice> {
        Arc::new(
            MockDevice::new("pump_0")
                .with_pump()
                .with_fan_duty(50)
                .with_curve(record),
        )
    }

    #[tokio::test]
    async fn tick_applies_duty_to_pump_device() {
        let record = FanCurveRecord {
            sensor_id: Some("sensor_0".to_string()),
            points: vec![(0.0, 30.0), (100.0, 100.0)],
        };
        let pump = pump(record);
        let app = app_with(vec![pump.clone(), sensor("sensor_0", 50.0)]);
        observe(&app).await;
        let engine = FanCurveEngine::new(app);
        engine.tick(&instant_cfg(75)).await;
        assert_ne!(pump.fan_duty(), 50, "pump duty should have been updated");
    }

    #[tokio::test]
    async fn check_stall_skips_for_pump_without_rpm() {
        let record = FanCurveRecord {
            sensor_id: Some("s".to_string()),
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let pump = pump(record);
        let app = app_with(vec![pump.clone()]);
        let engine = FanCurveEngine::new(app);
        let device: Arc<dyn crate::domain::device::Device> = pump;
        let status = engine.check_stall("pump_0", &device, 60.0).await;
        assert_eq!(
            status,
            FanCurveStatus::Ok,
            "pump with no RPM skips stall check"
        );
    }

    #[tokio::test]
    async fn tachless_header_is_always_connected_and_never_probed() {
        let record = FanCurveRecord {
            sensor_id: None,
            points: vec![(0.0, 50.0), (100.0, 100.0)],
        };
        let pump = pump(record);
        let app = app_with(vec![pump.clone()]);
        let engine = FanCurveEngine::new(app);
        let device: Arc<dyn crate::domain::device::Device> = pump.clone();
        let presence = engine
            .advance_presence(
                &curve_key(&"pump_0".parse().unwrap(), "pump"),
                &device,
                "pump",
            )
            .await;
        assert_eq!(presence, Presence::Connected);
        assert_eq!(pump.fan_duty(), 50, "a tach-less header is never probed");
    }
}

#[cfg(test)]
mod prop_tests {
    use super::{hysteresis_temp, interpolate, ramp_toward, smoothed_temp};
    use proptest::prelude::*;
    use std::collections::VecDeque;
    use std::time::Duration;
    use tokio::time::Instant;

    /// Non-empty curve with strictly ascending temperatures and duties in
    /// `[0, 100]`. Accumulates positive gaps so temps strictly increase without
    /// relying on float sort stability.
    fn ascending_curve() -> impl Strategy<Value = Vec<(f32, f32)>> {
        prop::collection::vec((0.5f32..20.0, 0.0f32..100.0), 1..8).prop_map(|gaps| {
            let mut temp = -20.0f32;
            gaps.into_iter()
                .map(|(gap, duty)| {
                    temp += gap;
                    (temp, duty)
                })
                .collect()
        })
    }

    proptest! {
        /// `interpolate` never produces NaN/inf and stays within the curve's
        /// min/max duty — it only blends or clamps, never extrapolates.
        #[test]
        fn interpolate_stays_within_curve_duty_bounds(
            curve in ascending_curve(),
            temp in -100.0f32..200.0,
        ) {
            let out = interpolate(&curve, temp);
            prop_assert!(out.is_finite());
            let min = curve.iter().map(|p| p.1).fold(f32::MAX, f32::min);
            let max = curve.iter().map(|p| p.1).fold(f32::MIN, f32::max);
            prop_assert!(out >= min - 1e-3 && out <= max + 1e-3, "{out} not in [{min}, {max}]");
        }

        /// Below the first control temperature the duty is pinned to the first
        /// point; above the last it is pinned to the last point.
        #[test]
        fn interpolate_clamps_outside_range(curve in ascending_curve()) {
            let first = *curve.first().unwrap();
            let last = *curve.last().unwrap();
            prop_assert_eq!(interpolate(&curve, first.0 - 10.0), first.1);
            prop_assert_eq!(interpolate(&curve, last.0 + 10.0), last.1);
        }

        /// A non-decreasing curve yields a non-decreasing duty: hotter never
        /// produces a lower duty. The core safety property of the cooling curve.
        #[test]
        fn interpolate_is_monotonic_for_monotonic_curves(
            curve in ascending_curve(),
            t1 in -100.0f32..200.0,
            t2 in -100.0f32..200.0,
        ) {
            // Force the duties non-decreasing along the (already-ascending) temps.
            let mut mono = curve;
            let mut running = 0.0f32;
            for p in mono.iter_mut() {
                running = running.max(p.1);
                p.1 = running;
            }
            let (lo, hi) = if t1 <= t2 { (t1, t2) } else { (t2, t1) };
            prop_assert!(interpolate(&mono, lo) <= interpolate(&mono, hi) + 1e-3);
        }

        /// Downward hysteresis only holds a higher previous value within the band;
        /// rising temperatures always pass through immediately.
        #[test]
        fn hysteresis_holds_within_band_only(
            last in -50.0f32..150.0,
            current in -50.0f32..150.0,
            band in 0.0f32..20.0,
        ) {
            let out = hysteresis_temp(Some(last), current, band);
            if current >= last {
                prop_assert_eq!(out, current, "rising temps pass through");
            } else if current > last - band {
                prop_assert_eq!(out, last, "small drop holds the previous temp");
            } else {
                prop_assert_eq!(out, current, "drop beyond the band tracks immediately");
            }
        }
            #[test]
        fn ramp_lands_between_origin_and_target(
            origin in 0.0f32..100.0,
            target in 0.0f32..100.0,
            up in 0.0f32..100.0,
            down in 0.0f32..100.0,
            dt in 0.0f32..10.0,
        ) {
            let out = ramp_toward(Some(origin), target, up, down, dt);
            let (lo, hi) = (origin.min(target), origin.max(target));
            prop_assert!(out >= lo - 1e-3 && out <= hi + 1e-3, "{out} not in [{lo}, {hi}]");
        }

        #[test]
        fn unlimited_ramp_reaches_target(origin in 0.0f32..100.0, target in 0.0f32..100.0, dt in 0.0f32..10.0) {
            prop_assert_eq!(ramp_toward(Some(origin), target, 0.0, 0.0, dt), target);
        }

        #[test]
        fn longer_elapsed_time_never_moves_less(
            origin in 0.0f32..100.0,
            target in 0.0f32..100.0,
            rate in 0.1f32..100.0,
            dt1 in 0.0f32..10.0,
            dt2 in 0.0f32..10.0,
        ) {
            let (short, long) = (dt1.min(dt2), dt1.max(dt2));
            let moved = |dt| (ramp_toward(Some(origin), target, rate, rate, dt) - origin).abs();
            prop_assert!(moved(short) <= moved(long) + 1e-3);
        }

        #[test]
        fn smoothed_temp_stays_within_sample_range(values in prop::collection::vec(-50.0f32..150.0, 1..20)) {
            let start = Instant::now();
            let mut samples = VecDeque::new();
            let mut out = 0.0;
            for (i, v) in values.iter().enumerate() {
                out = smoothed_temp(&mut samples, start + Duration::from_secs(i as u64), Duration::from_secs(60), *v);
            }
            let min = values.iter().copied().fold(f32::MAX, f32::min);
            let max = values.iter().copied().fold(f32::MIN, f32::max);
            prop_assert!(out >= min - 1e-3 && out <= max + 1e-3);
        }
    }
}
