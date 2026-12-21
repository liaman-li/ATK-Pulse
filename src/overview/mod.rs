// SPDX-License-Identifier: GPL-3.0-or-later
mod activity;
mod alerts;
mod badge_art;
mod badge_window;
mod chart;
mod device_changes;
mod dialogs;
mod fonts;
mod overview_chart;
mod power;
mod worker;
use crate::{live::observe::Discovery, storage::Store as Records};
use worker::{Active, Update, Wake};
mod preferences;
mod receiver;
mod settings_view;
mod shell;
mod status;
mod taskbar_layout;
mod tray;
mod upgrade;
mod view;

use crate::{
    Result,
    live::observe::{Catalog, Observation, Profile, Snapshot, demo_history},
    trend::{self, Point},
};
use chrono::Local;
use preferences::{BadgePrefs, Preferences, State, Store};
use std::{
    cell::{Cell, OnceCell, RefCell},
    env, fs, io,
    mem::{size_of, zeroed},
    os::windows::io::{FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, SyncSender},
    },
};
use view::{HEIGHT, View, WIDTH, px, tooltip};
use windows_sys::Win32::{
    Devices::HumanInterfaceDevice::HidD_GetHidGuid,
    Foundation::*,
    Graphics::Gdi::*,
    System::{
        LibraryLoader::GetModuleHandleW,
        Threading::{CreateMutexW, GetCurrentProcess, SetProcessWorkingSetSize},
    },
    UI::{
        HiDpi::*,
        Shell::{NIN_POPUPCLOSE, NIN_POPUPOPEN, NIN_SELECT, NINF_KEY, ShellExecuteW},
        WindowsAndMessaging::*,
    },
};

const REFRESH: usize = 199;
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
const UPDATE: u32 = WM_APP + 6;
const RESUME: usize = 1;

const DEMO_TICK: usize = 4;
const BADGE_TICK: usize = 5;
const ALERT_HOST: usize = 6;
const RELATIVE_AGE: usize = 7;
const STEP_TIMER: usize = 8;
const RELEASE_SURFACE: usize = 10;
const EXIT_POLL: usize = 11;
const TRAY_AGE: usize = 12;
const READ_WARNINGS: usize = 241;
const STYLE: u32 = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
const CLASS: &str = "ATKPulseV2Overview";
const TITLE: &str = concat!("ATK-Pulse - V", env!("CARGO_PKG_VERSION"));

pub(super) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SmokePage {
    Overview,
    Overview96,
    History96,
    Settings96,
    Voltage,
    History,
    Settings,
    Badge,
}

enum Mode {
    Live {
        data: PathBuf,
        state_dir: Option<PathBuf>,
        minimized: bool,
    },
    Demo,
    Smoke {
        output: PathBuf,
        page: SmokePage,
    },
}
fn mode() -> Result<Mode> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [flag] if flag == "--demo" => return Ok(Mode::Demo),
        [flag, path] if flag == "--data-dir" => {
            return Ok(Mode::Live {
                data: path.into(),
                state_dir: None,
                minimized: false,
            });
        }
        [flag, path, ..] if args.len() == 2 || (args.len() == 3 && args[2] == "--mock-tray") => {
            let page = match flag.to_str() {
                Some("--smoke") => SmokePage::Overview,
                Some("--smoke-overview-100") => SmokePage::Overview96,
                Some("--smoke-voltage") => SmokePage::Voltage,
                Some("--smoke-history-100") => SmokePage::History96,
                Some("--smoke-settings-100") => SmokePage::Settings96,
                Some("--smoke-history") => SmokePage::History,
                Some("--smoke-settings") => SmokePage::Settings,
                Some("--smoke-badge") => SmokePage::Badge,
                _ => return Err("无法识别启动参数。".into()),
            };
            return Ok(Mode::Smoke {
                output: path.into(),
                page,
            });
        }
        [] => {}
        [flag] if flag == "--minimized" => {}
        _ => return Err("无法识别启动参数。".into()),
    }
    let local = PathBuf::from(env::var_os("LOCALAPPDATA").ok_or("找不到本机应用数据目录")?);
    let (data, state_dir) = user_paths(&local);
    Ok(Mode::Live {
        data,
        state_dir: Some(state_dir),
        minimized: !args.is_empty(),
    })
}

fn user_paths(local: &Path) -> (PathBuf, PathBuf) {
    (
        local.join("ATK_Battery_Monitor_v02"),
        local.join("ATK_Pulse_Rust_Preview"),
    )
}

fn user_records(data: &Path, root: &Path) -> Records {
    Records::new(
        data.to_owned(),
        data.parent().map(|base| base.join("ATK_Battery_Monitor")),
        Some(root.join("records")),
    )
}

fn active_profile(catalog: &Catalog, state: &State) -> Option<Profile> {
    let mut profiles = state.profiles(catalog);
    if let Some(uid) = state.selected.as_deref() {
        if let Some(index) = profiles.iter().position(|p| {
            p.uid() == uid || p.wireless.as_deref() == Some(uid) || p.wired.as_deref() == Some(uid)
        }) {
            return Some(profiles.swap_remove(index));
        }
    }
    profiles
        .into_iter()
        .min_by_key(|p| (!p.linked(), p.wired.is_none()))
}

fn preview_lock() -> io::Result<OwnedHandle> {
    let name = wide("Local\\ATK_Pulse_Rust_Preview_Settings");
    let handle = unsafe { CreateMutexW(null(), 1, name.as_ptr()) };
    let status = unsafe { GetLastError() };
    if handle.is_null() {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let mutex = unsafe { OwnedHandle::from_raw_handle(handle.cast()) };
    if status == ERROR_ALREADY_EXISTS {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "ATK-Pulse 已在运行。请点击任务栏电量贴片或托盘图标打开。",
        ));
    }
    Ok(mutex)
}

fn smoke_fixture(output: &Path) -> Result<(PathBuf, Store)> {
    let folder = output.with_extension("fixture");
    fs::create_dir(&folder)?;
    fs::write(
        folder.join("battery_samples.v2.csv"),
        concat!(
            "schema_version,query_id,timestamp_local,device_uid,model_id,link_mode,percent_reported,packet_valid,percent_valid,voltage_raw,link_byte,app_version\n",
            "2,fixture-usb,2026-12-10T10:23:00+08:00,373b:11e4:fixtureusb,atk_f1_v2_ultimate,wired_usb,100,1,1,4322,1,0.8.8\n",
            "2,fixture-radio,2026-12-10T10:25:00+08:00,373b:11d9:fixtureradio,atk_f1_v2_ultimate,wireless_dongle,99,1,1,4290,0,0.8.8\n",
        ),
    )?;
    fs::write(folder.join("device_links.json"), "[]")?;
    let store = Store::new(folder.join("preview"));
    Ok((folder, store))
}

struct App {
    activity: RefCell<activity::Watch>,
    tray: tray::Tray,
    badge: OnceCell<badge_window::Badge>,
    badge_auto: bool,
    badge_timer: Cell<bool>,
    last_trim: Cell<Option<std::time::Instant>>,
    shell: OnceCell<shell::Shell>,
    devices: Arc<device_changes::DeviceChanges>,
    registry: Option<crate::live::Registry>,
    badge_light: Cell<bool>,
    alert_host: Cell<bool>,
    resume_at: Cell<Option<(std::time::Instant, bool)>>,
    last_resume: Cell<Option<std::time::Instant>>,
    view: OnceCell<View>,
    snapshot: RefCell<Snapshot>,
    notice: Cell<Option<&'static str>>,
    request: RefCell<Option<SyncSender<()>>>,
    worker: RefCell<Option<std::thread::JoinHandle<()>>>,
    closing: Cell<Option<std::time::Instant>>,
    slow_exit: Cell<bool>,
    manual: Cell<Option<u64>>,
    next_manual: Cell<u64>,
    updates: Receiver<(u64, Update)>,
    configuration: RefCell<State>,
    catalog: RefCell<Catalog>,
    discovery: RefCell<Discovery>,
    legacy_f1: bool,
    image_failed: Cell<bool>,
    records: Option<Records>,
    storage_failed: Cell<bool>,
    history_warnings: RefCell<Vec<String>>,
    store: Option<Store>,
    data: Option<PathBuf>,
    startup: Cell<Option<bool>>,
    active: Arc<Mutex<Active>>,
    alert: Cell<alerts::Alert>,
    history: RefCell<Vec<Point>>,
    demo: Option<[Observation; 4]>,
    demo_next: Cell<usize>,
}
impl App {
    fn new(mode: &Mode, updates: Receiver<(u64, Update)>) -> Result<Self> {
        let (data, store, normal) = match mode {
            Mode::Live {
                data, state_dir, ..
            } => (
                Some(data.clone()),
                state_dir.clone().map(Store::new),
                state_dir.is_some(),
            ),
            Mode::Smoke {
                output,
                page: SmokePage::Settings | SmokePage::Settings96 | SmokePage::Badge,
            } => {
                let (data, store) = smoke_fixture(output)?;
                (Some(data), Some(store), false)
            }
            _ => (None, None, false),
        };
        let records = data.as_ref().map(|path| match mode {
            Mode::Live {
                state_dir: Some(root),
                ..
            } => user_records(path, root),
            _ => Records::new(path.clone(), None, None),
        });
        let (configuration, catalog, loaded) = if let Some(data) = &data {
            let config = if let Some(store) = &store {
                store.load(data, normal)?
            } else {
                preferences::import_legacy(data)
            };
            let store = records.as_ref().unwrap();
            let loaded = store.read_with_warnings();
            let catalog = Catalog::from_rows(store, &config.links, &loaded.rows)?;
            (config, catalog, loaded)
        } else {
            (State::default(), Catalog::default(), Default::default())
        };
        let profile = active_profile(&catalog, &configuration);
        let (history, demo) = if matches!(mode, Mode::Demo | Mode::Smoke { .. }) {
            let (history, frames) = demo_history();
            (history, Some(frames))
        } else if profile.is_none() {
            (crate::live::observe::legacy_history(&loaded.rows), None)
        } else {
            (Vec::new(), None)
        };
        let badge_auto = matches!(mode, Mode::Live { .. } | Mode::Demo);
        Ok(Self {
            legacy_f1: data.as_deref().is_some_and(receiver::legacy_f1),
            image_failed: Cell::new(false),
            tray: tray::Tray::new(
                matches!(mode, Mode::Smoke { .. })
                    && env::args_os().nth(3).as_deref()
                        == Some(std::ffi::OsStr::new("--mock-tray")),
            ),
            badge: OnceCell::new(),
            badge_auto,
            badge_timer: Cell::new(false),
            last_trim: Cell::new(None),
            activity: RefCell::default(),
            shell: OnceCell::new(),
            devices: Arc::new(device_changes::DeviceChanges::new()),
            registry: if matches!(mode, Mode::Live { .. }) {
                Some(crate::live::Registry::load()?)
            } else {
                None
            },
            badge_light: Cell::new(badge_auto && taskbar_layout::light_theme()),
            alert_host: Cell::new(false),
            resume_at: Cell::new(None),
            last_resume: Cell::new(None),
            view: OnceCell::new(),
            snapshot: RefCell::new(Snapshot::default()),
            notice: Cell::new(None),
            request: RefCell::new(None),
            worker: RefCell::default(),
            closing: Cell::new(None),
            slow_exit: Cell::new(false),
            manual: Cell::new(None),
            next_manual: Cell::new(1),
            updates,
            history: RefCell::new(history),
            demo,
            demo_next: Cell::new(0),

            configuration: RefCell::new(configuration.clone()),
            catalog: RefCell::new(catalog),
            records,
            discovery: RefCell::default(),
            storage_failed: Cell::new(false),
            history_warnings: RefCell::new(loaded.warnings),
            store,
            data,
            startup: Cell::new(
                normal
                    .then(preferences::autostart_enabled)
                    .and_then(|v| v.ok()),
            ),
            active: Arc::new(Mutex::new(Active {
                generation: 0,
                profile,
                bindings: configuration.bindings,
                interval: configuration.prefs.interval,
                cancelled: Arc::default(),
                suspended: false,
                pending: None,
            })),
            alert: Cell::default(),
        })
    }
    fn panel(&self) -> &settings_view::Panel {
        &self
            .view
            .get()
            .expect("The window controls are initialized")
            .settings
    }
    fn sync_profiles(&self) {
        let state = self.configuration.borrow();
        let current = self.active.lock().unwrap().profile.clone();
        self.panel().profiles(
            &self.catalog.borrow(),
            &state.links,
            current.as_ref().map(Profile::uid),
            self.demo.is_none() && self.records.is_some(),
        );
    }
    fn init_panel(&self) {
        self.panel().settings(self.configuration.borrow().prefs);
        self.panel().startup(self.startup.get());
        self.panel()
            .set_badge(self.configuration.borrow().badge().enabled);
        self.sync_profiles();
        if let Some(store) = &self.store {
            match store.quiet_fullscreen() {
                Ok(enabled) => self.panel().quiet_fullscreen.set(enabled),
                Err(_) => self
                    .panel()
                    .status("全屏提醒设置读取失败，暂时启用免打扰。"),
            }
        }
    }
    fn persist(&self, hwnd: HWND, mut state: State) -> Result<()> {
        if let Some(store) = &self.store {
            if !state.import_warnings.is_empty() {
                let body = format!(
                    "{}\n\n旧文件会保留。修复旧文件并重启可重新导入。现在保存将以当前有效配置为准，之后需手动补齐缺失的绑定或关联。继续保存吗？",
                    state.import_warnings.join("\n")
                );
                if !self.confirm(hwnd, "旧设置未完整导入", &body) {
                    return Err("已取消保存，旧文件未更改。".into());
                }
                state.import_warnings.clear();
            }
            store.save(&state)?;
        }
        *self.configuration.borrow_mut() = state;
        self.sync_warnings();
        Ok(())
    }
    fn commit_profiles(&self, hwnd: HWND, mut state: State) -> Result<()> {
        let profile = active_profile(&self.catalog.borrow(), &state);
        state.selected = profile.as_ref().map(|p| p.uid().into());
        self.persist(hwnd, state.clone())?;
        // User-selected profiles supersede outstanding work for the previous mouse.
        let active = self.active.lock().unwrap();
        if active.profile != profile || active.bindings != state.bindings {
            self.manual.set(None);
        }
        drop(active);
        self.activate_profile(hwnd, profile, state.bindings);
        Ok(())
    }
    fn activate_profile(
        &self,
        hwnd: HWND,
        profile: Option<Profile>,
        bindings: std::collections::BTreeMap<String, String>,
    ) {
        let changed = {
            let mut active = self.active.lock().unwrap();
            if active.profile == profile && active.bindings == bindings {
                false
            } else {
                active.profile = profile;
                active.bindings = bindings;
                active.bump();
                true
            }
        };
        if changed {
            self.activity.borrow_mut().stop();
            // Drop samples, cycle and alerts from the previous logical profile before polling.
            self.history.borrow_mut().clear();
            *self.snapshot.borrow_mut() = Snapshot::default();
            self.reset_alert(hwnd);
            self.notice.set(Some("正在读取所选档案"));
            self.render(hwnd);
            if self.demo.is_none() {
                self.wake(Wake::Profile);
            }
        }
        self.sync_profiles();
    }
    fn confirm(&self, hwnd: HWND, title: &str, body: &str) -> bool {
        self.demo.is_some()
            || unsafe {
                MessageBoxW(
                    hwnd,
                    wide(body).as_ptr(),
                    wide(title).as_ptr(),
                    MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
                ) == IDYES
            }
    }
    fn wake(&self, reason: Wake) -> bool {
        if let Some(sender) = self.request.borrow().as_ref() {
            let mut active = self.active.lock().unwrap();
            // finish_resume will send the pending manual ticket once. Do not
            // wake the worker during the one-second resume debounce.
            if active.suspended {
                return true;
            }
            // A suspended query and a discovery that selects a new endpoint
            // both change generation. Carry the same manual ticket across.
            let reason = match (reason, self.manual.get()) {
                (Wake::Resume | Wake::Profile, Some(id)) => Wake::Manual(id),
                _ => reason,
            };
            active.enqueue(reason);
            return !matches!(
                sender.try_send(()),
                Err(mpsc::TrySendError::Disconnected(_))
            );
        }
        false
    }
    fn bind_model(
        &self,
        hwnd: HWND,
        uid: String,
        model: Option<String>,
        select: bool,
    ) -> Result<()> {
        let mut state = self.configuration.borrow().clone();
        if state.links.iter().any(|l| l.model_for(&uid).is_some())
            && state.bindings.get(&uid) != model.as_ref()
        {
            return Err("请先解除该设备的有线与无线关联，再修改绑定。".into());
        }
        if let Some(model) = &model
            && !self
                .discovery
                .borrow()
                .choices
                .iter()
                .any(|c| c.uid == uid && c.candidates.iter().any(|m| &m.id == model))
        {
            return Err("接收器或型号列表已变化，请重新选择。".into());
        }
        if select {
            state.selected = Some(uid.clone());
        }
        state.set_binding(uid.clone(), model, &self.catalog.borrow());
        if select && !self.catalog.borrow().endpoints.iter().any(|e| e.uid == uid) {
            // Shared feature-report devices only get an endpoint after confirmation.
            self.persist(hwnd, state.clone())?;
            self.manual.set(None);
            self.activate_profile(hwnd, None, state.bindings);
        } else {
            self.commit_profiles(hwnd, state)?;
        }
        self.panel().status("已保存型号选择，正在重新检测。");
        Ok(())
    }
    fn receiver_action(&self, hwnd: HWND, id: usize) -> Result<()> {
        use receiver::Hint;
        let Some(view) = self.view.get().filter(|v| v.is_home()) else {
            return Ok(());
        };
        let current = view.receiver.borrow().clone();
        match current {
            Some(Hint::Unknown(_)) if id == view::home::FEEDBACK => {
                self.export_data(hwnd, settings_view::EXPORT_DIAGNOSTICS)?
            }
            Some(Hint::Confirm { choice, model, .. }) if id == view::home::CONFIRM_MODEL => {
                self.bind_model(hwnd, choice.uid, Some(model), true)?;
            }
            Some(Hint::Confirm {
                choice,
                from_history,
                ..
            }) if id == view::home::PICK_MODEL => {
                let entries = choice.candidates.iter().enumerate().map(|(i, m)| {
                    let label = if choice.recommended_model_id.as_ref() == Some(&m.id) {
                        if from_history {
                            "（推荐 · 检测到历史记录）"
                        } else {
                            "（推荐）"
                        }
                    } else {
                        ""
                    };
                    (i + 1, format!("{}{label}", m.name))
                });
                if let Some(index) =
                    dialogs::choose_menu(hwnd, entries).and_then(|n| n.checked_sub(1))
                    && let Some(pick) = choice.candidates.get(index)
                    && let Some(Hint::Confirm {
                        choice: live,
                        model,
                        ..
                    }) = view.receiver.borrow_mut().as_mut()
                    && live.uid == choice.uid
                    && live.candidates.iter().any(|m| m.id == pick.id)
                {
                    *model = pick.id.clone();
                    unsafe {
                        InvalidateRect(hwnd, null(), 0);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn settings_action(&self, hwnd: HWND, id: usize) -> Result<()> {
        use settings_view as controls;
        let mut state = self.configuration.borrow().clone();
        match id {
            controls::QUIET_FULLSCREEN => {
                let enabled = !self.panel().quiet_fullscreen.get();
                if let Some(store) = &self.store {
                    store.save_quiet(enabled)?;
                }
                self.panel().quiet_fullscreen.set(enabled);
                self.panel().status(if enabled {
                    "全屏时暂缓低电提醒已开启。"
                } else {
                    "全屏时暂缓低电提醒已关闭。"
                });
                if !enabled && self.alert.get().deferred() {
                    self.cancel_alert_timer(hwnd);
                    self.check_alert(hwnd, alerts::Trigger::Reading);
                }
            }
            controls::TEST_NOTICE => {
                let submitted = self.send_notice(
                    hwnd,
                    "ATK-Pulse 测试通知",
                    "如果你能看到这条消息，低电提醒可以正常显示。",
                );
                self.panel().status(if submitted {
                    "测试已提交给 Windows。未看到时请检查系统通知和勿扰设置。"
                } else {
                    "测试通知提交失败，请检查托盘图标后重试。"
                });
            }
            controls::APPLY => {
                let previous = state.prefs;
                state.prefs = self
                    .panel()
                    .edited()
                    .ok_or("请选择有效的采样间隔和阈值。")?;
                let alerts_changed = previous.alerts != state.prefs.alerts
                    || previous.threshold != state.prefs.threshold;
                self.persist(hwnd, state)?;
                if alerts_changed {
                    self.reset_alert(hwnd);
                    self.sync_indicator(hwnd);
                }
                self.active.lock().unwrap().interval = self.configuration.borrow().prefs.interval;
                self.wake(Wake::Interval);
                self.panel().status(if self.store.is_some() {
                    "已保存采样间隔和低电提醒。"
                } else {
                    "已应用采样间隔和低电提醒，本次运行有效。"
                });
            }
            controls::TASKBAR_BADGE => {
                let enabled = !self.panel().badge_checked();
                self.set_badge(
                    hwnd,
                    BadgePrefs {
                        enabled,
                        ..state.badge()
                    },
                )?;
            }
            controls::AUTO => {
                if let Some(previous) = self.startup.get() {
                    let enabled = self.panel().startup_edited();
                    if let Err(error) = preferences::set_autostart(enabled) {
                        self.panel().startup(Some(previous));
                        return Err(error.into());
                    }
                    self.startup.set(Some(enabled));
                    self.panel().status(if enabled {
                        "已启用 ATK-Pulse 登录自启。"
                    } else {
                        "已关闭 ATK-Pulse 登录自启。"
                    });
                }
            }
            controls::SELECT_PROFILE => {
                if let Some(profile) = self.panel().current() {
                    state.selected = Some(profile.uid().into());
                    self.commit_profiles(hwnd, state)?;
                }
            }
            controls::LINK => {
                let (wired, radio) = self.panel().pair().ok_or("请选择两端档案。")?;
                let link = self.catalog.borrow().link(&state.links, &wired, &radio)?;
                if self.confirm(
                    hwnd,
                    "关联同一只鼠标",
                    "确认所选有线和无线档案来自同一只鼠标？关联后两端共用历史和周期。",
                ) {
                    state.links.push(link);
                    state.selected = Some(wired);
                    self.commit_profiles(hwnd, state)?;
                }
            }
            controls::UNLINK => {
                let profile = self.panel().current().ok_or("请选择要解除关联的档案。")?;
                let index = state
                    .links
                    .iter()
                    .position(|link| link.model_for(profile.uid()).is_some())
                    .ok_or("所选档案没有已保存的关联。")?;
                if self.confirm(
                    hwnd,
                    "取消连接关联",
                    "解除已保存的有线和无线关联，分别统计两端可用历史？",
                ) {
                    let is_wireless = self.snapshot.borrow().wired == Some(false);
                    state.links.remove(index);
                    state.selected = if profile.linked() && is_wireless {
                        profile.wireless
                    } else {
                        Some(profile.uid().into())
                    };
                    self.commit_profiles(hwnd, state)?;
                }
            }
            controls::BIND => {
                let mut choices = self.discovery.borrow().choices.clone();
                for choice in &mut choices {
                    receiver::recommend(choice, self.legacy_f1);
                }
                if choices.is_empty() && state.bindings.is_empty() {
                    return Err("暂无可绑定的共用接收器".into());
                }
                if let Some((uid, model)) = dialogs::choose_binding(hwnd, &choices, &state.bindings)
                {
                    self.bind_model(hwnd, uid, model, false)?;
                }
            }
            controls::POSITION | controls::OFFSET_UP | controls::OFFSET_DOWN => {
                if let Some(offset) = match id {
                    controls::OFFSET_UP => {
                        Some(Some((state.badge().offset.unwrap_or(0) + 10).min(12000)))
                    }
                    controls::OFFSET_DOWN => {
                        Some(Some((state.badge().offset.unwrap_or(0) - 10).max(0)))
                    }
                    _ => dialogs::choose_position(hwnd, state.badge().offset)?,
                } {
                    self.set_badge(
                        hwnd,
                        BadgePrefs {
                            offset,
                            ..state.badge()
                        },
                    )?;
                }
            }
            controls::PICTURE | controls::CLEAR_PICTURE => {
                let choice = if id == controls::CLEAR_PICTURE {
                    Some(2)
                } else {
                    dialogs::choose_menu(
                        hwnd,
                        [(1, "选择本地图片…".into()), (2, "清除图片".into())],
                    )
                };
                let path = match choice {
                    Some(1) => match dialogs::choose_file(hwnd, dialogs::FileChoice::Picture)? {
                        Some(p) => Some(p),
                        None => return Ok(()),
                    },
                    Some(2) => None,
                    _ => return Ok(()),
                };
                let view = self.view.get().unwrap();
                view.set_image(path.as_deref())?;
                let old = std::mem::replace(&mut state.picture, path);
                if let Err(e) = self.persist(hwnd, state) {
                    self.image_failed
                        .set(view.set_image(old.as_deref()).is_err());
                    return Err(e);
                }
                self.image_failed.set(false);
                self.render(hwnd);
            }
            controls::EXPORT_HISTORY | controls::EXPORT_CYCLE | controls::EXPORT_DIAGNOSTICS => {
                self.export_data(hwnd, id)?
            }
            controls::FOLDER => {
                if self.demo.is_none()
                    && let Some(data) = self
                        .records
                        .as_ref()
                        .and_then(Records::records_dir)
                        .or(self.data.as_deref())
                {
                    use std::os::windows::ffi::OsStrExt;
                    if self
                        .records
                        .as_ref()
                        .and_then(Records::records_dir)
                        .is_some()
                    {
                        fs::create_dir_all(data)?;
                    }
                    let path: Vec<_> = data.as_os_str().encode_wide().chain([0]).collect();
                    let status = unsafe {
                        ShellExecuteW(
                            hwnd,
                            wide("open").as_ptr(),
                            path.as_ptr(),
                            null(),
                            null(),
                            SW_SHOWNORMAL,
                        )
                    };
                    if status as isize <= 32 {
                        return Err("无法打开记录目录。".into());
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn export_data(&self, hwnd: HWND, id: usize) -> Result<()> {
        use crate::export;
        use crate::live::observe::{ExportScope, export_rows};
        use dialogs::FileChoice;
        use serde_json::json;
        use settings_view as ui;
        let store = self.records.as_ref().ok_or("演示模式不提供数据导出")?;
        let choice = match id {
            ui::EXPORT_HISTORY => FileChoice::AllHistory,
            ui::EXPORT_CYCLE => FileChoice::Cycle,
            _ => FileChoice::Diagnostics,
        };
        let Some(path) = dialogs::choose_file(hwnd, choice)? else {
            return Ok(());
        };
        let history = store.read_with_warnings();
        self.history_warnings.replace(history.warnings.clone());
        self.sync_warnings();
        unsafe {
            InvalidateRect(hwnd, null(), 0);
        }
        if !history.warnings.is_empty() && id != ui::EXPORT_DIAGNOSTICS {
            return Err(format!(
                "部分历史读取异常，未生成不完整的 CSV。\n{}",
                history.warnings.join("\n")
            )
            .into());
        }
        if id == ui::EXPORT_HISTORY {
            export::all_csv(store, &path, &history.rows)?;
        } else {
            let profile = self.active.lock().unwrap().profile.clone();
            let scope = if id == ui::EXPORT_CYCLE {
                ExportScope::CurrentCycle
            } else {
                ExportScope::Profile
            };
            let rows = profile
                .as_ref()
                .map_or_else(Vec::new, |p| export_rows(&history.rows, p, scope));
            if id == ui::EXPORT_CYCLE {
                if rows.is_empty() {
                    return Err("暂无已保存的本周期采样".into());
                }
                export::cycle_csv(store, &path, &rows)?;
            } else {
                let snap = self.snapshot.borrow();
                let last = rows.last().map(|(row, _)| *row);
                let (d, current) = crate::live::observe::diagnostic_scan(
                    &self.configuration.borrow().bindings,
                    profile.as_ref(),
                    last.map(|r| r.uid.as_str()),
                    &self.discovery.borrow(),
                )?;
                let selected = current.as_ref();
                let scan_status = if profile.is_some() && selected.is_none() {
                    d.missing_profile_status()
                } else {
                    d.status
                };
                // A pending-only export must never inherit a disconnected mouse's samples.
                let offline = last.filter(|_| selected.is_none() && d.pending.is_empty());
                let pending_only = selected.is_none() && !d.pending.is_empty();
                let detail = json!({
                    "allows_f1_curve":profile.as_ref().is_some_and(Profile::allows_f1_curve),
                    "device_uid":selected.map(|m|&m.uid).or_else(||offline.map(|r|&r.uid)),
                    "vid_pid":selected.map(|m|&m.vid_pid).or_else(||offline.map(|r|&r.vid_pid)),
                    "model_id":selected.map(|m|&m.model.id).or_else(||offline.map(|r|&r.model_id)),
                    "protocol_family":selected.map(|m|&m.model.protocol).or_else(||offline.map(|r|&r.protocol)),
                    "verification_tier":selected.map(|m|&m.model.tier),
                    "binding_state":selected.map(|m|m.binding).unwrap_or(if pending_only {"pending_protocol"} else {"unknown"}),
                    "outcome":if pending_only {"protocol_pending_capture"} else if snap.status.is_empty() || selected.is_none() || snap.status=="protocol_pending_capture" {scan_status} else {snap.status},
                    "receiver_visibility":if scan_status=="receiver_absent" {"absent"} else {"present"},
                    "storage_error": self.storage_failed.get() || !history.warnings.is_empty(),
                    "unregistered_ecosystem_vid_pids":d.unregistered,
                    "pending_devices":d.pending
                });
                let descriptors = d.descriptors.iter().map(|v| json!(v)).collect::<Vec<_>>();
                export::diagnostic_zip(store, &path, &rows, &detail, &descriptors)?;
            }
        }
        self.panel().status("已导出到所选文件。");
        Ok(())
    }
    fn request(&self, hwnd: HWND) {
        if self.demo.is_none() {
            if self.manual.get().is_some() || self.closing.get().is_some() {
                return;
            }
            let id = self.next_manual.get();
            if self.wake(Wake::Manual(id)) {
                self.next_manual.set(id + 1);
                self.manual.set(Some(id));
                if let Some(view) = self.view.get() {
                    view.refresh_busy.set(Some("刷新中…"));
                }
            } else {
                self.notice.set(Some("采集线程不可用，请重新启动。"));
                self.update_view(&self.snapshot.borrow());
            }
            unsafe {
                InvalidateRect(hwnd, null(), 0);
            }
        } else if let Some(frames) = &self.demo {
            let index = self.demo_next.get();
            self.apply(Update::Data(frames[index].clone()));
            self.render(hwnd);
            self.demo_next.set((index + 1).min(frames.len() - 1));
            if index == frames.len() - 1 {
                unsafe {
                    KillTimer(hwnd, DEMO_TICK);
                }
            }
        }
    }
    fn show_discovery_status(&self, has_profile: bool) {
        let discovery = self.discovery.borrow();
        // Discovery can arrive before Data. Without a profile it is the only
        // update, including when the last pending device is unplugged.
        if discovery.status == "protocol_pending_capture" {
            self.snapshot.replace(Snapshot::pending(&discovery));
            self.notice.set(Some("检测到待适配设备"));
        } else if !has_profile {
            let mut snapshot = Snapshot::default();
            if discovery.status == "unregistered_ecosystem_device"
                && let Some(id) = discovery.unregistered.first()
            {
                snapshot.status = discovery.status;
                snapshot.model_name = format!("未收录设备 {id}");
            }
            self.snapshot.replace(snapshot);
            self.notice.set(Some(match discovery.status {
                "unregistered_ecosystem_device" if !discovery.unregistered.is_empty() => {
                    "检测到未收录设备"
                }
                "receiver_absent" => "等待连接设备",
                _ => "请在设置中确认型号或选择设备",
            }));
        }
    }
    fn accept_worker(&self, hwnd: HWND, generation: u64, update: Update) {
        if self.active.lock().unwrap().generation != generation {
            return;
        }
        if let Update::Watch(ticket, handles) = update {
            self.activity.borrow_mut().arm(hwnd, ticket, handles);
            return;
        }
        if let Update::Discovery(discovery) = update {
            self.catalog.borrow_mut().merge(&discovery);
            let mut state = self.configuration.borrow().clone();
            let preferred = discovery.preferred_uid.clone();
            *self.discovery.borrow_mut() = discovery;
            if state.selected.is_none()
                && let Some(uid) = preferred
            {
                state.selected = Some(uid);
                // An automatic selection must not freeze an incomplete import on disk.
                if !state.import_warnings.is_empty() {
                    self.configuration.borrow_mut().selected = state.selected.clone();
                } else if self.persist(hwnd, state.clone()).is_err() {
                    self.notice.set(Some("无法保存设备档案"));
                }
            }
            let mut next = active_profile(&self.catalog.borrow(), &state);
            if let Some(selected) = &next
                && let Some(usb) = self.discovery.borrow().holtek_preferred(selected)
                && let Some(wired) = self
                    .catalog
                    .borrow()
                    .profiles(&state.links)
                    .into_iter()
                    .find(|p| !p.linked() && p.wired.as_deref() == Some(usb))
            {
                next = Some(wired);
            }
            let changed = self.active.lock().unwrap().profile != next;
            if changed {
                self.activate_profile(hwnd, next, state.bindings);
            } else {
                self.sync_profiles();
                self.show_discovery_status(next.is_some());
            }
            return;
        }
        if let Update::Data(observation) = &update {
            if let Some(sample) = &observation.sample {
                self.catalog.borrow_mut().record(sample);
            }
        }
        let reading = matches!(&update, Update::Data(_));
        self.apply(update);
        if reading {
            self.check_alert(hwnd, alerts::Trigger::Reading);
        }
    }
    fn apply(&self, update: Update) {
        match update {
            Update::ManualDone(id) => {
                if self.manual.get() == Some(id) {
                    self.manual.set(None);
                    if let Some(view) = self.view.get() {
                        view.refresh_busy.set(None);
                    }
                }
            }
            Update::History(history, warnings) => {
                self.history.replace(history);
                self.history_warnings.replace(warnings);
            }
            Update::Discovery(_) | Update::Watch(..) => {}
            Update::Storage(error) => self.storage_failed.set(error.is_some()),
            Update::Data(Observation {
                snapshot, point, ..
            }) => {
                if !snapshot.sleeping() {
                    self.activity.borrow_mut().stop();
                }
                if let Some(point) = point {
                    let mut history = self.history.borrow_mut();
                    let index = history.partition_point(|p| p.at <= point.at);
                    if index == 0 || history[index - 1] != point {
                        history.insert(index, point);
                        if history.len() > 50000 {
                            history.remove(0);
                        }
                    }
                }
                self.notice.set(match snapshot.status {
                    "protocol_pending_capture" => Some("检测到待适配设备"),
                    "enumeration_error" => Some("暂时无法枚举 HID 设备"),
                    "interface_or_binding_unavailable" => Some("未找到通过校验的已关联接口"),
                    "model_confirmation_required" => Some("请在偏好设置中绑定接收器型号"),
                    "device_busy" => Some("采集接口暂时占用"),
                    _ => None,
                });
                *self.snapshot.borrow_mut() = snapshot;
            }
            Update::Notice(message) => {
                self.notice.set(Some(message));
            }
        }
    }
    fn sync_warnings(&self) {
        if let Some(view) = self.view.get() {
            let mut warnings = self.history_warnings.borrow().clone();
            warnings.extend_from_slice(&self.configuration.borrow().import_warnings);
            if self.image_failed.get() {
                warnings.push("无法载入自定义图片，请重新选择或清除。".into());
            }
            view.warnings.replace(warnings);
        }
    }
    fn update_view(&self, snapshot: &Snapshot) {
        if let Some(view) = self.view.get() {
            self.sync_warnings();
            let profile = self.active.lock().unwrap().profile.clone();
            let mut hint = receiver::hint(
                &self.discovery.borrow(),
                profile.as_ref(),
                snapshot.display_percent.is_some(),
                self.legacy_f1,
                view.receiver.borrow().as_ref(),
            );
            if let Some(receiver::Hint::Confirm { choice, .. }) = &hint
                && self
                    .configuration
                    .borrow()
                    .bindings
                    .contains_key(&choice.uid)
            {
                hint = None;
            }
            view.set_receiver(hint);
            view.set_legacy(
                self.demo.is_none() && profile.is_none() && !self.history.borrow().is_empty(),
            );
            view.refresh_busy.set(if self.closing.get().is_some() {
                Some("退出中…")
            } else {
                self.manual.get().map(|_| "刷新中…")
            });
            view.update(
                snapshot,
                if self.slow_exit.get() {
                    Some("仍在等待系统 I/O 返回，完成后将自动退出")
                } else if self.closing.get().is_some() {
                    Some("正在停止查询并关闭设备句柄…")
                } else if self.storage_failed.get() {
                    Some("采样或日志保存失败，请检查记录目录")
                } else {
                    self.notice.get()
                },
                self.demo.is_some(),
                &self.history.borrow(),
            );
        }
    }
    fn render(&self, hwnd: HWND) {
        self.refresh_display(hwnd, false);
    }
    fn refresh_display(&self, hwnd: HWND, worker: bool) {
        // Hidden worker updates also invalidate the last rendered dashboard.
        if let Some(view) = self.view.get() {
            view.invalidate_frame();
        }
        let snapshot = self.snapshot.borrow().clone();
        if !worker || unsafe { IsWindowVisible(hwnd) } != 0 {
            self.timed("view_update", || self.update_view(&snapshot));
            unsafe {
                InvalidateRect(hwnd, null(), 0);
            }
        }
        // Let the in-flight shell probe finish before touching the layered
        // window. READY always uses the latest snapshot, even after a burst.
        if worker
            && let Some(shell) = self.shell.get()
            && let Some(badge) = self.badge.get()
            && !self.tray.is_present()
            && badge.visible()
        {
            if badge.reading_changed(&snapshot) {
                shell.request();
            }
        } else {
            self.timed("indicator_sync", || self.sync_indicator(hwnd));
        }
        self.timed("indicator_tooltip", || {
            if let Some(badge) = self.badge.get() {
                badge.set_tooltip(&snapshot);
            }
            if self.tray.is_present() {
                self.tray.update(hwnd, &tooltip(&snapshot));
            }
        });
    }
    fn timed(&self, stage: &'static str, f: impl FnOnce()) {
        let started = std::time::Instant::now();
        f();
        if let Some(shell) = self.shell.get() {
            shell.trace_stage(stage, started.elapsed());
        }
    }
    fn paint(&self, hwnd: HWND, hdc: HDC) {
        if let Some(view) = self.view.get() {
            let selection = view.history();
            let state = self.snapshot.borrow();
            let history = self.history.borrow();
            let plot = selection.visible.then(|| {
                trend::plot(
                    &history,
                    selection.period,
                    selection.metric,
                    Local::now().fixed_offset(),
                    state.cycle_start,
                )
            });
            if view.settings_visible() {
                self.panel().position(
                    self.configuration.borrow().badge().offset,
                    self.badge.get().is_some_and(badge_window::Badge::unlocked),
                );
            }
            let config = self.configuration.borrow();
            view.paint(
                hwnd,
                hdc,
                &state,
                &history,
                (config.badge().enabled, config.prefs.threshold),
                plot.as_ref(),
            );
        }
    }
    fn set_badge(&self, hwnd: HWND, badge_prefs: BadgePrefs) -> Result<()> {
        let mut state = self.configuration.borrow().clone();
        state.badge = Some(badge_prefs);
        let result = self.persist(hwnd, state);
        self.panel()
            .set_badge(self.configuration.borrow().badge().enabled);
        result?;
        if !badge_prefs.enabled
            && let Some(badge) = self.badge.get()
        {
            badge.set_unlocked(false);
        }
        self.sync_indicator(hwnd);
        Ok(())
    }
    fn sync_indicator(&self, hwnd: HWND) {
        if self.view.get().is_none() {
            return;
        }
        let enabled = self.configuration.borrow().badge().enabled;
        let enabled =
            self.badge_auto && enabled && !self.alert_host.get() && self.badge.get().is_some();
        let layout = if !enabled {
            None
        } else if let Some(shell) = self.shell.get() {
            if shell.settling() && self.has_indicator() {
                return;
            }
            let layout = shell.layout.get();
            if layout.is_none() {
                shell.request();
            }
            // A cached layout can be reused for hover and drag updates,
            // but a z-order correction only applies to the fresh probe.
            layout.map(|mut layout| {
                layout.raise_badge = false;
                layout
            })
        } else {
            taskbar_layout::probe(
                self.badge
                    .get()
                    .map_or(null_mut(), badge_window::Badge::hwnd),
            )
        };
        self.reconcile_indicator(hwnd, layout, self.badge_light.get());
    }
    fn badge_tick(&self, hwnd: HWND, needed: bool) {
        let needed = self.badge_auto && needed;
        if self.badge_timer.get() == needed {
            return;
        }
        if needed {
            self.badge_timer
                .set(unsafe { SetTimer(hwnd, BADGE_TICK, 650, None) } != 0);
        } else {
            unsafe {
                KillTimer(hwnd, BADGE_TICK);
            }
            self.badge_timer.set(false);
        }
    }
    fn reconcile_indicator(&self, hwnd: HWND, layout: Option<taskbar_layout::Layout>, light: bool) {
        let badge = self.badge.get();
        let (prefs, low_threshold) = {
            let state = self.configuration.borrow();
            (state.badge(), state.prefs.threshold)
        };
        if prefs.enabled {
            self.badge_tick(hwnd, true);
        }
        if prefs.enabled
            && !self.alert_host.get()
            && let (Some(badge), Some(layout)) = (badge, layout)
        {
            if badge.tracking() && badge.visible() && !self.tray.is_present() {
                return;
            }
            let key = {
                let snapshot = self.snapshot.borrow();
                badge_art::Key {
                    percent: snapshot.display_percent,
                    stale: snapshot.cached,
                    light,
                    hovered: badge.hovered(),
                    unlocked: badge.unlocked(),
                    dpi: layout.dpi,
                    height: layout.height(),
                    low_threshold,
                }
            };
            if let Some(rect) = badge.placement(&layout, key, prefs.offset)
                && self.tray.unregister(hwnd)
                && badge.present(layout, rect, key)
            {
                return;
            }
        }
        // The two Windows presentation surfaces are switched in this order on every path.
        if badge.is_none_or(badge_window::Badge::hide) && !self.tray.is_present() {
            self.tray.register(hwnd, &self.tray_tooltip());
        }
        // A registered tray icon gets TaskbarCreated on Explorer restart.
        // Keep retrying if registration failed or a badge can return.
        self.badge_tick(hwnd, prefs.enabled || !self.tray.is_present());
    }
    fn receive_taskbar(&self, hwnd: HWND, shell: &shell::Shell) -> bool {
        if !shell.receive(&self.badge_light) {
            return false;
        }
        self.timed("indicator_ready", || {
            self.reconcile_indicator(hwnd, shell.layout.get(), self.badge_light.get())
        });
        true
    }
    fn refresh_taskbar(&self, hwnd: HWND) {
        if let Some(shell) = self.shell.get() {
            shell.change(hwnd);
        } else if self.badge_auto {
            self.badge_light.set(taskbar_layout::light_theme());
            self.sync_indicator(hwnd);
        }
    }
    fn has_indicator(&self) -> bool {
        self.tray.is_present() || self.badge.get().is_some_and(badge_window::Badge::visible)
    }
    fn indicator_menu(&self, hwnd: HWND, on_badge: bool) {
        let enabled = self.configuration.borrow().badge().enabled;
        let badge = self.badge.get().filter(|badge| on_badge && badge.visible());
        let owner = badge.map_or(hwnd, badge_window::Badge::hwnd);
        let action = self.tray.menu(
            owner,
            enabled,
            badge.map(badge_window::Badge::unlocked),
            self.manual.get().is_some(),
        );
        self.action(hwnd, action);
    }
    fn badge_error(&self, error: Box<dyn std::error::Error>) {
        self.panel().status(&format!("贴片设置未保存 · {error}"));
    }
    fn tray_tooltip(&self) -> String {
        tooltip(&self.snapshot.borrow())
    }
    fn show(&self, hwnd: HWND) {
        unsafe {
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
    fn toggle_window(&self, hwnd: HWND) {
        if self.has_indicator() && unsafe { IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 } {
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
        } else {
            self.show(hwnd);
        }
    }
    fn action(&self, hwnd: HWND, id: usize) {
        if self.closing.get().is_some() {
            return;
        }
        let id = if self.view.get().is_some_and(View::settings_visible) {
            unsafe {
                InvalidateRect(hwnd, null(), 0);
            }
            self.panel().dispatch(hwnd, id)
        } else {
            id
        };
        match id {
            0 => {}
            view::home::QUERY_DETAIL => {
                if let Some(view) = self.view.get() {
                    let detail = view.details.borrow().join("\n");
                    if !detail.is_empty() {
                        unsafe {
                            MessageBoxW(
                                hwnd,
                                wide(&detail).as_ptr(),
                                wide("查询详情").as_ptr(),
                                MB_OK | MB_ICONINFORMATION,
                            );
                        }
                    }
                }
            }
            READ_WARNINGS => {
                if let Some(view) = self.view.get() {
                    let text = view.warnings.borrow().join("\n");
                    if !text.is_empty() {
                        let body = format!(
                            "{text}\n\n只显示可读取的内容。请检查对应文件，修复后重启以重新读取。"
                        );
                        unsafe {
                            MessageBoxW(
                                hwnd,
                                wide(&body).as_ptr(),
                                wide("读取提示").as_ptr(),
                                MB_OK | MB_ICONWARNING,
                            );
                        }
                    }
                }
            }
            view::home::PERIOD_MENU | view::home::METRIC_MENU => {
                let entries: &[(usize, &str)] = if id == view::home::PERIOD_MENU {
                    &[
                        (view::HOUR, "最近 1 小时"),
                        (view::DAY, "最近 24 小时"),
                        (view::WEEK, "最近 7 天"),
                        (view::MONTH, "最近 30 天"),
                        (view::ALL, "全部记录"),
                        (view::CYCLE, "本周期"),
                    ]
                } else {
                    &[(view::PERCENT, "电量 %"), (view::VOLTAGE_TREND, "电压 V")]
                };
                if let Some(choice) = dialogs::choose_menu(
                    hwnd,
                    entries.iter().map(|&(id, name)| (id, name.to_owned())),
                ) {
                    self.action(hwnd, choice);
                }
            }
            settings_view::EXPORT_CYCLE | settings_view::EXPORT_HISTORY | settings_view::FOLDER
                if self.view.get().is_some_and(|v| v.history().visible) =>
            {
                if let Err(err) = self.settings_action(hwnd, id) {
                    show_error(&err.to_string());
                }
            }
            tray::OPEN => self.show(hwnd),
            tray::FOLDER => {
                if let Err(err) = self.settings_action(hwnd, settings_view::FOLDER) {
                    show_error(&err.to_string());
                }
            }
            tray::REFRESH | REFRESH => self.request(hwnd),
            view::home::PICK_MODEL | view::home::CONFIRM_MODEL | view::home::FEEDBACK => {
                if let Err(err) = self.receiver_action(hwnd, id) {
                    show_error(&err.to_string());
                }
            }
            view::home::DEVICE => {
                let profiles = self
                    .catalog
                    .borrow()
                    .profiles(&self.configuration.borrow().links);
                let entries = profiles
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        let role = if p.linked() {
                            "有线 + 无线"
                        } else if p.wired.is_some() {
                            "有线 USB"
                        } else {
                            "2.4G 无线"
                        };
                        let uid = p.uid();
                        (
                            i + 1,
                            format!(
                                "{} · {role} · {}",
                                self.catalog.borrow().name(p),
                                uid.chars()
                                    .skip(uid.chars().count().saturating_sub(8))
                                    .collect::<String>()
                            ),
                        )
                    })
                    .chain([(profiles.len() + 1, "管理设备档案…".into())])
                    .chain(
                        (!self.discovery.borrow().choices.is_empty())
                            .then(|| (profiles.len() + 2, "确认接收器型号…".into())),
                    );
                if let Some(i) = dialogs::choose_menu(hwnd, entries) {
                    if let Some(p) = profiles.get(i - 1) {
                        let mut state = self.configuration.borrow().clone();
                        if self.catalog.borrow().profiles(&state.links).contains(p) {
                            state.selected = Some(p.uid().into());
                            if self.commit_profiles(hwnd, state).is_err() {
                                self.notice.set(Some("无法保存设备档案"));
                                self.render(hwnd);
                            }
                        }
                    } else if i == profiles.len() + 2 {
                        if let Err(err) = self.settings_action(hwnd, settings_view::BIND) {
                            show_error(&err.to_string());
                        }
                    } else {
                        self.action(hwnd, settings_view::PAGE);
                    }
                }
            }
            settings_view::PICTURE if self.view.get().is_some_and(View::is_home) => {
                if let Err(err) = self.settings_action(hwnd, id) {
                    show_error(&err.to_string());
                }
            }
            tray::TOGGLE_BADGE => {
                let mut prefs = self.configuration.borrow().badge();
                prefs.enabled = !prefs.enabled;
                if let Err(error) = self.set_badge(hwnd, prefs) {
                    self.badge_error(error);
                }
                unsafe {
                    InvalidateRect(hwnd, null(), 0);
                }
            }
            tray::LOCK_BADGE => {
                if let Some(badge) = self.badge.get() {
                    badge.set_unlocked(!badge.unlocked());
                    self.sync_indicator(hwnd);
                }
            }
            tray::RESET_BADGE => {
                let mut prefs = self.configuration.borrow().badge();
                prefs.offset = None;
                if let Some(badge) = self.badge.get() {
                    badge.set_unlocked(false);
                }
                if let Err(error) = self.set_badge(hwnd, prefs) {
                    self.badge_error(error);
                }
            }
            tray::EXIT => self.begin_exit(hwnd),
            settings_view::APPLY
            | settings_view::TEST_NOTICE
            | settings_view::QUIET_FULLSCREEN
            | settings_view::AUTO
            | settings_view::SELECT_PROFILE
            | settings_view::LINK
            | settings_view::UNLINK
            | settings_view::FOLDER
            | settings_view::BIND
            | settings_view::PICTURE
            | settings_view::CLEAR_PICTURE
            | settings_view::OFFSET_UP
            | settings_view::OFFSET_DOWN
            | settings_view::POSITION
            | settings_view::EXPORT_HISTORY
            | settings_view::EXPORT_CYCLE
            | settings_view::EXPORT_DIAGNOSTICS
            | settings_view::TASKBAR_BADGE => {
                if self.view.get().is_some_and(View::settings_visible)
                    && let Err(error) = self.settings_action(hwnd, id)
                {
                    self.sync_profiles();
                    self.panel().settings(self.configuration.borrow().prefs);
                    self.panel().status(&format!("操作未保存 · {error}"));
                }
            }
            _ => {
                if let Some(view) = self.view.get() {
                    view.select(hwnd, id);
                }
            }
        }
    }
    fn cancel_worker(&self) {
        self.activity.borrow_mut().stop();
        self.manual.set(None);
        let mut active = self.active.lock().unwrap();
        active.suspended = true;
        active.bump();
        drop(active);
        self.request.borrow_mut().take();
    }
    fn begin_exit(&self, hwnd: HWND) {
        if self.closing.get().is_some() {
            return;
        }
        self.closing.set(Some(std::time::Instant::now()));
        self.cancel_worker();
        self.update_view(&self.snapshot.borrow());
        unsafe {
            InvalidateRect(hwnd, null(), 0);
            if SetTimer(hwnd, EXIT_POLL, 50, None) == 0 {
                // The normal post-loop join still protects outstanding I/O.
                DestroyWindow(hwnd);
                return;
            }
        }
        self.poll_exit(hwnd);
    }
    fn poll_exit(&self, hwnd: HWND) {
        let Some(start) = self.closing.get() else {
            return;
        };
        if self
            .worker
            .borrow()
            .as_ref()
            .is_none_or(std::thread::JoinHandle::is_finished)
        {
            unsafe {
                KillTimer(hwnd, EXIT_POLL);
                DestroyWindow(hwnd);
            }
        } else if start.elapsed() >= std::time::Duration::from_millis(1800)
            && !self.slow_exit.replace(true)
        {
            self.update_view(&self.snapshot.borrow());
            unsafe {
                if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
                InvalidateRect(hwnd, null(), 0);
            }
        }
    }
    fn schedule_device_refresh(&self, hotplug: bool) {
        if self.resume_at.get().is_none()
            && let Some(request) = self.request.borrow().as_ref()
            && self.devices.push(std::time::Instant::now(), hotplug)
        {
            // A full channel already guarantees a wake. Never wait for Active
            // or call window timer APIs from a synchronous device broadcast.
            let _ = request.try_send(());
        }
    }
}

fn trim_due(last: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    last.is_none_or(|at| now.saturating_duration_since(at) >= std::time::Duration::from_secs(60))
}
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        // The boxed App belongs to run() and outlives this HWND.
        let cs = unsafe { &*(l as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        }
        return 1;
    }
    let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const App;
    if state.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    }
    // App uses interior mutability with borrows released ahead of window API callbacks.
    let app = unsafe { &*state };
    let started = std::time::Instant::now();
    let result = dispatch_window(app, hwnd, msg, w, l);
    if let Some(shell) = app.shell.get() {
        shell.trace(msg, w, started.elapsed());
    }
    result
}
fn dispatch_window(app: &App, hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if app.closing.get().is_some() {
        match msg {
            WM_TIMER if w == EXIT_POLL => {
                app.poll_exit(hwnd);
                return 0;
            }
            WM_POWERBROADCAST | power::MESSAGE | WM_DEVICECHANGE => return 1,
            WM_TIMER | WM_CLOSE | UPDATE | WM_COMMAND | tray::MESSAGE | badge_window::MESSAGE => {
                return 0;
            }
            _ => {}
        }
    }
    if msg == app.tray.restart_message && msg != 0 {
        app.tray.forget_after_explorer_restart(hwnd);
        if let Some(badge) = app.badge.get() {
            badge.invalidate_surface();
        }
        app.refresh_taskbar(hwnd);
        if let Some(shell) = app.shell.get() {
            shell.layout.set(None);
        }
        if !app.has_indicator() {
            app.reconcile_indicator(hwnd, None, app.badge_light.get());
        }
        if !app.has_indicator() && unsafe { IsWindowVisible(hwnd) } == 0 && app.demo.is_none() {
            app.show(hwnd);
        }
        return 0;
    }
    match msg {
        WM_SETCURSOR
            if l as u16 == HTCLIENT as u16 && app.view.get().is_some_and(View::over_button) =>
        {
            unsafe {
                SetCursor(LoadCursorW(null_mut(), IDC_HAND));
            }
            1
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_CAPTURECHANGED | WM_RBUTTONUP => {
            if let Some(id) = app.view.get().and_then(|v| v.click(hwnd, msg, l)) {
                app.action(hwnd, id);
            }
            0
        }
        WM_SHOWWINDOW if w != 0 => unsafe {
            KillTimer(hwnd, RELEASE_SURFACE);
            if app.demo.is_none() {
                let snapshot = app.snapshot.borrow().clone();
                app.update_view(&snapshot);
                InvalidateRect(hwnd, null(), 0);
            }
            SetTimer(hwnd, RELATIVE_AGE, 30000, None);
            DefWindowProcW(hwnd, msg, w, l)
        },
        WM_SHOWWINDOW if w == 0 => {
            unsafe {
                KillTimer(hwnd, RELATIVE_AGE);
            }
            // Avoid recreating Direct2D resources on rapid hide/show cycles.
            if unsafe { SetTimer(hwnd, RELEASE_SURFACE, 1000, None) } == 0
                && let Some(v) = app.view.get()
            {
                v.release_surface();
            }
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
        WM_MOUSEMOVE | 0x02A3 | WM_MOUSEWHEEL => {
            if let Some(view) = app.view.get() {
                view.mouse(hwnd, msg, w, l);
            }
            0
        }
        WM_COMMAND => {
            let id = w & 0xffff;
            if id != settings_view::SELECT_PROFILE || (w >> 16) == CBN_SELCHANGE as usize {
                app.action(hwnd, id);
            }
            0
        }
        UPDATE => {
            // One posted message can drain multiple updates. Later messages
            // in the same burst must not redraw an empty queue.
            let mut dirty = false;
            for (generation, update) in app.updates.try_iter() {
                if app.active.lock().unwrap().generation != generation {
                    continue;
                }
                let stage = match &update {
                    Update::Watch(..) => "mouse_watch",
                    Update::Discovery(_) => "device_list",
                    Update::Data(_) => "reading",
                    Update::History(..) => "history",
                    Update::Storage(_) | Update::Notice(_) | Update::ManualDone(_) => "notice",
                };
                dirty |= !matches!(update, Update::Watch(..));
                app.timed(stage, || app.accept_worker(hwnd, generation, update));
            }
            if dirty {
                app.refresh_display(hwnd, true);
            }
            0
        }
        shell::ALERT_ALLOWED => {
            if app.closing.get().is_none() {
                app.check_alert(hwnd, alerts::Trigger::Allowed(w));
            }
            0
        }
        shell::READY => {
            if let Some(shell) = app.shell.get() {
                app.receive_taskbar(hwnd, shell);
            }
            0
        }
        WM_INPUT => {
            let ticket = app.activity.borrow_mut().input(l as _);
            if let Some(ticket) = ticket {
                app.wake(Wake::Activity(ticket));
            }
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
        WM_INPUT_DEVICE_CHANGE if w == GIDC_REMOVAL as usize => {
            if app.activity.borrow_mut().removed(l as _) {
                app.schedule_device_refresh(true);
            }
            0
        }
        WM_DEVICECHANGE => {
            match w as u32 {
                DBT_DEVNODES_CHANGED => app.schedule_device_refresh(false),
                DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE if l != 0 => {
                    // Only these two events carry a system-provided broadcast structure.
                    if let Some(registry) = &app.registry
                        && unsafe { known_interface(l, registry) }
                    {
                        app.schedule_device_refresh(true);
                    }
                }
                _ => {}
            }
            1
        }
        WM_POWERBROADCAST | power::MESSAGE => {
            if app.demo.is_none() {
                app.power_event(hwnd, msg, w);
            }
            1
        }
        WM_TIMER => {
            match w {
                RELEASE_SURFACE => unsafe {
                    KillTimer(hwnd, RELEASE_SURFACE);
                    // A previously queued timer can survive a reopen.
                    if IsWindowVisible(hwnd) == 0
                        && let Some(v) = app.view.get()
                    {
                        v.hide_surface();
                        // Return inactive pages once after hiding, never on each poll.
                        let now = std::time::Instant::now();
                        if app.badge_auto && trim_due(app.last_trim.get(), now) {
                            app.last_trim.set(Some(now));
                            SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
                        }
                    }
                },
                STEP_TIMER => {
                    if let Some(id) = app.view.get().and_then(|v| v.repeat(hwnd)) {
                        app.action(hwnd, id);
                    } else if unsafe {
                        windows_sys::Win32::UI::Input::KeyboardAndMouse::GetCapture()
                    } != hwnd
                    {
                        unsafe {
                            KillTimer(hwnd, STEP_TIMER);
                        }
                    }
                }
                RELATIVE_AGE
                    if app.view.get().is_some_and(View::is_home)
                        && unsafe { IsIconic(hwnd) } == 0 =>
                unsafe {
                    InvalidateRect(hwnd, null(), 0);
                },
                DEMO_TICK => app.request(hwnd),
                RESUME => {
                    // KillTimer cannot flush a WM_TIMER already in the queue.
                    let Some((due, _)) = app.resume_at.get() else {
                        return 0;
                    };
                    let remaining = due.saturating_duration_since(std::time::Instant::now());
                    if !remaining.is_zero()
                        && unsafe {
                            SetTimer(hwnd, RESUME, remaining.as_millis().max(1) as u32, None)
                        } != 0
                    {
                        return 0;
                    }
                    app.finish_resume(hwnd);
                }
                shell::SETTLE => {
                    if let Some(shell) = app.shell.get()
                        && shell.settle(hwnd)
                    {
                        shell.request();
                    }
                }
                TRAY_AGE => {
                    if app.tray.still_hovering(hwnd) && app.snapshot.borrow().last_read_at.is_some()
                    {
                        app.tray.update(hwnd, &app.tray_tooltip());
                    }
                }
                BADGE_TICK if app.badge_timer.get() => {
                    if let Some(shell) = app.shell.get() {
                        if app.configuration.borrow().badge().enabled && !app.alert_host.get() {
                            if !app.receive_taskbar(hwnd, shell) {
                                shell.request();
                            }
                        } else if !app.has_indicator() {
                            app.sync_indicator(hwnd);
                        }
                    } else {
                        app.sync_indicator(hwnd);
                    }
                }
                alerts::TIMER => app.check_alert(hwnd, alerts::Trigger::Timer),
                ALERT_HOST => {
                    unsafe {
                        KillTimer(hwnd, ALERT_HOST);
                    }
                    app.alert_host.set(false);
                    app.sync_indicator(hwnd);
                }
                _ => {}
            }
            0
        }
        tray::MESSAGE => {
            match (l as u32) & 0xffff {
                WM_MOUSEMOVE | NIN_POPUPOPEN => {
                    if app.tray.begin_hover(hwnd) {
                        app.tray.update(hwnd, &app.tray_tooltip());
                    }
                }
                NIN_POPUPCLOSE => app.tray.end_hover(hwnd),
                event @ (NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONUP | WM_LBUTTONDOWN
                | WM_LBUTTONDBLCLK) => {
                    if app.tray.activation.toggle(event, std::time::Instant::now()) {
                        app.toggle_window(hwnd);
                    } else if event == WM_LBUTTONDBLCLK {
                        app.show(hwnd);
                    }
                }
                WM_CONTEXTMENU | WM_RBUTTONUP => {
                    app.tray.end_hover(hwnd);
                    app.indicator_menu(hwnd, false)
                }
                _ => {}
            }
            0
        }
        badge_window::MESSAGE => {
            match w {
                badge_window::OPEN => app.toggle_window(hwnd),
                badge_window::MENU => app.indicator_menu(hwnd, true),
                badge_window::REDRAW => app.sync_indicator(hwnd),
                badge_window::MOVED => {
                    if let Ok(x) = i32::try_from(l) {
                        let mut prefs = app.configuration.borrow().badge();
                        prefs.offset = Some(x.max(0));
                        if let Err(error) = app.set_badge(hwnd, prefs) {
                            app.badge_error(error);
                            app.sync_indicator(hwnd);
                        }
                    }
                }
                _ => {}
            }
            0
        }
        WM_SETTINGCHANGE | WM_DISPLAYCHANGE | WM_THEMECHANGED | WM_FONTCHANGE | WM_TIMECHANGE => {
            if let Some(view) = app.view.get() {
                view.release_surface();
            }
            if matches!(msg, WM_SETTINGCHANGE | WM_DISPLAYCHANGE | WM_THEMECHANGED) {
                app.refresh_taskbar(hwnd);
            }
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
        WM_CLOSE => {
            if app.has_indicator() {
                unsafe {
                    ShowWindow(hwnd, SW_HIDE);
                }
            } else {
                app.begin_exit(hwnd);
            }
            0
        }
        WM_DESTROY => {
            if app.closing.get().is_none() {
                app.cancel_worker();
            }
            if let Some(badge) = app.badge.get() {
                badge.hide();
            }
            app.tray.unregister(hwnd);
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        WM_NCDESTROY => unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, msg, w, l)
        },
        WM_ERASEBKGND => 1,
        WM_SIZE => {
            if let Some(view) = app.view.get() {
                view.layout(hwnd);
            }
            0
        }
        WM_DPICHANGED => {
            if let Some(view) = app.view.get() {
                let _ = view.scale(hwnd, (w as u32) & 0xffff);
                let suggested = unsafe { &*(l as *const RECT) };
                unsafe {
                    SetWindowPos(
                        hwnd,
                        null_mut(),
                        suggested.left,
                        suggested.top,
                        suggested.right - suggested.left,
                        suggested.bottom - suggested.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            0
        }
        WM_CTLCOLORSTATIC => app
            .view
            .get()
            .map_or(unsafe { DefWindowProcW(hwnd, msg, w, l) }, |view| {
                view.colors(w as HDC, l as HWND)
            }),
        WM_PRINTCLIENT => {
            app.paint(hwnd, w as HDC);
            0
        }
        WM_PAINT => {
            unsafe {
                let mut paint: PAINTSTRUCT = zeroed();
                let hdc = BeginPaint(hwnd, &mut paint);
                app.paint(hwnd, hdc);
                EndPaint(hwnd, &paint);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

fn supported_hid(path: &str, registry: &crate::live::Registry) -> bool {
    let path = path.to_ascii_lowercase();
    let mut parts = path.split('#');
    if !parts.next().is_some_and(|v| v.ends_with(r"\hid")) {
        return false;
    }
    let Some(ids) = parts.next() else {
        return false;
    };
    let parse = |prefix: &str| {
        ids.split('&')
            .find_map(|s| s.strip_prefix(prefix))
            .filter(|s| s.len() == 4)
            .and_then(|s| u16::from_str_radix(s, 16).ok())
    };
    parse("vid_")
        .zip(parse("pid_"))
        .is_some_and(|(v, p)| registry.known(v, p))
}
// SAFETY: l is supplied by Windows for a WM_DEVICECHANGE arrival/removal.
unsafe fn known_interface(l: LPARAM, registry: &crate::live::Registry) -> bool {
    let hdr = unsafe { (l as *const DEV_BROADCAST_HDR).read_unaligned() };
    let offset = std::mem::offset_of!(DEV_BROADCAST_DEVICEINTERFACE_W, dbcc_name);
    let size = hdr.dbch_size as usize;
    if hdr.dbch_devicetype != DBT_DEVTYP_DEVICEINTERFACE
        || size < offset + 2
        || size > 65536
        || l % 2 != 0
    {
        return false;
    }
    let name = unsafe {
        std::slice::from_raw_parts(
            (l as *const u8).add(offset).cast::<u16>(),
            (size - offset) / 2,
        )
    };
    let count = name.iter().position(|u| *u == 0).unwrap_or(name.len());
    supported_hid(&String::from_utf16_lossy(&name[..count]), registry)
}

struct DeviceEvents(HDEVNOTIFY);
impl DeviceEvents {
    fn subscribe(hwnd: HWND) -> Self {
        let mut filter = DEV_BROADCAST_DEVICEINTERFACE_W {
            dbcc_size: size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
            dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE,
            ..Default::default()
        };
        unsafe {
            HidD_GetHidGuid(&mut filter.dbcc_classguid);
            Self(RegisterDeviceNotificationW(
                hwnd,
                (&filter as *const DEV_BROADCAST_DEVICEINTERFACE_W).cast(),
                DEVICE_NOTIFY_WINDOW_HANDLE,
            ))
        }
    }
}
impl Drop for DeviceEvents {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                UnregisterDeviceNotification(self.0);
            }
        }
    }
}

fn make_window(app: &App) -> Result<(HWND, HINSTANCE)> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(null());
        if instance.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let class = wide(CLASS);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hIcon: app.tray.handle(),
            hIconSm: app.tray.handle(),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: class.as_ptr(),
            ..zeroed()
        };
        if RegisterClassExW(&wc) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let dpi = GetDpiForSystem().max(96);
        let mut bounds = RECT {
            left: 0,
            top: 0,
            right: px(WIDTH, dpi),
            bottom: px(HEIGHT, dpi),
        };
        if AdjustWindowRectExForDpi(&mut bounds, STYLE, 0, 0, dpi) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut work = RECT::default();
        let (x, y) =
            if SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut work as *mut RECT).cast(), 0) != 0 {
                (
                    work.left + (work.right - work.left - bounds.right + bounds.left).max(0) / 2,
                    work.top + (work.bottom - work.top - bounds.bottom + bounds.top).max(0) / 2,
                )
            } else {
                (CW_USEDEFAULT, CW_USEDEFAULT)
            };
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            wide(TITLE).as_ptr(),
            STYLE,
            x,
            y,
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
            null_mut(),
            null_mut(),
            instance,
            (app as *const App).cast(),
        );
        if hwnd.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        Ok((hwnd, instance))
    }
}

fn smoke(app: &App, hwnd: HWND, path: &Path, page: SmokePage) -> Result<()> {
    if !app.tray.is_present() {
        return Err("The test shell did not register the tray icon.".into());
    }
    let frames = app.demo.as_ref().unwrap();
    let view = app.view.get().unwrap();
    let mut controls = Vec::new();
    let mut dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    if matches!(
        page,
        SmokePage::Overview96 | SmokePage::History96 | SmokePage::Settings96
    ) {
        let mut outer = RECT::default();
        let mut client = RECT::default();
        unsafe {
            GetWindowRect(hwnd, &mut outer);
            GetClientRect(hwnd, &mut client);
            SetWindowPos(
                hwnd,
                null_mut(),
                0,
                0,
                WIDTH + outer.right - outer.left - client.right,
                HEIGHT + outer.bottom - outer.top - client.bottom,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        dpi = 96;
        view.scale(hwnd, dpi)?;
    }
    let initial_points = app.history.borrow().len();
    for (i, frame) in frames.iter().enumerate() {
        app.apply(Update::Data(frame.clone()));
        app.render(hwnd);
        controls.push(view.read_controls());
        // Capture at the wireless frame, before the later wired sample enters the plot.
        if i == 2
            && matches!(
                page,
                SmokePage::Overview | SmokePage::Overview96 | SmokePage::Voltage
            )
        {
            let click = |x, y| unsafe {
                let pos = (px(y, dpi) << 16 | px(x, dpi)) as LPARAM;
                SendMessageW(hwnd, WM_LBUTTONDOWN, 1, pos);
                SendMessageW(hwnd, WM_LBUTTONUP, 0, pos);
            };
            click(905, 102);
            if view.home_selection().period != trend::Period::Cycle {
                return Err("Cycle selection failed".into());
            }
            click(856, 102);
            click(1014, 102);
            if view.home_selection().period != trend::Period::Week
                || view.home_selection().metric != trend::Metric::Voltage
            {
                return Err("Dashboard chart controls did not switch".into());
            }
            if page != SmokePage::Voltage {
                click(814, 102);
                click(969, 102);
                if view.home_selection().period != trend::Period::Day
                    || view.home_selection().metric != trend::Metric::Percent
                {
                    return Err("Dashboard controls did not reset".into());
                }
            }
            if page == SmokePage::Voltage {
                unsafe {
                    SendMessageW(
                        hwnd,
                        WM_MOUSEMOVE,
                        0,
                        ((px(183, dpi) << 16) | px(441, dpi)) as LPARAM,
                    );
                }
            }
            view::capture(view, hwnd, path)?;
            click(618, 28);
            if !view.history().visible
                || view.history().period != trend::Period::Month
                || view.history().metric != trend::Metric::Percent
            {
                return Err("History state leaked from overview".into());
            }
            click(708, 28);
            if !view.settings_visible() {
                return Err("Dashboard settings link failed".into());
            }
            app.action(hwnd, view::OVERVIEW);
        }
        if app.history.borrow().len() != initial_points + i + 1 - usize::from(i > 0) {
            return Err("A missing reading was counted as a history sample.".into());
        }
    }
    if controls[0][2] != "有线 USB"
        || controls[1][2] != "等待连接"
        || controls[2][2] != "2.4G 无线"
        || controls[3][2] != "有线 USB"
        || controls[2][1] != "4.008 V"
        || !controls[0][6].starts_with("每日约 ")
        || !controls[0][7].contains("实机验证")
        || !controls[2][8].contains("压降待确认")
        || controls[3][8].contains("压降待确认")
        || controls[0][0] != controls[1][0]
        || controls[0][1] != controls[1][1]
        || controls.iter().any(|r| r[4] != controls[0][4])
        || frames
            .iter()
            .any(|r| r.snapshot.profile != frames[0].snapshot.profile)
    {
        return Err("The native controls did not preserve the expected handover state.".into());
    }
    if page == SmokePage::Badge {
        badge_smoke(app, hwnd, path)?;
    } else if matches!(page, SmokePage::Settings | SmokePage::Settings96) {
        settings_smoke(app, hwnd, path)?;
    } else if matches!(page, SmokePage::History | SmokePage::History96) {
        use trend::{Metric, Period};
        let action = |id| unsafe { SendMessageW(hwnd, WM_COMMAND, id, 0) };
        action(view::HISTORY);
        if !view.history().visible {
            return Err("The History command did not open the trend page.".into());
        }
        for (id, period) in [
            (view::HOUR, Period::Hour),
            (view::MONTH, Period::Month),
            (view::ALL, Period::All),
        ] {
            action(id);
            if view.history().period != period {
                return Err("History range switch failed".into());
            }
        }
        view::capture_scroll_test(view, hwnd)?;
        for enabled in [false, true] {
            action(view::FIRMWARE);
            if view.home_selection().firmware_enabled() != enabled
                || view.history().firmware_enabled() != enabled
            {
                return Err("固件原报开关未同步到两张趋势图。".into());
            }
        }
        action(view::SCALE);
        action(view::SCALE);
        for (id, period) in [
            (view::DAY, Period::Day),
            (view::WEEK, Period::Week),
            (view::CYCLE, Period::Cycle),
        ] {
            action(id);
            for (id, metric) in [
                (view::PERCENT, Metric::Percent),
                (view::VOLTAGE_TREND, Metric::Voltage),
            ] {
                action(id);
                let selection = view.history();
                if selection.period != period || selection.metric != metric {
                    return Err("The History controls did not select the requested series.".into());
                }
                let plot = trend::plot(
                    &app.history.borrow(),
                    period,
                    metric,
                    Local::now().fixed_offset(),
                    app.snapshot.borrow().cycle_start,
                );
                if plot.gaps.is_empty() || plot.segments.len() < 2 {
                    return Err("The History series did not preserve the sleep gap.".into());
                }
            }
        }
        view::capture(view, hwnd, path)?;
        action(view::OVERVIEW);
        if view.history().visible {
            return Err("The Overview command did not return to current readings.".into());
        }
    }
    unsafe {
        SendMessageW(hwnd, WM_CLOSE, 0, 0);
    }
    if unsafe { IsWindow(hwnd) } == 0 || !app.tray.is_present() {
        return Err("Closing did not preserve the tray window.".into());
    }
    unsafe {
        SendMessageW(hwnd, WM_COMMAND, tray::EXIT, 0);
    }
    if unsafe { IsWindow(hwnd) } != 0 || app.tray.is_present() {
        return Err("Tray Exit did not remove the tray icon and destroy the window.".into());
    }
    Ok(())
}

fn settings_smoke(app: &App, hwnd: HWND, path: &Path) -> Result<()> {
    use settings_view as controls;
    let action = |id| unsafe { SendMessageW(hwnd, WM_COMMAND, id, 0) };
    let data = app.data.as_ref().unwrap();
    let store = app.store.as_ref().unwrap();
    let source = fs::read(data.join("battery_samples.v2.csv"))?;
    action(controls::PAGE);
    let view = app.view.get().unwrap();
    if !view.settings_visible() || app.catalog.borrow().profiles(&[]).len() != 2 {
        return Err("Settings did not display two standalone profiles.".into());
    }
    // Exercise empty-catalog discovery and startup selection through the real UI receiver.
    let mut discovery = Discovery::default();
    discovery.endpoints = app.catalog.borrow().endpoints.clone();
    let preferred = discovery
        .endpoints
        .iter()
        .find(|e| !e.wired)
        .unwrap()
        .uid
        .clone();
    discovery.preferred_uid = Some(preferred.clone());
    *app.catalog.borrow_mut() = Catalog::default();
    app.active.lock().unwrap().profile = None;
    let generation = app.active.lock().unwrap().generation;
    app.accept_worker(hwnd, generation, Update::Discovery(discovery));
    if store.load(data, false)?.selected.as_deref() != Some(preferred.as_str())
        || app
            .active
            .lock()
            .unwrap()
            .profile
            .as_ref()
            .map(Profile::uid)
            != Some(preferred.as_str())
    {
        return Err("First discovery did not restore the preferred profile.".into());
    }
    let prefs = Preferences {
        interval: 60,
        alerts: true,
        threshold: 30,
    };
    let badge = app.panel().badge_checked();
    for expected in [!badge, badge] {
        view::test_click(view, hwnd, 492, 125);
        if store.load(data, false)?.badge().enabled != expected
            || app.panel().badge_checked() != expected
        {
            return Err("Settings badge did not toggle and persist".into());
        }
    }
    let original = fs::read(path.with_extension("fixture").join("preview/settings.json"))?;
    for expected in [false, true] {
        view::test_click(view, hwnd, 1021, 200);
        if store.quiet_fullscreen()? != expected || app.panel().quiet_fullscreen.get() != expected {
            return Err("Full-screen preference did not persist".into());
        }
    }
    if original != fs::read(path.with_extension("fixture").join("preview/settings.json"))? {
        return Err("Full-screen preference modified 0.9.0 settings".into());
    }
    // Verify the actual button without sending desktop notifications from CI.
    {
        let initial = app.alert.get();
        view::test_click(view, hwnd, 413, 235);
        if !app.panel().message.borrow().contains("测试已提交") || app.alert.get() != initial {
            return Err("Test notification changed the low battery episode".into());
        }
    }
    let before = app.panel().edited().ok_or("Preferences missing")?.alerts;
    view::test_click(view, hwnd, 495, 235);
    if app.panel().edited().ok_or("Preferences missing")?.alerts == before {
        return Err("Alert switch failed".into());
    }
    action(controls::ALERT_TOGGLE);
    app.panel().settings(prefs);
    action(controls::APPLY);
    if store.load(data, false)?.prefs != prefs {
        return Err("The saved preferences did not reload.".into());
    }
    view::test_click(view, hwnd, 503, 264);
    if store.load(data, false)?.prefs.threshold != 31 {
        return Err("Threshold increment failed".into());
    }
    view::test_click(view, hwnd, 503, 281);
    unsafe {
        SendMessageW(hwnd, WM_TIMER, STEP_TIMER, 0);
    }
    if store.load(data, false)?.prefs != prefs {
        return Err("Threshold release failed".into());
    }
    let previous = app.active.lock().unwrap().generation;
    action(controls::LINK);
    let stale = Point {
        query_mode: String::new(),
        fallback_reason: None,
        at: Local::now().fixed_offset(),
        percent: 80,
        mv: Some(4060),
        source: None,
        firmware_percent: Some(80),
        estimated_percent: None,
        filtered_mv: None,
        extrapolated_low: false,
        charge_held: false,
        sag_pending: false,
        recovered: false,
    };
    app.accept_worker(
        hwnd,
        previous,
        Update::History(vec![stale], vec!["旧档案警告".into()]),
    );
    if !app.history.borrow().is_empty() || !app.history_warnings.borrow().is_empty() {
        return Err("A previous profile's samples leaked into the selected profile.".into());
    }
    let paired = store.load(data, false)?;
    if paired.links.len() != 1 || app.catalog.borrow().profiles(&paired.links).len() != 1 {
        return Err("Linking did not produce one shared profile.".into());
    }
    app.panel().check_selection_fonts(&view.fonts.borrow())?;
    let [interval, threshold, profile] = app.panel().selected_labels();
    if interval != "1 分钟" || threshold != "30%" || !profile.contains("有线 + 无线") {
        return Err("The native selectors did not expose the expected selection labels.".into());
    }
    view::capture(view, hwnd, path)?;
    action(controls::UNLINK);
    let unlinked = store.load(data, false)?;
    if !unlinked.links.is_empty()
        || app.catalog.borrow().profiles(&unlinked.links).len() != 2
        || fs::read(data.join("device_links.json"))? != b"[]"
        || fs::read(data.join("battery_samples.v2.csv"))? != source
    {
        return Err("Unlinking did not restore both profiles or changed source data.".into());
    }
    let standalone = app.catalog.borrow().profiles(&unlinked.links);
    let radio = standalone
        .iter()
        .position(|p| p.wired.is_none())
        .ok_or("Missing standalone radio fixture")?;
    unsafe {
        let picker = GetDlgItem(hwnd, controls::SELECT_PROFILE as i32);
        if picker.is_null() || SendMessageW(picker, CB_SETCURSEL, radio, 0) < 0 {
            return Err("The profile selector did not expose the standalone radio.".into());
        }
        let command = controls::SELECT_PROFILE | ((CBN_SELCHANGE as usize) << 16);
        SendMessageW(hwnd, WM_COMMAND, command, picker as LPARAM);
    }
    if store.load(data, false)?.selected.as_deref() != Some(standalone[radio].uid()) {
        return Err("Changing the standalone profile did not persist the selection.".into());
    }
    action(view::OVERVIEW);
    if view.settings_visible() {
        return Err("Overview did not close the settings panel.".into());
    }
    Ok(())
}

fn badge_smoke(app: &App, hwnd: HWND, path: &Path) -> Result<()> {
    let badge = app
        .badge
        .get()
        .ok_or("Failed to create the native layered badge")?;
    let store = app.store.as_ref().unwrap();
    let data = app.data.as_ref().unwrap();
    let action = |id| unsafe { SendMessageW(hwnd, WM_COMMAND, id, 0) };
    let dock = |light| app.reconcile_indicator(hwnd, Some(taskbar_layout::test_layout(120)), light);
    let verify = |show_badge| -> Result<()> {
        if badge.visible() != show_badge || app.tray.is_present() == show_badge {
            return Err("Expected exactly one active taskbar presentation surface.".into());
        }
        Ok(())
    };

    verify(false)?;
    dock(true);
    verify(true)?;
    unsafe {
        SendMessageW(hwnd, WM_CLOSE, 0, 0);
    }
    if unsafe { IsWindow(hwnd) } == 0 {
        return Err("The overview could not stay in the background with just the badge.".into());
    }
    verify(true)?;
    app.reconcile_indicator(hwnd, None, true);
    verify(false)?;
    dock(false);
    verify(true)?;

    app.alert_host.set(true);
    dock(false);
    verify(false)?;
    app.alert_host.set(false);
    dock(false);
    verify(true)?;

    action(tray::LOCK_BADGE);
    if !badge.unlocked() {
        return Err("The badge could not be unlocked.".into());
    }
    unsafe {
        SendMessageW(hwnd, badge_window::MESSAGE, badge_window::MOVED, 280);
    }
    if store.load(data, false)?.badge().offset != Some(280) {
        return Err("The dragged offset did not reload.".into());
    }
    dock(false);
    verify(true)?;
    action(tray::RESET_BADGE);
    if badge.unlocked() || store.load(data, false)?.badge().offset.is_some() {
        return Err("Reset did not lock the badge and clear its position.".into());
    }
    action(tray::TOGGLE_BADGE);
    dock(true);
    verify(false)?;
    if store.load(data, false)?.badge().enabled {
        return Err("The notification-area preference did not reload.".into());
    }
    action(tray::TOGGLE_BADGE);
    dock(true);
    verify(true)?;
    if !store.load(data, false)?.badge().enabled {
        return Err("The taskbar preference did not reload.".into());
    }

    badge.set_tooltip(&Snapshot {
        model_name: "ATK F1 V2 Ultimate (8K)".into(),
        display_percent: Some(96),
        estimated_percent: Some(96),
        firmware_percent: Some(95),
        voltage_mv: Some(4308),
        last_read_at: Some(Local::now().fixed_offset()),
        ..Default::default()
    });
    badge.verify_hover()?;
    badge_window::write_preview(path)?;
    app.reconcile_indicator(hwnd, None, true);
    verify(false)
}

pub fn run() -> Result<()> {
    if let [flag, path] = env::args_os().skip(1).collect::<Vec<_>>().as_slice() {
        if flag == "--smoke-data" {
            return crate::export::smoke(Path::new(path));
        }
        if flag == "--smoke-upgrade" {
            return upgrade::check(Path::new(path));
        }
    }
    let mode = mode()?;
    let (out, updates) = mpsc::channel();
    let _instance = if matches!(
        &mode,
        Mode::Live {
            state_dir: Some(_),
            ..
        }
    ) {
        Some(preview_lock()?)
    } else {
        None
    };
    let app = Box::new(App::new(&mode, updates)?);
    let (hwnd, instance) = make_window(&app)?;
    let setup = View::new(hwnd, instance, unsafe { GetDpiForWindow(hwnd) }.max(96));
    if let Err(error) = setup {
        unsafe {
            DestroyWindow(hwnd);
        }
        return Err(error.into());
    }
    let _ = app.view.set(setup.unwrap());
    if (app.badge_auto
        || matches!(
            mode,
            Mode::Smoke {
                page: SmokePage::Badge,
                ..
            }
        ))
        && let Ok(badge) = badge_window::Badge::new(hwnd, instance)
    {
        let _ = app.badge.set(badge);
    }
    app.init_panel();
    if let Some(path) = app.configuration.borrow().picture.as_deref()
        && app.view.get().unwrap().set_image(Some(path)).is_err()
    {
        app.image_failed.set(true);
        app.panel().status("无法载入已选图片，请重新选择。");
    }
    if app.badge_auto
        && let Ok(shell) = shell::Shell::start(
            hwnd,
            app.badge
                .get()
                .map_or(null_mut(), badge_window::Badge::hwnd),
            app.records.clone(),
        )
    {
        if app.configuration.borrow().badge().enabled {
            shell.layout.set(taskbar_layout::probe(null_mut()));
        }
        let _ = app.shell.set(shell);
    }
    app.render(hwnd);
    if let Mode::Smoke { output, page } = mode {
        let result = smoke(&app, hwnd, &output, page);
        if unsafe { IsWindow(hwnd) } != 0 {
            unsafe {
                DestroyWindow(hwnd);
            }
        }
        return result;
    }
    let _device_events = matches!(mode, Mode::Live { .. }).then(|| DeviceEvents::subscribe(hwnd));
    let _power_events = matches!(mode, Mode::Live { .. }).then(|| power::Subscription::new(hwnd));
    let minimized = matches!(
        mode,
        Mode::Live {
            minimized: true,
            ..
        }
    );
    match mode {
        Mode::Live { .. } => {
            let (request, rx) = mpsc::sync_channel(1);
            match worker::spawn(
                hwnd,
                app.records.clone().unwrap(),
                app.active.clone(),
                app.devices.clone(),
                rx,
                out,
            ) {
                Ok(thread) => *app.worker.borrow_mut() = Some(thread),
                Err(error) => {
                    unsafe {
                        DestroyWindow(hwnd);
                    }
                    return Err(error.into());
                }
            }
            *app.request.borrow_mut() = Some(request);
        }
        Mode::Demo => unsafe {
            SetTimer(hwnd, DEMO_TICK, 1900, None);
        },
        Mode::Smoke { .. } => unreachable!(),
    }
    if app.demo.is_some() {
        app.request(hwnd);
    }
    unsafe {
        if !minimized || !app.has_indicator() {
            ShowWindow(hwnd, SW_SHOWNORMAL);
            UpdateWindow(hwnd);
        } else if app.tray.is_present() && !app.configuration.borrow().badge().enabled {
            // A tray-only startup never receives WM_SHOWWINDOW(SW_HIDE).
            // Give the initial device scan time to finish. Showing the window
            // cancels this one-shot timer just like the normal hide path.
            SetTimer(hwnd, RELEASE_SURFACE, 3000, None);
        }
    }
    let mut message: MSG = unsafe { zeroed() };
    let mut exit = Ok(());
    loop {
        let result = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
        if result <= 0 {
            if result < 0 {
                exit = Err(io::Error::last_os_error().into());
            }
            break;
        }
        unsafe {
            if message.message == WM_KEYDOWN
                && message.hwnd == hwnd
                && matches!(message.wParam, 9 | 13 | 32 | 116 | 36 | 38 | 40)
            {
                if let Some(id) = app
                    .view
                    .get()
                    .and_then(|v| v.home_key(hwnd, message.wParam))
                {
                    app.action(hwnd, id);
                }
                continue;
            }
            if IsDialogMessageW(hwnd, &message) == 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
    app.active.lock().unwrap().bump();
    app.request.borrow_mut().take();
    if let Some(thread) = app.worker.borrow_mut().take() {
        let _ = thread.join();
    }
    if unsafe { IsWindow(hwnd) } != 0 {
        unsafe {
            DestroyWindow(hwnd);
        }
    }
    exit
}

pub fn show_error(error: &str) {
    if !env::args_os().any(|arg| {
        arg == "--smoke"
            || arg == "--smoke-data"
            || arg == "--smoke-upgrade"
            || arg == "--smoke-history"
            || arg == "--smoke-settings"
            || arg == "--smoke-badge"
    }) {
        unsafe {
            MessageBoxW(
                null_mut(),
                wide(error).as_ptr(),
                wide(TITLE).as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_suspends_badge_timer_and_reenables_it_for_recovery() -> Result<()> {
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                wide("STATIC").as_ptr(),
                null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                null_mut(),
                null(),
            )
        };
        assert!(!hwnd.is_null());
        let mut app = App::new(&Mode::Demo, mpsc::channel().1)?;
        app.tray = tray::Tray::new(true);
        app.configuration.borrow_mut().badge = Some(BadgePrefs {
            enabled: false,
            offset: None,
        });
        app.badge_tick(hwnd, true);
        assert!(app.badge_timer.get());
        app.reconcile_indicator(hwnd, None, false);
        assert!(app.tray.is_present() && !app.badge_timer.get());
        app.configuration.borrow_mut().badge = Some(BadgePrefs::default());
        app.reconcile_indicator(hwnd, None, false);
        assert!(app.badge_timer.get());
        app.badge_tick(hwnd, false);
        unsafe {
            DestroyWindow(hwnd);
        }
        Ok(())
    }
    #[test]
    fn hidden_trim_is_rate_limited() {
        let t = std::time::Instant::now();
        assert!(trim_due(None, t));
        assert!(!trim_due(Some(t), t + std::time::Duration::from_secs(59)));
        assert!(trim_due(Some(t), t + std::time::Duration::from_secs(60)));
    }
    #[test]
    fn device_broadcast_does_not_wait_for_the_collector_lock() -> Result<()> {
        let app = App::new(&Mode::Demo, mpsc::channel().1)?;
        let (tx, rx) = mpsc::sync_channel(1);
        *app.request.borrow_mut() = Some(tx);
        let _guard = app.active.lock().unwrap();
        for _ in 0..1000 {
            assert_eq!(
                dispatch_window(
                    &app,
                    null_mut(),
                    WM_DEVICECHANGE,
                    DBT_DEVNODES_CHANGED as usize,
                    0
                ),
                1
            );
        }
        assert_eq!(rx.try_iter().count(), 1);
        assert!(app.devices.take_due(std::time::Instant::now()).is_none());
        assert!(matches!(
            app.devices
                .take_due(std::time::Instant::now() + std::time::Duration::from_secs(5)),
            Some(Wake::Device)
        ));
        Ok(())
    }

    #[test]
    fn only_known_hid_arrivals_force_polling() {
        let reg = crate::live::Registry::load().unwrap();
        assert!(supported_hid(
            r"\\?\HID#VID_373B&PID_11D9&MI_01#fixture",
            &reg
        ));
        assert!(supported_hid(r"\\?\hid#vid_373b&pid_11e4#fixture", &reg));
        for path in [
            r"\\?\DISPLAY#VID_373B&PID_11D9",
            r"\\?\HID#VID_0000&PID_0000",
            r"\\?\HID#VID_373B&PID_11D90",
            r"\\?\SWD#MMDEVAPI",
        ] {
            assert!(!supported_hid(path, &reg));
        }
    }
    #[test]
    fn pending_discovery_clears_the_display_but_preserves_profile_history() {
        let (_, rx) = mpsc::channel();
        let app = App::new(&Mode::Demo, rx).unwrap();
        let frames = app.demo.as_ref().unwrap();
        let registry = crate::live::Registry::load().unwrap();
        let device = &registry.pending[&(0x373b, 0x1147)];
        app.discovery.borrow_mut().pending.push(device.clone());
        app.apply(Update::Data(frames[0].clone()));
        let previous = app.history.borrow().clone();

        // Pending hardware alongside a supported mouse must not hide its reading.
        app.discovery.borrow_mut().status = "ready";
        app.show_discovery_status(true);
        assert_eq!(app.snapshot.borrow().voltage_mv, Some(4040));
        app.discovery.borrow_mut().status = "protocol_pending_capture";
        app.show_discovery_status(true);
        assert!(app.snapshot.borrow().display_percent.is_none());
        assert!(app.snapshot.borrow().voltage_mv.is_none());
        assert!(app.snapshot.borrow().cycle_start.is_none());
        assert_eq!(*app.history.borrow(), previous);
        app.apply(Update::Data(frames[2].clone()));
        assert_eq!(app.snapshot.borrow().voltage_mv, Some(4008));
        assert!(app.notice.get().is_none());

        // No profile means there will be no subsequent reading to refresh the UI.
        app.show_discovery_status(false);
        assert!(app.tray_tooltip().contains(&device.name));
        assert!(!app.tray_tooltip().contains('%'));
        app.discovery.borrow_mut().pending.clear();
        app.discovery.borrow_mut().status = "receiver_absent";
        app.show_discovery_status(false);
        assert!(app.snapshot.borrow().model_name.is_empty());
        assert_eq!(app.notice.get(), Some("等待连接设备"));
    }
    #[test]
    fn storage_notice_survives_missing_samples() {
        let (_, rx) = mpsc::channel();
        let app = App::new(&Mode::Demo, rx).unwrap();
        app.apply(Update::Storage(Some("write failed".into())));
        app.apply(Update::Data(app.demo.as_ref().unwrap()[1].clone()));
        assert!(app.storage_failed.get());
        app.apply(Update::Storage(None));
        assert!(!app.storage_failed.get());
    }
    #[test]
    fn legacy_only_history_is_browsable_without_a_device_and_keeps_read_warnings() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = crate::storage::tests::fixture()?;
        let old = dir.join("old");
        fs::create_dir(&old)?;
        let csv = old.join("battery_history.csv");
        let bytes = concat!(
            "timestamp_local,percent_reported,voltage_mv,model\n",
            "2026-01-01T12:01:00+08:00,45,3850,ATK\n",
            "invalid,32,3700,ATK\n",
            "2026-01-01T12:02:00+08:00,135,4320,ATK\n",
            "2026-01-01T12:03:00+08:00,25,3870,Other\n"
        );
        fs::write(&csv, bytes)?;
        let v1 = old.join("battery_samples.v1.csv");
        fs::write(
            &v1,
            concat!(
                "schema_version,query_id,timestamp_local,device_id,percent_reported,packet_valid,percent_valid,voltage_raw\n",
                "1,test,2026-01-01T11:00:00+08:00,373b:11d9:radio,60,1,1,4040\n"
            ),
        )?;
        fs::write(old.join("device_links.json"), "[")?;
        let make = || {
            App::new(
                &Mode::Live {
                    data: old.clone(),
                    state_dir: None,
                    minimized: true,
                },
                mpsc::channel().1,
            )
        };
        let app = make()?;
        assert!(app.active.lock().unwrap().profile.is_none());
        assert!(app.catalog.borrow().endpoints.is_empty());
        assert_eq!(app.configuration.borrow().import_warnings.len(), 1);
        let history = app.history.borrow();
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].firmware_percent, Some(60));
        assert_eq!(history[2].percent, 25);
        assert_eq!(history[2].estimated_percent, None);
        let at = history[2].at;
        let plot = trend::plot(
            &history,
            trend::Period::All,
            trend::Metric::Percent,
            at,
            None,
        );
        assert_eq!(plot.samples, 0..3);
        app.discovery.borrow_mut().status = "receiver_absent";
        app.show_discovery_status(false);
        assert!(app.snapshot.borrow().display_percent.is_none());
        assert!(app.snapshot.borrow().cycle_start.is_none());
        assert_eq!(
            app.history_warnings.borrow().as_slice(),
            ["旧版 battery_history.csv 跳过 2 条无效记录"]
        );
        drop(history);
        let lock = fs::OpenOptions::new().read(true).share_mode(0).open(&v1)?;
        let partial = make()?;
        assert_eq!(partial.history.borrow().len(), 2);
        assert!(
            partial
                .history_warnings
                .borrow()
                .iter()
                .any(|s| s.contains("battery_samples.v1.csv 读取失败"))
        );
        drop(lock);
        assert_eq!(make()?.history.borrow().len(), 3);
        assert_eq!(fs::read(&csv)?, bytes.as_bytes());
        assert_eq!(fs::read(old.join("device_links.json"))?, b"[");
        assert_eq!(fs::read_dir(&old)?.count(), 3);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn only_matching_manual_acknowledgement_releases_refresh() {
        let app = App::new(&Mode::Demo, mpsc::channel().1).unwrap();
        app.manual.set(Some(17));
        app.apply(Update::ManualDone(16));
        app.apply(Update::Data(app.demo.as_ref().unwrap()[0].clone()));
        app.apply(Update::History(Vec::new(), vec!["bad row".into()]));
        app.apply(Update::Storage(None));
        app.apply(Update::Notice("自动查询"));
        assert_eq!(app.manual.get(), Some(17));
        app.active.lock().unwrap().bump();
        app.accept_worker(null_mut(), 0, Update::ManualDone(17));
        assert_eq!(app.manual.get(), Some(17));
        app.accept_worker(null_mut(), 1, Update::ManualDone(17));
        assert_eq!(app.manual.get(), None);
        assert_eq!(&*app.history_warnings.borrow(), &["bad row"]);
    }
}
