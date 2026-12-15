//! 硬盘：物理盘（型号/接口/健康/温度/磨损/通电时长/IO 速率）、卷（容量/占用/IO）、SMART 预测。

use std::collections::HashMap;
use std::time::Instant;

use serde::Serialize;
use sysinfo::Disks;

use crate::util::{
    NS_CIMV2, NS_STORAGE, NS_WMI, Wmi, is_elevated, row_bool, row_bytes, row_f64, row_list,
    row_str, row_u64,
};

#[derive(Debug, Clone, Default, Serialize)]
pub struct DiskIo {
    pub read_bytes_per_sec: Option<f64>,
    pub write_bytes_per_sec: Option<f64>,
    pub read_iops: Option<f64>,
    pub write_iops: Option<f64>,
    pub avg_queue_length: Option<f64>,
    pub percent_busy: Option<f64>,
    /// 平均每次读写的耗时（毫秒）。磁盘"卡不卡"最直接的指标：
    /// 速率再高，只要这个值大，程序打开文件、启动就会明显顿。
    pub avg_transfer_ms: Option<f64>,
    pub total_read_bytes: Option<u64>,
    pub total_written_bytes: Option<u64>,
    pub read_ops_total: Option<u64>,
    pub write_ops_total: Option<u64>,
    /// 本次读取到的原始累计计数器（不输出），供下一次采样做差分。
    #[serde(skip)]
    pub raw: DiskRawCounters,
}

/// 单块物理盘的原始累计计数器（时间类计数器单位为 100ns）。
#[derive(Debug, Clone, Default)]
pub struct DiskRawCounters {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub read_ops: u64,
    pub write_ops: u64,
    /// `% Disk Time` 的累计值。
    pub percent_time: Option<u64>,
    /// `Avg. Disk sec/Transfer` 的累计耗时。
    pub avg_sec: Option<u64>,
    /// `Avg. Disk Queue Length` 的累计值。
    pub queue: Option<u64>,
    /// 读写总次数（延迟的分母）。
    pub transfers: Option<u64>,
    /// 采样时间戳，与上面几个计数器同一时钟。
    pub timestamp: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PhysicalDisk {
    pub device_id: Option<String>,
    /// WMI `ObjectId`，用来和可靠性计数器的行对齐（两边的 DeviceId 未必一致）。
    pub object_id: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub firmware: Option<String>,
    pub pnp_device_id: Option<String>,
    pub interface_type: Option<String>,
    pub bus_type: Option<String>,
    pub media_type: Option<String>,
    pub size_bytes: Option<u64>,
    pub partitions: Option<u64>,
    pub bytes_per_sector: Option<u64>,
    pub health_status: Option<String>,
    pub operational_status: Option<String>,
    pub status: Option<String>,
    pub spindle_speed_rpm: Option<u64>,
    pub temperature_c: Option<f64>,
    pub temperature_source: Option<String>,
    pub wear_percent: Option<f64>,
    pub power_on_hours: Option<u64>,
    pub start_stop_cycles: Option<u64>,
    pub load_unload_cycles: Option<u64>,
    pub read_errors_total: Option<u64>,
    pub write_errors_total: Option<u64>,
    pub read_latency_max_ms: Option<f64>,
    pub write_latency_max_ms: Option<f64>,
    /// 该物理盘上的盘符/访问路径（由 MSFT_Partition.DriveLetter 映射）。
    pub volume_mounts: Vec<String>,
    pub io: DiskIo,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct VolumeInfo {
    pub mount_point: String,
    pub name: Option<String>,
    pub file_system: Option<String>,
    pub kind: Option<String>,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub usage_percent: f64,
    pub is_removable: bool,
    pub is_read_only: bool,
    pub io: DiskIo,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SmartAttribute {
    pub id: u8,
    pub name: String,
    pub value: u8,
    pub worst: u8,
    /// 48 位原始值（部分厂商在高位放附加信息）。
    pub raw: u64,
    /// 低 32 位原始值，多数属性的实际含义值。
    pub raw32: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SmartDevice {
    pub instance: Option<String>,
    pub predict_failure: Option<bool>,
    pub temperature_c: Option<f64>,
    pub power_on_hours: Option<u64>,
    pub wear_percent: Option<f64>,
    pub reallocated_sectors: Option<u64>,
    pub pending_sectors: Option<u64>,
    pub uncorrectable_sectors: Option<u64>,
    pub attributes: Vec<SmartAttribute>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct DiskInfo {
    pub physical: Vec<PhysicalDisk>,
    pub volumes: Vec<VolumeInfo>,
    pub smart_devices: Vec<SmartDevice>,
    pub total_read_bytes: u64,
    pub total_written_bytes: u64,
    pub notes: Vec<String>,
    /// 物理盘性能计数器本次读取的时刻；速率必须按"两次读取之间"的真实间隔计算。
    #[serde(skip)]
    pub phys_sampled_at: Option<Instant>,
}

/// 物理盘性能计数器的原始累计值：磁盘编号 -> 原始计数器。
#[derive(Debug, Clone, Default)]
pub struct DiskCounters {
    pub per_disk: HashMap<usize, DiskRawCounters>,
    /// 读取这些计数器的时间点。
    pub at: Option<Instant>,
}

impl DiskInfo {
    pub fn counters(&self) -> DiskCounters {
        let mut per_disk = HashMap::new();
        for p in &self.physical {
            let Some(idx) = disk_index_of(p.device_id.as_deref()) else {
                continue;
            };
            per_disk.insert(idx, p.io.raw.clone());
        }
        DiskCounters {
            per_disk,
            at: self.phys_sampled_at,
        }
    }
}

/// 物理盘编号：兼容 `0`（MSFT_PhysicalDisk）与 `\\.\PHYSICALDRIVE0`（Win32_DiskDrive）。
fn disk_index_of(device_id: Option<&str>) -> Option<usize> {
    let id = device_id?;
    trailing_number(id)?.parse::<usize>().ok()
}

/// 查询 MSFT_Partition，把盘符挂到对应物理盘。
/// `DriveLetter` 在 WMI 中可能是字符、字符串或空值，因此同时兼容 `AccessPaths`。
fn attach_volume_mounts(physical: &mut [PhysicalDisk], wmi: &mut Wmi) {
    for p in physical.iter_mut() {
        p.volume_mounts.clear();
    }
    for row in wmi.rows(
        NS_STORAGE,
        "SELECT DiskNumber, DriveLetter, AccessPaths FROM MSFT_Partition",
    ) {
        let Some(disk_no) = row_u64(&row, "DiskNumber") else {
            continue;
        };
        let Some(p) = physical
            .iter_mut()
            .find(|p| disk_index_of(p.device_id.as_deref()) == Some(disk_no as usize))
        else {
            continue;
        };
        let mut mounts: Vec<String> = Vec::new();
        if let Some(letter) = row_str(&row, "DriveLetter") {
            let letter = letter.trim().trim_end_matches('\\');
            if !letter.is_empty() && letter.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            {
                let c = letter.chars().next().unwrap().to_ascii_uppercase();
                mounts.push(format!("{c}:"));
            }
        }
        for path in row_list(&row, "AccessPaths") {
            let path = path.trim();
            if path.len() >= 2 && path.as_bytes()[1] == b':' {
                let c = path.chars().next().unwrap().to_ascii_uppercase();
                let m = format!("{c}:");
                if !mounts.contains(&m) {
                    mounts.push(m);
                }
            }
        }
        for m in mounts {
            if !p.volume_mounts.contains(&m) {
                p.volume_mounts.push(m);
            }
        }
    }
    for p in physical.iter_mut() {
        p.volume_mounts.sort();
    }
}

/// 读取物理盘原始性能计数并按真实采样间隔计算速率。
///
/// 间隔取"上一次读取计数器"到"这一次读取计数器"的真实时间差（`prev.at`），
/// 只有拿不到上一次时间点时才退回 `fallback_elapsed`。返回本次读取的时间点。
fn update_physical_rates(
    physical: &mut [PhysicalDisk],
    wmi: &mut Wmi,
    prev: Option<&DiskCounters>,
    fallback_elapsed: f64,
) -> Option<Instant> {
    let at = Instant::now();
    let elapsed = prev
        .and_then(|c| c.at)
        .map(|t| at.duration_since(t).as_secs_f64())
        .filter(|e| *e > 0.0)
        .unwrap_or(fallback_elapsed);
    let elapsed = if elapsed > 0.0 { elapsed } else { 1.0 };
    for row in wmi.rows(
        NS_CIMV2,
        "SELECT Name, DiskReadBytesPersec, DiskWriteBytesPersec, DiskReadsPersec, \
         DiskWritesPersec, PercentDiskTime, AvgDisksecPerTransfer, AvgDiskQueueLength, \
         DiskTransfersPersec, Timestamp_PerfTime FROM Win32_PerfRawData_PerfDisk_PhysicalDisk",
    ) {
        let Some(name) = row_str(&row, "Name") else {
            continue;
        };
        let idx = name
            .split_whitespace()
            .next()
            .and_then(|n| n.parse::<usize>().ok());
        let Some(idx) = idx else { continue };
        let Some(p) = physical
            .iter_mut()
            .find(|p| disk_index_of(p.device_id.as_deref()) == Some(idx))
        else {
            continue;
        };

        let read_bytes = row_u64(&row, "DiskReadBytesPersec");
        let write_bytes = row_u64(&row, "DiskWriteBytesPersec");
        let read_ops = row_u64(&row, "DiskReadsPersec");
        let write_ops = row_u64(&row, "DiskWritesPersec");

        p.io.total_read_bytes = read_bytes;
        p.io.total_written_bytes = write_bytes;
        p.io.read_ops_total = read_ops;
        p.io.write_ops_total = write_ops;

        let now = DiskRawCounters {
            read_bytes: read_bytes.unwrap_or(0),
            write_bytes: write_bytes.unwrap_or(0),
            read_ops: read_ops.unwrap_or(0),
            write_ops: write_ops.unwrap_or(0),
            percent_time: row_u64(&row, "PercentDiskTime"),
            avg_sec: row_u64(&row, "AvgDisksecPerTransfer"),
            queue: row_u64(&row, "AvgDiskQueueLength"),
            transfers: row_u64(&row, "DiskTransfersPersec"),
            timestamp: row_u64(&row, "Timestamp_PerfTime"),
        };

        if let Some(old) = prev.and_then(|c| c.per_disk.get(&idx)) {
            let rate = |now: u64, old: u64| -> Option<f64> {
                (now >= old).then(|| (now - old) as f64 / elapsed)
            };
            p.io.read_bytes_per_sec = rate(now.read_bytes, old.read_bytes);
            p.io.write_bytes_per_sec = rate(now.write_bytes, old.write_bytes);
            p.io.read_iops = rate(now.read_ops, old.read_ops);
            p.io.write_iops = rate(now.write_ops, old.write_ops);

            // 占比类计数器用两次采样的时间戳差作分母，不受定时器抖动影响。
            let span = match (now.timestamp, old.timestamp) {
                (Some(t), Some(o)) if t > o => Some(t - o),
                _ => None,
            };
            let delta = |a: Option<u64>, b: Option<u64>| -> Option<u64> {
                match (a, b) {
                    (Some(a), Some(b)) if a >= b => Some(a - b),
                    _ => None,
                }
            };
            if let Some(span) = span {
                let span = span as f64;
                p.io.percent_busy = delta(now.percent_time, old.percent_time)
                    .map(|d| d as f64 * 100.0 / span)
                    .map(|v| v.min(100.0));
                p.io.avg_queue_length =
                    delta(now.queue, old.queue).map(|d| d as f64 / span);
            }
            // 每次传输的平均耗时：累计耗时 / 累计次数，100ns → 毫秒。
            if let (Some(sec), Some(transfers)) = (
                delta(now.avg_sec, old.avg_sec),
                delta(now.transfers, old.transfers),
            ) {
                if transfers > 0 {
                    p.io.avg_transfer_ms = Some(sec as f64 / transfers as f64 / 10_000.0);
                }
            }
        }
        p.io.raw = now;
    }
    Some(at)
}

fn media_type_name(code: String) -> String {
    match code.as_str() {
        "0" => "未指定".to_string(),
        "3" => "HDD".to_string(),
        "4" => "SSD".to_string(),
        "5" => "SCM".to_string(),
        other => format!("类型 {other}"),
    }
}

fn bus_type_name(code: String) -> String {
    match code.as_str() {
        "1" => "SCSI".to_string(),
        "2" => "ATAPI".to_string(),
        "3" => "ATA".to_string(),
        "4" => "IEEE1394".to_string(),
        "5" => "SSA".to_string(),
        "6" => "光纤通道".to_string(),
        "7" => "USB".to_string(),
        "8" => "RAID".to_string(),
        "9" => "iSCSI".to_string(),
        "10" => "SAS".to_string(),
        "11" => "SATA".to_string(),
        "12" => "SD".to_string(),
        "13" => "MMC".to_string(),
        "17" => "NVMe".to_string(),
        "18" => "SCSI over PCIe".to_string(),
        other => format!("总线 {other}"),
    }
}

pub fn collect(
    disks: &Disks,
    elapsed_secs: f64,
    // 物理盘原始计数器两次"完整采集"之间的真实间隔（可能是 30 秒）。
    // 卷速率用 elapsed_secs，物理盘速率必须用这个值，否则会周期性放大几十倍。
    phys_elapsed_secs: f64,
    wmi: &mut Wmi,
    prev: Option<&DiskCounters>,
    fast: bool,
    base: Option<&DiskInfo>,
) -> DiskInfo {
    let mut info = DiskInfo::default();
    let elapsed = if elapsed_secs > 0.0 { elapsed_secs } else { 1.0 };
    let phys_elapsed = if phys_elapsed_secs > 0.0 {
        phys_elapsed_secs
    } else {
        elapsed
    };

    // ---- 卷（sysinfo） ----
    for d in disks.iter() {
        let total = d.total_space();
        let avail = d.available_space();
        let used = total.saturating_sub(avail);
        let usage = d.usage();
        info.total_read_bytes = info.total_read_bytes.saturating_add(usage.total_read_bytes);
        info.total_written_bytes = info
            .total_written_bytes
            .saturating_add(usage.total_written_bytes);
        info.volumes.push(VolumeInfo {
            mount_point: d.mount_point().to_string_lossy().to_string(),
            name: Some(d.name().to_string_lossy().to_string()).filter(|s| !s.is_empty()),
            file_system: Some(d.file_system().to_string_lossy().to_string())
                .filter(|s| !s.is_empty()),
            kind: Some(d.kind().to_string()),
            total_bytes: total,
            used_bytes: used,
            available_bytes: avail,
            usage_percent: if total > 0 {
                used as f64 * 100.0 / total as f64
            } else {
                0.0
            },
            is_removable: d.is_removable(),
            is_read_only: d.is_read_only(),
            io: DiskIo {
                read_bytes_per_sec: Some(usage.read_bytes as f64 / elapsed),
                write_bytes_per_sec: Some(usage.written_bytes as f64 / elapsed),
                read_iops: None,
                write_iops: None,
                avg_queue_length: None,
                percent_busy: None,
                avg_transfer_ms: None,
                total_read_bytes: Some(usage.total_read_bytes),
                total_written_bytes: Some(usage.total_written_bytes),
                read_ops_total: None,
                write_ops_total: None,
                raw: DiskRawCounters::default(),
            },
        });
    }

    // ---- 物理盘：硬件信息复用缓存，但读写速率每秒更新 ----
    if fast {
        if let Some(b) = base {
            info.physical = b.physical.clone();
            info.smart_devices = b.smart_devices.clone();
            info.notes = b.notes.clone();
            info.phys_sampled_at =
                update_physical_rates(&mut info.physical, wmi, prev, phys_elapsed);
            return info;
        }
    }

    let mut physical: Vec<PhysicalDisk> = Vec::new();
    for row in wmi.rows(
        NS_STORAGE,
        "SELECT ObjectId, DeviceId, FriendlyName, MediaType, BusType, Size, HealthStatus, \
         OperationalStatus, SerialNumber, FirmwareVersion, SpindleSpeed, PhysicalLocation \
         FROM MSFT_PhysicalDisk",
    ) {
        physical.push(PhysicalDisk {
            device_id: row_str(&row, "DeviceId"),
            object_id: row_str(&row, "ObjectId"),
            model: row_str(&row, "FriendlyName"),
            serial: row_str(&row, "SerialNumber"),
            firmware: row_str(&row, "FirmwareVersion"),
            media_type: row_str(&row, "MediaType").map(media_type_name),
            bus_type: row_str(&row, "BusType").map(bus_type_name),
            size_bytes: row_u64(&row, "Size"),
            health_status: row_str(&row, "HealthStatus").map(health_status_name),
            operational_status: row_str(&row, "OperationalStatus"),
            spindle_speed_rpm: row_u64(&row, "SpindleSpeed"),
            ..Default::default()
        });
    }

    // Win32_DiskDrive 补充/兜底
    let win32: Vec<_> = wmi
        .rows(
            NS_CIMV2,
            "SELECT DeviceID, Model, SerialNumber, InterfaceType, MediaType, Size, Partitions, \
             Status, PNPDeviceID, FirmwareRevision, BytesPerSector FROM Win32_DiskDrive",
        )
        .into_iter()
        .map(|row| {
            (
                row_str(&row, "DeviceID"),
                row_str(&row, "Model"),
                row_str(&row, "SerialNumber"),
                row_str(&row, "InterfaceType"),
                row_str(&row, "MediaType"),
                row_u64(&row, "Size"),
                row_u64(&row, "Partitions"),
                row_str(&row, "Status"),
                row_str(&row, "PNPDeviceID"),
                row_str(&row, "FirmwareRevision"),
                row_u64(&row, "BytesPerSector"),
            )
        })
        .collect();

    if physical.is_empty() {
        for (device_id, model, serial, iface, media, size, parts, status, pnp, fw, bps) in &win32 {
            physical.push(PhysicalDisk {
                device_id: device_id.clone(),
                model: model.clone(),
                serial: serial.clone(),
                firmware: fw.clone(),
                pnp_device_id: pnp.clone(),
                interface_type: iface.clone(),
                media_type: media.clone(),
                size_bytes: *size,
                partitions: *parts,
                bytes_per_sector: *bps,
                status: status.clone(),
                ..Default::default()
            });
        }
    } else {
        for (device_id, model, serial, iface, media, size, parts, status, pnp, fw, bps) in &win32 {
            let idx = physical.iter().position(|p| {
                match (p.device_id.as_deref(), device_id.as_deref()) {
                    (Some(id), Some(d)) => Some(id.to_string()) == trailing_number(d),
                    _ => false,
                }
            });
            let Some(i) = idx else { continue };
            let p = &mut physical[i];
            if p.model.is_none() {
                p.model = model.clone();
            }
            if p.serial.is_none() {
                p.serial = serial.clone();
            }
            if p.interface_type.is_none() {
                p.interface_type = iface.clone();
            }
            if p.media_type.is_none() {
                p.media_type = media.clone();
            }
            if p.size_bytes.is_none() {
                p.size_bytes = *size;
            }
            if p.partitions.is_none() {
                p.partitions = *parts;
            }
            if p.status.is_none() {
                p.status = status.clone();
            }
            if p.pnp_device_id.is_none() {
                p.pnp_device_id = pnp.clone();
            }
            if p.firmware.is_none() {
                p.firmware = fw.clone();
            }
            if p.bytes_per_sector.is_none() {
                p.bytes_per_sector = *bps;
            }
        }
    }

    // ---- 可靠性计数：温度、磨损、通电时长、错误、延迟（需管理员权限） ----
    if is_elevated() {
        let mut unmatched: Vec<usize> = (0..physical.len()).collect();
        for row in wmi.rows(
            NS_STORAGE,
            "SELECT ObjectId, DeviceId, Temperature, Wear, PowerOnHours, ReadErrorsTotal, \
             WriteErrorsTotal, ReadLatencyMax, WriteLatencyMax, StartStopCycleCount, \
             LoadUnloadCycleCount FROM MSFT_StorageReliabilityCounter",
        ) {
            let id = row_str(&row, "DeviceId");
            let object_id = row_str(&row, "ObjectId");
            // DeviceId 两边未必一致（NVMe 常见），依次按 DeviceId、编号、ObjectId 里的 GUID 对齐，
            // 都对不上时再按剩下的顺序配对
            let found = physical.iter().position(|p| {
                matches!((p.device_id.as_deref(), id.as_deref()), (Some(a), Some(b)) if a == b)
            });
            let found = found.or_else(|| {
                physical.iter().position(|p| {
                    matches!(
                        (
                            p.device_id.as_deref().and_then(trailing_number),
                            id.as_deref().and_then(trailing_number)
                        ),
                        (Some(a), Some(b)) if a == b
                    )
                })
            });
            let found = found.or_else(|| {
                let want = object_id.as_deref().and_then(object_id_key);
                want.and_then(|w| {
                    physical.iter().position(|p| {
                        p.object_id
                            .as_deref()
                            .and_then(object_id_key)
                            .map(|k| k == w)
                            .unwrap_or(false)
                    })
                })
            });
            let found = match found {
                Some(i) => Some(i),
                None if unmatched.len() == 1 => unmatched.first().copied(),
                None => None,
            };
            let Some(i) = found else { continue };
            unmatched.retain(|x| *x != i);
            let p = &mut physical[i];
            p.temperature_c = row_f64(&row, "Temperature");
            p.temperature_source = Some("StorageReliabilityCounter".to_string());
            p.wear_percent = row_f64(&row, "Wear");
            p.power_on_hours = row_u64(&row, "PowerOnHours");
            p.read_errors_total = row_u64(&row, "ReadErrorsTotal");
            p.write_errors_total = row_u64(&row, "WriteErrorsTotal");
            p.read_latency_max_ms = row_f64(&row, "ReadLatencyMax");
            p.write_latency_max_ms = row_f64(&row, "WriteLatencyMax");
            p.start_stop_cycles = row_u64(&row, "StartStopCycleCount");
            p.load_unload_cycles = row_u64(&row, "LoadUnloadCycleCount");
        }
    }

    // ---- 盘符到物理盘的映射（只需完整采集时查询） ----
    attach_volume_mounts(&mut physical, wmi);

    // ---- 性能计数器：原始累计值 + 相邻快照求速率（格式化计数器每次要采样约 1 秒） ----
    let phys_at = update_physical_rates(&mut physical, wmi, prev, phys_elapsed);

    // ---- SMART（需管理员权限）：故障预测 + 属性解析 ----
    if is_elevated() {
        let mut predict: HashMap<String, bool> = HashMap::new();
        for row in wmi.rows(
            NS_WMI,
            "SELECT InstanceName, PredictFailure FROM MSStorageDriver_FailurePredictStatus",
        ) {
            if let (Some(i), Some(p)) = (
                row_str(&row, "InstanceName"),
                row_bool(&row, "PredictFailure"),
            ) {
                predict.insert(i, p);
            }
        }

        for row in wmi.rows(
            NS_WMI,
            "SELECT InstanceName, VendorSpecific FROM MSStorageDriver_ATAPISmartData",
        ) {
            let instance = row_str(&row, "InstanceName");
            let data = row_bytes(&row, "VendorSpecific");
            if data.len() < 14 {
                continue;
            }
            let mut dev = parse_smart(instance.clone(), &data);
            if let Some(i) = &instance {
                dev.predict_failure = predict.get(i).copied();
            }

            // 把解析结果回填到能对上的物理盘
            let matched = instance.as_deref().and_then(|i| {
                physical.iter_mut().find(|p| {
                    smart_matches_model(i, p.model.as_deref().unwrap_or(""))
                })
            });
            if let Some(p) = matched {
                if p.temperature_c.is_none() {
                    p.temperature_c = dev.temperature_c;
                    p.temperature_source = Some("SMART".to_string());
                }
                p.power_on_hours = p.power_on_hours.or(dev.power_on_hours);
                p.wear_percent = p.wear_percent.or(dev.wear_percent);
            }
            info.smart_devices.push(dev);
        }

        let without_smart: Vec<String> = physical
            .iter()
            .filter(|p| {
                !info
                    .smart_devices
                    .iter()
                    .any(|s| {
                        s.instance
                            .as_deref()
                            .map(|i| smart_matches_model(i, p.model.as_deref().unwrap_or("")))
                            .unwrap_or(false)
                    })
            })
            .filter_map(|p| p.model.clone())
            .collect();
        if !without_smart.is_empty() {
            info.notes.push(format!(
                "以下磁盘未通过 WMI 暴露 SMART 数据（常见于 NVMe/USB）：{}",
                without_smart.join("、")
            ));
        }
    } else {
        info.notes.push(
            "磁盘温度/磨损/通电时长/SMART 需管理员权限：以管理员身份运行本程序即可获取。"
                .to_string(),
        );
    }

    info.physical = physical;
    info.phys_sampled_at = phys_at;
    info
}

fn smart_attr_name(id: u8) -> &'static str {
    match id {
        1 => "读取错误率",
        2 => "通电自检",
        3 => "主轴启动时间",
        4 => "启停次数",
        5 => "重映射扇区数",
        7 => "寻道错误率",
        8 => "寻道时间",
        9 => "通电时长",
        10 => "主轴重试",
        11 => "校准重试",
        12 => "通电循环次数",
        170 => "可用保留空间",
        171 => "编程失败",
        172 => "擦除失败",
        173 => "磨损均衡失败",
        174 => "意外掉电",
        177 => "磨损均衡计数",
        183 => "运行时坏块",
        184 => "端到端校验错误",
        187 => "报告不可纠正错误",
        188 => "命令超时",
        189 => "高飞写入",
        190 => "气流温度",
        191 => "G-Sense 错误率",
        192 => "断电返回计数",
        193 => "加载/卸载循环",
        194 => "温度",
        195 => "硬件 ECC 恢复",
        196 => "重映射事件计数",
        197 => "待映射扇区数",
        198 => "离线无法修正扇区",
        199 => "UDMA CRC 错误",
        200 => "多区错误率",
        202 => "剩余寿命百分比",
        220 => "盘面振动",
        231 => "SSD 剩余寿命",
        232 => "可用保留空间",
        233 => "介质磨损指示",
        240 => "磁头飞行小时",
        241 => "总写入字节",
        242 => "总读取字节",
        _ => "厂商自定义",
    }
}

/// 解析 ATA SMART 数据：2 字节头 + 30 条 12 字节属性。
fn parse_smart(instance: Option<String>, data: &[u8]) -> SmartDevice {
    let mut dev = SmartDevice {
        instance,
        ..Default::default()
    };
    for i in 0..30 {
        let off = 2 + i * 12;
        if off + 12 > data.len() {
            break;
        }
        let id = data[off];
        if id == 0 {
            break;
        }
        let value = data[off + 3];
        let worst = data[off + 4];
        let mut raw: u64 = 0;
        for (k, b) in data[off + 5..off + 11].iter().enumerate() {
            raw |= (*b as u64) << (8 * k);
        }
        let raw32 = raw & 0xFFFF_FFFF;
        let first_byte = data[off + 5];

        match id {
            9 => dev.power_on_hours = Some(raw32),
            190 | 194 => {
                // 温度通常在原始值最低字节；个别盘用 48 位整体值
                let t = if raw32 <= 255 { raw32 } else { first_byte as u64 };
                dev.temperature_c = Some(t as f64);
            }
            5 => dev.reallocated_sectors = Some(raw32),
            197 => dev.pending_sectors = Some(raw32),
            198 => dev.uncorrectable_sectors = Some(raw32),
            177 | 231 | 233 => {
                if value > 0 && value <= 100 {
                    dev.wear_percent = Some((100 - value) as f64);
                }
            }
            202 => {
                if value > 0 && value <= 100 {
                    dev.wear_percent = Some((100 - value) as f64);
                }
            }
            _ => {}
        }

        dev.attributes.push(SmartAttribute {
            id,
            name: smart_attr_name(id).to_string(),
            value,
            worst,
            raw,
            raw32,
        });
    }
    dev
}

fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// 用 SMART 实例名里的 `Prod_xxx` 片段对齐物理盘型号。
fn smart_matches_model(instance: &str, model: &str) -> bool {
    let model_n = normalize(model);
    if model_n.is_empty() {
        return false;
    }
    let prod = instance
        .split("Prod_")
        .nth(1)
        .and_then(|s| s.split('\\').next())
        .unwrap_or("");
    let prod_n = normalize(prod);
    if prod_n.is_empty() {
        return false;
    }
    model_n.starts_with(&prod_n) || prod_n.starts_with(&model_n) || model_n.contains(&prod_n)
}

fn health_status_name(code: String) -> String {
    match code.trim() {
        "0" => "正常".to_string(),
        "1" => "警告".to_string(),
        "2" => "故障".to_string(),
        "5" => "未知".to_string(),
        other => other.to_string(),
    }
}

/// 取字符串末尾连续数字（`\\.\PHYSICALDRIVE0` -> `0`），用于对齐两种 WMI 的磁盘编号。
fn trailing_number(s: &str) -> Option<String> {
    let digits: String = s.chars().rev().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        Some(digits.chars().rev().collect())
    }
}

/// WMI `ObjectId` 里的对象 GUID（`...ObjectId="{GUID}"`），用于跨类对齐同一个磁盘。
fn object_id_key(object_id: &str) -> Option<String> {
    let key = object_id
        .split("ObjectId=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .unwrap_or(object_id)
        .trim()
        .to_ascii_lowercase();
    if key.is_empty() { None } else { Some(key) }
}
