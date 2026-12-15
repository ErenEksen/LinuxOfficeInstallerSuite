//! The launch command uses the same installed binary as the sign-in bridge. It remains
//! available after the installer is removed and handles paths without shell expansion.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use crate::core::config::{Runtime, write_atomic};
use crate::core::paths::Paths;
use crate::identity::{self, server::SOCKET_ENV};
use crate::office::{
    detect::{App, OFFICE16_WINDOWS},
    postinstall,
};
use crate::prefix::{web, wine::Wine};

pub const NAME: &str = "msoffice-launch";

pub fn install(paths: &Paths) -> io::Result<()> {
    let tmp = paths.bin().join(".launcher.tmp");
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(identity::HELPER_NAME, &tmp)?;
    std::fs::rename(tmp, paths.launch_wrapper())
}

pub fn exists(paths: &Paths) -> bool {
    paths.launch_wrapper().exists()
        && std::fs::read_link(paths.launch_wrapper()).is_ok_and(|p| p == Path::new(identity::HELPER_NAME))
}

/// Replace a legacy shell launcher under the maintenance lock. Recheck for apps
/// that could have started through it during a runner download or self-check.
pub fn upgrade(paths: &Paths, runtime: Runtime) -> io::Result<()> {
    if !exists(paths) {
        crate::office::config_xml::check_architecture(&paths.prefix()).map_err(io::Error::other)?;
        identity::install_helper(paths)?;
        save_runtime(paths, runtime)?;
        install(paths)?;
        crate::core::operation::ensure_idle(paths)?;
    }
    Ok(())
}

/// Keep launch options with Office even if the installer and its UI settings are removed.
pub fn save_runtime(paths: &Paths, runtime: Runtime) -> io::Result<()> {
    write_atomic(&paths.bin().join("runtime.toml"), toml::to_string(&runtime).map_err(io::Error::other)?.as_bytes())
}

pub fn load_runtime(paths: &Paths) -> io::Result<Runtime> {
    match std::fs::read_to_string(paths.bin().join("runtime.toml")) {
        Ok(text) => toml::from_str(&text).map_err(io::Error::other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Runtime::default()),
        Err(e) => Err(e),
    }
}

fn file_arg(arg: &OsString) -> Option<PathBuf> {
    let path = if arg.as_encoded_bytes().starts_with(b"file://") {
        reqwest::Url::parse(arg.to_str()?).ok()?.to_file_path().ok()?
    } else {
        PathBuf::from(arg)
    };
    if path.exists() || (path.is_absolute() && path.parent().is_some_and(|p| p != Path::new("/") && p.is_dir())) {
        return std::path::absolute(path).ok();
    }
    None
}

fn convert_files(wine: &Wine, args: &mut [OsString]) -> io::Result<()> {
    let files: Vec<_> = args.iter().enumerate().filter_map(|(i, a)| file_arg(a).map(|p| (i, p))).collect();
    if files.is_empty() {
        return Ok(());
    }
    let out = wine.wine(["winepath", "-w", "-0", "--"]).command().args(files.iter().map(|(_, p)| p)).output()?;
    let paths: Vec<_> = out.stdout.split(|b| *b == 0).collect();
    if !out.status.success()
        || paths.len() != files.len() + 1
        || !paths.last().unwrap().is_empty()
        || paths[..files.len()].iter().any(|p| p.is_empty())
    {
        return Err(io::Error::other("winepath could not convert the selected files"));
    }
    for ((i, _), p) in files.into_iter().zip(paths) {
        args[i] = OsString::from_vec(p.to_vec());
    }
    Ok(())
}

pub fn eagle_supported(runner: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    if !runner.join("bin/eagle").metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) {
        return false;
    }
    let Ok(data) = std::fs::read(runner.join("share/eagle/providers.json")) else { return false };
    let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(&data) else { return false };
    manifest["tracing"] == 1
        && ["winrt", "dwrite", "com", "wait"].iter().all(|profile| {
            manifest["profiles"][profile]
                .as_array()
                .is_some_and(|arches| ["32", "64"].iter().all(|a| arches.iter().any(|v| v == a)))
        })
}

fn office_command(wine: &Wine, paths: &Paths, app: App) -> io::Result<Command> {
    let mut cmd = if wine.runtime.eagle_tracing && eagle_supported(&wine.runner) {
        let mut cmd = wine.tool("eagle").command();
        cmd.args(["trace", "--wine"])
            .arg(wine.bin("wine"))
            .arg("--prefix")
            .arg(&wine.prefix)
            .arg("--logs")
            .arg(wine.prefix.join("logs/runs"))
            .arg("--cwd")
            .arg(std::env::current_dir()?)
            .arg("--");
        cmd
    } else {
        wine.tool("wine").command()
    };
    // Never pass browser flags to the identity bridge, the browser, winepath or setup.
    if !wine.runtime.sandbox_webview2 && web::webview2_installed(wine) {
        cmd.env("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", "--no-sandbox");
    }
    if wine.runtime.wine_diagnostics {
        std::fs::create_dir_all(paths.logs())?;
        let log = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(paths.logs().join("wine.log"))?;
        cmd.stderr(log);
    }
    cmd.arg(format!(r"{OFFICE16_WINDOWS}\{}", app.exe()));
    Ok(cmd)
}

pub fn run(paths: &Paths, args: &[OsString]) -> io::Result<ExitCode> {
    let Some(app) = args.first().and_then(|a| a.to_str()).and_then(App::from_id) else {
        return Err(io::Error::other("usage: msoffice-launch <app> [FILE...]"));
    };
    let _guard = crate::core::operation::launch(paths)?;
    let tag = crate::runner::active::active(paths).ok_or_else(|| io::Error::other("No active Wine runner"))?;
    crate::runner::check_glibc(&tag)?;
    let runtime = load_runtime(paths)?;
    let wine = Wine::new(paths.runner(&tag), paths.prefix()).with_runtime(runtime);
    postinstall::copy_c2r_dlls(&wine.prefix).map_err(io::Error::other)?;
    postinstall::fix_locker(&wine.prefix)?;
    let mut files = args[1..].to_vec();
    convert_files(&wine, &mut files)?;
    let mut cmd = office_command(&wine, paths, app)?;
    if std::env::var_os(SOCKET_ENV).is_none_or(|s| s.is_empty())
        && let Ok(out) = Command::new(identity::helper_path(paths)).arg("ensure").output()
        && out.status.success()
    {
        cmd.env(SOCKET_ENV, String::from_utf8_lossy(&out.stdout).trim());
    }
    let status = cmd.args(files).status()?;
    Ok(ExitCode::from(status.code().unwrap_or(1) as u8))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn converts_files_in_one_nul_delimited_batch() {
        let tmp = tempfile::tempdir().unwrap();
        let p = Paths::for_home(tmp.path());
        let w = Wine::new(p.runner("fake"), p.prefix());
        std::fs::create_dir_all(w.runner.join("bin")).unwrap();
        std::fs::create_dir_all(&w.prefix).unwrap();
        std::fs::write(
            w.bin("wine"),
            r#"#!/bin/sh
[ "$1 $2 $3 $4" = "winepath -w -0 --" ] || exit 1
echo batch >> "$WINEPREFIX/calls"
shift 4
printf 'Z:%s\000' "$@"
"#,
        )
        .unwrap();
        std::fs::set_permissions(w.bin("wine"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let doc = tmp.path().join("Öğrenci 'adı' $喵\n*.docx");
        let other = tmp.path().join("new #1 & 2.xlsx");
        let uri = reqwest::Url::from_file_path(&other).unwrap();
        let mut args = vec![doc.clone().into_os_string(), "/safe".into(), uri.as_str().into()];
        convert_files(&w, &mut args).unwrap();
        assert_eq!(
            args,
            [OsString::from(format!("Z:{}", doc.display())), "/safe".into(), format!("Z:{}", other.display()).into()]
        );
        assert_eq!(std::fs::read_to_string(w.prefix.join("calls")).unwrap(), "batch\n");
    }

    #[test]
    fn diagnostics_are_opt_in_and_eagle_requires_the_runner_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let p = Paths::for_home(tmp.path());
        p.ensure_layout().unwrap();
        let mut w = Wine::new(p.runner("fake"), p.prefix());
        let ordinary = office_command(&w, &p, App::Word).unwrap();
        assert!(ordinary.get_envs().any(|(k, v)| k == "WINEDEBUG" && v.is_some_and(|s| s == "-all")));
        assert_eq!(ordinary.get_program(), w.bin("wine").as_os_str());
        w.runtime.eagle_tracing = true;
        w.runtime.wine_diagnostics = true;
        std::fs::create_dir_all(w.runner.join("bin")).unwrap();
        std::fs::write(w.bin("eagle"), []).unwrap();
        std::fs::set_permissions(w.bin("eagle"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!eagle_supported(&w.runner));
        let dir = w.runner.join("share/eagle");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("providers.json"),
            r#"{"tracing":1,"profiles":{"winrt":["32","64"],"dwrite":["32","64"],"com":["32","64"],"wait":["32","64"]}}"#,
        )
        .unwrap();
        let cmd = office_command(&w, &p, App::Excel).unwrap();
        assert_eq!(cmd.get_program(), w.bin("eagle").as_os_str());
        let mut args = cmd.get_args();
        assert_eq!(args.next().unwrap(), "trace");
        assert!(args.any(|arg| arg == "--logs"));
        assert_eq!(args.next().unwrap(), w.prefix.join("logs/runs").as_os_str());
        assert_eq!(args.last().unwrap(), r"C:\Program Files\Microsoft Office\root\Office16\EXCEL.EXE");
        assert_eq!(p.logs().join("wine.log").metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn webview_exception_is_local_and_can_be_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let p = Paths::for_home(tmp.path());
        let mut w = Wine::new(p.runner("fake"), p.prefix());
        let flags = |w: &Wine| {
            office_command(w, &p, App::Word)
                .unwrap()
                .get_envs()
                .any(|(k, v)| k == "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS" && v.is_some_and(|s| s == "--no-sandbox"))
        };
        assert!(!flags(&w));
        let dir = w.drive_c().join("Program Files (x86)/Microsoft/EdgeWebView/Application/1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("msedgewebview2.exe"), []).unwrap();
        assert!(flags(&w));
        assert!(!w.tool("wine").env.iter().any(|(k, _)| k == "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS"));
        w.runtime.sandbox_webview2 = true;
        assert!(!flags(&w));
    }
}
