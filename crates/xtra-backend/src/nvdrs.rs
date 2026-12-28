//! Automatic NVIDIA Driver Profile (DRS) configuration via `nvapi64.dll`.
//!
//! Independent Electron apps on Windows are not listed in NVIDIA's built-in `nvdrsdb`
//! browser whitelist (`chrome.exe`, `msedgewebview2.exe`, `discord.exe`, etc.).
//! On PCs with NVIDIA G-SYNC (Windowed mode), ShadowPlay/Instant Replay, or global
//! frame-rate caps, the NVIDIA driver can hook unknown D3D11/DXGI executables like a
//! 3D game — causing severe 30-45 FPS video stutter & slow-motion playback.
//!
//! Because NVIDIA grants `BUILTIN\Users` full control on
//! `C:\ProgramData\NVIDIA Corporation\Drs`, calling the official signed `nvapi64.dll`
//! DRS API works cleanly without admin privileges (even for portable `.zip`/`.exe`
//! builds), creating an official `"XtraPlus Desktop"` profile matching NVIDIA's own
//! `chrome.exe` / `msedgewebview2.exe` settings (G-SYNC = Fixed Refresh, V-Sync = App
//! Controlled, no FXAA/Ansel/overlay hooks).

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NvDrsOutcome {
    /// Non-Windows or no NVIDIA driver (`nvapi64.dll` absent).
    NotNvidia,
    /// Disabled by user preference (auto-profile management turned off).
    Disabled,
    /// Executable is already registered with G-SYNC disabled in NVIDIA DRS.
    AlreadyPresent,
    /// Newly registered (or updated) & saved to NVIDIA DRS — caller may relaunch once
    /// so Electron's GPU process picks up the new driver profile immediately.
    Created { settings_applied: usize },
    /// Existing `"XtraPlus Desktop"` profile was removed cleanly at user request.
    Removed,
    /// Non-fatal failure (locked DB, older driver, etc.).
    Error(String),
}

impl NvDrsOutcome {
    pub fn as_tag(&self) -> &'static str {
        match self {
            NvDrsOutcome::NotNvidia => "not_nvidia",
            NvDrsOutcome::Disabled => "disabled",
            NvDrsOutcome::AlreadyPresent => "already_present",
            NvDrsOutcome::Created { .. } => "created",
            NvDrsOutcome::Removed => "removed",
            NvDrsOutcome::Error(_) => "error",
        }
    }
}

#[cfg(not(windows))]
pub fn ensure_nvidia_drs_profile(_exe_name: &str) -> NvDrsOutcome {
    NvDrsOutcome::NotNvidia
}

#[cfg(not(windows))]
pub fn remove_nvidia_drs_profile(_exe_name: &str) -> NvDrsOutcome {
    NvDrsOutcome::NotNvidia
}

#[cfg(windows)]
pub fn remove_nvidia_drs_profile(exe_name: &str) -> NvDrsOutcome {
    let trimmed = exe_name.trim();
    if trimmed.is_empty() {
        return NvDrsOutcome::AlreadyPresent;
    }
    let lower = trimmed.to_lowercase();
    if matches!(
        lower.as_str(),
        "chrome.exe" | "msedge.exe" | "msedgewebview2.exe" | "brave.exe" | "firefox.exe"
    ) {
        return NvDrsOutcome::AlreadyPresent;
    }
    unsafe { remove_nvidia_drs_profile_win() }
}

#[cfg(windows)]
pub fn ensure_nvidia_drs_profile(exe_name: &str) -> NvDrsOutcome {
    let trimmed = exe_name.trim();
    if trimmed.is_empty() {
        return NvDrsOutcome::Error("empty exe name".into());
    }
    let lower = trimmed.to_lowercase();
    // Never touch NVIDIA's own built-in browser profiles if user renamed the binary.
    if matches!(
        lower.as_str(),
        "chrome.exe" | "msedge.exe" | "msedgewebview2.exe" | "brave.exe" | "firefox.exe"
    ) {
        return NvDrsOutcome::AlreadyPresent;
    }

    unsafe { ensure_nvidia_drs_profile_win(&lower) }
}

#[cfg(windows)]
mod win_impl {
    use super::NvDrsOutcome;
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    const NVAPI_UNICODE_STRING_MAX: usize = 2048;
    const NVAPI_OK: i32 = 0;
    const NVAPI_SETTING_NOT_FOUND: i32 = -163;

    // Official NVAPI DRS QueryInterface IDs
    const ID_INITIALIZE: u32 = 0x0150_E828;
    const ID_DRS_CREATE_SESSION: u32 = 0x0694_D52E;
    const ID_DRS_DESTROY_SESSION: u32 = 0xDAD9_CFF8;
    const ID_DRS_LOAD_SETTINGS: u32 = 0x375D_BD6B;
    const ID_DRS_SAVE_SETTINGS: u32 = 0xFCBC_7E14;
    const ID_DRS_FIND_PROFILE_BY_NAME: u32 = 0x7E4A_9A0B;
    const ID_DRS_CREATE_PROFILE: u32 = 0xCC17_6068;
    const ID_DRS_DELETE_PROFILE: u32 = 0x1709_3206;
    const ID_DRS_FIND_APP_BY_NAME: u32 = 0xEEE5_66B2;
    const ID_DRS_CREATE_APP: u32 = 0x4347_A9DE;
    const ID_DRS_SET_SETTING: u32 = 0x577D_D202;
    const ID_DRS_GET_SETTING: u32 = 0x73BF_8338;

    // Official NVAPI DRS G-SYNC / VRR / FRL setting IDs verified from `NvApiDriverSettings.h`
    // (`Orbmu2k/nvidiaProfileInspector`):
    // - 0x1194F158 = VRR_MODE_ID ("GSYNC - Application Mode"): 0 = Disabled/Off (default 1 = Fullscreen Only!)
    // - 0x1094F1F7 = VRRREQUESTSTATE_ID ("GSYNC - Global Mode"): 0 = Off
    // - 0x1094F157 = VRRFEATUREINDICATOR_ID ("GSYNC - Global Feature"): 0 = Off
    // - 0x10A879CF = VRR_APP_OVERRIDE_ID ("GSYNC - Application State"): 4 = Fixed Refresh Rate
    // - 0x10A879AC = VRR_APP_OVERRIDE_REQUEST_STATE_ID ("GSYNC - Application Requested State"): 4 = Fixed Refresh Rate
    // - 0x10835002 = FRL_FPS_ID ("Frame Rate Limiter V3"): 0 = Off
    // - 0x10835016 = APPIDLE_DYNAMIC_FRL_FPS_ID ("Idle Application Max FPS Limit"): 0 = Off
    const SETTING_VRR_MODE: u32 = 0x1194_F158;
    const SETTING_VRR_APP_OVERRIDE: u32 = 0x10A8_79CF;
    const SETTING_VRR_APP_OVERRIDE_REQ: u32 = 0x10A8_79AC;
    const REQUIRED_VRR_CHECKS: &[(u32, u32)] = &[
        (SETTING_VRR_MODE, 0x0000_0000),
        (SETTING_VRR_APP_OVERRIDE, 0x0000_0004),
        (SETTING_VRR_APP_OVERRIDE_REQ, 0x0000_0004),
    ];
    const BROWSER_COMPAT_SETTINGS: &[(u32, u32)] = &[
        (0x1194_F158, 0x0000_0000), // VRR_MODE_ID (GSYNC - Application Mode) = Off (disables Fullscreen G-SYNC!)
        (0x1094_F1F7, 0x0000_0000), // VRRREQUESTSTATE_ID (GSYNC - Global Mode) = Off
        (0x1094_F157, 0x0000_0000), // VRRFEATUREINDICATOR_ID (GSYNC - Global Feature) = Off
        (0x10A8_79CF, 0x0000_0004), // VRR_APP_OVERRIDE_ID (GSYNC - Application State) = Fixed Refresh Rate
        (0x10A8_79AC, 0x0000_0004), // VRR_APP_OVERRIDE_REQUEST_STATE_ID = Fixed Refresh Rate
        (0x1083_5002, 0x0000_0000), // FRL_FPS_ID (Frame Rate Limiter V3) = Off
        (0x1083_5016, 0x0000_0000), // APPIDLE_DYNAMIC_FRL_FPS_ID (Background/Idle FPS Cap) = Off
        (0x10FD_EC23, 0x0000_0001), // Vsync - Behavior Flags = None
        (0x1034_CB89, 0x0000_0000), // NVIDIA Predefined FXAA Usage = Disallowed
        (0x1035_DB89, 0x0000_0000), // NVIDIA Predefined Ansel Usage = Disallowed
        (0x10EC_DB82, 0x0000_0001), // Antialiasing - Behavior Flags = None
        (0x1077_A11A, 0x0000_0000), // Non-game / browser hint
        (0x8030_3E0F, 0x0000_0000), // Overlay / capture exclusion hint
        (0x809D_5F60, 0x1000_0000), // Browser compositor hint
        (0xB0CC_0875, 0x0000_0000), // Non-game overlay hint
    ];

    const PROFILE_NAME: &str = "XtraPlus Desktop";

    #[repr(C)]
    pub(super) struct NvDrsProfileV1 {
        version: u32,
        profile_name: [u16; NVAPI_UNICODE_STRING_MAX],
        gpu_support: u32,
        is_predefined: u32,
        num_of_apps: u32,
        num_of_settings: u32,
    }

    #[repr(C)]
    pub(super) struct NvDrsApplicationV1 {
        version: u32,
        is_predefined: u32,
        app_name: [u16; NVAPI_UNICODE_STRING_MAX],
        user_friendly_name: [u16; NVAPI_UNICODE_STRING_MAX],
        launcher: [u16; NVAPI_UNICODE_STRING_MAX],
    }

    #[repr(C)]
    pub(super) struct NvDrsSettingV1 {
        version: u32,
        setting_name: [u16; NVAPI_UNICODE_STRING_MAX],
        setting_id: u32,
        setting_type: u32,
        setting_location: u32,
        is_current_predefined: u32,
        is_predefined_valid: u32,
        predefined_value: [u8; 4100],
        current_value: [u8; 4100],
    }

    impl NvDrsProfileV1 {
        fn zeroed() -> Self {
            Self {
                version: (1u32 << 16) | (std::mem::size_of::<Self>() as u32),
                profile_name: [0u16; NVAPI_UNICODE_STRING_MAX],
                gpu_support: 0x0000_0007, // GeForce | Quadro | NVS
                is_predefined: 0,
                num_of_apps: 0,
                num_of_settings: 0,
            }
        }
    }

    impl NvDrsApplicationV1 {
        fn zeroed() -> Self {
            Self {
                version: (1u32 << 16) | (std::mem::size_of::<Self>() as u32),
                is_predefined: 0,
                app_name: [0u16; NVAPI_UNICODE_STRING_MAX],
                user_friendly_name: [0u16; NVAPI_UNICODE_STRING_MAX],
                launcher: [0u16; NVAPI_UNICODE_STRING_MAX],
            }
        }
    }

    impl NvDrsSettingV1 {
        fn zeroed_dword(setting_id: u32, value: u32) -> Self {
            let mut s = Self {
                version: (1u32 << 16) | (std::mem::size_of::<Self>() as u32),
                setting_name: [0u16; NVAPI_UNICODE_STRING_MAX],
                setting_id,
                setting_type: 0,     // NVDRS_DWORD_TYPE
                setting_location: 0, // NVDRS_CURRENT_PROFILE_LOCATION
                is_current_predefined: 0,
                is_predefined_valid: 0,
                predefined_value: [0u8; 4100],
                current_value: [0u8; 4100],
            };
            s.current_value[0..4].copy_from_slice(&value.to_le_bytes());
            s
        }

        fn current_dword(&self) -> u32 {
            u32::from_le_bytes([
                self.current_value[0],
                self.current_value[1],
                self.current_value[2],
                self.current_value[3],
            ])
        }
    }

    fn write_utf16(dst: &mut [u16; NVAPI_UNICODE_STRING_MAX], text: &str) {
        for (i, unit) in text.encode_utf16().take(NVAPI_UNICODE_STRING_MAX - 1).enumerate() {
            dst[i] = unit;
        }
    }

    fn to_utf16_buf(text: &str) -> [u16; NVAPI_UNICODE_STRING_MAX] {
        let mut buf = [0u16; NVAPI_UNICODE_STRING_MAX];
        write_utf16(&mut buf, text);
        buf
    }

    type QueryInterfaceFn = unsafe extern "C" fn(u32) -> *const c_void;
    type InitFn = unsafe extern "C" fn() -> i32;
    type CreateSessionFn = unsafe extern "C" fn(*mut *mut c_void) -> i32;
    type DestroySessionFn = unsafe extern "C" fn(*mut c_void) -> i32;
    type LoadSettingsFn = unsafe extern "C" fn(*mut c_void) -> i32;
    type SaveSettingsFn = unsafe extern "C" fn(*mut c_void) -> i32;
    type FindProfileByNameFn =
        unsafe extern "C" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32;
    type CreateProfileFn =
        unsafe extern "C" fn(*mut c_void, *mut NvDrsProfileV1, *mut *mut c_void) -> i32;
    type FindAppByNameFn = unsafe extern "C" fn(
        *mut c_void,
        *const u16,
        *mut *mut c_void,
        *mut NvDrsApplicationV1,
    ) -> i32;
    type CreateAppFn =
        unsafe extern "C" fn(*mut c_void, *mut c_void, *mut NvDrsApplicationV1) -> i32;
    type SetSettingFn =
        unsafe extern "C" fn(*mut c_void, *mut c_void, *mut NvDrsSettingV1) -> i32;
    type GetSettingFn =
        unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut NvDrsSettingV1) -> i32;

    macro_rules! load_nvfn {
        ($qi:expr, $id:expr, $ty:ty) => {{
            let p = $qi($id);
            if p.is_null() {
                return NvDrsOutcome::Error(format!("missing nvapi fn 0x{:08X}", $id));
            }
            std::mem::transmute::<*const c_void, $ty>(p)
        }};
    }

    pub(super) unsafe fn ensure_nvidia_drs_profile_win(exe_lower: &str) -> NvDrsOutcome {
        let dll_name: Vec<u16> = "nvapi64.dll\0".encode_utf16().collect();
        let hmod = LoadLibraryW(dll_name.as_ptr());
        if hmod.is_null() {
            return NvDrsOutcome::NotNvidia;
        }

        let res = run_with_module(hmod, exe_lower);
        FreeLibrary(hmod);
        res
    }

    unsafe fn run_with_module(hmod: *mut c_void, exe_lower: &str) -> NvDrsOutcome {
        let qi_raw = GetProcAddress(hmod, b"nvapi_QueryInterface\0".as_ptr());
        let Some(qi_ptr) = qi_raw else {
            return NvDrsOutcome::Error("nvapi_QueryInterface not found".into());
        };
        let qi: QueryInterfaceFn = std::mem::transmute(qi_ptr);

        let nv_init = load_nvfn!(qi, ID_INITIALIZE, InitFn);
        let create_session = load_nvfn!(qi, ID_DRS_CREATE_SESSION, CreateSessionFn);
        let destroy_session = load_nvfn!(qi, ID_DRS_DESTROY_SESSION, DestroySessionFn);
        let load_settings = load_nvfn!(qi, ID_DRS_LOAD_SETTINGS, LoadSettingsFn);
        let save_settings = load_nvfn!(qi, ID_DRS_SAVE_SETTINGS, SaveSettingsFn);
        let find_profile = load_nvfn!(qi, ID_DRS_FIND_PROFILE_BY_NAME, FindProfileByNameFn);
        let create_profile = load_nvfn!(qi, ID_DRS_CREATE_PROFILE, CreateProfileFn);
        let find_app = load_nvfn!(qi, ID_DRS_FIND_APP_BY_NAME, FindAppByNameFn);
        let create_app = load_nvfn!(qi, ID_DRS_CREATE_APP, CreateAppFn);
        let set_setting = load_nvfn!(qi, ID_DRS_SET_SETTING, SetSettingFn);
        let get_setting = load_nvfn!(qi, ID_DRS_GET_SETTING, GetSettingFn);

        let st_init = nv_init();
        if st_init != NVAPI_OK {
            return NvDrsOutcome::NotNvidia;
        }

        let mut session: *mut c_void = std::ptr::null_mut();
        let st_sess = create_session(&mut session);
        if st_sess != NVAPI_OK || session.is_null() {
            return NvDrsOutcome::Error(format!("CreateSession={st_sess}"));
        }

        let outcome = (|| -> NvDrsOutcome {
            let st_load = load_settings(session);
            if st_load != NVAPI_OK {
                return NvDrsOutcome::Error(format!("LoadSettings={st_load}"));
            }

            let app_w = to_utf16_buf(exe_lower);
            let mut existing_profile: *mut c_void = std::ptr::null_mut();
            let mut app_info = Box::new(NvDrsApplicationV1::zeroed());

            let found_app = find_app(session, app_w.as_ptr(), &mut existing_profile, &mut *app_info);

            let profile_handle = if found_app == NVAPI_OK && !existing_profile.is_null() {
                // App already belongs to a profile — verify ALL critical Fullscreen G-SYNC Off +
                // Fixed Refresh settings are present so older installs auto-upgrade seamlessly!
                let mut all_vrr_ok = true;
                for &(sid, expected) in REQUIRED_VRR_CHECKS {
                    let mut cur_set = Box::new(NvDrsSettingV1::zeroed_dword(sid, 0));
                    let st_get = get_setting(session, existing_profile, sid, &mut *cur_set);
                    if st_get != NVAPI_OK || cur_set.current_dword() != expected {
                        all_vrr_ok = false;
                        break;
                    }
                }
                if all_vrr_ok {
                    return NvDrsOutcome::AlreadyPresent;
                }
                existing_profile
            } else {
                // Find or create the "XtraPlus Desktop" profile
                let prof_w = to_utf16_buf(PROFILE_NAME);
                let mut h_prof: *mut c_void = std::ptr::null_mut();
                let st_fp = find_profile(session, prof_w.as_ptr(), &mut h_prof);
                if st_fp != NVAPI_OK || h_prof.is_null() {
                    let mut p_info = Box::new(NvDrsProfileV1::zeroed());
                    write_utf16(&mut p_info.profile_name, PROFILE_NAME);
                    let st_cp = create_profile(session, &mut *p_info, &mut h_prof);
                    if st_cp != NVAPI_OK || h_prof.is_null() {
                        return NvDrsOutcome::Error(format!("CreateProfile={st_cp}"));
                    }
                }

                // Register the executable in the profile
                let mut new_app = Box::new(NvDrsApplicationV1::zeroed());
                write_utf16(&mut new_app.app_name, exe_lower);
                write_utf16(&mut new_app.user_friendly_name, PROFILE_NAME);
                let st_ca = create_app(session, h_prof, &mut *new_app);
                if st_ca != NVAPI_OK {
                    return NvDrsOutcome::Error(format!("CreateApplication={st_ca}"));
                }
                h_prof
            };

            let mut applied = 0usize;
            for &(sid, val) in BROWSER_COMPAT_SETTINGS {
                let mut cur = Box::new(NvDrsSettingV1::zeroed_dword(sid, 0));
                let st_get = get_setting(session, profile_handle, sid, &mut *cur);
                if st_get == NVAPI_OK && cur.current_dword() == val {
                    applied += 1;
                    continue;
                }
                if st_get != NVAPI_OK && st_get != NVAPI_SETTING_NOT_FOUND {
                    // Still attempt SetSetting below
                }
                let mut setting = Box::new(NvDrsSettingV1::zeroed_dword(sid, val));
                if set_setting(session, profile_handle, &mut *setting) == NVAPI_OK {
                    applied += 1;
                }
            }

            let st_save = save_settings(session);
            if st_save != NVAPI_OK {
                return NvDrsOutcome::Error(format!("SaveSettings={st_save}"));
            }
            NvDrsOutcome::Created {
                settings_applied: applied,
            }
        })();

        destroy_session(session);
        outcome
    }

    /// Removes ONLY our own `"XtraPlus Desktop"` NVIDIA DRS profile so users can manage
    /// `XtraPlus-Desktop.exe` freely in NVIDIA Control Panel / Profile Inspector without collisions.
    pub(super) unsafe fn remove_nvidia_drs_profile_win() -> NvDrsOutcome {
        let dll_name: Vec<u16> = "nvapi64.dll\0".encode_utf16().collect();
        let hmod = LoadLibraryW(dll_name.as_ptr());
        if hmod.is_null() {
            return NvDrsOutcome::NotNvidia;
        }
        let res = remove_with_module(hmod);
        FreeLibrary(hmod);
        res
    }

    unsafe fn remove_with_module(hmod: *mut c_void) -> NvDrsOutcome {
        type DeleteProfileFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;

        let qi_raw = GetProcAddress(hmod, b"nvapi_QueryInterface\0".as_ptr());
        let Some(qi_ptr) = qi_raw else {
            return NvDrsOutcome::NotNvidia;
        };
        let qi: QueryInterfaceFn = std::mem::transmute(qi_ptr);

        let nv_init = load_nvfn!(qi, ID_INITIALIZE, InitFn);
        let create_session = load_nvfn!(qi, ID_DRS_CREATE_SESSION, CreateSessionFn);
        let destroy_session = load_nvfn!(qi, ID_DRS_DESTROY_SESSION, DestroySessionFn);
        let load_settings = load_nvfn!(qi, ID_DRS_LOAD_SETTINGS, LoadSettingsFn);
        let save_settings = load_nvfn!(qi, ID_DRS_SAVE_SETTINGS, SaveSettingsFn);
        let find_profile = load_nvfn!(qi, ID_DRS_FIND_PROFILE_BY_NAME, FindProfileByNameFn);
        let delete_profile = load_nvfn!(qi, ID_DRS_DELETE_PROFILE, DeleteProfileFn);

        if nv_init() != NVAPI_OK {
            return NvDrsOutcome::NotNvidia;
        }

        let mut session: *mut c_void = std::ptr::null_mut();
        let st_sess = create_session(&mut session);
        if st_sess != NVAPI_OK || session.is_null() {
            return NvDrsOutcome::Error(format!("CreateSession={st_sess}"));
        }

        let outcome = (|| -> NvDrsOutcome {
            let st_load = load_settings(session);
            if st_load != NVAPI_OK {
                return NvDrsOutcome::Error(format!("LoadSettings={st_load}"));
            }
            let prof_w = to_utf16_buf(PROFILE_NAME);
            let mut h_prof: *mut c_void = std::ptr::null_mut();
            let st_fp = find_profile(session, prof_w.as_ptr(), &mut h_prof);
            if st_fp != NVAPI_OK || h_prof.is_null() {
                return NvDrsOutcome::AlreadyPresent;
            }
            let st_del = delete_profile(session, h_prof);
            if st_del != NVAPI_OK {
                return NvDrsOutcome::Error(format!("DeleteProfile={st_del}"));
            }
            let st_save = save_settings(session);
            if st_save != NVAPI_OK {
                return NvDrsOutcome::Error(format!("SaveSettings={st_save}"));
            }
            NvDrsOutcome::Removed
        })();

        destroy_session(session);
        outcome
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn nvdrs_struct_sizes_match_nvapi_v1() {
            assert_eq!(std::mem::size_of::<NvDrsProfileV1>(), 4116);
            assert_eq!(std::mem::size_of::<NvDrsApplicationV1>(), 12296);
            assert_eq!(std::mem::size_of::<NvDrsSettingV1>(), 12320);
        }
    }
}

#[cfg(windows)]
use win_impl::{ensure_nvidia_drs_profile_win, remove_nvidia_drs_profile_win};
