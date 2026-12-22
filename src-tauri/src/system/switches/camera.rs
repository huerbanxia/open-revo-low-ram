use windows::core::w;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
    KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_SZ,
    HKEY, REG_OPTION_NON_VOLATILE,
};
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use parking_lot::Mutex;

const CAMERA_PNP_CACHE_TTL: Duration = Duration::from_secs(3);
static CAMERA_PNP_CACHE: LazyLock<Mutex<Option<(Option<bool>, Instant)>>> =
    LazyLock::new(|| Mutex::new(None));

/// Read Windows Camera Group Policy (HKLM\SOFTWARE\Policies\Microsoft\Camera\AllowCamera)
pub fn read_camera_policy_registry() -> Option<bool> {
    unsafe {
        let mut hkey = HKEY::default();
        let sub_key = w!(r"SOFTWARE\Policies\Microsoft\Camera");
        let value_name = w!("AllowCamera");
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, sub_key, 0, KEY_READ, &mut hkey).is_ok() {
            let mut data_type = REG_DWORD;
            let mut data = 0u32;
            let mut data_size = std::mem::size_of::<u32>() as u32;
            let status = RegQueryValueExW(
                hkey,
                value_name,
                None,
                Some(&mut data_type),
                Some(&mut data as *mut u32 as *mut u8),
                Some(&mut data_size),
            );
            let _ = RegCloseKey(hkey);
            if status.is_ok() {
                return Some(data != 0);
            }
        }
    }
    None
}

/// Write Windows Camera Group Policy (HKLM\SOFTWARE\Policies\Microsoft\Camera\AllowCamera)
pub fn write_camera_policy_registry(enable: bool) {
    unsafe {
        let mut hkey = HKEY::default();
        let sub_key = w!(r"SOFTWARE\Policies\Microsoft\Camera");
        let value_name = w!("AllowCamera");
        if RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            sub_key,
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        ).is_ok() {
            let val = if enable { 1u32 } else { 0u32 };
            let _ = RegSetValueExW(
                hkey,
                value_name,
                0,
                REG_DWORD,
                Some(std::slice::from_raw_parts(&val as *const u32 as *const u8, 4)),
            );
            let _ = RegCloseKey(hkey);
        }
    }
}

/// Check camera hardware device status in-process via SetupAPI (no child process / disk IO).
/// Replaces the old per-poll `pnputil.exe` spawn: returns Some(true) if any present Camera-class
/// devnode is started (DN_STARTED), Some(false) if present but none started, None if no device.
pub fn get_camera_pnp_status() -> Option<bool> {
    if let Some((cached, checked_at)) = *CAMERA_PNP_CACHE.lock() {
        if checked_at.elapsed() < CAMERA_PNP_CACHE_TTL {
            return cached;
        }
    }

    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_DevNode_Status, CM_DEVNODE_STATUS_FLAGS, CM_PROB, DIGCF_PRESENT, DN_STARTED,
        GUID_DEVCLASS_CAMERA, SP_DEVINFO_DATA, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
        SetupDiGetClassDevsW,
    };
    let result = unsafe {
        match SetupDiGetClassDevsW(
            Some(&GUID_DEVCLASS_CAMERA),
            windows::core::PCWSTR::null(),
            None,
            DIGCF_PRESENT,
        ) {
            Ok(devs) => {
                let mut found_any = false;
                let mut started_any = false;
                let mut index = 0u32;
                loop {
                    let mut info = SP_DEVINFO_DATA::default();
                    info.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
                    if SetupDiEnumDeviceInfo(devs, index, &mut info).is_err() {
                        break;
                    }
                    found_any = true;
                    let mut status = CM_DEVNODE_STATUS_FLAGS(0);
                    let mut problem = CM_PROB(0);
                    if CM_Get_DevNode_Status(&mut status, &mut problem, info.DevInst, 0).0 == 0
                        && (status.0 & DN_STARTED.0) != 0
                    {
                        started_any = true;
                    }
                    index += 1;
                }
                let _ = SetupDiDestroyDeviceInfoList(devs);
                if found_any {
                    Some(started_any)
                } else {
                    None
                }
            }
            Err(_) => None,
        }
    };
    *CAMERA_PNP_CACHE.lock() = Some((result, Instant::now()));
    result
}

/// Read Windows Camera Privacy access state (HKCU / HKLM ConsentStore\webcam)
pub fn read_camera_consent_registry() -> Option<bool> {
    unsafe {
        let mut hkey = HKEY::default();
        let sub_key = w!(r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\webcam");
        let value_name = w!("Value");
        if RegOpenKeyExW(HKEY_CURRENT_USER, sub_key, 0, KEY_READ, &mut hkey).is_ok() {
            let mut buf = [0u16; 64];
            let mut data_type = REG_SZ;
            let mut data_size = (buf.len() * 2) as u32;
            let status = RegQueryValueExW(
                hkey,
                value_name,
                None,
                Some(&mut data_type),
                Some(buf.as_mut_ptr() as *mut u8),
                Some(&mut data_size),
            );
            let _ = RegCloseKey(hkey);
            if status.is_ok() {
                let s = String::from_utf16_lossy(&buf[..(data_size as usize / 2).saturating_sub(1)]);
                return Some(s.trim_matches('\0').eq_ignore_ascii_case("Allow"));
            }
        }
    }
    None
}

/// Write Windows Camera Privacy access state (HKCU and HKLM ConsentStore\webcam, including NonPackaged desktop apps)
pub fn write_camera_consent_registry(enable: bool) {
    let str_val: &[u16] = if enable {
        &[b'A' as u16, b'l' as u16, b'l' as u16, b'o' as u16, b'w' as u16, 0]
    } else {
        &[b'D' as u16, b'e' as u16, b'n' as u16, b'y' as u16, 0]
    };
    let val_name = w!("Value");

    let sub_keys = [
        w!(r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\webcam"),
        w!(r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\webcam\NonPackaged"),
    ];

    for sub_key in sub_keys {
        // HKCU
        unsafe {
            let mut hkey = HKEY::default();
            if RegCreateKeyExW(
                HKEY_CURRENT_USER,
                sub_key,
                0,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            ).is_ok() {
                let _ = RegSetValueExW(
                    hkey,
                    val_name,
                    0,
                    REG_SZ,
                    Some(std::slice::from_raw_parts(str_val.as_ptr() as *const u8, str_val.len() * 2)),
                );
                let _ = RegCloseKey(hkey);
            }
        }

        // HKLM
        unsafe {
            let mut hkey_lm = HKEY::default();
            if RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                sub_key,
                0,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey_lm,
                None,
            ).is_ok() {
                let _ = RegSetValueExW(
                    hkey_lm,
                    val_name,
                    0,
                    REG_SZ,
                    Some(std::slice::from_raw_parts(str_val.as_ptr() as *const u8, str_val.len() * 2)),
                );
                let _ = RegCloseKey(hkey_lm);
            }
        }
    }
}

/// Read real-time Camera hardware / system status (PnP Device Manager + Policy + ConsentStore + EC)
pub fn get_realtime_camera_state(has_ec_switches: bool, fallback: bool) -> bool {
    // 1. Check PnP Device Manager status via pnputil (~10ms)
    if let Some(started) = get_camera_pnp_status() {
        return started;
    }

    // 2. Check Windows Camera Group Policy (0 = disabled, 1 = enabled)
    if let Some(policy_allowed) = read_camera_policy_registry() {
        if !policy_allowed {
            return false;
        }
    }

    // 3. Check Windows Privacy ConsentStore
    if let Some(consent_allowed) = read_camera_consent_registry() {
        if !consent_allowed {
            return false;
        }
    }

    // 4. Hardware EC check: on supported hardware with physical LDO line
    if has_ec_switches {
        if let Some(val) = crate::driver::wmi_ec::wmi_read_ec(crate::driver::wmi_ec::ADDR_CAMERA_CUTOFF) {
            if (val & crate::driver::wmi_ec::CAMERA_CUTOFF_BITMASK) != 0 {
                return false;
            }
        }
    }

    fallback
}
