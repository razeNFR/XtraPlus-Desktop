use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

#[derive(Debug, Clone, Serialize)]
pub struct SystemStaticInfo {
    pub app_version: String,
    pub is_portable: bool,
    pub data_dir: String,
    pub arch: String,
    pub os_name: String,
    pub cpu_name: String,
    pub cpu_physical_cores: u32,
    pub cpu_logical_cores: u32,
    pub total_ram_mb: u64,
    pub gpu_name: String,
    pub gpu_vram_mb: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppTelemetrySample {
    pub cpu_pct: f64,
    pub ram_mb: f64,
    pub ram_rust_mb: f64,
    pub ram_webview_mb: f64,
    pub ram_working_set_mb: f64,
    pub ram_pct: f64,
    pub gpu_pct: f64,
    pub gpu_video_pct: f64,
    pub gpu_3d_pct: f64,
    pub process_count: usize,
    pub uptime_secs: u64,
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, FILETIME, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Performance::{
        PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
        PdhOpenQueryW, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_MORE_DATA,
    };
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_BINARY,
        REG_DWORD, REG_QWORD, REG_SZ,
    };
    use windows_sys::Win32::System::SystemInformation::{
        GetLogicalProcessorInformationEx, GlobalMemoryStatusEx, RelationProcessorCore, MEMORYSTATUSEX,
        SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    fn to_wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn from_wide_ptr(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        unsafe {
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            OsString::from_wide(slice).to_string_lossy().into_owned()
        }
    }

    fn reg_read_string(hkey: HKEY, subkey: &str, value_name: &str) -> Option<String> {
        let sub_w = to_wide(subkey);
        let val_w = to_wide(value_name);
        let mut key: HKEY = null_mut();
        unsafe {
            if RegOpenKeyExW(hkey, sub_w.as_ptr(), 0, KEY_READ, &mut key) != ERROR_SUCCESS {
                return None;
            }
            let mut reg_type: u32 = 0;
            let mut cb_data: u32 = 0;
            let st = RegQueryValueExW(
                key,
                val_w.as_ptr(),
                null_mut(),
                &mut reg_type,
                null_mut(),
                &mut cb_data,
            );
            if st != ERROR_SUCCESS || cb_data == 0 || reg_type != REG_SZ {
                RegCloseKey(key);
                return None;
            }
            let mut buf: Vec<u16> = vec![0u16; (cb_data as usize + 1) / 2];
            let st2 = RegQueryValueExW(
                key,
                val_w.as_ptr(),
                null_mut(),
                &mut reg_type,
                buf.as_mut_ptr() as *mut u8,
                &mut cb_data,
            );
            RegCloseKey(key);
            if st2 != ERROR_SUCCESS {
                return None;
            }
            while buf.last() == Some(&0) {
                buf.pop();
            }
            Some(OsString::from_wide(&buf).to_string_lossy().trim().to_string())
        }
    }

    fn reg_read_u64(hkey: HKEY, subkey: &str, value_name: &str) -> Option<u64> {
        let sub_w = to_wide(subkey);
        let val_w = to_wide(value_name);
        let mut key: HKEY = null_mut();
        unsafe {
            if RegOpenKeyExW(hkey, sub_w.as_ptr(), 0, KEY_READ, &mut key) != ERROR_SUCCESS {
                return None;
            }
            let mut reg_type: u32 = 0;
            let mut buf = [0u8; 8];
            let mut cb_data: u32 = buf.len() as u32;
            let st = RegQueryValueExW(
                key,
                val_w.as_ptr(),
                null_mut(),
                &mut reg_type,
                buf.as_mut_ptr(),
                &mut cb_data,
            );
            RegCloseKey(key);
            if st != ERROR_SUCCESS {
                return None;
            }
            if reg_type == REG_QWORD && cb_data >= 8 {
                Some(u64::from_le_bytes(buf))
            } else if (reg_type == REG_DWORD || reg_type == REG_BINARY) && cb_data >= 4 {
                if cb_data >= 8 && reg_type == REG_BINARY {
                    Some(u64::from_le_bytes(buf))
                } else {
                    Some(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as u64)
                }
            } else {
                None
            }
        }
    }

    fn read_os_name() -> String {
        let key = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
        let raw_prod = reg_read_string(HKEY_LOCAL_MACHINE, key, "ProductName")
            .unwrap_or_else(|| "Windows".to_string());
        let display_ver = reg_read_string(HKEY_LOCAL_MACHINE, key, "DisplayVersion")
            .or_else(|| reg_read_string(HKEY_LOCAL_MACHINE, key, "ReleaseId"))
            .unwrap_or_default();
        let build_str = reg_read_string(HKEY_LOCAL_MACHINE, key, "CurrentBuildNumber")
            .unwrap_or_default();
        let build_num: u32 = build_str.parse().unwrap_or(0);
        let ubr = reg_read_u64(HKEY_LOCAL_MACHINE, key, "UBR").unwrap_or(0);

        // Windows 11 still writes "Windows 10 ..." in ProductName in registry; detect properly via build >= 22000
        let prod = if build_num >= 22000 && raw_prod.contains("Windows 10") {
            raw_prod.replace("Windows 10", "Windows 11")
        } else {
            raw_prod
        };
        let mut out = prod;
        if !display_ver.is_empty() {
            out.push(' ');
            out.push_str(&display_ver);
        }
        if build_num > 0 {
            if ubr > 0 {
                out.push_str(&format!(" (Build {build_num}.{ubr})"));
            } else {
                out.push_str(&format!(" (Build {build_num})"));
            }
        }
        out
    }

    fn read_cpu_name() -> String {
        let raw = reg_read_string(
            HKEY_LOCAL_MACHINE,
            r"HARDWARE\DESCRIPTION\System\CentralProcessor\0",
            "ProcessorNameString",
        )
        .unwrap_or_else(|| "Processeur inconnu".to_string());
        raw.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn read_physical_core_count(logical: u32) -> u32 {
        unsafe {
            let mut len: u32 = 0;
            GetLogicalProcessorInformationEx(RelationProcessorCore, null_mut(), &mut len);
            if len == 0 {
                return logical;
            }
            let mut buf = vec![0u8; len as usize];
            let ok = GetLogicalProcessorInformationEx(
                RelationProcessorCore,
                buf.as_mut_ptr() as *mut SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
                &mut len,
            );
            if ok == 0 {
                return logical;
            }
            let mut count = 0u32;
            let mut offset = 0usize;
            while offset + 8 <= len as usize {
                let info = &*(buf.as_ptr().add(offset) as *const SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX);
                if info.Size == 0 || offset + (info.Size as usize) > len as usize {
                    break;
                }
                count += 1;
                offset += info.Size as usize;
            }
            if count > 0 { count } else { logical }
        }
    }

    fn read_total_ram_mb() -> u64 {
        unsafe {
            let mut mem: MEMORYSTATUSEX = std::mem::zeroed();
            mem.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut mem) != 0 {
                mem.ullTotalPhys / (1024 * 1024)
            } else {
                0
            }
        }
    }

    fn read_primary_gpu() -> (String, u64) {
        let base = r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";
        let mut best: Option<(String, u64, bool)> = None;
        for idx in 0..10 {
            let sub = format!("{base}\\{idx:04}");
            let Some(name) = reg_read_string(HKEY_LOCAL_MACHINE, &sub, "DriverDesc") else {
                continue;
            };
            let low = name.to_lowercase();
            if low.contains("basic display") || low.contains("basic render") || low.contains("parsec") || low.contains("virtual") {
                continue;
            }
            let vram_bytes = reg_read_u64(HKEY_LOCAL_MACHINE, &sub, "HardwareInformation.qwMemorySize")
                .or_else(|| reg_read_u64(HKEY_LOCAL_MACHINE, &sub, "HardwareInformation.MemorySize"))
                .unwrap_or(0);
            let vram_mb = vram_bytes / (1024 * 1024);
            let is_discrete = low.contains("nvidia")
                || low.contains("geforce")
                || low.contains("rtx")
                || low.contains("gtx")
                || low.contains("radeon rx")
                || low.contains("arc ");
            let replace = match &best {
                None => true,
                Some((_, best_vram, best_disc)) => {
                    (is_discrete && !*best_disc) || (is_discrete == *best_disc && vram_mb > *best_vram)
                }
            };
            if replace {
                best = Some((name, vram_mb, is_discrete));
            }
        }
        match best {
            Some((n, v, _)) => (n, v),
            None => ("GPU Windows".to_string(), 0),
        }
    }

    fn filetime_to_u64(ft: FILETIME) -> u64 {
        ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
    }

    fn query_process_creation_time(pid: u32) -> Option<u64> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut creation: FILETIME = std::mem::zeroed();
            let mut exit: FILETIME = std::mem::zeroed();
            let mut kernel: FILETIME = std::mem::zeroed();
            let mut user: FILETIME = std::mem::zeroed();
            let ok = GetProcessTimes(h, &mut creation, &mut exit, &mut kernel, &mut user);
            CloseHandle(h);
            if ok != 0 {
                Some(filetime_to_u64(creation))
            } else {
                None
            }
        }
    }

    /// Walks ONLY our exact XtraPlus Desktop process tree (`root_pid` + its own child Electron/WebView/Rust processes),
    /// filtering by executable name AND `CreationTime >= root.CreationTime` to prevent Windows PID-reuse or spawned explorer/browser pollution!
    fn collect_app_process_tree(root_pid: u32, rust_pid: u32) -> Vec<u32> {
        let root_created = query_process_creation_time(root_pid).unwrap_or(0);
        let mut children_by_parent: HashMap<u32, Vec<u32>> = HashMap::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return if root_pid == rust_pid { vec![root_pid] } else { vec![root_pid, rust_pid] };
            }
            let mut pe: PROCESSENTRY32W = std::mem::zeroed();
            pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snap, &mut pe) != 0 {
                loop {
                    let pid = pe.th32ProcessID;
                    if pid != root_pid {
                        let exe = from_wide_ptr(pe.szExeFile.as_ptr()).to_lowercase();
                        if exe == "msedgewebview2.exe"
                            || exe == "electron.exe"
                            || exe == "xtra-backend.exe"
                            || exe.contains("xtraplus")
                        {
                            children_by_parent
                                .entry(pe.th32ParentProcessID)
                                .or_default()
                                .push(pid);
                        }
                    }
                    if Process32NextW(snap, &mut pe) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }

        let mut visited: HashSet<u32> = HashSet::new();
        let mut stack = vec![root_pid];
        let mut result = Vec::new();
        while let Some(pid) = stack.pop() {
            if !visited.insert(pid) {
                continue;
            }
            if pid != root_pid && root_created > 0 {
                if let Some(child_created) = query_process_creation_time(pid) {
                    if child_created < root_created {
                        continue;
                    }
                }
            }
            result.push(pid);
            if let Some(kids) = children_by_parent.get(&pid) {
                for &k in kids {
                    if !visited.contains(&k) {
                        stack.push(k);
                    }
                }
            }
        }
        if !visited.contains(&rust_pid) {
            result.push(rust_pid);
        }
        result
    }

    #[repr(C)]
    struct ProcessMemoryCountersEx2 {
        base: PROCESS_MEMORY_COUNTERS_EX,
        private_working_set_size: usize,
        shared_commit_usage: u64,
    }

    #[repr(C)]
    struct VmCountersEx2 {
        peak_virtual_size: usize,
        virtual_size: usize,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
        private_working_set_size: usize,
        shared_commit_usage: u64,
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationProcess(
            process_handle: *mut std::ffi::c_void,
            process_information_class: u32,
            process_information: *mut std::ffi::c_void,
            process_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    /// Reads `(cpu_time_100ns, private_working_set_bytes, working_set_bytes)` for a single PID.
    /// `private_working_set_bytes` matches the exact Windows Task Manager "Memory" column for every PID (including multi-instance WebView2)!
    fn query_process_metrics(pid: u32) -> Option<(u64, u64, u64)> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut creation: FILETIME = std::mem::zeroed();
            let mut exit: FILETIME = std::mem::zeroed();
            let mut kernel: FILETIME = std::mem::zeroed();
            let mut user: FILETIME = std::mem::zeroed();
            let cpu_100ns = if GetProcessTimes(h, &mut creation, &mut exit, &mut kernel, &mut user) != 0 {
                filetime_to_u64(kernel).saturating_add(filetime_to_u64(user))
            } else {
                0
            };

            // 1) Fast native Win10 22H2+ / Win11 `PROCESS_MEMORY_COUNTERS_EX2.PrivateWorkingSetSize`
            let mut pmc2: ProcessMemoryCountersEx2 = std::mem::zeroed();
            pmc2.base.cb = std::mem::size_of::<ProcessMemoryCountersEx2>() as u32;
            let (priv_ws_b, ws_b) = if K32GetProcessMemoryInfo(
                h,
                &mut pmc2 as *mut ProcessMemoryCountersEx2 as *mut _,
                pmc2.base.cb,
            ) != 0
                && pmc2.private_working_set_size > 0
            {
                (
                    pmc2.private_working_set_size as u64,
                    pmc2.base.WorkingSetSize as u64,
                )
            } else {
                // 2) Universal Win8.1 / Win10 / Win11 fallback via `NtQueryInformationProcess(ProcessVmCounters)`
                let mut vm2: VmCountersEx2 = std::mem::zeroed();
                let mut ret_len: u32 = 0;
                let st = NtQueryInformationProcess(
                    h,
                    3, // ProcessVmCounters
                    &mut vm2 as *mut VmCountersEx2 as *mut _,
                    std::mem::size_of::<VmCountersEx2>() as u32,
                    &mut ret_len,
                );
                if st >= 0 && vm2.private_working_set_size > 0 {
                    (vm2.private_working_set_size as u64, vm2.working_set_size as u64)
                } else {
                    let mut pmc: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
                    pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
                    if K32GetProcessMemoryInfo(
                        h,
                        &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut _,
                        pmc.cb,
                    ) != 0
                    {
                        (pmc.WorkingSetSize as u64, pmc.WorkingSetSize as u64)
                    } else {
                        (0, 0)
                    }
                }
            };

            CloseHandle(h);
            Some((cpu_100ns, priv_ws_b, ws_b))
        }
    }

    pub struct SysMonitor {
        started_at: Instant,
        root_pid: u32,
        rust_pid: u32,
        logical_cores: u32,
        total_ram_mb: u64,
        last_sample_at: Option<Instant>,
        last_cpu_by_pid: HashMap<u32, u64>,
        pdh_query: isize,
        pdh_gpu_counter: isize,
        pdh_initialized: bool,
        pdh_primed: bool,
    }

    // PDH handles are only accessed behind `parking_lot::Mutex` in AppState.
    unsafe impl Send for SysMonitor {}

    impl Drop for SysMonitor {
        fn drop(&mut self) {
            if self.pdh_query != 0 {
                unsafe {
                    PdhCloseQuery(self.pdh_query);
                }
                self.pdh_query = 0;
            }
        }
    }

    impl SysMonitor {
        pub fn new(parent_pid: Option<u32>) -> Self {
            let logical = std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(4);
            let self_pid = std::process::id();
            Self {
                started_at: Instant::now(),
                root_pid: parent_pid.unwrap_or(self_pid),
                rust_pid: self_pid,
                logical_cores: logical.max(1),
                total_ram_mb: read_total_ram_mb(),
                last_sample_at: None,
                last_cpu_by_pid: HashMap::new(),
                pdh_query: 0,
                pdh_gpu_counter: 0,
                pdh_initialized: false,
                pdh_primed: false,
            }
        }

        pub fn static_info(&self, is_portable: bool, data_dir: String) -> SystemStaticInfo {
            let (gpu_name, gpu_vram_mb) = read_primary_gpu();
            SystemStaticInfo {
                app_version: env!("CARGO_PKG_VERSION").to_string(),
                is_portable,
                data_dir,
                arch: std::env::consts::ARCH.to_string(),
                os_name: read_os_name(),
                cpu_name: read_cpu_name(),
                cpu_physical_cores: read_physical_core_count(self.logical_cores),
                cpu_logical_cores: self.logical_cores,
                total_ram_mb: self.total_ram_mb,
                gpu_name,
                gpu_vram_mb,
            }
        }

        fn ensure_pdh_gpu(&mut self) {
            if self.pdh_initialized {
                return;
            }
            self.pdh_initialized = true;
            unsafe {
                let mut query: isize = 0;
                if PdhOpenQueryW(null(), 0, &mut query) != 0 || query == 0 {
                    return;
                }
                self.pdh_query = query;

                let gpu_path = to_wide(r"\GPU Engine(*)\Utilization Percentage");
                let mut gpu_c: isize = 0;
                if PdhAddEnglishCounterW(query, gpu_path.as_ptr(), 0, &mut gpu_c) == 0 && gpu_c != 0 {
                    self.pdh_gpu_counter = gpu_c;
                }

                if PdhCollectQueryData(query) == 0 {
                    self.pdh_primed = true;
                }
            }
        }

        fn read_pdh_double_array(counter: isize) -> Vec<(String, f64)> {
            if counter == 0 {
                return Vec::new();
            }
            unsafe {
                let mut buf_size: u32 = 0;
                let mut item_count: u32 = 0;
                let st = PdhGetFormattedCounterArrayW(
                    counter,
                    PDH_FMT_DOUBLE,
                    &mut buf_size,
                    &mut item_count,
                    null_mut(),
                );
                if st != PDH_MORE_DATA as u32 || buf_size == 0 || item_count == 0 {
                    return Vec::new();
                }
                let mut buf = vec![0u8; buf_size as usize];
                let st2 = PdhGetFormattedCounterArrayW(
                    counter,
                    PDH_FMT_DOUBLE,
                    &mut buf_size,
                    &mut item_count,
                    buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W,
                );
                if st2 != 0 {
                    return Vec::new();
                }
                let items = std::slice::from_raw_parts(
                    buf.as_ptr() as *const PDH_FMT_COUNTERVALUE_ITEM_W,
                    item_count as usize,
                );
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    if item.FmtValue.CStatus != 0 {
                        continue;
                    }
                    let val = item.FmtValue.Anonymous.doubleValue;
                    if !val.is_finite() || val < 0.0 {
                        continue;
                    }
                    out.push((from_wide_ptr(item.szName), val));
                }
                out
            }
        }

        /// Queries PDH for exact Task Manager GPU Engine utilization across our exact app PID tree.
        fn sample_pdh_gpu(&mut self, pids: &HashSet<u32>) -> (f64, f64, f64) {
            self.ensure_pdh_gpu();
            if self.pdh_query == 0 || self.pdh_gpu_counter == 0 {
                return (0.0, 0.0, 0.0);
            }
            unsafe {
                if PdhCollectQueryData(self.pdh_query) != 0 {
                    return (0.0, 0.0, 0.0);
                }
            }
            if !self.pdh_primed {
                self.pdh_primed = true;
                return (0.0, 0.0, 0.0);
            }
            let gpu_items = Self::read_pdh_double_array(self.pdh_gpu_counter);
            let mut by_engine_type: HashMap<String, f64> = HashMap::new();
            for (inst, val) in gpu_items {
                if val <= 0.0 {
                    continue;
                }
                let Some(after_pid) = inst.strip_prefix("pid_") else {
                    continue;
                };
                let pid_part = after_pid.split('_').next().unwrap_or("");
                let Ok(pid) = pid_part.parse::<u32>() else {
                    continue;
                };
                if !pids.contains(&pid) {
                    continue;
                }
                let eng_type = inst
                    .rsplit("engtype_")
                    .next()
                    .unwrap_or("Other")
                    .to_string();
                *by_engine_type.entry(eng_type).or_insert(0.0) += val;
            }
            let mut total = 0.0f64;
            let mut pct_3d = 0.0f64;
            let mut pct_video = 0.0f64;
            for (eng, val) in &by_engine_type {
                let c = val.clamp(0.0, 100.0);
                if c > total {
                    total = c;
                }
                let low = eng.to_lowercase();
                if low == "3d" && c > pct_3d {
                    pct_3d = c;
                } else if low.contains("video") && c > pct_video {
                    pct_video = c;
                }
            }
            (total, pct_video, pct_3d)
        }

        pub fn sample(&mut self) -> AppTelemetrySample {
            let now = Instant::now();
            let pids_vec = collect_app_process_tree(self.root_pid, self.rust_pid);
            let pid_set: HashSet<u32> = pids_vec.iter().copied().collect();

            let (gpu_pct, gpu_video_pct, gpu_3d_pct) = self.sample_pdh_gpu(&pid_set);

            let mut total_mem_bytes = 0u64;
            let mut rust_mem_bytes = 0u64;
            let mut webview_mem_bytes = 0u64;
            let mut total_ws_bytes = 0u64;
            let mut cpu_delta_100ns = 0u64;
            let mut next_cpu_map: HashMap<u32, u64> = HashMap::with_capacity(pids_vec.len());

            for &pid in &pids_vec {
                if let Some((cpu_100ns, priv_ws_b, ws_b)) = query_process_metrics(pid) {
                    total_mem_bytes = total_mem_bytes.saturating_add(priv_ws_b);
                    total_ws_bytes = total_ws_bytes.saturating_add(ws_b);
                    if pid == self.rust_pid {
                        rust_mem_bytes = rust_mem_bytes.saturating_add(priv_ws_b);
                    } else {
                        webview_mem_bytes = webview_mem_bytes.saturating_add(priv_ws_b);
                    }
                    if let Some(&prev) = self.last_cpu_by_pid.get(&pid) {
                        if cpu_100ns >= prev {
                            cpu_delta_100ns = cpu_delta_100ns.saturating_add(cpu_100ns - prev);
                        }
                    }
                    next_cpu_map.insert(pid, cpu_100ns);
                }
            }

            let cpu_pct = if let Some(prev_at) = self.last_sample_at {
                let elapsed_100ns = now.duration_since(prev_at).as_nanos() as f64 / 100.0;
                if elapsed_100ns > 1_000.0 {
                    ((cpu_delta_100ns as f64) / (elapsed_100ns * self.logical_cores as f64) * 100.0)
                        .clamp(0.0, 100.0)
                } else {
                    0.0
                }
            } else {
                0.0
            };

            self.last_sample_at = Some(now);
            self.last_cpu_by_pid = next_cpu_map;

            let to_mb = |b: u64| (b as f64) / (1024.0 * 1024.0);
            let ram_mb = to_mb(total_mem_bytes);
            let ram_pct = if self.total_ram_mb > 0 {
                (ram_mb / (self.total_ram_mb as f64) * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            };

            AppTelemetrySample {
                cpu_pct: (cpu_pct * 10.0).round() / 10.0,
                ram_mb: (ram_mb * 10.0).round() / 10.0,
                ram_rust_mb: (to_mb(rust_mem_bytes) * 10.0).round() / 10.0,
                ram_webview_mb: (to_mb(webview_mem_bytes) * 10.0).round() / 10.0,
                ram_working_set_mb: (to_mb(total_ws_bytes) * 10.0).round() / 10.0,
                ram_pct: (ram_pct * 10.0).round() / 10.0,
                gpu_pct: (gpu_pct * 10.0).round() / 10.0,
                gpu_video_pct: (gpu_video_pct * 10.0).round() / 10.0,
                gpu_3d_pct: (gpu_3d_pct * 10.0).round() / 10.0,
                process_count: pids_vec.len(),
                uptime_secs: now.duration_since(self.started_at).as_secs(),
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub struct SysMonitor {
        started_at: Instant,
    }

    impl SysMonitor {
        pub fn new(_parent_pid: Option<u32>) -> Self {
            Self { started_at: Instant::now() }
        }
        pub fn static_info(&self, is_portable: bool, data_dir: String) -> SystemStaticInfo {
            let logical = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(4);
            SystemStaticInfo {
                app_version: env!("CARGO_PKG_VERSION").to_string(),
                is_portable,
                data_dir,
                arch: std::env::consts::ARCH.to_string(),
                os_name: std::env::consts::OS.to_string(),
                cpu_name: "CPU".to_string(),
                cpu_physical_cores: logical,
                cpu_logical_cores: logical,
                total_ram_mb: 0,
                gpu_name: "GPU".to_string(),
                gpu_vram_mb: 0,
            }
        }
        pub fn sample(&mut self) -> AppTelemetrySample {
            AppTelemetrySample {
                cpu_pct: 0.0,
                ram_mb: 0.0,
                ram_rust_mb: 0.0,
                ram_webview_mb: 0.0,
                ram_working_set_mb: 0.0,
                ram_pct: 0.0,
                gpu_pct: 0.0,
                gpu_video_pct: 0.0,
                gpu_3d_pct: 0.0,
                process_count: 1,
                uptime_secs: self.started_at.elapsed().as_secs(),
            }
        }
    }
}

pub use imp::SysMonitor;
