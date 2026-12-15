//! 屏幕亮度控制。
//!
//! 优先走 WMI `WmiMonitorBrightness`（笔记本内屏的真实背光亮度）；拿不到时退回
//! "黑幕叠加"：在屏幕最上层盖一层半透明纯黑窗口，按亮度调它的透明度。
//!
//! 没有采用的两种方案（都在这台机器上实测过）：
//! - DDC/CI（dxva2）：部分虚拟显示器 / 远程桌面驱动在 `GetPhysicalMonitorsFromHMONITOR`
//!   里直接崩溃，会把整个面板带死；
//! - 伽马斜坡（`SetDeviceGammaRamp`）：虚拟显示器会接受调用、读回来的斜坡也对，但画面
//!   一点不变——亮度条拖了等于没拖。
//!
//! WMI 每次调用要几十毫秒以上，所以放在后台线程里做；黑幕需要窗口句柄，由界面线程
//! 直接执行（`set_brightness`），后台线程只负责把数值发布出去。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wmi::{Variant, WMIConnection};

/// 没有待应用的目标值。
const NONE: u32 = u32::MAX;
/// 亮度读取间隔：其它程序（快捷键 / 显示器 OSD）改了亮度也能同步过来。
const READ_EVERY: Duration = Duration::from_secs(2);

/// 亮度控制器：后台线程负责与显示器通信，界面线程只读写这里的原子量。
pub struct BrightnessControl {
    value: Arc<Mutex<Option<f32>>>,
    pending: Arc<AtomicU32>,
    running: Arc<AtomicBool>,
    /// 实际用上的设备：0 未就绪、1 笔记本内屏（WMI）、2 黑幕叠加。
    kind: Arc<AtomicU8>,
    /// 最近一次下发结果：0 未下发、1 成功、2 失败。
    last_set: Arc<AtomicU8>,
}

impl BrightnessControl {
    pub fn new() -> Self {
        let value = Arc::new(Mutex::new(None));
        let pending = Arc::new(AtomicU32::new(NONE));
        let running = Arc::new(AtomicBool::new(true));
        let kind = Arc::new(AtomicU8::new(0));
        let last_set = Arc::new(AtomicU8::new(0));
        let (v, p, r, k, s) = (
            Arc::clone(&value),
            Arc::clone(&pending),
            Arc::clone(&running),
            Arc::clone(&kind),
            Arc::clone(&last_set),
        );
        std::thread::spawn(move || worker(v, p, r, k, s));
        Self {
            value,
            pending,
            running,
            kind,
            last_set,
        }
    }

    /// 当前亮度（0~1）；`None` 表示亮度控制还没就绪。
    pub fn value(&self) -> Option<f32> {
        self.value.lock().ok().and_then(|v| *v)
    }

    /// 实际用的是哪种调光方式（写进启动日志，排查"条动了屏幕没变"时用）。
    pub fn kind(&self) -> &'static str {
        match self.kind.load(Ordering::Relaxed) {
            1 => "笔记本内屏 WMI",
            2 => "黑幕叠加",
            _ => "未就绪",
        }
    }

    /// 是否由界面线程直接下发（黑幕需要窗口句柄）。
    pub fn is_overlay(&self) -> bool {
        self.kind.load(Ordering::Relaxed) == 2
    }

    /// 最近一次下发是否成功；还没下发过时为 `None`。
    pub fn last_set_ok(&self) -> Option<bool> {
        match self.last_set.load(Ordering::Relaxed) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }

    /// 界面线程直接下发（黑幕）后调用：回写当前值与结果。
    pub fn note_applied(&self, v: f32, ok: bool) {
        if let Ok(mut g) = self.value.lock() {
            *g = Some(v);
        }
        self.last_set
            .store(if ok { 1 } else { 2 }, Ordering::Relaxed);
    }

    /// 请求把亮度调到 `v`（0~1）；连续请求会被合并，只下发最后一次。
    pub fn set(&self, v: f32) {
        let fixed = (v.clamp(0.0, 1.0) * 1000.0).round() as u32;
        self.pending.store(fixed.min(NONE - 1), Ordering::Release);
    }

    pub fn shutdown(&self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

enum Device {
    /// 笔记本内屏：WMI 读写真实背光亮度。
    Wmi(WmiBrightness),
    /// 其它显示器：黑幕叠加，由界面线程执行。
    Overlay,
}

impl Device {
    fn open() -> Self {
        if let Some(w) = open_wmi() {
            if w.get().is_some() {
                return Device::Wmi(w);
            }
        }
        Device::Overlay
    }

    fn kind(&self) -> u8 {
        match self {
            Device::Wmi(_) => 1,
            Device::Overlay => 2,
        }
    }

    /// `None` 表示这一项由界面线程执行。
    fn get(&self) -> Option<f32> {
        match self {
            Device::Wmi(w) => w.get(),
            Device::Overlay => None,
        }
    }

    /// `None` 表示这一项由界面线程执行。
    fn set(&self, v: f32) -> Option<bool> {
        match self {
            Device::Wmi(w) => Some(w.set(v)),
            Device::Overlay => None,
        }
    }
}

/// 笔记本内屏走 WMI：`WmiMonitorBrightness` 读、`WmiSetBrightness` 写。
struct WmiBrightness {
    conn: WMIConnection,
    instance: String,
}

fn open_wmi() -> Option<WmiBrightness> {
    let conn = WMIConnection::with_namespace_path("ROOT\\WMI").ok()?;
    let rows: Vec<HashMap<String, Variant>> = conn
        .raw_query("SELECT InstanceName FROM WmiMonitorBrightness")
        .ok()?;
    let instance = rows.iter().find_map(|r| match r.get("InstanceName") {
        Some(Variant::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => None,
    })?;
    Some(WmiBrightness { conn, instance })
}

impl WmiBrightness {
    fn get(&self) -> Option<f32> {
        let rows: Vec<HashMap<String, Variant>> = self
            .conn
            .raw_query("SELECT CurrentBrightness FROM WmiMonitorBrightness")
            .ok()?;
        let v = rows.first()?.get("CurrentBrightness")?;
        let n = match v {
            Variant::UI1(x) => *x as f32,
            Variant::I4(x) => *x as f32,
            Variant::UI4(x) => *x as f32,
            _ => return None,
        };
        Some((n / 100.0).clamp(0.0, 1.0))
    }

    fn set(&self, v: f32) -> bool {
        let Ok(methods) = self.conn.get_object("WmiMonitorBrightnessMethods") else {
            return false;
        };
        let Ok(params) = methods.spawn_instance() else {
            return false;
        };
        let _ = params.put_property("InstanceName", Variant::String(self.instance.clone()));
        let _ = params.put_property("Timeout", Variant::UI4(1));
        let _ = params.put_property(
            "Brightness",
            Variant::UI1((v * 100.0).round().clamp(0.0, 100.0) as u8),
        );
        let path = format!("WmiMonitorBrightnessMethods.InstanceName='{}'", self.instance);
        self.conn
            .exec_method(path, "WmiSetBrightness", Some(&params))
            .is_ok()
    }
}

fn worker(
    value: Arc<Mutex<Option<f32>>>,
    pending: Arc<AtomicU32>,
    running: Arc<AtomicBool>,
    kind: Arc<AtomicU8>,
    last_set: Arc<AtomicU8>,
) {
    let device = Device::open();
    kind.store(device.kind(), Ordering::Relaxed);
    let publish = |v: f32| {
        if let Ok(mut g) = value.lock() {
            *g = Some(v);
        }
    };
    match device.get() {
        Some(v) => publish(v),
        // 黑幕没有可读回的亮度：以 100% 作为初始值，亮度条先满格显示。
        None => publish(1.0),
    }
    let mut last_read = Instant::now();
    while running.load(Ordering::Relaxed) {
        let p = pending.swap(NONE, Ordering::AcqRel);
        if p != NONE {
            let v = (p as f32 / 1000.0).clamp(0.0, 1.0);
            if let Some(ok) = device.set(v) {
                last_set.store(if ok { 1 } else { 2 }, Ordering::Relaxed);
                publish(v);
            }
        } else if last_read.elapsed() >= READ_EVERY {
            last_read = Instant::now();
            if let Some(v) = device.get() {
                publish(v);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
