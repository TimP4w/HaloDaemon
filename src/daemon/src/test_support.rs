// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(test)]
//! Shared mock device + builders for unit tests. Test-only.

use std::path::{Path, PathBuf};

use crate::application::state::AppState;
use crate::config::Config;
use crate::domain::cooling::model::FanCurveRecord;
use crate::domain::device::chain::{
    ChannelDescriptor, LightingDivisionAdapter, LightingDivisionHost,
};
use crate::domain::device::OnboardProfilesCapability;
use crate::domain::device::{
    ActionCapability, BooleanCapability, CapabilityRef, ChoiceCapability, ChoiceStateCache,
    Controller, CoolingCapability, CoolingStateSlot, Device, DpiCapability, EqualizerCapability,
    KeyRemapCapability, KeyboardLayoutCapability, KeyboardLayoutSlot, LcdCapability, LcdStateSlot,
    LightingCapability, LightingStateSlot, PairingCapability, RangeCapability, RangeStateCache,
    SensorCapability, VisibilitySlot,
};
use crate::domain::lcd::engine::{video::VideoEngine, LcdEngine};
use crate::domain::plugin;
use crate::domain::registry::identity::{DeviceIdentity, DeviceOrigin};
use anyhow::Result;
use async_trait::async_trait;
use halod_shared::ids::{DeviceId, PluginId};
use halod_shared::types::{
    Boolean, ButtonDescriptor, ButtonMapping, ConnectionType, CoolingChannel, CoolingChannelKind,
    DpiMode, DpiStatus, EqBand, Equalizer, KeyRemapStatus, LcdDescriptor, LightingDescriptor,
    LightingState, ScreenShape, Sensor, SensorType, SensorUnit, WriteRateStatus,
};
use parking_lot::Mutex;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};

/// Process-wide mutex for tests that mutate `HALOD_CONFIG_DIR`.
/// All such tests MUST acquire this before setting or removing the variable;
/// they are spread across multiple modules so a single shared lock is required.
pub static HALOD_CONFIG_DIR_LOCK: Mutex<()> = Mutex::new(());

pub fn app_with(devices: Vec<Arc<dyn Device>>) -> Arc<AppState> {
    let app = Arc::new(AppState::new(Config::default()));
    *app.device_registry.try_write().unwrap() = devices;
    app
}

pub fn install_lcd_engine(app: &Arc<AppState>) -> Arc<LcdEngine> {
    let engine = LcdEngine::new(Arc::clone(app));
    app.lcd.set_engine(
        Arc::clone(&engine),
        VideoEngine::new(Arc::clone(app), engine.frame_sender()),
    );
    engine
}

type ScriptedResync = Result<(Vec<Arc<dyn Device>>, Vec<DeviceId>)>;

struct MockChainAdapter {
    parent_id: DeviceId,
    channels: Vec<ChannelDescriptor>,
}

#[async_trait]
impl LightingDivisionAdapter for MockChainAdapter {
    fn parent_id(&self) -> DeviceId {
        self.parent_id.clone()
    }
    fn channels(&self) -> Vec<ChannelDescriptor> {
        self.channels.clone()
    }
    async fn write_divided_frame(&self, _: &str, _: &[u8]) -> Result<()> {
        Ok(())
    }
}

/// Run an async test closure with a temporary `HALOD_CONFIG_DIR`. Holds the
/// process-wide lock across the awaited body so no other test can overwrite the
/// env var concurrently.
#[allow(clippy::await_holding_lock)]
pub async fn with_tmp_config<F, Fut>(f: F)
where
    F: FnOnce(Arc<crate::application::state::AppState>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let _guard = HALOD_CONFIG_DIR_LOCK.lock();
    let tmp = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("HALOD_CONFIG_DIR", tmp.path()) };
    f(Arc::new(crate::application::state::AppState::new(
        Config::default(),
    )))
    .await;
    unsafe { std::env::remove_var("HALOD_CONFIG_DIR") };
}

/// RAII form of [`with_tmp_config`] for tests that build their own `AppState`
/// (custom `Config`): points `HALOD_CONFIG_DIR` at a fresh tempdir under the
/// shared lock and restores it on drop, so a `request_config_save()` inside the
/// test never touches the real `~/.config/halod`. Bind it for the whole test.
pub struct TmpConfigDir {
    dir: tempfile::TempDir,
    _guard: parking_lot::MutexGuard<'static, ()>,
}

impl TmpConfigDir {
    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}

pub fn write_plugin_package(root: &Path, id: &str, version: &str, api: &str) -> PathBuf {
    let package = root.join(id);
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(
        package.join("plugin.yaml"),
        format!("id: {id}\nversion: {version}\napi: \"{api}\"\ntype: integration\ntransports:\n  command:\n    commands: [nvidia-smi]\n"),
    )
    .unwrap();
    std::fs::write(package.join("main.lua"), "return {}\n").unwrap();
    package
}

pub fn tmp_config_dir() -> TmpConfigDir {
    let guard = HALOD_CONFIG_DIR_LOCK.lock();
    let dir = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("HALOD_CONFIG_DIR", dir.path()) };
    TmpConfigDir { dir, _guard: guard }
}

impl Drop for TmpConfigDir {
    fn drop(&mut self) {
        unsafe { std::env::remove_var("HALOD_CONFIG_DIR") };
    }
}

#[derive(Debug)]
pub enum InitBehavior {
    OkTrue,
    OkFalse,
    Err,
    /// Panics — asserts that initialize() is never called (e.g. disabled devices).
    Panic,
}

pub struct MockDevice {
    pub id: DeviceId,
    pub name: String,
    pub vendor: String,
    pub model: String,
    pub visibility: VisibilitySlot,
    /// `Some` when the device opts into runtime keyboard-layout selection.
    pub keyboard_layout: Option<KeyboardLayoutSlot>,
    /// Use builder methods (`ok_false`, `fail`, `init_panics`).
    init_behavior: InitBehavior,
    /// Set to `true` by the default `load_state()` override when tracking is enabled.
    pub load_called: Arc<AtomicBool>,
    /// Set to `true` by `initialize()`, for tests distinguishing a re-init from
    /// a plain state restore.
    pub init_called: Arc<AtomicBool>,
    /// Set to `true` by `close()`, for tests asserting a device was torn down.
    pub closed: Arc<AtomicBool>,
    /// Backs `Device::is_live`. Defaults to live; flip via `.offline()` or the
    /// shared `Arc` to exercise engine liveness gating.
    pub live: Arc<AtomicBool>,
    /// Owning plugin id when this device stands in for an integration root
    /// (see `Device::integration_id`). `None` for a normal device.
    pub integration_id: Option<PluginId>,
    /// Owning plugin id for scoped teardown (see `Device::owning_plugin_id`).
    /// `None` for a normal built-in host device.
    pub owning_plugin_id: Option<PluginId>,
    pub identity: Option<(DeviceIdentity, DeviceOrigin)>,
    /// Remaining capability writes to refuse; see `refusing_writes`.
    pub refusals: Arc<AtomicUsize>,
    // Capability slots — `None` means the capability is absent.
    pub fan: Option<CoolingStateSlot>,
    /// RPM reported by the cooling channel; `None` (the default) means "no tachometer".
    pub fan_rpm: Option<u32>,
    pub fan_duty: Mutex<u8>,
    pub pump: bool,
    pub rgb: Option<LightingStateSlot>,
    /// Number of `LightingCapability::apply` calls, for tests asserting a specific
    /// call count (e.g. the leaving-engine-mode drain re-apply).
    pub rgb_apply_count: Arc<AtomicUsize>,
    /// Capability write order, appended by the hardware-writing entry points, so
    /// tests can assert the sequence a state restore drives.
    pub write_order: Arc<Mutex<Vec<&'static str>>>,
    pub lcd: Option<LcdStateSlot>,
    pub lcd_stream_ok: bool,
    pub onboard_read_only_slots: Vec<u16>,
    pub onboard_active_slot: Option<Mutex<Option<u16>>>,
    pub choice: Option<ChoiceStateCache>,
    pub range: Option<RangeStateCache>,
    pub booleans: Option<Vec<Boolean>>,
    pub bool_last_set: Option<Mutex<Option<(String, bool)>>>,
    pub action_last_key: Option<Mutex<Option<String>>>,
    pub dpi_last_steps: Option<Mutex<Option<Vec<u16>>>>,
    /// Tracks the last value passed to `set_dpi_direct`. Also used as the live
    /// `current_dpi` returned by `dpi_status()` once set.
    pub dpi_direct_last: Option<Mutex<Option<u16>>>,
    /// Initial `current_dpi` returned by `dpi_status()` before any `set_dpi_direct` call.
    pub dpi_initial: Option<u16>,
    pub choice_last_set: Option<Mutex<Option<(String, usize)>>>,
    /// Whether each capability write saw a speculative-restore scope.
    pub restore_scoped: Arc<Mutex<Vec<bool>>>,
    pub range_last_set: Option<Mutex<Option<(String, i32)>>>,
    /// Tracks the last `set_button_mapping` call when key_remap is enabled.
    pub key_remap_last_mapping: Option<Mutex<Option<ButtonMapping>>>,
    /// Mappings returned by `get_key_remap_status`. Set via `with_key_remap_mappings`.
    pub key_remap_mappings: Vec<ButtonMapping>,
    /// Every `set_layer_shift` notification, in order.
    pub layer_shift_calls: Mutex<Vec<bool>>,
    // Sensor capability
    pub sensors: Option<Mutex<Vec<Sensor>>>,
    // Equalizer capability
    pub eq_state: Option<Mutex<Equalizer>>,
    pub eq_last_preset: Option<Mutex<Option<usize>>>,
    pub eq_last_bands: Option<Mutex<Option<Vec<f32>>>>,
    pub calls: Mutex<Vec<String>>,
    pub pairing: bool,
    pub controller: bool,
    pub resync: Mutex<Option<ScriptedResync>>,
    pub unrecoverable: AtomicBool,
    pub chain: Option<Arc<LightingDivisionHost>>,
    pub external_name: bool,
    pub write_rate: Option<WriteRateStatus>,
    pub connection_type: Option<ConnectionType>,
    pub usb_location: Option<crate::domain::device::UsbLocation>,
}

impl MockDevice {
    /// Minimal device with no capabilities. `id` is the device id; sensible
    /// string defaults fill the rest.
    pub fn new(id: &str) -> Self {
        Self {
            id: id.parse().unwrap(),
            name: "mock".to_string(),
            vendor: "mock".to_string(),
            model: "mock".to_string(),
            visibility: VisibilitySlot::default(),
            keyboard_layout: None,
            init_behavior: InitBehavior::OkTrue,
            load_called: Arc::new(AtomicBool::new(false)),
            init_called: Arc::new(AtomicBool::new(false)),
            closed: Arc::new(AtomicBool::new(false)),
            live: Arc::new(AtomicBool::new(true)),
            integration_id: None,
            owning_plugin_id: None,
            identity: None,
            refusals: Arc::new(AtomicUsize::new(0)),
            fan: None,
            fan_rpm: None,
            fan_duty: Mutex::new(0),
            pump: false,
            rgb: None,
            rgb_apply_count: Arc::new(AtomicUsize::new(0)),
            write_order: Arc::new(Mutex::new(Vec::new())),
            lcd: None,
            lcd_stream_ok: false,
            onboard_read_only_slots: vec![],
            onboard_active_slot: None,
            choice: None,
            range: None,
            booleans: None,
            bool_last_set: None,
            action_last_key: None,
            dpi_last_steps: None,
            dpi_direct_last: None,
            dpi_initial: None,
            choice_last_set: None,
            restore_scoped: Arc::default(),
            range_last_set: None,
            key_remap_last_mapping: None,
            key_remap_mappings: Vec::new(),
            layer_shift_calls: Mutex::new(Vec::new()),
            sensors: None,
            eq_state: None,
            eq_last_preset: None,
            eq_last_bands: None,
            calls: Mutex::default(),
            pairing: false,
            controller: false,
            resync: Mutex::new(None),
            unrecoverable: AtomicBool::new(false),
            chain: None,
            external_name: false,
            write_rate: None,
            connection_type: None,
            usb_location: None,
        }
    }

    pub fn with_fan_duty(self, duty: u8) -> Self {
        *self.fan_duty.lock() = duty;
        self.with_fan()
    }

    pub fn with_pump(mut self) -> Self {
        self.pump = true;
        self.with_fan()
    }

    pub fn with_curve(self, record: FanCurveRecord) -> Self {
        let this = self.with_fan();
        let channel = this.cooling_channels().remove(0).id;
        this.cooling_state().set_curve(channel, record);
        this
    }

    pub fn fan_duty(&self) -> u8 {
        *self.fan_duty.lock()
    }

    pub fn with_temp(self, sensor_id: &str, value: f64) -> Self {
        self.with_sensor(vec![Sensor {
            id: sensor_id.to_string(),
            name: sensor_id.to_string(),
            value,
            unit: SensorUnit::Celsius,
            sensor_type: SensorType::Temperature,
        }])
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
    }

    fn record_call(&self, call: String) {
        self.calls.lock().push(call);
    }

    pub fn with_pairing(mut self) -> Self {
        self.pairing = true;
        self
    }

    pub fn with_controller(mut self) -> Self {
        self.controller = true;
        self
    }

    pub fn script_resync(&self, result: ScriptedResync) {
        *self.resync.lock() = Some(result);
    }

    pub fn with_chain(mut self, channels: Vec<ChannelDescriptor>) -> Self {
        self.chain = Some(LightingDivisionHost::new(Arc::new(MockChainAdapter {
            parent_id: self.id.clone(),
            channels,
        })));
        self
    }

    pub fn with_external_name(mut self) -> Self {
        self.external_name = true;
        self
    }

    pub fn with_write_rate(mut self, status: WriteRateStatus) -> Self {
        self.write_rate = Some(status);
        self
    }

    pub fn with_usb_location(mut self, location: crate::domain::device::UsbLocation) -> Self {
        self.usb_location = Some(location);
        self
    }

    pub fn with_connection_type(mut self, connection_type: ConnectionType) -> Self {
        self.connection_type = Some(connection_type);
        self
    }

    /// Refuse the next `n` capability writes, standing in for a device whose
    /// link is not awake yet: it acknowledges nothing and the write times out.
    pub fn refusing_writes(self, n: usize) -> Self {
        self.refusals.store(n, Ordering::SeqCst);
        self
    }

    pub fn ok_false(mut self) -> Self {
        self.init_behavior = InitBehavior::OkFalse;
        self
    }

    pub fn fail(mut self) -> Self {
        self.init_behavior = InitBehavior::Err;
        self
    }

    /// Make `initialize()` panic — asserts it is never called.
    pub fn init_panics(mut self) -> Self {
        self.init_behavior = InitBehavior::Panic;
        self
    }

    pub fn with_name(mut self, name: &str) -> Self {
        self.name = name.to_string();
        self
    }

    pub fn with_vendor(mut self, vendor: &str) -> Self {
        self.vendor = vendor.to_string();
        self
    }

    pub fn with_model(mut self, model: &str) -> Self {
        self.model = model.to_string();
        self
    }

    /// Stand in for an integration root owned by plugin `id` (see
    /// `Device::integration_id`).
    pub fn with_integration_id(mut self, id: &str) -> Self {
        self.integration_id = Some(id.parse().unwrap());
        self
    }

    /// Stand in for a device owned by plugin `id` for scoped teardown
    /// (see `Device::owning_plugin_id`).
    pub fn with_owning_plugin_id(mut self, id: &str) -> Self {
        self.owning_plugin_id = Some(id.parse().unwrap());
        self
    }

    pub fn with_identity(mut self, identity: DeviceIdentity, origin: DeviceOrigin) -> Self {
        self.identity = Some((identity, origin));
        self
    }

    /// Start the device offline (`is_live() == false`), for engine liveness-gating tests.
    pub fn offline(self) -> Self {
        self.live.store(false, Ordering::SeqCst);
        self
    }

    pub fn with_fan(mut self) -> Self {
        self.fan = Some(CoolingStateSlot::default());
        self
    }

    /// Make the cooling channel report a tachometer reading. Implies `with_fan()`.
    pub fn with_fan_rpm(mut self, rpm: u32) -> Self {
        self = self.with_fan();
        self.fan_rpm = Some(rpm);
        self
    }

    pub fn with_rgb(mut self) -> Self {
        self.rgb = Some(LightingStateSlot::default());
        self
    }

    pub fn with_lcd(mut self) -> Self {
        self.lcd = Some(LcdStateSlot::default());
        self
    }

    pub fn with_lcd_latches_last_frame(mut self) -> Self {
        self = self.with_lcd();
        self.lcd.as_ref().unwrap().set_latches_last_frame(true);
        self
    }

    pub fn with_lcd_stream_ok(mut self) -> Self {
        self.lcd_stream_ok = true;
        self
    }

    pub fn with_choice(mut self) -> Self {
        self.choice = Some(ChoiceStateCache::default());
        self.choice_last_set = Some(Mutex::new(None));
        self
    }

    /// Onboard profiles with a persisted `active_slot`, so restore ordering
    /// against other capabilities is observable via `write_order`.
    pub fn with_onboard(mut self) -> Self {
        self.onboard_active_slot = Some(Mutex::new(None));
        self
    }

    pub fn with_range(mut self) -> Self {
        self.range = Some(RangeStateCache::default());
        self.range_last_set = Some(Mutex::new(None));
        self
    }

    /// Add a BooleanCapability with the provided boolean definitions.
    pub fn with_booleans(mut self, booleans: Vec<Boolean>) -> Self {
        self.booleans = Some(booleans);
        self.bool_last_set = Some(Mutex::new(None));
        self
    }

    /// Add an ActionCapability (records the last triggered key).
    pub fn with_action(mut self) -> Self {
        self.action_last_key = Some(Mutex::new(None));
        self
    }

    /// Add a DpiCapability (records the last `set_dpi_steps` and `set_dpi_direct` calls).
    pub fn with_dpi(mut self) -> Self {
        self.dpi_last_steps = Some(Mutex::new(None));
        self.dpi_direct_last = Some(Mutex::new(None));
        self
    }

    /// Set the initial `current_dpi` returned by `dpi_status()`. Implies `with_dpi()`.
    pub fn with_dpi_initial(mut self, dpi: u16) -> Self {
        self = self.with_dpi();
        self.dpi_initial = Some(dpi);
        self
    }

    /// Add a KeyRemapCapability (records the last `set_button_mapping` call).
    pub fn with_key_remap(mut self) -> Self {
        self.key_remap_last_mapping = Some(Mutex::new(None));
        self
    }

    /// Add a KeyRemapCapability whose `get_key_remap_status` reports `mappings`.
    pub fn with_key_remap_mappings(mut self, mappings: Vec<ButtonMapping>) -> Self {
        self.key_remap_last_mapping = Some(Mutex::new(None));
        self.key_remap_mappings = mappings;
        self
    }

    /// Add a KeyboardLayoutCapability backed by a seedable slot.
    pub fn with_keyboard_layout(mut self) -> Self {
        self.keyboard_layout = Some(KeyboardLayoutSlot::default());
        self
    }

    /// Add a SensorCapability with the given sensor values.
    pub fn with_sensor(mut self, sensors: Vec<Sensor>) -> Self {
        self.sensors = Some(Mutex::new(sensors));
        self
    }

    /// Add an EqualizerCapability with the given initial state.
    pub fn with_equalizer(mut self, eq: Equalizer) -> Self {
        self.eq_state = Some(Mutex::new(eq));
        self.eq_last_preset = Some(Mutex::new(None));
        self.eq_last_bands = Some(Mutex::new(None));
        self
    }
}

#[async_trait]
impl Device for MockDevice {
    fn id(&self) -> &DeviceId {
        &self.id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn vendor(&self) -> &str {
        &self.vendor
    }
    fn model(&self) -> &str {
        &self.model
    }
    async fn initialize(&self) -> Result<bool> {
        self.init_called.store(true, Ordering::SeqCst);
        match self.init_behavior {
            InitBehavior::OkTrue => Ok(true),
            InitBehavior::OkFalse => Ok(false),
            InitBehavior::Err => Err(anyhow::anyhow!("simulated failure")),
            InitBehavior::Panic => panic!("initialize must not be called"),
        }
    }
    async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn integration_id(&self) -> Option<PluginId> {
        self.integration_id.clone()
    }

    fn owning_plugin_id(&self) -> Option<PluginId> {
        self.owning_plugin_id.clone()
    }

    fn usb_location(&self) -> Option<crate::domain::device::UsbLocation> {
        self.usb_location.clone()
    }

    fn identity(&self) -> DeviceIdentity {
        self.identity
            .as_ref()
            .map(|(identity, _)| identity.clone())
            .unwrap_or_else(|| DeviceIdentity::serial(self.hardware_serial()))
    }

    fn conflict_origin(&self) -> DeviceOrigin {
        match &self.identity {
            Some((_, origin)) => origin.clone(),
            None => self
                .owning_plugin_id
                .clone()
                .map(DeviceOrigin::Plugin)
                .unwrap_or(DeviceOrigin::Builtin),
        }
    }

    fn is_live(&self) -> bool {
        self.live.load(Ordering::SeqCst)
    }

    fn is_unrecoverable(&self) -> bool {
        self.unrecoverable.load(Ordering::SeqCst)
    }

    fn has_external_name(&self) -> bool {
        self.external_name
    }

    fn write_rate_status(&self) -> Option<WriteRateStatus> {
        self.write_rate
    }

    async fn wire_connection_type(&self) -> Option<ConnectionType> {
        self.connection_type
    }

    fn chain_host(&self) -> Option<&Arc<LightingDivisionHost>> {
        self.chain.as_ref()
    }

    async fn load_state(&self, state: &serde_json::Value) -> bool {
        self.load_called.store(true, Ordering::SeqCst);
        crate::domain::device::restore_capabilities(self.capabilities(), state).await
    }

    fn capabilities(&self) -> Vec<CapabilityRef<'_>> {
        let mut caps: Vec<CapabilityRef<'_>> = Vec::new();
        if self.fan.is_some() {
            caps.push(CapabilityRef::Cooling(self));
        }
        if self.rgb.is_some() {
            caps.push(CapabilityRef::Lighting(self));
        }
        if self.lcd.is_some() {
            caps.push(CapabilityRef::Lcd(self));
        }
        if self.choice.is_some() {
            caps.push(CapabilityRef::Choice(self));
        }
        if self.range.is_some() {
            caps.push(CapabilityRef::Range(self));
        }
        if self.booleans.is_some() {
            caps.push(CapabilityRef::Boolean(self));
        }
        if self.action_last_key.is_some() {
            caps.push(CapabilityRef::Action(self));
        }
        if self.dpi_last_steps.is_some() {
            caps.push(CapabilityRef::Dpi(self));
        }
        if self.key_remap_last_mapping.is_some() {
            caps.push(CapabilityRef::KeyRemap(self));
        }
        if self.sensors.is_some() {
            caps.push(CapabilityRef::Sensor(self));
        }
        if self.eq_state.is_some() {
            caps.push(CapabilityRef::Equalizer(self));
        }
        if self.keyboard_layout.is_some() {
            caps.push(CapabilityRef::KeyboardLayout(self));
        }
        if self.pairing {
            caps.push(CapabilityRef::Pairing(self));
        }
        if self.controller {
            caps.push(CapabilityRef::Controller(self));
        }
        // Deliberately last: restore ordering must not depend on declared order.
        if self.onboard_active_slot.is_some() {
            caps.push(CapabilityRef::OnboardProfiles(self));
        }
        caps
    }

    fn visibility_slot(&self) -> Option<&VisibilitySlot> {
        Some(&self.visibility)
    }

    fn keyboard_layout_slot(&self) -> Option<&KeyboardLayoutSlot> {
        self.keyboard_layout.as_ref()
    }
}

#[async_trait]
impl KeyboardLayoutCapability for MockDevice {
    async fn keyboard_layout_status(&self) -> halod_shared::keyboard::KeyboardLayoutStatus {
        use halod_shared::keyboard::{KeyVariant, KeyboardLayoutStatus};
        use halod_shared::types::KeyboardLayout;
        let slot = self
            .keyboard_layout
            .as_ref()
            .expect("MockDevice: keyboard_layout slot not present — call .with_keyboard_layout()");
        KeyboardLayoutStatus {
            keys: vec![],
            variant: KeyVariant::Ansi,
            language: KeyboardLayout::US,
            detected_language: KeyboardLayout::US,
            selection: slot.selection(),
            iso_supported: true,
            languages: vec![KeyboardLayout::US, KeyboardLayout::CH],
        }
    }
}

#[async_trait]
impl CoolingCapability for MockDevice {
    fn cooling_channels(&self) -> Vec<CoolingChannel> {
        let (id, name, kind) = if self.pump {
            ("pump", "Pump", CoolingChannelKind::Pump)
        } else {
            ("default", "Fan", CoolingChannelKind::Fan)
        };
        vec![CoolingChannel {
            id: id.into(),
            name: name.into(),
            kind,
            controllable: true,
            rpm: self.fan_rpm,
            duty: Some(self.fan_duty()),
            visibility: Default::default(),
        }]
    }
    async fn get_cooling_status(&self, channel_id: &str) -> Result<CoolingChannel> {
        self.cooling_channels()
            .into_iter()
            .find(|channel| channel.id == channel_id)
            .ok_or_else(|| anyhow::anyhow!("unknown cooling channel '{channel_id}'"))
    }
    async fn set_cooling_duty(&self, _channel_id: &str, duty: u8) -> Result<()> {
        *self.fan_duty.lock() = duty;
        Ok(())
    }
    fn cooling_state(&self) -> &CoolingStateSlot {
        self.fan
            .as_ref()
            .expect("MockDevice: CoolingStateSlot not present — call .with_fan()")
    }
}

static MOCK_RGB_DESC: std::sync::OnceLock<LightingDescriptor> = std::sync::OnceLock::new();

#[async_trait]
impl LightingCapability for MockDevice {
    fn descriptor(&self) -> &LightingDescriptor {
        MOCK_RGB_DESC.get_or_init(|| {
            let zone = |id: &str, topology| halod_shared::types::LightingChannel {
                id: id.to_string(),
                name: id.to_string(),
                topology,
                leds: vec![],
                color_order: Default::default(),
                division: Default::default(),
                visibility: Default::default(),
            };
            LightingDescriptor {
                channels: vec![
                    zone("ring", halod_shared::types::ZoneTopology::Ring),
                    zone("strip", halod_shared::types::ZoneTopology::Linear),
                ],
                native_effects: vec![],
            }
        })
    }
    async fn apply(&self, state: LightingState) -> Result<()> {
        self.rgb_apply_count.fetch_add(1, Ordering::SeqCst);
        self.write_order.lock().push("lighting");
        self.lighting_state().set_state(Some(state));
        Ok(())
    }
    async fn write_frame(&self, _: &str, _: &[u8]) -> Result<()> {
        Ok(())
    }
    fn lighting_state(&self) -> &LightingStateSlot {
        self.rgb
            .as_ref()
            .expect("MockDevice: LightingStateSlot not present — call .with_rgb()")
    }
}

#[async_trait]
impl LcdCapability for MockDevice {
    fn lcd_descriptor(&self) -> LcdDescriptor {
        LcdDescriptor {
            shape: ScreenShape::Square,
            width: 1,
            height: 1,
            supported_rotations: vec![],
            supported_image_types: vec![],
            latches_last_frame: self.lcd.as_ref().is_some_and(|l| l.latches_last_frame()),
        }
    }
    fn lcd_state(&self) -> &LcdStateSlot {
        self.lcd
            .as_ref()
            .expect("MockDevice: LcdStateSlot not present — call .with_lcd()")
    }
    async fn set_image(&self, _: &[u8]) -> Result<()> {
        Ok(())
    }
    async fn stream_frame(&self, _rgba: &[u8], _width: u32, _height: u32) -> Result<()> {
        if self.lcd_stream_ok {
            Ok(())
        } else {
            anyhow::bail!("MockDevice: stream_frame not enabled — call .with_lcd_stream_ok()")
        }
    }
    async fn set_rotation(&self, degrees: u32) -> Result<()> {
        self.lcd_state()
            .set_rotation(halod_shared::types::ScreenRotation::from_degrees(degrees));
        Ok(())
    }
    async fn set_brightness(&self, brightness: u8) -> Result<()> {
        self.lcd_state().set_brightness(brightness);
        Ok(())
    }
    async fn reset_to_default(&self) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl ChoiceCapability for MockDevice {
    fn choice_cache(&self) -> &ChoiceStateCache {
        self.choice
            .as_ref()
            .expect("MockDevice: ChoiceStateCache not present — call .with_choice()")
    }
    async fn set_choice(&self, key: &str, selected: usize) -> Result<()> {
        if self.refusals.load(Ordering::SeqCst) > 0 {
            self.refusals.fetch_sub(1, Ordering::SeqCst);
            anyhow::bail!("device did not answer");
        }
        self.choice_cache().record(key, selected);
        self.write_order.lock().push("choice");
        self.restore_scoped.lock().push(plugin::restore_in_flight());
        *self
            .choice_last_set
            .as_ref()
            .expect("MockDevice: choice_last_set not present — call .with_choice()")
            .lock() = Some((key.to_string(), selected));
        Ok(())
    }
}

#[async_trait]
impl OnboardProfilesCapability for MockDevice {
    async fn switch_profile(&self, slot: u16) -> Result<()> {
        self.record_call(format!("switch {slot}"));
        Ok(())
    }
    async fn restore_profile(&self, slot: u16) -> Result<()> {
        self.record_call(format!("restore {slot}"));
        Ok(())
    }
    async fn set_profile_enabled(&self, slot: u16, enabled: bool) -> Result<()> {
        self.record_call(format!("enable {slot} {enabled}"));
        Ok(())
    }
    async fn to_wire(&self) -> Option<halod_shared::types::DeviceCapability> {
        if self.onboard_read_only_slots.is_empty() {
            return None;
        }
        Some(halod_shared::types::DeviceCapability::OnboardProfiles(
            halod_shared::types::OnboardProfiles {
                active_slot: 0,
                slots: self
                    .onboard_read_only_slots
                    .iter()
                    .map(|&index| halod_shared::types::OnboardProfileSlot {
                        index,
                        read_only: true,
                        active: false,
                        enabled: true,
                        has_rom_default: false,
                    })
                    .collect(),
                slots_fixed: false,
            },
        ))
    }
    fn state_key(&self) -> &'static str {
        "onboard"
    }
    async fn restore_state(&self, v: &serde_json::Value) -> bool {
        self.write_order.lock().push("onboard");
        *self
            .onboard_active_slot
            .as_ref()
            .expect("MockDevice: onboard slot not present — call .with_onboard()")
            .lock() = v
            .get("active_slot")
            .and_then(|s| s.as_u64())
            .and_then(|s| u16::try_from(s).ok());
        true
    }
}

#[async_trait]
impl PairingCapability for MockDevice {
    async fn start_pairing(&self, timeout_secs: u8) -> Result<()> {
        self.record_call(format!("start_pairing {timeout_secs}"));
        Ok(())
    }
    async fn stop_pairing(&self) -> Result<()> {
        self.record_call("stop_pairing".into());
        Ok(())
    }
    async fn pair_candidate(&self, id: &str) -> Result<()> {
        self.record_call(format!("pair_candidate {id}"));
        Ok(())
    }
    async fn unpair(&self, slot: u8) -> Result<Option<Arc<dyn Device>>> {
        self.record_call(format!("unpair {slot}"));
        Ok(None)
    }
}

#[async_trait]
impl Controller for MockDevice {
    async fn resync_children(
        &self,
        _existing: &std::collections::HashSet<DeviceId>,
    ) -> Result<(Vec<Arc<dyn Device>>, Vec<DeviceId>)> {
        match self.resync.lock().take() {
            Some(Ok(v)) => Ok(v),
            Some(Err(e)) => {
                self.live.store(false, Ordering::SeqCst);
                Err(e)
            }
            None => Ok((vec![], vec![])),
        }
    }
}

#[async_trait]
impl RangeCapability for MockDevice {
    fn range_cache(&self) -> &RangeStateCache {
        self.range
            .as_ref()
            .expect("MockDevice: RangeStateCache not present — call .with_range()")
    }
    async fn set_range(&self, key: &str, value: i32) -> Result<()> {
        self.range_cache().record(key, value);
        *self
            .range_last_set
            .as_ref()
            .expect("MockDevice: range_last_set not present — call .with_range()")
            .lock() = Some((key.to_string(), value));
        Ok(())
    }
}

#[async_trait]
impl BooleanCapability for MockDevice {
    async fn get_booleans(&self) -> Result<Vec<Boolean>> {
        Ok(self.booleans.as_ref().cloned().unwrap_or_default())
    }
    async fn set_boolean(&self, key: &str, value: bool) -> Result<()> {
        *self
            .bool_last_set
            .as_ref()
            .expect("MockDevice: bool_last_set not present — call .with_booleans()")
            .lock() = Some((key.to_string(), value));
        Ok(())
    }
}

#[async_trait]
impl ActionCapability for MockDevice {
    async fn trigger_action(&self, key: &str) -> Result<()> {
        *self
            .action_last_key
            .as_ref()
            .expect("MockDevice: action_last_key not present — call .with_action()")
            .lock() = Some(key.to_string());
        Ok(())
    }
}

#[async_trait]
impl DpiCapability for MockDevice {
    async fn dpi_status(&self) -> DpiStatus {
        let current_dpi = self
            .dpi_direct_last
            .as_ref()
            .and_then(|m| *m.lock())
            .or(self.dpi_initial)
            .unwrap_or(0);
        DpiStatus {
            steps: vec![],
            current_index: 0,
            current_dpi,
            available_dpis: vec![],
            mode: DpiMode::Host,
        }
    }
    async fn set_dpi_steps(&self, steps: Vec<u16>) -> Result<()> {
        *self
            .dpi_last_steps
            .as_ref()
            .expect("MockDevice: dpi_last_steps not present — call .with_dpi()")
            .lock() = Some(steps);
        Ok(())
    }
    async fn set_dpi_index(&self, _index: usize) -> Result<()> {
        Ok(())
    }
    async fn set_dpi_direct(&self, dpi: u16) -> Result<()> {
        if let Some(m) = &self.dpi_direct_last {
            *m.lock() = Some(dpi);
        }
        Ok(())
    }
}

#[async_trait]
impl KeyRemapCapability for MockDevice {
    async fn get_key_remap_status(&self) -> KeyRemapStatus {
        KeyRemapStatus {
            buttons: vec![ButtonDescriptor {
                cid: 1,
                label: "Button".into(),
                divertable: true,
                group: 0,
            }],
            mappings: self.key_remap_mappings.clone(),
            requires_host_mode: false,
            host_mode_active: false,
        }
    }
    async fn set_button_mapping(&self, mapping: ButtonMapping) -> Result<()> {
        *self
            .key_remap_last_mapping
            .as_ref()
            .expect("MockDevice: key_remap_last_mapping not present — call .with_key_remap()")
            .lock() = Some(mapping);
        Ok(())
    }
    async fn reset_button_mapping(&self, _cid: u16) -> Result<()> {
        Ok(())
    }
    async fn reset_all_button_mappings(&self) -> Result<()> {
        Ok(())
    }
    async fn set_layer_shift(&self, active: bool) {
        self.layer_shift_calls.lock().push(active);
    }
}

#[async_trait]
impl SensorCapability for MockDevice {
    async fn get_sensors(&self) -> Result<Vec<Sensor>> {
        Ok(self
            .sensors
            .as_ref()
            .expect("MockDevice: sensors not present — call .with_sensor()")
            .lock()
            .clone())
    }
}

#[async_trait]
impl EqualizerCapability for MockDevice {
    async fn get_equalizer(&self) -> Result<Equalizer> {
        Ok(self
            .eq_state
            .as_ref()
            .expect("MockDevice: eq_state not present — call .with_equalizer()")
            .lock()
            .clone())
    }

    async fn set_eq_preset(&self, preset_index: usize) -> Result<()> {
        self.eq_state
            .as_ref()
            .expect("MockDevice: eq_state not present")
            .lock()
            .selected_preset = preset_index;
        *self
            .eq_last_preset
            .as_ref()
            .expect("MockDevice: eq_last_preset not present")
            .lock() = Some(preset_index);
        Ok(())
    }

    async fn set_eq_bands(&self, values: &[f32]) -> Result<()> {
        let mut eq = self
            .eq_state
            .as_ref()
            .expect("MockDevice: eq_state not present")
            .lock();
        for (band, &v) in eq.bands.iter_mut().zip(values) {
            band.value = v;
        }
        drop(eq);
        *self
            .eq_last_bands
            .as_ref()
            .expect("MockDevice: eq_last_bands not present")
            .lock() = Some(values.to_vec());
        Ok(())
    }

    fn current_state(&self) -> Option<Equalizer> {
        Some(
            self.eq_state
                .as_ref()
                .expect("MockDevice: eq_state not present")
                .lock()
                .clone(),
        )
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;
    use crate::domain::device::EqualizerCapability as EqCap;
    use crate::domain::device::LcdCapability as LcdCap;

    #[tokio::test]
    async fn equalizer_save_restore_round_trip() {
        let bands: Vec<EqBand> = (0..10)
            .map(|i| EqBand {
                index: i,
                label: format!("band{i}"),
                min: -10.0,
                max: 10.0,
                step: 0.5,
                value: 2.0,
            })
            .collect();

        let dev = MockDevice::new("eq_dev").with_equalizer(Equalizer {
            presets: vec![],
            selected_preset: 1,
            bands: bands.clone(),
            editable: true,
        });

        let saved = EqCap::save_state(&dev);
        assert!(!saved.is_null());
        assert_eq!(saved["preset"], 1);

        // Create a fresh device and restore
        let dev2 = MockDevice::new("eq_dev").with_equalizer(Equalizer {
            presets: vec![],
            selected_preset: 0,
            bands: vec![],
            editable: false,
        });
        EqCap::restore_state(&dev2, &saved).await;

        let last_preset = dev2.eq_last_preset.as_ref().unwrap().lock();
        assert_eq!(*last_preset, Some(1));

        let last_bands = dev2.eq_last_bands.as_ref().unwrap().lock();
        assert!(last_bands.is_some());
        assert_eq!(last_bands.as_ref().unwrap().len(), 10);
    }

    #[tokio::test]
    async fn equalizer_restore_wrong_band_count_silently_skipped() {
        let dev = MockDevice::new("eq_dev").with_equalizer(Equalizer {
            presets: vec![],
            selected_preset: 0,
            bands: vec![],
            editable: false,
        });

        // Save state with 6 bands (not 10) — should be silently skipped by the
        // hardcoded `values.len() == 10` guard in restore_state.
        let bad_state = serde_json::json!({
            "preset": 1,
            "bands": [0.0, 1.0, 2.0, 3.0, 4.0, 5.0],
        });
        EqCap::restore_state(&dev, &bad_state).await;

        // The preset was set but bands were skipped (len != 10)
        let last_preset = dev.eq_last_preset.as_ref().unwrap().lock();
        assert_eq!(*last_preset, Some(1));
        // Bands should not have been called
        let last_bands = dev.eq_last_bands.as_ref().unwrap().lock();
        assert!(last_bands.is_none());
    }

    #[tokio::test]
    async fn lcd_save_restore_round_trip() {
        let dev = MockDevice::new("lcd_dev").with_lcd();
        let slot = dev.lcd.as_ref().unwrap();

        slot.set_brightness(80);
        slot.set_rotation(halod_shared::types::ScreenRotation::R90);
        slot.set_active_image(Some("test.png".into()));
        slot.set_raw_streaming(true);

        let saved = LcdCap::save_state(&dev);
        assert_eq!(saved["brightness"], 80);
        assert_eq!(saved["rotation"], "r90");
        assert_eq!(saved["active_image"], "test.png");
        assert_eq!(saved["raw_streaming"], true);
        assert_eq!(saved["video_path"], serde_json::Value::Null);

        let dev2 = MockDevice::new("lcd_dev2").with_lcd();
        LcdCap::restore_state(&dev2, &saved).await;
        let slot2 = dev2.lcd.as_ref().unwrap();

        assert_eq!(slot2.brightness(), 80);
        assert_eq!(slot2.rotation(), halod_shared::types::ScreenRotation::R90);
        assert!(matches!(slot2.mode(), halod_shared::types::LcdMode::Image));
        assert_eq!(slot2.active_image(), Some("test.png".into()));
        assert!(slot2.raw_streaming());
        assert_eq!(slot2.video_path(), None);
    }

    #[tokio::test]
    async fn lcd_restore_rejects_numeric_rotation_strings() {
        let dev = MockDevice::new("lcd_dev").with_lcd();
        dev.lcd
            .as_ref()
            .unwrap()
            .set_rotation(halod_shared::types::ScreenRotation::R180);

        LcdCap::restore_state(&dev, &serde_json::json!({ "rotation": "90" })).await;

        assert_eq!(
            dev.lcd.as_ref().unwrap().rotation(),
            halod_shared::types::ScreenRotation::R180
        );
    }

    #[tokio::test]
    async fn lcd_restore_video_mode_is_not_clobbered_by_the_null_sibling_fields() {
        let dev = MockDevice::new("lcd_dev").with_lcd();
        let slot = dev.lcd.as_ref().unwrap();
        slot.set_video_path(Some("/tmp/v.mp4".into()));
        let saved = LcdCap::save_state(&dev);

        let dev2 = MockDevice::new("lcd_dev2").with_lcd();
        LcdCap::restore_state(&dev2, &saved).await;
        let slot2 = dev2.lcd.as_ref().unwrap();

        assert_eq!(slot2.video_path(), Some("/tmp/v.mp4".into()));
        assert!(matches!(slot2.mode(), halod_shared::types::LcdMode::Video));
    }
}
