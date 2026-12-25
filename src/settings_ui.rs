//! On-demand eframe settings window running on an ephemeral thread.
//! Closing or hiding to tray destroys the window, GL context, and winit event loop
//! completely so the resident tray host stays at 0% idle CPU.

use crate::config::{self, Config};
use eframe::egui::{self, Color32, RichText};
use std::{
    mem::zeroed,
    ptr::null_mut,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Instant,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW, TranslateMessage, MSG,
    PM_NOREMOVE, PM_REMOVE, WM_APP,
};
use winit::platform::windows::EventLoopBuilderExtWindows;

const OPEN_SETTINGS_MSG: u32 = WM_APP + 60;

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

#[derive(Clone)]
pub struct SettingsSnapshot {
    pub saved: Config,
    pub saved_key: String,
    pub saved_asr_key: String,
    pub paused: bool,
    pub busy: bool,
    pub last_error: bool,
    pub status: String,
    pub result: String,
    pub result_version: u64,
    pub translation_result: String,
    pub translation_version: u64,
    pub voice_result: String,
    pub voice_version: u64,
    pub save_version: u64,
    pub started: Instant,
    pub config_notice: Option<String>,
}

pub struct SettingsBridge {
    inner: Mutex<BridgeInner>,
    open: AtomicBool,
    worker_tid: Mutex<Option<u32>>,
}

struct BridgeInner {
    snapshot: SettingsSnapshot,
    draft: Config,
    key: String,
    asr_key: String,
    tab: usize,
    ctx: Option<egui::Context>,
    minimized: bool,
}

impl SettingsBridge {
    pub fn new(snapshot: SettingsSnapshot) -> Arc<Self> {
        let draft = snapshot.saved.clone();
        let key = snapshot.saved_key.clone();
        let asr_key = snapshot.saved_asr_key.clone();
        Arc::new(Self {
            inner: Mutex::new(BridgeInner {
                snapshot,
                draft,
                key,
                asr_key,
                tab: 0,
                ctx: None,
                minimized: false,
            }),
            open: AtomicBool::new(false),
            worker_tid: Mutex::new(None),
        })
    }

    pub fn update_snapshot(&self, snapshot: SettingsSnapshot) {
        let repaint_ctx = {
            let mut inner = self.inner.lock().unwrap();
            inner.snapshot = snapshot;
            if !inner.minimized {
                inner.ctx.clone()
            } else {
                None
            }
        };
        if let Some(ctx) = repaint_ctx {
            ctx.request_repaint();
        }
    }

    pub fn close_if_open(&self) {
        let ctx = {
            let inner = self.inner.lock().unwrap();
            inner.ctx.clone()
        };
        if let Some(ctx) = ctx {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            ctx.request_repaint();
        }
    }

    #[cfg(test)]
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }

    /// Open the settings window on a lazily created dedicated UI thread, or focus it if already open.
    ///
    /// `winit` only allows one `EventLoop` to be created per process; `eframe` caches it in a
    /// `thread_local!` when `run_and_return` is true. On Windows, `winit::window::Window::drop`
    /// destroys the HWND asynchronously by posting `Winit::DestroyMsg` after `run_on_demand` has
    /// already returned. Keeping this lazy thread in a kernel-blocking `GetMessageW` loop when
    /// closed ensures `DestroyMsg` is dispatched immediately (destroying the window so it never
    /// hangs as "Not Responding") while consuming 0% CPU when idle.
    pub fn open_or_focus(self: &Arc<Self>, snapshot: SettingsSnapshot) {
        self.update_snapshot(snapshot);
        if self.open.swap(true, Ordering::SeqCst) {
            crate::platform::show_settings();
            return;
        }
        let mut worker_tid = self.worker_tid.lock().unwrap();
        if let Some(tid) = *worker_tid {
            if unsafe { PostThreadMessageW(tid, OPEN_SETTINGS_MSG, 0, 0) } != 0 {
                return;
            }
            *worker_tid = None;
        }
        let (ready_tx, ready_rx) = mpsc::sync_channel::<u32>(1);
        let bridge = self.clone();
        let spawned = std::thread::Builder::new()
            .name("fluentkey-settings".into())
            .spawn(move || unsafe {
                let mut msg: MSG = zeroed();
                // Create the Win32 message queue before exposing our thread ID.
                PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
                let tid = windows_sys::Win32::System::Threading::GetCurrentThreadId();
                if ready_tx.send(tid).is_err() {
                    return;
                }
                while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                    if msg.message == OPEN_SETTINGS_MSG {
                        struct OpenGuard(Arc<SettingsBridge>);
                        impl Drop for OpenGuard {
                            fn drop(&mut self) {
                                // Drain queued Win32 messages (especially winit's Winit::DestroyMsg)
                                // so the native window is destroyed synchronously before marking closed.
                                unsafe {
                                    let mut pending: MSG = zeroed();
                                    while PeekMessageW(&mut pending, null_mut(), 0, 0, PM_REMOVE)
                                        != 0
                                    {
                                        if pending.message == OPEN_SETTINGS_MSG {
                                            continue;
                                        }
                                        TranslateMessage(&pending);
                                        DispatchMessageW(&pending);
                                    }
                                }
                                {
                                    let mut inner = self.0.inner.lock().unwrap();
                                    inner.ctx = None;
                                    inner.minimized = false;
                                }
                                self.0.open.store(false, Ordering::SeqCst);
                            }
                        }
                        let _guard = OpenGuard(bridge.clone());
                        if let Err(error) = run_window(bridge.clone()) {
                            crate::post_action(crate::Action::SetStatus {
                                status: format!("无法打开设置窗口：{error}"),
                                is_error: true,
                            });
                        }
                    } else {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            });
        match spawned {
            Ok(_) => match ready_rx.recv() {
                Ok(tid) => {
                    if unsafe { PostThreadMessageW(tid, OPEN_SETTINGS_MSG, 0, 0) } != 0 {
                        *worker_tid = Some(tid);
                    } else {
                        self.open.store(false, Ordering::SeqCst);
                    }
                }
                Err(_) => {
                    self.open.store(false, Ordering::SeqCst);
                }
            },
            Err(error) => {
                self.open.store(false, Ordering::SeqCst);
                crate::post_action(crate::Action::SetStatus {
                    status: format!("无法启动设置窗口线程：{error}"),
                    is_error: true,
                });
            }
        }
    }
}

fn run_window(bridge: Arc<SettingsBridge>) -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        run_and_return: true,
        event_loop_builder: Some(Box::new(|builder| {
            builder.with_any_thread(true);
            builder.with_dpi_aware(false);
        })),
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
    eframe::run_native(
        "FluentKey",
        options,
        Box::new(move |cc| Ok(Box::new(SettingsView::new(cc, bridge)) as Box<dyn eframe::App>)),
    )
}

struct SettingsView {
    bridge: Arc<SettingsBridge>,
    draft: Config,
    key: String,
    show_key: bool,
    asr_key: String,
    show_asr_key: bool,
    tab: usize,
    recording_hotkey: Option<usize>,
    installed_fonts: Vec<String>,
    result_text: String,
    seen_result_version: u64,
    translation_text: String,
    seen_translation_version: u64,
    voice_text: String,
    seen_voice_version: u64,
    seen_save_version: u64,
}

impl SettingsView {
    fn new(cc: &eframe::CreationContext<'_>, bridge: Arc<SettingsBridge>) -> Self {
        let ctx = &cc.egui_ctx;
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

        let (draft, key, asr_key, tab, snapshot) = {
            let mut inner = bridge.inner.lock().unwrap();
            inner.ctx = Some(ctx.clone());
            inner.minimized = false;
            (
                inner.draft.clone(),
                inner.key.clone(),
                inner.asr_key.clone(),
                inner.tab,
                inner.snapshot.clone(),
            )
        };
        let installed_fonts = crate::platform::installed_fonts();
        Self {
            bridge,
            draft,
            key,
            show_key: false,
            asr_key,
            show_asr_key: false,
            tab,
            recording_hotkey: None,
            installed_fonts,
            result_text: snapshot.result,
            seen_result_version: snapshot.result_version,
            translation_text: snapshot.translation_result,
            seen_translation_version: snapshot.translation_version,
            voice_text: snapshot.voice_result,
            seen_voice_version: snapshot.voice_version,
            seen_save_version: snapshot.save_version,
        }
    }

    fn persist_local_state(&self) {
        let mut inner = self.bridge.inner.lock().unwrap();
        inner.draft = self.draft.clone();
        inner.key = self.key.clone();
        inner.asr_key = self.asr_key.clone();
        inner.tab = self.tab;
    }
}

impl Drop for SettingsView {
    fn drop(&mut self) {
        self.persist_local_state();
        let mut inner = self.bridge.inner.lock().unwrap();
        inner.ctx = None;
        inner.minimized = false;
    }
}

impl eframe::App for SettingsView {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.persist_local_state();
    }

    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        let snapshot = {
            let mut inner = self.bridge.inner.lock().unwrap();
            inner.minimized = minimized;
            inner.snapshot.clone()
        };
        if snapshot.save_version != self.seen_save_version {
            self.seen_save_version = snapshot.save_version;
            self.key = snapshot.saved_key.clone();
            self.asr_key = snapshot.saved_asr_key.clone();
        }
        if snapshot.result_version != self.seen_result_version {
            self.seen_result_version = snapshot.result_version;
            self.result_text = snapshot.result.clone();
        }
        if snapshot.translation_version != self.seen_translation_version {
            self.seen_translation_version = snapshot.translation_version;
            self.translation_text = snapshot.translation_result.clone();
        }
        if snapshot.voice_version != self.seen_voice_version {
            self.seen_voice_version = snapshot.voice_version;
            self.voice_text = snapshot.voice_result.clone();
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

        let dirty = self.draft != snapshot.saved
            || self.key != snapshot.saved_key
            || self.asr_key != snapshot.saved_asr_key;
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
                        let (label, color) = if snapshot.busy {
                            ("● WORKING", WORKING_BLUE)
                        } else if snapshot.paused {
                            ("● PAUSED", MUTED)
                        } else if snapshot.last_error {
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
                                RichText::new(snapshot.saved.hotkey.replace("Key", ""))
                                    .size(18.)
                                    .color(MINT)
                                    .strong(),
                            );
                            ui.label("输入框 → 英文润色 → 原位替换");
                        });
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(snapshot.saved.translation_hotkey.replace("Key", ""))
                                    .size(18.)
                                    .color(MINT)
                                    .strong(),
                            );
                            ui.label("选中文字 → 中文翻译 → 悬浮窗");
                        });
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(
                                    snapshot.saved.quick_translate_hotkey.replace("Key", ""),
                                )
                                .size(18.)
                                .color(MINT)
                                .strong(),
                            );
                            ui.label("任意界面 → 随手翻译弹窗（外语译中文 / 含中文译英文）");
                        });
                        ui.horizontal(|ui| {
                            let voice_key_label = if snapshot.saved.voice_enabled {
                                config::voice_hotkey_label(&snapshot.saved.voice_hotkey).to_owned()
                            } else {
                                "已关闭".into()
                            };
                            ui.label(
                                RichText::new(voice_key_label)
                                    .size(18.)
                                    .color(if snapshot.saved.voice_enabled {
                                        MINT
                                    } else {
                                        MUTED
                                    })
                                    .strong(),
                            );
                            ui.label("按住说话 → 语音转文字 → 插入到光标处");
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
                        ["连接与快捷键", "语音输入", "写作规则", "英文结果", "中文译文"]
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
                if let Some(notice) = &snapshot.config_notice {
                    ui.label(RichText::new(notice).color(AMBER));
                }
                egui::ScrollArea::vertical()
                    .max_height((ui.available_height() - 104.).max(100.))
                    .show(ui, |ui| {
                        if self.tab == 0 {
                            ui.add_enabled_ui(!snapshot.busy, |ui| {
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
                                    ui.label(RichText::new("中文翻译快捷键").size(14.));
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
                            ui.add_enabled_ui(!snapshot.busy, |ui| {
                                ui.checkbox(
                                    &mut self.draft.voice_enabled,
                                    "启用语音输入（按住触发键录音，松开即转写并输入）",
                                );
                                ui.horizontal(|ui| {
                                    ui.label("语音触发键");
                                    egui::ComboBox::from_id_salt("voice_hotkey")
                                        .width(170.)
                                        .selected_text(config::voice_hotkey_label(
                                            &self.draft.voice_hotkey,
                                        ))
                                        .show_ui(ui, |ui| {
                                            for &(id, label) in config::VOICE_HOTKEY_OPTIONS {
                                                ui.selectable_value(
                                                    &mut self.draft.voice_hotkey,
                                                    id.to_owned(),
                                                    label,
                                                );
                                            }
                                        });
                                });
                                ui.label(
                                    RichText::new("默认按住“右 Ctrl”说话，松开自动输入到当前光标处；按住期间若按下其他键（如右 Ctrl+C）或 Esc 会自动取消。")
                                        .size(12.)
                                        .color(MUTED),
                                );
                                ui.separator();
                                ui.label(RichText::new("语音识别服务商配置").strong());
                                ui.radio_value(
                                    &mut self.draft.asr_use_same_provider,
                                    true,
                                    "使用与翻译相同的服务商和 API Key",
                                );
                                ui.radio_value(
                                    &mut self.draft.asr_use_same_provider,
                                    false,
                                    "使用单独的语音识别服务商和 API Key",
                                );

                                if !self.draft.asr_use_same_provider {
                                    ui.horizontal(|ui| {
                                        ui.label("常用预设：");
                                        for (name, url, model_hint) in [
                                            ("DeepSeek ASR", "https://api.deepseek.com/v1", ""),
                                            (
                                                "OpenAI Whisper",
                                                "https://api.openai.com/v1",
                                                "whisper-1",
                                            ),
                                            (
                                                "Groq Whisper",
                                                "https://api.groq.com/openai/v1",
                                                "whisper-large-v3-turbo",
                                            ),
                                            (
                                                "SiliconFlow",
                                                "https://api.siliconflow.cn/v1",
                                                "FunAudioLLM/SenseVoiceSmall",
                                            ),
                                        ] {
                                            if ui.small_button(name).clicked() {
                                                self.draft.asr_base_url = url.into();
                                                self.draft.asr_model = model_hint.into();
                                            }
                                        }
                                    });
                                    field(
                                        ui,
                                        "ASR Base URL",
                                        &mut self.draft.asr_base_url,
                                        "https://api.deepseek.com/v1",
                                    );
                                    ui.label("ASR API Key");
                                    ui.horizontal(|ui| {
                                        ui.add(
                                            egui::TextEdit::singleline(&mut self.asr_key)
                                                .password(!self.show_asr_key)
                                                .desired_width(475.),
                                        );
                                        ui.checkbox(&mut self.show_asr_key, "显示");
                                    });
                                    ui.label(
                                        RichText::new(
                                            "单独保存在 Windows 凭据管理器，不写入配置文件。",
                                        )
                                        .size(12.)
                                        .color(MUTED),
                                    );
                                }

                                field(
                                    ui,
                                    "ASR Model（可选）",
                                    &mut self.draft.asr_model,
                                    "DeepSeek 语音识别留空；OpenAI 兼容接口填写如 whisper-1",
                                );

                                match self.draft.asr_endpoint() {
                                    Ok((ep, send_model)) => {
                                        let validation = self.draft.validate_asr();
                                        let (msg, color) = match validation {
                                            Ok(()) => (
                                                format!(
                                                    "实际请求地址：{ep}{}",
                                                    if send_model {
                                                        format!(
                                                            "（模型：{}）",
                                                            self.draft.asr_model.trim()
                                                        )
                                                    } else {
                                                        "（DeepSeek ASR 协议，自动识别语种）".into()
                                                    }
                                                ),
                                                MINT,
                                            ),
                                            Err(err) => (err.to_string(), AMBER),
                                        };
                                        ui.label(RichText::new(msg).size(12.).color(color));
                                    }
                                    Err(err) => {
                                        ui.label(
                                            RichText::new(err.to_string()).size(12.).color(AMBER),
                                        );
                                    }
                                }

                                ui.horizontal(|ui| {
                                    if ui.button("测试语音识别接口").clicked() {
                                        crate::post_action(crate::Action::TestAsrConnection {
                                            draft: self.draft.clone(),
                                            key: self.key.clone(),
                                            asr_key: self.asr_key.clone(),
                                        });
                                    }
                                    ui.label(
                                        RichText::new("发送 0.3 秒静音 WAV 验证地址与 Key")
                                            .size(12.)
                                            .color(MUTED),
                                    );
                                });
                            });
                            ui.add_space(4.);
                            egui::Frame::none()
                                .fill(PRIVACY_BG)
                                .rounding(egui::Rounding::same(8.))
                                .inner_margin(10.)
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.label(
                                        RichText::new("支持 DeepSeek 语音识别（POST /v1/tools/asr，16kHz 16-bit PCM WAV，最长 118 秒，自动识别 20+ 语种）及 OpenAI 兼容 /v1/audio/transcriptions 接口。松开触发键后一次性上传音频，不保留录音文件。")
                                            .size(12.)
                                            .color(Color32::from_rgb(201, 188, 164)),
                                    );
                                });
                            ui.separator();
                            ui.horizontal(|ui| {
                                ui.label("最近一次语音识别结果 · 仅存本次运行内存");
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "{} 字符",
                                                self.voice_text.chars().count()
                                            ))
                                            .size(12.)
                                            .color(MUTED),
                                        );
                                    },
                                );
                            });
                            ui.add(
                                egui::TextEdit::multiline(&mut self.voice_text)
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(5),
                            );
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(
                                        !self.voice_text.is_empty(),
                                        egui::Button::new("复制识别结果"),
                                    )
                                    .clicked()
                                {
                                    let (status, is_error) = match arboard::Clipboard::new()
                                        .and_then(|mut c| c.set_text(self.voice_text.clone()))
                                    {
                                        Ok(()) => ("已复制语音识别结果".into(), false),
                                        Err(_) => ("复制失败，请重试".into(), true),
                                    };
                                    crate::post_action(crate::Action::SetStatus {
                                        status,
                                        is_error,
                                    });
                                }
                                if ui
                                    .add_enabled(
                                        !self.voice_text.is_empty(),
                                        egui::Button::new("清除记录"),
                                    )
                                    .clicked()
                                {
                                    self.voice_text.clear();
                                    crate::post_action(crate::Action::ClearVoiceResult);
                                }
                            });
                        } else if self.tab == 2 {
                            ui.label("保持原意 · 美式口语 · IT 行业表达 · 只输出译文");
                            ui.add_enabled(
                                !snapshot.busy,
                                egui::TextEdit::multiline(&mut self.draft.prompt)
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(12),
                            );
                            if ui
                                .add_enabled(!snapshot.busy, egui::Button::new("恢复默认规则"))
                                .clicked()
                            {
                                self.draft.prompt = config::PROMPT.into();
                            }
                            ui.separator();
                            ui.label("选中文字 → 简体中文翻译规则");
                            ui.add_enabled(
                                !snapshot.busy,
                                egui::TextEdit::multiline(&mut self.draft.translation_prompt)
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(8),
                            );
                            if ui
                                .add_enabled(!snapshot.busy, egui::Button::new("恢复中文翻译规则"))
                                .clicked()
                            {
                                self.draft.translation_prompt = config::TRANSLATION_PROMPT.into();
                            }
                        } else if self.tab == 3 {
                            ui.horizontal(|ui| {
                                ui.label("仅保留本次运行中的最近一个结果，退出即清除。");
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "{} 字符",
                                                self.result_text.chars().count()
                                            ))
                                            .size(12.)
                                            .color(MUTED),
                                        );
                                    },
                                );
                            });
                            ui.add(
                                egui::TextEdit::multiline(&mut self.result_text)
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(13),
                            );
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(
                                        !self.result_text.is_empty(),
                                        egui::Button::new("复制结果"),
                                    )
                                    .clicked()
                                {
                                    let (status, is_error) = match arboard::Clipboard::new()
                                        .and_then(|mut c| c.set_text(self.result_text.clone()))
                                    {
                                        Ok(()) => ("已复制结果".into(), false),
                                        Err(_) => ("复制失败，请重试".into(), true),
                                    };
                                    crate::post_action(crate::Action::SetStatus {
                                        status,
                                        is_error,
                                    });
                                }
                                if ui
                                    .add_enabled(
                                        !self.result_text.is_empty(),
                                        egui::Button::new("清除结果"),
                                    )
                                    .clicked()
                                {
                                    self.result_text.clear();
                                    crate::post_action(crate::Action::ClearResult);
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
                                                self.translation_text.chars().count()
                                            ))
                                            .size(12.)
                                            .color(MUTED),
                                        );
                                    },
                                );
                            });
                            ui.add(
                                egui::TextEdit::multiline(&mut self.translation_text)
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(12),
                            );
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(
                                        !self.translation_text.is_empty(),
                                        egui::Button::new("复制中文译文"),
                                    )
                                    .clicked()
                                {
                                    let (status, is_error) = match arboard::Clipboard::new()
                                        .and_then(|mut c| {
                                            c.set_text(self.translation_text.clone())
                                        }) {
                                        Ok(()) => ("已复制中文译文".into(), false),
                                        Err(_) => ("复制失败，请重试".into(), true),
                                    };
                                    crate::post_action(crate::Action::SetStatus {
                                        status,
                                        is_error,
                                    });
                                }
                                if ui
                                    .add_enabled(
                                        !snapshot.busy && !self.translation_text.is_empty(),
                                        egui::Button::new("打开悬浮窗"),
                                    )
                                    .clicked()
                                {
                                    crate::post_action(crate::Action::ShowLastTranslation);
                                }
                                if ui
                                    .add_enabled(
                                        !self.translation_text.is_empty(),
                                        egui::Button::new("清除译文"),
                                    )
                                    .clicked()
                                {
                                    self.translation_text.clear();
                                    crate::post_action(crate::Action::ClearTranslation);
                                }
                            });
                        }
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            !snapshot.busy,
                            egui::Button::new(RichText::new("保存设置").color(PANEL_BG).strong())
                                .fill(MINT),
                        )
                        .clicked()
                    {
                        crate::post_action(crate::Action::SaveSettings {
                            draft: self.draft.clone(),
                            key: self.key.clone(),
                            asr_key: self.asr_key.clone(),
                        });
                    }
                    if ui
                        .add_enabled(!snapshot.busy, egui::Button::new("测试连接"))
                        .clicked()
                    {
                        crate::post_action(crate::Action::TestConnection {
                            draft: self.draft.clone(),
                            key: self.key.clone(),
                        });
                    }
                    if snapshot.busy && ui.button("取消").clicked() {
                        crate::post_action(crate::Action::CancelTask);
                    }
                    if ui.button("收起到托盘").clicked() {
                        self.recording_hotkey = None;
                        self.persist_local_state();
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    if dirty {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(RichText::new("● 有未保存的修改").size(12.).color(AMBER));
                        });
                    }
                });
                ui.horizontal(|ui| {
                    if snapshot.busy {
                        ui.spinner();
                        ui.label(format!("{}s", snapshot.started.elapsed().as_secs()));
                    }
                    ui.label(
                        RichText::new(&snapshot.status)
                            .size(12.)
                            .color(if snapshot.last_error { AMBER } else { MUTED }),
                    );
                });
            });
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetWindowThreadProcessId, IsWindow, PostMessageW, WM_CLOSE,
    };

    fn find_own_settings_hwnd() -> windows_sys::Win32::Foundation::HWND {
        let title: Vec<u16> = "FluentKey · 随手写，自然说\0".encode_utf16().collect();
        unsafe {
            let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
            if hwnd.is_null() {
                return std::ptr::null_mut();
            }
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == windows_sys::Win32::System::Threading::GetCurrentProcessId() {
                hwnd
            } else {
                std::ptr::null_mut()
            }
        }
    }

    #[test]
    #[ignore = "Opens and closes the native eframe settings window via WM_CLOSE and ViewportCommand::Close; requires interactive Windows desktop"]
    fn open_close_and_reopen_settings_window_cleanly() {
        let snapshot = SettingsSnapshot {
            saved: Config::default(),
            saved_key: String::new(),
            saved_asr_key: String::new(),
            paused: false,
            busy: false,
            last_error: false,
            status: "准备就绪".into(),
            result: String::new(),
            result_version: 0,
            translation_result: String::new(),
            translation_version: 0,
            voice_result: String::new(),
            voice_version: 0,
            save_version: 0,
            started: Instant::now(),
            config_notice: None,
        };
        let bridge = SettingsBridge::new(snapshot.clone());
        for cycle in 1..=2 {
            bridge.open_or_focus(snapshot.clone());
            let open_deadline = Instant::now() + Duration::from_secs(5);
            let mut hwnd = std::ptr::null_mut();
            while Instant::now() < open_deadline {
                if bridge.inner.lock().unwrap().ctx.is_some() {
                    hwnd = find_own_settings_hwnd();
                    if !hwnd.is_null() {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                !hwnd.is_null(),
                "cycle {cycle}: settings window HWND was not created"
            );
            std::thread::sleep(Duration::from_millis(200));
            if cycle == 1 {
                // Simulate clicking the title-bar X button (WM_CLOSE).
                unsafe {
                    PostMessageW(hwnd, WM_CLOSE, 0, 0);
                }
            } else {
                // Simulate clicking "收起到托盘" (ViewportCommand::Close).
                bridge.close_if_open();
            }
            let close_deadline = Instant::now() + Duration::from_secs(5);
            while (bridge.is_open() || unsafe { IsWindow(hwnd) } != 0)
                && Instant::now() < close_deadline
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                !bridge.is_open(),
                "cycle {cycle}: settings thread failed to finish closing"
            );
            assert_eq!(
                unsafe { IsWindow(hwnd) },
                0,
                "cycle {cycle}: settings HWND remained alive after close (would freeze as Not Responding)"
            );
            assert!(
                bridge.inner.lock().unwrap().ctx.is_none(),
                "cycle {cycle}: egui::Context was not cleared on close"
            );
        }
    }
}
