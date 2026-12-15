//! Graphics settings from the Bottles Microsoft 365 recipe: DXVK, the OpenGL wined3d
//! renderer, the Direct3D/Direct2D values and the Wayland driver (wine-prefix-setup).

use std::io::Read;
use std::path::Path;

use ash::{Entry, vk};

use super::redist::Archive;
use super::steps::StepError;
use super::wine::{RegData, Wine};
use crate::core::config::GraphicsDriver;

/// DXVK pinned to the newest release that works in a Soda 11.0-32 prefix (tested on
/// 2026-10-19: D3D11 device creation on Vulkan; see design.md).
pub const DXVK: Archive = Archive {
    file: "dxvk-3.1.1.tar.gz",
    url: "https://github.com/doitsujin/dxvk/releases/download/v3.1.1/dxvk-3.1.1.tar.gz",
    md5: "dfca4e1ee1399ebd365c1b1b919dc78a",
    sha256: "40565b4a724aadc4433fa4e010b4b23916d9b1f1baeee64e17186db94f54e608",
    size: 18_041_512,
};

pub const DXVK_DLLS: &[&str] = &["d3d8", "d3d9", "d3d10core", "d3d11", "dxgi"];

/// Unpack DXVK's `x64` DLLs into system32 and `x32` into syswow64.
pub fn install_dxvk(archive: &Path, wine: &Wine) -> Result<Vec<String>, StepError> {
    let gz = flate2::read::GzDecoder::new(std::fs::File::open(archive)?);
    let mut tar = tar::Archive::new(gz);
    let mut installed = Vec::new();
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let parts: Vec<String> = path.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        // dxvk-<ver>/<x64|x32>/<dll>
        let [_, arch, file] = parts.as_slice() else { continue };
        let Some(stem) = file.strip_suffix(".dll") else { continue };
        if !DXVK_DLLS.contains(&stem) {
            continue;
        }
        let dir = match arch.as_str() {
            "x64" => wine.system32(),
            "x32" => wine.syswow64(),
            _ => continue,
        };
        std::fs::create_dir_all(&dir)?;
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        let target = dir.join(file);
        let _ = std::fs::remove_file(&target);
        std::fs::write(&target, bytes)?;
        installed.push(format!("{arch}/{file}"));
    }
    if installed.len() != DXVK_DLLS.len() * 2 {
        return Err(StepError::msg(format!("the DXVK archive is incomplete (found {})", installed.join(", "))));
    }
    Ok(installed)
}

pub fn dxvk_overrides(available: bool) -> Vec<(String, String, RegData)> {
    DXVK_DLLS
        .iter()
        .map(|d| {
            (
                r"HKEY_CURRENT_USER\Software\Wine\DllOverrides".to_string(),
                (*d).to_string(),
                RegData::Sz(if available { "native" } else { "builtin" }.into()),
            )
        })
        .collect()
}

pub const DIRECT3D_KEY: &str = r"HKEY_CURRENT_USER\Software\Wine\Direct3D";
pub const DIRECT2D_KEY: &str = r"HKEY_CURRENT_USER\Software\Wine\Direct2D";
pub const DRIVERS_KEY: &str = r"HKEY_CURRENT_USER\Software\Wine\Drivers";

pub fn driver_entry(driver: GraphicsDriver) -> (String, String, RegData) {
    let order = match driver {
        GraphicsDriver::NativeWayland => "wayland,x11",
        GraphicsDriver::X11 => "x11",
        GraphicsDriver::Auto => "x11,wayland",
    };
    (DRIVERS_KEY.into(), "Graphics".into(), RegData::Sz(order.into()))
}

/// Keep Bottles' GL settings. The Direct2D value is deleted separately.
pub fn settings(driver: GraphicsDriver) -> Vec<(String, String, RegData)> {
    vec![
        (DIRECT3D_KEY.into(), "renderer".into(), RegData::Sz("gl".into())),
        (DIRECT3D_KEY.into(), "MaxVersionGL".into(), RegData::Dword(0x30002)),
        driver_entry(driver),
    ]
}

/// Check the loader, ICD and graphics queues. A transient Vulkan error must not
/// silently change the prefix to WineD3D.
pub fn vulkan_available() -> Result<bool, StepError> {
    // SAFETY: the loader stays alive until after instance destruction. All device
    // handles come from this instance and all Vulkan calls here are synchronous.
    unsafe {
        let entry = match Entry::load() {
            Ok(entry) => entry,
            Err(ash::LoadingError::LibraryLoadFailure(_)) => return Ok(false),
            Err(e) => return Err(StepError::msg(e)),
        };
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let info = vk::InstanceCreateInfo::default().application_info(&app);
        let instance = match entry.create_instance(&info, None) {
            Ok(instance) => instance,
            Err(vk::Result::ERROR_INCOMPATIBLE_DRIVER) => return Ok(false),
            Err(e) => return Err(StepError::msg(format!("Vulkan initialization failed ({})", e.as_raw()))),
        };
        let available = instance.enumerate_physical_devices().map(|devices| {
            devices.into_iter().any(|d| {
                let props = instance.get_physical_device_properties(d);
                let queues = instance.get_physical_device_queue_family_properties(d);
                supports_dxvk(props.api_version, &queues)
            })
        });
        instance.destroy_instance(None);
        device_detection_result(available)
    }
}

fn device_detection_result(result: Result<bool, vk::Result>) -> Result<bool, StepError> {
    match result {
        // After instance creation, an ICD with no matching GPU can report -3
        // instead of returning an empty device list.
        Err(vk::Result::ERROR_INITIALIZATION_FAILED | vk::Result::ERROR_INCOMPATIBLE_DRIVER) => Ok(false),
        Err(e) => Err(StepError::msg(format!("Vulkan device detection failed ({})", e.as_raw()))),
        Ok(available) => Ok(available),
    }
}

fn supports_dxvk(api: u32, queues: &[ash::vk::QueueFamilyProperties]) -> bool {
    api >= ash::vk::API_VERSION_1_3
        && queues.iter().any(|q| q.queue_count > 0 && q.queue_flags.contains(ash::vk::QueueFlags::GRAPHICS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_matching_vulkan_device_uses_wined3d_but_probe_errors_propagate() {
        for error in [vk::Result::ERROR_INITIALIZATION_FAILED, vk::Result::ERROR_INCOMPATIBLE_DRIVER] {
            assert!(!device_detection_result(Err(error)).unwrap());
        }
        assert!(device_detection_result(Err(vk::Result::ERROR_OUT_OF_HOST_MEMORY)).is_err());
        assert!(device_detection_result(Ok(true)).unwrap());
    }

    #[test]
    fn dxvk_needs_a_vulkan_13_graphics_queue() {
        let mut queue = vk::QueueFamilyProperties { queue_count: 1, queue_flags: vk::QueueFlags::COMPUTE, ..Default::default() };
        assert!(!supports_dxvk(vk::API_VERSION_1_3, &[]));
        assert!(!supports_dxvk(vk::API_VERSION_1_3, &[queue]));
        queue.queue_flags = vk::QueueFlags::GRAPHICS;
        assert!(!supports_dxvk(vk::API_VERSION_1_2, &[queue]));
        assert!(supports_dxvk(vk::API_VERSION_1_3, &[queue]));
    }
}
