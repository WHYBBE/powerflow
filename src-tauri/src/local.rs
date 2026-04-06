use std::{
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use specta::Type;
use tauri::{async_runtime, Manager, Runtime};
use tauri_plugin_pinia::ManagerExt;
use tauri_specta::Event;
use tokio::{select, sync::mpsc, time};
use tpower::{
    ffi::smc::{SMCConnection, SMCPowerData, SMCReadSensor},
    provider::{NormalizedData, NormalizedResource},
};

use crate::event::{PowerUpdatedEvent, PreferenceEvent, StatusBarItem, WindowLoadedEvent};

struct LocalBatterySnapshot {
    is_charging: bool,
    time_remain: Duration,
    battery_level: i32,
    current_capacity: i32,
    max_capacity: i32,
    design_capacity: i32,
    cycle_count: i32,
    amperage: i32,
    voltage: i32,
    adapter_name: Option<String>,
}

fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn parse_ioreg_value<'a>(stdout: &'a str, key: &str) -> Option<&'a str> {
    stdout.lines().find_map(|line| {
        let line = line.trim();
        let prefix = format!("\"{key}\" = ");
        line.strip_prefix(&prefix).map(str::trim)
    })
}

fn parse_ioreg_bool(stdout: &str, key: &str) -> Option<bool> {
    parse_ioreg_value(stdout, key).and_then(|value| match value {
        "Yes" | "true" => Some(true),
        "No" | "false" => Some(false),
        _ => None,
    })
}

fn parse_ioreg_i32(stdout: &str, key: &str) -> Option<i32> {
    parse_ioreg_value(stdout, key)?.parse().ok()
}

fn parse_ioreg_u64(stdout: &str, key: &str) -> Option<u64> {
    parse_ioreg_value(stdout, key)?.parse().ok()
}

fn parse_pmset_percentage(detail: &str) -> Option<i32> {
    detail.split_whitespace().find_map(|part| {
        let digits = part.trim_matches(|ch: char| !ch.is_ascii_digit());
        (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
    })
}

fn read_local_battery_snapshot() -> Option<LocalBatterySnapshot> {
    let pmset_stdout = command_stdout("pmset", &["-g", "batt"])?;
    let ioreg_stdout = command_stdout(
        "ioreg",
        &["-r", "-k", "BatteryInstalled", "-w0", "-c", "AppleSmartBattery"],
    )?;

    let battery_installed = parse_ioreg_bool(&ioreg_stdout, "BatteryInstalled").unwrap_or(false);
    if !battery_installed {
        return None;
    }

    let mut lines = pmset_stdout.lines();
    let power_source = lines.next().unwrap_or_default().trim();
    let detail = lines.next().unwrap_or_default();

    let current_capacity = parse_ioreg_i32(&ioreg_stdout, "CurrentCapacity").unwrap_or_default();
    let max_capacity = parse_ioreg_i32(&ioreg_stdout, "MaxCapacity").unwrap_or_default();
    let battery_level = parse_pmset_percentage(detail).unwrap_or_else(|| {
        if max_capacity > 0 {
            (current_capacity * 100 / max_capacity).clamp(0, 100)
        } else {
            0
        }
    });

    let is_charging = parse_ioreg_bool(&ioreg_stdout, "IsCharging")
        .unwrap_or_else(|| detail.contains("charging") || power_source.contains("AC Power"));

    let time_remain = detail
        .split(';')
        .map(str::trim)
        .find_map(|segment| {
            let (hours, mins) = segment.split_once(':')?;
            let hours = hours.parse::<u64>().ok()?;
            let mins = mins
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())?;
            Some(Duration::from_secs(hours * 3600 + mins * 60))
        })
        .unwrap_or_default();

    Some(LocalBatterySnapshot {
        is_charging,
        time_remain,
        battery_level,
        current_capacity,
        max_capacity,
        design_capacity: parse_ioreg_i32(&ioreg_stdout, "DesignCapacity").unwrap_or_default(),
        cycle_count: parse_ioreg_i32(&ioreg_stdout, "CycleCount").unwrap_or_default(),
        amperage: parse_ioreg_i32(&ioreg_stdout, "Amperage").unwrap_or_default(),
        voltage: parse_ioreg_i32(&ioreg_stdout, "Voltage").unwrap_or_default(),
        adapter_name: if power_source.is_empty() {
            None
        } else {
            Some(power_source.to_string())
        },
    })
}

fn read_display_brightness_power() -> Option<f32> {
    let stdout = command_stdout("ioreg", &["-lw0"])?;
    let level = parse_ioreg_u64(&stdout, "IOMFBBrightnessLevel")? as f32;
    let scale = parse_ioreg_u64(&stdout, "Brightness_Scale").unwrap_or(65_536) as f32;
    if scale <= 0.0 {
        return None;
    }

    // Apple Silicon laptops often expose framebuffer brightness but not direct power.
    // Use a conservative laptop-panel estimate scaled by normalized brightness.
    let normalized = (level / scale).clamp(0.0, 1.0);
    Some(normalized * 8.0)
}

fn read_local_power_data() -> Option<(SMCPowerData, NormalizedResource)> {
    let mut smc_conn = match SMCConnection::new("AppleSMC") {
        Ok(conn) => conn,
        Err(err) => {
            log::error!("Failed to open AppleSMC connection: {err}");
            return None;
        }
    };

    let smc = smc_conn.read_sensor();

    Some((smc.clone(), smc_only_resource(&smc)))
}

fn smc_only_resource(smc: &SMCPowerData) -> NormalizedResource {
    let last_update = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default();
    let battery = read_local_battery_snapshot();
    let is_charging = battery
        .as_ref()
        .map(|snapshot| snapshot.is_charging)
        .unwrap_or_else(|| smc.is_charging());
    let time_remain = battery
        .as_ref()
        .map(|snapshot| snapshot.time_remain)
        .unwrap_or_else(|| {
            Duration::from_secs_f32(60.0 * if smc.is_charging() {
                smc.time_to_full
            } else {
                smc.time_to_empty
            })
        });
    let battery_level = battery
        .as_ref()
        .map(|snapshot| snapshot.battery_level)
        .unwrap_or_default();
    let current_capacity = battery
        .as_ref()
        .map(|snapshot| snapshot.current_capacity)
        .unwrap_or_default();
    let max_capacity = battery
        .as_ref()
        .map(|snapshot| snapshot.max_capacity)
        .unwrap_or_default();
    let cycle_count = battery
        .as_ref()
        .map(|snapshot| snapshot.cycle_count)
        .unwrap_or_default();
    let design_capacity = battery
        .as_ref()
        .map(|snapshot| snapshot.design_capacity)
        .unwrap_or_default();
    let battery_watts = battery
        .as_ref()
        .map(|snapshot| (snapshot.voltage as f32 * snapshot.amperage as f32) / 1_000_000.0)
        .unwrap_or_default();
    let system_load = if smc.system_total > 0.0 {
        smc.system_total
    } else {
        battery_watts.abs()
    };
    let battery_power = if smc.battery_rate > 0.0 {
        smc.battery_rate
    } else {
        battery_watts.abs()
    };
    let system_in = if smc.delivery_rate > 0.0 {
        smc.delivery_rate
    } else if is_charging {
        system_load + battery_watts.max(0.0)
    } else {
        0.0
    };
    let adapter_watts = if is_charging { system_in.max(system_load) } else { 0.0 };
    let brightness_power = if smc.brightness > 0.0 {
        smc.brightness
    } else {
        read_display_brightness_power().unwrap_or(0.0)
    };
    let adapter_name = battery.as_ref().and_then(|snapshot| snapshot.adapter_name.clone());

    NormalizedResource {
        is_local: true,
        is_charging,
        time_remain,
        last_update,
        adapter_name,
        cycle_count,
        current_capacity,
        max_capacity,
        design_capacity,
        data: NormalizedData {
            system_in,
            system_load,
            battery_power,
            adapter_power: system_in,
            efficiency_loss: 0.0,
            brightness_power,
            heatpipe_power: smc.heatpipe,
            battery_level,
            absolute_battery_level: battery_level as f32,
            temperature: smc.temperature,
            adapter_watts,
            adapter_voltage: battery.as_ref().map(|snapshot| snapshot.voltage as f32 / 1000.0).unwrap_or_default(),
            adapter_amperage: battery.as_ref().map(|snapshot| snapshot.amperage as f32 / 1000.0).unwrap_or_default(),
        },
    }
}

pub enum SenderMessage {
    ImmediateSend,
    ChangeInterval(Duration),
    ChangeStatusBarItem(StatusBarItem),
    StatusBarShowCharging(bool),
}

pub fn status_bar_text(
    smc: &SMCPowerData,
    status_bar_item: &StatusBarItem,
    show_charging: bool,
) -> f32 {
    if smc.is_charging() && show_charging {
        return smc.delivery_rate;
    }
    match status_bar_item {
        StatusBarItem::System => smc.system_total,
        StatusBarItem::Screen => smc.brightness,
        StatusBarItem::Heatpipe => smc.heatpipe,
    }
}

impl PowerUpdatedEvent {
    pub fn new(value: f32) -> Self {
        Self(format!("{:.1} w", value))
    }

    pub fn new_with(
        smc: &SMCPowerData,
        status_bar_item: &StatusBarItem,
        show_charging: bool,
    ) -> Self {
        Self::new(status_bar_text(smc, status_bar_item, show_charging))
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Event, Type)]
#[serde(rename_all = "camelCase")]
pub struct PowerTickEvent {
    pub data: NormalizedResource,
}

pub fn start_sender<R: Runtime>(
    app: &impl Manager<R>,
    mut rx: mpsc::Receiver<SenderMessage>,
) -> async_runtime::JoinHandle<()> {
    let app = app.app_handle().clone();

    let mut timer = time::interval(Duration::from_millis(
        app.pinia()
            .try_get::<u64>("preference", "updateInterval")
            .unwrap_or(2000),
    ));
    let mut status_bar_item = app
        .pinia()
        .try_get::<StatusBarItem>("preference", "statusBarItem")
        .unwrap_or(StatusBarItem::System);
    let mut show_charging = app
        .pinia()
        .try_get::<bool>("preference", "showCharging")
        .unwrap_or(true);

    async_runtime::spawn(async move {
        loop {
            select! {
                _ = timer.tick() => {
                    if let Some((smc, data)) = read_local_power_data() {
                        let _ = PowerUpdatedEvent::new_with(&smc, &status_bar_item, show_charging)
                            .emit(&app);
                        let _ = PowerTickEvent { data }.emit(&app);
                    }
                }
                Some(msg) = rx.recv() => match msg {
                    SenderMessage::ImmediateSend => {
                        if let Some((smc, data)) = read_local_power_data() {
                            let _ = PowerUpdatedEvent::new_with(&smc, &status_bar_item, show_charging)
                                .emit(&app);
                            let _ = PowerTickEvent { data }.emit(&app);
                        }
                    },
                    SenderMessage::ChangeInterval(interval) => {
                        timer = time::interval(if interval < Duration::from_millis(500) {
                            log::warn!("interval is too small, set to 500ms");
                            Duration::from_millis(500)
                        } else {
                            interval
                        });
                    },
                    SenderMessage::ChangeStatusBarItem(item) => {
                        status_bar_item = item;
                        if let Some((smc, _)) = read_local_power_data() {
                            let _ = PowerUpdatedEvent::new_with(&smc, &status_bar_item, show_charging)
                                .emit(&app);
                        }
                    },
                    SenderMessage::StatusBarShowCharging(show) => {
                        show_charging = show;
                        if let Some((smc, _)) = read_local_power_data() {
                            let _ = PowerUpdatedEvent::new_with(&smc, &status_bar_item, show_charging)
                                .emit(&app);
                        }
                    }
                }
            }
        }
    })
}

pub fn setup_sender_with_events<R: Runtime>(app: &impl Manager<R>) {
    let app = app.app_handle();
    let (sender_tx, rx) = mpsc::channel(10);
    start_sender(app, rx);

    // send an immediate update when the main window is loaded
    let tx = sender_tx.clone();
    WindowLoadedEvent::listen(app, move |_| {
        let tx = tx.clone();
        async_runtime::spawn(async move {
            tx.send(SenderMessage::ImmediateSend).await.unwrap();
        });
    });

    let tx = sender_tx.clone();
    PreferenceEvent::listen(app, move |event| {
        if let Some(msg) = match event.payload {
            PreferenceEvent::UpdateInterval(interval) => Some(SenderMessage::ChangeInterval(
                Duration::from_millis(interval.into()),
            )),
            PreferenceEvent::StatusBarItem(item) => Some(SenderMessage::ChangeStatusBarItem(item)),
            PreferenceEvent::StatusBarShowCharging(show) => {
                Some(SenderMessage::StatusBarShowCharging(show))
            }
            PreferenceEvent::Language(_) => {
                // No need to send, perform some menu refreshing
                None
            }
            _ => None,
        } {
            let tx = tx.clone();
            async_runtime::spawn(async move {
                tx.send(msg).await.unwrap();
            });
        }
    });
}
