//! Rust <-> Slint bridge (design D2): pushes state into the `AppState` global, wires its
//! callbacks, and runs long operations on worker threads that report back through
//! `upgrade_in_event_loop`.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use slint::{ComponentHandle, Image, ModelRc, SharedString, VecModel, Weak};

use crate::core::config::{Config, GraphicsDriver, Runtime, SharedConfig, ThemePref};
use crate::core::paths::Paths;
use crate::core::proc::OpLog;
use crate::core::{Cancel, selfinstall};
use crate::deps::{self, DepReport, install::RepoStatus, os_release::SupportLevel};
use crate::desktop;
use crate::office::config_xml::{self, DeploymentConfig, DisplayLevel, OfficeApp};
use crate::office::detect::{self, App};
use crate::office::pipeline::{self, Event, Options, Outcome, Stage, Status};
use crate::office::plans::{Channel, PLAN_WARNING, Plan};
use crate::runner::{self, active, github};
use crate::{AppChoice, AppState, AppWindow, OfficeAppRow, Page, ReleaseRow, RunnerRow, StageRow, Theme, ThemeMode};

const LOG_LINES: usize = 400;

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn home_relative(paths: &Paths, p: &Path) -> String {
    match p.strip_prefix(&paths.home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    }
}

/// Open a file or folder with the desktop's default handler, detached.
fn open_path(p: &str) {
    use std::os::unix::process::CommandExt;
    let _ = std::process::Command::new("xdg-open")
        .arg(p)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn();
}

#[derive(Clone)]
struct Ctx {
    paths: Paths,
    config: SharedConfig,
    weak: Weak<AppWindow>,
    cancel: Arc<Mutex<Option<Cancel>>>,
}

impl Ctx {
    fn busy(&self) -> bool {
        self.weak.upgrade().is_none_or(|w| w.global::<AppState>().get_busy())
    }

    fn begin_maintenance(&self) -> bool {
        let Some(w) = self.weak.upgrade() else { return false };
        let s = w.global::<AppState>();
        if s.get_busy() {
            return false;
        }
        s.set_maintaining(true);
        true
    }

    /// Run `f` on the UI thread with the window (no-op if it is gone).
    fn ui(&self, f: impl FnOnce(&AppWindow) + Send + 'static) {
        let _ = self.weak.upgrade_in_event_loop(move |w| f(&w));
    }
}

/// Restore the retained installation before populating the settings, apps and runners pages.
fn restore_kept_office(paths: &Paths, cfg: &mut Config) {
    if cfg.install.office_installed || detect::office16_dir(&paths.prefix()).is_none() {
        return;
    }
    let product = crate::prefix::steps::State::load(&paths.prefix_state()).product_id;
    if product.is_none() && !paths.launch_wrapper().exists() {
        return;
    }
    cfg.install.office_installed = true;
    cfg.install.product_id = product.or_else(|| crate::office::postinstall::registered_product(&paths.prefix()));
    match desktop::launcher::load_runtime(paths) {
        Ok(runtime) => cfg.runtime = runtime,
        Err(e) => log::warn!("Could not restore Office launch settings: {e}"),
    }
}

/// Wire everything up. Called once on the UI thread before `run()`.
pub fn setup(window: &AppWindow, paths: Paths, mut config: Config, notice: Option<String>) {
    restore_kept_office(&paths, &mut config);
    let ctx = Ctx {
        paths: paths.clone(),
        config: SharedConfig::new(config, paths.config_file()),
        weak: window.as_weak(),
        cancel: Arc::new(Mutex::new(None)),
    };
    let state = window.global::<AppState>();
    state.set_version(ss(env!("CARGO_PKG_VERSION")));
    state.set_notice(ss(notice.unwrap_or_default()));
    state.set_logs_dir(ss(home_relative(&paths, &paths.logs())));
    let cfg = ctx.config.get();
    apply_theme(window, cfg.theme);
    state.set_default_handlers(cfg.default_handlers);
    state.set_office_scales(model(crate::prefix::display::labels().into_iter().map(ss).collect()));
    state.set_office_scale_index(
        crate::prefix::display::index_of(cfg.office_dpi.unwrap_or(crate::prefix::display::DEFAULT_DPI)) as i32
    );
    state.set_office_installed(cfg.install.office_installed);
    state.set_save_path(ss(paths.home.join("Configuration.xml").to_string_lossy()));
    let exe = std::env::current_exe().unwrap_or_default();
    state.set_offer_self_install(!cfg.install.self_install_dismissed && !selfinstall::is_installed_copy(&paths, &exe));
    if std::env::var_os("LOIS_GALLERY").is_some() {
        state.set_page(Page::Gallery);
    }
    state.set_stages(model(Stage::ALL.iter().map(|s| StageRow { title: ss(s.title()), status: 0, detail: ss("") }).collect()));
    push_form(window, &ctx);
    refresh_apps(window, &ctx);
    refresh_runners(window, &ctx);
    start_deps_check(&ctx);

    wire_close(window);
    super::chrome::wire(window);
    wire_misc(window, &ctx);
    wire_form(window, &ctx);
    wire_deps(window, &ctx);
    wire_install(window, &ctx);
    wire_apps(window, &ctx);
    wire_runners(window, &ctx);
    wire_settings(window, &ctx);
}

fn wire_close(window: &AppWindow) {
    // Closing the window during an install asks to cancel first, so no Wine process of the
    // prefix is left running without the app.
    let weak = window.as_weak();
    window.window().on_close_requested(move || match weak.upgrade() {
        Some(w) if w.global::<AppState>().get_installing() => {
            w.global::<AppState>().set_dialog(ss("cancel-install"));
            slint::CloseRequestResponse::KeepWindowShown
        }
        Some(w) if w.global::<AppState>().get_busy() => {
            w.global::<AppState>().set_close_message(ss("Wait for the current operation to finish before closing this window."));
            slint::CloseRequestResponse::KeepWindowShown
        }
        _ => slint::CloseRequestResponse::HideWindow,
    });
}

// ---------------------------------------------------------------- theme & misc

fn apply_theme(w: &AppWindow, t: ThemePref) {
    let (mode, idx) = match t {
        ThemePref::System => (ThemeMode::System, 0),
        ThemePref::Light => (ThemeMode::Light, 1),
        ThemePref::Dark => (ThemeMode::Dark, 2),
    };
    w.global::<Theme>().set_mode(mode);
    w.global::<AppState>().set_theme_index(idx);
}

fn wire_misc(w: &AppWindow, ctx: &Ctx) {
    let state = w.global::<AppState>();
    state.on_open_path(|p| open_path(&p));
    let c = ctx.clone();
    state.on_open_logs(move || {
        let _ = std::fs::create_dir_all(c.paths.logs());
        open_path(&c.paths.logs().to_string_lossy());
    });
    let weak = w.as_weak();
    state.on_dismiss_notice(move || {
        if let Some(w) = weak.upgrade() {
            w.global::<AppState>().set_notice(ss(""));
        }
    });
    let c = ctx.clone();
    state.on_dismiss_self_install(move || {
        c.config.update(|cfg| cfg.install.self_install_dismissed = true);
        c.ui(|w| w.global::<AppState>().set_offer_self_install(false));
    });
    let c = ctx.clone();
    state.on_self_install(move || {
        if c.busy() {
            return;
        }
        let exe = std::env::current_exe().unwrap_or_default();
        let result = selfinstall::install(&c.paths, &exe);
        c.ui(move |w| {
            let s = w.global::<AppState>();
            match result {
                Ok(()) => {
                    s.set_offer_self_install(false);
                    s.set_settings_message(ss(
                        "Linux Office Installer Suite is installed for this user and is in your application menu.",
                    ));
                    s.set_page(Page::Settings);
                }
                Err(e) => s.set_self_install_message(ss(format!("Could not install: {e}"))),
            }
        });
    });
}

// ---------------------------------------------------------------- deployment form

fn push_form(w: &AppWindow, ctx: &Ctx) {
    let d = ctx.config.get().deployment;
    let s = w.global::<AppState>();
    s.set_plans(model(Plan::ALL.iter().map(|p| ss(p.label())).collect()));
    s.set_plan_index(Plan::ALL.iter().position(|p| *p == d.plan).unwrap_or(0) as i32);
    s.set_plan_warning(ss(PLAN_WARNING));
    push_runtime(w, &ctx.config.get());
    s.set_channels(model(Channel::ALL.iter().map(|c| ss(c.odt_name())).collect()));
    let ch = d.plan.effective_channel(d.channel);
    s.set_channel_index(Channel::ALL.iter().position(|c| *c == ch).unwrap_or(0) as i32);
    s.set_channel_editable(d.plan.channel_editable());
    s.set_apps(model(OfficeApp::ALL.iter().map(|a| AppChoice { label: ss(a.label()), checked: d.includes(*a) }).collect()));
    s.set_match_os(d.match_os);
    s.set_languages(ss(d.languages.join(", ")));
    s.set_updates_enabled(d.updates_enabled);
    s.set_display_full(d.display_level == DisplayLevel::Full);
    s.set_logging(d.logging);
    push_derived(w, ctx, &d);
}

/// XML preview and architecture check; never touches editable fields.
fn push_derived(w: &AppWindow, ctx: &Ctx, d: &DeploymentConfig) {
    let s = w.global::<AppState>();
    s.set_xml_preview(ss(d.render()));
    let err = config_xml::check_architecture(&ctx.paths.prefix()).err();
    s.set_arch_error(ss(err.unwrap_or_default()));
}

fn wire_form(w: &AppWindow, ctx: &Ctx) {
    let state = w.global::<AppState>();
    let update = {
        let ctx = ctx.clone();
        move |full: bool, f: Box<dyn FnOnce(&mut DeploymentConfig)>| {
            let d = ctx.config.update(|c| {
                f(&mut c.deployment);
                c.deployment.channel = c.deployment.plan.effective_channel(c.deployment.channel);
                c.deployment.clone()
            });
            if let Some(w) = ctx.weak.upgrade() {
                if full { push_form(&w, &ctx) } else { push_derived(&w, &ctx, &d) }
            }
        }
    };
    let u = update.clone();
    state.on_set_plan(move |i| u(true, Box::new(move |d| d.plan = Plan::ALL[i.clamp(0, 8) as usize])));
    let u = update.clone();
    state.on_set_channel(move |i| u(true, Box::new(move |d| d.channel = Channel::ALL[i.clamp(0, 2) as usize])));
    let u = update.clone();
    state.on_set_app(move |i, on| u(true, Box::new(move |d| d.set_app(OfficeApp::ALL[i as usize], on))));
    let u = update.clone();
    let weak = w.as_weak();
    state.on_form_changed(move || {
        let Some(w) = weak.upgrade() else { return };
        let s = w.global::<AppState>();
        let (match_os, langs, upd, full, logging) =
            (s.get_match_os(), s.get_languages(), s.get_updates_enabled(), s.get_display_full(), s.get_logging());
        u(
            false,
            Box::new(move |d| {
                d.match_os = match_os;
                d.languages = langs.split(',').map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
                d.updates_enabled = upd;
                d.display_level = if full { DisplayLevel::Full } else { DisplayLevel::None };
                d.logging = logging;
            }),
        );
    });
    let c = ctx.clone();
    state.on_save_xml(move || {
        let Some(w) = c.weak.upgrade() else { return };
        let s = w.global::<AppState>();
        let raw = s.get_save_path().to_string();
        let path = match raw.strip_prefix("~/") {
            Some(rest) => c.paths.home.join(rest),
            None => PathBuf::from(&raw),
        };
        let xml = c.config.get().deployment.render();
        let msg = match crate::core::config::write_atomic(&path, xml.as_bytes()) {
            Ok(()) => format!("Saved to {}", path.display()),
            Err(e) => format!("Could not save: {e}"),
        };
        s.set_save_result(ss(msg));
    });
}

// ---------------------------------------------------------------- dependencies

fn push_deps(w: &AppWindow, r: &DepReport) {
    let s = w.global::<AppState>();
    s.set_deps_checked(true);
    s.set_deps_busy(false);
    s.set_deps_ready(r.ready());
    s.set_distro_name(ss(&r.os.pretty_name));
    let level = r.family().support();
    s.set_support_level(ss(level.label()));
    s.set_support_untested(level == SupportLevel::Untested);
    let mut expl = r.support_explanation().to_string();
    if level == SupportLevel::Untested {
        expl.push(' ');
        expl.push_str(deps::maps::UNTESTED_NOTE);
    }
    s.set_support_explanation(ss(expl));
    s.set_deps_missing(model(r.missing.iter().map(|m| ss(m.line())).collect()));
    s.set_deps_undetected(r.undetected.is_some());
    s.set_deps_undetected_title(ss(r.undetected.map(|u| u.title()).unwrap_or_default()));
    s.set_deps_undetected_message(ss(r.undetected.map(|u| u.message()).unwrap_or_default()));
    s.set_deps_copy_text(ss(r.copy_text()));
    let pkgs = r.packages();
    s.set_deps_packages(ss(pkgs.join(" ")));
    s.set_deps_command(ss(deps::install::install_command(r.family(), &pkgs)
        .map(|c| deps::install::copyable_command(&c))
        .unwrap_or_default()));
    s.set_repo_instructions(ss(match &r.repo {
        RepoStatus::Disabled { instructions } if !r.ready() => instructions.clone(),
        _ => String::new(),
    }));
    s.set_deps_can_auto_install(r.can_auto_install());
}

fn start_deps_check(ctx: &Ctx) {
    let c = ctx.clone();
    c.ui(|w| w.global::<AppState>().set_deps_busy(true));
    std::thread::spawn(move || {
        let report = deps::check();
        c.ui(move |w| push_deps(w, &report));
    });
}

fn wire_deps(w: &AppWindow, ctx: &Ctx) {
    let state = w.global::<AppState>();
    let c = ctx.clone();
    state.on_check_deps(move || start_deps_check(&c));
    let c = ctx.clone();
    state.on_install_packages(move || {
        if !c.begin_maintenance() {
            return;
        }
        let c = c.clone();
        c.ui(|w| {
            let s = w.global::<AppState>();
            s.set_deps_busy(true);
            s.set_deps_error(ss(""));
        });
        std::thread::spawn(move || {
            let report = deps::check();
            let result = OpLog::create(&c.paths.logs(), "deps-install").map_err(|e| e.to_string()).and_then(|log| {
                deps::install::run_install(report.family(), &report.packages(), &log, &mut |_, _| {}, &Cancel::new())
                    .map_err(|e| format!("{e}\nLog: {}", log.path().display()))
            });
            let after = deps::check();
            c.ui(move |w| {
                w.global::<AppState>().set_maintaining(false);
                push_deps(w, &after);
                if let Err(e) = result {
                    w.global::<AppState>().set_deps_error(ss(e));
                }
            });
        });
    });
}

// ---------------------------------------------------------------- install pipeline

#[derive(Default)]
struct Pending {
    statuses: Vec<(i32, String)>,
    progress: Option<f32>,
    detail: String,
    log: VecDeque<String>,
    log_dirty: bool,
    scheduled: bool,
}

fn status_code(s: Status) -> i32 {
    match s {
        Status::Pending => 0,
        Status::Running => 1,
        Status::Done => 2,
        Status::Failed => 3,
        Status::Cancelled => 4,
    }
}

fn flush(w: &AppWindow, pending: &Mutex<Pending>) {
    let mut p = pending.lock().unwrap();
    p.scheduled = false;
    let s = w.global::<AppState>();
    s.set_stages(model(
        Stage::ALL
            .iter()
            .zip(&p.statuses)
            .map(|(st, (code, detail))| StageRow { title: ss(st.title()), status: *code, detail: ss(detail) })
            .collect(),
    ));
    s.set_stage_indeterminate(p.progress.is_none());
    s.set_stage_progress(p.progress.unwrap_or(0.0));
    s.set_stage_detail(ss(&p.detail));
    if p.log_dirty {
        p.log_dirty = false;
        let text: Vec<&str> = p.log.iter().map(String::as_str).collect();
        s.set_log_text(ss(text.join("\n")));
    }
}

fn start_install(ctx: &Ctx, install_deps: bool, repair: bool) {
    let Some(w) = ctx.weak.upgrade() else { return };
    let s = w.global::<AppState>();
    if s.get_busy() {
        return;
    }
    s.set_installing(true);
    s.set_install_ever_started(true);
    s.set_result_kind(0);
    s.set_log_text(ss(""));
    s.set_page(Page::Progress);
    let cancel = Cancel::new();
    *ctx.cancel.lock().unwrap() = Some(cancel.clone());
    let cfg = ctx.config.get();
    let opts = Options {
        deployment: cfg.deployment.clone(),
        install_deps,
        default_handlers: cfg.default_handlers,
        office_dpi: cfg.office_dpi,
        repair,
    };
    let c = ctx.clone();
    std::thread::spawn(move || {
        let pending =
            Arc::new(Mutex::new(Pending { statuses: vec![(0, String::new()); Stage::ALL.len()], ..Default::default() }));
        let mut current = 0usize;
        let mut emit = |e: Event| {
            let mut p = pending.lock().unwrap();
            match e {
                Event::Stage(stage, st) => {
                    current = stage.index();
                    p.statuses[current].0 = status_code(st);
                    if st == Status::Running {
                        p.detail.clear();
                        p.statuses[current].1.clear();
                    }
                }
                Event::Progress(f) => p.progress = f,
                Event::Detail(d) => {
                    p.statuses[current].1 = d.clone();
                    p.detail = d;
                }
                Event::Line(l) => {
                    if p.log.len() >= LOG_LINES {
                        p.log.pop_front();
                    }
                    // Click-to-Run logs are tab-separated; show tabs as spaces, drop other controls.
                    let clean: String = l.chars().map(|c| if c == '\t' { ' ' } else { c }).filter(|c| !c.is_control()).collect();
                    p.log.push_back(clean);
                    p.log_dirty = true;
                }
            }
            if !p.scheduled {
                p.scheduled = true;
                let pend = pending.clone();
                c.ui(move |w| flush(w, &pend));
            }
        };
        let outcome = pipeline::run_install(&c.paths, &c.config, &opts, &cancel, &mut emit);
        let pend = pending.clone();
        let c2 = c.clone();
        c.ui(move |w| {
            flush(w, &pend);
            finish_install(w, &c2, outcome);
        });
    });
}

fn finish_install(w: &AppWindow, ctx: &Ctx, outcome: Outcome) {
    *ctx.cancel.lock().unwrap() = None;
    let s = w.global::<AppState>();
    s.set_installing(false);
    match outcome {
        Outcome::Success { log, generic_icons, warnings, .. } => {
            s.set_result_message(ss(warnings.join("\n")));
            s.set_result_kind(1);
            s.set_result_log(ss(log.to_string_lossy()));
            if !generic_icons.is_empty() {
                s.set_apps_message(ss(format!(
                    "No icon could be extracted for {}; a generic icon is used.",
                    generic_icons.iter().map(|a| a.name()).collect::<Vec<_>>().join(", ")
                )));
            }
        }
        Outcome::Failed { stage, message, exit_code, log, setup_log } => {
            s.set_result_kind(2);
            s.set_result_title(ss(format!("{} failed", stage.title())));
            let mut m = message;
            if let Some(code) = exit_code {
                m.push_str(&format!("\nExit code: {code}"));
            }
            if let Some(sl) = setup_log {
                m.push_str(&format!("\nSetup log: {}", sl.display()));
            }
            m.push_str(&format!("\nLog: {}", log.display()));
            s.set_result_message(ss(m));
            s.set_result_log(ss(log.to_string_lossy()));
        }
        Outcome::Cancelled { stage, log } => {
            s.set_result_kind(3);
            s.set_result_message(ss(format!("Stopped during \"{}\". Completed steps are kept.", stage.title())));
            s.set_result_log(ss(log.to_string_lossy()));
        }
    }
    s.set_office_installed(ctx.config.get().install.office_installed);
    push_runtime(w, &ctx.config.get());
    refresh_apps(w, ctx);
    refresh_runners(w, ctx);
    push_derived(w, ctx, &ctx.config.get().deployment);
    start_deps_check(ctx);
}

fn wire_install(w: &AppWindow, ctx: &Ctx) {
    let state = w.global::<AppState>();
    let c = ctx.clone();
    state.on_start_install(move || start_install(&c, false, false));
    let c = ctx.clone();
    state.on_confirm_install_with_packages(move || start_install(&c, true, false));
    let c = ctx.clone();
    state.on_repair_office(move || start_install(&c, false, true));
    let c = ctx.clone();
    state.on_cancel_install(move || {
        if let Some(cancel) = c.cancel.lock().unwrap().as_ref() {
            cancel.cancel();
        }
    });
}

// ---------------------------------------------------------------- Office apps

fn app_icon(paths: &Paths, app: App) -> Image {
    let p = paths.icons_hicolor().join(format!("48x48/apps/{}.png", desktop::entries::icon_name(app)));
    Image::load_from_path(&p).unwrap_or_default()
}

/// Whether an existing installation lacks parts added in later versions: prefix steps
/// (such as the web components for sign-in), the sign-in helper or the current launcher.
fn needs_repair(paths: &Paths, office_installed: bool) -> bool {
    let launcher_current = desktop::launcher::exists(paths);
    office_installed
        && (!crate::prefix::setup_complete(paths) || !crate::identity::helper_path(paths).exists() || !launcher_current)
}

fn refresh_apps(w: &AppWindow, ctx: &Ctx) {
    w.global::<AppState>().set_graphics_fallback(crate::prefix::steps::State::load(&ctx.paths.prefix_state()).is_done("wined3d"));
    w.global::<AppState>().set_office_needs_repair(needs_repair(&ctx.paths, ctx.config.get().install.office_installed));
    let apps = detect::detect(&ctx.paths.prefix());
    w.global::<AppState>().set_office_apps(model(
        apps.iter()
            .map(|a| OfficeAppRow { id: ss(a.id()), name: ss(a.name()), exe: ss(a.exe()), icon: app_icon(&ctx.paths, *a) })
            .collect(),
    ));
}

fn wire_apps(w: &AppWindow, ctx: &Ctx) {
    let state = w.global::<AppState>();
    let c = ctx.clone();
    state.on_refresh_apps(move || {
        if let Some(w) = c.weak.upgrade() {
            refresh_apps(&w, &c);
        }
    });
    let c = ctx.clone();
    state.on_launch_app(move |id| {
        if c.busy() {
            return;
        }
        let Some(app) = App::from_id(&id) else { return };
        let msg = if !desktop::launcher::exists(&c.paths) {
            "The launcher is missing. Use Recreate launcher first.".to_string()
        } else {
            match desktop::launch(&c.paths, app, &[]) {
                Ok(()) => format!("Starting {}…", app.name()),
                Err(e) => format!("Could not start {}: {e}", app.name()),
            }
        };
        c.ui(move |w| w.global::<AppState>().set_apps_message(ss(msg)));
    });
    let c = ctx.clone();
    state.on_stop_office_apps(move || {
        let runner = c.paths.active_runner_link();
        if !runner.join("bin/wineserver").exists() {
            c.ui(|w| w.global::<AppState>().set_apps_message(ss("No active Wine runner, so no Office apps can be running.")));
            return;
        }
        if !c.begin_maintenance() {
            return;
        }
        c.ui(|w| w.global::<AppState>().set_apps_message(ss("Stopping all Office apps…")));
        let c = c.clone();
        std::thread::spawn(move || {
            let result = crate::core::operation::launch(&c.paths).map(|_guard| {
                crate::prefix::wine::Wine::new(runner, c.paths.prefix()).kill_all();
            });
            c.ui(move |w| {
                let s = w.global::<AppState>();
                s.set_maintaining(false);
                s.set_apps_message(ss(result
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "All Office apps were stopped.".into())));
            });
        });
    });
    let c = ctx.clone();
    state.on_recreate_launcher(move |id| {
        if c.busy() {
            return;
        }
        let Some(app) = App::from_id(&id) else { return };
        let msg = match desktop::recreate_launcher(&c.paths, app, &Cancel::new()) {
            Ok(()) => format!("The launcher for {} was written again.", app.name()),
            Err(e) => format!("Could not write the launcher: {e}"),
        };
        let c2 = c.clone();
        c.ui(move |w| {
            w.global::<AppState>().set_apps_message(ss(msg));
            refresh_apps(w, &c2);
        });
    });
    let c = ctx.clone();
    state.on_uninstall_office(move |delete_prefix| {
        if !c.begin_maintenance() {
            return;
        }
        let c = c.clone();
        std::thread::spawn(move || {
            let msg = match crate::office::uninstall_office(&c.paths, &c.config, delete_prefix) {
                Ok(()) if delete_prefix => "Office was uninstalled and the prefix deleted.".to_string(),
                Ok(()) => "The Office launchers were removed. The prefix was kept.".to_string(),
                Err(e) => format!("Uninstall failed: {e}"),
            };
            let c2 = c.clone();
            c.ui(move |w| {
                let s = w.global::<AppState>();
                s.set_maintaining(false);
                s.set_apps_message(ss(msg));
                s.set_office_installed(c2.config.get().install.office_installed);
                push_runtime(w, &c2.config.get());
                refresh_runners(w, &c2);
                refresh_apps(w, &c2);
                push_derived(w, &c2, &c2.config.get().deployment);
            });
        });
    });
}

// ---------------------------------------------------------------- Wine runtimes

fn refresh_runners(w: &AppWindow, ctx: &Ctx) {
    let mut cfg = ctx.config.get();
    let act = active::reconcile(&ctx.paths, &mut cfg);
    if cfg.active_runner != ctx.config.get().active_runner {
        let a = cfg.active_runner.clone();
        ctx.config.update(|c| c.active_runner = a);
    }
    let state = w.global::<AppState>();
    state.set_default_runner(ss(github::DEFAULT_RUNNER));
    state.set_offer_upgrade(cfg.install.office_installed && runner::upgrade_available(act.as_deref()));
    state.set_supports_eagle(desktop::launcher::eagle_supported(&ctx.paths.active_runner_link()));
    state.set_runners(model(
        active::installed(&ctx.paths)
            .into_iter()
            .map(|tag| {
                let supported = crate::runner::supports_office(&tag);
                let location = home_relative(&ctx.paths, &ctx.paths.runner(&tag));
                let mut subtitle = if act.as_deref() == Some(tag.as_str()) { format!("Active · {location}") } else { location };
                if !supported {
                    subtitle.push_str(&format!(" · {}", crate::runner::TOO_OLD));
                }
                RunnerRow { subtitle: ss(subtitle), active: act.as_deref() == Some(tag.as_str()), supported, tag: ss(tag) }
            })
            .collect(),
    ));
}

fn wire_runners(w: &AppWindow, ctx: &Ctx) {
    let state = w.global::<AppState>();
    let releases: Arc<Mutex<Vec<github::Release>>> = Arc::default();
    let c = ctx.clone();
    state.on_refresh_runners(move || {
        if let Some(w) = c.weak.upgrade() {
            refresh_runners(&w, &c);
        }
    });
    let c = ctx.clone();
    let rel = releases.clone();
    state.on_load_releases(move || {
        let (c, rel) = (c.clone(), rel.clone());
        c.ui(|w| {
            let s = w.global::<AppState>();
            s.set_releases_loading(true);
            s.set_releases_error(ss(""));
        });
        std::thread::spawn(move || {
            let result = github::fetch_releases(&crate::core::download::http_client(), github::API_URL);
            let installed = active::installed(&c.paths);
            c.ui(move |w| {
                let s = w.global::<AppState>();
                s.set_releases_loading(false);
                match result {
                    Ok(list) => {
                        s.set_releases(model(
                            list.iter()
                                .map(|r| ReleaseRow {
                                    tag: ss(&r.tag),
                                    subtitle: ss(format!(
                                        "{}{}{}{}",
                                        r.date,
                                        if r.prerelease { " · Prerelease" } else { "" },
                                        if r.sums_url.is_none() { " · No checksums, cannot be verified" } else { "" },
                                        if crate::runner::supports_office(&r.tag) {
                                            String::new()
                                        } else {
                                            format!(" · {}", crate::runner::TOO_OLD)
                                        }
                                    )),
                                    installed: installed.contains(&r.tag),
                                    installable: r.sums_url.is_some() && crate::runner::supports_office(&r.tag),
                                })
                                .collect(),
                        ));
                        *rel.lock().unwrap() = list;
                    }
                    Err(e) => s.set_releases_error(ss(e.to_string())),
                }
            });
        });
    });
    let c = ctx.clone();
    let rel = releases.clone();
    state.on_install_release(move |tag, upgrade| {
        let Some(window) = c.weak.upgrade() else { return };
        if c.busy() {
            return;
        }
        let release = if upgrade && tag == github::DEFAULT_RUNNER {
            github::Release::by_convention(github::DEFAULT_RUNNER)
        } else {
            let Some(release) = rel.lock().unwrap().iter().find(|r| r.tag == tag.as_str()).cloned() else { return };
            release
        };
        if !crate::runner::supports_office(&release.tag) {
            return;
        }
        let c = c.clone();
        window.global::<AppState>().set_runner_busy(true);
        c.ui(move |w| {
            let s = w.global::<AppState>();
            s.set_runner_error(ss(""));
            s.set_runner_progress(0.0);
            s.set_runner_status(ss(format!("Downloading {tag}…")));
        });
        std::thread::spawn(move || {
            let weak = c.weak.clone();
            let mut last = 0.0f32;
            let result = runner::install_release(&c.paths, &c.config, &release, upgrade, &mut |phase, d, t| {
                let f = t.filter(|t| *t > 0).map(|t| d as f32 / t as f32).unwrap_or(0.0);
                if (f - last).abs() < 0.01 && f < 1.0 {
                    return;
                }
                last = f;
                let label = match phase {
                    runner::install::Phase::Download => "Downloading",
                    runner::install::Phase::Extract => "Extracting",
                };
                let tag = release.tag.clone();
                let _ = weak.upgrade_in_event_loop(move |w| {
                    let s = w.global::<AppState>();
                    s.set_runner_progress(f);
                    s.set_runner_status(ss(format!("{label} {tag}… {:.0} %", f * 100.0)));
                });
            });
            let c2 = c.clone();
            c.ui(move |w| {
                let s = w.global::<AppState>();
                s.set_runner_busy(false);
                if let Err(e) = result {
                    s.set_runner_error(ss(e.to_string()));
                }
                refresh_runners(w, &c2);
                refresh_apps(w, &c2);
            });
        });
    });
    let c = ctx.clone();
    state.on_set_active_runner(move |tag| {
        if c.busy() {
            return;
        }
        if !crate::runner::supports_office(&tag) {
            let c2 = c.clone();
            c.ui(move |w| {
                w.global::<AppState>().set_runner_error(ss(format!("{tag}: {}", crate::runner::TOO_OLD)));
                refresh_runners(w, &c2);
                refresh_apps(w, &c2);
            });
            return;
        }
        let mut cfg = c.config.get();
        let r = active::set_active(&c.paths, &mut cfg, &tag);
        c.config.update(|x| x.active_runner = cfg.active_runner.clone());
        let c2 = c.clone();
        c.ui(move |w| {
            w.global::<AppState>().set_runner_error(ss(r.err().map(|e| e.to_string()).unwrap_or_default()));
            refresh_runners(w, &c2);
            refresh_apps(w, &c2);
        });
    });
    let c = ctx.clone();
    state.on_remove_runner(move |tag| {
        let Some(window) = c.weak.upgrade() else { return };
        if c.busy() {
            return;
        }
        window.global::<AppState>().set_runner_busy(true);
        let c = c.clone();
        c.ui(|w| {
            let s = w.global::<AppState>();
            s.set_runner_progress(0.0);
            s.set_runner_status(ss("Removing…"));
        });
        std::thread::spawn(move || {
            let r = active::remove(&c.paths, &tag);
            let c2 = c.clone();
            c.ui(move |w| {
                let s = w.global::<AppState>();
                s.set_runner_busy(false);
                s.set_runner_error(ss(r.err().map(|e| e.to_string()).unwrap_or_default()));
                refresh_runners(w, &c2);
                refresh_apps(w, &c2);
            });
        });
    });
}

// ---------------------------------------------------------------- settings

fn push_runtime(w: &AppWindow, cfg: &Config) {
    let s = w.global::<AppState>();
    let r = cfg.runtime;
    s.set_graphics_driver(r.graphics as i32);
    s.set_fsync(r.fsync);
    s.set_wine_diagnostics(r.wine_diagnostics);
    s.set_eagle_tracing(r.eagle_tracing);
    s.set_software_rendering(r.disable_hardware_acceleration);
    s.set_required_diagnostics(r.required_diagnostics_only);
    s.set_sandbox_webview2(r.sandbox_webview2);
    let product = cfg.install.product_id.as_deref().unwrap_or(cfg.deployment.plan.product_id());
    s.set_supports_privacy(crate::office::postinstall::supports_privacy(product));
}

fn save_runtime(ctx: &Ctx, runtime: Runtime) -> std::io::Result<()> {
    let _guard = crate::core::operation::exclusive(&ctx.paths)?;
    let cfg = ctx.config.get();
    if cfg.install.office_installed {
        desktop::launcher::upgrade(&ctx.paths, cfg.runtime)?;
        let product = cfg.install.product_id.as_deref().unwrap_or_default();
        let changes = crate::office::postinstall::runtime_entries(runtime, cfg.runtime, product);
        if !changes.is_empty() {
            let wine = crate::prefix::wine::Wine::new(ctx.paths.active_runner_link(), ctx.paths.prefix()).with_runtime(runtime);
            wine.reg_import(&changes, None, &Cancel::new()).map_err(std::io::Error::other)?;
        }
        desktop::launcher::save_runtime(&ctx.paths, runtime)?;
    }
    ctx.config.update(|cfg| cfg.runtime = runtime);
    Ok(())
}

fn wire_settings(w: &AppWindow, ctx: &Ctx) {
    let state = w.global::<AppState>();
    let c = ctx.clone();
    state.on_runtime_changed(move || {
        let Some(window) = c.weak.upgrade() else { return };
        if !c.begin_maintenance() {
            return;
        }
        let s = window.global::<AppState>();
        let runtime = Runtime {
            graphics: match s.get_graphics_driver() {
                1 => GraphicsDriver::X11,
                2 => GraphicsDriver::Auto,
                _ => GraphicsDriver::NativeWayland,
            },
            fsync: s.get_fsync(),
            wine_diagnostics: s.get_wine_diagnostics(),
            eagle_tracing: s.get_eagle_tracing(),
            disable_hardware_acceleration: s.get_software_rendering(),
            required_diagnostics_only: s.get_required_diagnostics(),
            sandbox_webview2: s.get_sandbox_webview2(),
        };
        let c = c.clone();
        std::thread::spawn(move || {
            let message = match save_runtime(&c, runtime) {
                Ok(()) => "Settings saved for the next Office start.".to_string(),
                Err(e) => format!("Could not apply settings. {e}"),
            };
            let cfg = c.config.get();
            c.ui(move |w| {
                push_runtime(w, &cfg);
                let state = w.global::<AppState>();
                state.set_maintaining(false);
                state.set_settings_message(ss(message));
            });
        });
    });
    let c = ctx.clone();
    state.on_set_theme(move |i| {
        let t = match i {
            1 => ThemePref::Light,
            2 => ThemePref::Dark,
            _ => ThemePref::System,
        };
        c.config.update(|cfg| cfg.theme = t);
        if let Some(w) = c.weak.upgrade() {
            apply_theme(&w, t);
        }
    });
    let c = ctx.clone();
    state.on_set_default_handlers(move |on| {
        if c.busy() {
            return;
        }
        let Ok(_guard) = crate::core::operation::exclusive(&c.paths) else {
            let current = c.config.get().default_handlers;
            c.ui(move |w| {
                w.global::<AppState>().set_default_handlers(current);
                w.global::<AppState>().set_settings_message(ss("Close Office before changing file associations."));
            });
            return;
        };
        c.config.update(|cfg| cfg.default_handlers = on);
        let apps = detect::detect(&c.paths.prefix());
        let result: std::io::Result<String> = if on && (apps.is_empty() || !c.paths.launch_wrapper().exists()) {
            Ok("Office apps will be set as defaults when Office is installed.".into())
        } else if on {
            let mut ledger = crate::core::ledger::Ledger::load(&c.paths.ledger_file());
            apps.iter()
                .try_for_each(|a| {
                    desktop::mime::apply_defaults(
                        &c.paths.mimeapps(),
                        &mut ledger,
                        &desktop::entries::desktop_id(*a),
                        a.mime_types(),
                    )
                })
                .map(|_| "Office apps are now the default for their file types.".into())
        } else {
            let mut ledger = crate::core::ledger::Ledger::load(&c.paths.ledger_file());
            desktop::mime::restore_defaults(&c.paths.mimeapps(), &mut ledger, false)
                .map(|_| "Your previous default apps were restored.".into())
        };
        let msg = result.unwrap_or_else(|e| format!("Could not change default apps: {e}"));
        c.ui(move |w| {
            let s = w.global::<AppState>();
            s.set_default_handlers(on);
            s.set_settings_message(ss(msg));
        });
    });
    let c = ctx.clone();
    state.on_set_office_scale(move |i| {
        let Some(&(pct, dpi)) = crate::prefix::display::SCALES.get(i.max(0) as usize) else { return };
        if !c.begin_maintenance() {
            return;
        }
        let c = c.clone();
        std::thread::spawn(move || {
            let _guard = match crate::core::operation::exclusive(&c.paths) {
                Ok(guard) => guard,
                Err(e) => {
                    let old = c.config.get().office_dpi.unwrap_or(crate::prefix::display::DEFAULT_DPI);
                    c.ui(move |w| {
                        let s = w.global::<AppState>();
                        s.set_maintaining(false);
                        s.set_office_scale_index(crate::prefix::display::index_of(old) as i32);
                        s.set_settings_message(ss(e.to_string()));
                    });
                    return;
                }
            };
            c.config.update(|cfg| cfg.office_dpi = Some(dpi));
            let wine = crate::prefix::wine::Wine::new(c.paths.active_runner_link(), c.paths.prefix())
                .with_runtime(c.config.get().runtime);
            let msg = if !c.paths.active_runner_link().exists() || !wine.is_initialised() {
                format!("Office will use {pct}% scaling once it is installed.")
            } else {
                match wine.reg_import(&crate::prefix::display::dpi_entries(dpi), None, &Cancel::new()) {
                    Ok(()) => format!("Office uses {pct}% scaling from the next time it starts. Close all Office apps first."),
                    Err(e) => format!("Could not set the display scaling: {e}"),
                }
            };
            c.ui(move |w| {
                w.global::<AppState>().set_maintaining(false);
                w.global::<AppState>().set_settings_message(ss(msg));
            });
        });
    });
    let c = ctx.clone();
    state.on_reset_prefix(move || {
        if !c.begin_maintenance() {
            return;
        }
        let c = c.clone();
        std::thread::spawn(move || {
            let runner = c.paths.active_runner_link();
            let r = crate::prefix::reset(&c.paths, runner.exists().then_some(runner.as_path()));
            if r.is_ok() {
                c.config.update(|cfg| {
                    cfg.install.office_installed = false;
                    cfg.install.product_id = None;
                });
            }
            let c2 = c.clone();
            c.ui(move |w| {
                let s = w.global::<AppState>();
                s.set_maintaining(false);
                s.set_settings_message(ss(match r {
                    Ok(()) => "The prefix and the Office launchers were removed. Runners and downloads were kept.".into(),
                    Err(e) => format!("Reset failed: {e}"),
                }));
                s.set_office_installed(c2.config.get().install.office_installed);
                push_runtime(w, &c2.config.get());
                refresh_runners(w, &c2);
                refresh_apps(w, &c2);
                push_derived(w, &c2, &c2.config.get().deployment);
            });
        });
    });
    let c = ctx.clone();
    state.on_remove_app(move |office| remove_installer(&c, office, false));
    let c = ctx.clone();
    state.on_remove_everything(move || remove_installer(&c, true, true));
}

fn remove_installer(ctx: &Ctx, office: bool, everything: bool) {
    let Some(w) = ctx.weak.upgrade() else { return };
    let s = w.global::<AppState>();
    if s.get_busy() {
        return;
    }
    s.set_removing(true);
    s.set_settings_message(ss("Removing selected files…"));
    let c = ctx.clone();
    std::thread::spawn(move || {
        let result = if everything { selfinstall::remove_everything(&c.paths) } else { selfinstall::uninstall(&c.paths, office) };
        c.ui(move |w| match result {
            Ok(()) => {
                let _ = slint::quit_event_loop();
            }
            Err(e) => {
                let s = w.global::<AppState>();
                s.set_removing(false);
                s.set_settings_message(ss(format!("Removal stopped. {e}")));
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reinstall_restores_office_and_updates_the_existing_launcher_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::for_home(tmp.path());
        paths.ensure_layout().unwrap();
        let exe = tmp.path().join("installer");
        std::fs::write(&exe, b"installer").unwrap();
        selfinstall::install(&paths, &exe).unwrap();
        let office16 = paths.prefix().join(detect::OFFICE16);
        std::fs::create_dir_all(&office16).unwrap();
        std::fs::write(office16.join(App::Word.exe()), b"MZ").unwrap();
        std::fs::write(paths.prefix_state(), "done = [\"dxvk\"]").unwrap();
        std::fs::write(crate::identity::helper_path(&paths), b"helper").unwrap();
        desktop::launcher::install(&paths).unwrap();
        let runtime = Runtime { graphics: GraphicsDriver::X11, ..Default::default() };
        desktop::launcher::save_runtime(&paths, runtime).unwrap();
        let mut cfg = Config::default();
        cfg.install.office_installed = true;
        cfg.install.product_id = Some("O365ProPlusRetail".into());
        cfg.install.self_install_dismissed = true;
        cfg.runtime = runtime;
        cfg.save(&paths.config_file()).unwrap();

        selfinstall::uninstall(&paths, false).unwrap();
        assert!(!paths.config_file().exists());
        selfinstall::install(&paths, &exe).unwrap();
        let mut cfg = Config::load(&paths.config_file()).config;
        restore_kept_office(&paths, &mut cfg);
        assert!(cfg.install.office_installed && !cfg.install.self_install_dismissed);
        assert_eq!(cfg.install.product_id.as_deref(), Some("O365ProPlusRetail"));
        assert!(crate::prefix::steps::State::load(&paths.prefix_state()).is_done("dxvk"));
        assert!(needs_repair(&paths, cfg.install.office_installed));
        assert_eq!(cfg.runtime, runtime);
        let ctx =
            Ctx { config: SharedConfig::new(cfg, paths.config_file()), paths, weak: Weak::default(), cancel: Arc::default() };
        let updated = Runtime { fsync: true, ..runtime };
        save_runtime(&ctx, updated).unwrap();
        assert_eq!(desktop::launcher::load_runtime(&ctx.paths).unwrap(), updated);
        assert_eq!(Config::load(&ctx.paths.config_file()).config.runtime, updated);
    }

    #[test]
    fn close_explains_busy_work_and_still_offers_install_cancellation() {
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        use slint::platform::{self, Platform, PlatformError, WindowAdapter, WindowEvent};

        struct Headless;
        impl Platform for Headless {
            fn create_window_adapter(&self) -> Result<std::rc::Rc<dyn WindowAdapter>, PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer))
            }
        }
        platform::set_platform(Box::new(Headless)).unwrap();
        let w = AppWindow::new().unwrap();
        wire_close(&w);
        w.show().unwrap();
        let close = || w.window().dispatch_event_with_result(WindowEvent::CloseRequested).unwrap();
        let s = w.global::<AppState>();
        s.set_runner_busy(true);
        platform::update_timers_and_animations();
        close();
        assert!(w.window().is_visible());
        assert!(s.get_close_message().contains("before closing"));
        s.set_runner_busy(false);
        platform::update_timers_and_animations();
        assert!(s.get_close_message().is_empty());

        s.set_installing(true);
        close();
        assert!(w.window().is_visible());
        assert_eq!(s.get_dialog(), "cancel-install");
        s.set_installing(false);
        close();
        assert!(!w.window().is_visible());
    }
}
