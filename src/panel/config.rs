//! 面板配置：可持久化，鼠标滚轮 / 托盘菜单 / 命令行都可调整。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PanelConfig {
    /// 面板放在桌面哪一侧（默认右侧，即不放图标的一侧）
    pub side: Side,
    /// 面板宽度占桌面宽度的比例
    pub width_fraction: f32,
    /// 整体不透明度（0.1 ~ 1.0）
    pub opacity: f32,
    /// 面板底色（黑）的不透明度，会再乘以 opacity
    pub background_alpha: f32,
    /// 基准字号（pt，按参考宽度 384px 标定，会随面板宽度自适应）
    pub font_size: f32,
    /// 字体颜色，0xRRGGBB
    pub font_color: u32,
    /// 能量条（进度条 / 波形 / 电池条）颜色，0xRRGGBB
    pub bar_color: u32,
    /// 采集间隔（毫秒）
    pub interval_ms: u32,
    /// 音量能量条的可见宽度（像素），平时
    pub vol_strip_width: i32,
    /// 鼠标移到音量条上时的可见宽度（像素）
    pub vol_hover_width: i32,
    /// 鼠标移到音量条上后的可点击宽度（像素）
    pub vol_hit_width: i32,
    /// 屏幕底部电池条的厚度（像素）
    pub battery_thickness: i32,
    /// 电池条是否靠右对齐（任务栏“显示桌面”按钮一侧）
    pub battery_anchor_right: bool,
    /// 是否显示托盘图标
    pub show_tray: bool,
    /// 内容超出面板高度时是否自动缩小字号
    pub auto_fit: bool,
    /// 面板是否可见
    pub visible: bool,
    /// 可选：用户显式指定的 LibreHardwareMonitor.exe 路径。
    pub lhm_path: Option<String>,
    /// 音频特效方案（旧字段；fx_mask 为 0 时按它推导）：0=极光光带 1=频谱柱 2=声波曲线
    /// 3=粒子流 4=脉冲环 5=星空闪烁 6=液态波纹 7=极光幕布 8=律动方阵 9=关闭
    pub fx_kind: u32,
    /// 特效开关位图：bit i = 方案 i 是否启用。可以多选叠加，0 表示全部关闭。
    pub fx_mask: u32,
    /// 每块积木自己的配色编号（0=极光 1=暖色 2=冰蓝 3=彩虹 4=霓虹），共 9 项。
    pub fx_palette: Vec<u8>,
    /// 每块积木的位置（0=底部 1=居中 2=顶部），共 9 项。
    pub fx_place: Vec<u8>,
    /// 每块积木的尺寸（0=小 1=中 2=大），共 9 项。
    pub fx_size: Vec<u8>,
    /// 特效强度档位：0=弱 1=中 2=强
    pub fx_intensity: u32,
    /// 特效速度档位：0=慢 1=中 2=快
    pub fx_speed: u32,
    /// 一句话状态字幕（把"谁在占用什么、导致什么"自动拼成一句话显示在桌面底部）是否显示。
    pub subtitle: bool,
}

impl Default for PanelConfig {
    fn default() -> Self {
        Self {
            side: Side::Right,
            width_fraction: 0.2,
            opacity: 0.85,
            background_alpha: 0.22,
            font_size: 11.0,
            font_color: 0x4D_A3_FF,
            bar_color: 0x39_FF_7A,
            interval_ms: 300,
            vol_strip_width: 1,
            vol_hover_width: 3,
            vol_hit_width: 14,
            battery_thickness: 2,
            battery_anchor_right: true,
            show_tray: true,
            auto_fit: true,
            visible: true,
            lhm_path: None,
            fx_kind: 1,
            fx_mask: 0b10,
            fx_palette: vec![0; 9],
            fx_place: vec![0; 9],
            fx_size: vec![1; 9],
            fx_intensity: 1,
            fx_speed: 1,
            subtitle: true,
        }
    }
}

impl PanelConfig {
    /// 配置放在 ProgramData：普通用户、管理员和 SYSTEM 进程共用同一份。
    pub fn path() -> PathBuf {
        let base = std::env::var("PROGRAMDATA").unwrap_or_else(|_| r"C:\ProgramData".to_string());
        PathBuf::from(base)
            .join("sysmon-panel")
            .join("config.json")
    }

    /// 旧版本放在 `%APPDATA%\sysmon-panel\config.json`，第一次运行时迁移过来。
    fn legacy_path() -> PathBuf {
        let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
        PathBuf::from(base)
            .join("sysmon-panel")
            .join("config.json")
    }

    pub fn load() -> Self {
        let mut cfg = Self::default();
        let path = Self::path();
        if !path.exists() {
            let legacy = Self::legacy_path();
            if legacy.exists() {
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let _ = std::fs::copy(&legacy, &path);
            }
        }
        if let Ok(text) = std::fs::read_to_string(path) {
            // 手工编辑过的配置可能带 BOM，去掉再解析，否则整份配置会被当成无效而丢弃。
            let text = text.trim_start_matches('\u{feff}');
            if let Ok(saved) = serde_json::from_str::<PanelConfig>(text) {
                cfg = saved;
                // 旧配置只有 fx_kind：按它推导出位图。
                if cfg.fx_mask == 0 && cfg.fx_kind != 9 {
                    cfg.fx_mask = 1 << cfg.fx_kind.min(8);
                }
            }
        }
        cfg.sanitize();
        cfg
    }

    pub fn save(&self) {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, text);
        }
    }

    pub fn sanitize(&mut self) {
        self.width_fraction = self.width_fraction.clamp(0.05, 0.9);
        self.opacity = self.opacity.clamp(0.05, 1.0);
        self.background_alpha = self.background_alpha.clamp(0.0, 1.0);
        self.font_size = self.font_size.clamp(6.0, 40.0);
        self.interval_ms = self.interval_ms.clamp(100, 60_000);
        self.vol_strip_width = self.vol_strip_width.clamp(1, 64);
        self.vol_hover_width = self.vol_hover_width.clamp(1, 64);
        self.vol_hit_width = self.vol_hit_width.clamp(self.vol_hover_width, 128);
        self.battery_thickness = self.battery_thickness.clamp(1, 32);
        self.fx_kind = self.fx_kind.min(9);
        self.fx_mask &= 0x3FF;
        if self.fx_palette.len() < 9 {
            self.fx_palette.resize(9, 0);
        }
        for p in &mut self.fx_palette {
            *p = (*p).min(4);
        }
        if self.fx_place.len() < 9 {
            self.fx_place.resize(9, 0);
        }
        for p in &mut self.fx_place {
            *p = (*p).min(2);
        }
        if self.fx_size.len() < 9 {
            self.fx_size.resize(9, 1);
        }
        for p in &mut self.fx_size {
            *p = (*p).min(2);
        }
        self.fx_intensity = self.fx_intensity.min(2);
        self.fx_speed = self.fx_speed.min(2);
    }

    /// 0xRRGGBB -> (r, g, b)
    pub fn rgb(&self) -> (u8, u8, u8) {
        (
            ((self.font_color >> 16) & 0xFF) as u8,
            ((self.font_color >> 8) & 0xFF) as u8,
            (self.font_color & 0xFF) as u8,
        )
    }

    /// 能量条颜色 0xRRGGBB -> (r, g, b)
    pub fn bar_rgb(&self) -> (u8, u8, u8) {
        (
            ((self.bar_color >> 16) & 0xFF) as u8,
            ((self.bar_color >> 8) & 0xFF) as u8,
            (self.bar_color & 0xFF) as u8,
        )
    }

    /// 0xRRGGBB -> Win32 COLORREF(0x00BBGGRR)
    pub fn colorref(&self) -> u32 {
        let (r, g, b) = self.rgb();
        ((b as u32) << 16) | ((g as u32) << 8) | r as u32
    }

    pub fn set_rgb(&mut self, r: u8, g: u8, b: u8) {
        self.font_color = ((r as u32) << 16) | ((g as u32) << 8) | b as u32;
    }

    /// 从 COLORREF(0x00BBGGRR) 设置颜色
    pub fn set_from_colorref(&mut self, colorref: u32) {
        let r = (colorref & 0xFF) as u8;
        let g = ((colorref >> 8) & 0xFF) as u8;
        let b = ((colorref >> 16) & 0xFF) as u8;
        self.set_rgb(r, g, b);
    }
}
