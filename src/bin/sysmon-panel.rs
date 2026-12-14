#![windows_subsystem = "windows"]

//! 桌面监控面板前端：半透明贴桌面显示，左侧 1 像素音量条，屏幕底部电池条。

use clap::Parser;
use sysmon_core::panel::RunOptions;
use sysmon_core::panel::config::{PanelConfig, Side};

#[derive(Parser, Debug)]
#[command(
    name = "sysmon-panel",
    version,
    about = "千问4 系统监控桌面面板（半透明贴桌面 / 左侧 1px 音量条 / 底部电池条）"
)]
struct Args {
    /// 面板位置：left 或 right（默认 right，即不放图标的一侧）
    #[arg(long)]
    side: Option<String>,

    /// 面板宽度占桌面宽度的比例（默认 0.2）
    #[arg(long)]
    width: Option<f32>,

    /// 整体不透明度 0.05~1.0（默认 0.85）
    #[arg(long)]
    opacity: Option<f32>,

    /// 面板底色不透明度（默认 0.22）
    #[arg(long)]
    background: Option<f32>,

    /// 基准字号 pt（默认 11，会随面板宽度自适应）
    #[arg(long)]
    font_size: Option<f32>,

    /// 字体颜色 RRGGBB（默认 4DA3FF 蓝）
    #[arg(long)]
    color: Option<String>,

    /// 能量条颜色 RRGGBB（默认 39FF7A 绿）
    #[arg(long)]
    bar_color: Option<String>,

    /// 采集间隔毫秒（默认 1500）
    #[arg(long)]
    interval: Option<u32>,

    /// 音量能量条平时可见宽度，像素（默认 1）
    #[arg(long)]
    vol_width: Option<i32>,

    /// 鼠标移到音量条上时的可见宽度，像素（默认 3）
    #[arg(long)]
    vol_hover: Option<i32>,

    /// 鼠标移到音量条上后的可点击宽度，像素（默认 14）
    #[arg(long)]
    vol_hit: Option<i32>,

    /// 底部电池条厚度，像素（默认 2）
    #[arg(long)]
    battery_thickness: Option<i32>,

    /// 电池条靠左对齐（默认靠右，即任务栏“显示桌面”按钮一侧）
    #[arg(long)]
    battery_left: bool,

    /// 不显示托盘图标
    #[arg(long)]
    no_tray: bool,

    /// 关闭内容超出时的字号自适应
    #[arg(long)]
    no_auto_fit: bool,

    /// 启动时隐藏面板
    #[arg(long)]
    hide: bool,

    /// 启动时不自动提权（进程管理需要管理员权限）
    #[arg(long)]
    no_elevate: bool,

    /// 已经是 SYSTEM 进程（SYSTEM 提权时自动带入）
    #[arg(long)]
    system: bool,

    /// 不自动提升到 SYSTEM 权限
    #[arg(long)]
    no_system: bool,

    /// 把运行日志写到文件（调试用）
    #[arg(long)]
    log: Option<String>,

    /// 首帧渲染后把面板位图导出为 BMP（验证用）
    #[arg(long)]
    dump: Option<String>,

    /// 每 N 帧把面板位图导出一次到 `<路径>.NNNN.bmp`（验证数据是否在刷新）
    #[arg(long)]
    dump_every: Option<u32>,

    /// 首帧渲染后截取整个屏幕并导出为 BMP（验证用）
    #[arg(long)]
    screenshot: Option<String>,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    let mut cfg = PanelConfig::load();

    if let Some(side) = args.side.as_deref() {
        cfg.side = match side.to_ascii_lowercase().as_str() {
            "left" | "l" => Side::Left,
            _ => Side::Right,
        };
    }
    if let Some(v) = args.width {
        cfg.width_fraction = v;
    }
    if let Some(v) = args.opacity {
        cfg.opacity = v;
    }
    if let Some(v) = args.background {
        cfg.background_alpha = v;
    }
    if let Some(v) = args.font_size {
        cfg.font_size = v;
    }
    if let Some(c) = args.color.as_deref() {
        let hex = c.trim_start_matches('#');
        if let Ok(v) = u32::from_str_radix(hex, 16) {
            cfg.font_color = v & 0x00FF_FFFF;
        }
    }
    if let Some(c) = args.bar_color.as_deref() {
        let hex = c.trim_start_matches('#');
        if let Ok(v) = u32::from_str_radix(hex, 16) {
            cfg.bar_color = v & 0x00FF_FFFF;
        }
    }
    if let Some(v) = args.interval {
        cfg.interval_ms = v;
    }
    if let Some(v) = args.vol_width {
        cfg.vol_strip_width = v;
    }
    if let Some(v) = args.vol_hover {
        cfg.vol_hover_width = v;
    }
    if let Some(v) = args.vol_hit {
        cfg.vol_hit_width = v;
    }
    if let Some(v) = args.battery_thickness {
        cfg.battery_thickness = v;
    }
    if args.battery_left {
        cfg.battery_anchor_right = false;
    }
    if args.no_tray {
        cfg.show_tray = false;
    }
    if args.no_auto_fit {
        cfg.auto_fit = false;
    }
    if args.hide {
        cfg.visible = false;
    }

    let dump_every = args.dump_every.map(|n| {
        let prefix = args.dump.clone().unwrap_or_else(|| {
            std::env::temp_dir()
                .join("sysmon-panel-frame")
                .to_string_lossy()
                .to_string()
        });
        (prefix, n)
    });
    let dump_every_ref = dump_every.as_ref().map(|(p, n)| (p.as_str(), *n));

    sysmon_core::panel::run(
        cfg,
        RunOptions {
            log: args.log.as_deref(),
            dump: args.dump.as_deref(),
            screenshot: args.screenshot.as_deref(),
            dump_every: dump_every_ref,
            no_elevate: args.no_elevate,
            system: args.system,
            no_system: args.no_system,
        },
    )
}
