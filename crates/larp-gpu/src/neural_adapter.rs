use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
    LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{PCSTR, PCWSTR, w};

#[doc(hidden)]
pub const PROBE_ARG: &str = "--probe-nr-adapters";
const HIP_VISIBLE_DEVICES: &str = "HIP_VISIBLE_DEVICES";
const DEVICE_FILTERS: [&str; 4] = [
    HIP_VISIBLE_DEVICES,
    "CUDA_VISIBLE_DEVICES",
    "GPU_DEVICE_ORDINAL",
    "ROCR_VISIBLE_DEVICES",
];

#[derive(Clone, Copy, Debug)]
struct Adapter {
    ordinal: i32,
    luid: u64,
    node_mask: u32,
}

fn matches_render_adapter(adapter: &Adapter, luid: u64) -> bool {
    adapter.luid == luid && adapter.node_mask & 1 != 0
}

fn matching_ordinal(adapters: &[Adapter], luid: u64) -> Option<i32> {
    let mut matching = adapters.iter().filter(|a| matches_render_adapter(a, luid));
    let ordinal = matching.next()?.ordinal;
    matching.next().is_none().then_some(ordinal)
}

fn first_matches(adapters: &[Adapter], luid: u64) -> bool {
    adapters
        .first()
        .is_some_and(|adapter| adapter.ordinal == 0 && matches_render_adapter(adapter, luid))
}

/// Resolves the actual D3D12 device before loading the NR runtime. Its CUDA
/// path uses visible device zero. HIP enumerates in a child so it does not
/// latch the device filter before the parent can narrow it.
pub(crate) fn select(device: &ID3D12Device) -> Result<(), String> {
    // SAFETY: immutable queries on the live D3D12 device.
    let (luid, nodes) = unsafe { (device.GetAdapterLuid(), device.GetNodeCount()) };
    if nodes != 1 {
        return Err("NR needs a single-node D3D12 adapter".into());
    }
    let luid = (luid.HighPart as u64) << 32 | u64::from(luid.LowPart);
    let adapters = probe_child(None)?;
    if DEVICE_FILTERS
        .iter()
        .any(|key| std::env::var_os(key).is_some())
    {
        if !first_matches(&adapters, luid) {
            return Err(format!(
                "the inherited HIP/CUDA filter does not put D3D12 adapter {luid:016x} first; set HIP_VISIBLE_DEVICES to that adapter's ordinal"
            ));
        }
        tracing::info!(%luid, "DLSS 5 NR: inherited device filter matches the D3D12 adapter");
        return Ok(());
    }

    let ordinal = matching_ordinal(&adapters, luid)
        .ok_or_else(|| format!("D3D12 adapter {luid:016x} has no unique HIP device"))?;
    if ordinal != 0 {
        // SAFETY: this only queries whether an already-loaded module exists.
        if unsafe { GetModuleHandleW(w!("amdhip64_7.dll")) }.is_ok() {
            return Err(format!(
                "HIP is already loaded; set HIP_VISIBLE_DEVICES={ordinal} before starting Larp"
            ));
        }
        let mask = ordinal.to_string();
        if !first_matches(&probe_child(Some(&mask))?, luid) {
            return Err(format!(
                "HIP did not map ordinal {ordinal} to D3D12 adapter {luid:016x}"
            ));
        }
        // SAFETY: Windows serializes process environment updates. This child
        // process has probed HIP without initializing it here, and our runtime
        // loader has yet to load the first NR/HIP DLL.
        unsafe { std::env::set_var(HIP_VISIBLE_DEVICES, mask) };
    }
    tracing::info!(ordinal, %luid, "DLSS 5 NR: selected the renderer's AMD adapter");
    Ok(())
}

fn probe_child(mask: Option<&str>) -> Result<Vec<Adapter>, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(exe);
    command
        .arg(PROBE_ARG)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(mask) = mask {
        command.env(HIP_VISIBLE_DEVICES, mask);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("could not start the HIP adapter probe: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while child.try_wait().map_err(|e| e.to_string())?.is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("the HIP adapter probe timed out".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "the HIP adapter probe failed; run larp.exe {PROBE_ARG} for details"
        ));
    }
    parse_adapters(std::str::from_utf8(&output.stdout).map_err(|e| e.to_string())?)
}

fn parse_adapters(output: &str) -> Result<Vec<Adapter>, String> {
    let invalid = || "the HIP adapter probe returned invalid data".to_owned();
    let mut adapters = Vec::new();
    for line in output.lines() {
        let mut fields = line.split('\t');
        let ordinal = fields
            .next()
            .and_then(|v| v.parse().ok())
            .ok_or_else(invalid)?;
        let luid = fields
            .next()
            .and_then(|v| u64::from_str_radix(v, 16).ok())
            .ok_or_else(invalid)?;
        let node_mask = fields
            .next()
            .and_then(|v| u32::from_str_radix(v, 16).ok())
            .ok_or_else(invalid)?;
        if ordinal != adapters.len() as i32 || node_mask == 0 || fields.next().is_some() {
            return Err(invalid());
        }
        adapters.push(Adapter {
            ordinal,
            luid,
            node_mask,
        });
    }
    if adapters.is_empty() {
        return Err("HIP reported no visible GPUs".into());
    }
    Ok(adapters)
}

/// Internal subprocess entry point. Prints ordinal, adapter LUID and node mask.
#[doc(hidden)]
pub fn print_devices() -> Result<(), String> {
    // SAFETY: load the Windows HIP 7 runtime from System32, or from the
    // SDK's absolute path. This short-lived process owns the module.
    let mut hip =
        unsafe { LoadLibraryExW(w!("amdhip64_7.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if hip.is_err()
        && let Some(sdk) = std::env::var_os("HIP_PATH")
    {
        let dll = Path::new(&sdk).join("bin").join("amdhip64_7.dll");
        if dll.is_absolute() {
            let wide = crate::dlss5_runtime::wide(&dll);
            hip = unsafe {
                LoadLibraryExW(
                    PCWSTR(wide.as_ptr()),
                    None,
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
        }
    }
    let hip = hip.map_err(|e| format!("AMD HIP 7 driver (amdhip64_7.dll) did not load: {e}"))?;
    // SAFETY: HIP 7 exports these functions with the signatures below;
    // AMD defines the Windows adapter LUID as an 8-byte output buffer.
    unsafe {
        let count = GetProcAddress(hip, PCSTR(c"hipGetDeviceCount".as_ptr().cast()))
            .ok_or("HIP has no hipGetDeviceCount export")?;
        let luid = GetProcAddress(hip, PCSTR(c"hipDeviceGetLuid".as_ptr().cast()))
            .ok_or("HIP has no hipDeviceGetLuid export")?;
        let count: unsafe extern "C" fn(*mut i32) -> i32 = std::mem::transmute(count);
        let luid: unsafe extern "C" fn(*mut u8, *mut u32, i32) -> i32 = std::mem::transmute(luid);
        let mut total = 0;
        let result = count(&mut total);
        if result != 0 {
            return Err(format!("hipGetDeviceCount failed with code {result}"));
        }
        // Keep the entire diagnostic output small enough for a pipe while the
        // parent waits for completion. Windows supports at most 64 GPU nodes.
        if !(1..=64).contains(&total) {
            return Err(format!("unexpected HIP device count: {total}"));
        }
        for ordinal in 0..total {
            let mut id = [0; 8];
            let mut node = 0;
            let result = luid(id.as_mut_ptr(), &mut node, ordinal);
            if result != 0 || node == 0 {
                return Err(format!(
                    "hipDeviceGetLuid failed for device {ordinal} (code {result}, node mask {node})"
                ));
            }
            println!("{ordinal}\t{:016x}\t{node:x}", u64::from_le_bytes(id));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_the_d3d12_luid_even_when_hip_enumerates_the_igpu_first() {
        let adapters = parse_adapters("0\t12\t1\n1\t34\t1\n").unwrap();
        assert_eq!(matching_ordinal(&adapters, 0x34), Some(1));
        assert!(!first_matches(&adapters, 0x34));
        let filtered = parse_adapters("0\t34\t1\n").unwrap();
        assert!(first_matches(&filtered, 0x34));
    }

    #[test]
    fn refuses_ambiguous_mismatched_and_malformed_adapter_data() {
        let adapters = parse_adapters("0\t34\t1\n1\t34\t1\n").unwrap();
        assert_eq!(matching_ordinal(&adapters, 0x34), None);
        let adapters = parse_adapters("0\t34\t2\n").unwrap();
        assert_eq!(matching_ordinal(&adapters, 0x34), None);
        assert!(parse_adapters("1\t34\t1\n").is_err());
        assert!(parse_adapters("0\t34\t0\n").is_err());
    }
}
