//! 屏幕亮度控制。
//!
//! 优先走 WMI `WmiMonitorBrightness`（笔记本内屏的真实背光亮度），拿不到时退回
//! 伽马斜坡（`SetDeviceGammaRamp`，纯软件调光，任何显示器都可用）。
//!
//! 没有采用 DDC/CI（dxva2）：部分虚拟显示器 / 远程桌面驱动在
//! `GetPhysicalMonitorsFromHMONITOR` 里直接崩溃，会把整个面板带死。
//!
//! 两种接口每次调用都要几十毫秒以上，所以全部放在后台线程里做：界面线程只写一个
//! "目标值"，由后台线程合并后下发，绝不阻塞消息循环或鼠标钩子。

use std::collections::HashMap;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Graphics::Gdi::{GetDC, HDC, ReleaseDC};
use wmi::{Variant, WMIConnection};

/// 没有待应用的目标值。
const NONE: u32 = u32::MAX;
/// 亮度读取间隔：其它程序（快捷键 / 显示器 OSD）改了亮度也能同步过来。
const READ_EVERY: Duration = Duration::from_secs(2);
/// 软件调光的下限：再暗就看不清屏幕了。
const MIN_GAMMA: f32 = 0.08;

/// `RAMP`（wingdi.h）：三个通道各 256 个 16 位输出值。
#[repr(C)]
struct Ramp {
    red: [u16; 256],
    green: [u16; 256],
    blue: [u16; 256],
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn GetDeviceGammaRamp(hdc: HDC, ramp: *mut Ramp) -> i32;
    fn SetDeviceGammaRamp(hdc: HDC, ramp: *const Ramp) -> i32;
}

/// 亮度控制器：后台线程负责与显示器通信，界面线程只读写这里的原子量。
pub struct BrightnessControl {
    value: Arc<Mutex<Option<f32>>>,
    pending: Arc<AtomicU32>,
    running: Arc<AtomicBool>,
}

impl BrightnessControl {
    pub fn new() -> Self {
        let value = Arc::new(Mutex::new(None));
        let pending = Arc::new(AtomicU32::new(NONE));
        let running = Arc::new(AtomicBool::new(true));
        let (v, p, r) = (
            Arc::clone(&value),
            Arc::clone(&pending),
            Arc::clone(&running),
        );
        std::thread::spawn(move || worker(v, p, r));
        Self {
            value,
            pending,
            running,
        }
    }

    /// 当前亮度（0~1）；`None` 表示这台机器的显示器不支持亮度控制。
    pub fn value(&self) -> Option<f32> {
        self.value.lock().ok().and_then(|v| *v)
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
    /// 其它显示器：伽马斜坡软件调光。
    Gamma(Gamma),
}

impl Device {
    fn open() -> Option<Self> {
        if let Some(w) = open_wmi() {
            if w.get().is_some() {
                return Some(Device::Wmi(w));
            }
        }
        Gamma::open().map(Device::Gamma)
    }

    fn get(&self) -> Option<f32> {
        match self {
            Device::Wmi(w) => w.get(),
            Device::Gamma(g) => g.get(),
        }
    }

    fn set(&self, v: f32) {
        match self {
            Device::Wmi(w) => w.set(v),
            Device::Gamma(g) => g.set(v),
        }
    }
}

/// 软件调光：按比例缩放整条伽马斜坡，100% 时就是系统默认的线性斜坡。
struct Gamma {
    dc: HDC,
}

impl Gamma {
    fn open() -> Option<Self> {
        let dc = unsafe { GetDC(null_mut()) };
        if dc.is_null() { None } else { Some(Gamma { dc }) }
    }

    fn get(&self) -> Option<f32> {
        let mut ramp: Ramp = unsafe { std::mem::zeroed() };
        if unsafe { GetDeviceGammaRamp(self.dc, &mut ramp) } == 0 {
            return None;
        }
        // 斜坡是按比例缩放的线性表：最高端输出 / 65535 就是当前亮度系数。
        let top = ramp.red[255].max(ramp.green[255]).max(ramp.blue[255]) as f32;
        Some((top / 65535.0).clamp(0.0, 1.0))
    }

    fn set(&self, v: f32) {
        let k = v.clamp(MIN_GAMMA, 1.0);
        let mut ramp: Ramp = unsafe { std::mem::zeroed() };
        for i in 0..256 {
            let value = ((i as f32 * 257.0 * k).round() as i32).clamp(0, 65535) as u16;
            ramp.red[i] = value;
            ramp.green[i] = value;
            ramp.blue[i] = value;
        }
        unsafe {
            SetDeviceGammaRamp(self.dc, &ramp);
        }
    }
}

impl Drop for Gamma {
    fn drop(&mut self) {
        unsafe {
            ReleaseDC(null_mut(), self.dc);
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

    fn set(&self, v: f32) {
        let Ok(methods) = self.conn.get_object("WmiMonitorBrightnessMethods") else {
            return;
        };
        let Ok(params) = methods.spawn_instance() else {
            return;
        };
        let _ = params.put_property("InstanceName", Variant::String(self.instance.clone()));
        let _ = params.put_property("Timeout", Variant::UI4(1));
        let _ = params.put_property(
            "Brightness",
            Variant::UI1((v * 100.0).round().clamp(0.0, 100.0) as u8),
        );
        let path = format!("WmiMonitorBrightnessMethods.InstanceName='{}'", self.instance);
        let _ = self.conn.exec_method(path, "WmiSetBrightness", Some(&params));
    }
}

fn worker(value: Arc<Mutex<Option<f32>>>, pending: Arc<AtomicU32>, running: Arc<AtomicBool>) {
    let device = Device::open();
    let publish = |v: Option<f32>| {
        if let Ok(mut g) = value.lock() {
            *g = v;
        }
    };
    if let Some(d) = device.as_ref() {
        publish(d.get());
    }
    let mut last_read = Instant::now();
    while running.load(Ordering::Relaxed) {
        let p = pending.swap(NONE, Ordering::AcqRel);
        if p != NONE {
            let v = (p as f32 / 1000.0).clamp(0.0, 1.0);
            if let Some(d) = device.as_ref() {
                d.set(v);
                publish(Some(v));
            }
        } else if last_read.elapsed() >= READ_EVERY {
            last_read = Instant::now();
            if let Some(d) = device.as_ref() {
                publish(d.get());
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
