#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod api;
mod audio;
mod autostart;
mod config;
mod hotkeys;
mod markdown;
mod platform;
mod popup;
mod quick_popup;
mod richedit;
mod settings_ui;
mod speech;
mod voice_hud;

use anyhow::{ensure, Context, Result};
use config::{asr_credential, credential, Config};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use hotkeys::Hotkeys;
use settings_ui::{SettingsBridge, SettingsSnapshot};
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, OnceLock,
    },
    time::Instant,
};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem},
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

pub(crate) enum Action {
    Hotkey(GlobalHotKeyEvent, Result<platform::Target, String>),
    VoiceKeyDown(Result<platform::Target, String>),
    VoiceKeyUp {
        cancelled: bool,
    },
    VoiceAutoStop,
    VoiceCancel,
    Menu(MenuEvent),
    OpenSettings,
    Worker,
    QuickTranslateRequest {
        token: u64,
        text: String,
    },
    QuickTranslateDone {
        token: u64,
        to_english: bool,
        result: std::result::Result<String, String>,
    },
    SaveSettings {
        draft: Config,
        key: String,
        asr_key: String,
    },
    TestConnection {
        draft: Config,
        key: String,
    },
    TestAsrConnection {
        draft: Config,
        key: String,
        asr_key: String,
    },
    CancelTask,
    ClearResult,
    ClearTranslation,
    ClearVoiceResult,
    ShowLastTranslation,
    SetStatus {
        status: String,
        is_error: bool,
    },
}

thread_local! {
    static ACTIVE: RefCell<Weak<RefCell<App>>> = const { RefCell::new(Weak::new()) };
}
// Any callback thread can enqueue. Only the native dispatcher window accesses App.
static EVENTS: OnceLock<(mpsc::Sender<Action>, isize)> = OnceLock::new();
static DRAIN_RETRY_PENDING: AtomicBool = AtomicBool::new(false);

pub(crate) fn post_action(action: Action) {
    if let Some((sender, window)) = EVENTS.get() {
        if sender.send(action).is_ok() {
            platform::wake(*window);
        }
    }
}

pub(crate) fn drain_actions() {
    ACTIVE.with(|active| {
        let Some(shared) = active.borrow().upgrade() else {
            return;
        };
        let Ok(mut app) = shared.try_borrow_mut() else {
            // Avoid tight PostMessageW spin loops during synchronous Win32 reentrancy:
            // mark pending for the outer drain loop and schedule a coalesced 20ms timer fallback.
            DRAIN_RETRY_PENDING.store(true, Ordering::SeqCst);
            if let Some((_, window)) = EVENTS.get() {
                platform::schedule_drain_retry(*window);
            }
            return;
        };
        if let Some((_, window)) = EVENTS.get() {
            platform::cancel_drain_retry(*window);
        }
        loop {
            DRAIN_RETRY_PENDING.store(false, Ordering::SeqCst);
            while let Ok(action) = app.actions.try_recv() {
                app.handle_action(action);
            }
            if !DRAIN_RETRY_PENDING.swap(false, Ordering::SeqCst) {
                break;
            }
        }
        app.sync_tooltip();
        app.sync_settings_ui();
    });
}

fn icon(color: [u8; 3]) -> Icon {
    let mut rgba = vec![0; 32 * 32 * 4];
    for y in 0..32 {
        for x in 0..32 {
            let i = (y * 32 + x) * 4;
            let inside = (4..28).contains(&x) && (3..29).contains(&y);
            let f = (9..13).contains(&x) && (8..25).contains(&y)
                || (9..23).contains(&x) && (8..12).contains(&y)
                || (9..20).contains(&x) && (15..19).contains(&y);
            let c = if f { [17, 24, 32] } else { color };
            rgba[i..i + 3].copy_from_slice(&c);
            rgba[i + 3] = if inside { 255 } else { 0 };
        }
    }
    Icon::from_rgba(rgba, 32, 32).unwrap()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrayState {
    Ready,
    Working,
    Attention,
    Paused,
}

struct TrayIcons {
    ready: Icon,
    working: Icon,
    attention: Icon,
    paused: Icon,
}

impl TrayIcons {
    fn new() -> Self {
        Self {
            ready: icon([114, 232, 190]),
            working: icon([120, 176, 255]),
            attention: icon([255, 188, 110]),
            paused: icon([139, 154, 170]),
        }
    }
    fn get(&self, state: TrayState) -> Icon {
        match state {
            TrayState::Ready => self.ready.clone(),
            TrayState::Working => self.working.clone(),
            TrayState::Attention => self.attention.clone(),
            TrayState::Paused => self.paused.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobKind {
    Rewrite,
    Translate,
    Test,
    Voice,
    TestAsr,
}

struct ActiveRecording {
    recorder: audio::AudioRecorder,
    target: platform::Target,
}

enum WorkerEvent {
    Captured {
        input: String,
        kind: JobKind,
        request: u64,
    },
    Done {
        kind: JobKind,
        request: u64,
        text: Option<String>,
        status: String,
        success: bool,
    },
}

struct App {
    saved: Config,
    saved_key: String,
    saved_asr_key: String,
    dispatch_window: isize,
    manager: GlobalHotKeyManager,
    hotkeys: Hotkeys,
    translation_menu: MenuItem,
    translation_result: String,
    translation_source: String,
    pending_translation_source: String,
    voice_result: String,
    voice_hud: voice_hud::VoiceHud,
    voice_recorder: Option<ActiveRecording>,
    popup: popup::TranslationPopup,
    quick_popup: quick_popup::QuickTranslatePopup,
    popup_started: bool,
    request: u64,
    tray: TrayIcon,
    icons: TrayIcons,
    settings: MenuItem,
    quick_translate_menu: MenuItem,
    pause: MenuItem,
    cancel_menu: MenuItem,
    quit: MenuItem,
    paused: bool,
    busy: bool,
    active_job: Option<JobKind>,
    last_error: bool,
    status: String,
    last_tooltip: String,
    result: String,
    result_version: u64,
    translation_version: u64,
    voice_version: u64,
    save_version: u64,
    tx: mpsc::Sender<WorkerEvent>,
    rx: mpsc::Receiver<WorkerEvent>,
    cancel: Arc<AtomicBool>,
    started: Instant,
    exit_requested: bool,
    actions: mpsc::Receiver<Action>,
    config_notice: Option<String>,
    settings_bridge: Arc<SettingsBridge>,
    open_settings_on_start: bool,
}

impl App {
    fn new(mut saved: Config, mut load_error: Option<String>) -> Result<Self> {
        // Reflect the current executable's registered state, rather than silently
        // re-enabling a startup item the user removed outside the application.
        match autostart::is_enabled() {
            Ok(enabled) => saved.start_at_login = enabled,
            Err(error) => {
                saved.start_at_login = false;
                let detail = format!("无法读取开机启动状态：{error}");
                load_error = Some(match load_error {
                    Some(previous) => format!("{previous}；{detail}"),
                    None => detail,
                });
            }
        }
        let manager = GlobalHotKeyManager::new()?;
        let hotkeys =
            Hotkeys::from_config(&saved).or_else(|_| Hotkeys::from_config(&Config::default()))?;
        let registration = hotkeys.prepare(&manager, None);
        let paused = registration.is_err();
        let menu = Menu::new();
        let settings = MenuItem::new("打开 FluentKey / 设置", true, None);
        let quick_translate_menu = MenuItem::new("打开随手翻译", true, None);
        let translation_menu = MenuItem::new("查看最近中文翻译", false, None);
        let pause = MenuItem::new(
            if paused {
                "恢复快捷键"
            } else {
                "暂停快捷键"
            },
            true,
            None,
        );
        let cancel_menu = MenuItem::new("取消当前任务", false, None);
        let quit = MenuItem::new("退出 FluentKey", true, None);
        menu.append_items(&[
            &settings,
            &quick_translate_menu,
            &translation_menu,
            &pause,
            &cancel_menu,
            &quit,
        ])?;
        let icons = TrayIcons::new();
        let tray = TrayIconBuilder::new()
            .with_tooltip("FluentKey · 随手写，自然说")
            .with_icon(icons.get(if paused {
                TrayState::Paused
            } else {
                TrayState::Ready
            }))
            .with_menu(Box::new(menu))
            .build()?;
        let (tx, rx) = mpsc::channel();
        let saved_key = credential()
            .and_then(|e| Ok(e.get_password()?))
            .unwrap_or_default();
        let saved_asr_key = asr_credential()
            .and_then(|e| Ok(e.get_password()?))
            .unwrap_or_default();
        let open_settings_on_start =
            !config::config_path().exists() || load_error.is_some() || paused;
        let config_notice = load_error.clone();
        let status = if paused {
            "快捷键注册失败（可能已被占用），请修改并保存".into()
        } else {
            load_error.unwrap_or_else(|| "准备就绪 · 在输入框中按快捷键开始".into())
        };
        let wake = platform::dispatch_window()?;
        if !paused && saved.voice_enabled {
            let voice_key = platform::VoiceKey::from_config(&saved.voice_hotkey);
            let _ = platform::configure_voice_hotkey(wake, voice_key);
        }
        let (sender, actions) = mpsc::channel();
        EVENTS
            .set((sender, wake))
            .map_err(|_| anyhow::anyhow!("后台事件通道已初始化"))?;
        let mut popup = popup::TranslationPopup::default();
        popup.set_font(&saved.popup_font_family, saved.popup_font_size);
        let mut quick_popup = quick_popup::QuickTranslatePopup::default();
        quick_popup.set_font(&saved.popup_font_family, saved.popup_font_size);
        let started = Instant::now();
        let initial_snapshot = SettingsSnapshot {
            saved: saved.clone(),
            saved_key: saved_key.clone(),
            saved_asr_key: saved_asr_key.clone(),
            paused,
            busy: false,
            last_error: paused,
            status: status.clone(),
            result: String::new(),
            result_version: 0,
            translation_result: String::new(),
            translation_version: 0,
            voice_result: String::new(),
            voice_version: 0,
            save_version: 0,
            started,
            config_notice: config_notice.clone(),
        };
        let settings_bridge = SettingsBridge::new(initial_snapshot);
        Ok(Self {
            saved,
            saved_key,
            saved_asr_key,
            dispatch_window: wake,
            manager,
            hotkeys,
            translation_menu,
            translation_result: String::new(),
            translation_source: String::new(),
            pending_translation_source: String::new(),
            voice_result: String::new(),
            voice_hud: voice_hud::VoiceHud::default(),
            voice_recorder: None,
            popup,
            quick_popup,
            popup_started: false,
            request: 0,
            tray,
            icons,
            settings,
            quick_translate_menu,
            pause,
            cancel_menu,
            quit,
            paused,
            busy: false,
            active_job: None,
            last_error: paused,
            status,
            last_tooltip: String::new(),
            result: String::new(),
            result_version: 0,
            translation_version: 0,
            voice_version: 0,
            save_version: 0,
            tx,
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            started,
            exit_requested: false,
            actions,
            config_notice,
            settings_bridge,
            open_settings_on_start,
        })
    }

    fn snapshot(&self) -> SettingsSnapshot {
        SettingsSnapshot {
            saved: self.saved.clone(),
            saved_key: self.saved_key.clone(),
            saved_asr_key: self.saved_asr_key.clone(),
            paused: self.paused,
            busy: self.busy,
            last_error: self.last_error,
            status: self.status.clone(),
            result: self.result.clone(),
            result_version: self.result_version,
            translation_result: self.translation_result.clone(),
            translation_version: self.translation_version,
            voice_result: self.voice_result.clone(),
            voice_version: self.voice_version,
            save_version: self.save_version,
            started: self.started,
            config_notice: self.config_notice.clone(),
        }
    }

    fn sync_voice_hotkey(&self) {
        let key = if !self.paused && self.saved.voice_enabled {
            platform::VoiceKey::from_config(&self.saved.voice_hotkey)
        } else {
            None
        };
        let _ = platform::configure_voice_hotkey(self.dispatch_window, key);
    }

    fn sync_settings_ui(&self) {
        self.settings_bridge.update_snapshot(self.snapshot());
    }

    fn handle_action(&mut self, action: Action) {
        match action {
            Action::Hotkey(event, target) => {
                if !self.paused && self.voice_recorder.is_none() {
                    if event.id == self.hotkeys.quick_translate.id() {
                        self.open_quick_translate();
                    } else if !self.busy {
                        let kind = if event.id == self.hotkeys.rewrite.id() {
                            Some(JobKind::Rewrite)
                        } else if event.id == self.hotkeys.translate.id() {
                            Some(JobKind::Translate)
                        } else {
                            None
                        };
                        if let Some(kind) = kind {
                            match target {
                                Ok(target) => self.start(kind, Some(target), None),
                                Err(error) => {
                                    self.last_error = true;
                                    self.status = error.clone();
                                    self.set_tray_icon(TrayState::Attention);
                                    if kind == JobKind::Translate {
                                        self.show_translation_error(&error);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Action::VoiceKeyDown(target) => self.start_voice_recording(target),
            Action::VoiceKeyUp { cancelled } => {
                if cancelled {
                    self.cancel_voice_recording(false);
                } else {
                    self.finish_voice_recording();
                }
            }
            Action::VoiceAutoStop => self.finish_voice_recording(),
            Action::VoiceCancel => self.cancel_voice_recording(true),
            Action::Menu(event) => self.menu_event(event),
            Action::OpenSettings => self.open_settings(),
            Action::Worker => self.pump_worker(),
            Action::QuickTranslateRequest { token, text } => {
                self.run_quick_translate(token, text);
            }
            Action::QuickTranslateDone {
                token,
                to_english,
                result,
            } => {
                self.quick_popup
                    .finish(token, to_english, result.as_deref().map_err(|e| e.as_str()));
            }
            Action::SaveSettings {
                draft,
                key,
                asr_key,
            } => {
                if !self.busy && self.voice_recorder.is_none() {
                    if let Err(e) = self.save(draft, key, asr_key) {
                        self.last_error = true;
                        self.status = e.to_string();
                    }
                }
            }
            Action::TestConnection { draft, key } => {
                self.start(JobKind::Test, None, Some((draft, key)));
            }
            Action::TestAsrConnection {
                draft,
                key,
                asr_key,
            } => {
                self.start_test_asr(draft, key, asr_key);
            }
            Action::CancelTask => {
                if self.voice_recorder.is_some() {
                    self.cancel_voice_recording(true);
                } else if self.busy {
                    self.cancel.store(true, Ordering::SeqCst);
                    self.status = "已请求取消…".into();
                }
            }
            Action::ClearResult => {
                self.result.clear();
                self.result_version = self.result_version.wrapping_add(1);
            }
            Action::ClearTranslation => {
                self.translation_result.clear();
                self.translation_source.clear();
                self.translation_version = self.translation_version.wrapping_add(1);
                self.sync_tray_menu();
            }
            Action::ClearVoiceResult => {
                self.voice_result.clear();
                self.voice_version = self.voice_version.wrapping_add(1);
            }
            Action::ShowLastTranslation => {
                if !self.busy {
                    self.show_last_translation();
                }
            }
            Action::SetStatus { status, is_error } => {
                self.status = status;
                self.last_error = is_error;
            }
        }
    }

    fn set_tray_icon(&self, state: TrayState) {
        let _ = self.tray.set_icon(Some(self.icons.get(state)));
    }

    fn sync_tray_menu(&self) {
        self.pause.set_text(if self.paused {
            "恢复快捷键"
        } else {
            "暂停快捷键"
        });
        self.cancel_menu
            .set_enabled(self.busy || self.voice_recorder.is_some());
        self.translation_menu
            .set_enabled(!self.translation_result.is_empty());
    }

    fn sync_tooltip(&mut self) {
        if self.last_tooltip != self.status {
            self.last_tooltip = self.status.clone();
            let _ = self
                .tray
                .set_tooltip(Some(&format!("FluentKey · {}", self.status)));
        }
    }

    fn open_settings(&self) {
        self.settings_bridge.open_or_focus(self.snapshot());
    }

    fn save(&mut self, draft: Config, key: String, asr_key: String) -> Result<()> {
        draft.validate()?;
        ensure!(!key.trim().is_empty(), "请填写 API Key");
        if draft.voice_enabled && !draft.asr_use_same_provider {
            ensure!(!asr_key.trim().is_empty(), "请填写语音识别 API Key");
        }
        let hotkeys = Hotkeys::from_config(&draft)?;
        let added = hotkeys.prepare(
            &self.manager,
            if self.paused {
                None
            } else {
                Some(self.hotkeys)
            },
        )?;
        // Roll back new registration if persistence fails. Old shortcut keeps working.
        let persist = autostart::save_with(draft.start_at_login, || -> Result<()> {
            credential()?.set_password(key.trim())?;
            if !asr_key.trim().is_empty() {
                asr_credential()?.set_password(asr_key.trim())?;
            }
            draft.save()
        });
        if let Err(error) = persist {
            for key in added {
                let _ = self.manager.unregister(key);
            }
            return Err(error);
        }
        if !self.paused {
            for key in self.hotkeys.removals(hotkeys) {
                let _ = self.manager.unregister(key);
            }
        }
        self.hotkeys = hotkeys;
        self.popup.set_auto_close(draft.translation_auto_close);
        self.popup
            .set_font(&draft.popup_font_family, draft.popup_font_size);
        self.quick_popup.set_auto_close(draft.translation_auto_close);
        self.quick_popup
            .set_font(&draft.popup_font_family, draft.popup_font_size);
        self.saved = draft;
        self.saved_key = key.trim().to_owned();
        self.saved_asr_key = asr_key.trim().to_owned();
        self.save_version = self.save_version.wrapping_add(1);
        self.config_notice = None;
        self.paused = false;
        self.last_error = false;
        self.status = "已保存 · 快捷键已生效".into();
        self.sync_voice_hotkey();
        self.set_tray_icon(TrayState::Ready);
        self.sync_tray_menu();
        Ok(())
    }

    fn open_quick_translate(&mut self) {
        if self.exit_requested {
            return;
        }
        if let Err(error) = self.saved.validate() {
            self.last_error = true;
            self.status = error.to_string();
            self.open_settings();
            return;
        }
        if self.saved_key.trim().is_empty() {
            self.last_error = true;
            self.status = "请填写 API Key 并保存".into();
            self.open_settings();
            return;
        }
        self.popup.close();
        if let Err(error) =
            self.quick_popup
                .open(self.saved.translation_auto_close, |token, text| {
                    post_action(Action::QuickTranslateRequest { token, text });
                })
        {
            self.last_error = true;
            self.status = error.to_string();
        }
    }

    fn run_quick_translate(&self, token: u64, text: String) {
        let config = self.saved.clone();
        let key = self.saved_key.clone();
        let to_english = api::contains_chinese(&text);
        std::thread::spawn(move || {
            let result = api::quick_translate(&config, &key, &text).map_err(|e| e.to_string());
            post_action(Action::QuickTranslateDone {
                token,
                to_english,
                result,
            });
        });
    }

    fn show_translation_error(&mut self, error: &str) {
        self.request = self.request.wrapping_add(1);
        if self
            .popup
            .loading(self.request, self.saved.translation_auto_close)
            .is_ok()
        {
            self.popup.finish(self.request, Err(error));
        }
    }

    fn show_last_translation(&mut self) {
        if self.translation_result.is_empty() {
            self.status = "暂无中文译文，请先选中文字并按翻译快捷键".into();
            return;
        }
        self.request = self.request.wrapping_add(1);
        match self
            .popup
            .loading(self.request, self.saved.translation_auto_close)
        {
            Ok(()) => {
                self.popup.set_source(&self.translation_source);
                self.popup
                    .finish(self.request, Ok(&self.translation_result));
            }
            Err(error) => self.status = error.to_string(),
        }
    }

    fn start(
        &mut self,
        kind: JobKind,
        target: Option<platform::Target>,
        override_credentials: Option<(Config, String)>,
    ) {
        if self.busy || self.exit_requested {
            return;
        }
        let (config, key) = match override_credentials {
            Some((cfg, k)) => (cfg, k),
            None => (self.saved.clone(), self.saved_key.clone()),
        };
        if let Err(error) = config.validate() {
            self.last_error = true;
            self.status = error.to_string();
            self.open_settings();
            return;
        }
        if key.trim().is_empty() {
            self.last_error = true;
            self.status = "请填写 API Key 并保存".into();
            self.open_settings();
            return;
        }
        self.busy = true;
        self.active_job = Some(kind);
        self.last_error = false;
        self.started = Instant::now();
        self.cancel.store(false, Ordering::SeqCst);
        self.request = self.request.wrapping_add(1);
        let request = self.request;
        if kind == JobKind::Translate {
            self.popup.close();
            self.popup_started = false;
        }
        self.status = match kind {
            JobKind::Test => "正在测试连接…",
            JobKind::TestAsr => "正在测试语音识别接口…",
            JobKind::Rewrite => "正在读取输入框…",
            JobKind::Translate => "正在复制所选文字…",
            JobKind::Voice => "正在识别语音…",
        }
        .into();
        self.set_tray_icon(TrayState::Working);
        self.sync_tray_menu();
        let cancel = self.cancel.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let operation = || -> Result<(String, String, bool)> {
                // Install keyboard/mouse activity hooks only for the duration of capture/paste.
                let mut hooks = if kind != JobKind::Test {
                    Some(platform::acquire_input_hooks()?)
                } else {
                    None
                };
                let (destination, input) = match kind {
                    JobKind::Test => (None, "please check this connection".into()),
                    JobKind::Rewrite => {
                        let (target, text) = platform::capture(
                            target.context("未记录触发时的目标窗口")?,
                            config.max_chars,
                        )?;
                        (Some(target), text)
                    }
                    JobKind::Translate => (
                        None,
                        platform::capture_selection(
                            target.context("未记录触发时的目标窗口")?,
                            config.max_chars,
                        )?,
                    ),
                    JobKind::Voice | JobKind::TestAsr => unreachable!(),
                };
                ensure!(!cancel.load(Ordering::SeqCst), "已取消当前任务");
                let _ = tx.send(WorkerEvent::Captured {
                    kind,
                    request,
                    input: input.clone(),
                });
                post_action(Action::Worker);
                // Translate jobs no longer touch the source editor once text is captured.
                if kind == JobKind::Translate {
                    hooks = None;
                }
                let text = if kind == JobKind::Translate {
                    api::translate(&config, &key, &input)?
                } else {
                    api::rewrite(&config, &key, &input)?
                };
                ensure!(!cancel.load(Ordering::SeqCst), "已取消当前任务");
                let (status, success) = match kind {
                    JobKind::Translate => (
                        "中文翻译完成 · 可在悬浮窗复制，也可从托盘重新打开".into(),
                        true,
                    ),
                    JobKind::Test => ("连接成功 · 模型已返回结果".into(), true),
                    JobKind::Rewrite if config.auto_replace => match platform::paste(
                        destination.context("未记录回填目标")?,
                        &input,
                        &text,
                        &cancel,
                    ) {
                        Ok(()) => ("已确认替换 · 如需撤销，请在原输入框按 Ctrl+Z".into(), true),
                        Err(error) => (format!("{error} · 可打开面板复制结果"), false),
                    },
                    JobKind::Rewrite => {
                        ("改写完成 · 自动替换已关闭，可打开面板复制结果".into(), true)
                    }
                    JobKind::Voice | JobKind::TestAsr => unreachable!(),
                };
                drop(hooks);
                Ok((text, status, success))
            };
            let event = match operation() {
                Ok((text, status, success)) => WorkerEvent::Done {
                    kind,
                    request,
                    text: Some(text),
                    status,
                    success,
                },
                Err(error) => WorkerEvent::Done {
                    kind,
                    request,
                    text: None,
                    status: error.to_string(),
                    success: false,
                },
            };
            let _ = tx.send(event);
            post_action(Action::Worker);
        });
    }

    fn effective_asr_key(&self) -> &str {
        if self.saved.asr_use_same_provider {
            &self.saved_key
        } else {
            &self.saved_asr_key
        }
    }

    fn start_voice_recording(&mut self, target: Result<platform::Target, String>) {
        if self.paused
            || !self.saved.voice_enabled
            || self.busy
            || self.exit_requested
            || self.voice_recorder.is_some()
        {
            return;
        }
        let target = match target {
            Ok(t) => t,
            Err(error) => {
                self.last_error = true;
                self.status = error.clone();
                self.voice_hud.show_error(&error);
                self.set_tray_icon(TrayState::Attention);
                return;
            }
        };
        if let Err(error) = self.saved.validate_asr() {
            let msg = error.to_string();
            self.last_error = true;
            self.status = msg.clone();
            self.voice_hud.show_error(&msg);
            self.set_tray_icon(TrayState::Attention);
            return;
        }
        if self.effective_asr_key().trim().is_empty() {
            let msg = if self.saved.asr_use_same_provider {
                "请先在设置中填写 API Key"
            } else {
                "请先在“语音输入”页填写语音识别 API Key"
            };
            self.last_error = true;
            self.status = msg.into();
            self.voice_hud.show_error(msg);
            self.set_tray_icon(TrayState::Attention);
            return;
        }
        match audio::AudioRecorder::start(|| post_action(Action::VoiceAutoStop)) {
            Ok(recorder) => {
                self.voice_hud.show_recording(recorder.level_handle());
                self.voice_recorder = Some(ActiveRecording { recorder, target });
                self.last_error = false;
                self.status = "正在录音… 松开触发键结束，按 Esc 取消".into();
                self.set_tray_icon(TrayState::Working);
                self.sync_tray_menu();
            }
            Err(error) => {
                let msg = error.to_string();
                self.last_error = true;
                self.status = msg.clone();
                self.voice_hud.show_error(&msg);
                self.set_tray_icon(TrayState::Attention);
            }
        }
    }

    fn cancel_voice_recording(&mut self, allow_cancel_transcribing: bool) {
        if let Some(active) = self.voice_recorder.take() {
            active.recorder.cancel();
            self.voice_hud.hide();
            self.last_error = false;
            self.status = "已取消语音录音".into();
            self.set_tray_icon(if self.paused {
                TrayState::Paused
            } else {
                TrayState::Ready
            });
            self.sync_tray_menu();
            return;
        }
        if allow_cancel_transcribing && self.busy && self.active_job == Some(JobKind::Voice) {
            self.cancel.store(true, Ordering::SeqCst);
            self.voice_hud.hide();
            self.status = "已取消语音识别".into();
        }
    }

    fn finish_voice_recording(&mut self) {
        let Some(active) = self.voice_recorder.take() else {
            return;
        };
        let elapsed_ms = active.recorder.elapsed_ms();
        let recorded = match active.recorder.stop() {
            Ok(rec) => rec,
            Err(error) => {
                let msg = error.to_string();
                self.last_error = true;
                self.status = msg.clone();
                self.voice_hud.show_error(&msg);
                self.set_tray_icon(TrayState::Attention);
                self.sync_tray_menu();
                return;
            }
        };
        if (recorded.duration_ms < audio::MIN_RECORDING_MS && elapsed_ms < audio::MIN_RECORDING_MS)
            || recorded.wav.len() <= 44
        {
            self.voice_hud.hide();
            self.last_error = false;
            self.status = "准备就绪".into();
            self.set_tray_icon(if self.paused {
                TrayState::Paused
            } else {
                TrayState::Ready
            });
            self.sync_tray_menu();
            return;
        }

        let config = self.saved.clone();
        let asr_key = self.effective_asr_key().to_owned();
        let target = active.target;
        self.busy = true;
        self.active_job = Some(JobKind::Voice);
        self.last_error = false;
        self.started = Instant::now();
        self.cancel.store(false, Ordering::SeqCst);
        self.request = self.request.wrapping_add(1);
        let request = self.request;
        self.voice_hud.show_transcribing();
        self.status = if recorded.auto_stopped {
            "已达最长录音时长，正在识别语音…".into()
        } else {
            "正在识别语音…".into()
        };
        self.set_tray_icon(TrayState::Working);
        self.sync_tray_menu();

        let cancel = self.cancel.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let event = match api::transcribe_asr(&config, &asr_key, &recorded.wav) {
                Ok(text) => {
                    if cancel.load(Ordering::SeqCst) {
                        WorkerEvent::Done {
                            kind: JobKind::Voice,
                            request,
                            text: None,
                            status: "已取消语音识别".into(),
                            success: false,
                        }
                    } else {
                        match platform::insert_text(target, &text, &cancel) {
                            Ok(()) => WorkerEvent::Done {
                                kind: JobKind::Voice,
                                request,
                                text: Some(text),
                                status: "语音输入完成 · 已插入到光标处".into(),
                                success: true,
                            },
                            Err(error) => WorkerEvent::Done {
                                kind: JobKind::Voice,
                                request,
                                text: Some(text),
                                status: error.to_string(),
                                success: false,
                            },
                        }
                    }
                }
                Err(error) => WorkerEvent::Done {
                    kind: JobKind::Voice,
                    request,
                    text: None,
                    status: error.to_string(),
                    success: false,
                },
            };
            let _ = tx.send(event);
            post_action(Action::Worker);
        });
    }

    fn start_test_asr(&mut self, draft: Config, key: String, asr_key: String) {
        if self.busy || self.exit_requested || self.voice_recorder.is_some() {
            return;
        }
        if let Err(error) = draft.validate_asr() {
            self.last_error = true;
            self.status = error.to_string();
            return;
        }
        let effective_key = if draft.asr_use_same_provider {
            key
        } else {
            asr_key
        };
        if effective_key.trim().is_empty() {
            self.last_error = true;
            self.status = if draft.asr_use_same_provider {
                "请先填写 API Key".into()
            } else {
                "请先填写语音识别 API Key".into()
            };
            return;
        }
        self.busy = true;
        self.active_job = Some(JobKind::TestAsr);
        self.last_error = false;
        self.started = Instant::now();
        self.cancel.store(false, Ordering::SeqCst);
        self.request = self.request.wrapping_add(1);
        let request = self.request;
        self.status = "正在测试语音识别接口…".into();
        self.set_tray_icon(TrayState::Working);
        self.sync_tray_menu();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let event = match api::test_asr(&draft, &effective_key) {
                Ok(msg) => WorkerEvent::Done {
                    kind: JobKind::TestAsr,
                    request,
                    text: None,
                    status: msg,
                    success: true,
                },
                Err(error) => WorkerEvent::Done {
                    kind: JobKind::TestAsr,
                    request,
                    text: None,
                    status: error.to_string(),
                    success: false,
                },
            };
            let _ = tx.send(event);
            post_action(Action::Worker);
        });
    }

    fn toggle_pause(&mut self) {
        if self.busy || self.voice_recorder.is_some() {
            self.status = "请先取消或等待当前任务结束".into();
            return;
        }
        let result = if self.paused {
            self.hotkeys.prepare(&self.manager, None).map(|_| ())
        } else {
            self.hotkeys.unregister(&self.manager)
        };
        match result {
            Ok(()) => {
                self.paused = !self.paused;
                self.last_error = false;
                self.status = if self.paused {
                    "已暂停快捷键"
                } else {
                    "准备就绪"
                }
                .into();
                self.sync_voice_hotkey();
                self.set_tray_icon(if self.paused {
                    TrayState::Paused
                } else {
                    TrayState::Ready
                });
                self.sync_tray_menu();
            }
            Err(e) => self.status = format!("快捷键操作失败：{e}"),
        }
    }

    fn exit(&mut self) {
        // No worker is active here, so clipboard and input-hook guards have finished restoring.
        if let Some(active) = self.voice_recorder.take() {
            active.recorder.cancel();
        }
        let _ = platform::configure_voice_hotkey(self.dispatch_window, None);
        let _ = self.tray.set_visible(false);
        self.settings_bridge.close_if_open();
        unsafe {
            popup::close_active();
            voice_hud::close_active();
        }
        platform::quit_message_loop();
    }

    fn menu_event(&mut self, event: MenuEvent) {
        if event.id == self.settings.id() {
            self.open_settings();
        } else if event.id == self.quick_translate_menu.id() {
            self.open_quick_translate();
        } else if event.id == self.translation_menu.id() {
            self.show_last_translation();
        } else if event.id == self.pause.id() {
            self.toggle_pause();
        } else if event.id == self.cancel_menu.id() {
            if self.voice_recorder.is_some() {
                self.cancel_voice_recording(true);
            } else {
                self.cancel.store(true, Ordering::SeqCst);
                self.status = "已请求取消，等待当前操作结束…".into();
            }
        } else if event.id == self.quit.id() {
            if let Some(active) = self.voice_recorder.take() {
                active.recorder.cancel();
                self.voice_hud.hide();
            }
            self.cancel.store(true, Ordering::SeqCst);
            self.exit_requested = true;
            self.status = "正在退出，等待当前操作安全收尾…".into();
            if !self.busy {
                self.exit();
            }
        }
    }

    fn pump_worker(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                WorkerEvent::Captured {
                    kind,
                    request,
                    input,
                } => {
                    if kind == JobKind::Translate {
                        self.pending_translation_source = input;
                        self.status = "正在翻译为中文…".into();
                        self.popup_started = true;
                        if let Err(error) = self
                            .popup
                            .loading(request, self.saved.translation_auto_close)
                        {
                            self.status = error.to_string();
                        }
                    } else {
                        self.status = "正在优化英文… 请保持原输入框焦点".into();
                    }
                }
                WorkerEvent::Done {
                    kind,
                    request,
                    text,
                    status,
                    success,
                } => {
                    self.busy = false;
                    self.active_job = None;
                    self.last_error = !success;
                    self.status = status;
                    if self.exit_requested {
                        self.exit();
                        return;
                    }
                    if kind == JobKind::Translate {
                        if !self.popup_started {
                            let _ = self
                                .popup
                                .loading(request, self.saved.translation_auto_close);
                        }
                        match text {
                            Some(text) => {
                                self.translation_source = self.pending_translation_source.clone();
                                self.popup.set_source(&self.translation_source);
                                self.popup.finish(request, Ok(&text));
                                self.translation_result = text;
                                self.translation_version =
                                    self.translation_version.wrapping_add(1);
                            }
                            None => {
                                self.popup.finish(request, Err(&self.status));
                            }
                        }
                    } else if kind == JobKind::Voice {
                        if let Some(text) = text {
                            let preview = truncate_preview(&text, 18);
                            self.voice_result = text;
                            self.voice_version = self.voice_version.wrapping_add(1);
                            if success {
                                self.voice_hud.show_done(&format!("已输入：{preview}"));
                            } else {
                                self.voice_hud.show_error(&self.status);
                            }
                        } else if self.cancel.load(Ordering::SeqCst) {
                            self.voice_hud.hide();
                        } else {
                            self.voice_hud.show_error(&self.status);
                        }
                    } else if kind == JobKind::TestAsr {
                        // Status bar already updated; nothing extra to store.
                    } else if let Some(text) = text {
                        self.result = text;
                        self.result_version = self.result_version.wrapping_add(1);
                    }
                    self.set_tray_icon(if self.paused {
                        TrayState::Paused
                    } else if success {
                        TrayState::Ready
                    } else {
                        TrayState::Attention
                    });
                    self.sync_tray_menu();
                }
            }
        }
    }
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let single_line = text.replace(['\r', '\n'], " ");
    let mut chars = single_line.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn show_startup_error(error: &anyhow::Error) {
    let title: Vec<u16> = "FluentKey 启动失败\0".encode_utf16().collect();
    let message: Vec<u16> = format!("{error}\n\n请检查桌面会话和系统托盘是否可用。\0")
        .encode_utf16()
        .collect();
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
            std::ptr::null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONERROR,
        );
    }
}

fn main() {
    // Named mutex avoids duplicate tray icons and shortcut ownership surprises.
    let name: Vec<u16> = "Local\\FluentKey.SingleInstance\0".encode_utf16().collect();
    let mutex = unsafe {
        windows_sys::Win32::System::Threading::CreateMutexW(std::ptr::null(), 0, name.as_ptr())
    };
    if mutex.is_null() {
        return;
    }
    if unsafe { windows_sys::Win32::Foundation::GetLastError() } == 183 {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(mutex);
        }
        return;
    }

    platform::enable_dpi_awareness();

    let (saved, error) = match Config::load_with_notice() {
        Ok(loaded) => loaded,
        Err(e) => (
            Config::default(),
            Some(format!("配置读取失败，请重新设置：{e}")),
        ),
    };

    let app = match App::new(saved, error) {
        Ok(app) => Rc::new(RefCell::new(app)),
        Err(error) => {
            show_startup_error(&error);
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(mutex);
            }
            return;
        }
    };

    ACTIVE.with(|active| *active.borrow_mut() = Rc::downgrade(&app));

    GlobalHotKeyEvent::set_event_handler(Some(|event: GlobalHotKeyEvent| {
        if event.state == HotKeyState::Pressed {
            // Snapshot the destination before any foreground UI changes.
            let target = platform::Target::current().map_err(|error| error.to_string());
            post_action(Action::Hotkey(event, target));
        }
    }));
    MenuEvent::set_event_handler(Some(|event| post_action(Action::Menu(event))));
    TrayIconEvent::set_event_handler(Some(|event| {
        if matches!(
            event,
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            }
        ) {
            post_action(Action::OpenSettings);
        }
    }));

    app.borrow_mut().sync_tooltip();
    if app.borrow().open_settings_on_start {
        app.borrow().open_settings();
    }

    // Pure Win32 message loop: sleeps in the kernel with 0% CPU when idle.
    platform::run_message_loop();

    ACTIVE.with(|active| *active.borrow_mut() = Weak::new());
    drop(app);
    unsafe {
        windows_sys::Win32::Foundation::CloseHandle(mutex);
    }
    std::process::exit(0);
}
