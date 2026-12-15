//! Fixes applied after Office setup succeeds, from the Bottles recipe
//! (office-installation: Post-install fixes). Nothing else about licensing is touched.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::detect::OFFICE16;
use super::plans::Plan;
use crate::core::Cancel;
use crate::core::config::Runtime;
use crate::core::proc::OpLog;
use crate::prefix::steps::StepError;
use crate::prefix::wine::{RegData, Wine};

const C2R_DIR: &str = "drive_c/Program Files/Common Files/Microsoft Shared/ClickToRun";
pub const LOCKER: &str = "drive_c/ProgramData/Microsoft/Office/ClickToRunPackageLocker";

/// VS_FIXEDFILEINFO follows the UTF-16 VS_VERSION_INFO key in the PE version resource.
fn file_version(bytes: &[u8]) -> Option<(u32, u32)> {
    let key = b"V\0S\0_\0V\0E\0R\0S\0I\0O\0N\0_\0I\0N\0F\0O\0\0\0";
    let offset = bytes.windows(key.len()).position(|v| v == key)? + key.len();
    let data = bytes.get(offset.next_multiple_of(4)..)?;
    if !data.starts_with(&0xfeef04bdu32.to_le_bytes()) {
        return None;
    }
    Some((u32::from_le_bytes(data.get(8..12)?.try_into().ok()?), u32::from_le_bytes(data.get(12..16)?.try_into().ok()?)))
}

/// Copy `AppvIsvSubsystems64.dll` and `C2R64.dll` from the ClickToRun folder into `Office16`.
pub fn copy_c2r_dlls(prefix: &Path) -> Result<Vec<String>, StepError> {
    let office16 = prefix.join(OFFICE16);
    if !office16.is_dir() {
        return Err(StepError::msg("Office16 folder not found after setup"));
    }
    let src = prefix.join(C2R_DIR);
    let mut copied = Vec::new();
    for dll in ["AppvIsvSubsystems64.dll", "C2R64.dll"] {
        let from = src.join(dll);
        let to = office16.join(dll);
        let source = match std::fs::read(&from) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            unusable => {
                let reason = if unusable.is_err() { "missing" } else { "empty" };
                if std::fs::read(&to).is_ok_and(|bytes| !bytes.is_empty()) {
                    log::warn!("ClickToRun copy of {dll} is {reason}, keeping the Office16 copy");
                    continue;
                }
                return Err(StepError::msg(format!("{dll} is {reason} in ClickToRun and has no usable Office16 copy")));
            }
        };
        if let Ok(installed) = std::fs::read(&to) {
            if source == installed {
                continue;
            }
            let old = file_version(&installed);
            let new = file_version(&source);
            if old.is_some() && new < old {
                log::warn!("keeping newer Office16 copy of {dll} ({old:?}, ClickToRun {new:?})");
                continue;
            }
            log::info!("refreshing {dll} from ClickToRun: {old:?} -> {new:?}");
        }
        let tmp = to.with_extension(format!("dll.{}.tmp", std::process::id()));
        std::fs::write(&tmp, source)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
        std::fs::rename(tmp, &to)?;
        copied.push(dll.to_string());
    }
    Ok(copied)
}

/// `sppc` → `builtin,native`, and `LicensingNext\<ProductID>` = 2.
pub fn registry_fixes(product_id: &str) -> Vec<(String, String, RegData)> {
    vec![
        (r"HKEY_CURRENT_USER\Software\Wine\DllOverrides".into(), "sppc".into(), RegData::Sz("builtin,native".into())),
        (
            r"HKEY_CURRENT_USER\Software\Microsoft\Office\16.0\Common\Licensing\LicensingNext".into(),
            product_id.into(),
            RegData::Dword(2),
        ),
    ]
}

/// Older uninstallers left only the LicensingNext value written by registry_fixes.
/// Never guess a product from the current deployment form or an ambiguous prefix.
pub fn registered_product(prefix: &Path) -> Option<String> {
    let reg = std::fs::read_to_string(prefix.join("user.reg")).ok()?;
    let key = r"[Software\\Microsoft\\Office\\16.0\\Common\\Licensing\\LicensingNext]";
    let mut lines = reg.lines();
    lines.find(|line| line.get(..key.len()).is_some_and(|s| s.eq_ignore_ascii_case(key)))?;
    let mut products = lines.take_while(|line| !line.starts_with('[')).filter_map(|line| {
        let name = line.strip_prefix('"')?.strip_suffix("\"=dword:00000002")?;
        Plan::ALL.into_iter().find(|plan| plan.product_id().eq_ignore_ascii_case(name))
    });
    let plan = products.next()?;
    products.next().is_none().then(|| plan.product_id().to_string())
}

pub fn supports_privacy(product_id: &str) -> bool {
    matches!(product_id, "O365ProPlusRetail" | "O365ProPlusEEANoTeamsRetail")
}

/// Only undo settings that this suite previously enabled.
pub fn runtime_entries(runtime: Runtime, previous: Runtime, product: &str) -> Vec<(String, String, RegData)> {
    let mut entries = Vec::new();
    if runtime.graphics != previous.graphics {
        entries.push(crate::prefix::graphics::driver_entry(runtime.graphics));
    }
    let mut add = |key: &str, value: &str, enabled: bool, was_enabled: bool| {
        if enabled || was_enabled {
            entries.push((key.into(), value.into(), if enabled { RegData::Dword(1) } else { RegData::Delete }));
        }
    };
    add(
        r"HKEY_CURRENT_USER\Software\Microsoft\Office\16.0\Common\Graphics",
        "DisableHardwareAcceleration",
        runtime.disable_hardware_acceleration,
        previous.disable_hardware_acceleration,
    );
    add(
        r"HKEY_CURRENT_USER\Software\Policies\Microsoft\Office\Common\ClientTelemetry",
        "SendTelemetry",
        runtime.required_diagnostics_only && supports_privacy(product),
        previous.required_diagnostics_only,
    );
    entries
}

/// Reset the package locker to 0770 (the launch wrapper does this too, before each start).
pub fn fix_locker(prefix: &Path) -> std::io::Result<()> {
    let locker = prefix.join(LOCKER);
    if locker.exists() {
        std::fs::set_permissions(&locker, std::fs::Permissions::from_mode(0o770))?;
    }
    Ok(())
}

pub fn apply(wine: &Wine, product_id: &str, log: &OpLog, cancel: &Cancel) -> Result<(), StepError> {
    let copied = copy_c2r_dlls(&wine.prefix)?;
    log.line(&format!("copied {} into Office16", copied.join(", ")));
    let mut entries = registry_fixes(product_id);
    entries.push(crate::prefix::graphics::driver_entry(wine.runtime.graphics));
    entries.extend(runtime_entries(wine.runtime, Runtime { graphics: wine.runtime.graphics, ..Runtime::default() }, product_id));
    wine.reg_import(&entries, Some(log), cancel)?;
    fix_locker(&wine.prefix)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_recovery_requires_one_known_licensing_next_product() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("user.reg");
        let key = r"[Software\\Microsoft\\Office\\16.0\\Common\\Licensing\\LicensingNext] 1792418703";
        let word = r#""Home2024Retail"=dword:00000002"#;
        std::fs::write(&path, format!("{key}\n{word}\n[Other]\n{word}")).unwrap();
        assert_eq!(registered_product(tmp.path()).as_deref(), Some("Home2024Retail"));
        std::fs::write(&path, format!("{key}\n{word}\n\"O365ProPlusRetail\"=dword:00000002")).unwrap();
        assert_eq!(registered_product(tmp.path()), None);
        std::fs::write(&path, format!("{key}\n\"Unknown\"=dword:00000002\n[Other]\n{word}")).unwrap();
        assert_eq!(registered_product(tmp.path()), None);
    }

    #[test]
    fn missing_or_empty_click_to_run_source_requires_a_nonempty_office16_copy() {
        for empty_source in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let prefix = tmp.path();
            let c2r = prefix.join(C2R_DIR);
            let office16 = prefix.join(OFFICE16);
            std::fs::create_dir_all(&c2r).unwrap();
            std::fs::create_dir_all(&office16).unwrap();
            std::fs::write(c2r.join("AppvIsvSubsystems64.dll"), b"MZ").unwrap();
            if empty_source {
                std::fs::write(c2r.join("C2R64.dll"), []).unwrap();
            }
            let dll = office16.join("C2R64.dll");
            std::fs::write(&dll, b"MZ installed").unwrap();
            assert_eq!(copy_c2r_dlls(prefix).unwrap(), ["AppvIsvSubsystems64.dll"]);
            assert_eq!(std::fs::read(&dll).unwrap(), b"MZ installed");
            std::fs::write(&dll, []).unwrap();
            assert!(copy_c2r_dlls(prefix).is_err());
            std::fs::remove_file(&dll).unwrap();
            assert!(copy_c2r_dlls(prefix).is_err());
            std::fs::create_dir(&dll).unwrap();
            assert!(copy_c2r_dlls(prefix).is_err());
        }
    }

    #[test]
    fn copies_dlls_on_a_fake_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path();
        let c2r = p.join(C2R_DIR);
        let o16 = p.join("drive_c/Program Files/Microsoft Office/root/Office16");
        std::fs::create_dir_all(&c2r).unwrap();
        std::fs::create_dir_all(&o16).unwrap();
        std::fs::write(o16.join("WINWORD.EXE"), "MZ").unwrap();
        assert!(copy_c2r_dlls(p).is_err(), "missing source DLLs are an error");
        std::fs::write(c2r.join("AppvIsvSubsystems64.dll"), "a").unwrap();
        std::fs::write(c2r.join("C2R64.dll"), "b").unwrap();
        assert_eq!(copy_c2r_dlls(p).unwrap(), ["AppvIsvSubsystems64.dll", "C2R64.dll"]);
        assert_eq!(std::fs::read_to_string(o16.join("C2R64.dll")).unwrap(), "b");
        assert!(copy_c2r_dlls(p).unwrap().is_empty());
        std::fs::write(c2r.join("C2R64.dll"), "c").unwrap();
        assert_eq!(copy_c2r_dlls(p).unwrap(), ["C2R64.dll"]);
        assert_eq!(std::fs::read_to_string(o16.join("C2R64.dll")).unwrap(), "c");
        let locker = p.join(LOCKER);
        std::fs::create_dir_all(&locker).unwrap();
        std::fs::set_permissions(&locker, std::fs::Permissions::from_mode(0o500)).unwrap();
        fix_locker(p).unwrap();
        assert_eq!(locker.metadata().unwrap().permissions().mode() & 0o777, 0o770);
    }

    #[test]
    fn versions_and_optional_policies() {
        let mut bytes: Vec<u8> = "VS_VERSION_INFO\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        bytes.extend([0xfeef04bdu32, 0x10000, 0x100000, 42].into_iter().flat_map(u32::to_le_bytes));
        assert_eq!(file_version(&bytes), Some((0x100000, 42)));
        let off = Runtime::default();
        let on = Runtime { disable_hardware_acceleration: true, required_diagnostics_only: true, ..off };
        assert!(runtime_entries(off, off, "O365ProPlusRetail").is_empty());
        assert_eq!(runtime_entries(on, off, "O365HomePremRetail").len(), 1);
        assert_eq!(runtime_entries(on, off, "O365ProPlusRetail")[1].2, RegData::Dword(1));
        assert!(runtime_entries(off, on, "O365ProPlusRetail").iter().all(|v| v.2 == RegData::Delete));
    }

    #[test]
    fn registry_values() {
        let r = registry_fixes("O365HomePremRetail");
        assert_eq!(r[0].2, RegData::Sz("builtin,native".into()));
        assert!(r[1].0.ends_with(r"Licensing\LicensingNext"));
        assert_eq!((r[1].1.as_str(), &r[1].2), ("O365HomePremRetail", &RegData::Dword(2)));
    }
}
