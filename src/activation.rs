//! 系统激活与授权：Windows 版本/版本号/安装信息、授权状态、KMS/OEM/数字许可证、安全启动、TPM。

use std::process::Command;

use chrono::Datelike;
use serde::Serialize;

use crate::util::{
    HKLM, NS_CIMV2, NS_TPM, Wmi, is_elevated, mask_key, reg_str, reg_u32, reg_u64, row_bool,
    row_datetime, row_str, row_u64, unix_to_local,
};

#[derive(Debug, Clone, Default, Serialize)]
pub struct TpmInfo {
    pub present: bool,
    pub activated: Option<bool>,
    pub enabled: Option<bool>,
    pub owned: Option<bool>,
    pub spec_version: Option<String>,
    pub manufacturer: Option<String>,
    pub manufacturer_version: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ActivationInfo {
    pub product_name: Option<String>,
    pub edition_id: Option<String>,
    pub display_version: Option<String>,
    pub build: Option<String>,
    pub update_build_revision: Option<u64>,
    pub version: Option<String>,
    pub build_lab: Option<String>,
    pub architecture: Option<String>,
    pub install_date: Option<String>,
    pub registered_owner: Option<String>,
    pub registered_organization: Option<String>,
    pub product_id: Option<String>,
    pub os_serial_number: Option<String>,
    pub operating_system_sku: Option<String>,
    pub product_type: Option<String>,
    pub country_code: Option<String>,
    pub locale: Option<String>,
    pub encryption_level: Option<String>,
    pub debug_build: Option<bool>,
    pub distributed: Option<bool>,

    pub license_status_code: Option<u64>,
    pub license_status: Option<String>,
    pub license_status_reason: Option<u64>,
    pub license_description: Option<String>,
    pub partial_product_key: Option<String>,
    pub product_key_channel: Option<String>,
    pub licensing_channel: Option<String>,
    pub is_activated: Option<bool>,
    pub grace_period_remaining_minutes: Option<u64>,
    pub evaluation_end_date: Option<String>,

    pub oa3_key_present: Option<bool>,
    pub oa3_key_description: Option<String>,
    pub kms_machine: Option<String>,
    pub kms_enabled: Option<bool>,
    pub volume_activation_mode: Option<String>,
    pub rearms_remaining: Option<u64>,
    pub backup_product_key: Option<String>,
    pub slmgr_expiry: Option<String>,

    pub secure_boot_enabled: Option<bool>,
    pub tpm: TpmInfo,
}

fn license_status_text(code: u64) -> &'static str {
    match code {
        0 => "未授权",
        1 => "已授权（已激活）",
        2 => "OOB 宽限期",
        3 => "OOT 宽限期",
        4 => "非正版宽限期",
        5 => "通知状态",
        6 => "延长宽限期",
        _ => "未知",
    }
}

fn product_type_text(code: String) -> String {
    match code.as_str() {
        "1" => "工作站".to_string(),
        "2" => "域控制器".to_string(),
        "3" => "服务器".to_string(),
        other => format!("类型 {other}"),
    }
}

fn sku_text(code: String) -> String {
    match code.as_str() {
        "48" => "Professional".to_string(),
        "49" => "Professional N".to_string(),
        "98" => "Home".to_string(),
        "99" => "Home N".to_string(),
        "4" => "Enterprise".to_string(),
        "7" => "Enterprise N".to_string(),
        "27" => "Enterprise N".to_string(),
        "10" => "Education".to_string(),
        "121" => "Education".to_string(),
        "161" => "Enterprise LTSC".to_string(),
        other => format!("SKU {other}"),
    }
}

/// 调用 `slmgr.vbs /xpr` 获取激活到期信息（仅在首次采集时执行一次，结果缓存）。
fn slmgr_expiry(cache: &mut Option<String>) -> Option<String> {
    if cache.is_none() {
        let script = std::env::var("SystemRoot")
            .map(|r| format!(r"{r}\System32\slmgr.vbs"))
            .unwrap_or_else(|_| r"C:\Windows\System32\slmgr.vbs".to_string());
        let out = Command::new("cscript.exe")
            .args(["//nologo", &script, "/xpr"])
            .output()
            .ok();
        *cache = out.and_then(|o| {
            let text = String::from_utf8_lossy(&o.stdout).to_string();
            let cleaned: Vec<String> = text
                .lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .map(|l| l.to_string())
                .collect();
            if cleaned.is_empty() { None } else { Some(cleaned.join(" | ")) }
        });
    }
    cache.clone()
}

pub fn collect(
    wmi: &mut Wmi,
    slmgr_cache: &mut Option<String>,
    force_slmgr: bool,
) -> ActivationInfo {
    let mut info = ActivationInfo::default();

    const CV: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    info.product_name = reg_str(HKLM, CV, "ProductName");
    info.edition_id = reg_str(HKLM, CV, "EditionID");
    info.display_version = reg_str(HKLM, CV, "DisplayVersion");
    info.build = reg_str(HKLM, CV, "CurrentBuild");
    info.update_build_revision = reg_u64(HKLM, CV, "UBR");
    info.build_lab = reg_str(HKLM, CV, "BuildLabEx");
    info.registered_owner = reg_str(HKLM, CV, "RegisteredOwner");
    info.registered_organization = reg_str(HKLM, CV, "RegisteredOrganization");
    info.product_id = reg_str(HKLM, CV, "ProductId");
    info.version = reg_str(HKLM, CV, "CurrentVersion");
    info.install_date = reg_u64(HKLM, CV, "InstallDate")
        .and_then(unix_to_local)
        .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string());

    const SPP: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\SoftwareProtectionPlatform";
    info.backup_product_key = reg_str(HKLM, SPP, "BackupProductKeyDefault").map(|k| mask_key(&k));
    info.licensing_channel = reg_str(HKLM, SPP, "LicensingChannel");

    if let Some(row) = wmi.row(NS_CIMV2, "SELECT * FROM Win32_OperatingSystem") {
        info.product_name = row_str(&row, "Caption").or(info.product_name);
        info.version = row_str(&row, "Version").or(info.version);
        info.build = row_str(&row, "BuildNumber").or(info.build);
        info.architecture = row_str(&row, "OSArchitecture");
        info.os_serial_number = row_str(&row, "SerialNumber");
        info.operating_system_sku = row_str(&row, "OperatingSystemSKU").map(sku_text);
        info.product_type = row_str(&row, "ProductType").map(product_type_text);
        info.country_code = row_str(&row, "CountryCode");
        info.locale = row_str(&row, "Locale");
        info.encryption_level = row_str(&row, "EncryptionLevel");
        info.debug_build = row_bool(&row, "DebugBuild");
        info.distributed = row_bool(&row, "Distributed");
        if let Some(d) = row_datetime(&row, "InstallDate") {
            info.install_date = Some(d.format("%Y-%m-%d %H:%M:%S").to_string());
        }
    }

    // ---- 授权状态 ----
    let products = wmi.rows(
        NS_CIMV2,
        "SELECT Name, Description, LicenseStatus, LicenseStatusReason, PartialProductKey, \
         GracePeriodRemaining, EvaluationEndDate, ProductKeyChannel \
         FROM SoftwareLicensingProduct WHERE PartialProductKey IS NOT NULL",
    );
    let chosen = products
        .iter()
        .find(|r| {
            row_str(r, "Name")
                .map(|n| n.to_ascii_lowercase().starts_with("windows"))
                .unwrap_or(false)
                && row_u64(r, "LicenseStatus") == Some(1)
        })
        .or_else(|| {
            products.iter().find(|r| {
                row_str(r, "Name")
                    .map(|n| n.to_ascii_lowercase().starts_with("windows"))
                    .unwrap_or(false)
            })
        })
        .or_else(|| products.first());

    if let Some(row) = chosen {
        info.license_status_code = row_u64(row, "LicenseStatus");
        info.license_status = info
            .license_status_code
            .map(|c| license_status_text(c).to_string());
        info.is_activated = info.license_status_code.map(|c| c == 1);
        info.license_status_reason = row_u64(row, "LicenseStatusReason");
        info.license_description = row_str(row, "Description");
        info.partial_product_key = row_str(row, "PartialProductKey");
        info.product_key_channel = row_str(row, "ProductKeyChannel");
        info.grace_period_remaining_minutes = row_u64(row, "GracePeriodRemaining");
        info.evaluation_end_date = row_datetime(row, "EvaluationEndDate")
            .filter(|d| d.year() > 1900)
            .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string());
    }

    if let Some(row) = wmi.row(
        NS_CIMV2,
        "SELECT Version, KeyManagementServiceMachine, OA3xOriginalProductKey, \
         OA3xOriginalProductKeyDescription, IsKeyManagementServiceMachine, \
         RemainingWindowsReArmCount, VLActivationInterval, VLRenewalInterval, \
         SubscriptionStatus, SubscriptionType, SubscriptionExpiry FROM SoftwareLicensingService",
    ) {
        info.oa3_key_present = row_str(&row, "OA3xOriginalProductKey").map(|k| !k.is_empty());
        info.oa3_key_description = row_str(&row, "OA3xOriginalProductKeyDescription");
        info.kms_machine = row_str(&row, "KeyManagementServiceMachine");
        info.kms_enabled = row_bool(&row, "IsKeyManagementServiceMachine");
        info.volume_activation_mode = match (
            row_u64(&row, "VLActivationInterval"),
            row_u64(&row, "VLRenewalInterval"),
        ) {
            (Some(a), Some(r)) => Some(format!("KMS 激活间隔 {a} 分钟 / 续期间隔 {r} 分钟")),
            _ => None,
        };
        info.rearms_remaining = row_u64(&row, "RemainingWindowsReArmCount");
    }

    // slmgr /xpr 需要拉起 cscript（约 5 秒），仅在确有到期疑问时才查询：
    // 未激活、存在宽限期、或疑似 KMS/批量授权。
    let volume_like = |s: &Option<String>| {
        s.as_deref()
            .map(|v| {
                let u = v.to_ascii_uppercase();
                u.contains("KMS") || u.contains("VOLUME")
            })
            .unwrap_or(false)
    };
    let need_slmgr = force_slmgr
        || info.license_status_code != Some(1)
        || info.grace_period_remaining_minutes.unwrap_or(0) > 0
        || volume_like(&info.license_description)
        || volume_like(&info.product_key_channel);

    info.slmgr_expiry = if need_slmgr {
        slmgr_expiry(slmgr_cache)
    } else {
        Some("未查询（授权状态为已激活且非批量授权，视为永久激活）".to_string())
    };

    info.secure_boot_enabled = reg_u32(
        HKLM,
        r"SYSTEM\CurrentControlSet\Control\SecureBoot\State",
        "UEFISecureBootEnabled",
    )
    .map(|v| v != 0);

    // TPM 命名空间需要管理员权限，且失败时 WMI 要等 5 秒左右，因此仅在提权时查询
    if is_elevated() {
        if let Some(row) = wmi.row(NS_TPM, "SELECT * FROM Win32_Tpm") {
            info.tpm = TpmInfo {
                present: true,
                activated: row_bool(&row, "IsActivated_InitialValue"),
                enabled: row_bool(&row, "IsEnabled_InitialValue"),
                owned: row_bool(&row, "IsOwned_InitialValue"),
                spec_version: row_str(&row, "SpecVersion"),
                manufacturer: row_str(&row, "ManufacturerIdTxt"),
                manufacturer_version: row_str(&row, "ManufacturerVersion"),
            };
        }
    }

    info
}
