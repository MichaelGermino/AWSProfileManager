//! The main window: client-drawn title bar, navigation rail, the current page, and toasts.

use gpui::{div, prelude::*, px, Context, Entity, FocusHandle, FontWeight, IntoElement, Role, SharedString, Subscription, Window};
use gpui_component::TitleBar;

use crate::a11y::PressExt as _;
use crate::dialogs::DialogView;
use crate::lock::LockView;
use crate::model::{AppModel, LockState, Page};
use crate::profiles::ProfilesView;
use crate::settings::SettingsView;
use crate::terminal_page::TerminalPage;
use crate::theme::{size, FONT_SANS};
use crate::video::{BackgroundVideo, VideoRequest};
use crate::widgets::{icon, FocusRing as _};
use crate::wizard::WizardView;

pub struct Shell {
    model: Entity<AppModel>,
    profiles: Entity<ProfilesView>,
    /// The view for `model.dialog`, rebuilt when `dialog_seq` changes.
    dialog: Option<(u64, Entity<DialogView>)>,
    lock: Option<Entity<LockView>>,
    /// Built the first time Settings opens; refreshed each time it opens again (1.x reloaded on show).
    settings: Option<Entity<SettingsView>>,
    /// Built on the first visit to Terminal, which starts the shell (2.0: no background start).
    terminal: Option<Entity<TerminalPage>>,
    last_page: Page,
    /// The setup wizard, rebuilt when `wizard_seq` changes.
    wizard: Option<(u64, Entity<WizardView>)>,
    /// Keyboard focus for the tour card (Escape, arrows).
    tour_focus: FocusHandle,
    /// The background video layer; its decoder lives and dies with this window.
    video: Entity<BackgroundVideo>,
    /// Shown and not minimized (GPUI's window visibility); the video pauses otherwise.
    window_visible: bool,
    /// The configured video path and whether it exists, checked when the setting changes rather
    /// than on every frame.
    video_file: Option<(std::path::PathBuf, bool)>,
    /// What had keyboard focus when the current dialog opened; it gets focus back when the dialog
    /// closes.
    dialog_return: Option<FocusHandle>,
    _subs: Vec<Subscription>,
}

impl Shell {
    pub fn new(model: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let profiles = cx.new(|cx| ProfilesView::new(model.clone(), window, cx));
        let video = cx.new(|_| BackgroundVideo::new());
        let subs = vec![
            cx.observe(&model, |_, _, cx| cx.notify()),
            // Each new video frame redraws the window.
            cx.observe(&video, |_, _, cx| cx.notify()),
            // Pause the video while the window is hidden or minimized.
            // Applied here, not in render: a hidden window is not drawn, so render would not run.
            cx.observe_window_visibility(window, |this, v, _, cx| {
                this.window_visible = v.is_visible();
                this.video.update(cx, |video, _| video.set_paused(!v.is_visible()));
                cx.notify();
            }),
            // Windows and macOS post no reduced-motion change notice GPUI can follow, so re-read
            // the setting whenever the window comes forward (one system call).
            cx.observe_window_activation(window, |_, window, cx| {
                if window.is_window_active() {
                    gpui_base::apply_system_reduce_motion(cx);
                }
            }),
            // Follow the OS light/dark switch live when the theme is "system".
            cx.observe_window_appearance(window, |this, window, cx| {
                let a = window.appearance();
                this.model.update(cx, |m, cx| m.set_os_appearance(a, cx));
            }),
        ];
        Shell {
            model,
            profiles,
            dialog: None,
            lock: None,
            settings: None,
            terminal: None,
            last_page: Page::Profiles,
            wizard: None,
            tour_focus: cx.focus_handle(),
            video,
            window_visible: window.visibility().is_visible(),
            video_file: None,
            dialog_return: None,
            _subs: subs,
        }
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (lock, dialog, seq, wizard_open, wizard_seq) = {
            let m = self.model.read(cx);
            (m.lock, m.dialog.clone(), m.dialog_seq, m.wizard_open, m.wizard_seq)
        };
        if wizard_open && lock == LockState::Unlocked {
            if self.wizard.as_ref().map(|(s, _)| *s) != Some(wizard_seq) {
                let model = self.model.clone();
                self.wizard = Some((wizard_seq, cx.new(|cx| WizardView::new(model, window, cx))));
            }
        } else {
            self.wizard = None;
        }
        // The dialog view follows the model's dialog.
        match dialog {
            Some(kind) if self.dialog.as_ref().map(|(s, _)| *s) != Some(seq) => {
                if self.dialog.is_none() {
                    self.dialog_return = window.focused(cx);
                }
                let model = self.model.clone();
                self.dialog = Some((seq, cx.new(|cx| DialogView::new(model, kind, window, cx))));
            }
            None if self.dialog.take().is_some() => {
                if let Some(h) = self.dialog_return.take() {
                    window.focus(&h, cx);
                }
            }
            _ => {}
        }
        match lock {
            LockState::NeedsCreate | LockState::NeedsUnlock => {
                if self.lock.is_none() {
                    let model = self.model.clone();
                    self.lock = Some(cx.new(|cx| LockView::new(model, window, cx)));
                }
            }
            _ => self.lock = None,
        }
        // Background video (1.x scopes): "auth" plays it behind the sign-in screen only, "app" also
        // behind the whole window (blurred, with translucent surfaces over it). Sharp on the
        // sign-in screen, as in 1.x, where it is the background itself.
        let on_lock = self.lock.is_some();
        let (video_path, scope, blur) = self.model.read(cx).background();
        let cache_dir = self.model.read(cx).bridge.core().cfg.paths.app_data.join(crate::video::CACHE_DIR);
        if video_path.is_none() && self.video_file.take().is_some() {
            // The video was removed: its smaller copy goes too.
            crate::video::forget_cache(&cache_dir);
        }
        let video_path = video_path.filter(|path| {
            if self.video_file.as_ref().map(|(p, _)| p != path).unwrap_or(true) {
                self.video_file = Some((path.clone(), path.exists()));
            }
            self.video_file.as_ref().is_some_and(|(_, exists)| *exists)
        });
        let wants_video = match scope.as_str() {
            "auth" => on_lock,
            "app" => on_lock || lock == LockState::Unlocked,
            _ => false,
        };
        let viewport = window.viewport_size();
        let request = video_path.filter(|_| wants_video).map(|path| VideoRequest {
            path,
            cache_dir,
            width: f32::from(viewport.width),
            height: f32::from(viewport.height),
            blur: if on_lock { 0.0 } else { blur },
        });
        let visible = self.window_visible;
        let (frame, luminance, preparing) = self.video.update(cx, |v, cx| {
            v.sync(request, visible, window, cx);
            (v.frame(), v.luminance().unwrap_or(0.0), v.preparing())
        });
        let frame = frame.filter(|_| wants_video);
        self.model.update(cx, |m, _| {
            m.video_preparing = preparing;
            m.glass = frame.is_some() && !on_lock;
            m.glass_lock = frame.is_some() && on_lock;
            m.glass_luminance = luminance;
        });

        // Only what the shell itself draws: this runs every frame, terminal output included, so no
        // snapshot of the profile lists here.
        let (solid, p, page, toast) = {
            let m = self.model.read(cx);
            (m.palette, m.surface_palette(), m.page, m.toast.clone())
        };
        let app_glass = frame.is_some() && !on_lock;
        // The video and its tint, under everything (and again under the wizard, which covers the
        // shell: 1.x lifted the video above the shell for the same reason).
        let backdrop = |frame: &std::sync::Arc<gpui::RenderImage>| {
            crate::video::layer(frame.clone()).when(app_glass, |d| d.child(div().absolute().top_0().left_0().size_full().bg(solid.glass_tint(luminance))))
        };
        if page == Page::Settings && self.last_page != Page::Settings {
            match &self.settings {
                Some(v) => v.update(cx, |v, cx| v.refresh(window, cx)),
                None => {
                    let model = self.model.clone();
                    self.settings = Some(cx.new(|cx| SettingsView::new(model, window, cx)));
                }
            }
        }
        if page == Page::Terminal && self.terminal.is_none() && lock == LockState::Unlocked {
            let model = self.model.clone();
            self.terminal = Some(cx.new(|cx| TerminalPage::new(model, window, cx)));
        }
        self.last_page = page;

        let collapsed = self.model.read(cx).sidebar_collapsed;
        // Expanded (1.x default): icons and labels. Collapsed: the icon rail, names in tooltips.
        let nav_item = |id: &'static str, label: &'static str, icon_name: &'static str, target: Page, cx: &mut Context<Self>| {
            let active = page == target;
            div()
                .id(id)
                .role(Role::Link)
                .aria_label(label)
                .focusable()
                .tab_stop(true)
                .focus_ring(&p)
                .relative()
                .h(px(40.))
                .flex()
                .items_center()
                .rounded(px(size::RADIUS))
                .cursor_pointer()
                .when(active, |d| d.bg(p.chip()).shadow(p.chip_shadow()))
                .when(!active, |d| d.hover(|d| d.bg(p.hover)))
                .when(collapsed, |d| d.w(px(40.)).justify_center().tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(label).build(window, cx)))
                .when(!collapsed, |d| d.w_full().px(px(11.)).gap(px(12.)))
                .on_press(cx.listener(move |this, _, _, cx| {
                    this.model.update(cx, |m, cx| {
                        m.page = target;
                        cx.notify();
                    })
                }))
                .when(active, |d| d.child(div().absolute().left(px(-8.)).top(px(10.)).w(px(3.)).h(px(20.)).rounded(px(2.)).bg(p.accent)))
                .child(icon(icon_name, 18., if active { p.text } else { p.text_muted }))
                .when(!collapsed, |d| {
                    d.child(
                        div()
                            .text_size(px(size::TEXT))
                            .when(active, |t| t.font_weight(FontWeight::MEDIUM).text_color(p.text))
                            .when(!active, |t| t.text_color(p.text_muted))
                            .child(label),
                    )
                })
        };

        let toggle_label = if collapsed { "Expand sidebar" } else { "Collapse sidebar" };
        let toggle = crate::widgets::icon_button("sidebar-toggle", if collapsed { "panel-left-open" } else { "panel-left-close" }, toggle_label, &p)
            .size(px(40.))
            .on_press(cx.listener(move |this, _, _, cx| this.model.update(cx, |m, cx| m.set_sidebar_collapsed(!collapsed, cx))));

        let rail = div()
            .id("main-nav")
            .role(Role::Navigation)
            .aria_label("Main")
            .w(px(if collapsed { size::RAIL } else { size::SIDEBAR }))
            .flex_shrink_0()
            .h_full()
            .bg(p.rail)
            .border_r_1()
            .border_color(p.border)
            .flex()
            .flex_col()
            .when(collapsed, |d| d.items_center())
            .when(!collapsed, |d| d.px(px(8.)))
            .py(px(8.))
            .gap(px(4.))
            .child(div().pb(px(4.)).child(toggle))
            .child(nav_item("nav-profiles", "Profiles", "users", Page::Profiles, cx))
            .child(nav_item("nav-terminal", "Terminal", "terminal", Page::Terminal, cx))
            .child(div().flex_1())
            .child(nav_item("nav-settings", "Settings", "sliders-horizontal", Page::Settings, cx));

        let content: gpui::AnyElement = if let Some(l) = &self.lock {
            l.clone().into_any_element()
        } else if lock == LockState::Loading {
            div().into_any_element()
        } else {
            match page {
                Page::Profiles => self.profiles.clone().into_any_element(),
                Page::Terminal => match &self.terminal {
                    Some(v) => v.clone().into_any_element(),
                    None => div().into_any_element(),
                },
                Page::Settings => match &self.settings {
                    Some(v) => v.clone().into_any_element(),
                    None => div().into_any_element(),
                },
            }
        };
        let locked = lock != LockState::Unlocked;
        let (changelog, tour_offered, tour, paused_alert, bridge) = {
            let m = self.model.read(cx);
            (m.changelog.clone(), m.pending_tour.is_some(), m.tour.clone(), m.paused_alert, m.bridge.clone())
        };

        let title_bar = TitleBar::new().bg(p.rail).border_b_1().border_color(p.border).child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(match self.model.read(cx).app_icon.clone() {
                    // The selected app icon, as in 1.x's title bar (follows Settings → Appearance live).
                    Some(path) => gpui::img(crate::app_icon::source(&path, 18., window.scale_factor())).size(px(18.)).flex_shrink_0().into_any_element(),
                    None => div()
                        .size(px(18.))
                        .rounded(px(5.))
                        .bg(p.primary)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon("key-round", 12., p.on_primary))
                        .into_any_element(),
                })
                .child(div().text_size(px(size::TEXT_SM)).font_weight(FontWeight::MEDIUM).text_color(p.text).child("AWS Profile Manager")),
        );
        // 1.x's title-bar update buttons: without them a downloaded update waits, unseen, until
        // someone opens Settings. `occlude` keeps a click on them from starting a window drag (the
        // bar is the caption area).
        let update = self.model.read(cx).update_status.clone();
        let update_button = match update.get("type").and_then(serde_json::Value::as_str) {
            Some("downloaded") => Some(
                crate::widgets::icon_button_with("title-update-ready", icon("download", 18., p.success), "Update ready — click to restart and install", &p)
                    .size(px(30.))
                    .occlude()
                    .on_press(cx.listener(|this, _, _, cx| this.model.update(cx, |m, cx| m.install_update(cx)))),
            ),
            Some("installing") => Some(
                crate::widgets::icon_button_with(
                    "title-update-installing",
                    crate::motion::spin(icon("loader-circle", 18., p.success), "title-update-spin"),
                    "Restarting to update…",
                    &p,
                )
                .size(px(30.))
                .occlude(),
            ),
            Some("error") => {
                let message = update.get("message").and_then(serde_json::Value::as_str).unwrap_or("Update download failed.").to_string();
                Some(
                    // Tooltip: the error itself; accessible name: what the button does (as 1.x).
                    crate::widgets::icon_button_with("title-update-error", icon("triangle-alert", 18., p.danger), message, &p)
                        .aria_label("Update download failed; click to retry")
                        .size(px(30.))
                        .occlude()
                        .on_press(cx.listener(|this, _, _, cx| this.model.update(cx, |m, cx| m.retry_update(cx)))),
                )
            }
            _ => None,
        };
        let title_bar = title_bar.when_some(update_button, |t, b| t.child(div().flex().items_center().pr(px(4.)).child(b)));

        let mut root = div()
            .id("app-root")
            .role(Role::Application)
            .aria_label("AWS Profile Manager")
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(solid.bg)
            .text_color(p.text)
            .font_family(FONT_SANS)
            .text_size(px(size::TEXT))
            .when_some(frame.as_ref(), |d, f| d.child(backdrop(f)))
            .child(title_bar)
            .child(if locked {
                div().flex_1().min_h(px(0.)).child(content)
            } else {
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .relative()
                    .flex()
                    .child(rail)
                    .child(div().id("main-content").role(Role::Main).aria_label("Main content").flex_1().min_w(px(0.)).h_full().child(
                        // A quick cross-fade when the page changes (no sliding).
                        crate::motion::fade_in(div().size_full().child(content), ("page", page as usize), crate::motion::POPOVER),
                    ))
                    // The wizard owns the whole window below the title bar, as in 1.x.
                    .when_some(self.wizard.as_ref().map(|(_, w)| w.clone()), |d, w| {
                        d.when_some(frame.as_ref().filter(|_| app_glass), |d, f| d.child(backdrop(f))).child(w)
                    })
            });
        if let Some((_, d)) = &self.dialog {
            root = root.child(d.clone());
        }
        if !locked {
            if let Some(t) = &tour {
                if !self.tour_focus.contains_focused(window, cx) {
                    window.focus(&self.tour_focus, cx);
                }
                root = root.child(crate::onboarding::tour_card(&self.model, t, &self.tour_focus, &solid));
            } else if let (Some(c), None) = (&changelog, &self.wizard) {
                root = root.child(crate::onboarding::whats_new(&self.model, bridge, c, tour_offered, &solid, window));
            }
            if paused_alert {
                root = root.child(crate::onboarding::paused_alert(&self.model, &solid));
            }
        }

        if let Some(t) = toast {
            let (seq, leaving) = (t.seq, t.leaving);
            let card = div()
                .id("toast")
                .absolute()
                .bottom(px(16.))
                .right(px(16.))
                .w(px(360.))
                .p(px(14.))
                .rounded(px(size::RADIUS_LG))
                .border_1()
                .border_color(if t.error { solid.danger } else { solid.border_strong })
                .bg(solid.panel)
                .role(Role::Alert)
                .aria_label(SharedString::from(format!("{}: {}", t.title, t.body)))
                .child(div().font_weight(FontWeight::MEDIUM).child(t.title))
                .child(div().mt(px(2.)).text_size(px(size::TEXT_SM)).text_color(p.text_muted).child(t.body));
            root = root.child(if leaving {
                crate::motion::toast_out(card, ("toast-out", seq as usize)).into_any_element()
            } else {
                crate::motion::toast_in(card, ("toast-in", seq as usize)).into_any_element()
            });
        }
        root
    }
}
