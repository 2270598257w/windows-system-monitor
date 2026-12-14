//! 硬件静态信息：整机/主板/BIOS/机箱/显示器。

use serde::Serialize;
use sysinfo::{Motherboard, Product};

use crate::util::{NS_CIMV2, Wmi, row_bool, row_datetime, row_list, row_str, row_u64};

#[derive(Debug, Clone, Default, Serialize)]
pub struct MotherboardInfo {
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub version: Option<String>,
    pub serial: Option<String>,
    pub asset_tag: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct BiosInfo {
    pub manufacturer: Option<String>,
    pub name: Option<String>,
    pub version: Option<String>,
    pub smbios_version: Option<String>,
    pub release_date: Option<String>,
    pub serial: Option<String>,
    pub primary_bios: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct EnclosureInfo {
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub chassis_type: Option<String>,
    pub asset_tag: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct MonitorInfo {
    pub name: Option<String>,
    pub manufacturer: Option<String>,
    pub resolution: Option<String>,
    pub status: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct HardwareInfo {
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub family: Option<String>,
    pub sku: Option<String>,
    pub version: Option<String>,
    pub serial: Option<String>,
    pub uuid: Option<String>,
    pub system_type: Option<String>,
    pub total_physical_memory_bytes: Option<u64>,
    pub processor_count: Option<u64>,
    pub motherboard: MotherboardInfo,
    pub bios: BiosInfo,
    pub enclosure: EnclosureInfo,
    pub monitors: Vec<MonitorInfo>,
}

fn chassis_name(code: &str) -> String {
    match code {
        "1" => "其他",
        "2" => "未知",
        "3" => "台式机",
        "4" => "低 profile 台式机",
        "5" => "披萨盒",
        "6" => "迷你塔式",
        "7" => "塔式",
        "8" => "便携式",
        "9" => "笔记本",
        "10" => "手持式",
        "11" => "扩展坞",
        "12" => "一体机",
        "13" => "子笔记本",
        "14" => "空间节省型",
        "15" => "午餐盒",
        "16" => "主机箱",
        "17" => "机柜",
        "18" => "刀片服务器",
        "23" => "机架式",
        "30" => "平板电脑",
        "31" => "可转换",
        "32" => "可分离",
        "35" => "迷你 PC",
        "36" => "智能电视",
        _ => "未知类型",
    }
    .to_string()
}

pub fn collect(wmi: &mut Wmi) -> HardwareInfo {
    let mut info = HardwareInfo {
        manufacturer: Product::vendor_name().ok(),
        model: Product::name().ok(),
        family: Product::family().ok(),
        sku: Product::stock_keeping_unit().ok(),
        version: Product::version().ok(),
        serial: Product::serial_number().ok(),
        uuid: Product::uuid().ok(),
        ..Default::default()
    };

    if let Ok(mb) = Motherboard::new() {
        info.motherboard = MotherboardInfo {
            manufacturer: mb.vendor_name(),
            product: mb.name(),
            version: mb.version(),
            serial: mb.serial_number(),
            asset_tag: mb.asset_tag(),
        };
    }

    if let Some(row) = wmi.row(
        NS_CIMV2,
        "SELECT Manufacturer, Model, SystemFamily, SystemSKUNumber, SystemType, \
         TotalPhysicalMemory, NumberOfProcessors FROM Win32_ComputerSystem",
    ) {
        info.manufacturer = row_str(&row, "Manufacturer").or(info.manufacturer);
        info.model = row_str(&row, "Model").or(info.model);
        info.family = row_str(&row, "SystemFamily").or(info.family);
        info.sku = row_str(&row, "SystemSKUNumber").or(info.sku);
        info.system_type = row_str(&row, "SystemType");
        info.total_physical_memory_bytes = row_u64(&row, "TotalPhysicalMemory");
        info.processor_count = row_u64(&row, "NumberOfProcessors");
    }

    if let Some(row) = wmi.row(
        NS_CIMV2,
        "SELECT IdentifyingNumber, Name, Version, Vendor, UUID, SKUNumber FROM Win32_ComputerSystemProduct",
    ) {
        info.serial = row_str(&row, "IdentifyingNumber").or(info.serial);
        info.uuid = row_str(&row, "UUID").or(info.uuid);
        info.version = row_str(&row, "Version").or(info.version);
        info.manufacturer = row_str(&row, "Vendor").or(info.manufacturer);
        info.model = row_str(&row, "Name").or(info.model);
        info.sku = row_str(&row, "SKUNumber").or(info.sku);
    }

    if let Some(row) = wmi.row(
        NS_CIMV2,
        "SELECT Manufacturer, Product, Version, SerialNumber, Tag FROM Win32_BaseBoard",
    ) {
        let wmi_mb = MotherboardInfo {
            manufacturer: row_str(&row, "Manufacturer"),
            product: row_str(&row, "Product"),
            version: row_str(&row, "Version"),
            serial: row_str(&row, "SerialNumber"),
            asset_tag: row_str(&row, "Tag"),
        };
        if info.motherboard.manufacturer.is_none() {
            info.motherboard.manufacturer = wmi_mb.manufacturer;
        }
        if info.motherboard.product.is_none() {
            info.motherboard.product = wmi_mb.product;
        }
        if info.motherboard.version.is_none() {
            info.motherboard.version = wmi_mb.version;
        }
        if info.motherboard.serial.is_none() {
            info.motherboard.serial = wmi_mb.serial;
        }
        if info.motherboard.asset_tag.is_none() {
            info.motherboard.asset_tag = wmi_mb.asset_tag;
        }
    }

    if let Some(row) = wmi.row(
        NS_CIMV2,
        "SELECT Manufacturer, Name, SMBIOSBIOSVersion, ReleaseDate, SerialNumber, PrimaryBIOS \
         FROM Win32_BIOS",
    ) {
        info.bios = BiosInfo {
            manufacturer: row_str(&row, "Manufacturer"),
            name: row_str(&row, "Name"),
            version: row_str(&row, "SMBIOSBIOSVersion"),
            smbios_version: row_str(&row, "SMBIOSBIOSVersion"),
            release_date: row_datetime(&row, "ReleaseDate")
                .map(|d| d.format("%Y-%m-%d").to_string()),
            serial: row_str(&row, "SerialNumber"),
            primary_bios: row_bool(&row, "PrimaryBIOS"),
        };
    }

    if let Some(row) = wmi.row(
        NS_CIMV2,
        "SELECT Manufacturer, Model, SerialNumber, ChassisTypes, SMBIOSAssetTag FROM Win32_SystemEnclosure",
    ) {
        info.enclosure = EnclosureInfo {
            manufacturer: row_str(&row, "Manufacturer"),
            model: row_str(&row, "Model"),
            serial: row_str(&row, "SerialNumber"),
            chassis_type: row_list(&row, "ChassisTypes")
                .first()
                .map(|c| chassis_name(c)),
            asset_tag: row_str(&row, "SMBIOSAssetTag"),
        };
    }

    for row in wmi.rows(
        NS_CIMV2,
        "SELECT Name, MonitorManufacturer, ScreenWidth, ScreenHeight, Status FROM Win32_DesktopMonitor",
    ) {
        let w = row_u64(&row, "ScreenWidth");
        let h = row_u64(&row, "ScreenHeight");
        info.monitors.push(MonitorInfo {
            name: row_str(&row, "Name"),
            manufacturer: row_str(&row, "MonitorManufacturer"),
            resolution: match (w, h) {
                (Some(w), Some(h)) if w > 0 && h > 0 => Some(format!("{w}x{h}")),
                _ => None,
            },
            status: row_str(&row, "Status"),
        });
    }

    info
}
