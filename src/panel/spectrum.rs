//! 音频频谱：WASAPI 环回采集 + 1024 点 FFT。
//!
//! 只在检测到有声音时才启动采集线程，静音 3 秒后自动停掉 —— 空闲时零开销。
//! 采集线程把每个声道的样本混成单声道，攒够 1024 个点做一次 FFT，
//! 再按对数分频折成 16 段能量写进共享数组；界面线程只读最新一帧。

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows_sys::core::GUID;

/// 频段数：与光带分段对应。
pub const BANDS: usize = 16;
const FFT_SIZE: usize = 1024;

const CLSID_MM_DEVICE_ENUMERATOR: GUID = GUID {
    data1: 0xBCDE_0395,
    data2: 0xE52F,
    data3: 0x467C,
    data4: [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E],
};
const IID_IMM_DEVICE_ENUMERATOR: GUID = GUID {
    data1: 0xA956_64D2,
    data2: 0x9614,
    data3: 0x4F35,
    data4: [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6],
};
const IID_IAUDIO_CLIENT: GUID = GUID {
    data1: 0x1CB9_AD4C,
    data2: 0xDBFA,
    data3: 0x4C32,
    data4: [0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2],
};
const IID_IAUDIO_CAPTURE_CLIENT: GUID = GUID {
    data1: 0xC8AD_BD64,
    data2: 0xE71E,
    data3: 0x48A0,
    data4: [0xA4, 0xDE, 0x18, 0x5C, 0x39, 0x5C, 0xD3, 0x17],
};

const E_RENDER: i32 = 0;
const E_CONSOLE: i32 = 0;
/// `AUDCLNT_SHAREMODE_SHARED`
const SHARED: u32 = 0;
/// `AUDCLNT_STREAMFLAGS_LOOPBACK`：采集"正在播放"的声音，而不是麦克风。
const LOOPBACK: u32 = 0x0002_0000;
/// 环回缓冲时长（100ns 单位）：100ms，足够跟上帧率又不至于攒太多延迟。
const BUFFER_HNS: i64 = 1_000_000;

type HResult = i32;

#[repr(C)]
struct IUnknownVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HResult,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct IMMDeviceEnumeratorVtbl {
    base: IUnknownVtbl,
    enum_audio_endpoints:
        unsafe extern "system" fn(*mut c_void, i32, u32, *mut *mut c_void) -> HResult,
    get_default_audio_endpoint:
        unsafe extern "system" fn(*mut c_void, i32, i32, *mut *mut c_void) -> HResult,
    get_device: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> HResult,
    register_endpoint_notification_callback:
        unsafe extern "system" fn(*mut c_void, *mut c_void) -> HResult,
    unregister_endpoint_notification_callback:
        unsafe extern "system" fn(*mut c_void, *mut c_void) -> HResult,
}

#[repr(C)]
struct IMMDeviceVtbl {
    base: IUnknownVtbl,
    activate: unsafe extern "system" fn(
        *mut c_void,
        *const GUID,
        u32,
        *mut c_void,
        *mut *mut c_void,
    ) -> HResult,
    open_property_store:
        unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HResult,
    get_id: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> HResult,
    get_state: unsafe extern "system" fn(*mut c_void, *mut u32) -> HResult,
}

#[repr(C)]
struct IAudioClientVtbl {
    base: IUnknownVtbl,
    initialize: unsafe extern "system" fn(
        *mut c_void,
        u32,
        u32,
        i64,
        i64,
        *const WaveFormatEx,
        *const GUID,
    ) -> HResult,
    get_buffer_size: unsafe extern "system" fn(*mut c_void, *mut u32) -> HResult,
    get_stream_latency: unsafe extern "system" fn(*mut c_void, *mut i64) -> HResult,
    get_current_padding: unsafe extern "system" fn(*mut c_void, *mut u32) -> HResult,
    is_format_supported: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const WaveFormatEx,
        *mut *mut WaveFormatEx,
    ) -> HResult,
    get_mix_format: unsafe extern "system" fn(*mut c_void, *mut *mut WaveFormatEx) -> HResult,
    get_device_period: unsafe extern "system" fn(*mut c_void, *mut i64, *mut i64) -> HResult,
    start: unsafe extern "system" fn(*mut c_void) -> HResult,
    stop: unsafe extern "system" fn(*mut c_void) -> HResult,
    reset: unsafe extern "system" fn(*mut c_void) -> HResult,
    set_event_handle: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HResult,
    get_service:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HResult,
}

#[repr(C)]
struct IAudioCaptureClientVtbl {
    base: IUnknownVtbl,
    get_buffer: unsafe extern "system" fn(
        *mut c_void,
        *mut *mut u8,
        *mut u32,
        *mut u32,
        *mut u64,
        *mut u64,
    ) -> HResult,
    release_buffer: unsafe extern "system" fn(*mut c_void, u32) -> HResult,
    get_next_packet_size: unsafe extern "system" fn(*mut c_void, *mut u32) -> HResult,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WaveFormatEx {
    format_tag: u16,
    channels: u16,
    samples_per_sec: u32,
    avg_bytes_per_sec: u32,
    block_align: u16,
    bits_per_sample: u16,
    cb_size: u16,
}

/// 原地基 2 FFT（Cooley–Tukey）。`re`/`im` 长度必须是 2 的幂。
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -2.0 * std::f32::consts::PI / len as f32;
        let (wr, wi) = (ang.cos(), ang.sin());
        let half = len / 2;
        let mut i = 0;
        while i < n {
            let (mut cr, mut ci) = (1.0f32, 0.0f32);
            for k in 0..half {
                let a = i + k;
                let b = a + half;
                let vr = re[b] * cr - im[b] * ci;
                let vi = re[b] * ci + im[b] * cr;
                re[b] = re[a] - vr;
                im[b] = im[a] - vi;
                re[a] += vr;
                im[a] += vi;
                let ncr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = ncr;
            }
            i += len;
        }
        len <<= 1;
    }
}

/// 把幅度谱折成 16 段对数分频能量（0~1）。
fn bands_from(re: &[f32], im: &[f32], sample_rate: u32, out: &mut [f32; BANDS]) {
    let bin_hz = sample_rate as f32 / FFT_SIZE as f32;
    let f_min = 40.0f32;
    let f_max = 16000.0f32;
    for (b, slot) in out.iter_mut().enumerate() {
        let f0 = f_min * (f_max / f_min).powf(b as f32 / BANDS as f32);
        let f1 = f_min * (f_max / f_min).powf((b + 1) as f32 / BANDS as f32);
        let i0 = ((f0 / bin_hz) as usize).clamp(1, FFT_SIZE / 2 - 1);
        let i1 = ((f1 / bin_hz) as usize).clamp(i0 + 1, FFT_SIZE / 2);
        let mut sum = 0f32;
        for i in i0..i1 {
            sum += (re[i] * re[i] + im[i] * im[i]).sqrt();
        }
        let avg = sum / (i1 - i0) as f32;
        // 满幅正弦的峰值约 FFT_SIZE/2；-54dB 以下当作静音。
        let db = 20.0 * (avg / (FFT_SIZE as f32 / 4.0) + 1e-9).log10();
        *slot = ((db + 54.0) / 54.0).clamp(0.0, 1.0);
    }
}

fn read_sample(bytes: &[u8], bits: u16) -> f32 {
    match bits {
        16 => i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32768.0,
        24 => i32::from_le_bytes([0, bytes[0], bytes[1], bytes[2]]) as f32 / 8_388_608.0,
        32 => f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        _ => 0.0,
    }
}

/// 采集线程：环回抓"正在播放"的声音，做 FFT 后把 16 段能量写进共享数组。
fn capture_loop(bands: Arc<Mutex<[f32; BANDS]>>, active: Arc<AtomicBool>) {
    unsafe {
        if CoInitializeEx(null(), COINIT_MULTITHREADED as u32) < 0 {
            return;
        }
        let mut enumerator: *mut c_void = null_mut();
        if CoCreateInstance(
            &CLSID_MM_DEVICE_ENUMERATOR,
            null_mut(),
            CLSCTX_ALL,
            &IID_IMM_DEVICE_ENUMERATOR,
            &mut enumerator,
        ) < 0
            || enumerator.is_null()
        {
            CoUninitialize();
            return;
        }
        let enum_vtbl = *(enumerator as *mut *mut IMMDeviceEnumeratorVtbl);
        let mut device: *mut c_void = null_mut();
        if ((*enum_vtbl).get_default_audio_endpoint)(enumerator, E_RENDER, E_CONSOLE, &mut device)
            < 0
            || device.is_null()
        {
            ((*enum_vtbl).base.release)(enumerator);
            CoUninitialize();
            return;
        }
        let dev_vtbl = *(device as *mut *mut IMMDeviceVtbl);
        let mut client: *mut c_void = null_mut();
        if ((*dev_vtbl).activate)(device, &IID_IAUDIO_CLIENT, 1, null_mut(), &mut client) < 0
            || client.is_null()
        {
            ((*dev_vtbl).base.release)(device);
            ((*enum_vtbl).base.release)(enumerator);
            CoUninitialize();
            return;
        }
        let client_vtbl = *(client as *mut *mut IAudioClientVtbl);
        let mut pwfx: *mut WaveFormatEx = null_mut();
        if ((*client_vtbl).get_mix_format)(client, &mut pwfx) < 0 || pwfx.is_null() {
            ((*client_vtbl).base.release)(client);
            ((*dev_vtbl).base.release)(device);
            ((*enum_vtbl).base.release)(enumerator);
            CoUninitialize();
            return;
        }
        let fmt = *pwfx;
        let init = ((*client_vtbl).initialize)(
            client,
            SHARED,
            LOOPBACK,
            BUFFER_HNS,
            0,
            pwfx,
            null(),
        );
        if init < 0 {
            ((*client_vtbl).base.release)(client);
            ((*dev_vtbl).base.release)(device);
            ((*enum_vtbl).base.release)(enumerator);
            CoUninitialize();
            return;
        }
        let mut capture: *mut c_void = null_mut();
        if ((*client_vtbl).get_service)(client, &IID_IAUDIO_CAPTURE_CLIENT, &mut capture) < 0
            || capture.is_null()
        {
            ((*client_vtbl).base.release)(client);
            ((*dev_vtbl).base.release)(device);
            ((*enum_vtbl).base.release)(enumerator);
            CoUninitialize();
            return;
        }
        let cap_vtbl = *(capture as *mut *mut IAudioCaptureClientVtbl);
        if ((*client_vtbl).start)(client) < 0 {
            ((*cap_vtbl).base.release)(capture);
            ((*client_vtbl).base.release)(client);
            ((*dev_vtbl).base.release)(device);
            ((*enum_vtbl).base.release)(enumerator);
            CoUninitialize();
            return;
        }

        let channels = fmt.channels.max(1) as usize;
        let bytes_per_sample = (fmt.bits_per_sample / 8).max(1) as usize;
        let block_align = fmt.block_align.max(1) as usize;
        let mut mono: Vec<f32> = Vec::with_capacity(FFT_SIZE * 2);
        let mut re = vec![0f32; FFT_SIZE];
        let mut im = vec![0f32; FFT_SIZE];
        let mut window = vec![0f32; FFT_SIZE];
        for (i, w) in window.iter_mut().enumerate() {
            *w = 0.5
                - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (FFT_SIZE - 1) as f32).cos();
        }

        while active.load(Ordering::Relaxed) {
            let mut packet = 0u32;
            if ((*cap_vtbl).get_next_packet_size)(capture, &mut packet) < 0 {
                break;
            }
            if packet == 0 {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            let mut data: *mut u8 = null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            if ((*cap_vtbl).get_buffer)(
                capture,
                &mut data,
                &mut frames,
                &mut flags,
                null_mut(),
                null_mut(),
            ) < 0
            {
                break;
            }
            if !data.is_null() && frames > 0 {
                let bytes = std::slice::from_raw_parts(data, frames as usize * block_align);
                for f in 0..frames as usize {
                    let base = f * block_align;
                    let mut sum = 0f32;
                    for c in 0..channels {
                        let off = base + c * bytes_per_sample;
                        if off + bytes_per_sample <= bytes.len() {
                            sum += read_sample(&bytes[off..off + bytes_per_sample], fmt.bits_per_sample);
                        }
                    }
                    mono.push(sum / channels as f32);
                }
            }
            let _ = ((*cap_vtbl).release_buffer)(capture, frames);

            while mono.len() >= FFT_SIZE {
                for i in 0..FFT_SIZE {
                    re[i] = mono[i] * window[i];
                    im[i] = 0.0;
                }
                mono.drain(..FFT_SIZE);
                fft(&mut re, &mut im);
                let mut b = [0f32; BANDS];
                bands_from(&re, &im, fmt.samples_per_sec, &mut b);
                if let Ok(mut g) = bands.lock() {
                    *g = b;
                }
            }
        }

        let _ = ((*client_vtbl).stop)(client);
        ((*cap_vtbl).base.release)(capture);
        ((*client_vtbl).base.release)(client);
        ((*dev_vtbl).base.release)(device);
        ((*enum_vtbl).base.release)(enumerator);
        CoUninitialize();
    }
}

/// 频谱采集器：界面线程持有，按需启动 / 停止采集线程。
pub struct Spectrum {
    bands: Arc<Mutex<[f32; BANDS]>>,
    active: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    idle_since: Option<Instant>,
}

impl Spectrum {
    pub fn new() -> Self {
        Self {
            bands: Arc::new(Mutex::new([0.0; BANDS])),
            active: Arc::new(AtomicBool::new(false)),
            handle: None,
            idle_since: None,
        }
    }

    /// 有声音时启动采集线程（已在跑就什么都不做）。
    pub fn start(&mut self) {
        if self.handle.is_some() {
            self.idle_since = None;
            return;
        }
        let bands = Arc::clone(&self.bands);
        let active = Arc::clone(&self.active);
        active.store(true, Ordering::Relaxed);
        self.handle = std::thread::Builder::new()
            .name("sysmon-spectrum".into())
            .spawn(move || capture_loop(bands, active))
            .ok();
        self.idle_since = None;
    }

    /// 静音超过 3 秒就停掉采集线程，空闲时零开销。
    pub fn stop_if_idle(&mut self, level: f32) {
        if self.handle.is_none() {
            return;
        }
        if level > 0.02 {
            self.idle_since = None;
            return;
        }
        let since = *self.idle_since.get_or_insert_with(Instant::now);
        if since.elapsed() < Duration::from_secs(3) {
            return;
        }
        self.stop();
    }

    pub fn stop(&mut self) {
        self.active.store(false, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        if let Ok(mut g) = self.bands.lock() {
            *g = [0.0; BANDS];
        }
        self.idle_since = None;
    }

    /// 最新一帧的 16 段能量；采集线程没在跑时返回 None（走纯电平光带）。
    pub fn bands(&self) -> Option<[f32; BANDS]> {
        if self.handle.is_none() {
            return None;
        }
        self.bands.lock().ok().map(|g| *g)
    }
}

impl Drop for Spectrum {
    fn drop(&mut self) {
        self.stop();
    }
}
