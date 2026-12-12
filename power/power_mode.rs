/*
 * SPDX-FileCopyrightText: The LineageOS Project
 * SPDX-License-Identifier: Apache-2.0
 */

//! Oplus power HAL extension. Built-in frequency defaults are for taro devices and can be
//! overridden per device with /vendor/etc/power_freq_limits.conf.

#![allow(unexpected_cfgs)]

use android_hardware_power::aidl::android::hardware::power::{Boost::Boost, Mode::Mode};
#[cfg(not(tap_to_wake_node))]
use binder::wait_for_interface;
use log::{info, warn};
use std::collections::HashMap;
use std::fs;
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};
#[cfg(not(tap_to_wake_node))]
use vendor_oplus_hardware_touch::aidl::vendor::oplus::hardware::touch::IOplusTouch::IOplusTouch;

const GAME_LOADING_MAX: Duration = Duration::from_millis(10_000);
const CONFIG_PATH: &str = "/vendor/etc/power_freq_limits.conf";
const CPUFREQ: &str = "/sys/devices/system/cpu/cpufreq";

#[cfg(not(tap_to_wake_node))]
const TOUCH_SERVICE: &str = "vendor.oplus.hardware.touch.IOplusTouch/default";
#[cfg(not(tap_to_wake_node))]
const TOUCH_IC_DEFAULT: i32 = 0;
#[cfg(not(tap_to_wake_node))]
const DOUBLE_TAP_ENABLE_NODE: i32 = 1;
#[cfg(not(tap_to_wake_node))]
const DOUBLE_TAP_INDEP_NODE: i32 = 21;
#[cfg(not(tap_to_wake_node))]
const DOUBLE_TAP_GESTURE: i32 = 1 << 1;

extern "C" {
    fn oplus_power_set_charger_cool_down_active(active: bool);
    fn oplus_power_notify_screen_status(screen_on: bool);
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read_int(path: &str) -> Option<i64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn write(path: &str, value: i64) -> bool {
    match fs::write(path, value.to_string()) {
        Ok(()) => true,
        Err(e) => {
            warn!("Cannot write {value} to {path}: {e}");
            false
        }
    }
}

fn set_limit(path: &str, current: Option<i64>, value: i64) {
    if value > 0 && current != Some(value) {
        write(path, value);
    }
}

fn cpufreq_policies() -> Vec<(u32, String)> {
    let mut policies: Vec<(u32, String)> = fs::read_dir(CPUFREQ)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let id = name.strip_prefix("policy")?.parse().ok()?;
            Some((id, format!("{CPUFREQ}/{name}")))
        })
        .collect();
    policies.sort();
    policies
}

fn parse_max_freq(list: &str) -> Option<i64> {
    list.split_whitespace().filter_map(|f| f.parse().ok()).max()
}

fn parse_pairs(values: &[&str]) -> HashMap<u32, i64> {
    values
        .iter()
        .filter_map(|v| {
            let (id, freq) = v.split_once(':')?;
            Some((id.parse().ok()?, freq.parse().ok()?))
        })
        .collect()
}

struct Tunables {
    low_power_max: HashMap<u32, i64>,
    game_loading_min: HashMap<u32, i64>,
    low_power_gpu_max: i64,
    gpu_devfreq: String,
}

impl Tunables {
    fn taro() -> Self {
        Self {
            low_power_max: HashMap::from([(0, 1_440_000), (4, 1_555_200), (7, 1_536_000)]),
            game_loading_min: HashMap::from([(0, 1_132_800), (4, 1_440_000), (7, 1_286_400)]),
            low_power_gpu_max: 439_000_000,
            gpu_devfreq:
                "/sys/devices/platform/soc/3d00000.qcom,kgsl-3d0/devfreq/3d00000.qcom,kgsl-3d0"
                    .to_owned(),
        }
    }

    fn load() -> Self {
        let mut t = Self::taro();
        let Ok(content) = fs::read_to_string(CONFIG_PATH) else {
            return t;
        };
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let Some(key) = parts.next() else { continue };
            let values: Vec<&str> = parts.collect();
            match key {
                "low_power_max" => t.low_power_max = parse_pairs(&values),
                "game_loading_min" => t.game_loading_min = parse_pairs(&values),
                "low_power_gpu_max" => {
                    if let Some(v) = values.first().and_then(|v| v.parse().ok()) {
                        t.low_power_gpu_max = v;
                    }
                }
                "gpu_devfreq" => {
                    if let Some(v) = values.first() {
                        t.gpu_devfreq = (*v).to_owned();
                    }
                }
                _ => warn!("Ignoring unknown key {key} in {CONFIG_PATH}"),
            }
        }
        info!("Loaded frequency limits from {CONFIG_PATH}");
        t
    }

    fn gpu_max_path(&self) -> String {
        format!("{}/max_freq", self.gpu_devfreq)
    }
}

struct Policy {
    id: u32,
    min_freq: String,
    max_freq: String,
    bottom: i64,
    top: i64,
}

struct Limits {
    policies: Vec<Policy>,
    tunables: Tunables,
    low_power: bool,
    loading_until: Option<Instant>,
}

impl Limits {
    fn apply(&self) {
        let loading = self.loading_until.is_some();
        for policy in &self.policies {
            let mut max = policy.top;
            if self.low_power {
                if let Some(cap) = self.tunables.low_power_max.get(&policy.id) {
                    max = max.min(*cap);
                }
            }
            let mut min = policy.bottom;
            if loading {
                if let Some(floor) = self.tunables.game_loading_min.get(&policy.id) {
                    min = min.max(*floor);
                }
            }
            min = min.min(max);

            let cur_min = read_int(&policy.min_freq);
            let cur_max = read_int(&policy.max_freq);

            if cur_min.is_some_and(|c| max < c) {
                set_limit(&policy.min_freq, cur_min, min);
                set_limit(&policy.max_freq, cur_max, max);
            } else {
                set_limit(&policy.max_freq, cur_max, max);
                set_limit(&policy.min_freq, cur_min, min);
            }
        }
    }
}

struct FreqLimits {
    limits: Mutex<Limits>,
    changed: Condvar,
    gpu_stock: Option<i64>,
}

impl FreqLimits {
    fn get() -> &'static FreqLimits {
        static INSTANCE: OnceLock<FreqLimits> = OnceLock::new();
        INSTANCE.get_or_init(|| {
            let tunables = Tunables::load();
            let policies: Vec<Policy> = cpufreq_policies()
                .into_iter()
                .filter_map(|(id, dir)| {
                    Some(Policy {
                        id,
                        bottom: read_int(&format!("{dir}/cpuinfo_min_freq"))?,
                        top: read_int(&format!("{dir}/cpuinfo_max_freq"))?,
                        min_freq: format!("{dir}/scaling_min_freq"),
                        max_freq: format!("{dir}/scaling_max_freq"),
                    })
                })
                .collect();
            for policy in &policies {
                if !tunables.low_power_max.contains_key(&policy.id) {
                    warn!("No low power cap for policy{}, leaving it uncapped", policy.id);
                }
            }
            let gpu_stock = fs::read_to_string(format!("{}/available_frequencies", tunables.gpu_devfreq))
                .ok()
                .and_then(|list| parse_max_freq(&list));
            let limits = Limits {
                policies,
                tunables,
                low_power: false,
                loading_until: None,
            };
            limits.apply();
            if let Some(stock) = gpu_stock {
                write(&limits.tunables.gpu_max_path(), stock);
            }
            thread::Builder::new()
                .name("power-loading".to_owned())
                .spawn(|| FreqLimits::get().expire_loading())
                .expect("Failed to start game loading expiry thread");
            FreqLimits {
                limits: Mutex::new(limits),
                changed: Condvar::new(),
                gpu_stock,
            }
        })
    }

    fn set_low_power(&self, enabled: bool) {
        let mut limits = lock(&self.limits);
        if enabled == limits.low_power {
            return;
        }
        limits.low_power = enabled;
        if enabled {
            limits.loading_until = None;
        }
        limits.apply();
        if let Some(stock) = self.gpu_stock {
            let max = if enabled {
                limits.tunables.low_power_gpu_max.min(stock)
            } else {
                stock
            };
            write(&limits.tunables.gpu_max_path(), max);
        }
        self.changed.notify_one();
        info!(
            "Battery saver CPU/GPU cap {}",
            if enabled { "on" } else { "off" }
        );
    }

    fn set_game_loading(&self, enabled: bool) {
        let mut limits = lock(&self.limits);
        limits.loading_until =
            (enabled && !limits.low_power).then(|| Instant::now() + GAME_LOADING_MAX);
        limits.apply();
        self.changed.notify_one();
    }

    fn expire_loading(&self) {
        let mut limits = lock(&self.limits);
        loop {
            limits = match limits.loading_until {
                None => self
                    .changed
                    .wait(limits)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(until) if Instant::now() >= until => {
                    limits.loading_until = None;
                    limits.apply();
                    limits
                }
                Some(until) => {
                    self.changed
                        .wait_timeout(limits, until.saturating_duration_since(Instant::now()))
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }
}

#[cfg(not(tap_to_wake_node))]
static DOUBLE_TAP_LOCK: Mutex<()> = Mutex::new(());

#[cfg(not(tap_to_wake_node))]
fn set_double_tap(enabled: bool) {
    let touch = match wait_for_interface::<dyn IOplusTouch>(TOUCH_SERVICE) {
        Ok(touch) => touch,
        Err(e) => {
            warn!("Cannot connect to Oplus touch HAL: {e}");
            return;
        }
    };
    let _guard = lock(&DOUBLE_TAP_LOCK);
    let contents = match touch.touchReadNodeFile(TOUCH_IC_DEFAULT, DOUBLE_TAP_INDEP_NODE) {
        Ok(value) => match i32::from_str_radix(
            value
                .trim()
                .strip_prefix("0x")
                .or_else(|| value.trim().strip_prefix("0X"))
                .unwrap_or(value.trim()),
            16,
        ) {
            Ok(value) => value,
            Err(e) => {
                warn!("Cannot parse Oplus double tap state: {e}");
                return;
            }
        },
        Err(e) => {
            warn!("Cannot read Oplus double tap state: {e}");
            return;
        }
    };
    let contents = if enabled {
        contents | DOUBLE_TAP_GESTURE
    } else {
        contents & !DOUBLE_TAP_GESTURE
    };
    if let Err(e) = touch.touchWriteNodeFile(TOUCH_IC_DEFAULT, DOUBLE_TAP_ENABLE_NODE, "1") {
        warn!("Cannot enable Oplus touch gestures: {e}");
        return;
    }
    if let Err(e) = touch.touchWriteNodeFile(
        TOUCH_IC_DEFAULT,
        DOUBLE_TAP_INDEP_NODE,
        &contents.to_string(),
    ) {
        warn!("Cannot update Oplus double tap state: {e}");
    }
}

pub fn is_mode_supported(mode: Mode) -> Option<bool> {
    match mode {
        Mode::LOW_POWER | Mode::GAME_LOADING => Some(true),
        #[cfg(not(tap_to_wake_node))]
        Mode::DOUBLE_TAP_TO_WAKE => Some(true),
        _ => None,
    }
}

pub fn set_mode(mode: Mode, enabled: bool) -> bool {
    match mode {
        Mode::LOW_POWER => {
            FreqLimits::get().set_low_power(enabled);
            true
        }
        Mode::GAME_LOADING => {
            FreqLimits::get().set_game_loading(enabled);
            true
        }
        #[cfg(not(tap_to_wake_node))]
        Mode::DOUBLE_TAP_TO_WAKE => {
            set_double_tap(enabled);
            true
        }
        Mode::INTERACTIVE => {
            unsafe { oplus_power_notify_screen_status(enabled) };
            unsafe { oplus_power_set_charger_cool_down_active(enabled) };
            false
        }
        _ => false,
    }
}

pub fn is_boost_supported(_boost: Boost) -> Option<bool> {
    None
}

pub fn set_boost(_boost: Boost, _duration_ms: i32) {}
