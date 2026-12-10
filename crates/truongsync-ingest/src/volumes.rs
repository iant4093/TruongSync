#[cfg(unix)]
use anyhow::Context;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectedVolume {
    pub mount_path: String,
    pub label: String,
    pub volume_uuid: String,
    pub is_removable: bool,
    pub has_dcim: bool,
    pub writable: bool,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub bus_protocol: String,
}

#[cfg(target_os = "macos")]
fn is_macos_real_volume_mount(vol_mount: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(vols_meta) = std::fs::metadata("/Volumes") else {
        return false;
    };
    let Ok(m_meta) = std::fs::metadata(vol_mount) else {
        return false;
    };
    m_meta.dev() != vols_meta.dev()
}

/// macOS mount guard for `/Volumes/<name>` paths: absolutize, lexically
/// resolve `.`/`..` FAILING CLOSED when a `..` would pop a nonexistent or
/// symlinked segment (kernel resolution differs there), then require the
/// CANONICAL target to be a real mount under /Volumes — a symlink alias to
/// a stale placeholder dir (same dev as /Volumes) is not mounted. The only
/// symlink exemption is the firmlink resolving exactly to `/`.
#[cfg(target_os = "macos")]
fn macos_volumes_guard(path: &Path) -> Result<()> {
    use std::path::Component;
    let abs: PathBuf = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut segs: Vec<String> = Vec::new();
    for comp in abs.components() {
        match comp {
            Component::RootDir => segs.push("/".into()),
            Component::CurDir => {}
            Component::ParentDir => {
                if segs.len() > 1 {
                    // Pop only a REAL directory segment: nonexistent or
                    // symlink segments resolve differently in the kernel.
                    let cur: PathBuf = segs.iter().collect();
                    match std::fs::symlink_metadata(&cur) {
                        Ok(m) if !m.file_type().is_symlink() => {
                            segs.pop();
                        }
                        _ => {
                            return Err(anyhow!(
                                "Destination volume '{}' is not mounted.",
                                path.display()
                            ));
                        }
                    }
                }
            }
            Component::Normal(s) => segs.push(s.to_string_lossy().into_owned()),
            Component::Prefix(_) => {}
        }
    }
    if segs.first().map(String::as_str) == Some("/")
        && segs
            .get(1)
            .is_some_and(|s| s.eq_ignore_ascii_case("Volumes"))
    {
        if let Some(first) = segs.get(2) {
            let vol_mount = Path::new("/Volumes").join(first);
            return match std::fs::canonicalize(&vol_mount) {
                Ok(c) if c == Path::new("/") => Ok(()),
                Ok(c) if is_macos_real_volume_mount(&c) => Ok(()),
                _ => Err(anyhow!(
                    "Destination volume '{}' is not mounted.",
                    vol_mount.display()
                )),
            };
        }
    }
    Ok(())
}

/// Returns free bytes available on the filesystem containing `path`.
/// Refuses to silently fall back to Macintosh HD or `C:` when a target volume/drive/UNC share
/// is not mounted.
pub fn disk_free_bytes(path: &Path) -> Result<u64> {
    #[cfg(target_os = "macos")]
    macos_volumes_guard(path)?;

    let probe = existing_ancestor(path)?;
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let cstr =
            CString::new(probe.as_os_str().as_bytes()).context("invalid path bytes for statvfs")?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(cstr.as_ptr(), &mut stat) };
        if rc != 0 {
            return Err(anyhow!(
                "statvfs failed for {}: {}",
                probe.display(),
                std::io::Error::last_os_error()
            ));
        }
        #[allow(clippy::unnecessary_cast)]
        let block_size = if stat.f_frsize > 0 {
            stat.f_frsize as u64
        } else {
            stat.f_bsize as u64
        };
        #[allow(clippy::unnecessary_cast)]
        Ok((stat.f_bavail as u64).saturating_mul(block_size))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let mut s = probe.to_string_lossy().to_string();
        if !s.ends_with('\\') && !s.ends_with('/') {
            s.push('\\');
        }
        let wide: Vec<u16> = std::ffi::OsStr::new(&s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free_avail: u64 = 0;
        let mut total: u64 = 0;
        let mut total_free: u64 = 0;
        unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(wide.as_ptr()),
                Some(&mut free_avail),
                Some(&mut total),
                Some(&mut total_free),
            )
            .map_err(|e| anyhow!("GetDiskFreeSpaceExW failed for {}: {e}", probe.display()))?;
        }
        Ok(free_avail)
    }
}

/// Checks OS filesystem read-only mount status (`ST_RDONLY` on Unix / `FILE_READ_ONLY_VOLUME` on Windows).
pub fn is_filesystem_readonly(path: &Path) -> Option<bool> {
    // Unmounted /Volumes targets answer None (unknown), never the boot
    // volume's flags via ancestor fallback.
    #[cfg(target_os = "macos")]
    if macos_volumes_guard(path).is_err() {
        return None;
    }
    let probe = existing_ancestor(path).ok()?;
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let cstr = CString::new(probe.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(cstr.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        #[allow(clippy::unnecessary_cast)]
        Some((stat.f_flag as u64 & libc::ST_RDONLY as u64) != 0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
        let probe_w: Vec<u16> = probe
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut vol_buf = vec![0u16; 512];
        unsafe {
            GetVolumePathNameW(PCWSTR(probe_w.as_ptr()), &mut vol_buf).ok()?;
        }
        let mut flags: u32 = 0;
        unsafe {
            GetVolumeInformationW(
                PCWSTR(vol_buf.as_ptr()),
                None,
                None,
                None,
                Some(&mut flags),
                None,
            )
            .ok()?;
        }
        const FILE_READ_ONLY_VOLUME: u32 = 0x00080000;
        Some((flags & FILE_READ_ONLY_VOLUME) != 0)
    }
}

fn existing_ancestor(path: &Path) -> Result<PathBuf> {
    let has_root_or_prefix = path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::Prefix(_)));
    let mut cur = path.to_path_buf();
    while !cur.exists() {
        // Dangling symlink/junction: ascending past it would silently probe
        // an unrelated ancestor (boot volume) instead of erroring unmounted.
        if std::fs::symlink_metadata(&cur)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(anyhow!(
                "Drive, volume, or share for '{}' is not mounted or available.",
                path.display()
            ));
        }
        match cur.parent() {
            Some(p) if p != cur && !p.as_os_str().is_empty() => cur = p.to_path_buf(),
            _ => {
                if has_root_or_prefix {
                    return Err(anyhow!(
                        "Drive, volume, or share for '{}' is not mounted or available.",
                        path.display()
                    ));
                }
                return Ok(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            }
        }
    }
    Ok(cur)
}

/// Checks if a directory contains a camera media folder (`DCIM`, Sony `PRIVATE/M4ROOT`,
/// Panasonic `PRIVATE/AVCHD`, or Canon Cinema `CONTENTS`, case-insensitive).
pub fn has_dcim_dir(mount: &Path) -> bool {
    if mount.join("DCIM").is_dir() || mount.join("dcim").is_dir() {
        return true;
    }
    if let Ok(rd) = std::fs::read_dir(mount) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !entry.path().is_dir() {
                continue;
            }
            if name.eq_ignore_ascii_case("DCIM") || name.eq_ignore_ascii_case("CONTENTS") {
                return true;
            }
            if name.eq_ignore_ascii_case("PRIVATE") {
                if let Ok(sub_rd) = std::fs::read_dir(entry.path()) {
                    for sub in sub_rd.flatten() {
                        if sub.path().is_dir() {
                            let sn = sub.file_name().to_string_lossy().to_string();
                            if sn.eq_ignore_ascii_case("M4ROOT") || sn.eq_ignore_ascii_case("AVCHD")
                            {
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

/// Enumerates mounted removable and external volumes across macOS and Windows.
pub fn list_mounted_volumes() -> Vec<DetectedVolume> {
    #[cfg(target_os = "macos")]
    {
        list_macos_volumes()
    }
    #[cfg(target_os = "windows")]
    {
        list_windows_volumes()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Vec::new()
    }
}

#[cfg(target_os = "macos")]
fn list_macos_volumes() -> Vec<DetectedVolume> {
    use rayon::prelude::*;

    let Ok(rd) = std::fs::read_dir("/Volumes") else {
        return Vec::new();
    };
    let candidates: Vec<(PathBuf, String)> = rd
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            // Skip root volume symlink (`/Volumes/Macintosh HD` -> `/`)
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                if meta.file_type().is_symlink() {
                    return None;
                }
            }
            // Skip stale empty folders on Macintosh HD inside `/Volumes` (not actual mount points)
            if !is_macos_real_volume_mount(&path) {
                return None;
            }
            let label = entry.file_name().to_string_lossy().to_string();
            if label.starts_with('.') {
                return None;
            }
            Some((path, label))
        })
        .collect();

    // Probe `diskutil info -plist` across mounted volumes in parallel (3-5x faster with multiple drives)
    let mut out: Vec<DetectedVolume> = candidates
        .into_par_iter()
        .filter_map(|(path, fallback_label)| {
            let output = std::process::Command::new("/usr/sbin/diskutil")
                .args(["info", "-plist"])
                .arg(&path)
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let plist::Value::Dictionary(dict) = plist::from_bytes(&output.stdout).ok()? else {
                return None;
            };

            let bus_protocol = dict
                .get("BusProtocol")
                .and_then(|v| v.as_string())
                .unwrap_or("")
                .to_string();
            let is_disk_image = bus_protocol.eq_ignore_ascii_case("Disk Image");
            if is_disk_image {
                return None;
            }

            let ejectable = dict
                .get("Ejectable")
                .and_then(|v| v.as_boolean())
                .unwrap_or(false);
            let removable = dict
                .get("RemovableMediaOrExternalDevice")
                .or_else(|| dict.get("RemovableMedia"))
                .and_then(|v| v.as_boolean())
                .unwrap_or(false);
            let internal = dict
                .get("Internal")
                .and_then(|v| v.as_boolean())
                .unwrap_or(true);
            let is_internal_non_removable = internal && !removable && !ejectable;
            let has_dcim = has_dcim_dir(&path);
            if is_internal_non_removable && !has_dcim {
                return None;
            }

            let label = dict
                .get("VolumeName")
                .and_then(|v| v.as_string())
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .unwrap_or(fallback_label);

            let mut volume_uuid = dict
                .get("VolumeUUID")
                .and_then(|v| v.as_string())
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    dict.get("DiskUUID")
                        .and_then(|v| v.as_string())
                        .filter(|s| !s.trim().is_empty())
                })
                .map(str::to_string)
                .unwrap_or_default();
            if volume_uuid.is_empty() {
                volume_uuid = format!("label:{label}");
            }

            let writable = dict
                .get("WritableVolume")
                .and_then(|v| v.as_boolean())
                .unwrap_or_else(|| !is_filesystem_readonly(&path).unwrap_or(false));
            let total_bytes = dict
                .get("TotalSize")
                .and_then(|v| v.as_unsigned_integer())
                .unwrap_or(0);
            let free_bytes = dict
                .get("VolumeFreeSpace")
                .or_else(|| dict.get("APFSContainerFree"))
                .and_then(|v| v.as_unsigned_integer())
                .unwrap_or_else(|| disk_free_bytes(&path).unwrap_or(0));

            Some(DetectedVolume {
                mount_path: path.to_string_lossy().to_string(),
                label,
                volume_uuid,
                is_removable: ejectable || removable || !internal,
                has_dcim,
                writable,
                total_bytes,
                free_bytes,
                bus_protocol,
            })
        })
        .collect();

    out.sort_by(|a, b| b.has_dcim.cmp(&a.has_dcim).then(a.label.cmp(&b.label)));
    out
}

#[cfg(target_os = "windows")]
fn is_windows_volume_pnp_removable(handle: windows::Win32::Foundation::HANDLE) -> bool {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::core::PCWSTR;
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_DevNode_Registry_PropertyW, CM_Get_Parent, SetupDiDestroyDeviceInfoList,
        SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
        CM_DEVCAP_REMOVABLE, CM_DRP_CAPABILITIES, CM_DRP_SERVICE, CR_SUCCESS,
        DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA,
    };
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Ioctl::{
        GUID_DEVINTERFACE_DISK, IOCTL_STORAGE_GET_DEVICE_NUMBER, STORAGE_DEVICE_NUMBER,
    };
    use windows::Win32::System::IO::DeviceIoControl;

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
    struct DevSetGuard(HDEVINFO);
    impl Drop for DevSetGuard {
        fn drop(&mut self) {
            let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
        }
    }

    let mut vol_num = STORAGE_DEVICE_NUMBER {
        DeviceType: 0,
        DeviceNumber: 0,
        PartitionNumber: 0,
    };
    let mut returned = 0u32;
    if unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_GET_DEVICE_NUMBER,
            None,
            0,
            Some((&mut vol_num as *mut STORAGE_DEVICE_NUMBER).cast()),
            std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32,
            Some(&mut returned),
            None,
        )
    }
    .is_err()
        || returned < std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32
    {
        return false;
    }

    let Ok(dev_set) = (unsafe {
        SetupDiGetClassDevsW(
            Some(&GUID_DEVINTERFACE_DISK),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    }) else {
        return false;
    };
    let _set_guard = DevSetGuard(dev_set);

    let mut matched_devinst: Option<u32> = None;
    let mut idx = 0u32;
    loop {
        let mut iface_data = SP_DEVICE_INTERFACE_DATA {
            cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        if unsafe {
            SetupDiEnumDeviceInterfaces(
                dev_set,
                None,
                &GUID_DEVINTERFACE_DISK,
                idx,
                &mut iface_data,
            )
        }
        .is_err()
        {
            break;
        }
        idx += 1;

        let mut req_size = 0u32;
        let _ = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_set,
                &iface_data,
                None,
                0,
                Some(&mut req_size),
                None,
            )
        };
        if req_size == 0 {
            continue;
        }
        let mut detail_words = vec![0u64; (req_size as usize).div_ceil(8)];
        let detail_ptr = detail_words
            .as_mut_ptr()
            .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        unsafe {
            (*detail_ptr).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        }
        let mut dev_info = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        if unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                dev_set,
                &iface_data,
                Some(detail_ptr),
                req_size,
                None,
                Some(&mut dev_info),
            )
        }
        .is_err()
        {
            continue;
        }
        let dev_path_ptr = unsafe { std::ptr::addr_of!((*detail_ptr).DevicePath).cast::<u16>() };
        let Ok(disk_handle) = (unsafe {
            CreateFileW(
                PCWSTR(dev_path_ptr),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        }) else {
            continue;
        };
        let _disk_guard = HandleGuard(disk_handle);
        let mut disk_sdn = STORAGE_DEVICE_NUMBER {
            DeviceType: 0,
            DeviceNumber: 0,
            PartitionNumber: 0,
        };
        let mut ret = 0u32;
        if unsafe {
            DeviceIoControl(
                disk_handle,
                IOCTL_STORAGE_GET_DEVICE_NUMBER,
                None,
                0,
                Some((&mut disk_sdn as *mut STORAGE_DEVICE_NUMBER).cast()),
                std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32,
                Some(&mut ret),
                None,
            )
        }
        .is_ok()
            && ret >= std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32
            && disk_sdn.DeviceType == vol_num.DeviceType
            && disk_sdn.DeviceNumber == vol_num.DeviceNumber
        {
            matched_devinst = Some(dev_info.DevInst);
            break;
        }
    }

    let Some(mut cur) = matched_devinst else {
        return false;
    };
    // Check capabilities at EVERY node (including bridges) before any
    // service-name break, and walk deep enough for Thunderbolt/USB4
    // enclosures (disk -> bridge -> PCI -> USB4 router -> ...). The old
    // service-first break at "pci" plus a 4-node cap missed those.
    for _ in 0..10 {
        let mut caps: u32 = 0;
        let mut cap_len = std::mem::size_of::<u32>() as u32;
        if unsafe {
            CM_Get_DevNode_Registry_PropertyW(
                cur,
                CM_DRP_CAPABILITIES,
                None,
                Some((&mut caps as *mut u32).cast()),
                &mut cap_len,
                0,
            )
        } == CR_SUCCESS
            && (caps & CM_DEVCAP_REMOVABLE.0) != 0
        {
            return true;
        }
        let mut svc_buf = [0u16; 128];
        let mut svc_len = std::mem::size_of_val(&svc_buf) as u32;
        if unsafe {
            CM_Get_DevNode_Registry_PropertyW(
                cur,
                CM_DRP_SERVICE,
                None,
                Some(svc_buf.as_mut_ptr().cast()),
                &mut svc_len,
                0,
            )
        } == CR_SUCCESS
        {
            let end = svc_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(svc_buf.len());
            let svc = OsString::from_wide(&svc_buf[..end])
                .to_string_lossy()
                .to_ascii_lowercase();
            if matches!(svc.as_str(), "acpi" | "root" | "swenum") {
                break;
            }
        }
        let mut parent = 0u32;
        if unsafe { CM_Get_Parent(&mut parent, cur, 0) } != CR_SUCCESS || parent == 0 {
            break;
        }
        cur = parent;
    }
    false
}

/// Queries the Windows storage bus type for `drive_colon` (e.g. `"G:"`) so internal SATA/NVMe
/// drives are excluded while USB SSDs, SD/MMC cards, and Thunderbolt/USB4 enclosures are shown
/// with accurate bus labels.
#[cfg(target_os = "windows")]
fn inspect_windows_drive_bus(drive_colon: &str, dtype: u32) -> (bool, &'static str) {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        BusType1394, BusTypeMmc, BusTypeNvme, BusTypeSata, BusTypeSd, BusTypeUsb, CreateFileW,
        FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Ioctl::{
        PropertyStandardQuery, StorageDeviceProperty, IOCTL_STORAGE_QUERY_PROPERTY,
        STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY,
    };
    use windows::Win32::System::IO::DeviceIoControl;

    const DRIVE_REMOVABLE: u32 = 2;

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    let dev_path = format!(r"\\.\{drive_colon}");
    let wide: Vec<u16> = std::ffi::OsStr::new(&dev_path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let Ok(handle) = (unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }) else {
        return if dtype == DRIVE_REMOVABLE {
            (true, "Removable")
        } else {
            (false, "Internal")
        };
    };
    let _guard = HandleGuard(handle);

    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut desc_buf = [0u64; 64];
    let mut desc_bytes = 0u32;
    let mut ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some((&query as *const STORAGE_PROPERTY_QUERY).cast()),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            Some(desc_buf.as_mut_ptr().cast()),
            std::mem::size_of_val(&desc_buf) as u32,
            Some(&mut desc_bytes),
            None,
        )
    }
    .is_ok()
        && (desc_bytes as usize) >= std::mem::size_of::<STORAGE_DEVICE_DESCRIPTOR>();

    // Variable-length descriptor strings can exceed the fixed 512-byte buf.
    // On ERROR_INSUFFICIENT_BUFFER, lpBytesReturned is only the bytes
    // COPIED (≤512) — the REQUIRED size lives in the descriptor header's
    // Size field (first u32). Read that and retry once (capped).
    let header_required = (desc_buf[0] & 0xFFFF_FFFF) as u32;
    let required_total = desc_bytes.max(header_required);
    let mut desc_storage: Vec<u64> = Vec::new();
    if required_total > std::mem::size_of_val(&desc_buf) as u32 && required_total <= 64 * 1024 {
        desc_storage = vec![0u64; (required_total as usize).div_ceil(8)];
        let mut retry_bytes = 0u32;
        ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                Some((&query as *const STORAGE_PROPERTY_QUERY).cast()),
                std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
                Some(desc_storage.as_mut_ptr().cast()),
                required_total,
                Some(&mut retry_bytes),
                None,
            )
        }
        .is_ok()
            && (retry_bytes as usize) >= std::mem::size_of::<STORAGE_DEVICE_DESCRIPTOR>();
    }

    if !ok {
        return if dtype == DRIVE_REMOVABLE {
            (true, "Removable")
        } else {
            (false, "Internal")
        };
    }

    let desc_ptr = if desc_storage.is_empty() {
        desc_buf.as_ptr().cast::<STORAGE_DEVICE_DESCRIPTOR>()
    } else {
        desc_storage.as_ptr().cast::<STORAGE_DEVICE_DESCRIPTOR>()
    };
    let removable_media = unsafe {
        std::ptr::addr_of!((*desc_ptr).RemovableMedia)
            .cast::<u8>()
            .read_unaligned()
            != 0
    };
    let bus_type = unsafe { std::ptr::addr_of!((*desc_ptr).BusType).read_unaligned() };

    if bus_type == BusTypeUsb {
        (true, "USB")
    } else if bus_type == BusTypeSd {
        (true, "SD")
    } else if bus_type == BusTypeMmc {
        // Built-in eMMC also reports BusTypeMmc (fixed media): require
        // positive removability evidence before calling it removable.
        if dtype == DRIVE_REMOVABLE || removable_media || is_windows_volume_pnp_removable(handle) {
            (true, "MMC")
        } else {
            (false, "Internal")
        }
    } else if bus_type == BusType1394 {
        (true, "FireWire")
    } else if bus_type == BusTypeNvme {
        if dtype == DRIVE_REMOVABLE || removable_media || is_windows_volume_pnp_removable(handle) {
            (true, "Thunderbolt / USB4")
        } else {
            (false, "NVMe")
        }
    } else if bus_type == BusTypeSata {
        // eSATA behind a SATA/RAID bridge reports fixed media: PnP
        // removability capability is the discriminator.
        if dtype == DRIVE_REMOVABLE || removable_media || is_windows_volume_pnp_removable(handle) {
            (true, "eSATA")
        } else {
            (false, "SATA")
        }
    } else if dtype == DRIVE_REMOVABLE || removable_media || is_windows_volume_pnp_removable(handle)
    {
        (true, "Removable")
    } else {
        (false, "Internal")
    }
}

#[cfg(target_os = "windows")]
fn list_windows_volumes() -> Vec<DetectedVolume> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDriveStringsW, GetVolumeInformationW,
        GetVolumeNameForVolumeMountPointW,
    };
    use windows::Win32::System::Diagnostics::Debug::{
        SetThreadErrorMode, SEM_FAILCRITICALERRORS, THREAD_ERROR_MODE,
    };

    struct ErrorModeGuard(THREAD_ERROR_MODE);
    impl Drop for ErrorModeGuard {
        fn drop(&mut self) {
            let mut prev = THREAD_ERROR_MODE(0);
            let _ = unsafe { SetThreadErrorMode(self.0, Some(&mut prev)) };
        }
    }
    let mut old_mode = THREAD_ERROR_MODE(0);
    let _guard = unsafe {
        if SetThreadErrorMode(SEM_FAILCRITICALERRORS, Some(&mut old_mode)).is_ok() {
            Some(ErrorModeGuard(old_mode))
        } else {
            None
        }
    };

    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    // Normalize via the strict validator ("C:", "C:\", "\\?\C:\" all map
    // to the bare root) so the system-drive skip cannot be bypassed by
    // env spelling; fall back to C: for listing purposes only.
    let sys_drive = std::env::var("SystemDrive")
        .ok()
        .and_then(|v| validate_windows_drive_root(v.trim()))
        .unwrap_or_else(|| "C:".to_string())
        + "\\";

    let mut buf = vec![0u16; 512];
    let len = unsafe { GetLogicalDriveStringsW(Some(&mut buf)) } as usize;
    if len == 0 {
        return Vec::new();
    }

    let mut out = Vec::new();
    for slice in buf[..len].split(|&c| c == 0) {
        if slice.is_empty() {
            continue;
        }
        let drive_str = OsString::from_wide(slice).to_string_lossy().to_string();
        if drive_str.eq_ignore_ascii_case(&sys_drive) {
            continue;
        }
        let mut wide_root: Vec<u16> = slice.to_vec();
        wide_root.push(0);
        let dtype = unsafe { GetDriveTypeW(PCWSTR(wide_root.as_ptr())) };
        if dtype != DRIVE_REMOVABLE && dtype != DRIVE_FIXED {
            continue;
        }
        let (is_external, bus_protocol) =
            inspect_windows_drive_bus(drive_str.trim_end_matches('\\'), dtype);
        if !is_external {
            continue;
        }

        let mut label_buf = [0u16; 256];
        let mut fs_buf = [0u16; 64];
        let mut serial: u32 = 0;
        let mut max_comp: u32 = 0;
        let mut flags: u32 = 0;
        let ok = unsafe {
            GetVolumeInformationW(
                PCWSTR(wide_root.as_ptr()),
                Some(&mut label_buf),
                Some(&mut serial),
                Some(&mut max_comp),
                Some(&mut flags),
                Some(&mut fs_buf),
            )
        }
        .is_ok();
        if !ok {
            continue;
        }
        let label_end = label_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(label_buf.len());
        let label = OsString::from_wide(&label_buf[..label_end])
            .to_string_lossy()
            .to_string();

        let mut guid_buf = [0u16; 128];
        let volume_uuid = if unsafe {
            GetVolumeNameForVolumeMountPointW(PCWSTR(wide_root.as_ptr()), &mut guid_buf)
        }
        .is_ok()
        {
            let end = guid_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(guid_buf.len());
            OsString::from_wide(&guid_buf[..end])
                .to_string_lossy()
                .trim_matches(['\\', '?'])
                .to_string()
        } else {
            format!("serial:{serial:08X}")
        };

        let mut free_avail = 0u64;
        let mut total = 0u64;
        let mut total_free = 0u64;
        let _ = unsafe {
            GetDiskFreeSpaceExW(
                PCWSTR(wide_root.as_ptr()),
                Some(&mut free_avail),
                Some(&mut total),
                Some(&mut total_free),
            )
        };

        let mount = PathBuf::from(&drive_str);
        let has_dcim = has_dcim_dir(&mount);
        const FILE_READ_ONLY_VOLUME: u32 = 0x00080000;
        out.push(DetectedVolume {
            mount_path: drive_str.clone(),
            label: if label.is_empty() {
                drive_str.trim_end_matches('\\').to_string()
            } else {
                label
            },
            volume_uuid,
            is_removable: dtype == DRIVE_REMOVABLE || is_external || has_dcim,
            has_dcim,
            writable: (flags & FILE_READ_ONLY_VOLUME) == 0,
            total_bytes: total,
            free_bytes: free_avail,
            bus_protocol: bus_protocol.into(),
        });
    }
    out.sort_by(|a, b| b.has_dcim.cmp(&a.has_dcim).then(a.label.cmp(&b.label)));
    out
}

/// Strictly matches a mounted volume by `volume_uuid` when configured.
/// Only falls back to case-insensitive `volume_label` when `volume_uuid` is empty,
/// preventing syncing to the wrong physical drive that shares a generic label like `UNTITLED`.
pub fn find_mounted_volume(volume_uuid: &str, volume_label: &str) -> Option<DetectedVolume> {
    let vols = list_mounted_volumes();
    let uuid = volume_uuid.trim();
    if !uuid.is_empty() {
        // Ambiguous identities (synthetic `label:`/`serial:` fallbacks shared
        // by duplicate/cloned volumes) must never first-match: require a
        // unique candidate, and for synthetic IDs also a label match.
        let synthetic = uuid.to_ascii_lowercase().starts_with("label:")
            || uuid.to_ascii_lowercase().starts_with("serial:");
        // Synthetic IDs are weak (shared by clones): require a label match.
        // For `label:<name>` the expected label comes from the UUID itself;
        // for `serial:<n>` it comes from the stored profile label. An absent
        // expected label never matches (no empty-label exemption).
        let expected_label: Option<String> = if uuid.len() > 6
            && uuid
                .get(..6)
                .is_some_and(|p| p.eq_ignore_ascii_case("label:"))
        {
            let expected = uuid[6..].trim().to_string();
            (!expected.is_empty()).then_some(expected)
        } else if synthetic {
            let expected = volume_label.trim().to_string();
            (!expected.is_empty()).then_some(expected)
        } else {
            None
        };
        let mut matches: Vec<DetectedVolume> = vols
            .into_iter()
            .filter(|v| {
                v.volume_uuid.eq_ignore_ascii_case(uuid)
                    && (!synthetic
                        || expected_label
                            .as_ref()
                            .is_some_and(|e| v.label.eq_ignore_ascii_case(e)))
            })
            .collect();
        return if matches.len() == 1 {
            matches.pop()
        } else {
            None
        };
    }
    let label = volume_label.trim();
    if !label.is_empty() {
        let mut matches: Vec<DetectedVolume> = vols
            .into_iter()
            .filter(|v| v.label.eq_ignore_ascii_case(label))
            .collect();
        return if matches.len() == 1 {
            matches.pop()
        } else {
            None
        };
    }
    None
}

/// Validates a Windows drive root (`X:`, `X:\`, `X:/`, or `\\?\X:\`) before passing to OS eject helpers.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn validate_windows_drive_root(raw: &str) -> Option<String> {
    let mut trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        trimmed = rest;
    }
    let trimmed = trimmed.trim_end_matches(['\\', '/']);
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(trimmed.to_ascii_uppercase())
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn validate_macos_ejectable_mount(mount_path: &Path) -> Result<PathBuf> {
    use std::path::Component;
    // Reject any lexical traversal (`..`) before canonicalizing
    for comp in mount_path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(anyhow!(
                "Refusing to eject path with traversal segments: {}",
                mount_path.display()
            ));
        }
    }
    let canon = std::fs::canonicalize(mount_path).with_context(|| {
        format!(
            "Refusing to eject non-existent mount path: {}",
            mount_path.display()
        )
    })?;
    let comps: Vec<Component<'_>> = canon.components().collect();
    if comps.len() != 3
        || !matches!(comps[0], Component::RootDir)
        || comps[1].as_os_str() != "Volumes"
        || !is_macos_real_volume_mount(&canon)
    {
        return Err(anyhow!(
            "Refusing to eject path that is not a top-level mounted volume under /Volumes: {}",
            canon.display()
        ));
    }
    // Verify via diskutil info -plist that the volume is actually removable/ejectable/external
    let info = std::process::Command::new("/usr/sbin/diskutil")
        .args(["info", "-plist"])
        .arg(&canon)
        .output()
        .context("failed to query diskutil info before eject")?;
    if !info.status.success() {
        return Err(anyhow!(
            "Could not verify volume metadata before eject: {}",
            String::from_utf8_lossy(&info.stderr).trim()
        ));
    }
    let plist::Value::Dictionary(dict) =
        plist::from_bytes(&info.stdout).context("failed to parse diskutil info plist")?
    else {
        return Err(anyhow!("Unexpected diskutil info plist format"));
    };
    let ejectable = dict
        .get("Ejectable")
        .and_then(|v| v.as_boolean())
        .unwrap_or(false);
    let removable = dict
        .get("RemovableMediaOrExternalDevice")
        .or_else(|| dict.get("RemovableMedia"))
        .and_then(|v| v.as_boolean())
        .unwrap_or(false);
    let internal = dict
        .get("Internal")
        .and_then(|v| v.as_boolean())
        .unwrap_or(true);
    if internal && !ejectable && !removable {
        return Err(anyhow!(
            "Refusing to eject internal non-removable volume: {}",
            canon.display()
        ));
    }
    Ok(canon)
}

/// Safely ejects a mounted removable volume.
pub fn eject_volume(mount_path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let validated = validate_macos_ejectable_mount(mount_path)?;
        // Note: macOS `diskutil eject` rejects `--`; validated path always begins with `/Volumes/`.
        let out = std::process::Command::new("/usr/sbin/diskutil")
            .arg("eject")
            .arg(&validated)
            .output()
            .context("failed to run diskutil eject")?;
        if !out.status.success() {
            return Err(anyhow!(
                "diskutil eject failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows::core::PCWSTR;
        use windows::Win32::Devices::DeviceAndDriverInstallation::{
            CM_Get_DevNode_Registry_PropertyW, CM_Get_Parent, CM_Request_Device_EjectW,
            PNP_VetoOutstandingOpen, PNP_VetoTypeUnknown, PNP_VetoWindowsApp,
            PNP_VetoWindowsService, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces,
            SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW, CM_DEVCAP_REMOVABLE,
            CM_DRP_CAPABILITIES, CM_DRP_SERVICE, CR_SUCCESS, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
            HDEVINFO, SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA,
        };
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::Storage::FileSystem::{
            BusType1394, BusTypeMmc, BusTypeNvme, BusTypeSd, BusTypeUsb, CreateFileW,
            GetDriveTypeW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
            OPEN_EXISTING,
        };
        use windows::Win32::System::Ioctl::{
            PropertyStandardQuery, StorageDeviceProperty, GUID_DEVINTERFACE_DISK,
            IOCTL_STORAGE_GET_DEVICE_NUMBER, IOCTL_STORAGE_QUERY_PROPERTY,
            STORAGE_DEVICE_DESCRIPTOR, STORAGE_DEVICE_NUMBER, STORAGE_PROPERTY_QUERY,
        };
        use windows::Win32::System::IO::DeviceIoControl;

        struct HandleGuard(HANDLE);
        impl Drop for HandleGuard {
            fn drop(&mut self) {
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
        struct DevSetGuard(HDEVINFO);
        impl Drop for DevSetGuard {
            fn drop(&mut self) {
                let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
            }
        }

        let drive =
            validate_windows_drive_root(&mount_path.to_string_lossy()).ok_or_else(|| {
                anyhow!(
                    "Refusing to eject invalid Windows drive path: {}",
                    mount_path.display()
                )
            })?;
        // System-drive guard, fail-closed: normalize via the strict drive
        // validator (handles "C:", "C:\", missing var) — if the system
        // drive cannot be determined, refuse rather than guess.
        let sys_drive = std::env::var("SystemDrive")
            .ok()
            .and_then(|v| validate_windows_drive_root(v.trim()));
        match sys_drive {
            Some(sys) if sys.eq_ignore_ascii_case(&drive) => {
                return Err(anyhow!("Refusing to eject Windows system drive {drive}."));
            }
            Some(_) => {}
            None => {
                return Err(anyhow!(
                    "Could not determine the Windows system drive; refusing to eject {drive}."
                ));
            }
        }

        let root_w: Vec<u16> = std::ffi::OsStr::new(&format!(r"{drive}\"))
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        const DRIVE_REMOVABLE: u32 = 2;
        const DRIVE_FIXED: u32 = 3;
        let drive_type = unsafe { GetDriveTypeW(PCWSTR(root_w.as_ptr())) };
        if drive_type != DRIVE_REMOVABLE && drive_type != DRIVE_FIXED {
            return Err(anyhow!(
                "Refusing to eject unsupported Windows volume {drive} (drive type {drive_type})."
            ));
        }

        // Open with desired_access = 0 (metadata query only): works for standard non-admin
        // users AND physically write-protected SD cards.
        let dev_path = format!(r"\\.\{drive}");
        let wide: Vec<u16> = std::ffi::OsStr::new(&dev_path)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let vol_num: STORAGE_DEVICE_NUMBER = {
            let handle = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                )
            }
            .map_err(|e| anyhow!("Could not open volume {drive} for safe eject: {e}"))?;
            let _h_guard = HandleGuard(handle);

            // Verify the underlying bus is removable or external (USB / SD / MMC / 1394, or
            // Thunderbolt/USB4 external NVMe verified later via CM_DEVCAP_REMOVABLE) while
            // reading fields via raw pointers to avoid UB if a driver writes a non-0/1 BOOLEAN.
            let mut is_external_bus = drive_type == DRIVE_REMOVABLE;
            let mut is_nvme_bus = false;
            let query = STORAGE_PROPERTY_QUERY {
                PropertyId: StorageDeviceProperty,
                QueryType: PropertyStandardQuery,
                AdditionalParameters: [0],
            };
            let mut desc_buf = [0u64; 64];
            let mut desc_bytes = 0u32;
            if unsafe {
                DeviceIoControl(
                    handle,
                    IOCTL_STORAGE_QUERY_PROPERTY,
                    Some((&query as *const STORAGE_PROPERTY_QUERY).cast()),
                    std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
                    Some(desc_buf.as_mut_ptr().cast()),
                    std::mem::size_of_val(&desc_buf) as u32,
                    Some(&mut desc_bytes),
                    None,
                )
            }
            .is_ok()
                && (desc_bytes as usize) >= std::mem::size_of::<STORAGE_DEVICE_DESCRIPTOR>()
            {
                let desc_ptr = desc_buf.as_ptr().cast::<STORAGE_DEVICE_DESCRIPTOR>();
                let removable_media = unsafe {
                    std::ptr::addr_of!((*desc_ptr).RemovableMedia)
                        .cast::<u8>()
                        .read_unaligned()
                        != 0
                };
                let bus_type = unsafe { std::ptr::addr_of!((*desc_ptr).BusType).read_unaligned() };
                if bus_type == BusTypeNvme {
                    is_nvme_bus = true;
                }
                if removable_media
                    || [BusTypeUsb, BusTypeSd, BusTypeMmc, BusType1394].contains(&bus_type)
                {
                    is_external_bus = true;
                }
            }
            if !is_external_bus && !is_nvme_bus {
                return Err(anyhow!(
                    "Refusing to eject internal fixed Windows volume {drive}."
                ));
            }

            let mut sdn = STORAGE_DEVICE_NUMBER {
                DeviceType: 0,
                DeviceNumber: 0,
                PartitionNumber: 0,
            };
            let mut returned = 0u32;
            unsafe {
                DeviceIoControl(
                    handle,
                    IOCTL_STORAGE_GET_DEVICE_NUMBER,
                    None,
                    0,
                    Some((&mut sdn as *mut STORAGE_DEVICE_NUMBER).cast()),
                    std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32,
                    Some(&mut returned),
                    None,
                )
            }
            .map_err(|e| anyhow!("Could not identify storage device for {drive}: {e}"))?;
            // Require the full struct back: a short/zero return would leave
            // sdn zeroed and could match a zeroed candidate device node,
            // ejecting the WRONG device.
            if returned < std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32 {
                return Err(anyhow!(
                    "Could not identify storage device for {drive} (short device-number response)."
                ));
            }
            sdn
        };

        // Locate the matching disk device instance via SetupAPI, then invoke PnP safe-remove
        // (`CM_Request_Device_EjectW`), which flushes/dismounts cleanly without Admin elevation.
        let dev_set = unsafe {
            SetupDiGetClassDevsW(
                Some(&GUID_DEVINTERFACE_DISK),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        }
        .map_err(|e| anyhow!("Could not enumerate Windows disk devices for eject: {e}"))?;
        let _set_guard = DevSetGuard(dev_set);

        let mut matched_devinst: Option<u32> = None;
        let mut idx = 0u32;
        loop {
            let mut iface_data = SP_DEVICE_INTERFACE_DATA {
                cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if unsafe {
                SetupDiEnumDeviceInterfaces(
                    dev_set,
                    None,
                    &GUID_DEVINTERFACE_DISK,
                    idx,
                    &mut iface_data,
                )
            }
            .is_err()
            {
                break;
            }
            idx += 1;

            let mut req_size = 0u32;
            let _ = unsafe {
                SetupDiGetDeviceInterfaceDetailW(
                    dev_set,
                    &iface_data,
                    None,
                    0,
                    Some(&mut req_size),
                    None,
                )
            };
            if req_size == 0 {
                continue;
            }
            let mut detail_words = vec![0u64; (req_size as usize).div_ceil(8)];
            let detail_ptr = detail_words
                .as_mut_ptr()
                .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
            unsafe {
                (*detail_ptr).cbSize =
                    std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            }
            let mut dev_info = SP_DEVINFO_DATA {
                cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            if unsafe {
                SetupDiGetDeviceInterfaceDetailW(
                    dev_set,
                    &iface_data,
                    Some(detail_ptr),
                    req_size,
                    None,
                    Some(&mut dev_info),
                )
            }
            .is_err()
            {
                continue;
            }
            let dev_path_ptr =
                unsafe { std::ptr::addr_of!((*detail_ptr).DevicePath).cast::<u16>() };
            let Ok(disk_handle) = (unsafe {
                CreateFileW(
                    PCWSTR(dev_path_ptr),
                    0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                )
            }) else {
                continue;
            };
            let _disk_guard = HandleGuard(disk_handle);
            let mut disk_sdn = STORAGE_DEVICE_NUMBER {
                DeviceType: 0,
                DeviceNumber: 0,
                PartitionNumber: 0,
            };
            let mut ret = 0u32;
            if unsafe {
                DeviceIoControl(
                    disk_handle,
                    IOCTL_STORAGE_GET_DEVICE_NUMBER,
                    None,
                    0,
                    Some((&mut disk_sdn as *mut STORAGE_DEVICE_NUMBER).cast()),
                    std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32,
                    Some(&mut ret),
                    None,
                )
            }
            .is_ok()
                && ret >= std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32
                && disk_sdn.DeviceType == vol_num.DeviceType
                && disk_sdn.DeviceNumber == vol_num.DeviceNumber
            {
                matched_devinst = Some(dev_info.DevInst);
                break;
            }
        }

        let dev_inst = matched_devinst
            .ok_or_else(|| anyhow!("Could not locate removable device node for {drive}."))?;

        let is_node_removable = |node: u32| -> bool {
            let mut caps: u32 = 0;
            let mut len = std::mem::size_of::<u32>() as u32;
            let cr = unsafe {
                CM_Get_DevNode_Registry_PropertyW(
                    node,
                    CM_DRP_CAPABILITIES,
                    None,
                    Some((&mut caps as *mut u32).cast()),
                    &mut len,
                    0,
                )
            };
            cr == CR_SUCCESS && (caps & CM_DEVCAP_REMOVABLE.0) != 0
        };

        let is_hub_or_bridge = |node: u32| -> bool {
            let mut svc_buf = [0u16; 128];
            let mut len = std::mem::size_of_val(&svc_buf) as u32;
            let cr = unsafe {
                CM_Get_DevNode_Registry_PropertyW(
                    node,
                    CM_DRP_SERVICE,
                    None,
                    Some(svc_buf.as_mut_ptr().cast()),
                    &mut len,
                    0,
                )
            };
            if cr != CR_SUCCESS {
                return false;
            }
            let end = svc_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(svc_buf.len());
            let svc = OsString::from_wide(&svc_buf[..end])
                .to_string_lossy()
                .to_ascii_lowercase();
            matches!(
                svc.as_str(),
                "usbhub" | "usbhub3" | "usbhub2" | "pci" | "acpi" | "usbxhci" | "usbehci"
            )
        };

        // Walk up from `dev_inst` to find the nearest PnP-removable node (`CM_DEVCAP_REMOVABLE`),
        // stopping BEFORE any USB Hub or PCIe/ACPI bridge so we never eject a USB-C dock/hub
        // and disconnect sibling SSDs or peripherals.
        let mut target_node: Option<u32> = None;
        let mut cur = dev_inst;
        for _ in 0..4 {
            if is_hub_or_bridge(cur) {
                break;
            }
            if is_node_removable(cur) {
                target_node = Some(cur);
                break;
            }
            let mut parent = 0u32;
            if unsafe { CM_Get_Parent(&mut parent, cur, 0) } != CR_SUCCESS || parent == 0 {
                break;
            }
            cur = parent;
        }

        let eject_node = match target_node {
            Some(node) => node,
            None => {
                return Err(anyhow!(
                    "Refusing to eject non-removable Windows volume {drive}."
                ));
            }
        };

        let mut veto_type = PNP_VetoTypeUnknown;
        let mut veto_buf = [0u16; 256];
        let cr = unsafe {
            CM_Request_Device_EjectW(eject_node, Some(&mut veto_type), Some(&mut veto_buf), 0)
        };
        if cr == CR_SUCCESS && veto_type == PNP_VetoTypeUnknown {
            return Ok(());
        }
        let end = veto_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(veto_buf.len());
        let veto_name = OsString::from_wide(&veto_buf[..end])
            .to_string_lossy()
            .trim()
            .to_string();
        let is_open_handle_veto = [
            PNP_VetoWindowsApp,
            PNP_VetoWindowsService,
            PNP_VetoOutstandingOpen,
        ]
        .contains(&veto_type);
        let reason = if is_open_handle_veto && !veto_name.is_empty() {
            format!("in use by {veto_name}")
        } else if !veto_name.is_empty() {
            format!("device veto {} ({veto_name})", veto_type.0)
        } else {
            format!("PnP eject returned code {} (veto {})", cr.0, veto_type.0)
        };
        Err(anyhow!("Could not safely eject {drive}: {reason}"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = mount_path;
        Err(anyhow!("Safe eject is not supported on this platform"))
    }
}

#[cfg(target_os = "macos")]
fn macos_top_level_volume_mount(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut comps = path.components();
    if matches!(comps.next(), Some(Component::RootDir))
        && matches!(
            comps.next(),
            Some(Component::Normal(seg)) if seg.to_string_lossy().eq_ignore_ascii_case("Volumes")
        )
    {
        if let Some(Component::Normal(vol)) = comps.next() {
            return Some(Path::new("/Volumes").join(vol));
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn strip_bsd_slice_suffix(dev: &str) -> String {
    // e.g. `disk4s3` -> `disk4`, `disk4` -> `disk4`
    if let Some(rest) = dev.strip_prefix("disk") {
        if let Some(s_pos) = rest.find('s') {
            if rest[..s_pos].bytes().all(|b| b.is_ascii_digit()) {
                return format!("disk{}", &rest[..s_pos]);
            }
        }
    }
    dev.to_string()
}

#[cfg(target_os = "macos")]
fn macos_diskutil_info_dict(target: &str) -> Option<plist::Dictionary> {
    let out = std::process::Command::new("/usr/sbin/diskutil")
        .args(["info", "-plist"])
        .arg(target)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    match plist::from_bytes(&out.stdout) {
        Ok(plist::Value::Dictionary(d)) => Some(d),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn macos_physical_whole_disks(mount_point: &Path) -> Vec<String> {
    fn collect_disk_ids(v: &plist::Value, out: &mut Vec<String>) {
        match v {
            plist::Value::Dictionary(d) => {
                for val in d.values() {
                    collect_disk_ids(val, out);
                }
            }
            plist::Value::Array(a) => {
                for val in a {
                    collect_disk_ids(val, out);
                }
            }
            plist::Value::String(s) => {
                let valid = s.strip_prefix("disk").is_some_and(|rest| {
                    let (num, slice) = match rest.split_once('s') {
                        Some((n, sl)) => (n, Some(sl)),
                        None => (rest, None),
                    };
                    !num.is_empty()
                        && num.bytes().all(|b| b.is_ascii_digit())
                        && slice.is_none_or(|sl| {
                            !sl.is_empty() && sl.bytes().all(|b| b.is_ascii_digit())
                        })
                });
                if valid {
                    let whole = strip_bsd_slice_suffix(s);
                    if !out.contains(&whole) {
                        out.push(whole);
                    }
                }
            }
            _ => {}
        }
    }
    // BFS expansion over virtual stores (AppleRAID/CoreStorage/APFS): every
    // newly discovered disk id is queried once (visited set), following
    // chains deeper than one level. ANY query failure marks resolution
    // incomplete → empty result → callers fail closed (a virtual-only id
    // set from partial data must never read as "resolved physical").
    let mut disks: Vec<String> = Vec::new();
    let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    queue.push_back(mount_point.to_string_lossy().into_owned());
    let mut complete = true;
    while let Some(target) = queue.pop_front() {
        if !visited.insert(target.clone()) || visited.len() > 64 {
            continue;
        }
        let Some(dict) = macos_diskutil_info_dict(&target) else {
            complete = false;
            continue;
        };
        // Explicit physical fields first.
        if let Some(stores) = dict.get("APFSPhysicalStores").and_then(|v| v.as_array()) {
            for item in stores {
                if let Some(store_dev) = item
                    .as_dictionary()
                    .and_then(|d| d.get("APFSPhysicalStore"))
                    .and_then(|v| v.as_string())
                {
                    let whole = strip_bsd_slice_suffix(store_dev);
                    if !disks.contains(&whole) {
                        disks.push(whole);
                    }
                }
            }
        }
        if let Some(parent) = dict.get("ParentWholeDisk").and_then(|v| v.as_string()) {
            let whole = strip_bsd_slice_suffix(parent);
            if !disks.contains(&whole) {
                disks.push(whole);
            }
        }
        let before = disks.len();
        collect_disk_ids(&plist::Value::Dictionary(dict), &mut disks);
        for id in &disks[before..] {
            if !visited.contains(id) {
                queue.push_back(id.clone());
            }
        }
    }
    if complete {
        disks
    } else {
        Vec::new()
    }
}

/// Returns `true` if `source_root` and `dest_root` reside on the same filesystem volume OR
/// on two partitions of the same physical external disk (so auto-eject never unmounts `dest_root`).
pub fn same_physical_disk_or_volume(source_root: &Path, dest_root: &Path) -> bool {
    let src_anc = existing_ancestor(source_root).unwrap_or_else(|_| source_root.to_path_buf());
    let dst_anc = existing_ancestor(dest_root).unwrap_or_else(|_| dest_root.to_path_buf());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(sm), Ok(dm)) = (std::fs::metadata(&src_anc), std::fs::metadata(&dst_anc)) {
            if sm.dev() == dm.dev() {
                return true;
            }
            #[cfg(target_os = "macos")]
            {
                // Resolve physical identity for ANY absolute path (diskutil
                // info accepts paths and resolves to their volume): gating
                // on /Volumes top-level form missed firmlink/root-mounted
                // pairs on the same APFS container (fail-open eject).
                let cs = std::fs::canonicalize(&src_anc).unwrap_or_else(|_| src_anc.clone());
                let cd = std::fs::canonicalize(&dst_anc).unwrap_or_else(|_| dst_anc.clone());
                let ms = macos_top_level_volume_mount(&cs).unwrap_or(cs);
                let md = macos_top_level_volume_mount(&cd).unwrap_or(cd);
                let ds = macos_physical_whole_disks(&ms);
                let dd = macos_physical_whole_disks(&md);
                if ds.iter().any(|d| dd.contains(d)) {
                    return true;
                }
                // Unknown physical identity (diskutil failure) on two
                // different devices: fail closed (assume same disk) so
                // auto-eject never unmounts the destination's device.
                if ds.is_empty() || dd.is_empty() {
                    return true;
                }
            }
            return false;
        }
    }
    #[cfg(target_os = "windows")]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
            FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        };
        use windows::Win32::System::Ioctl::{
            IOCTL_STORAGE_GET_DEVICE_NUMBER, STORAGE_DEVICE_NUMBER,
        };
        use windows::Win32::System::IO::DeviceIoControl;

        // Resolve subst/junction/symlink aliases to the real drive first:
        // GetVolumePathNameW fails outright on SUBST drives.
        let src_canon = std::fs::canonicalize(&src_anc).unwrap_or_else(|_| src_anc.clone());
        let dst_canon = std::fs::canonicalize(&dst_anc).unwrap_or_else(|_| dst_anc.clone());

        let vol_guid = |p: &Path| -> Option<String> {
            // Localhost admin-share UNC (all spellings) maps to its drive's
            // GUID directly: GetVolumePathNameW returns the UNC itself and
            // the GUID query fails on it, which previously made this dead.
            {
                let raw = p.to_string_lossy().replace('/', "\\");
                let lower = raw.to_ascii_lowercase();
                for prefix in [
                    r"\\?\unc\localhost\",
                    r"\\?\unc\127.0.0.1\",
                    r"\\localhost\",
                    r"\\127.0.0.1\",
                ] {
                    if lower.starts_with(prefix) {
                        let rest = &raw[prefix.len()..];
                        let b = rest.as_bytes();
                        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b'$' {
                            let root = format!("{}:\\", rest.chars().next().unwrap());
                            let w: Vec<u16> =
                                root.encode_utf16().chain(std::iter::once(0)).collect();
                            let mut guid_buf = [0u16; 128];
                            if unsafe {
                                GetVolumeNameForVolumeMountPointW(PCWSTR(w.as_ptr()), &mut guid_buf)
                            }
                            .is_ok()
                            {
                                let end = guid_buf
                                    .iter()
                                    .position(|&c| c == 0)
                                    .unwrap_or(guid_buf.len());
                                return Some(
                                    OsString::from_wide(&guid_buf[..end])
                                        .to_string_lossy()
                                        .to_string(),
                                );
                            }
                        }
                        return None;
                    }
                }
            }
            let wide: Vec<u16> = p
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let mut mp_buf = vec![0u16; 512];
            unsafe { GetVolumePathNameW(PCWSTR(wide.as_ptr()), &mut mp_buf) }.ok()?;
            let mut guid_buf = [0u16; 128];
            if unsafe { GetVolumeNameForVolumeMountPointW(PCWSTR(mp_buf.as_ptr()), &mut guid_buf) }
                .is_ok()
            {
                let end = guid_buf
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(guid_buf.len());
                return Some(
                    OsString::from_wide(&guid_buf[..end])
                        .to_string_lossy()
                        .to_string(),
                );
            }
            let end = mp_buf.iter().position(|&c| c == 0).unwrap_or(mp_buf.len());
            let mount = OsString::from_wide(&mp_buf[..end])
                .to_string_lossy()
                .to_string();
            // Only bare drive roots are(device-)openable; folder-mount/UNC
            // fallbacks must not fabricate `\\.\<garbage>` device paths.
            validate_windows_drive_root(&mount).map(|root| format!("{root}\\"))
        };
        let disk_number = |guid_or_root: &str| -> Option<(u32, u32)> {
            let trimmed = guid_or_root.trim_end_matches('\\');
            // Localhost admin-share UNC (all spellings) maps to its letter.
            // Checked BEFORE the `\\?\` passthrough, which would otherwise
            // swallow `\\?\UNC\localhost\...` as a fabricated device path.
            let localhost_drive = {
                let lower = trimmed.to_ascii_lowercase();
                let mut found = None;
                for prefix in [
                    r"\\?\unc\localhost\",
                    r"\\?\unc\127.0.0.1\",
                    r"\\localhost\",
                    r"\\127.0.0.1\",
                ] {
                    if lower.starts_with(prefix) {
                        let rest = &trimmed[prefix.len()..];
                        let b = rest.as_bytes();
                        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b'$' {
                            found = Some(format!("{}:", rest.chars().next().unwrap()));
                        }
                        break;
                    }
                }
                found
            };
            let dev_path = if let Some(drive) = localhost_drive {
                format!(r"\\.\{drive}")
            } else if trimmed.starts_with(r"\\?\") {
                trimmed.to_string()
            } else if validate_windows_drive_root(trimmed).is_some() {
                format!(r"\\.\{trimmed}")
            } else {
                return None;
            };
            let wide: Vec<u16> = std::ffi::OsStr::new(&dev_path)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let h = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                )
            }
            .ok()?;
            let mut sdn = STORAGE_DEVICE_NUMBER {
                DeviceType: 0,
                DeviceNumber: 0,
                PartitionNumber: 0,
            };
            let mut ret = 0u32;
            let ok = unsafe {
                DeviceIoControl(
                    h,
                    IOCTL_STORAGE_GET_DEVICE_NUMBER,
                    None,
                    0,
                    Some((&mut sdn as *mut STORAGE_DEVICE_NUMBER).cast()),
                    std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32,
                    Some(&mut ret),
                    None,
                )
            }
            .is_ok();
            let _ = unsafe { CloseHandle(h) };
            (ok && ret >= std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32)
                .then_some((sdn.DeviceType, sdn.DeviceNumber))
        };

        match (vol_guid(&src_canon), vol_guid(&dst_canon)) {
            (Some(sv), Some(dv)) => {
                if sv.eq_ignore_ascii_case(&dv) {
                    return true;
                }
                match (disk_number(&sv), disk_number(&dv)) {
                    (Some(ds), Some(dd)) => {
                        if ds == dd {
                            return true;
                        }
                    }
                    // Unknown physical identity: fail closed (assume same
                    // disk) rather than ejecting the destination's device.
                    _ => return true,
                }
                return false;
            }
            // Unidentifiable volumes: positively-remote shares are NOT the
            // same disk as a local card (ejecting it cannot unmount a NAS);
            // everything else fails closed regardless of existence —
            // lexicographic alias compares on uncanonicalized paths were
            // the fail-open hole.
            _ => {
                let is_remote = |p: &Path| -> bool {
                    let s = p.to_string_lossy().replace('/', "\\");
                    let lower = s.to_ascii_lowercase();
                    let host_part = lower
                        .strip_prefix(r"\\?\unc\")
                        .or_else(|| lower.strip_prefix(r"\\"));
                    if let Some(rest) = host_part {
                        let host = rest.split('\\').next().unwrap_or("");
                        return !matches!(host, "localhost" | "127.0.0.1" | "localhost.");
                    }
                    if let Some(root) = validate_windows_drive_root(&s) {
                        let root_w: Vec<u16> = format!("{root}\\")
                            .encode_utf16()
                            .chain(std::iter::once(0))
                            .collect();
                        let dt = unsafe {
                            windows::Win32::Storage::FileSystem::GetDriveTypeW(PCWSTR(
                                root_w.as_ptr(),
                            ))
                        };
                        return dt == 4; // DRIVE_REMOTE
                    }
                    false
                };
                if is_remote(&src_canon) || is_remote(&dst_canon) {
                    return false;
                }
                return true;
            }
        }
    }
    #[cfg(not(windows))]
    {
        src_anc == dst_anc || dst_anc.starts_with(&src_anc) || src_anc.starts_with(&dst_anc)
    }
}

/// Positive same-FILESYSTEM test (one shared free-space pool): true only on
/// proven identity equality. Unknown identity returns false (callers then
/// apply per-volume checks only) — unlike same_physical_disk_or_volume,
/// which fails closed for eject safety.
pub fn same_filesystem(a: &Path, b: &Path) -> bool {
    let aa = existing_ancestor(a).unwrap_or_else(|_| a.to_path_buf());
    let bb = existing_ancestor(b).unwrap_or_else(|_| b.to_path_buf());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        return match (std::fs::metadata(&aa), std::fs::metadata(&bb)) {
            (Ok(ma), Ok(mb)) => ma.dev() == mb.dev(),
            _ => false,
        };
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows::core::PCWSTR;
        use windows::Win32::Storage::FileSystem::{
            GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
        };
        let guid_of = |p: &Path| -> Option<String> {
            let canon = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            let raw = canon.to_string_lossy().replace('/', "\\");
            let lower = raw.to_ascii_lowercase();
            // Localhost admin shares resolve to their drive's GUID.
            for prefix in [
                r"\\?\unc\localhost\",
                r"\\?\unc\127.0.0.1\",
                r"\\localhost\",
                r"\\127.0.0.1\",
            ] {
                if lower.starts_with(prefix) {
                    let rest = &raw[prefix.len()..];
                    let rb = rest.as_bytes();
                    if rb.len() >= 2 && rb[0].is_ascii_alphabetic() && rb[1] == b'$' {
                        let root = format!("{}:\\", rest.chars().next().unwrap());
                        let w: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
                        let mut buf = [0u16; 128];
                        if unsafe {
                            GetVolumeNameForVolumeMountPointW(PCWSTR(w.as_ptr()), &mut buf)
                        }
                        .is_ok()
                        {
                            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                            return Some(
                                std::ffi::OsString::from_wide(&buf[..end])
                                    .to_string_lossy()
                                    .to_string(),
                            );
                        }
                    }
                    return None;
                }
            }
            let wide: Vec<u16> = canon
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let mut mp = vec![0u16; 512];
            unsafe { GetVolumePathNameW(PCWSTR(wide.as_ptr()), &mut mp) }.ok()?;
            let mut guid_buf = [0u16; 128];
            unsafe { GetVolumeNameForVolumeMountPointW(PCWSTR(mp.as_ptr()), &mut guid_buf) }
                .ok()?;
            let end = guid_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(guid_buf.len());
            Some(
                std::ffi::OsString::from_wide(&guid_buf[..end])
                    .to_string_lossy()
                    .to_string(),
            )
        };
        match (guid_of(&aa), guid_of(&bb)) {
            (Some(x), Some(y)) => x.eq_ignore_ascii_case(&y),
            _ => false,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (aa, bb);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_windows_drive_roots_strictly() {
        assert_eq!(validate_windows_drive_root("H:\\"), Some("H:".into()));
        assert_eq!(validate_windows_drive_root("g:"), Some("G:".into()));
        assert_eq!(validate_windows_drive_root("H:'; calc.exe; '"), None);
        assert_eq!(validate_windows_drive_root("H:\\DCIM"), None);
    }
}
