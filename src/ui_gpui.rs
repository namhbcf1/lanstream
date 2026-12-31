//! GPUI Kit front-end for LANStream.
//!
//! The window is a thin view over `LanStreamApp`: every frame it captures a
//! `ViewModel`, paints it with gpui-kit components, and sends user intent back
//! through `UiAction`. The controller (engine, SHM, recorder) stays in
//! `main.rs` and is driven by a 100 ms heartbeat task.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Sizable as _, Theme, ThemeMode};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::{
    format_bytes_human, format_duration_hms, CliArgs, LanStreamApp, Tone, UiAction, ViewModel,
};
#[cfg(feature = "sender")]
use crate::UpdateView;

// ── Palette ──────────────────────────────────────────────────────────────────
const BG: u32 = 0x0A0D13;
const SURFACE: u32 = 0x10141C;
const SURFACE_2: u32 = 0x161C27;
const BORDER: u32 = 0x1D2533;
const BORDER_SOFT: u32 = 0x18202B;
const TEXT: u32 = 0xEAF0F8;
const TEXT_2: u32 = 0xB9C4D6;
const MUTED: u32 = 0x8290A6;
const FAINT: u32 = 0x58657B;
const ACCENT: u32 = 0x4C8DFF;
const ACCENT_HOVER: u32 = 0x6AA2FF;
const ACCENT_PRESSED: u32 = 0x3A78EA;
const ACCENT_LINE: u32 = 0x2A4570;
const OK: u32 = 0x35D399;
const WARN: u32 = 0xF3B64B;
const DANGER: u32 = 0xFF6B7A;
const DANGER_BG: u32 = 0x27141A;
const DANGER_LINE: u32 = 0x5A2733;

const UI_FONT: &str = "Segoe UI";
const MONO_FONT: &str = "Consolas";



fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}

fn tone_color(tone: Tone) -> Hsla {
    c(match tone {
        Tone::Ok => OK,
        Tone::Warn => WARN,
        Tone::Danger => DANGER,
        Tone::Accent => ACCENT,
        Tone::Neutral => FAINT,
    })
}

fn dot(tone: Tone, size: f32) -> Div {
    div()
        .flex_none()
        .size(px(size))
        .rounded_full()
        .bg(tone_color(tone))
}

fn card() -> Div {
    div()
        .flex()
        .flex_col()
        .bg(c(SURFACE))
        .border_1()
        .border_color(c(BORDER))
        .rounded(px(16.))
        .p(px(18.))
        .gap(px(14.))
}

fn divider() -> Div {
    div().h(px(1.)).w_full().flex_none().bg(c(BORDER_SOFT))
}

fn section_title(text: &'static str) -> Div {
    div()
        .text_size(px(12.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(c(MUTED))
        .child(text)
}

fn strong_text(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(15.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(c(TEXT))
        .child(text.into())
}


fn kv_row(label: &'static str, value: impl Into<SharedString>, leading: Option<Tone>) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .min_h(px(26.))
        .child(div().text_size(px(13.)).text_color(c(MUTED)).child(label))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .min_w(px(0.))
                .children(leading.map(|t| dot(t, 7.)))
                .child(
                    div()
                        .text_size(px(13.5))
                        .text_color(c(TEXT))
                        .truncate()
                        .child(value.into()),
                ),
        )
}

fn setting_row(label: &'static str, control: impl IntoElement) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .min_h(px(36.))
        .child(div().text_size(px(13.5)).text_color(c(TEXT_2)).child(label))
        .child(control)
}

#[cfg(not(all(feature = "sender", feature = "receiver")))]
fn role_badge(label: &'static str) -> Div {
    div()
        .px(px(11.))
        .py(px(5.))
        .rounded(px(8.))
        .bg(c(SURFACE_2))
        .border_1()
        .border_color(c(BORDER))
        .text_size(px(12.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(c(TEXT_2))
        .child(label)
}

fn seg(children: Vec<Button>) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(2.))
        .p(px(3.))
        .bg(c(SURFACE_2))
        .rounded(px(11.))
        .children(children)
}

fn note_box(tone: Tone, text: impl Into<SharedString>) -> Div {
    let (bg, line) = match tone {
        Tone::Danger => (DANGER_BG, DANGER_LINE),
        Tone::Warn => (0x241C0F, 0x4A3A1C),
        _ => (SURFACE_2, BORDER),
    };
    div()
        .flex()
        .items_center()
        .gap(px(10.))
        .flex_1()
        .min_w(px(0.))
        .px(px(12.))
        .py(px(8.))
        .rounded(px(10.))
        .bg(c(bg))
        .border_1()
        .border_color(c(line))
        .child(dot(tone, 7.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .text_size(px(13.))
                .text_color(c(match tone {
                    Tone::Danger => DANGER,
                    Tone::Warn => WARN,
                    _ => TEXT_2,
                }))
                .truncate()
                .child(text.into()),
        )
}

pub(crate) fn run(title: &str, cli: CliArgs) {
    let title = title.to_owned();
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            {
                let theme = Theme::global_mut(cx);
                theme.font_family = UI_FONT.into();
                theme.mono_font_family = MONO_FONT.into();
                theme.colors.background = c(BG);
                theme.colors.foreground = c(TEXT);
                theme.colors.border = c(BORDER);
                theme.colors.accent = c(ACCENT);
                theme.colors.accent_foreground = c(0xFFFFFF);
                // Drive gpui-kit's primary buttons and switches with the LANStream accent.
                theme.tokens.primary = c(ACCENT).into();
                theme.tokens.primary_hover = c(ACCENT_HOVER).into();
                theme.tokens.primary_active = c(ACCENT_PRESSED).into();
                theme.tokens.primary_foreground = c(0xFFFFFF).into();
                theme.tokens.button_primary = c(ACCENT).into();
                theme.tokens.button_primary_hover = c(ACCENT_HOVER).into();
                theme.tokens.button_primary_active = c(ACCENT_PRESSED).into();
                theme.tokens.button_primary_foreground = c(0xFFFFFF).into();
                theme.tokens.switch = c(0x2A3446).into();
                theme.tokens.switch_thumb = c(0xFFFFFF).into();
            }

            let controller = Rc::new(RefCell::new(LanStreamApp::new(cli)));
            #[cfg(all(feature = "sender", not(feature = "receiver")))]
            let options = {
                let bounds = Bounds::centered(None, gpui_kit::size(px(380.), px(300.)), cx);
                WindowOptions {
                    titlebar: Some(TitlebarOptions {
                        title: Some(title.clone().into()),
                        ..Default::default()
                    }),
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    is_resizable: false,
                    is_minimizable: true,
                    ..Default::default()
                }
            };
            #[cfg(not(all(feature = "sender", not(feature = "receiver"))))]
            let options = {
                let bounds = Bounds {
                    origin: point(px(90.), px(60.)),
                    size: gpui_kit::size(px(1160.), px(760.)),
                };
                WindowOptions {
                    titlebar: Some(TitlebarOptions {
                        title: Some(title.clone().into()),
                        ..Default::default()
                    }),
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(gpui_kit::size(px(1020.), px(690.))),
                    ..Default::default()
                }
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                let controller = controller.clone();
                cx.new(|cx| LanStreamView::new(controller, window, cx))
            })
            .detach_and_log_err(cx);
        });
}

// ── View ─────────────────────────────────────────────────────────────────────
struct LanStreamView {
    app: Rc<RefCell<LanStreamApp>>,
    ip_input: Entity<InputState>,
    record_path_input: Entity<InputState>,
    #[cfg(feature = "receiver")]
    remote_pad_focus: FocusHandle,
    #[cfg(feature = "receiver")]
    remote_pad_last_pos: Rc<Cell<Option<(f32, f32)>>>,
    show_logs: bool,
    _subs: Vec<Subscription>,
}

impl LanStreamView {
    fn new(app: Rc<RefCell<LanStreamApp>>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let m = app.borrow_mut().view_model();
        #[cfg(feature = "receiver")]
        let remote_pad_focus = cx.focus_handle();
        #[cfg(feature = "receiver")]
        let remote_pad_last_pos = Rc::new(Cell::new(None));

        let ip_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("IP Máy 1")
                .default_value(m.manual_ip.clone())
        });
        let record_path_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Thư mục lưu")
                .default_value(m.record_path.clone())
        });
        let mut subs = Vec::new();
        subs.push(cx.subscribe(&ip_input, |view, input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                let v = input.read(cx).value().to_string();
                if v.trim().is_empty() {
                    return;
                }
                view.send(UiAction::ProbeManualIp(v), cx);
            }
        }));
        subs.push(cx.subscribe(
            &record_path_input,
            |view, input, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let v = input.read(cx).value().to_string();
                    view.send(UiAction::SetRecordPath(v), cx);
                }
            },
        ));
        #[cfg(feature = "sender")]
        window.on_window_should_close(cx, move |_window, _cx| {
            if crate::tray::quit_requested() {
                return true;
            }
            crate::tray::hide_main_window();
            false
        });
        // Heartbeat: drains controller events, refreshes the view, closes on request.
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            let keep_going = this.update(cx, |view, cx| {
                let quit = view.app.borrow_mut().tick();
                if quit {
                    view.app.borrow_mut().shutdown();
                    cx.quit();
                    return false;
                }
                cx.notify();
                true
            });
            if !keep_going.unwrap_or(false) {
                break;
            }
        })
        .detach();

        Self {
            app,
            ip_input,
            record_path_input,
            #[cfg(feature = "receiver")]
            remote_pad_focus,
            #[cfg(feature = "receiver")]
            remote_pad_last_pos,
            show_logs: false,
            _subs: subs,
        }
    }

    fn send(&self, action: UiAction, cx: &mut Context<Self>) {
        self.app.borrow_mut().apply_action(action);
        cx.notify();
    }

    /// One segmented option built from a gpui-kit Button.
    fn opt(
        &self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        active: bool,
        disabled: bool,
        action: UiAction,
    ) -> Button {
        let app = self.app.clone();
        Button::new(id)
            .label(label)
            .small()
            .rounded(px(8.))
            .disabled(disabled)
            .when(active, |b| b.primary())
            .when(!active, |b| b.ghost())
            .on_click(move |_, _, _cx| {
                app.borrow_mut().apply_action(action.clone());
            })
    }

    fn ghost_button(&self, id: &'static str, label: impl Into<SharedString>, action: UiAction) -> Button {
        let app = self.app.clone();
        Button::new(id)
            .label(label)
            .small()
            .ghost()
            .rounded(px(8.))
            .on_click(move |_, _, _cx| {
                app.borrow_mut().apply_action(action.clone());
            })
    }

    // ── Header ───────────────────────────────────────────────────────────────
    fn top_bar(&self, m: &ViewModel) -> Div {
        let app = &self.app;
        #[cfg(all(feature = "sender", feature = "receiver"))]
        let tab = |id: &'static str, label: &'static str, mode: crate::TabMode| -> Button {
            let active = m.mode == mode;
            Button::new(id)
                .label(label)
                .rounded(px(9.))
                .when(active, |b| b.primary())
                .when(!active, |b| b.ghost())
                .on_click(click(app, UiAction::SetMode(mode)))
        };

        let brand = div()
            .flex()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .flex_none()
                    .size(px(28.))
                    .rounded(px(9.))
                    .bg(c(ACCENT))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(c(0xFFFFFF))
                            .child("L"),
                    ),
            )
            .child(
                div()
                    .text_size(px(19.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(c(TEXT))
                    .child("LANStream"),
            )
            .child(
                div()
                    .px(px(7.))
                    .py(px(2.))
                    .rounded(px(6.))
                    .bg(c(SURFACE_2))
                    .text_size(px(11.5))
                    .text_color(c(MUTED))
                    .child(format!("v{}", m.version)),
            );

        #[cfg(all(feature = "sender", feature = "receiver"))]
        let tabs = div()
            .flex()
            .items_center()
            .gap(px(2.))
            .p(px(3.))
            .bg(c(SURFACE))
            .border_1()
            .border_color(c(BORDER))
            .rounded(px(12.))
            .child(tab("tab-send", "Gửi", crate::TabMode::Sender))
            .child(tab("tab-recv", "Nhận", crate::TabMode::Receiver));
        #[cfg(all(feature = "sender", not(feature = "receiver")))]
        let tabs = role_badge("Máy gửi · chỉ phát");
        #[cfg(all(feature = "receiver", not(feature = "sender")))]
        let tabs = role_badge("Máy nhận");

        let status = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(dot(m.top_tone, 8.))
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(c(TEXT_2))
                    .child(m.top_status),
            );

        let ip_button: AnyElement = match &m.primary_ip {
            Some(ip) => {
                let app = self.app.clone();
                let ip = ip.clone();
                Button::new("copy-ip")
                    .label(format!("IP {ip}"))
                    .small()
                    .ghost()
                    .rounded(px(8.))
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(ip.clone()));
                        app.borrow_mut().apply_action(UiAction::LogIpCopied(ip.clone()));
                    })
                    .into_any_element()
            }
            None => Button::new("copy-ip")
                .label("Không có LAN")
                .small()
                .ghost()
                .disabled(true)
                .rounded(px(8.))
                .into_any_element(),
        };

        // P1/P2/P3 are separate receiver processes (own settings / capture-card namespace);
        // clicking another slot opens or focuses that profile window. Sender has no profiles.
        #[cfg(feature = "receiver")]
        let profile: AnyElement = {
            let mut profile_btns = Vec::new();
            for n in 1u8..=3 {
                let active = m.slot == n;
                profile_btns.push(
                    Button::new(format!("profile-{n}"))
                        .label(format!("P{n}"))
                        .small()
                        .rounded(px(8.))
                        .when(active, |b| b.primary())
                        .when(!active, |b| b.ghost())
                        .on_click(click(app, UiAction::OpenProfile(n))),
                );
            }
            seg(profile_btns).into_any_element()
        };
        #[cfg(not(feature = "receiver"))]
        let profile: AnyElement = div().into_any_element();

        let report_button = Button::new("report-error")
            .label(if m.report_inflight {
                "Đang gửi..."
            } else {
                "Báo lỗi"
            })
            .small()
            .ghost()
            .rounded(px(8.))
            .disabled(m.report_inflight)
            .on_click(click(app, UiAction::ReportIssue));

        div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(16.))
            .h(px(66.))
            .px(px(22.))
            .bg(c(BG))
            .border_b(px(1.))
            .border_color(c(BORDER_SOFT))
            .child(div().flex().items_center().gap(px(20.)).child(brand).child(tabs))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(14.))
                    .child(status)
                    .child(div().flex_none().w(px(1.)).h(px(18.)).bg(c(BORDER)))
                    .child(ip_button)
                    .child(report_button)
                    .child(profile),
            )
    }

    // ── Notices ──────────────────────────────────────────────────────────────
    fn notices(&self, m: &ViewModel) -> Option<Div> {
        let mut rows: Vec<AnyElement> = Vec::new();
        if let Some((tone, text)) = &m.report_notice {
            let mut row = div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(note_box(*tone, text.clone()));
            if !m.report_inflight {
                row = row.child(self.ghost_button(
                    "report-dismiss",
                    "Đóng",
                    UiAction::DismissReportNotice,
                ));
            }
            rows.push(row.into_any_element());
        }
        if let Some(err) = &m.banner_error {
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(note_box(Tone::Danger, err.clone()))
                    .child(self.ghost_button("err-dismiss", "Đóng", UiAction::DismissError))
                    .into_any_element(),
            );
        }
        if let Some(issue) = &m.host_issue {
            rows.push(note_box(Tone::Danger, issue.clone()).into_any_element());
        }
        #[cfg(feature = "sender")]
        match &m.update {
            UpdateView::Available(ver) => {
                let app = self.app.clone();
                rows.push(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(note_box(Tone::Accent, format!("Có bản mới v{ver}")))
                        .child(
                            Button::new("update-go")
                                .label("Cập nhật")
                                .small()
                                .primary()
                                .rounded(px(8.))
                                .on_click(move |_, _, _cx| {
                                    app.borrow_mut().apply_action(UiAction::DownloadUpdate);
                                }),
                        )
                        .into_any_element(),
                );
            }
            UpdateView::Downloading(ver, pct) => {
                rows.push(note_box(Tone::Accent, format!("Đang tải v{ver} · {pct}%")).into_any_element());
            }
            UpdateView::Applying => {
                rows.push(note_box(Tone::Accent, "Đang cài đặt bản mới...").into_any_element());
            }
            UpdateView::Checking(true) => {
                rows.push(note_box(Tone::Neutral, "Đang kiểm tra cập nhật...").into_any_element());
            }
            _ => {}
        }
        if !m.firewall_ready {
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(note_box(Tone::Neutral, "Tường lửa LAN chưa mở"))
                    .child(self.ghost_button(
                        "fw-open",
                        "Mở tường lửa",
                        UiAction::InstallFirewall,
                    ))
                    .into_any_element(),
            );
        }
        if rows.is_empty() {
            None
        } else {
            Some(div().flex().flex_col().gap(px(8.)).children(rows))
        }
    }

    // ── Receiver ─────────────────────────────────────────────────────────────
    #[cfg(feature = "receiver")]
    fn source_card(&self, m: &ViewModel) -> Div {
        let app = &self.app;
        let mut list = div().flex().flex_col().gap(px(8.)).w_full();

        if m.hosts.is_empty() {
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(14.))
                    .py(px(14.))
                    .rounded(px(12.))
                    .bg(c(SURFACE_2))
                    .child(dot(Tone::Neutral, 8.))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .text_color(c(MUTED))
                            .child("Chưa thấy Máy 1 trong mạng"),
                    ),
            );
        } else {
            for (i, h) in m.hosts.iter().take(5).enumerate() {
                let selected = h.key == m.selected_host_key;
                let key_select = h.key.clone();
                let key_start = h.key.clone();
                let sub = format!("{} · {} Hz · {}", h.gpu_name, h.refresh_hz, h.key);
                let select_app = app.clone();
                let start_app = app.clone();
                let row = div()
                    .id(("host-row", i))
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .px(px(12.))
                    .py(px(9.))
                    .rounded(px(12.))
                    .bg(c(if selected { 0x141E30 } else { SURFACE_2 }))
                    .border_1()
                    .border_color(c(if selected { ACCENT_LINE } else { SURFACE_2 }))
                    .cursor_pointer()
                    .on_click(move |_, _, _cx| {
                        select_app
                            .borrow_mut()
                            .apply_action(UiAction::SelectHost(key_select.clone()));
                    })
                    .child(dot(if selected { Tone::Accent } else { Tone::Neutral }, 8.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.))
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(TEXT))
                                    .truncate()
                                    .child(h.host_name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(c(MUTED))
                                    .truncate()
                                    .child(sub),
                            ),
                    )
                    .child(
                        Button::new(format!("host-start-{i}"))
                            .label("Thu")
                            .small()
                            .rounded(px(8.))
                            .when(selected, |b| b.primary())
                            .when(!selected, |b| b.secondary())
                            .on_click(move |_, _, _cx| {
                                let mut ctl = start_app.borrow_mut();
                                ctl.apply_action(UiAction::SelectHost(key_start.clone()));
                                ctl.apply_action(UiAction::StartReceiver);
                            }),
                    );
                list = list.child(row);
            }
            if m.hosts.len() > 5 {
                list = list.child(
                    div()
                        .text_size(px(12.))
                        .text_color(c(FAINT))
                        .child(format!("+{} máy khác", m.hosts.len() - 5)),
                );
            }
        }

        let input = self.ip_input.clone();
        let connect_app = app.clone();
        let manual = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .pt(px(2.))
            .child(div().flex_1().min_w(px(0.)).child(Input::new(&self.ip_input).w_full()))
            .child(
                Button::new("ip-connect")
                    .label("Kết nối")
                    .small()
                    .secondary()
                    .rounded(px(8.))
                    .on_click(move |_, _, cx| {
                        let v = input.read(cx).value().to_string();
                        if !v.trim().is_empty() {
                            connect_app
                                .borrow_mut()
                                .apply_action(UiAction::ProbeManualIp(v));
                        }
                    }),
            );

        card()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(8.))
                            .child(strong_text("Nguồn"))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(c(MUTED))
                                    .child(if m.hosts.is_empty() {
                                        "Máy 1".to_owned()
                                    } else {
                                        format!("{} máy", m.hosts.len())
                                    }),
                            ),
                    )
                    .child(self.ghost_button("scan-net", "Quét mạng", UiAction::ScanNetwork)),
            )
            .child(list)
            .child(manual)
    }

    #[cfg(feature = "receiver")]
    fn control_card(&self, m: &ViewModel) -> Div {
        let app = &self.app;
        let selected_name = m
            .hosts
            .iter()
            .find(|h| h.key == m.selected_host_key)
            .or_else(|| m.hosts.first())
            .map(|h| h.host_name.clone());

        let (tone, title, sub) = if m.receiver_active {
            if m.receiver_connected {
                (
                    Tone::Ok,
                    "Đang thu".to_owned(),
                    selected_name
                        .clone()
                        .unwrap_or_else(|| "Máy 1".to_owned()),
                )
            } else {
                (
                    Tone::Warn,
                    "Đang kết nối...".to_owned(),
                    m.receiver_status_detail.clone(),
                )
            }
        } else if m.receiver_busy {
            (
                Tone::Warn,
                "Đang kết nối...".to_owned(),
                "Đang chờ Máy 1".to_owned(),
            )
        } else {
            (
                Tone::Neutral,
                "Sẵn sàng".to_owned(),
                match &selected_name {
                    Some(name) => format!("Nguồn: {name}"),
                    None => "Chọn nguồn để bắt đầu".to_owned(),
                },
            )
        };

        let status_btn = if m.receiver_active {
            let a = app.clone();
            Button::new("recv-main")
                .label(if m.receiver_busy { "Đang dừng..." } else { "Dừng" })
                .danger()
                .large()
                .rounded(px(10.))
                .disabled(m.receiver_busy)
                .on_click(move |_, _, _cx| {
                    a.borrow_mut().apply_action(UiAction::StopReceiver);
                })
        } else {
            let a = app.clone();
            Button::new("recv-main")
                .label(if m.receiver_busy { "Đang kết nối..." } else { "Bắt đầu" })
                .primary()
                .large()
                .rounded(px(10.))
                .disabled(m.receiver_busy)
                .on_click(move |_, _, _cx| {
                    a.borrow_mut().apply_action(UiAction::StartReceiver);
                })
        };

        // Recording block.
        let rec_tone = if m.rec_active {
            if m.rec.recording {
                Tone::Ok
            } else {
                Tone::Warn
            }
        } else if m.rec_stopping {
            Tone::Warn
        } else if m.last_record_summary.is_some() {
            Tone::Ok
        } else {
            Tone::Neutral
        };
        let rec_line: String = if m.rec_active {
            if m.rec.recording {
                format!(
                    "{} · {} · {}",
                    m.rec.active_file,
                    format_bytes_human(m.rec.bytes_written),
                    format_duration_hms(m.rec.elapsed_secs),
                )
            } else if m.rec_stopping || m.rec.finalizing {
                "Đang chốt tệp...".to_owned()
            } else {
                "Chờ tín hiệu để ghi...".to_owned()
            }
        } else if m.rec_stopping {
            "Đang chốt tệp và đồng bộ...".to_owned()
        } else if let Some(summary) = &m.last_record_summary {
            summary.clone()
        } else if m.auto_record_fhd {
            "Tự lưu khi bắt đầu thu".to_owned()
        } else {
            "Đang tắt".to_owned()
        };

        let rec_toggle = Switch::new("auto-rec")
            .checked(m.auto_record_fhd)
            .label("Tự lưu")
            .on_change(switch(app, UiAction::ToggleAutoRecord));

        let rec_button: Option<Button> = if m.rec_active {
            let a = app.clone();
            Some(
                Button::new("rec-stop")
                    .label(if m.rec_stopping { "Đang lưu..." } else { "Dừng lưu" })
                    .small()
                    .danger()
                    .rounded(px(8.))
                    .disabled(m.rec_stopping)
                    .on_click(move |_, _, _cx| {
                        a.borrow_mut().apply_action(UiAction::StopRecorder);
                    }),
            )
        } else if m.receiver_active && !m.rec_stopping {
            let a = app.clone();
            Some(
                Button::new("rec-start")
                    .label("Ghi ngay")
                    .small()
                    .primary()
                    .rounded(px(8.))
                    .on_click(move |_, _, _cx| {
                        a.borrow_mut().apply_action(UiAction::StartRecorder);
                    }),
            )
        } else {
            None
        };

        let mut extras: Vec<Button> = Vec::new();
        extras.push(self.ghost_button("open-rec-dir", "Mở thư mục", UiAction::OpenRecordFolder));

        let mut rec_block = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(dot(rec_tone, 9.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.))
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(TEXT))
                                    .child("Ghi MP4"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(c(MUTED))
                                    .truncate()
                                    .child(rec_line),
                            ),
                    )
                    .child(rec_toggle)
                    .children(rec_button),
            );
        if let Some(err) = &m.rec.last_error {
            rec_block = rec_block.child(
                div()
                    .text_size(px(12.))
                    .text_color(c(DANGER))
                    .truncate()
                    .child(err.clone()),
            );
        }
        if m.record_low_disk && m.rec_active {
            rec_block = rec_block.child(
                div()
                    .text_size(px(12.))
                    .text_color(c(WARN))
                    .child(format!(
                        "Ổ đệm sắp đầy · còn {:.1} GB",
                        m.record_free_gb.unwrap_or(0.)
                    )),
            );
        }

        // Save location for recorded MP4s: shows exactly the local folder the recorder uses on
        // its next start. "Đổi thư mục" opens the native folder picker and persists to settings.json.
        let rec_locked = m.rec_active || m.rec_stopping;
        let rec_input = self.record_path_input.clone();
        let rec_app = app.clone();
        let save_value = if m.record_path.trim().is_empty() {
            "Chưa chọn thư mục".to_owned()
        } else {
            m.record_path.clone()
        };
        let save_btn = Button::new("rec-dir-pick")
            .label("Đổi thư mục")
            .small()
            .secondary()
            .rounded(px(8.))
            .disabled(rec_locked)
            .on_click(move |_, window, cx| {
                rec_app.borrow_mut().apply_action(UiAction::PickRecordFolder);
                let text = rec_app.borrow_mut().view_model().record_path;
                rec_input.update(cx, |state, cx| {
                    state.set_value(SharedString::from(text), window, cx);
                });
            });

        let save_row = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .flex_none()
                    .text_size(px(12.5))
                    .text_color(c(MUTED))
                    .child("Lưu tại"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(8.))
                    .bg(c(SURFACE_2))
                    .font_family(MONO_FONT)
                    .text_size(px(12.))
                    .text_color(c(if rec_locked { FAINT } else { TEXT_2 }))
                    .truncate()
                    .child(save_value),
            )
            .child(save_btn);

        let mut remote_bar: Option<Div> = None;
        if m.direct_mode_active && m.receiver_connected {
            let toggle_udp = !m.direct_udp_active;
            let st = m.remote_sender_state.as_ref();
            let cur_mbps = st.and_then(|s| s["bitrateMbps"].as_u64()).unwrap_or(0);
            let cur_codec = st.and_then(|s| s["codec"].as_str()).unwrap_or("");
            let cur_fps = st.and_then(|s| s["fps"].as_u64()).unwrap_or(0);
            let cur_w = st.and_then(|s| s["width"].as_u64()).unwrap_or(0);
            let cur_webcam = st.and_then(|s| s["webcam"].as_bool()).unwrap_or(true);
            let cur_audio_mode = st.and_then(|s| s["audioMode"].as_str()).unwrap_or("system");
            let cur_audio_app = st.and_then(|s| s["audioApp"].as_str()).unwrap_or("");
            let cur_display = st.and_then(|s| s["display"].as_str()).unwrap_or("");
            let cur_gpu = st.and_then(|s| s["encoderGpu"].as_str()).unwrap_or("");
            let cur_cam_dev = st.and_then(|s| s["webcamDevice"].as_str()).unwrap_or("");
            let enc_name = st.and_then(|s| s["encoder"].as_str()).unwrap_or("");
            let enc_ms = st.and_then(|s| s["encodeMs"].as_f64()).unwrap_or(0.0);
            let zc = st.and_then(|s| s["zeroCopy"].as_bool()).unwrap_or(false);

            let rc_btn = |id: &'static str, label: String, active: bool, action: UiAction| {
                Button::new(id)
                    .label(label)
                    .small()
                    .when(active, |b| b.primary())
                    .when(!active, |b| b.ghost())
                    .rounded(px(7.))
                    .on_click(click(&self.app, action))
            };
            let rc_btn_str = |id: String, label: String, active: bool, action: UiAction| {
                Button::new(SharedString::from(id))
                    .label(label)
                    .small()
                    .when(active, |b| b.primary())
                    .when(!active, |b| b.ghost())
                    .rounded(px(7.))
                    .on_click(click(&self.app, action))
            };

            let mut row1 = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .flex_none()
                        .text_size(px(12.))
                        .text_color(c(MUTED))
                        .child("Máy 1:"),
                )
                .child(self.ghost_button("rc-idr", "Làm mới hình", UiAction::DirectRequestKeyframe))
                .child(self.ghost_button(
                    "rc-tx",
                    if m.direct_udp_active { "Chuyển TCP" } else { "Chuyển UDP+FEC" },
                    UiAction::DirectSetTransport(toggle_udp),
                ))
                .child(rc_btn("rc-15m", "15M".to_owned(), cur_mbps == 15, UiAction::DirectRemoteConfig(serde_json::json!({"bitrate_kbps": 15000}))))
                .child(rc_btn("rc-25m", "25M".to_owned(), cur_mbps == 25, UiAction::DirectRemoteConfig(serde_json::json!({"bitrate_kbps": 25000}))))
                .child(rc_btn("rc-40m", "40M".to_owned(), cur_mbps == 40, UiAction::DirectRemoteConfig(serde_json::json!({"bitrate_kbps": 40000}))))
                .child(rc_btn("rc-h264", "H.264".to_owned(), cur_codec.eq_ignore_ascii_case("H.264"), UiAction::DirectRemoteConfig(serde_json::json!({"codec": "H.264"}))))
                .child(rc_btn("rc-hevc", "HEVC".to_owned(), cur_codec.eq_ignore_ascii_case("HEVC"), UiAction::DirectRemoteConfig(serde_json::json!({"codec": "HEVC"}))))
                .child(rc_btn("rc-60", "60fps".to_owned(), cur_fps == 60, UiAction::DirectRemoteConfig(serde_json::json!({"fps": 60}))))
                .child(rc_btn("rc-120", "120fps".to_owned(), cur_fps == 120, UiAction::DirectRemoteConfig(serde_json::json!({"fps": 120}))))
                .child(rc_btn("rc-1080", "1080p".to_owned(), cur_w == 1920, UiAction::DirectRemoteConfig(serde_json::json!({"resolution": "1920x1080"}))))
                .child(rc_btn("rc-2k", "2K".to_owned(), cur_w == 2560, UiAction::DirectRemoteConfig(serde_json::json!({"resolution": "2560x1440"}))));
            row1 = row1.child(self.ghost_button("rc-restart", "Khởi động lại M1", UiAction::DirectRemoteConfig(serde_json::json!({"restart_sender": true}))));

            let mut panel = div().flex().flex_col().gap(px(6.)).child(row1);
            if let Some(s) = st {
                let mut row2 = div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(12.))
                            .text_color(c(MUTED))
                            .child("Thiết bị:"),
                    )
                    .child(rc_btn(
                        "rc-cam-toggle",
                        if cur_webcam { "Cam M1: Bật".to_owned() } else { "Cam M1: Tắt".to_owned() },
                        cur_webcam,
                        UiAction::DirectRemoteConfig(serde_json::json!({"webcam": !cur_webcam})),
                    ))
                    .child(rc_btn(
                        "rc-aud-sys",
                        "Tiếng: Toàn máy".to_owned(),
                        cur_audio_mode == "system",
                        UiAction::DirectRemoteConfig(serde_json::json!({"audio_mode": "system"})),
                    ));
                if let Some(apps) = s["audioApps"].as_array() {
                    for (i, a) in apps.iter().take(4).enumerate() {
                        let exe = a["exe"].as_str().unwrap_or("");
                        let lbl = a["label"].as_str().unwrap_or(exe);
                        if !exe.is_empty() {
                            row2 = row2.child(rc_btn_str(
                                format!("rc-aud-app-{i}"),
                                lbl.to_owned(),
                                cur_audio_mode == "app" && cur_audio_app.eq_ignore_ascii_case(exe),
                                UiAction::DirectRemoteConfig(serde_json::json!({"audio_mode": "app", "audio_app": exe})),
                            ));
                        }
                    }
                }
                if let Some(disps) = s["displays"].as_array().filter(|d| d.len() > 1) {
                    for (i, d) in disps.iter().enumerate() {
                        let id = d["id"].as_str().unwrap_or("");
                        let lbl = d["label"].as_str().unwrap_or(id);
                        if !id.is_empty() {
                            row2 = row2.child(rc_btn_str(
                                format!("rc-disp-{i}"),
                                lbl.to_owned(),
                                cur_display == id,
                                UiAction::DirectRemoteConfig(serde_json::json!({"display": id})),
                            ));
                        }
                    }
                }
                if let Some(gpus) = s["gpus"].as_array().filter(|g| g.len() > 1) {
                    row2 = row2.child(rc_btn(
                        "rc-gpu-auto",
                        "GPU Tự động".to_owned(),
                        cur_gpu.is_empty(),
                        UiAction::DirectRemoteConfig(serde_json::json!({"encoder_gpu": ""})),
                    ));
                    for (i, g) in gpus.iter().enumerate() {
                        if let Some(name) = g.as_str().filter(|n| !n.is_empty()) {
                            row2 = row2.child(rc_btn_str(
                                format!("rc-gpu-{i}"),
                                name.to_owned(),
                                cur_gpu == name,
                                UiAction::DirectRemoteConfig(serde_json::json!({"encoder_gpu": name})),
                            ));
                        }
                    }
                }
                if let Some(cams) = s["webcams"].as_array().filter(|c| c.len() > 1) {
                    for (i, cam) in cams.iter().enumerate() {
                        if let Some(name) = cam.as_str().filter(|n| !n.is_empty()) {
                            row2 = row2.child(rc_btn_str(
                                format!("rc-wcam-{i}"),
                                name.to_owned(),
                                cur_cam_dev.eq_ignore_ascii_case(name),
                                UiAction::DirectRemoteConfig(serde_json::json!({"webcam_device": name})),
                            ));
                        }
                    }
                }
                panel = panel.child(row2);
                let mut input_row = div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(12.))
                            .text_color(c(MUTED))
                            .child("Chuột/Phím:"),
                    )
                    .child(rc_btn(
                        "rc-pad-toggle",
                        if m.remote_input_pad { "Ẩn Trackpad".to_owned() } else { "Mở Trackpad M1".to_owned() },
                        m.remote_input_pad,
                        UiAction::ToggleRemoteInputPad(!m.remote_input_pad),
                    ))
                    .child(self.ghost_button("rc-k-wind", "Win+D", UiAction::DirectRemoteInput(crate::direct::RemoteInputEvent::KeyCombo { vks: vec![0x5B, b'D' as u16] })))
                    .child(self.ghost_button("rc-k-alttab", "Alt+Tab", UiAction::DirectRemoteInput(crate::direct::RemoteInputEvent::KeyCombo { vks: vec![0x12, 0x09] })))
                    .child(self.ghost_button("rc-k-esc", "Esc", UiAction::DirectRemoteInputs(vec![
                        crate::direct::RemoteInputEvent::Key { vk: 0x1B, scan: 0, down: true, extended: false },
                        crate::direct::RemoteInputEvent::Key { vk: 0x1B, scan: 0, down: false, extended: false },
                    ])))
                    .child(self.ghost_button("rc-k-enter", "Enter", UiAction::DirectRemoteInputs(vec![
                        crate::direct::RemoteInputEvent::Key { vk: 0x0D, scan: 0, down: true, extended: false },
                        crate::direct::RemoteInputEvent::Key { vk: 0x0D, scan: 0, down: false, extended: false },
                    ])));
                let _ = &mut input_row;
                panel = panel.child(input_row);

                if m.remote_input_pad {
                    let focus = self.remote_pad_focus.clone();
                    let focus_down = self.remote_pad_focus.clone();
                    let last_move = self.remote_pad_last_pos.clone();
                    let last_down = self.remote_pad_last_pos.clone();
                    let app_move = self.app.clone();
                    let app_down = self.app.clone();
                    let app_up = self.app.clone();
                    let app_wheel = self.app.clone();
                    let app_key = self.app.clone();
                    let pad = div()
                        .id("remote-trackpad")
                        .track_focus(&focus)
                        .w_full()
                        .h(px(120.))
                        .rounded(px(10.))
                        .bg(c(SURFACE_2))
                        .border_1()
                        .border_color(c(ACCENT_LINE))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.))
                        .text_color(c(MUTED))
                        .child("Di chuột, click trái/phải, cuộn, hoặc bấm vào đây rồi gõ phím trực tiếp sang Máy 1")
                        .on_mouse_move(move |ev: &MouseMoveEvent, _, _| {
                            let x: f32 = ev.position.x.into();
                            let y: f32 = ev.position.y.into();
                            if let Some((px0, py0)) = last_move.get() {
                                let dx = ((x - px0) * 2.0).round() as i16;
                                let dy = ((y - py0) * 2.0).round() as i16;
                                if dx != 0 || dy != 0 {
                                    app_move.borrow_mut().apply_action(UiAction::DirectRemoteInput(
                                        crate::direct::RemoteInputEvent::MouseMoveRel { dx, dy },
                                    ));
                                }
                            }
                            last_move.set(Some((x, y)));
                        })
                        .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, window, cx| {
                            window.focus(&focus_down, cx);
                            last_down.set(Some((ev.position.x.into(), ev.position.y.into())));
                            app_down.borrow_mut().apply_action(UiAction::DirectRemoteInput(
                                crate::direct::RemoteInputEvent::MouseButton { button: 0, down: true },
                            ));
                        })
                        .on_mouse_down(MouseButton::Right, {
                            let app_rd = self.app.clone();
                            move |_, _, _| {
                                app_rd.borrow_mut().apply_action(UiAction::DirectRemoteInput(
                                    crate::direct::RemoteInputEvent::MouseButton { button: 1, down: true },
                                ));
                            }
                        })
                        .on_mouse_up(MouseButton::Left, move |_, _, _| {
                            app_up.borrow_mut().apply_action(UiAction::DirectRemoteInput(
                                crate::direct::RemoteInputEvent::MouseButton { button: 0, down: false },
                            ));
                        })
                        .on_mouse_up(MouseButton::Right, {
                            let app_ru = self.app.clone();
                            move |_, _, _| {
                                app_ru.borrow_mut().apply_action(UiAction::DirectRemoteInput(
                                    crate::direct::RemoteInputEvent::MouseButton { button: 1, down: false },
                                ));
                            }
                        })
                        .on_scroll(move |ev: &ScrollEvent, _, _| {
                            let pd = ev.delta.pixel_delta(px(20.));
                            let dy = (f32::from(pd.y) * 6.0).round().clamp(-32768.0, 32767.0) as i16;
                            let dx = (f32::from(pd.x) * 6.0).round().clamp(-32768.0, 32767.0) as i16;
                            if dy != 0 || dx != 0 {
                                app_wheel.borrow_mut().apply_action(UiAction::DirectRemoteInput(
                                    crate::direct::RemoteInputEvent::MouseWheel { delta_y: dy, delta_x: dx },
                                ));
                            }
                        })
                        .on_key_down(move |ev: &KeyDownEvent, _, _| {
                            let ks = &ev.keystroke;
                            let mods = ks.modifiers;
                            if mods.control || mods.alt || mods.platform {
                                let mut vks = Vec::new();
                                if mods.control { vks.push(0x11); }
                                if mods.alt { vks.push(0x12); }
                                if mods.platform { vks.push(0x5B); }
                                if mods.shift { vks.push(0x10); }
                                if let Some(vk) = crate::direct::key_name_to_vk(&ks.key) {
                                    vks.push(vk);
                                    app_key.borrow_mut().apply_action(UiAction::DirectRemoteInput(
                                        crate::direct::RemoteInputEvent::KeyCombo { vks },
                                    ));
                                }
                                return;
                            }
                            if let Some(vk) = crate::direct::key_name_to_vk(&ks.key) {
                                if ks.key.len() > 1 {
                                    app_key.borrow_mut().apply_action(UiAction::DirectRemoteInputs(vec![
                                        crate::direct::RemoteInputEvent::Key { vk, scan: 0, down: true, extended: false },
                                        crate::direct::RemoteInputEvent::Key { vk, scan: 0, down: false, extended: false },
                                    ]));
                                    return;
                                }
                            }
                            if let Some(ref chs) = ks.key_char {
                                let mut evs = Vec::new();
                                for u in chs.encode_utf16() {
                                    evs.push(crate::direct::RemoteInputEvent::UnicodeChar { ch: u, down: true });
                                    evs.push(crate::direct::RemoteInputEvent::UnicodeChar { ch: u, down: false });
                                }
                                if !evs.is_empty() {
                                    app_key.borrow_mut().apply_action(UiAction::DirectRemoteInputs(evs));
                                }
                            }
                        });
                    panel = panel.child(pad);
                }
                if !enc_name.is_empty() {
                    let zc_tag = if zc { " · GPU ZC" } else { "" };
                    let mfps = s["measuredFps"].as_f64().unwrap_or(0.0);
                    let fps_tag = if mfps > 0.0 {
                        format!(" · M1 {mfps:.1} fps")
                    } else {
                        String::new()
                    };
                    panel = panel.child(
                        div()
                            .text_size(px(11.5))
                            .text_color(c(MUTED))
                            .child(format!("Encoder M1: {enc_name} · {enc_ms:.1} ms{fps_tag}{zc_tag}")),
                    );
                }
            }
            remote_bar = Some(panel);
        }

        card()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(14.))
                    .child(dot(tone, 12.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .flex_1()
                            .min_w(px(0.))
                            .child(
                                div()
                                    .text_size(px(26.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(TEXT))
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .text_color(c(MUTED))
                                    .truncate()
                                    .child(sub),
                            ),
                    )
                    .child(status_btn),
            )
            .when_some(remote_bar, |el, rb| el.child(rb))
            .child(divider())
            .child(rec_block)
            .child(save_row)
            .child(div().flex().items_center().gap(px(6.)).children(extras))
    }

    #[cfg(feature = "receiver")]
    fn settings_card(&self, m: &ViewModel, locked: bool) -> Div {
        // Audio is fixed to the LANStream virtual Capture Card's shared PCM ring.
        // No external mixer / virtual cable is selectable or required.
        let audio_value = div()
            .flex()
            .items_center()
            .gap(px(7.))
            .child(dot(Tone::Ok, 7.))
            .child(
                div()
                    .px(px(10.))
                    .py(px(5.))
                    .rounded(px(9.))
                    .bg(c(SURFACE_2))
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(TEXT))
                    .child("Card ảo · PCM ring"),
            );

        let codec_seg = seg(vec![
            self.opt("codec-h264", "H.264", m.video_codec == "H.264", locked, UiAction::SetCodec("H.264".to_owned())),
            self.opt("codec-hevc", "H.265", m.video_codec == "HEVC", locked, UiAction::SetCodec("HEVC".to_owned())),
            self.opt("codec-auto", "Tự động", m.video_codec != "H.264" && m.video_codec != "HEVC", locked, UiAction::SetCodec("auto".to_owned())),
        ]);

        let decode_seg = seg(vec![
            self.opt("dec-cpu", "CPU", !m.gpu_hardware_decode, locked, UiAction::SetHardwareDecode(false)),
            self.opt("dec-gpu", "GPU", m.gpu_hardware_decode, locked, UiAction::SetHardwareDecode(true)),
        ]);

        let mut card_el = card()
            .child(section_title("Cài đặt"))
            .child(setting_row("Video LAN", div().text_color(c(TEXT)).child("2K tự động → 1080p60 Ultra")))
            .child(setting_row("Bitrate", div().text_color(c(TEXT)).child("Tự động theo kết nối")))
            .child(setting_row("Âm thanh", audio_value));

        card_el = card_el
            .child(setting_row("Video", codec_seg))
            .child(setting_row("Giải mã", decode_seg));
        if m.gpu_hardware_decode && m.gpus.len() > 1 && !m.intel_igpu_only {
            card_el = card_el.child(
                div()
                    .text_size(px(11.5))
                    .text_color(c(FAINT))
                    .child("GPU giải mã: Moonlight / Windows tự chọn card"),
            );
        }
        if m.gpu_hardware_decode && m.intel_igpu_only {
            card_el = card_el.child(
                div()
                    .text_size(px(12.))
                    .text_color(c(WARN))
                    .child("Intel iGPU: nên dùng CPU"),
            );
        }
        card_el
            .child(divider())
            .child(setting_row(
                "Xuất hình",
                Switch::new("vcam-switch")
                    .checked(m.virtual_capture_card)
                    .label(if m.virtual_capture_card {
                        "Capture Card ảo"
                    } else {
                        "Cửa sổ xem"
                    })
                    .disabled(locked)
                    .on_change(switch(&self.app, UiAction::SetVirtualCaptureCard)),
            ))
    }

    #[cfg(feature = "receiver")]
    fn device_card(&self, m: &ViewModel) -> Div {
        let app = &self.app;
        let mut el = card().child(section_title("Thiết bị"));

        el = el.child(kv_row(
            "Capture Card",
            if m.vcam_ready { "Sẵn sàng" } else { "Chưa đăng ký" },
            Some(if m.vcam_ready { Tone::Ok } else { Tone::Warn }),
        ));
        if !m.vcam_ready {
            let a = app.clone();
            el = el.child(
                Button::new("reg-vcam")
                    .label("Kích hoạt Capture Card")
                    .small()
                    .secondary()
                    .rounded(px(8.))
                    .on_click(move |_, _, _cx| {
                        a.borrow_mut().apply_action(UiAction::RegisterVcam);
                    }),
            );
        }
        el = el.child(kv_row(
            "Tín hiệu",
            m.vcam_text.clone(),
            Some(if m.vcam_active { Tone::Ok } else { Tone::Neutral }),
        ));
        let device_name = match m.slot {
            2 => "LANStream Capture P2",
            3 => "LANStream Capture P3",
            _ => "LANStream Capture Card",
        };
        el = el.child(kv_row("Thiết bị", device_name, None));

        el
    }

    /// Receiver-side webcam + webcam-audio switches. The camera and its mic live on
    /// Máy 1 (always ON there); Máy 2 only chooses whether to use them for this slot.
    #[cfg(feature = "receiver")]
    fn webcam_card(&self, m: &ViewModel) -> Div {
        let cam_tone = if !m.webcam_overlay {
            Tone::Neutral
        } else if !m.receiver_active && !m.receiver_busy {
            Tone::Neutral
        } else if m.remote_webcam_active {
            Tone::Ok
        } else {
            Tone::Warn
        };
        let cam_status = if !m.webcam_overlay {
            "Đang tắt — không nhận hình webcam từ Máy 1".to_owned()
        } else if !m.receiver_active && !m.receiver_busy {
            "Đang bật — tự nhận khi bắt đầu Nhận".to_owned()
        } else if m.remote_webcam_active {
            format!(
                "Đang nhận từ Máy 1: {}",
                m.remote_webcam_name
                    .clone()
                    .unwrap_or_else(|| "Webcam".to_owned())
            )
        } else {
            "Đang chờ webcam từ Máy 1...".to_owned()
        };
        let audio_tone = if !m.webcam_mic_enabled {
            Tone::Neutral
        } else if !m.receiver_active && !m.receiver_busy {
            Tone::Neutral
        } else if m.remote_audio_active {
            Tone::Ok
        } else {
            Tone::Neutral
        };
        let audio_status = if !m.webcam_mic_enabled {
            "Đang tắt tiếng webcam — vẫn nhận tiếng hệ thống/app từ Máy 1".to_owned()
        } else if !m.receiver_active && !m.receiver_busy {
            "Đang bật — tự nhận khi bắt đầu Nhận".to_owned()
        } else if m.remote_audio_active {
            m.remote_audio_status
                .clone()
                .unwrap_or_else(|| "Đang nhận âm thanh từ Máy 1".to_owned())
        } else {
            "Đang chờ âm thanh từ Máy 1...".to_owned()
        };
        card()
            .p(px(14.))
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .flex_1()
                            .min_w(px(0.))
                            .child(section_title("Webcam"))
                            .child(dot(cam_tone, 7.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(c(TEXT_2))
                                    .truncate()
                                    .child(cam_status),
                            ),
                    )
                    .child(
                        Switch::new("recv-webcam-switch")
                            .checked(m.webcam_overlay)
                            .label("Bật webcam")
                            .on_change(switch(&self.app, UiAction::ToggleWebcamOverlay)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .flex_1()
                            .min_w(px(0.))
                            .child(section_title("Tiếng webcam"))
                            .child(dot(audio_tone, 7.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(c(TEXT_2))
                                    .truncate()
                                    .child(audio_status),
                            ),
                    )
                    .child(
                        Switch::new("recv-webcam-mic-switch")
                            .checked(m.webcam_mic_enabled)
                            .label("Bật tiếng webcam")
                            .on_change(switch(&self.app, UiAction::ToggleWebcamMic)),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(c(FAINT))
                    .child("Tùy chỉnh ngay trên Máy 2. Máy 1 luôn bật webcam và lấy tiếng webcam; Máy 2 không dùng webcam/mic cục bộ."),
            )
    }

    #[cfg(feature = "receiver")]
    fn receiver_view(&self, m: &ViewModel) -> AnyElement {
        let locked = m.receiver_active || m.receiver_busy;
        let left = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .gap(px(14.))
            .child(self.source_card(m))
            .child(self.control_card(m))
            .child(self.webcam_card(m));
        let right = div()
            .flex()
            .flex_col()
            .flex_none()
            .min_h(px(0.))
            .w(px(392.))
            .gap(px(14.))
            .child(self.settings_card(m, locked))
            .child(self.device_card(m));
        div()
            .flex()
            .flex_1()
            .min_h(px(0.))
            .gap(px(14.))
            .child(left)
            .child(right)
            .into_any_element()
    }

fn log_panel(&self, m: &ViewModel) -> Div {
        let start = m.logs.len().saturating_sub(9);
        let mut lines = div().flex().flex_col().gap(px(3.));
        if m.logs.is_empty() {
            lines = lines.child(
                div()
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .text_color(c(FAINT))
                    .child("Chưa có nhật ký"),
            );
        } else {
            for line in &m.logs[start..] {
                lines = lines.child(
                    div()
                        .font_family(MONO_FONT)
                        .text_size(px(11.5))
                        .text_color(c(MUTED))
                        .truncate()
                        .child(line.clone()),
                );
            }
        }
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(6.))
            .mx(px(22.))
            .mb(px(10.))
            .px(px(14.))
            .py(px(10.))
            .rounded(px(12.))
            .bg(c(SURFACE))
            .border_1()
            .border_color(c(BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(MUTED))
                            .child("NHẬT KÝ"),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(c(FAINT))
                            .child(format!("{} dòng", m.logs.len())),
                    ),
            )
            .child(lines)
    }

    fn footer(&self, m: &ViewModel, cx: &mut Context<Self>) -> Div {
        let latest = m
            .logs
            .last()
            .cloned()
            .unwrap_or_else(|| "Chưa có nhật ký".to_owned());
        let show_logs = self.show_logs;
        div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .h(px(36.))
            .px(px(22.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .text_color(c(FAINT))
                    .truncate()
                    .child(latest),
            )
            .child(
                Button::new("toggle-logs")
                    .label(if show_logs { "Ẩn nhật ký" } else { "Nhật ký" })
                    .xsmall()
                    .ghost()
                    .rounded(px(7.))
                    .on_click(cx.listener(|this, _: &ClickEvent, _: &mut Window, cx| {
                        this.show_logs = !this.show_logs;
                        cx.notify();
                    })),
            )
    }
}

impl Render for LanStreamView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let m = self.app.borrow_mut().view_model();
        // Only the sender-only build (LANStream.exe on Máy 1) collapses to the one-button view.
        // LANStreamReceiver.exe also compiles the sender feature (tray, updater, sender audio),
        // so gating on the feature alone made the receiver worker draw the sender window.
        #[cfg(all(feature = "sender", not(feature = "receiver")))]
        if m.mode == crate::TabMode::Sender {
            return self.minimal_sender_view(&m);
        }
        #[cfg(feature = "receiver")]
        {
            let mut body = div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .child(self.top_bar(&m));
            if let Some(notices) = self.notices(&m) {
                body = body.child(div().flex_none().px(px(22.)).pt(px(14.)).child(notices));
            }
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.))
                    .px(px(22.))
                    .pt(px(16.))
                    .pb(px(14.))
                    .overflow_hidden()
                    .child(self.receiver_view(&m)),
            );
            if self.show_logs {
                body = body.child(self.log_panel(&m));
            }
            body = body.child(self.footer(&m, _cx));
            return div()
                .size_full()
                .flex()
                .flex_col()
                .bg(c(BG))
                .text_color(c(TEXT))
                .font_family(UI_FONT)
                .text_size(px(14.))
                .child(body)
                .into_any_element();
        }
        #[cfg(not(feature = "receiver"))]
        {
            self.minimal_sender_view(&m)
        }
    }
}

impl LanStreamView {
    /// Ultra-minimal sender window (Máy 1): one ON/OFF button and a one-line status.
    #[cfg(feature = "sender")]
    #[allow(dead_code)]
    fn minimal_sender_view(&self, m: &ViewModel) -> AnyElement {
        let active = m.sender_active;
        let busy = m.sender_busy;
        let (status_text, status_tone) = if busy {
            (
                if active { "Đang dừng..." } else { "Đang khởi động..." },
                Tone::Warn,
            )
        } else if active {
            ("Đang gửi", Tone::Ok)
        } else {
            ("Đã tắt", Tone::Neutral)
        };
        let app = self.app.clone();
        let button = Button::new("power-toggle")
            .label(if busy {
                "Đang xử lý..."
            } else if active {
                "TẮT"
            } else {
                "BẬT"
            })
            .large()
            .rounded(px(12.))
            .when(active, |b| b.danger())
            .when(!active, |b| b.primary())
            .disabled(busy)
            .w_full()
            .on_click(move |_, _, _cx| {
                app.borrow_mut().apply_action(if active {
                    UiAction::StopSender
                } else {
                    UiAction::StartSender
                });
            });
        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .p(px(18.))
            .bg(c(BG))
            .text_color(c(TEXT))
            .font_family(UI_FONT)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(dot(status_tone, 8.))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c(TEXT_2))
                            .child(status_text),
                    ),
            )
            .when(active && !m.sender_live_detail.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(px(11.))
                        .text_color(c(TEXT_2))
                        .child(m.sender_live_detail.clone()),
                )
            })
            .child(div().w(px(250.)).child(button));
        #[cfg(feature = "sender")]
        match &m.update {
            UpdateView::Available(ver) => {
                let app = self.app.clone();
                root = root.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(c(ACCENT))
                                .child(format!("Có bản mới v{ver}")),
                        )
                        .child(
                            Button::new("mini-update")
                                .label("Cập nhật")
                                .small()
                                .primary()
                                .rounded(px(7.))
                                .on_click(move |_, _, _cx| {
                                    app.borrow_mut().apply_action(UiAction::DownloadUpdate);
                                }),
                        ),
                );
            }
            UpdateView::Downloading(ver, pct) => {
                root = root.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(c(ACCENT))
                        .child(format!("Đang tải v{ver} · {pct}%")),
                );
            }
            UpdateView::Applying => {
                root = root.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(c(ACCENT))
                        .child("Đang cài đặt bản mới..."),
                );
            }
            _ => {}
        }
        if let Some(err) = m.banner_error.as_ref().filter(|e| !e.trim().is_empty()) {
            root = root.child(
                div()
                    .w_full()
                    .max_w(px(320.))
                    .text_size(px(11.5))
                    .text_color(c(DANGER))
                    .child(err.clone()),
            );
        }
        // Compact error-report button (Máy 1): posts the current error/log context to telemetry.
        let report_button = Button::new("mini-report")
            .label(if m.report_inflight { "Đang gửi lỗi..." } else { "Báo lỗi" })
            .small()
            .ghost()
            .rounded(px(7.))
            .disabled(m.report_inflight)
            .on_click(click(&self.app.clone(), UiAction::ReportIssue));
        let mut report_row = div()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .child(report_button);
        if let Some((tone, text)) = &m.report_notice {
            report_row = report_row.child(
                div()
                    .text_size(px(10.5))
                    .text_color(tone_color(*tone))
                    .child(text.clone()),
            );
        }
        root = root.child(report_row);
        root.into_any_element()
    }
}

// ── Closures ─────────────────────────────────────────────────────────────────
fn click(
    app: &Rc<RefCell<LanStreamApp>>,
    action: UiAction,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let app = app.clone();
    move |_, _, _cx| {
        app.borrow_mut().apply_action(action.clone());
    }
}

fn switch<F>(app: &Rc<RefCell<LanStreamApp>>, make: F) -> impl Fn(&bool, &mut Window, &mut App) + 'static
where
    F: Fn(bool) -> UiAction + 'static,
{
    let app = app.clone();
    move |checked, _, _cx| {
        app.borrow_mut().apply_action(make(*checked));
    }
}
