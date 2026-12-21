#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod api;
mod autostart;
mod config;
mod hotkeys;
mod markdown;
mod platform;
mod popup;
mod quick_popup;
mod richedit;
mod speech;

use anyhow::{ensure, Context, Result};
use config::{credential, Config};
use eframe::egui::{self, Color32, RichText};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use hotkeys::Hotkeys;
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

const MINT: Color32 = Color32::from_rgb(114, 232, 190);
const WORKING_BLUE: Color32 = Color32::from_rgb(120, 176, 255);
const AMBER: Color32 = Color32::from_rgb(255, 188, 110);
const MUTED: Color32 = Color32::from_rgb(135, 153, 173);
const PANEL_BG: Color32 = Color32::from_rgb(17, 24, 32);
const INPUT_BG: Color32 = Color32::from_rgb(13, 20, 28);
const BORDER_COLOR: Color32 = Color32::from_rgb(43, 53, 66);
const SHORTCUT_BG: Color32 = Color32::from_rgb(23, 38, 43);
const SHORTCUT_BORDER: Color32 = Color32::from_rgb(52, 88, 76);
const PRIVACY_BG: Color32 = Color32::from_rgb(32, 37, 42);

enum Action {
    Hotkey(GlobalHotKeyEvent, Result<platform::Target, String>),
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
}
thread_local! {
    static ACTIVE: RefCell<Weak<RefCell<App>>> = const { RefCell::new(Weak::new()) };
}
// Any callback thread can enqueue. Only the native dispatcher window accesses App.
static EVENTS: OnceLock<(mpsc::Sender<Action>, isize)> = OnceLock::new();
fn post_action(action: Action) {
    if let Some((sender, window)) = EVENTS.get() {
        if sender.send(action).is_ok() {
            platform::wake(*window);
        }
    }
}
fn drain_actions() {
    ACTIVE.with(|active| {
        let Some(shared) = active.borrow().upgrade() else {
            return;
        };
        let Ok(mut app) = shared.try_borrow_mut() else {
            // Reentrant Win32 callbacks must retry even while the UI is hidden.
            if let Some((_, window)) = EVENTS.get() {
                platform::wake(*window);
            }
            return;
        };
        let ctx = app.context.clone();
        while let Ok(action) = app.actions.try_recv() {
            match action {
                Action::Hotkey(event, target) => {
                    if !app.paused {
                        if event.id == app.hotkeys.quick_translate.id() {
                            app.open_quick_translate(&ctx);
                        } else if !app.busy {
                            let kind = if event.id == app.hotkeys.rewrite.id() {
                                Some(JobKind::Rewrite)
                            } else if event.id == app.hotkeys.translate.id() {
                                Some(JobKind::Translate)
                            } else {
                                None
                            };
                            if let Some(kind) = kind {
                                match target {
                                    Ok(target) => app.start(&ctx, kind, Some(target)),
                                    Err(error) => {
                                        app.last_error = true;
                                        app.status = error.clone();
                                        app.set_tray_icon(TrayState::Attention);
                                        if kind == JobKind::Translate {
                                            app.show_translation_error(&error);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Action::Menu(event) => app.menu_event(event, &ctx),
                Action::OpenSettings => app.show(&ctx),
                Action::Worker => app.pump_worker(),
                Action::QuickTranslateRequest { token, text } => {
                    app.run_quick_translate(token, text);
                }
                Action::QuickTranslateDone {
                    token,
                    to_english,
                    result,
                } => {
                    app.quick_popup
                        .finish(token, to_english, result.as_deref().map_err(|e| e.as_str()));
                }
            }
        }
        app.sync_tooltip();
        ctx.request_repaint();
    });
}
struct Shell(Rc<RefCell<App>>);
impl eframe::App for Shell {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.0.borrow_mut().update(ctx, frame);
    }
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
fn load_chinese_font() -> Option<Vec<u8>> {
    [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyhl.ttc",
        r"C:\Windows\Fonts\simhei.ttf",
    ]
    .into_iter()
    .find_map(|path| std::fs::read(path).ok())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobKind {
    Rewrite,
    Translate,
    Test,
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
    draft: Config,
    key: String,
    saved_key: String,
    show_key: bool,
    manager: GlobalHotKeyManager,
    hotkeys: Hotkeys,
    translation_menu: MenuItem,
    translation_result: String,
    translation_source: String,
    pending_translation_source: String,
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
    last_error: bool,
    visible: bool,
    status: String,
    last_tooltip: String,
    result: String,
    tx: mpsc::Sender<WorkerEvent>,
    rx: mpsc::Receiver<WorkerEvent>,
    cancel: Arc<AtomicBool>,
    started: Instant,
    tab: usize,
    recording_hotkey: Option<usize>,
    exit_requested: bool,
    context: egui::Context,
    actions: mpsc::Receiver<Action>,
    activity: platform::ActivityMonitor,
    config_notice: Option<String>,
    installed_fonts: Vec<String>,
}
impl App {
    fn new(
        cc: &eframe::CreationContext<'_>,
        mut saved: Config,
        mut load_error: Option<String>,
    ) -> Result<Self> {
        let ctx = &cc.egui_ctx;
        let activity = platform::ActivityMonitor::new()?;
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
        ctx.set_theme(egui::Theme::Dark);
        ctx.set_visuals(egui::Visuals::dark());
        let mut style = (*ctx.style()).clone();
        style.spacing.item_spacing = egui::vec2(12., 12.);
        style.spacing.button_padding = egui::vec2(14., 8.);
        style.spacing.interact_size.y = 32.;
        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(14.));
        style
            .text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(14.));
        style.visuals.panel_fill = PANEL_BG;
        style.visuals.extreme_bg_color = INPUT_BG;
        style.visuals.widgets.inactive.rounding = egui::Rounding::same(6.);
        style.visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1., BORDER_COLOR);
        style.visuals.widgets.hovered.rounding = egui::Rounding::same(6.);
        style.visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1., MINT);
        style.visuals.selection.bg_fill = Color32::from_rgb(42, 103, 88);
        style.visuals.widgets.active.bg_fill = Color32::from_rgb(42, 103, 88);
        ctx.set_style(style);
        if let Some(bytes) = load_chinese_font() {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("Chinese".into(), egui::FontData::from_owned(bytes));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "Chinese".into());
            ctx.set_fonts(fonts);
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
        let key = credential()
            .and_then(|e| Ok(e.get_password()?))
            .unwrap_or_default();
        let saved_key = key.clone();
        let visible = !config::config_path().exists() || load_error.is_some() || paused;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(visible));
        let config_notice = load_error.clone();
        let status = if paused {
            "快捷键注册失败（可能已被占用），请修改并保存".into()
        } else {
            load_error.unwrap_or_else(|| "准备就绪 · 在输入框中按快捷键开始".into())
        };
        let wake = platform::dispatch_window()?;
        let (sender, actions) = mpsc::channel();
        EVENTS
            .set((sender, wake))
            .map_err(|_| anyhow::anyhow!("后台事件通道已初始化"))?;
        let mut popup = popup::TranslationPopup::default();
        popup.set_font(&saved.popup_font_family, saved.popup_font_size);
        let mut quick_popup = quick_popup::QuickTranslatePopup::default();
        quick_popup.set_font(&saved.popup_font_family, saved.popup_font_size);
        let installed_fonts = platform::installed_fonts();
        Ok(Self {
            draft: saved.clone(),
            saved,
            key,
            saved_key,
            show_key: false,
            manager,
            hotkeys,
            translation_menu,
            translation_result: String::new(),
            translation_source: String::new(),
            pending_translation_source: String::new(),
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
            last_error: paused,
            visible,
            status,
            last_tooltip: String::new(),
            result: String::new(),
            tx,
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            started: Instant::now(),
            tab: 0,
            recording_hotkey: None,
            exit_requested: false,
            context: ctx.clone(),
            actions,
            activity,
            config_notice,
            installed_fonts,
        })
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
        self.cancel_menu.set_enabled(self.busy);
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
    fn show(&mut self, ctx: &egui::Context) {
        self.visible = true;
        platform::show_settings();
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }
    fn save(&mut self) -> Result<()> {
        self.draft.validate()?;
        ensure!(!self.key.trim().is_empty(), "请填写 API Key");
        let hotkeys = Hotkeys::from_config(&self.draft)?;
        let added = hotkeys.prepare(
            &self.manager,
            if self.paused {
                None
            } else {
                Some(self.hotkeys)
            },
        )?;
        // Roll back new registration if persistence fails. Old shortcut keeps working.
        let persist = autostart::save_with(self.draft.start_at_login, || -> Result<()> {
            credential()?.set_password(self.key.trim())?;
            self.draft.save()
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
        self.popup.set_auto_close(self.draft.translation_auto_close);
        self.popup
            .set_font(&self.draft.popup_font_family, self.draft.popup_font_size);
        self.quick_popup
            .set_auto_close(self.draft.translation_auto_close);
        self.quick_popup
            .set_font(&self.draft.popup_font_family, self.draft.popup_font_size);
        self.saved = self.draft.clone();
        self.saved_key = self.key.trim().to_owned();
        self.config_notice = None;
        self.paused = false;
        self.last_error = false;
        self.status = "已保存 · 快捷键已生效".into();
        self.set_tray_icon(TrayState::Ready);
        self.sync_tray_menu();
        Ok(())
    }
    fn open_quick_translate(&mut self, ctx: &egui::Context) {
        if self.exit_requested {
            return;
        }
        if let Err(error) = self.saved.validate() {
            self.last_error = true;
            self.status = error.to_string();
            self.show(ctx);
            return;
        }
        if self.saved_key.trim().is_empty() {
            self.last_error = true;
            self.status = "请填写 API Key 并保存".into();
            self.show(ctx);
            return;
        }
        self.popup.close();
        if let Err(error) = self.quick_popup.open(
            self.saved.translation_auto_close,
            |token, text| {
                post_action(Action::QuickTranslateRequest { token, text });
            },
        ) {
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
    fn start(&mut self, ctx: &egui::Context, kind: JobKind, target: Option<platform::Target>) {
        if self.busy || self.exit_requested {
            return;
        }
        let config = if kind == JobKind::Test {
            self.draft.clone()
        } else {
            self.saved.clone()
        };
        if let Err(error) = config.validate() {
            self.last_error = true;
            self.status = error.to_string();
            self.show(ctx);
            return;
        }
        let key = if kind == JobKind::Test {
            self.key.clone()
        } else {
            self.saved_key.clone()
        };
        if key.trim().is_empty() {
            self.last_error = true;
            self.status = "请填写 API Key 并保存".into();
            self.show(ctx);
            return;
        }
        self.busy = true;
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
            JobKind::Rewrite => "正在读取输入框…",
            JobKind::Translate => "正在复制所选文字…",
        }
        .into();
        self.set_tray_icon(TrayState::Working);
        self.sync_tray_menu();
        let cancel = self.cancel.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let operation = || -> Result<(String, String, bool)> {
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
                };
                ensure!(!cancel.load(Ordering::SeqCst), "已取消当前任务");
                let _ = tx.send(WorkerEvent::Captured {
                    kind,
                    request,
                    input: input.clone(),
                });
                post_action(Action::Worker);
                ctx.request_repaint();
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
                };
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
            ctx.request_repaint();
        });
    }
    fn toggle_pause(&mut self) {
        if self.busy {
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
    fn exit(&mut self) -> ! {
        // No worker is active here, so clipboard guards have finished restoring.
        let _ = self.tray.set_visible(false);
        // Close native windows before terminating; active worker guards finished.
        unsafe {
            popup::close_active();
        }
        self.activity.stop();
        std::process::exit(0)
    }
    fn menu_event(&mut self, event: MenuEvent, ctx: &egui::Context) {
        if event.id == self.settings.id() {
            self.show(ctx);
        } else if event.id == self.quick_translate_menu.id() {
            self.open_quick_translate(ctx);
        } else if event.id == self.translation_menu.id() {
            self.show_last_translation();
        } else if event.id == self.pause.id() {
            self.toggle_pause();
        } else if event.id == self.cancel_menu.id() {
            self.cancel.store(true, Ordering::SeqCst);
            self.status = "已请求取消，等待当前操作结束…".into();
        } else if event.id == self.quit.id() {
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
                    self.last_error = !success;
                    self.status = status;
                    if self.exit_requested {
                        self.exit();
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
                            }
                            None => {
                                self.popup.finish(request, Err(&self.status));
                            }
                        }
                    } else if let Some(text) = text {
                        self.result = text;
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
impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            self.visible = false;
            self.recording_hotkey = None;
        }
        self.pump_worker();
        self.sync_tooltip();
        if !self.visible {
            return;
        }
        if let Some(target) = self.recording_hotkey {
            if let Some(captured) = capture_egui_hotkey(ctx) {
                match captured {
                    Some(combo) => {
                        if target == 0 {
                            self.draft.hotkey = combo;
                        } else if target == 1 {
                            self.draft.translation_hotkey = combo;
                        } else {
                            self.draft.quick_translate_hotkey = combo;
                        }
                        self.recording_hotkey = None;
                    }
                    None => self.recording_hotkey = None,
                }
            }
        }
        let dirty = self.draft != self.saved || self.key != self.saved_key;
        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(24.))
            .show(ctx, |ui| {
                ui.add_space(4.);
                ui.horizontal(|ui| {
                    paint_brand_badge(ui, 38.);
                    ui.add_space(6.);
                    ui.vertical(|ui| {
                        ui.label(RichText::new("FluentKey").size(24.).strong());
                        ui.label(
                            RichText::new(concat!(
                                "v",
                                env!("CARGO_PKG_VERSION"),
                                " · 随手写，自然说。"
                            ))
                            .size(12.)
                            .color(MUTED),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (label, color) = if self.busy {
                            ("● WORKING", WORKING_BLUE)
                        } else if self.paused {
                            ("● PAUSED", MUTED)
                        } else if self.last_error {
                            ("● ATTENTION", AMBER)
                        } else {
                            ("● READY", MINT)
                        };
                        status_pill(ui, label, color);
                    });
                });
                ui.add_space(10.);
                egui::Frame::none()
                    .fill(SHORTCUT_BG)
                    .stroke(egui::Stroke::new(1., SHORTCUT_BORDER))
                    .rounding(egui::Rounding::same(10.))
                    .inner_margin(14.)
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(self.saved.hotkey.replace("Key", ""))
                                    .size(18.)
                                    .color(MINT)
                                    .strong(),
                            );
                            ui.label("输入框 → 英文润色 → 原位替换");
                        });
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(self.saved.translation_hotkey.replace("Key", ""))
                                    .size(18.)
                                    .color(MINT)
                                    .strong(),
                            );
                            ui.label("选中文字 → 中文翻译 → 悬浮窗");
                        });
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(
                                    self.saved.quick_translate_hotkey.replace("Key", ""),
                                )
                                .size(18.)
                                .color(MINT)
                                .strong(),
                            );
                            ui.label("任意界面 → 随手翻译弹窗（外语译中文 / 含中文译英文）");
                        });
                        ui.label(
                            RichText::new("中文翻译只读取当前选区，可用于聊天记录或网页，不会替换原文。")
                                .size(12.)
                                .color(Color32::from_rgb(164, 184, 182)),
                        );
                    });
                ui.add_space(6.);
                ui.horizontal(|ui| {
                    for (index, label) in
                        ["连接与快捷键", "写作规则", "英文结果", "中文译文"]
                            .into_iter()
                            .enumerate()
                    {
                        let active = self.tab == index;
                        let text = RichText::new(label)
                            .color(if active { MINT } else { MUTED })
                            .strong();
                        let response = ui.add(
                            egui::Button::new(text)
                                .fill(Color32::TRANSPARENT)
                                .stroke(egui::Stroke::NONE),
                        );
                        if response.clicked() {
                            self.tab = index;
                            self.recording_hotkey = None;
                        }
                        if active {
                            let rect = response.rect;
                            ui.painter().line_segment(
                                [
                                    egui::pos2(rect.left() + 4., rect.bottom()),
                                    egui::pos2(rect.right() - 4., rect.bottom()),
                                ],
                                egui::Stroke::new(2., MINT),
                            );
                        }
                    }
                });
                ui.separator();
                if let Some(notice) = &self.config_notice {
                    ui.label(RichText::new(notice).color(AMBER));
                }
                egui::ScrollArea::vertical()
                    .max_height((ui.available_height() - 104.).max(100.))
                    .show(ui, |ui| {
                        if self.tab == 0 {
                            ui.add_enabled_ui(!self.busy, |ui| {
                                ui.checkbox(
                                    &mut self.draft.start_at_login,
                                    "开机启动（登录 Windows 后在托盘运行）",
                                );
                                ui.label(
                                    RichText::new("勾选或取消后点击“保存设置”生效；请将程序放在固定目录。")
                                        .size(12.)
                                        .color(MUTED),
                                );
                                ui.separator();
                                ui.horizontal(|ui| {
                                    ui.label("常用预设：");
                                    for (name, url, model_hint) in [
                                        ("OpenAI", "https://api.openai.com/v1", "gpt-4o-mini"),
                                        ("DeepSeek", "https://api.deepseek.com/v1", "deepseek-chat"),
                                        ("Ollama (本机)", "http://127.0.0.1:11434/v1", "llama3.2"),
                                    ] {
                                        if ui.small_button(name).clicked() {
                                            self.draft.base_url = url.into();
                                            if self.draft.model.trim().is_empty() {
                                                self.draft.model = model_hint.into();
                                            }
                                        }
                                    }
                                });
                                field(
                                    ui,
                                    "Base URL",
                                    &mut self.draft.base_url,
                                    "https://your-provider.com/v1",
                                );
                                ui.label(
                                    RichText::new("自动追加 /chat/completions，也支持填写完整端点。")
                                        .size(12.)
                                        .color(MUTED),
                                );
                                ui.label("API Key");
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.key)
                                            .password(!self.show_key)
                                            .desired_width(475.),
                                    );
                                    ui.checkbox(&mut self.show_key, "显示");
                                });
                                ui.label(
                                    RichText::new("Key 保存在 Windows 凭据管理器，不写入配置文件。")
                                        .size(12.)
                                        .color(MUTED),
                                );
                                field(
                                    ui,
                                    "Model · 填写供应商提供的模型 ID",
                                    &mut self.draft.model,
                                    "例如 gpt-4o-mini / deepseek-chat",
                                );
                                hotkey_field(
                                    ui,
                                    "英文润色快捷键",
                                    &mut self.draft.hotkey,
                                    "Alt+KeyF",
                                    0,
                                    &mut self.recording_hotkey,
                                );
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("中文翻译快捷键")
                                            .size(14.),
                                    );
                                    if ui.small_button("⇅ 互换快捷键").clicked() {
                                        std::mem::swap(
                                            &mut self.draft.hotkey,
                                            &mut self.draft.translation_hotkey,
                                        );
                                        self.recording_hotkey = None;
                                    }
                                });
                                hotkey_input_row(
                                    ui,
                                    &mut self.draft.translation_hotkey,
                                    "Alt+KeyD",
                                    1,
                                    &mut self.recording_hotkey,
                                );
                                hotkey_field(
                                    ui,
                                    "随手翻译快捷键（任意界面唤起输入弹窗）",
                                    &mut self.draft.quick_translate_hotkey,
                                    "Alt+KeyC",
                                    2,
                                    &mut self.recording_hotkey,
                                );
                                ui.checkbox(
                                    &mut self.draft.translation_auto_close,
                                    "点击悬浮窗外的其他位置时自动关闭",
                                );
                                ui.horizontal(|ui| {
                                    ui.label("弹窗字体");
                                    egui::ComboBox::from_id_salt("popup_font_family")
                                        .width(210.)
                                        .selected_text(&self.draft.popup_font_family)
                                        .show_ui(ui, |ui| {
                                            for font in &self.installed_fonts {
                                                ui.selectable_value(
                                                    &mut self.draft.popup_font_family,
                                                    font.clone(),
                                                    font,
                                                );
                                            }
                                        });
                                    ui.label("字号");
                                    ui.add(
                                        egui::DragValue::new(&mut self.draft.popup_font_size)
                                            .range(8..=24)
                                            .suffix(" pt"),
                                    );
                                });
                                ui.label(
                                    RichText::new("示例：Alt+KeyF、Control+Shift+KeyE。也可点击“录制”直接按下组合键。")
                                        .size(12.)
                                        .color(MUTED),
                                );
                                ui.horizontal(|ui| {
                                    ui.label("超时 / 秒");
                                    ui.add(
                                        egui::DragValue::new(&mut self.draft.timeout_secs)
                                            .range(5..=120),
                                    );
                                    ui.label("字符上限");
                                    ui.add(
                                        egui::DragValue::new(&mut self.draft.max_chars)
                                            .range(1..=50000),
                                    );
                                });
                                ui.checkbox(
                                    &mut self.draft.auto_replace,
                                    "英文润色完成后自动替换输入框中的文字",
                                );
                            });
                            ui.add_space(4.);
                            egui::Frame::none()
                                .fill(PRIVACY_BG)
                                .rounding(egui::Rounding::same(8.))
                                .inner_margin(10.)
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.label(
                                        RichText::new("英文润色发送整个输入框；中文翻译仅发送当前所选文字；随手翻译发送弹窗内输入的文字。三者都使用已配置的 API，请避免输入敏感信息。")
                                            .size(12.)
                                            .color(Color32::from_rgb(201, 188, 164)),
                                    );
                                });
                        } else if self.tab == 1 {
                            ui.label("保持原意 · 美式口语 · IT 行业表达 · 只输出译文");
                            ui.add_enabled(
                                !self.busy,
                                egui::TextEdit::multiline(&mut self.draft.prompt)
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(12),
                            );
                            if ui
                                .add_enabled(!self.busy, egui::Button::new("恢复默认规则"))
                                .clicked()
                            {
                                self.draft.prompt = config::PROMPT.into();
                            }
                            ui.separator();
                            ui.label("选中文字 → 简体中文翻译规则");
                            ui.add_enabled(
                                !self.busy,
                                egui::TextEdit::multiline(&mut self.draft.translation_prompt)
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(8),
                            );
                            if ui
                                .add_enabled(!self.busy, egui::Button::new("恢复中文翻译规则"))
                                .clicked()
                            {
                                self.draft.translation_prompt = config::TRANSLATION_PROMPT.into();
                            }
                        } else if self.tab == 2 {
                            ui.horizontal(|ui| {
                                ui.label("仅保留本次运行中的最近一个结果，退出即清除。");
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "{} 字符",
                                                self.result.chars().count()
                                            ))
                                            .size(12.)
                                            .color(MUTED),
                                        );
                                    },
                                );
                            });
                            ui.add(
                                egui::TextEdit::multiline(&mut self.result)
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(13),
                            );
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(!self.result.is_empty(), egui::Button::new("复制结果"))
                                    .clicked()
                                {
                                    self.status = match arboard::Clipboard::new()
                                        .and_then(|mut c| c.set_text(self.result.clone()))
                                    {
                                        Ok(()) => "已复制结果".into(),
                                        Err(_) => "复制失败，请重试".into(),
                                    };
                                }
                                if ui
                                    .add_enabled(!self.result.is_empty(), egui::Button::new("清除结果"))
                                    .clicked()
                                {
                                    self.result.clear();
                                }
                            });
                        } else {
                            ui.horizontal(|ui| {
                                ui.label("最近一次中文译文 · 仅存本次运行内存");
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "{} 字符",
                                                self.translation_result.chars().count()
                                            ))
                                            .size(12.)
                                            .color(MUTED),
                                        );
                                    },
                                );
                            });
                            ui.add(
                                egui::TextEdit::multiline(&mut self.translation_result)
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(12),
                            );
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(
                                        !self.translation_result.is_empty(),
                                        egui::Button::new("复制中文译文"),
                                    )
                                    .clicked()
                                {
                                    self.status = match arboard::Clipboard::new().and_then(|mut c| {
                                        c.set_text(self.translation_result.clone())
                                    }) {
                                        Ok(()) => "已复制中文译文".into(),
                                        Err(_) => "复制失败，请重试".into(),
                                    };
                                }
                                if ui
                                    .add_enabled(
                                        !self.busy && !self.translation_result.is_empty(),
                                        egui::Button::new("打开悬浮窗"),
                                    )
                                    .clicked()
                                {
                                    self.show_last_translation();
                                }
                                if ui
                                    .add_enabled(
                                        !self.translation_result.is_empty(),
                                        egui::Button::new("清除译文"),
                                    )
                                    .clicked()
                                {
                                    self.translation_result.clear();
                                    self.translation_source.clear();
                                    self.sync_tray_menu();
                                }
                            });
                        }
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            !self.busy,
                            egui::Button::new(RichText::new("保存设置").color(PANEL_BG).strong())
                                .fill(MINT),
                        )
                        .clicked()
                    {
                        if let Err(e) = self.save() {
                            self.last_error = true;
                            self.status = e.to_string();
                        }
                    }
                    if ui
                        .add_enabled(!self.busy, egui::Button::new("测试连接"))
                        .clicked()
                    {
                        self.start(ctx, JobKind::Test, None);
                    }
                    if self.busy && ui.button("取消").clicked() {
                        self.cancel.store(true, Ordering::SeqCst);
                        self.status = "已请求取消…".into();
                    }
                    if ui.button("收起到托盘").clicked() {
                        self.visible = false;
                        self.recording_hotkey = None;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    }
                    if dirty {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(RichText::new("● 有未保存的修改").size(12.).color(AMBER));
                        });
                    }
                });
                ui.horizontal(|ui| {
                    if self.busy {
                        ui.spinner();
                        ui.label(format!("{}s", self.started.elapsed().as_secs()));
                    }
                    ui.label(
                        RichText::new(&self.status)
                            .size(12.)
                            .color(if self.last_error { AMBER } else { MUTED }),
                    );
                });
            });
    }
}
fn paint_brand_badge(ui: &mut egui::Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, egui::Rounding::same(size * 0.22), MINT);
    let s = size / 32.0;
    let x0 = rect.left();
    let y0 = rect.top();
    let r = |x1: f32, y1: f32, x2: f32, y2: f32| {
        egui::Rect::from_min_max(
            egui::pos2(x0 + x1 * s, y0 + y1 * s),
            egui::pos2(x0 + x2 * s, y0 + y2 * s),
        )
    };
    painter.rect_filled(r(9., 8., 13., 25.), 0., PANEL_BG);
    painter.rect_filled(r(9., 8., 23., 12.), 0., PANEL_BG);
    painter.rect_filled(r(9., 15., 20., 19.), 0., PANEL_BG);
    painter.rect_filled(r(21.5, 20., 23.0, 25.), 0., PANEL_BG);
}
fn status_pill(ui: &mut egui::Ui, label: &str, color: Color32) {
    let bg = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 24);
    egui::Frame::none()
        .fill(bg)
        .stroke(egui::Stroke::new(
            1.,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 70),
        ))
        .rounding(egui::Rounding::same(12.))
        .inner_margin(egui::Margin::symmetric(10., 4.))
        .show(ui, |ui| {
            ui.label(RichText::new(label).color(color).size(11.).strong());
        });
}
fn hotkey_field(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut String,
    hint: &str,
    index: usize,
    recording: &mut Option<usize>,
) {
    ui.label(label);
    hotkey_input_row(ui, value, hint, index, recording);
}
fn hotkey_input_row(
    ui: &mut egui::Ui,
    value: &mut String,
    hint: &str,
    index: usize,
    recording: &mut Option<usize>,
) {
    let is_recording = *recording == Some(index);
    ui.horizontal(|ui| {
        ui.add_enabled(
            !is_recording,
            egui::TextEdit::singleline(value)
                .desired_width(440.)
                .hint_text(hint),
        );
        let btn_text = if is_recording {
            "请按组合键 (Esc 取消)"
        } else {
            "录制"
        };
        if ui.button(btn_text).clicked() {
            *recording = if is_recording { None } else { Some(index) };
        }
    });
}
fn capture_egui_hotkey(ctx: &egui::Context) -> Option<Option<String>> {
    ctx.input(|i| {
        for event in &i.events {
            if let egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = event
            {
                if *key == egui::Key::Escape {
                    return Some(None);
                }
                if !modifiers.alt && !modifiers.ctrl && !modifiers.shift {
                    continue;
                }
                if let Some(code) = egui_key_to_code(*key) {
                    let mut parts = Vec::new();
                    if modifiers.ctrl {
                        parts.push("Control");
                    }
                    if modifiers.alt {
                        parts.push("Alt");
                    }
                    if modifiers.shift {
                        parts.push("Shift");
                    }
                    parts.push(code);
                    return Some(Some(parts.join("+")));
                }
            }
        }
        None
    })
}
fn egui_key_to_code(key: egui::Key) -> Option<&'static str> {
    use egui::Key;
    Some(match key {
        Key::A => "KeyA",
        Key::B => "KeyB",
        Key::C => "KeyC",
        Key::D => "KeyD",
        Key::E => "KeyE",
        Key::F => "KeyF",
        Key::G => "KeyG",
        Key::H => "KeyH",
        Key::I => "KeyI",
        Key::J => "KeyJ",
        Key::K => "KeyK",
        Key::L => "KeyL",
        Key::M => "KeyM",
        Key::N => "KeyN",
        Key::O => "KeyO",
        Key::P => "KeyP",
        Key::Q => "KeyQ",
        Key::R => "KeyR",
        Key::S => "KeyS",
        Key::T => "KeyT",
        Key::U => "KeyU",
        Key::V => "KeyV",
        Key::W => "KeyW",
        Key::X => "KeyX",
        Key::Y => "KeyY",
        Key::Z => "KeyZ",
        Key::Num0 => "Digit0",
        Key::Num1 => "Digit1",
        Key::Num2 => "Digit2",
        Key::Num3 => "Digit3",
        Key::Num4 => "Digit4",
        Key::Num5 => "Digit5",
        Key::Num6 => "Digit6",
        Key::Num7 => "Digit7",
        Key::Num8 => "Digit8",
        Key::Num9 => "Digit9",
        Key::F1 => "F1",
        Key::F2 => "F2",
        Key::F3 => "F3",
        Key::F4 => "F4",
        Key::F5 => "F5",
        Key::F6 => "F6",
        Key::F7 => "F7",
        Key::F8 => "F8",
        Key::F9 => "F9",
        Key::F10 => "F10",
        Key::F11 => "F11",
        Key::F12 => "F12",
        Key::Space => "Space",
        _ => return None,
    })
}
fn field(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str) {
    ui.label(label);
    ui.add(
        egui::TextEdit::singleline(value)
            .desired_width(f32::INFINITY)
            .hint_text(hint),
    );
}
fn main() -> eframe::Result<()> {
    // Named mutex avoids duplicate tray icons and shortcut ownership surprises.
    let name: Vec<u16> = "Local\\FluentKey.SingleInstance\0".encode_utf16().collect();
    let mutex = unsafe {
        windows_sys::Win32::System::Threading::CreateMutexW(std::ptr::null(), 0, name.as_ptr())
    };
    if mutex.is_null() {
        return Ok(());
    }
    if unsafe { windows_sys::Win32::Foundation::GetLastError() } == 183 {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(mutex);
        }
        return Ok(());
    }
    let (saved, error) = match Config::load_with_notice() {
        Ok(loaded) => loaded,
        Err(e) => (
            Config::default(),
            Some(format!("配置读取失败，请重新设置：{e}")),
        ),
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("FluentKey · 随手写，自然说")
            .with_inner_size([650., 780.])
            .with_min_inner_size([610., 650.])
            .with_icon(Arc::new(egui::IconData {
                rgba: icon_rgba(),
                width: 32,
                height: 32,
            })),
        ..Default::default()
    };
    let result = eframe::run_native(
        "FluentKey",
        options,
        Box::new(move |cc| {
            let app = Rc::new(RefCell::new(App::new(cc, saved, error)?));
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
            Ok(Box::new(Shell(app)) as Box<dyn eframe::App>)
        }),
    );
    unsafe {
        windows_sys::Win32::Foundation::CloseHandle(mutex);
    }
    if let Err(error) = &result {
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
    result
}
fn icon_rgba() -> Vec<u8> {
    let mut rgba = vec![0u8; 32 * 32 * 4];
    for y in 3..29 {
        for x in 4..28 {
            let i = (y * 32 + x) * 4;
            let f = (9..13).contains(&x) && (8..25).contains(&y)
                || (9..23).contains(&x) && (8..12).contains(&y)
                || (9..20).contains(&x) && (15..19).contains(&y);
            rgba[i..i + 4].copy_from_slice(if f {
                &[17, 24, 32, 255]
            } else {
                &[114, 232, 190, 255]
            });
        }
    }
    rgba
}
