//! Automatic default audio device switcher (Windows COM IPolicyConfig, Linux pactl, macOS no-op/SwitchAudioSource).

#[cfg(target_os = "windows")]
mod win_impl {
use std::ffi::c_void;
use windows_sys::core::{GUID, HRESULT, PWSTR};
use windows_sys::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, EDataFlow, ERole,
    MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_APARTMENTTHREADED, STGM_READ,
};
use windows_sys::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

// CLSID_PolicyConfigClient {870af99c-171d-4f9e-af0d-e63df40c2bc9}
const CLSID_POLICY_CONFIG: GUID = GUID {
    data1: 0x870af99c,
    data2: 0x171d,
    data3: 0x4f9e,
    data4: [0xaf, 0x0d, 0xe6, 0x3d, 0xf4, 0x0c, 0x2b, 0xc9],
};

// IID_IPolicyConfig {f8679f50-850a-41cf-9c72-430f290290c8}
const IID_POLICY_CONFIG: GUID = GUID {
    data1: 0xf8679f50,
    data2: 0x850a,
    data3: 0x41cf,
    data4: [0x9c, 0x72, 0x43, 0x0f, 0x29, 0x02, 0x90, 0xc8],
};

// IID_IMMDeviceEnumerator {a95664d2-9614-4f35-a746-de8db63617e6}
const IID_IMM_DEVICE_ENUMERATOR: GUID = GUID {
    data1: 0xa95664d2,
    data2: 0x9614,
    data3: 0x4f35,
    data4: [0xa7, 0x46, 0xde, 0x8d, 0xb6, 0x36, 0x17, 0xe6],
};

// PKEY_Device_FriendlyName {a45c254e-df1c-4efd-8020-67d146a850e0}, pid 14
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID {
        data1: 0xa45c254e,
        data2: 0xdf1c,
        data3: 0x4efd,
        data4: [0x80, 0x20, 0x67, 0xd1, 0x46, 0xa8, 0x50, 0xe0],
    },
    pid: 14,
};

#[repr(C)]
struct IPolicyConfigVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_mix_format: *const c_void,
    get_device_format: *const c_void,
    reset_device_format: *const c_void,
    set_device_format: *const c_void,
    get_processing_period: *const c_void,
    set_processing_period: *const c_void,
    get_share_mode: *const c_void,
    set_share_mode: *const c_void,
    get_property_value: *const c_void,
    set_property_value: *const c_void,
    set_default_endpoint: unsafe extern "system" fn(*mut c_void, *const u16, ERole) -> HRESULT,
    set_endpoint_visibility: *const c_void,
}

#[repr(C)]
struct IMMDeviceEnumeratorVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    enum_audio_endpoints: unsafe extern "system" fn(*mut c_void, EDataFlow, u32, *mut *mut c_void) -> HRESULT,
    get_default_audio_endpoint: unsafe extern "system" fn(*mut c_void, EDataFlow, ERole, *mut *mut c_void) -> HRESULT,
    get_device: *const c_void,
    register_endpoint_notification_callback: *const c_void,
    unregister_endpoint_notification_callback: *const c_void,
}

#[repr(C)]
struct IMMDeviceCollectionVtbl {
    query_interface: *const c_void,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
    item: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
struct IMMDeviceVtbl {
    query_interface: *const c_void,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    activate: *const c_void,
    open_property_store: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT,
    get_id: unsafe extern "system" fn(*mut c_void, *mut PWSTR) -> HRESULT,
    get_state: *const c_void,
}

#[repr(C)]
struct IPropertyStoreVtbl {
    query_interface: *const c_void,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_count: *const c_void,
    get_at: *const c_void,
    get_value: unsafe extern "system" fn(*mut c_void, *const PROPERTYKEY, *mut [u8; 24]) -> HRESULT,
    set_value: *const c_void,
    commit: *const c_void,
}

unsafe fn pwstr_to_string(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *p.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
}

unsafe fn com_release(obj: *mut c_void) {
    if !obj.is_null() {
        let vtbl = *(obj as *const *const IPolicyConfigVtbl);
        ((*vtbl).release)(obj);
    }
}

unsafe fn get_device_id(dev: *mut c_void) -> Option<Vec<u16>> {
    let vtbl = *(dev as *const *const IMMDeviceVtbl);
    let mut id_ptr: PWSTR = std::ptr::null_mut();
    if ((*vtbl).get_id)(dev, &mut id_ptr) != 0 || id_ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    while *id_ptr.add(len) != 0 {
        len += 1;
    }
    let vec = std::slice::from_raw_parts(id_ptr, len + 1).to_vec();
    CoTaskMemFree(id_ptr as *const c_void);
    Some(vec)
}

unsafe fn get_device_name(dev: *mut c_void) -> String {
    let vtbl = *(dev as *const *const IMMDeviceVtbl);
    let mut store: *mut c_void = std::ptr::null_mut();
    if ((*vtbl).open_property_store)(dev, STGM_READ as u32, &mut store) != 0 || store.is_null() {
        return String::new();
    }
    let svtbl = *(store as *const *const IPropertyStoreVtbl);
    let mut prop = [0u8; 24];
    let hr = ((*svtbl).get_value)(store, &PKEY_DEVICE_FRIENDLY_NAME, &mut prop);
    let mut name = String::new();
    if hr == 0 {
        let vt = u16::from_le_bytes([prop[0], prop[1]]);
        if vt == 31 {
            // VT_LPWSTR: pointer at offset 8
            let ptr = usize::from_le_bytes(prop[8..16].try_into().unwrap()) as PWSTR;
            name = pwstr_to_string(ptr);
            CoTaskMemFree(ptr as *const c_void);
        }
    }
    com_release(store);
    name
}

unsafe fn set_default_id(id: &[u16]) {
    let mut pc: *mut c_void = std::ptr::null_mut();
    if CoCreateInstance(&CLSID_POLICY_CONFIG, std::ptr::null_mut(), CLSCTX_ALL, &IID_POLICY_CONFIG, &mut pc) == 0 && !pc.is_null() {
        let vtbl = *(pc as *const *const IPolicyConfigVtbl);
        ((*vtbl).set_default_endpoint)(pc, id.as_ptr(), eConsole);
        ((*vtbl).set_default_endpoint)(pc, id.as_ptr(), eMultimedia);
        ((*vtbl).set_default_endpoint)(pc, id.as_ptr(), eCommunications);
        com_release(pc);
    }
}

pub struct SavedDefaults {
    pub orig_render_id: Option<Vec<u16>>,
    pub orig_capture_id: Option<Vec<u16>>,
}

/// Switch Windows default mic -> CABLE Output and default speakers -> Hi-Fi Cable Input,
/// returning the original IDs so they can be restored when the call ends.
pub fn switch_to_virtual_defaults() -> SavedDefaults {
    let mut saved = SavedDefaults {
        orig_render_id: None,
        orig_capture_id: None,
    };
    unsafe {
        let _ = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let mut enum_ptr: *mut c_void = std::ptr::null_mut();
        if CoCreateInstance(
            &MMDeviceEnumerator,
            std::ptr::null_mut(),
            CLSCTX_ALL,
            &IID_IMM_DEVICE_ENUMERATOR,
            &mut enum_ptr,
        ) != 0
            || enum_ptr.is_null()
        {
            return saved;
        }
        let evtbl = *(enum_ptr as *const *const IMMDeviceEnumeratorVtbl);

        // Save original defaults (only if they are NOT already virtual cables)
        let mut def_r: *mut c_void = std::ptr::null_mut();
        if ((*evtbl).get_default_audio_endpoint)(enum_ptr, eRender, eConsole, &mut def_r) == 0 && !def_r.is_null() {
            let nm = get_device_name(def_r).to_lowercase();
            if !nm.contains("cable") && !nm.contains("hi-fi") && !nm.contains("vb-audio") {
                saved.orig_render_id = get_device_id(def_r);
            }
            com_release(def_r);
        }
        let mut def_c: *mut c_void = std::ptr::null_mut();
        if ((*evtbl).get_default_audio_endpoint)(enum_ptr, eCapture, eConsole, &mut def_c) == 0 && !def_c.is_null() {
            let nm = get_device_name(def_c).to_lowercase();
            if !nm.contains("cable") && !nm.contains("hi-fi") && !nm.contains("vb-audio") {
                saved.orig_capture_id = get_device_id(def_c);
            }
            com_release(def_c);
        }

        // Find CABLE Output (eCapture) & Hi-Fi Cable Input (eRender)
        let mut cap_col: *mut c_void = std::ptr::null_mut();
        if ((*evtbl).enum_audio_endpoints)(enum_ptr, eCapture, DEVICE_STATE_ACTIVE, &mut cap_col) == 0 && !cap_col.is_null() {
            let cvtbl = *(cap_col as *const *const IMMDeviceCollectionVtbl);
            let mut cnt = 0u32;
            ((*cvtbl).get_count)(cap_col, &mut cnt);
            for i in 0..cnt {
                let mut dev: *mut c_void = std::ptr::null_mut();
                if ((*cvtbl).item)(cap_col, i, &mut dev) == 0 && !dev.is_null() {
                    let nm = get_device_name(dev).to_lowercase();
                    if nm.contains("cable output") {
                        if let Some(id) = get_device_id(dev) {
                            set_default_id(&id);
                            com_release(dev);
                            break;
                        }
                    }
                    com_release(dev);
                }
            }
            com_release(cap_col);
        }

        let mut ren_col: *mut c_void = std::ptr::null_mut();
        if ((*evtbl).enum_audio_endpoints)(enum_ptr, eRender, DEVICE_STATE_ACTIVE, &mut ren_col) == 0 && !ren_col.is_null() {
            let rvtbl = *(ren_col as *const *const IMMDeviceCollectionVtbl);
            let mut cnt = 0u32;
            ((*rvtbl).get_count)(ren_col, &mut cnt);
            for i in 0..cnt {
                let mut dev: *mut c_void = std::ptr::null_mut();
                if ((*rvtbl).item)(ren_col, i, &mut dev) == 0 && !dev.is_null() {
                    let nm = get_device_name(dev).to_lowercase();
                    if nm.contains("hi-fi cable") {
                        if let Some(id) = get_device_id(dev) {
                            set_default_id(&id);
                            com_release(dev);
                            break;
                        }
                    }
                    com_release(dev);
                }
            }
            com_release(ren_col);
        }

        com_release(enum_ptr);
    }
    saved
}

unsafe fn find_and_set_by_name(evtbl: *const IMMDeviceEnumeratorVtbl, enum_ptr: *mut c_void, flow: EDataFlow, target_name: Option<&str>) {
    let mut col: *mut c_void = std::ptr::null_mut();
    if ((*evtbl).enum_audio_endpoints)(enum_ptr, flow, DEVICE_STATE_ACTIVE, &mut col) != 0 || col.is_null() {
        return;
    }
    let cvtbl = *(col as *const *const IMMDeviceCollectionVtbl);
    let mut cnt = 0u32;
    ((*cvtbl).get_count)(col, &mut cnt);
    let mut fallback_id: Option<Vec<u16>> = None;
    for i in 0..cnt {
        let mut dev: *mut c_void = std::ptr::null_mut();
        if ((*cvtbl).item)(col, i, &mut dev) == 0 && !dev.is_null() {
            let nm = get_device_name(dev);
            let low = nm.to_lowercase();
            let is_virt = low.contains("cable") || low.contains("hi-fi") || low.contains("vb-audio");
            if !is_virt {
                if let Some(id) = get_device_id(dev) {
                    if let Some(t) = target_name {
                        if nm == t || low.contains(&t.to_lowercase()) {
                            set_default_id(&id);
                            com_release(dev);
                            com_release(col);
                            return;
                        }
                    }
                    if fallback_id.is_none() {
                        fallback_id = Some(id);
                    }
                }
            }
            com_release(dev);
        }
    }
    if let Some(id) = fallback_id {
        set_default_id(&id);
    }
    com_release(col);
}

pub fn restore_if_stuck_on_virtual(fallback_mic: Option<&str>, fallback_out: Option<&str>) {
    unsafe {
        let _ = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let mut enum_ptr: *mut c_void = std::ptr::null_mut();
        if CoCreateInstance(
            &MMDeviceEnumerator,
            std::ptr::null_mut(),
            CLSCTX_ALL,
            &IID_IMM_DEVICE_ENUMERATOR,
            &mut enum_ptr,
        ) != 0
            || enum_ptr.is_null()
        {
            return;
        }
        let evtbl = *(enum_ptr as *const *const IMMDeviceEnumeratorVtbl);

        let mut def_r: *mut c_void = std::ptr::null_mut();
        if ((*evtbl).get_default_audio_endpoint)(enum_ptr, eRender, eConsole, &mut def_r) == 0 && !def_r.is_null() {
            let nm = get_device_name(def_r).to_lowercase();
            com_release(def_r);
            if nm.contains("cable") || nm.contains("hi-fi") || nm.contains("vb-audio") {
                find_and_set_by_name(evtbl, enum_ptr, eRender, fallback_out);
            }
        }
        let mut def_c: *mut c_void = std::ptr::null_mut();
        if ((*evtbl).get_default_audio_endpoint)(enum_ptr, eCapture, eConsole, &mut def_c) == 0 && !def_c.is_null() {
            let nm = get_device_name(def_c).to_lowercase();
            com_release(def_c);
            if nm.contains("cable") || nm.contains("hi-fi") || nm.contains("vb-audio") {
                find_and_set_by_name(evtbl, enum_ptr, eCapture, fallback_mic);
            }
        }
        com_release(enum_ptr);
    }
}

pub fn restore_defaults(saved: SavedDefaults, fallback_mic: Option<&str>, fallback_out: Option<&str>) {
    unsafe {
        let _ = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let mut enum_ptr: *mut c_void = std::ptr::null_mut();
        let has_enum = CoCreateInstance(
            &MMDeviceEnumerator,
            std::ptr::null_mut(),
            CLSCTX_ALL,
            &IID_IMM_DEVICE_ENUMERATOR,
            &mut enum_ptr,
        ) == 0
            && !enum_ptr.is_null();

        if let Some(id) = saved.orig_render_id {
            set_default_id(&id);
        } else if has_enum {
            let evtbl = *(enum_ptr as *const *const IMMDeviceEnumeratorVtbl);
            find_and_set_by_name(evtbl, enum_ptr, eRender, fallback_out);
        }

        if let Some(id) = saved.orig_capture_id {
            set_default_id(&id);
        } else if has_enum {
            let evtbl = *(enum_ptr as *const *const IMMDeviceEnumeratorVtbl);
            find_and_set_by_name(evtbl, enum_ptr, eCapture, fallback_mic);
        }

        if has_enum {
            com_release(enum_ptr);
        }
    }
}
}

#[cfg(target_os = "windows")]
pub use win_impl::*;

#[cfg(not(target_os = "windows"))]
#[derive(Default, Clone, Debug)]
pub struct SavedDefaults {
    pub orig_render_id: Option<String>,
    pub orig_capture_id: Option<String>,
}

#[cfg(not(target_os = "windows"))]
pub fn ensure_physical_defaults(_fallback_mic: Option<&str>, _fallback_out: Option<&str>) {}

#[cfg(not(target_os = "windows"))]
pub fn switch_to_virtual_defaults() -> SavedDefaults {
    #[cfg(target_os = "linux")]
    {
        let out = std::process::Command::new("pactl").args(["get-default-sink"]).output().ok();
        let inp = std::process::Command::new("pactl").args(["get-default-source"]).output().ok();
        let orig_render_id = out.and_then(|o| String::from_utf8(o.stdout).ok()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let orig_capture_id = inp.and_then(|o| String::from_utf8(o.stdout).ok()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let _ = std::process::Command::new("pactl").args(["set-default-source", "voiceglass_mic_cable.monitor"]).status();
        let _ = std::process::Command::new("pactl").args(["set-default-sink", "voiceglass_sys_cable"]).status();
        return SavedDefaults { orig_render_id, orig_capture_id };
    }
    #[cfg(not(target_os = "linux"))]
    SavedDefaults::default()
}

#[cfg(not(target_os = "windows"))]
pub fn restore_defaults(_saved: SavedDefaults, _fallback_mic: Option<&str>, _fallback_out: Option<&str>) {
    #[cfg(target_os = "linux")]
    {
        if let Some(sink) = _saved.orig_render_id {
            let _ = std::process::Command::new("pactl").args(["set-default-sink", &sink]).status();
        }
        if let Some(src) = _saved.orig_capture_id {
            let _ = std::process::Command::new("pactl").args(["set-default-source", &src]).status();
        }
    }
}
