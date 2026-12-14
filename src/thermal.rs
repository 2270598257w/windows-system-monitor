//! 温度与传感器：ACPI 热区、LibreHardwareMonitor / OpenHardwareMonitor、GPU、磁盘。

use serde::Serialize;
use sysinfo::Components;

use crate::disk::DiskInfo;
use crate::gpu::GpuList;
use crate::util::{NS_CIMV2, NS_LHM, NS_OHM, NS_WMI, Wmi, row_f64, row_str};

#[derive(Debug, Clone, Default, Serialize)]
pub struct ThermalSensor {
    pub label: String,
    /// 设备归属（CPU / GPU / 主板 / 磁盘等）。
    #[serde(default)]
    pub device: String,
    pub temperature_c: f64,
    pub max_c: Option<f64>,
    pub critical_c: Option<f64>,
    pub source: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct FanSensor {
    pub label: String,
    pub rpm: Option<f64>,
    pub percent: Option<f64>,
    pub source: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct VoltageSensor {
    pub label: String,
    #[serde(default)]
    pub device: String,
    pub volts: f64,
    pub source: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PowerSensor {
    pub label: String,
    #[serde(default)]
    pub device: String,
    pub watts: f64,
    pub source: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ThermalInfo {
    pub cpu_temperature_c: Option<f64>,
    pub cpu_temperature_source: Option<String>,
    pub max_temperature_c: Option<f64>,
    pub sensors: Vec<ThermalSensor>,
    pub fans: Vec<FanSensor>,
    pub voltages: Vec<VoltageSensor>,
    pub powers: Vec<PowerSensor>,
    pub notes: Vec<String>,
}

fn plausible_temp(t: f64) -> bool {
    (-40.0..=150.0).contains(&t)
}

/// 从 LHM Identifier（如 `/lpc/nct6687d/0/voltage/0`）推导设备归属。
fn lhm_device(identifier: Option<&str>, label: &str, kind: &str) -> String {
    let id = identifier.unwrap_or("").to_ascii_lowercase();
    let text = format!("{id} {label}").to_ascii_lowercase();
    if id.contains("/cpu/") || text.contains("cpu") || text.contains("core") {
        "CPU".into()
    } else if id.contains("/gpu/") || text.contains("gpu") || text.contains("nvidia") || text.contains("radeon") {
        "GPU".into()
    } else if id.contains("/hdd/") || id.contains("/ssd/") || text.contains("disk") {
        "磁盘".into()
    } else if id.contains("/lpc/") || id.contains("/motherboard/") || text.contains("motherboard") || text.contains("mainboard") {
        "主板".into()
    } else if kind == "Voltage" || kind == "Power" {
        "主板/电源".into()
    } else {
        "其他".into()
    }
}

pub fn sensor_source_short(source: &str) -> &'static str {
    if source.contains("LibreHardwareMonitor") {
        "LHM"
    } else if source.contains("OpenHardwareMonitor") {
        "OHM"
    } else if source.contains("NVML") {
        "NVML"
    } else if source.contains("ACPI") {
        "ACPI"
    } else if source.contains("SMART") || source.contains("Storage") {
        "SMART"
    } else {
        "系统"
    }
}

pub fn collect(
    components: &Components,
    gpus: &GpuList,
    disks: &DiskInfo,
    wmi: &mut Wmi,
) -> ThermalInfo {
    let mut info = ThermalInfo::default();

    // ---- sysinfo 组件（Windows 上通常为空） ----
    for c in components.iter() {
        if let Some(t) = c.temperature() {
            if plausible_temp(t as f64) {
                info.sensors.push(ThermalSensor {
                    label: c.label().to_string(),
                    device: "其他".into(),
                    temperature_c: t as f64,
                    max_c: c.max().map(|v| v as f64),
                    critical_c: c.critical().map(|v| v as f64),
                    source: "sysinfo".to_string(),
                });
            }
        }
    }

    // ---- ACPI 热区（单位：0.1 K） ----
    for row in wmi.rows(
        NS_WMI,
        "SELECT InstanceName, CurrentTemperature, CriticalTripPoint FROM MSAcpi_ThermalZoneTemperature",
    ) {
        let Some(raw) = row_f64(&row, "CurrentTemperature") else {
            continue;
        };
        let c = raw / 10.0 - 273.15;
        if !plausible_temp(c) {
            continue;
        }
        info.sensors.push(ThermalSensor {
            label: row_str(&row, "InstanceName").unwrap_or_else(|| "ACPI 热区".to_string()),
            device: "主板".into(),
            temperature_c: c,
            max_c: None,
            critical_c: row_f64(&row, "CriticalTripPoint").map(|v| v / 10.0 - 273.15),
            source: "ACPI".to_string(),
        });
    }

    // ---- Win32_TemperatureProbe ----
    for row in wmi.rows(
        NS_CIMV2,
        "SELECT Name, CurrentReading, MaxReadable, MinReadable FROM Win32_TemperatureProbe",
    ) {
        if let Some(v) = row_f64(&row, "CurrentReading") {
            if plausible_temp(v) {
                info.sensors.push(ThermalSensor {
                    label: row_str(&row, "Name").unwrap_or_else(|| "温度探针".to_string()),
                    device: "主板".into(),
                    temperature_c: v,
                    max_c: row_f64(&row, "MaxReadable"),
                    critical_c: None,
                    source: "WMI TemperatureProbe".to_string(),
                });
            }
        }
    }

    // ---- LibreHardwareMonitor / OpenHardwareMonitor ----
    for (ns, source) in [(NS_LHM, "LibreHardwareMonitor"), (NS_OHM, "OpenHardwareMonitor")] {
        let rows = wmi.rows(
            ns,
            "SELECT Name, SensorType, Value, Min, Max, Identifier FROM Sensor",
        );
        if rows.is_empty() {
            continue;
        }
        for row in rows {
            let label = row_str(&row, "Name").unwrap_or_else(|| "传感器".to_string());
            let kind = row_str(&row, "SensorType").unwrap_or_default();
            let identifier = row_str(&row, "Identifier");
            let device = lhm_device(identifier.as_deref(), &label, &kind);
            let value = row_f64(&row, "Value");
            match kind.as_str() {
                "Temperature" => {
                    if let Some(v) = value {
                        if plausible_temp(v) {
                            info.sensors.push(ThermalSensor {
                                label,
                                device: device.clone(),
                                temperature_c: v,
                                max_c: row_f64(&row, "Max"),
                                critical_c: None,
                                source: source.to_string(),
                            });
                        }
                    }
                }
                "Fan" => info.fans.push(FanSensor {
                    label,
                    rpm: value,
                    percent: None,
                    source: source.to_string(),
                }),
                "Voltage" => {
                    if let Some(v) = value {
                        info.voltages.push(VoltageSensor {
                            label,
                            device: device.clone(),
                            volts: v,
                            source: source.to_string(),
                        });
                    }
                }
                "Power" => {
                    if let Some(v) = value {
                        info.powers.push(PowerSensor {
                            label,
                            device: device.clone(),
                            watts: v,
                            source: source.to_string(),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    // ---- GPU 温度 ----
    for g in &gpus.devices {
        if let Some(t) = g.temperature_c {
            info.sensors.push(ThermalSensor {
                label: format!("{} (GPU)", g.name),
                device: "GPU".into(),
                temperature_c: t as f64,
                max_c: None,
                critical_c: g.shutdown_threshold_c.map(|v| v as f64),
                source: if g.source == "NVML" { "NVML".to_string() } else { g.source.clone() },
            });
        }
        if let Some(pct) = g.fan_speed_percent {
            info.fans.push(FanSensor {
                label: format!("{} 风扇", g.name),
                rpm: g.fan_rpm.map(|v| v as f64),
                percent: Some(pct as f64),
                source: g.source.clone(),
            });
        }
        if let Some(w) = g.power_draw_watts {
            info.powers.push(PowerSensor {
                label: format!("{} 功耗", g.name),
                device: "GPU".into(),
                watts: w,
                source: g.source.clone(),
            });
        }
    }

    // ---- 磁盘温度 ----
    for d in &disks.physical {
        if let Some(t) = d.temperature_c {
            info.sensors.push(ThermalSensor {
                device: "磁盘".into(),
                label: format!(
                    "{} (磁盘)",
                    d.model.clone().unwrap_or_else(|| "物理盘".to_string())
                ),
                temperature_c: t,
                max_c: None,
                critical_c: None,
                source: d
                    .temperature_source
                    .clone()
                    .unwrap_or_else(|| "磁盘".to_string()),
            });
        }
    }

    // ---- 汇总 ----
    info.max_temperature_c = info
        .sensors
        .iter()
        .map(|s| s.temperature_c)
        .filter(|t| plausible_temp(*t))
        .fold(None, |acc: Option<f64>, t| match acc {
            Some(m) if m >= t => Some(m),
            _ => Some(t),
        });

    if let Some(cpu) = info
        .sensors
        .iter()
        .find(|s| s.source.starts_with("LibreHardwareMonitor") && s.label.contains("CPU Package"))
        .or_else(|| {
            info.sensors
                .iter()
                .find(|s| s.source.starts_with("OpenHardwareMonitor") && s.label.contains("CPU"))
        })
        .or_else(|| info.sensors.iter().find(|s| s.label.contains("CPU")))
        .or_else(|| info.sensors.iter().find(|s| s.source == "ACPI"))
    {
        info.cpu_temperature_c = Some(cpu.temperature_c);
        info.cpu_temperature_source = Some(format!("{} · {}", cpu.source, cpu.label));
    }

    if info.sensors.is_empty() {
        info.notes.push(
            "未获取到任何温度传感器。Windows 默认不暴露 CPU/主板温度：以管理员身份运行 \
             LibreHardwareMonitor 并开启其 WMI 提供程序后，本内核会自动读取 CPU/主板/风扇/电压传感器。"
                .to_string(),
        );
    } else if info.cpu_temperature_c.is_none() {
        info.notes.push(
            "CPU/主板温度未获取（Windows 不暴露 CPU 温度传感器）。以管理员身份运行 \
             LibreHardwareMonitor 并开启其 WMI 提供程序后，本内核会自动读取 CPU/主板/风扇/电压/功耗传感器。"
                .to_string(),
        );
    }

    info
}
