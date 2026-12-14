//! 速度类图表的量程与峰值。
//!
//! 用户要求：网络 / 磁盘速度波形的上限 = **本次开机以来**的历史最大速度，
//! 不是最近几十秒的滑动最大值，也不是关机后仍保留的旧记录。
//! 因此这里把峰值写到 `%PROGRAMDATA%\sysmon-panel\peaks-<boot_id>.json`：
//! 同一次开机内面板重启会继续沿用，系统重启后 `boot_id` 改变，记录自动归零。
//!
//! 另外提供一次短时间（≤8 秒）的启动基准采样，避免刚开机时峰值只有几 KB，
//! 波形被一点点流量撑满。基准只在每次开机后的第一次运行执行，之后不再主动测速。

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// 启动基准采样最长持续时间。
const CALIBRATE_FOR: Duration = Duration::from_secs(8);
/// 基准下限，避免空闲机器的量程小得离谱（1 MB/s）。
const MIN_FLOOR: f64 = 1_048_576.0;
/// 峰值上限的最小值（128 KB/s），防止除零和波形过度放大。
const MIN_SCALE: f64 = 131_072.0;
/// 合理速率上限（64 GiB/s）：超过它的记录一律视为计数器异常并丢弃。
const MAX_REASONABLE: f64 = 64.0 * 1024.0 * 1024.0 * 1024.0;

/// 速度波形的三档量程（相对本次开机峰值）：第 1 档 10%、第 2 档 50%、第 3 档 100%。
/// 档位越高量程越大，颜色依次为绿 / 黄 / 红。
pub const TIER_FRACTION: [f64; 3] = [0.10, 0.50, 1.0];
/// 降档滞回：只有低于下一档下限的 80% 才降档，避免在档位边界上来回跳。
const TIER_HYSTERESIS: f64 = 0.8;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PeakFile {
    /// 记录格式版本；v2 修正了首采样把累计读写当成速率造成的污染。
    #[serde(default)]
    pub version: u32,
    /// 本次开机的稳定标识（开机时间戳）。
    pub boot_id: u64,
    /// key -> 峰值（字节 / 秒）。
    pub values: HashMap<String, f64>,
}

/// 开机峰值表。
#[derive(Debug)]
pub struct Peaks {
    boot_id: u64,
    values: HashMap<String, f64>,
    /// 每个通道当前所处的档位（1~3），用于三档自适应量程。
    tiers: HashMap<String, u8>,
    path: PathBuf,
    dirty: bool,
    last_save: Instant,
    /// 启动基准是否仍在采样。
    calibrating: bool,
    calibrate_started: Instant,
}

impl Peaks {
    pub fn load() -> Self {
        Self::for_boot(sysinfo::System::boot_time().unwrap_or(0))
    }

    fn for_boot(boot_id: u64) -> Self {
        let path = peak_path();
        let mut values = HashMap::new();
        // 先把所有键规范化：早期版本卷 key 有的带结尾反斜杠，
        // 同一块盘会留下两份记录，清理时只保留较大的那个。
        fn normalize_key(k: &str) -> String {
            if let Some(rest) = k.strip_prefix("vol:") {
                format!("vol:{}", rest.trim_end_matches('\\').to_ascii_uppercase())
            } else {
                k.to_string()
            }
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(file) = serde_json::from_str::<PeakFile>(&text) {
                // v4：网卡 key 改为 ifIndex/GUID；保留物理盘等其他键，丢弃旧 nic:description。
                if file.version == 4 && file.boot_id == boot_id {
                    for (k, v) in file.values {
                        if !v.is_finite() || !(0.0..=MAX_REASONABLE).contains(&v) {
                            continue;
                        }
                        let k = normalize_key(&k);
                        let e = values.entry(k).or_insert(0.0f64);
                        *e = e.max(v);
                    }
                } else if file.version == 3 && file.boot_id == boot_id {
                    for (k, v) in file.values {
                        if k.starts_with("nic:") {
                            continue;
                        }
                        if !v.is_finite() || !(0.0..=MAX_REASONABLE).contains(&v) {
                            continue;
                        }
                        let k = normalize_key(&k);
                        let e = values.entry(k).or_insert(0.0f64);
                        *e = e.max(v);
                    }
                }
            }
        }
        // 只有本次开机还没有任何峰值记录时才做启动基准采样；面板重启不再重跑，
        // 否则每次重启的前 8 秒量程都会突变。
        let calibrating = values.is_empty();
        Self {
            boot_id,
            values,
            tiers: HashMap::new(),
            path,
            dirty: false,
            last_save: Instant::now(),
            calibrating,
            calibrate_started: Instant::now(),
        }
    }

    /// 提交一个速度采样，并返回该通道当前应使用的上限（字节 / 秒）。
    ///
    /// `kind` 用于区分网络合计 / 磁盘合计 / 每个卷，例如 `net`、`disk`、`vol:C:`。
    /// `down` / `up` 是同一通道的两个方向，共享同一个量程，方便对比。
    pub fn observe(&mut self, kind: &str, down: f64, up: f64) -> f64 {
        self.observe_value(kind, down.max(up))
    }

    /// 提交一个速度采样，返回该通道当前的波形上限（字节 / 秒）。
    pub fn observe_value(&mut self, kind: &str, v: f64) -> f64 {
        // 明显不可能的瞬时值（例如首次采样把累计总量当增量）直接忽略，
        // 但仍返回当前量程，不能让一个坏点毁掉整张图的刻度。
        let v = if v.is_finite() && v >= 0.0 && v <= MAX_REASONABLE {
            v
        } else {
            0.0
        };
        if v > 0.0 {
            let e = self.values.entry(kind.to_string()).or_insert(0.0);
            if v > *e {
                *e = v;
                self.dirty = true;
            }
        }
        self.scale_of(kind)
    }

    /// 波形上限：真实历史峰值与基准下限取较大值。
    pub fn scale_of(&self, kind: &str) -> f64 {
        let floor = if self.calibrating {
            MIN_SCALE
        } else {
            MIN_FLOOR
        };
        self.values
            .get(kind)
            .copied()
            .unwrap_or(0.0)
            .max(floor)
    }

    /// 三档自适应量程：提交采样并返回 `(当前档位的波形上限, 档位 1~3)`。
    ///
    /// - 第 3 档 = 本次开机峰值（最高速度），红色；
    /// - 第 2 档 = 峰值的 50%，黄色；
    /// - 第 1 档 = 峰值的 10%，绿色。
    ///
    /// 突破当前档位量程立即升档；回落到下一档下限以下（带滞回）自动降档。
    pub fn observe_tiered(&mut self, kind: &str, down: f64, up: f64) -> (f64, u8) {
        self.observe(kind, down, up);
        let peak = self.scale_of(kind);
        let tier = self.tier_of(kind, down.max(up), peak);
        (peak * TIER_FRACTION[(tier - 1) as usize], tier)
    }

    /// 按当前速度与峰值之比决定档位；升档即时、降档带滞回。
    fn tier_of(&mut self, kind: &str, value: f64, peak: f64) -> u8 {
        let ratio = if peak > 0.0 && value.is_finite() {
            (value / peak).max(0.0)
        } else {
            0.0
        };
        let mut tier = self.tiers.get(kind).copied().unwrap_or(1).clamp(1, 3);
        while tier < 3 && ratio > TIER_FRACTION[(tier - 1) as usize] {
            tier += 1;
        }
        while tier > 1 && ratio < TIER_FRACTION[(tier - 2) as usize] * TIER_HYSTERESIS {
            tier -= 1;
        }
        self.tiers.insert(kind.to_string(), tier);
        tier
    }

    /// 本次开机以来真实观测到的最大值；没有数据时为 0。
    pub fn peak_of(&self, kind: &str) -> f64 {
        self.values.get(kind).copied().unwrap_or(0.0)
    }

    /// 每帧调用：结束基准采样并节流落盘（最多 5 秒一次，退出时还会强制保存）。
    pub fn tick(&mut self) {
        if self.calibrating && self.calibrate_started.elapsed() >= CALIBRATE_FOR {
            self.calibrating = false;
        }
        if self.dirty && self.last_save.elapsed() >= Duration::from_secs(5) {
            self.save_now();
        }
    }

    pub fn save_now(&mut self) {
        if !self.dirty {
            return;
        }
        let file = PeakFile {
            version: 4,
            boot_id: self.boot_id,
            values: self.values.clone(),
        };
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(text) = serde_json::to_string(&file) {
            // 先写临时文件再替换，避免面板被强杀时留下半截 JSON。
            let tmp = self.path.with_extension("json.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, &self.path);
            }
        }
        self.dirty = false;
        self.last_save = Instant::now();
    }

    /// 基准采样是否仍在进行（界面可显示"校准中"）。
    pub fn is_calibrating(&self) -> bool {
        self.calibrating
    }
}

impl Drop for Peaks {
    fn drop(&mut self) {
        self.save_now();
    }
}

fn peak_path() -> PathBuf {
    let base = std::env::var("PROGRAMDATA").unwrap_or_else(|_| r"C:\ProgramData".to_string());
    PathBuf::from(base)
        .join("sysmon-panel")
        .join("peaks.json")
}
