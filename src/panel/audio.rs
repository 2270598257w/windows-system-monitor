//! 系统主音量控制：直接走 Core Audio（IAudioEndpointVolume），手写 COM vtable。

use std::ffi::c_void;
use std::ptr::{null, null_mut};

use windows_sys::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows_sys::core::GUID;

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
const IID_IMM_DEVICE: GUID = GUID {
    data1: 0xD666_063F,
    data2: 0x1587,
    data3: 0x4E43,
    data4: [0x81, 0xF1, 0xB9, 0x48, 0xE8, 0x07, 0x36, 0x3F],
};
const IID_IAUDIO_ENDPOINT_VOLUME: GUID = GUID {
    data1: 0x5CDF_2C82,
    data2: 0x841E,
    data3: 0x4546,
    data4: [0x97, 0x22, 0x0C, 0xF7, 0x40, 0x78, 0x22, 0x9A],
};

const E_RENDER: i32 = 0;
const E_CONSOLE: i32 = 0;

type HResult = i32;

#[repr(C)]
struct IUnknownVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HResult,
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
    open_property_store: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HResult,
    get_id: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> HResult,
    get_state: unsafe extern "system" fn(*mut c_void, *mut u32) -> HResult,
}

#[repr(C)]
struct IAudioEndpointVolumeVtbl {
    base: IUnknownVtbl,
    register_control_change_notify: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HResult,
    unregister_control_change_notify: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HResult,
    get_channel_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> HResult,
    set_master_volume_level:
        unsafe extern "system" fn(*mut c_void, f32, *const GUID) -> HResult,
    set_master_volume_level_scalar:
        unsafe extern "system" fn(*mut c_void, f32, *const GUID) -> HResult,
    get_master_volume_level: unsafe extern "system" fn(*mut c_void, *mut f32) -> HResult,
    get_master_volume_level_scalar: unsafe extern "system" fn(*mut c_void, *mut f32) -> HResult,
    set_channel_volume_level:
        unsafe extern "system" fn(*mut c_void, u32, f32, *const GUID) -> HResult,
    set_channel_volume_level_scalar:
        unsafe extern "system" fn(*mut c_void, u32, f32, *const GUID) -> HResult,
    get_channel_volume_level: unsafe extern "system" fn(*mut c_void, u32, *mut f32) -> HResult,
    get_channel_volume_level_scalar:
        unsafe extern "system" fn(*mut c_void, u32, *mut f32) -> HResult,
    set_mute: unsafe extern "system" fn(*mut c_void, i32, *const GUID) -> HResult,
    get_mute: unsafe extern "system" fn(*mut c_void, *mut i32) -> HResult,
    get_volume_step_info: unsafe extern "system" fn(*mut c_void, *mut u32, *mut u32) -> HResult,
    volume_step_up: unsafe extern "system" fn(*mut c_void, *const GUID) -> HResult,
    volume_step_down: unsafe extern "system" fn(*mut c_void, *const GUID) -> HResult,
    query_hardware_support: unsafe extern "system" fn(*mut c_void, *mut u32) -> HResult,
    get_volume_range:
        unsafe extern "system" fn(*mut c_void, *mut f32, *mut f32, *mut f32) -> HResult,
}

const DEVICE_STATE_ACTIVE: u32 = 1;

#[repr(C)]
struct IMMDeviceCollectionVtbl {
    base: IUnknownVtbl,
    get_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> HResult,
    item: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HResult,
}

const IID_IAUDIO_METER_INFORMATION: GUID = GUID {
    data1: 0xC022_16F6,
    data2: 0x8C67,
    data3: 0x4B5B,
    data4: [0x9D, 0x00, 0xD0, 0x08, 0xE7, 0x3E, 0x00, 0x64],
};

#[repr(C)]
struct IAudioMeterInformationVtbl {
    base: IUnknownVtbl,
    get_peak_value: unsafe extern "system" fn(*mut c_void, *mut f32) -> HResult,
    get_channels_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> HResult,
    get_channel_peak_value: unsafe extern "system" fn(*mut c_void, u32, *mut f32) -> HResult,
    calculate_average_peak_value: unsafe extern "system" fn(*mut c_void, u32, *mut f32) -> HResult,
}

/// 主音量控制器 + 峰值电平表。仅在创建它的线程（UI 线程）使用。
pub struct AudioControl {
    enumerator: *mut c_void,
    device: *mut c_void,
    volume: *mut c_void,
    meter: *mut c_void,
}

impl AudioControl {
    /// 创建控制器；失败时返回阶段说明与 HRESULT，便于诊断。
    pub fn new() -> std::result::Result<Self, String> {
        unsafe {
            let hr = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
            if hr < 0 {
                return Err(format!("CoInitializeEx 失败 0x{hr:08X}"));
            }

            let mut enumerator: *mut c_void = null_mut();
            let hr = CoCreateInstance(
                &CLSID_MM_DEVICE_ENUMERATOR,
                null_mut(),
                CLSCTX_ALL,
                &IID_IMM_DEVICE_ENUMERATOR,
                &mut enumerator,
            );
            if hr < 0 || enumerator.is_null() {
                CoUninitialize();
                return Err(format!("CoCreateInstance(MMDeviceEnumerator) 失败 0x{hr:08X}"));
            }
            let enum_vtbl = *(enumerator as *mut *mut IMMDeviceEnumeratorVtbl);

            let mut device: *mut c_void = null_mut();
            let hr_default = ((*enum_vtbl).get_default_audio_endpoint)(
                enumerator,
                E_RENDER,
                E_CONSOLE,
                &mut device,
            );
            if hr_default < 0 || device.is_null() {
                // SYSTEM 身份 / 刚开机时可能拿不到"默认设备"，退回枚举第一个活动播放端点。
                device = null_mut();
                let mut coll: *mut c_void = null_mut();
                let hr_enum = ((*enum_vtbl).enum_audio_endpoints)(
                    enumerator,
                    E_RENDER,
                    DEVICE_STATE_ACTIVE,
                    &mut coll,
                );
                let mut count = 0u32;
                if hr_enum >= 0 && !coll.is_null() {
                    let cv = *(coll as *mut *mut IMMDeviceCollectionVtbl);
                    ((*cv).get_count)(coll, &mut count);
                    for i in 0..count {
                        let mut cand: *mut c_void = null_mut();
                        if ((*cv).item)(coll, i, &mut cand) >= 0 && !cand.is_null() {
                            device = cand;
                            break;
                        }
                    }
                    ((*cv).base.release)(coll);
                }
                if device.is_null() {
                    ((*enum_vtbl).base.release)(enumerator);
                    CoUninitialize();
                    return Err(format!(
                        "GetDefaultAudioEndpoint 失败 0x{hr_default:08X}，活动播放设备 {count} 个"
                    ));
                }
            }
            let dev_vtbl = *(device as *mut *mut IMMDeviceVtbl);

            // 诊断：确认拿到的对象确实是 IMMDevice
            let mut as_device: *mut c_void = null_mut();
            let hr_identity =
                ((*dev_vtbl).base.query_interface)(device, &IID_IMM_DEVICE, &mut as_device);
            if !as_device.is_null() {
                let vt = *(as_device as *mut *mut IMMDeviceVtbl);
                ((*vt).base.release)(as_device);
            }

            // 首选 Activate（CLSCTX_INPROC_SERVER），失败则退回 QueryInterface
            let mut volume: *mut c_void = null_mut();
            let hr_activate = ((*dev_vtbl).activate)(
                device,
                &IID_IAUDIO_ENDPOINT_VOLUME,
                1, // CLSCTX_INPROC_SERVER
                null_mut(),
                &mut volume,
            );
            let mut via = "Activate";
            if hr_activate < 0 || volume.is_null() {
                volume = null_mut();
                let hr_qi = ((*dev_vtbl).base.query_interface)(
                    device,
                    &IID_IAUDIO_ENDPOINT_VOLUME,
                    &mut volume,
                );
                via = "QueryInterface";
                if hr_qi < 0 || volume.is_null() {
                    ((*dev_vtbl).base.release)(device);
                    ((*enum_vtbl).base.release)(enumerator);
                    CoUninitialize();
                    return Err(format!(
                        "IMMDevice 身份 0x{hr_identity:08X}，Activate 0x{hr_activate:08X}，QI 0x{hr_qi:08X}"
                    ));
                }
            }
            let _ = via;

            // 峰值电平表（可选）：失败不影响音量控制
            let mut meter: *mut c_void = null_mut();
            let hr_meter = ((*dev_vtbl).activate)(
                device,
                &IID_IAUDIO_METER_INFORMATION,
                1, // CLSCTX_INPROC_SERVER
                null_mut(),
                &mut meter,
            );
            if hr_meter < 0 || meter.is_null() {
                meter = null_mut();
            }

            Ok(Self {
                enumerator,
                device,
                volume,
                meter,
            })
        }
    }

    fn vtbl(&self) -> *mut IAudioEndpointVolumeVtbl {
        unsafe { *(self.volume as *mut *mut IAudioEndpointVolumeVtbl) }
    }

    /// 返回 (音量 0~1, 是否静音)
    pub fn get(&self) -> (f32, bool) {
        unsafe {
            let vtbl = self.vtbl();
            let mut scalar: f32 = 0.0;
            let mut mute: i32 = 0;
            ((*vtbl).get_master_volume_level_scalar)(self.volume, &mut scalar);
            ((*vtbl).get_mute)(self.volume, &mut mute);
            (scalar.clamp(0.0, 1.0), mute != 0)
        }
    }

    pub fn set(&self, scalar: f32, mute: bool) {
        unsafe {
            let vtbl = self.vtbl();
            ((*vtbl).set_master_volume_level_scalar)(
                self.volume,
                scalar.clamp(0.0, 1.0),
                null(),
            );
            ((*vtbl).set_mute)(self.volume, if mute { 1 } else { 0 }, null());
        }
    }

    /// 当前输出峰值电平（0.0 ~ 1.0）；没有电平表时返回 0。
    pub fn peak(&self) -> f32 {
        if self.meter.is_null() {
            return 0.0;
        }
        unsafe {
            let vtbl = *(self.meter as *mut *mut IAudioMeterInformationVtbl);
            let mut value: f32 = 0.0;
            let hr = ((*vtbl).get_peak_value)(self.meter, &mut value);
            if hr < 0 || !value.is_finite() {
                return 0.0;
            }
            value.clamp(0.0, 1.0)
        }
    }

    /// 是否拿到了峰值电平表。
    pub fn has_meter(&self) -> bool {
        !self.meter.is_null()
    }
}

impl Drop for AudioControl {
    fn drop(&mut self) {
        unsafe {
            if !self.meter.is_null() {
                let vtbl = *(self.meter as *mut *mut IAudioMeterInformationVtbl);
                ((*vtbl).base.release)(self.meter);
            }
            let vtbl = self.vtbl();
            ((*vtbl).base.release)(self.volume);
            let dev_vtbl = *(self.device as *mut *mut IMMDeviceVtbl);
            ((*dev_vtbl).base.release)(self.device);
            let enum_vtbl = *(self.enumerator as *mut *mut IMMDeviceEnumeratorVtbl);
            ((*enum_vtbl).base.release)(self.enumerator);
            CoUninitialize();
        }
    }
}
