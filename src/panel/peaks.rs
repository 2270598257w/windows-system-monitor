//! 速度类图表的量程与峰值。
//!
//! 波形分三档自动量程（绿 / 黄 / 红）：
//! - 第 1 档（绿）：上限是固定的小值——磁盘 1 MB/s、网络 10 KB/s，平时空闲就在这一档；
//! - 第 2 档（黄）：上限是峰值的 60%；
//! - 第 3 档（红）：上限是峰值本身。
//!
//! 峰值按半衰期（10 分钟）缓慢衰减：一次偶发的尖峰（比如刚开机时的更新下载）不会把量程
//! 撑大整整一个开机周期，否则波形会一直趴在最底下看不出变化。峰值同时写到
//! `%PROGRAMDATA%\sysmon-panel\peaks.json`，同一次开机内面板重启会继续沿用。

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// 第 1 档（绿色）的绝对上限：磁盘 1 MB/s。
const DISK_TIER1: f64 = 1_048_576.0;
/// 第 1 档（绿色）的绝对上限：网络 10 KB/s。
const NET_TIER1: f64 = 10_240.0;
/// 第 2 档（黄色）上限 = 峰值的 60%。
pub const YELLOW_FRACTION: f64 = 0.6;
/// 峰值半衰期（秒）。
const HALF_LIFE_SECS: f64 = 600.0;
/// 降档滞回：只有低于下一档上限的 90% 才降档，避免在档位边界上来回跳，
/// 又不会让 8 KB/s 这种"其实还在绿档"的速度长期卡在黄档。
const TIER_HYSTERESIS: f64 = 0.9;
/// 换档后的最短保持时间：这段时间内只允许升档、不允许降档，
/// 避免速度在档位边界附近抖动时量程来回跳（波形会一闪一闪）。
const TIER_DWELL: Duration = Duration::from_secs(3);
/// 显示量程每帧向目标靠近的比例：约 6~8 帧（2 秒左右）平滑过渡完。
const SMOOTH_STEP: f64 = 0.35;
/// 合理速率上限（64 GiB/s）：超过它的记录一律视为计数器异常并丢弃。
const MAX_REASONABLE: f64 = 64.0 * 1024.0 * 1024.0 * 1024.0;

/// 某个通道第 1 档（绿色）的上限：磁盘 1 MB/s，网络 10 KB/s。
pub fn tier1_floor(kind: &str) -> f64 {
    if kind.starts_with("disk") || kind.starts_with("vol") {
        DISK_TIER1
    } else {
        NET_TIER1
    }
}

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
    /// 每个通道当前**显示**用的波形上限：向目标档位上限平滑过渡，
    /// 量程变化不再瞬间跳变（否则历史采样会一下子从"看不见"变成"一大块"）。
    shown: HashMap<String, f64>,
    /// 每个通道上次换档的时刻：换档后要稳住一段时间才允许再降档，避免来回跳。
    switched: HashMap<String, Instant>,
    path: PathBuf,
    dirty: bool,
    last_save: Instant,
    last_tick: Instant,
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
                // v5：档位改成"固定小值 / 峰值 60% / 峰值"，旧版本的记录口径不同，整份丢弃。
                if file.version == 5 && file.boot_id == boot_id {
                    for (k, v) in file.values {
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
        Self {
            boot_id,
            values,
            tiers: HashMap::new(),
            shown: HashMap::new(),
            switched: HashMap::new(),
            path,
            dirty: false,
            last_save: Instant::now(),
            last_tick: Instant::now(),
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

    /// 波形上限：真实峰值与"第 1 档上限的两倍"取较大值，保证三档之间始终有区间。
    pub fn scale_of(&self, kind: &str) -> f64 {
        self.values
            .get(kind)
            .copied()
            .unwrap_or(0.0)
            .max(tier1_floor(kind) * 2.0)
    }

    /// 三档自适应量程：提交采样并返回 `(当前档位的波形上限, 档位 1~3)`。
    ///
    /// - 第 1 档（绿）= 固定小值（磁盘 1 MB/s、网络 10 KB/s）；
    /// - 第 2 档（黄）= 峰值的 60%；
    /// - 第 3 档（红）= 峰值本身。
    ///
    /// 突破当前档位上限立即升档；回落到下一档上限的 80% 以下（带滞回）自动降档。
    /// 返回的上限是**平滑过渡**后的显示值：档位切换时量程会在几帧内滑过去，
    /// 波形是连续变形而不是瞬间换一张脸（否则看起来就是一闪一闪）。
    pub fn observe_tiered(&mut self, kind: &str, down: f64, up: f64) -> (f64, u8) {
        self.observe(kind, down, up);
        let peak = self.scale_of(kind);
        let floor = tier1_floor(kind);
        let yellow = (peak * YELLOW_FRACTION).max(floor * 1.1);
        let tier = self.tier_of(kind, down.max(up), floor, yellow);
        let target = match tier {
            1 => floor,
            2 => yellow,
            _ => peak,
        };
        let shown = self.shown.entry(kind.to_string()).or_insert(target);
        *shown += (target - *shown) * SMOOTH_STEP;
        if (*shown - target).abs() <= target * 0.01 {
            *shown = target;
        }
        (*shown, tier)
    }

    /// 按当前速度与两档上限决定档位；升档即时、降档带滞回与最短保持时间。
    fn tier_of(&mut self, kind: &str, value: f64, floor: f64, yellow: f64) -> u8 {
        let v = if value.is_finite() { value.max(0.0) } else { 0.0 };
        let mut tier = self.tiers.get(kind).copied().unwrap_or(1).clamp(1, 3);
        let before = tier;
        while tier < 3 && v > if tier == 1 { floor } else { yellow } {
            tier += 1;
        }
        // 降档要稳住：刚换过档就先不降，避免量程在两档之间来回跳。
        let settled = self
            .switched
            .get(kind)
            .map(|t| t.elapsed() >= TIER_DWELL)
            .unwrap_or(true);
        if settled {
            while tier > 1 && v < if tier == 3 { yellow } else { floor } * TIER_HYSTERESIS {
                tier -= 1;
            }
        }
        if tier != before {
            self.switched.insert(kind.to_string(), Instant::now());
        }
        self.tiers.insert(kind.to_string(), tier);
        tier
    }

    /// 本次开机以来真实观测到的最大值；没有数据时为 0。
    pub fn peak_of(&self, kind: &str) -> f64 {
        self.values.get(kind).copied().unwrap_or(0.0)
    }

    /// 每帧调用：按半衰期衰减峰值，并节流落盘（最多 5 秒一次，退出时还会强制保存）。
    pub fn tick(&mut self) {
        let dt = self.last_tick.elapsed().as_secs_f64();
        self.last_tick = Instant::now();
        if dt > 0.0 {
            let decay = 0.5f64.powf(dt / HALF_LIFE_SECS);
            for v in self.values.values_mut() {
                *v *= decay;
            }
            // 衰减很慢，只有累计变化超过 5% 才标脏，避免每 5 秒重写一次文件。
            if decay < 0.95 {
                self.dirty = true;
            }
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
            version: 5,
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
