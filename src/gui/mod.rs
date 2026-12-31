pub mod model;
pub mod settings;
pub mod viewer;
pub mod worker;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, ColorImage, CornerRadius, FontData, FontDefinitions, FontFamily,
    FontId, Frame, Key, Layout, Margin, RichText, Role, ScrollArea, Stroke, TextEdit, TextStyle,
    TextureHandle, TextureOptions, Theme, Visuals, WidgetInfo,
};

use crate::auth::{Credentials, WindowsKeyringStore};
use crate::config::Config;
use crate::koharu::Koharu;
use crate::mangadex::{self, Chapter, MangaHit, SkipReason};
use crate::picker::SelectableChapter;
use crate::pipeline::{self, DryRunReport, TranslateOutcome};
use crate::progress::CancelFlag;
use crate::state::State;

use self::model::{
    ChapterRow, CloseDialogChoice, CloseRequestAction, CloseState, KoharuHealth, RowKey,
    StateFileStamp, StatusTone, TABLE_SPACING_X, apply_close_choice, apply_quick_selection,
    build_rows, build_scanned_rows, can_approve, can_select_row, can_translate, chapter_dirs,
    checkbox_access_label, classify_koharu_error, classify_koharu_timeout, compute_summary_counts,
    compute_table_column_widths, decide_close_request, find_config_path, format_log_line,
    koharu_ready, on_worker_finished, read_state_stamp, should_apply_request, should_reload,
    skip_reason_vi, status_tone,
};
use self::settings::{apply_upload_toggle, clear_login_fields, has_saved_login};
use self::viewer::{
    DecodedImage, ImagePair, MAX_CACHED_PAIRS, PairCache, ViewerLoader, build_image_pairs,
    has_vi_images,
};
use self::worker::{WorkerCommand, WorkerEvent, WorkerHandle};

// 4-step type scale per design rules (no monospace).
const SIZE_TITLE: f32 = 20.0;
const SIZE_HEADING: f32 = 15.0;
const SIZE_BODY: f32 = 13.0;
const SIZE_MICRO: f32 = 11.5;

const FONT_FAMILY_BOLD: &str = "bold";
const SEGOE_REGULAR_PATH: &str = r"C:\Windows\Fonts\segoeui.ttf";
const SEGOE_BOLD_PATH: &str = r"C:\Windows\Fonts\segoeuib.ttf";

const HEALTH_INTERVAL: Duration = Duration::from_secs(5);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);
const STATE_POLL_INTERVAL: Duration = Duration::from_millis(500);
const MAX_LOG_LINES: usize = 300;

// 2-hue palette (neutral warm plum + sakura rose) with 3 surface shades.
// Strictly preserves WCAG AA contrast on both Light and Dark themes.
struct Palette {
    bg: Color32,
    surface: Color32,
    raised: Color32,
    ink: Color32,
    muted: Color32,
    accent: Color32,
    accent_hover: Color32,
    accent_soft: Color32,
    on_accent: Color32,
    bar_bg: Color32,
    bar_ink: Color32,
    backdrop: Color32,
}

fn palette_for(theme: Theme) -> Palette {
    match theme {
        Theme::Light => Palette {
            bg: Color32::from_rgb(0xFA, 0xF8, 0xF9),
            surface: Color32::from_rgb(0xF2, 0xEE, 0xF1),
            raised: Color32::from_rgb(0xE7, 0xE1, 0xE6),
            ink: Color32::from_rgb(0x1E, 0x18, 0x21),
            muted: Color32::from_rgb(0x63, 0x59, 0x68),
            accent: Color32::from_rgb(0xC2, 0x3B, 0x6B),
            accent_hover: Color32::from_rgb(0xA4, 0x2F, 0x59),
            accent_soft: Color32::from_rgb(0xF5, 0xE1, 0xE8),
            on_accent: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            bar_bg: Color32::from_rgb(0xF2, 0xEE, 0xF1),
            bar_ink: Color32::from_rgb(0x1E, 0x18, 0x21),
            backdrop: Color32::from_rgba_unmultiplied(0x1E, 0x18, 0x21, 96),
        },
        Theme::Dark => Palette {
            bg: Color32::from_rgb(0x15, 0x12, 0x18),
            surface: Color32::from_rgb(0x1E, 0x1A, 0x22),
            raised: Color32::from_rgb(0x2A, 0x24, 0x30),
            ink: Color32::from_rgb(0xF3, 0xEF, 0xF5),
            muted: Color32::from_rgb(0xB2, 0xA8, 0xBA),
            accent: Color32::from_rgb(0xE5, 0x6B, 0x94),
            accent_hover: Color32::from_rgb(0xF0, 0x85, 0xAA),
            accent_soft: Color32::from_rgb(0x35, 0x20, 0x2D),
            on_accent: Color32::from_rgb(0x15, 0x12, 0x18),
            bar_bg: Color32::from_rgb(0x1E, 0x1A, 0x22),
            bar_ink: Color32::from_rgb(0xF3, 0xEF, 0xF5),
            backdrop: Color32::from_rgba_unmultiplied(0x0B, 0x09, 0x0D, 150),
        },
    }
}

fn apply_style(ctx: &egui::Context) {
    let theme = ctx.theme();
    let p = palette_for(theme);
    let mut visuals = match theme {
        Theme::Light => Visuals::light(),
        Theme::Dark => Visuals::dark(),
    };
    visuals.panel_fill = p.bg;
    visuals.window_fill = p.surface;
    visuals.extreme_bg_color = p.bg;
    visuals.faint_bg_color = p.surface;
    visuals.override_text_color = Some(p.ink);
    visuals.widgets.noninteractive.bg_fill = p.surface;
    visuals.widgets.noninteractive.bg_stroke = Stroke::NONE;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.ink);
    visuals.widgets.inactive.bg_fill = p.raised;
    visuals.widgets.inactive.bg_stroke = Stroke::NONE;
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, p.ink);
    visuals.widgets.hovered.bg_fill = p.raised;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, p.accent);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, p.ink);
    visuals.widgets.active.bg_fill = p.accent_hover;
    visuals.widgets.active.bg_stroke = Stroke::NONE;
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, p.on_accent);
    visuals.selection.bg_fill = p.accent_soft;
    visuals.selection.stroke = Stroke::new(1.0, p.accent);
    visuals.window_stroke = Stroke::NONE;
    visuals.window_shadow = egui::Shadow {
        offset: [0, 12],
        blur: 28,
        spread: 0,
        color: p.backdrop,
    };
    visuals.popup_shadow = egui::Shadow {
        offset: [0, 6],
        blur: 16,
        spread: 0,
        color: p.backdrop,
    };
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(6);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);
    visuals.widgets.active.corner_radius = CornerRadius::same(6);
    ctx.set_visuals_of(theme, visuals);

    let bold = FontFamily::Name(FONT_FAMILY_BOLD.into());
    ctx.style_mut_of(theme, |style| {
        style
            .text_styles
            .insert(TextStyle::Heading, FontId::new(SIZE_TITLE, bold.clone()));
        style.text_styles.insert(
            TextStyle::Body,
            FontId::new(SIZE_BODY, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Button,
            FontId::new(SIZE_BODY, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Small,
            FontId::new(SIZE_MICRO, FontFamily::Proportional),
        );
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.scroll.bar_width = 6.0;
        style.spacing.scroll.floating = true;
        style.animation_time = 0.0;
    });
}

fn bold_text(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text)
        .font(FontId::new(size, FontFamily::Name(FONT_FAMILY_BOLD.into())))
        .color(color)
}

fn regular_text(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text)
        .font(FontId::new(size, FontFamily::Proportional))
        .color(color)
}

fn primary_button(
    ui: &mut egui::Ui,
    label: impl Into<String>,
    size: f32,
    enabled: bool,
    p: &Palette,
) -> egui::Response {
    let text = if enabled {
        bold_text(label, size, p.on_accent)
    } else {
        regular_text(label, size, p.muted)
    };
    let fill = if enabled { p.accent } else { p.raised };
    ui.scope(|ui| {
        if enabled {
            let v = ui.visuals_mut();
            v.widgets.hovered.bg_fill = p.accent_hover;
            v.widgets.hovered.bg_stroke = Stroke::NONE;
            v.widgets.active.bg_fill = p.accent_hover;
        }
        ui.add_enabled(
            enabled,
            egui::Button::new(text)
                .fill(fill)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(6)),
        )
    })
    .inner
}

fn secondary_button(
    ui: &mut egui::Ui,
    label: impl Into<String>,
    size: f32,
    enabled: bool,
    p: &Palette,
) -> egui::Response {
    let color = if enabled { p.ink } else { p.muted };
    ui.scope(|ui| {
        let v = ui.visuals_mut();
        v.widgets.inactive.bg_fill = p.raised;
        v.widgets.inactive.bg_stroke = Stroke::NONE;
        v.widgets.hovered.bg_fill = p.accent_soft;
        v.widgets.hovered.bg_stroke = Stroke::NONE;
        v.widgets.active.bg_fill = p.accent_soft;
        ui.add_enabled(
            enabled,
            egui::Button::new(regular_text(label, size, color))
                .fill(p.raised)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(6)),
        )
    })
    .inner
}

fn ghost_button(
    ui: &mut egui::Ui,
    label: impl Into<String>,
    size: f32,
    enabled: bool,
    accent: bool,
    p: &Palette,
) -> egui::Response {
    let color = if !enabled {
        p.muted
    } else if accent {
        p.accent
    } else {
        p.ink
    };
    ui.scope(|ui| {
        let v = ui.visuals_mut();
        v.widgets.inactive.bg_fill = Color32::TRANSPARENT;
        v.widgets.inactive.bg_stroke = Stroke::NONE;
        v.widgets.hovered.bg_fill = p.raised;
        v.widgets.hovered.bg_stroke = Stroke::NONE;
        v.widgets.active.bg_fill = p.accent_soft;
        ui.add_enabled(
            enabled,
            egui::Button::new(regular_text(label, size, color))
                .fill(Color32::TRANSPARENT)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(6)),
        )
    })
    .inner
}

fn draw_status_dot(ui: &mut egui::Ui, color: Color32, diameter: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(diameter, diameter), egui::Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), diameter * 0.5, color);
}

fn draw_modal_backdrop(ctx: &egui::Context, p: &Palette) {
    let screen = ctx.content_rect();
    egui::Area::new(egui::Id::unique("modal_backdrop"))
        .order(egui::Order::Middle)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(screen.size(), egui::Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, p.backdrop);
        });
}

fn show_modal_card(
    ctx: &egui::Context,
    id_salt: &str,
    title: &str,
    width: f32,
    p: &Palette,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    let inner_w = (width - 44.0).max(240.0);
    draw_modal_backdrop(ctx, p);
    egui::Window::new(id_salt)
        .id(egui::Id::unique(id_salt))
        .title_bar(false)
        .anchor(Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .order(egui::Order::Foreground)
        .collapsible(false)
        .resizable(false)
        .frame(
            Frame::new()
                .fill(p.surface)
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::same(22))
                .shadow(egui::Shadow {
                    offset: [0, 14],
                    blur: 32,
                    spread: 0,
                    color: p.backdrop,
                }),
        )
        .show(ctx, |ui| {
            ui.set_min_width(inner_w);
            ui.set_max_width(inner_w);
            ui.label(bold_text(title, SIZE_HEADING, p.ink));
            ui.add_space(10.0);
            add_contents(ui);
        });
}

fn draw_stat_card(
    ui: &mut egui::Ui,
    width: f32,
    value: usize,
    label: &str,
    hint: &str,
    emphasize: bool,
    p: &Palette,
) {
    Frame::new()
        .fill(p.surface)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            let inner_w = (width - 28.0).max(60.0);
            ui.set_min_width(inner_w);
            ui.set_max_width(inner_w);
            let num_color = if emphasize && value > 0 {
                p.accent
            } else {
                p.ink
            };
            ui.label(bold_text(value.to_string(), SIZE_TITLE, num_color));
            ui.add_space(2.0);
            ui.label(bold_text(label, SIZE_MICRO, p.ink));
            ui.label(regular_text(hint, SIZE_MICRO, p.muted));
        });
}

fn draw_app_icon(ui: &mut egui::Ui, icon: Option<&TextureHandle>, size: f32) {
    if let Some(tex) = icon {
        ui.add(
            egui::Image::new((tex.id(), egui::vec2(size, size)))
                .corner_radius(CornerRadius::same(6)),
        );
    }
}

fn load_app_icon_texture(ctx: &egui::Context) -> Option<TextureHandle> {
    let icon = load_window_icon()?;
    let color_img =
        ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba);
    Some(ctx.load_texture("app_logo", color_img, TextureOptions::LINEAR))
}

fn styled_input(
    ui: &mut egui::Ui,
    text: &mut String,
    width: f32,
    hint: &str,
    enabled: bool,
    p: &Palette,
) -> egui::Response {
    ui.scope(|ui| {
        let v = ui.visuals_mut();
        v.extreme_bg_color = p.bg;
        v.widgets.inactive.bg_fill = p.bg;
        v.widgets.inactive.bg_stroke = Stroke::NONE;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.accent);
        ui.add_enabled(
            enabled,
            TextEdit::singleline(text)
                .desired_width(width)
                .hint_text(hint)
                .margin(egui::vec2(10.0, 7.0)),
        )
    })
    .inner
}

fn load_segoe_ui_fonts() -> Result<FontDefinitions, String> {
    let regular = std::fs::read(SEGOE_REGULAR_PATH)
        .map_err(|err| format!("Không đọc được font {SEGOE_REGULAR_PATH}: {err}"))?;
    let bold = std::fs::read(SEGOE_BOLD_PATH)
        .map_err(|err| format!("Không đọc được font {SEGOE_BOLD_PATH}: {err}"))?;

    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        "segoe_ui_regular".to_owned(),
        Arc::new(FontData::from_owned(regular)),
    );
    fonts.font_data.insert(
        "segoe_ui_bold".to_owned(),
        Arc::new(FontData::from_owned(bold)),
    );

    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, "segoe_ui_regular".to_owned());

    fonts.families.insert(
        FontFamily::Name(FONT_FAMILY_BOLD.into()),
        vec!["segoe_ui_bold".to_owned(), "segoe_ui_regular".to_owned()],
    );

    Ok(fonts)
}

struct HealthMonitor {
    rx: mpsc::Receiver<KoharuHealth>,
    trigger: mpsc::Sender<()>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HealthMonitor {
    fn start(url: String, busy: Arc<AtomicBool>, ctx: egui::Context) -> Self {
        let (tx, rx) = mpsc::channel();
        let (trig_tx, trig_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = std::thread::Builder::new()
            .name("koharu-health".to_owned())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    let _ = tx.send(KoharuHealth::Disconnected {
                        detail: "Không khởi tạo được bộ kiểm tra kết nối Koharu.".to_owned(),
                    });
                    ctx.request_repaint();
                    return;
                };

                rt.block_on(async move {
                    let mut client: Option<Koharu> = None;
                    loop {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }

                        let health = check_koharu_once(&url, &busy, &mut client).await;
                        if tx.send(health).is_err() {
                            break;
                        }
                        ctx.request_repaint();

                        let deadline = Instant::now() + HEALTH_INTERVAL;
                        while Instant::now() < deadline {
                            if stop_bg.load(Ordering::Acquire) {
                                return;
                            }
                            if trig_rx.try_recv().is_ok() {
                                while trig_rx.try_recv().is_ok() {}
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(150)).await;
                        }
                    }
                });
            })
            .ok();

        Self {
            rx,
            trigger: trig_tx,
            stop,
            handle,
        }
    }

    fn poll(&self) -> Option<KoharuHealth> {
        let mut latest = None;
        while let Ok(msg) = self.rx.try_recv() {
            latest = Some(msg);
        }
        latest
    }

    fn request_now(&self) {
        let _ = self.trigger.send(());
    }
}

impl Drop for HealthMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.trigger.send(());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

async fn check_koharu_once(
    url: &str,
    busy: &Arc<AtomicBool>,
    slot: &mut Option<Koharu>,
) -> KoharuHealth {
    if slot.is_none() {
        match tokio::time::timeout(HEALTH_TIMEOUT, Koharu::connect(url)).await {
            Ok(Ok(client)) => *slot = Some(client),
            Ok(Err(err)) => return classify_koharu_error(&err.to_string()),
            Err(_) => {
                return classify_koharu_timeout(
                    busy.load(Ordering::Acquire),
                    "Hết thời gian chờ kết nối Koharu.",
                );
            }
        }
    }

    let Some(client) = slot.as_ref() else {
        return KoharuHealth::Disconnected {
            detail: "Chưa kết nối được Koharu.".to_owned(),
        };
    };

    match tokio::time::timeout(HEALTH_TIMEOUT, client.get_project()).await {
        Ok(Ok(project)) => KoharuHealth::Connected {
            project_id: project.id,
            page_count: project.pages.len(),
        },
        Ok(Err(err)) => {
            let health = classify_koharu_error(&err.to_string());
            if matches!(health, KoharuHealth::Disconnected { .. }) {
                *slot = None;
            }
            health
        }
        Err(_) => {
            *slot = None;
            classify_koharu_timeout(
                busy.load(Ordering::Acquire),
                "Hết thời gian chờ phản hồi từ Koharu.",
            )
        }
    }
}

fn styled_checkbox(
    ui: &mut egui::Ui,
    checked: &mut bool,
    enabled: bool,
    p: &Palette,
) -> egui::Response {
    ui.scope(|ui| {
        let visuals = ui.visuals_mut();
        if enabled {
            visuals.widgets.inactive.bg_fill = p.bg;
            visuals.widgets.inactive.bg_stroke = Stroke::new(1.5, p.ink);
            visuals.widgets.inactive.fg_stroke = Stroke::new(2.0, p.ink);
            visuals.widgets.hovered.bg_fill = p.bg;
            visuals.widgets.hovered.bg_stroke = Stroke::new(1.5, p.accent);
            visuals.widgets.hovered.fg_stroke = Stroke::new(2.0, p.accent);
            visuals.widgets.active.bg_fill = p.accent;
            visuals.widgets.active.bg_stroke = Stroke::new(1.5, p.accent);
            visuals.widgets.active.fg_stroke = Stroke::new(2.0, p.on_accent);
        } else {
            visuals.widgets.noninteractive.bg_fill = p.surface;
            visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.muted);
            visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.muted);
            visuals.widgets.inactive.bg_fill = p.surface;
            visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, p.muted);
            visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, p.muted);
        }
        ui.add_enabled(enabled, egui::Checkbox::new(checked, ""))
    })
    .inner
}

struct TexturePair {
    en: Option<Result<TextureHandle, String>>,
    vi: Option<Result<TextureHandle, String>>,
}

struct ViewerState {
    manga_id: String,
    manga_title: String,
    chapter_id: String,
    chapter_label: String,
    en_dir: PathBuf,
    vi_dir: PathBuf,
    pairs: Vec<ImagePair>,
    current_index: usize,
    zoomed: bool,
    zoom_scale: f32,
    generation: u64,
    cache: PairCache<TexturePair>,
    loader: ViewerLoader,
    pair_error: Option<String>,
}

impl ViewerState {
    fn open(
        manga_id: String,
        manga_title: String,
        chapter_id: String,
        chapter_label: String,
        en_dir: PathBuf,
        vi_dir: PathBuf,
        ctx: egui::Context,
    ) -> Self {
        let (pairs, pair_error) = match build_image_pairs(&en_dir, &vi_dir) {
            Ok(p) => (p, None),
            Err(err) => (Vec::new(), Some(format!("{err:#}"))),
        };
        let loader = ViewerLoader::start(move || {
            ctx.request_repaint();
        });
        let mut viewer = Self {
            manga_id,
            manga_title,
            chapter_id,
            chapter_label,
            en_dir,
            vi_dir,
            pairs,
            current_index: 0,
            zoomed: false,
            zoom_scale: 1.5,
            generation: 1,
            cache: PairCache::new(MAX_CACHED_PAIRS),
            loader,
            pair_error,
        };
        viewer.ensure_current_requested();
        viewer
    }

    fn reload_pairs(&mut self) {
        self.generation += 1;
        self.cache.clear();
        match build_image_pairs(&self.en_dir, &self.vi_dir) {
            Ok(pairs) => {
                self.pairs = pairs;
                self.pair_error = None;
                if self.current_index >= self.pairs.len() {
                    self.current_index = self.pairs.len().saturating_sub(1);
                }
            }
            Err(err) => {
                self.pair_error = Some(format!("{err:#}"));
            }
        }
        self.ensure_current_requested();
    }

    fn set_index(&mut self, index: usize) {
        if self.pairs.is_empty() {
            return;
        }
        let clamped = index.min(self.pairs.len() - 1);
        if clamped != self.current_index {
            self.current_index = clamped;
            self.ensure_current_requested();
        }
    }

    fn ensure_current_requested(&mut self) {
        if let Some(pair) = self.pairs.get(self.current_index)
            && self.cache.get(self.current_index).is_none()
        {
            self.loader
                .request(self.generation, self.current_index, pair);
        }
    }

    fn poll_loaded(&mut self, ctx: &egui::Context) {
        for decoded in self.loader.poll() {
            if decoded.generation != self.generation {
                continue;
            }
            let stem = self
                .pairs
                .get(decoded.index)
                .map(|p| p.stem.as_str())
                .unwrap_or("page");
            let to_tex = |side: &str, res: Result<DecodedImage, String>| {
                res.map(|img| {
                    let color_img =
                        ColorImage::from_rgba_unmultiplied([img.width, img.height], &img.rgba);
                    ctx.load_texture(
                        format!("viewer-{}-{stem}-{side}-{}", self.generation, decoded.index),
                        color_img,
                        TextureOptions::LINEAR,
                    )
                })
            };
            self.cache.insert(
                decoded.index,
                TexturePair {
                    en: decoded.en.map(|r| to_tex("en", r)),
                    vi: decoded.vi.map(|r| to_tex("vi", r)),
                },
            );
        }
    }
}

fn set_access_label(resp: &egui::Response, enabled: bool, label: String) {
    resp.widget_info(move || WidgetInfo::labeled(Role::Button, enabled, label.clone()));
}

fn set_checkbox_access_label(resp: &egui::Response, enabled: bool, checked: bool, label: String) {
    resp.widget_info(move || WidgetInfo::selected(Role::CheckBox, enabled, checked, label.clone()));
}

fn clear_text_edit_undo(ctx: &egui::Context, id: egui::Id) {
    if let Some(mut state) = TextEdit::load_state(ctx, id) {
        state.clear_undoer();
        TextEdit::store_state(ctx, id, state);
    }
}

struct LoginModalState {
    username: String,
    password: String,
    client_id: String,
    client_secret: String,
    error: Option<String>,
    submitting: bool,
}

impl LoginModalState {
    fn new() -> Self {
        Self {
            username: String::new(),
            password: String::new(),
            client_id: String::new(),
            client_secret: String::new(),
            error: None,
            submitting: false,
        }
    }

    fn zeroize_all(&mut self, ctx: &egui::Context) {
        clear_login_fields(
            &mut self.username,
            &mut self.password,
            &mut self.client_id,
            &mut self.client_secret,
        );
        clear_text_edit_undo(ctx, egui::Id::unique("login_password"));
        clear_text_edit_undo(ctx, egui::Id::unique("login_client_secret"));
    }
}

struct ScannedManga {
    manga_id: String,
    title: String,
    selectable: Vec<SelectableChapter>,
    skipped: Vec<(Chapter, SkipReason)>,
}

struct LoadedState {
    config_path: PathBuf,
    config: Config,
    state_path: PathBuf,
    state: State,
    rows: Vec<ChapterRow>,
    state_error: Option<String>,
    last_stamp: Option<StateFileStamp>,
    last_config_stamp: Option<StateFileStamp>,
    last_poll: Instant,
    health: KoharuHealth,
    mangadex_logged_in: bool,
    mangadex_username: Option<String>,
    checking_login: bool,
    unloading_models: bool,
    upload_enable_confirm: bool,
    login_modal: Option<LoginModalState>,
    dry_run_modal: Option<(String, DryRunReport)>,
    monitor: HealthMonitor,
    worker: Option<WorkerHandle>,
    worker_busy: Arc<AtomicBool>,
    next_req_id: u64,
    latest_search_req: u64,
    latest_scan_req: u64,
    searching: bool,
    scanning: bool,
    search_hits: Vec<MangaHit>,
    search_error: Option<String>,
    scanned: Option<ScannedManga>,
    selected_keys: BTreeSet<RowKey>,
    selected_manga_id: Option<String>,
    quick_select_error: Option<String>,
    active_cancel: Option<CancelFlag>,
    close_state: CloseState,
    logs: Vec<String>,
    show_logs: bool,
    selected_error: Option<(String, String, String)>,
    approve_confirm: Option<(String, String, String)>,
    viewer: Option<ViewerState>,
}

impl LoadedState {
    fn next_id(&mut self) -> u64 {
        self.next_req_id += 1;
        self.next_req_id
    }

    fn push_log(&mut self, line: String) {
        if line.starts_with("[Lỗi]") {
            self.show_logs = true;
        }
        self.logs.push(line);
        if self.logs.len() > MAX_LOG_LINES {
            let overflow = self.logs.len() - MAX_LOG_LINES;
            self.logs.drain(..overflow);
        }
    }

    fn rebuild_rows(&mut self) {
        if let Some(scanned) = &self.scanned {
            self.rows = build_scanned_rows(
                &scanned.manga_id,
                &scanned.title,
                &scanned.selectable,
                &self.state,
            );
        } else {
            self.rows = build_rows(&self.state);
        }
        // Drop any selected keys that are no longer selectable (e.g. just became Saved).
        self.selected_keys.retain(|key| {
            self.rows.iter().any(|r| {
                r.manga_id == key.manga_id
                    && r.chapter_id == key.chapter_id
                    && can_select_row(r.status)
            })
        });
        if self.selected_keys.is_empty() {
            self.selected_manga_id = None;
        }
    }

    fn start_search_or_scan(&mut self, query: &str) {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            self.search_error = Some("Vui lòng nhập tên truyện hoặc link MangaDex.".to_owned());
            return;
        }
        if self.worker.is_none() {
            self.search_error = Some("Không khởi tạo được luồng tìm kiếm.".to_owned());
            return;
        }
        self.search_error = None;
        let cmd = if let Ok(manga_id) = mangadex::parse_manga_id(trimmed) {
            let req_id = self.next_id();
            self.latest_scan_req = req_id;
            // Invalidate any in-flight title search.
            self.latest_search_req = req_id;
            self.searching = false;
            self.scanning = true;
            self.search_hits.clear();
            WorkerCommand::Scan {
                req_id,
                manga_id,
                title: None,
                config_path: self.config_path.clone(),
            }
        } else {
            let req_id = self.next_id();
            self.latest_search_req = req_id;
            self.searching = true;
            self.search_hits.clear();
            WorkerCommand::Search {
                req_id,
                query: trimmed.to_owned(),
                config_path: self.config_path.clone(),
            }
        };
        if let Some(worker) = &self.worker {
            let _ = worker.send(cmd);
        }
    }

    fn start_scan_hit(&mut self, hit: &MangaHit) {
        if self.worker.is_none() {
            self.search_error = Some("Không khởi tạo được luồng quét tập.".to_owned());
            return;
        }
        let req_id = self.next_id();
        self.latest_scan_req = req_id;
        self.scanning = true;
        self.search_error = None;
        if let Some(worker) = &self.worker {
            let _ = worker.send(WorkerCommand::Scan {
                req_id,
                manga_id: hit.id.clone(),
                title: Some(hit.title.clone()),
                config_path: self.config_path.clone(),
            });
        }
    }

    fn start_translate(&mut self, manga_id: String, chapters: Vec<String>) {
        if chapters.is_empty() {
            return;
        }
        if self.worker.is_none() {
            self.push_log("[Lỗi] Không khởi tạo được luồng dịch.".to_owned());
            return;
        }
        let req_id = self.next_id();
        let cancel = CancelFlag::new();
        self.active_cancel = Some(cancel.clone());
        self.close_state.stop_requested = false;
        self.show_logs = true;
        self.worker_busy.store(true, Ordering::Release);
        self.push_log(format!(
            "[Thông tin] Bắt đầu dịch {} tập: {}",
            chapters.len(),
            chapters.join(", ")
        ));
        if let Some(worker) = &self.worker {
            let _ = worker.send(WorkerCommand::Translate {
                req_id,
                config: self.config.clone(),
                config_path: self.config_path.clone(),
                manga_id,
                chapters,
                cancel,
            });
        }
    }

    fn start_approve(&mut self, manga_id: String, chapter: String) {
        if self.worker.is_none() {
            self.push_log("[Lỗi] Không khởi tạo được luồng duyệt.".to_owned());
            return;
        }
        let req_id = self.next_id();
        self.show_logs = true;
        self.worker_busy.store(true, Ordering::Release);
        self.push_log(format!("[Thông tin] Bắt đầu duyệt tập {chapter}..."));
        if let Some(worker) = &self.worker {
            let _ = worker.send(WorkerCommand::Approve {
                req_id,
                config: self.config.clone(),
                config_path: self.config_path.clone(),
                manga_id,
                chapter,
            });
        }
    }

    fn start_login(&mut self, creds: Credentials) {
        if self.worker.is_none() {
            self.push_log("[Lỗi] Không khởi tạo được luồng đăng nhập.".to_owned());
            return;
        }
        let req_id = self.next_id();
        if let Some(worker) = &self.worker {
            let _ = worker.send(WorkerCommand::Login { req_id, creds });
        }
    }

    fn start_check_login(&mut self) {
        if self.worker.is_none() {
            self.push_log("[Lỗi] Không khởi tạo được luồng kiểm tra đăng nhập.".to_owned());
            return;
        }
        let req_id = self.next_id();
        self.checking_login = true;
        if let Some(worker) = &self.worker {
            let _ = worker.send(WorkerCommand::CheckLogin { req_id });
        }
    }

    fn start_unload_models(&mut self) {
        if self.worker.is_none() {
            self.push_log("[Lỗi] Không khởi tạo được luồng unload model.".to_owned());
            return;
        }
        let req_id = self.next_id();
        self.unloading_models = true;
        self.show_logs = true;
        self.push_log("[Thông tin] Đang gửi yêu cầu unload toàn bộ model...".to_owned());
        if let Some(worker) = &self.worker {
            let _ = worker.send(WorkerCommand::Unload {
                req_id,
                koharu_url: self.config.koharu_url.clone(),
            });
        }
    }

    fn start_dry_run(&mut self, manga_id: String, chapter: String) {
        if self.worker.is_none() {
            self.push_log("[Lỗi] Không khởi tạo được luồng kiểm tra.".to_owned());
            return;
        }
        let req_id = self.next_id();
        if let Some(worker) = &self.worker {
            let _ = worker.send(WorkerCommand::DryRun {
                req_id,
                config: self.config.clone(),
                config_path: self.config_path.clone(),
                manga_id,
                chapter,
            });
        }
    }

    fn apply_upload_enabled(&mut self, enabled: bool) {
        let result = apply_upload_toggle(&self.config_path, self.config.upload.enabled, enabled);
        self.config.upload.enabled = result.enabled;
        if result.saved {
            self.last_config_stamp = Some(read_state_stamp(&self.config_path));
        }
        self.push_log(result.log_line);
    }

    fn is_translating(&self) -> bool {
        self.active_cancel.is_some() || self.worker_busy.load(Ordering::Acquire)
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
        let mut events = Vec::new();
        if let Some(worker) = &self.worker {
            while let Ok(evt) = worker.try_recv() {
                events.push(evt);
            }
        }
        for evt in events {
            match evt {
                WorkerEvent::SearchDone { req_id, hits, .. } => {
                    if !should_apply_request(self.latest_search_req, req_id) {
                        continue;
                    }
                    self.searching = false;
                    self.search_error = None;
                    if hits.is_empty() {
                        self.search_error = Some("Không tìm thấy truyện nào.".to_owned());
                    }
                    self.search_hits = hits;
                }
                WorkerEvent::SearchError {
                    req_id, message, ..
                } => {
                    if !should_apply_request(self.latest_search_req, req_id) {
                        continue;
                    }
                    self.searching = false;
                    self.search_error = Some(message);
                }
                WorkerEvent::ScanDone {
                    req_id,
                    manga_id,
                    title,
                    selectable,
                    skipped,
                } => {
                    if !should_apply_request(self.latest_scan_req, req_id) {
                        continue;
                    }
                    self.scanning = false;
                    self.search_error = None;
                    self.selected_keys.clear();
                    self.selected_manga_id = None;
                    self.quick_select_error = None;
                    self.scanned = Some(ScannedManga {
                        manga_id,
                        title,
                        selectable,
                        skipped,
                    });
                    self.rebuild_rows();
                }
                WorkerEvent::ScanError {
                    req_id, message, ..
                } => {
                    if !should_apply_request(self.latest_scan_req, req_id) {
                        continue;
                    }
                    self.scanning = false;
                    self.search_error = Some(message);
                }
                WorkerEvent::Progress(p) => {
                    self.push_log(format_log_line(&p));
                }
                WorkerEvent::TranslateDone { outcome, .. } => {
                    self.active_cancel = None;
                    match outcome {
                        TranslateOutcome::Completed => {
                            self.push_log("[Thông tin] Đã hoàn tất lượt dịch.".to_owned());
                        }
                        TranslateOutcome::Cancelled => {
                            self.push_log("[Thông tin] Đã dừng sau bước hiện tại.".to_owned());
                        }
                    }
                    self.reload_state(true);
                    self.monitor.request_now();
                    let (next_close, should_close) = on_worker_finished(self.close_state);
                    self.close_state = next_close;
                    if should_close {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
                WorkerEvent::TranslateError { message, .. } => {
                    self.active_cancel = None;
                    self.push_log(format!("[Lỗi] {message}"));
                    self.reload_state(true);
                    self.monitor.request_now();
                    let (next_close, should_close) = on_worker_finished(self.close_state);
                    self.close_state = next_close;
                    if should_close {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
                WorkerEvent::ApproveDone {
                    manga_id,
                    chapter,
                    page_count,
                    ..
                } => {
                    self.push_log(format!(
                        "[Thông tin] Đã duyệt tập {chapter} ({page_count} ảnh)."
                    ));
                    self.reload_state(true);
                    self.monitor.request_now();
                    if let Some(viewer) = &mut self.viewer
                        && viewer.manga_id == manga_id
                        && mangadex::same_chapter_number(
                            Some(viewer.chapter_label.as_str()),
                            Some(chapter.as_str()),
                        )
                    {
                        viewer.reload_pairs();
                    }
                    let (next_close, should_close) = on_worker_finished(self.close_state);
                    self.close_state = next_close;
                    if should_close {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
                WorkerEvent::ApproveError { message, .. } => {
                    self.push_log(format!("[Lỗi] Duyệt thất bại: {message}"));
                    self.reload_state(true);
                    self.monitor.request_now();
                    let (next_close, should_close) = on_worker_finished(self.close_state);
                    self.close_state = next_close;
                    if should_close {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
                WorkerEvent::LoginDone { username, .. } => {
                    self.mangadex_logged_in = true;
                    self.mangadex_username = Some(username.clone());
                    self.checking_login = false;
                    if let Some(mut modal) = self.login_modal.take() {
                        modal.zeroize_all(ctx);
                    }
                    self.push_log(format!("[Thông tin] Đã đăng nhập MangaDex: {username}."));
                }
                WorkerEvent::LoginError { message, .. } => {
                    self.checking_login = false;
                    if let Some(modal) = &mut self.login_modal {
                        modal.submitting = false;
                        modal.error = Some(message.clone());
                    }
                    self.push_log(format!("[Lỗi] Đăng nhập thất bại: {message}"));
                }
                WorkerEvent::CheckLoginDone { .. } => {
                    self.checking_login = false;
                    self.mangadex_logged_in = true;
                    self.push_log("[Thông tin] Phiên đăng nhập MangaDex còn dùng được.".to_owned());
                }
                WorkerEvent::CheckLoginError { message, .. } => {
                    self.checking_login = false;
                    self.push_log(format!("[Cảnh báo] Kiểm tra đăng nhập thất bại: {message}"));
                }
                WorkerEvent::DryRunDone {
                    chapter, report, ..
                } => {
                    self.dry_run_modal = Some((format!("Tập {chapter}"), report));
                }
                WorkerEvent::DryRunError {
                    chapter, message, ..
                } => {
                    self.push_log(format!("[Lỗi] Kiểm tra tập {chapter} thất bại: {message}"));
                }
                WorkerEvent::UnloadDone { .. } => {
                    self.unloading_models = false;
                    self.push_log(
                        "[Thông tin] Đã yêu cầu Koharu unload toàn bộ model khi GPU rảnh."
                            .to_owned(),
                    );
                }
                WorkerEvent::UnloadError { message, .. } => {
                    self.unloading_models = false;
                    self.push_log(format!("[Lỗi] Unload model thất bại: {message}"));
                }
                WorkerEvent::Panicked { message } => {
                    self.searching = false;
                    self.scanning = false;
                    self.unloading_models = false;
                    self.active_cancel = None;
                    self.push_log(format!("[Lỗi] {message}"));
                    self.monitor.request_now();
                    let (next_close, should_close) = on_worker_finished(self.close_state);
                    self.close_state = next_close;
                    if should_close {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        }
    }

    fn reload_state(&mut self, force: bool) {
        let now = Instant::now();
        if !force && now.duration_since(self.last_poll) < STATE_POLL_INTERVAL {
            return;
        }
        self.last_poll = now;
        let current = read_state_stamp(&self.state_path);
        if force || should_reload(self.last_stamp, current) {
            self.last_stamp = Some(current);
            match State::load(&self.state_path) {
                Ok(state) => {
                    self.state = state;
                    self.state_error = None;
                    self.rebuild_rows();
                }
                Err(err) => {
                    self.state_error = Some(format!("{err:#}"));
                }
            }
        }
        let cfg_stamp = read_state_stamp(&self.config_path);
        if force || should_reload(self.last_config_stamp, cfg_stamp) {
            self.last_config_stamp = Some(cfg_stamp);
            if let Ok(new_cfg) = Config::load(&self.config_path) {
                self.config.upload = new_cfg.upload;
            }
        }
    }
}

enum AppMode {
    FontMissing { message: String },
    NeedConfig { error: String, folder_input: String },
    Ready(Box<LoadedState>),
}

struct KoharuGuiApp {
    mode: AppMode,
    search_draft: String,
    quick_select_draft: String,
    applied_theme: Option<Theme>,
    app_icon: Option<TextureHandle>,
}

impl KoharuGuiApp {
    fn new(cc: &eframe::CreationContext<'_>, initial_config: Option<PathBuf>) -> Self {
        let fonts_result = load_segoe_ui_fonts();
        match fonts_result {
            Ok(fonts) => {
                cc.egui_ctx.set_fonts(fonts);
            }
            Err(message) => {
                return Self {
                    mode: AppMode::FontMissing { message },
                    search_draft: String::new(),
                    quick_select_draft: String::new(),
                    applied_theme: None,
                    app_icon: None,
                };
            }
        }

        let app_icon = load_app_icon_texture(&cc.egui_ctx);

        let mode = match initial_config {
            Some(cfg_path) => match Self::load_workspace(&cfg_path, cc.egui_ctx.clone()) {
                Ok(loaded) => AppMode::Ready(Box::new(loaded)),
                Err(err) => AppMode::NeedConfig {
                    error: format!("Không đọc được {}: {err:#}", cfg_path.display()),
                    folder_input: cfg_path
                        .parent()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                },
            },
            None => {
                let exe_dir = std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(Path::to_path_buf))
                    .unwrap_or_else(|| PathBuf::from("."));
                AppMode::NeedConfig {
                    error: format!(
                        "Không tìm thấy config.toml khi tìm từ {} lên các thư mục cha.",
                        exe_dir.display()
                    ),
                    folder_input: exe_dir.display().to_string(),
                }
            }
        };

        Self {
            mode,
            search_draft: String::new(),
            quick_select_draft: String::new(),
            applied_theme: None,
            app_icon,
        }
    }

    fn load_workspace(config_path: &Path, ctx: egui::Context) -> anyhow::Result<LoadedState> {
        let config = Config::load(config_path)?;
        let (state_path, _) = pipeline::state_paths(config_path);
        let stamp = read_state_stamp(&state_path);
        let cfg_stamp = read_state_stamp(config_path);
        let mangadex_logged_in = has_saved_login(&WindowsKeyringStore);
        let (state, state_error) = match State::load(&state_path) {
            Ok(state) => (state, None),
            Err(err) => (State::default(), Some(format!("{err:#}"))),
        };
        let rows = build_rows(&state);
        let worker_busy = Arc::new(AtomicBool::new(false));
        let monitor = HealthMonitor::start(
            config.koharu_url.clone(),
            Arc::clone(&worker_busy),
            ctx.clone(),
        );
        let worker_ctx = ctx.clone();
        let (worker, initial_log) =
            match WorkerHandle::spawn_default(Arc::clone(&worker_busy), move || {
                worker_ctx.request_repaint();
            }) {
                Ok(w) => (Some(w), None),
                Err(err) => (
                    None,
                    Some(format!(
                        "[Lỗi] Không khởi tạo được MangaDex client: {err:#}"
                    )),
                ),
            };
        let mut logs = Vec::new();
        if let Some(msg) = initial_log {
            logs.push(msg);
        }

        Ok(LoadedState {
            config_path: config_path.to_path_buf(),
            config,
            state_path,
            state,
            rows,
            state_error,
            last_stamp: Some(stamp),
            last_config_stamp: Some(cfg_stamp),
            last_poll: Instant::now(),
            health: KoharuHealth::Checking,
            mangadex_logged_in,
            mangadex_username: None,
            checking_login: false,
            unloading_models: false,
            upload_enable_confirm: false,
            login_modal: None,
            dry_run_modal: None,
            monitor,
            worker,
            worker_busy,
            next_req_id: 0,
            latest_search_req: 0,
            latest_scan_req: 0,
            searching: false,
            scanning: false,
            search_hits: Vec::new(),
            search_error: None,
            scanned: None,
            selected_keys: BTreeSet::new(),
            selected_manga_id: None,
            quick_select_error: None,
            active_cancel: None,
            close_state: CloseState::default(),
            show_logs: !logs.is_empty(),
            logs,
            selected_error: None,
            approve_confirm: None,
            viewer: None,
        })
    }

    fn draw_font_missing(ui: &mut egui::Ui, message: &str) {
        let ctx = ui.ctx().clone();
        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(24.0);
            ui.heading("Koharu Auto - Startup Error");
            ui.add_space(8.0);
            ui.label(message);
            ui.add_space(8.0);
            ui.label("Vui long cai font Segoe UI tren Windows roi mo lai app.");
            ui.add_space(16.0);
            if ui.button("Thoat").clicked() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        });
    }

    fn draw_need_config(&mut self, root_ui: &mut egui::Ui) {
        let ctx = root_ui.ctx().clone();
        let p = palette_for(ctx.theme());
        let icon = self.app_icon.clone();
        let mut try_open: Option<PathBuf> = None;

        egui::CentralPanel::default()
            .frame(Frame::new().fill(p.bg).inner_margin(Margin::same(24)))
            .show(root_ui, |ui| {
                let AppMode::NeedConfig {
                    error,
                    folder_input,
                } = &mut self.mode
                else {
                    return;
                };

                let card_w = (ui.available_width() - 32.0).clamp(320.0, 540.0);
                let avail_h = ui.available_height();
                ui.add_space(((avail_h - 320.0) * 0.4).max(16.0));

                ui.vertical_centered(|ui| {
                    Frame::new()
                        .fill(p.surface)
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::same(28))
                        .show(ui, |ui| {
                            ui.set_min_width(card_w - 56.0);
                            ui.set_max_width(card_w - 56.0);
                            ui.with_layout(Layout::top_down(Align::LEFT), |ui| {
                                ui.horizontal(|ui| {
                                    draw_app_icon(ui, icon.as_ref(), 42.0);
                                    ui.add_space(10.0);
                                    ui.vertical(|ui| {
                                        ui.label(bold_text("Koharu Auto", SIZE_TITLE, p.ink));
                                        ui.label(regular_text(
                                            "Tự động dịch và quản lý tập truyện cùng Koharu.",
                                            SIZE_MICRO,
                                            p.muted,
                                        ));
                                    });
                                });

                                ui.add_space(18.0);

                                Frame::new()
                                    .fill(p.bg)
                                    .corner_radius(CornerRadius::same(8))
                                    .inner_margin(Margin::same(14))
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            draw_status_dot(ui, p.accent, 8.0);
                                            ui.label(bold_text(
                                                "Chưa tìm thấy cấu hình dự án",
                                                SIZE_BODY,
                                                p.accent,
                                            ));
                                        });
                                        ui.add_space(4.0);
                                        ui.label(regular_text(error.as_str(), SIZE_BODY, p.ink));
                                    });

                                ui.add_space(18.0);
                                ui.label(bold_text("Thư mục dự án", SIZE_BODY, p.ink));
                                ui.add_space(4.0);
                                let input_w = ui.available_width();
                                let resp = styled_input(
                                    ui,
                                    folder_input,
                                    input_w,
                                    r"Ví dụ: D:\koharu-auto",
                                    true,
                                    &p,
                                );
                                let enter_open =
                                    resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                                ui.add_space(2.0);
                                ui.label(regular_text(
                                    "App không tự tạo thư viện mới khi chưa chọn đúng thư mục chứa config.toml.",
                                    SIZE_MICRO,
                                    p.muted,
                                ));

                                ui.add_space(16.0);
                                ui.horizontal(|ui| {
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let open_clicked =
                                            primary_button(ui, "Mở dự án", SIZE_BODY, true, &p)
                                                .clicked();
                                        if open_clicked || enter_open {
                                            let candidate = PathBuf::from(folder_input.trim());
                                            let cfg_path = if candidate.is_file() {
                                                candidate
                                            } else {
                                                candidate.join("config.toml")
                                            };
                                            if cfg_path.is_file() {
                                                try_open = Some(cfg_path);
                                            } else {
                                                *error = format!(
                                                    "Không tìm thấy file {}",
                                                    cfg_path.display()
                                                );
                                            }
                                        }
                                        if secondary_button(ui, "Thoát", SIZE_BODY, true, &p)
                                            .clicked()
                                        {
                                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                        }
                                    });
                                });
                            });
                        });
                });
            });

        if let Some(cfg_path) = try_open {
            match Self::load_workspace(&cfg_path, ctx.clone()) {
                Ok(loaded) => self.mode = AppMode::Ready(Box::new(loaded)),
                Err(err) => {
                    if let AppMode::NeedConfig { error, .. } = &mut self.mode {
                        *error = format!("Không đọc được {}: {err:#}", cfg_path.display());
                    }
                }
            }
        }
    }

    fn draw_ready(&mut self, root_ui: &mut egui::Ui) {
        let ctx = root_ui.ctx().clone();
        let p = palette_for(ctx.theme());
        let AppMode::Ready(loaded) = &mut self.mode else {
            return;
        };

        if let Some(new_health) = loaded.monitor.poll() {
            loaded.health = new_health;
        }
        loaded.poll_worker(&ctx);
        loaded.reload_state(false);
        ctx.request_repaint_after(STATE_POLL_INTERVAL);

        // Intercept window close while translating or approving.
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        if close_requested
            && decide_close_request(loaded.is_translating(), loaded.close_state.close_when_idle)
                == CloseRequestAction::AskConfirm
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            loaded.close_state.show_confirm = true;
        }

        let is_busy = loaded.is_translating();
        let selected_count = loaded.selected_keys.len();
        let translate_allowed = can_translate(selected_count, is_busy, &loaded.health);

        // Top header bar: calm tonal surface with app logo, connection dots & compact controls.
        let app_icon = self.app_icon.clone();
        egui::Panel::top("top_bar")
            .frame(
                Frame::new()
                    .fill(p.bar_bg)
                    .inner_margin(Margin::symmetric(20, 12)),
            )
            .show(root_ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    draw_app_icon(ui, app_icon.as_ref(), 28.0);
                    ui.add_space(4.0);
                    ui.label(bold_text("Koharu Auto", SIZE_HEADING, p.bar_ink));
                    ui.add_space(16.0);

                    let (health_dot, health_color) = match loaded.health {
                        KoharuHealth::Connected { .. } => (p.ink, p.bar_ink),
                        KoharuHealth::Checking | KoharuHealth::Busy => (p.muted, p.muted),
                        KoharuHealth::NoProject | KoharuHealth::Disconnected { .. } => {
                            (p.accent, p.accent)
                        }
                    };
                    let health_resp = ui
                        .horizontal(|ui| {
                            draw_status_dot(ui, health_dot, 7.0);
                            ui.label(regular_text(
                                loaded.health.status_text(),
                                SIZE_MICRO,
                                health_color,
                            ))
                        })
                        .inner;
                    if let KoharuHealth::Connected { project_id, .. } = &loaded.health {
                        health_resp.on_hover_text(format!("Mã project: {project_id}"));
                    }

                    ui.add_space(12.0);
                    let md_dot = if loaded.mangadex_logged_in {
                        p.ink
                    } else {
                        p.muted
                    };
                    let md_status = match (&loaded.mangadex_username, loaded.mangadex_logged_in) {
                        (Some(name), true) => format!("MangaDex: {name}"),
                        (None, true) => "MangaDex: đã đăng nhập".to_owned(),
                        (_, false) => "MangaDex: chưa đăng nhập".to_owned(),
                    };
                    ui.horizontal(|ui| {
                        draw_status_dot(ui, md_dot, 7.0);
                        ui.label(regular_text(
                            md_status,
                            SIZE_MICRO,
                            if loaded.mangadex_logged_in {
                                p.bar_ink
                            } else {
                                p.muted
                            },
                        ));
                    });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if primary_button(ui, "Làm mới", SIZE_MICRO, true, &p)
                            .on_hover_text("Đọc lại trạng thái và kiểm tra kết nối Koharu.")
                            .clicked()
                        {
                            loaded.reload_state(true);
                            loaded.monitor.request_now();
                        }

                        let check_label = if loaded.checking_login {
                            "Đang kiểm tra..."
                        } else {
                            "Kiểm tra"
                        };
                        if secondary_button(ui, check_label, SIZE_MICRO, !loaded.checking_login, &p)
                            .on_hover_text("Kiểm tra phiên đăng nhập MangaDex hiện tại.")
                            .clicked()
                        {
                            loaded.start_check_login();
                        }

                        if ghost_button(ui, "Đăng nhập", SIZE_MICRO, true, false, &p)
                            .on_hover_text("Đăng nhập hoặc cập nhật tài khoản MangaDex.")
                            .clicked()
                        {
                            loaded.login_modal = Some(LoginModalState::new());
                        }

                        let unload_enabled = !is_busy
                            && !loaded.unloading_models
                            && matches!(loaded.health, KoharuHealth::Connected { .. });
                        let unload_label = if loaded.unloading_models {
                            "Đang unload..."
                        } else {
                            "Unload model"
                        };
                        let unload_tip = if loaded.unloading_models {
                            "Đang gửi yêu cầu giải phóng VRAM."
                        } else if is_busy {
                            "Chờ lượt dịch hiện tại hoàn tất rồi mới unload."
                        } else if !matches!(loaded.health, KoharuHealth::Connected { .. }) {
                            "Cần mở Koharu và mở một project để unload toàn bộ model."
                        } else {
                            "Unload toàn bộ model pipeline đang nạp để giải phóng VRAM."
                        };
                        if secondary_button(ui, unload_label, SIZE_MICRO, unload_enabled, &p)
                            .on_hover_text(unload_tip)
                            .on_disabled_hover_text(unload_tip)
                            .clicked()
                        {
                            loaded.start_unload_models();
                        }
                    });
                });
            });

        // Bottom action dock with collapsible progress log drawer.
        egui::Panel::bottom("bottom_bar")
            .frame(
                Frame::new()
                    .fill(p.surface)
                    .inner_margin(Margin::symmetric(20, 12)),
            )
            .show(root_ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let tr_label = format!("Dịch {selected_count} tập đã chọn");
                    let tr_tooltip = if is_busy {
                        "Đang có lượt dịch chạy."
                    } else if !koharu_ready(&loaded.health) {
                        "Hãy mở Koharu trước khi dịch."
                    } else if selected_count == 0 {
                        "Hãy đánh dấu ít nhất một tập cần dịch."
                    } else {
                        "Tải và dịch các tập đã chọn qua Koharu."
                    };
                    let tr_resp = primary_button(ui, tr_label, SIZE_BODY, translate_allowed, &p)
                        .on_disabled_hover_text(tr_tooltip)
                        .on_hover_text(tr_tooltip);
                    if tr_resp.clicked()
                        && let Some(manga_id) = loaded.selected_manga_id.clone()
                    {
                        let chapters: Vec<String> = loaded
                            .rows
                            .iter()
                            .filter(|r| {
                                loaded.selected_keys.contains(&RowKey {
                                    manga_id: r.manga_id.clone(),
                                    chapter_id: r.chapter_id.clone(),
                                })
                            })
                            .map(|r| r.chapter_label.clone())
                            .collect();
                        loaded.start_translate(manga_id, chapters);
                    }

                    if is_busy {
                        let stop_label = if loaded.close_state.stop_requested {
                            "Đang dừng..."
                        } else {
                            "Dừng sau bước này"
                        };
                        if secondary_button(
                            ui,
                            stop_label,
                            SIZE_BODY,
                            !loaded.close_state.stop_requested,
                            &p,
                        )
                        .clicked()
                            && let Some(flag) = &loaded.active_cancel
                        {
                            flag.cancel();
                            loaded.close_state.stop_requested = true;
                        }
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let log_btn_label = if loaded.logs.is_empty() {
                            "Nhật ký".to_owned()
                        } else if loaded.show_logs {
                            format!("Ẩn nhật ký ({})", loaded.logs.len())
                        } else {
                            format!("Nhật ký ({})", loaded.logs.len())
                        };
                        if ghost_button(
                            ui,
                            log_btn_label,
                            SIZE_MICRO,
                            !loaded.logs.is_empty(),
                            false,
                            &p,
                        )
                        .clicked()
                        {
                            loaded.show_logs = !loaded.show_logs;
                        }

                        secondary_button(ui, "Đăng", SIZE_BODY, false, &p)
                            .on_disabled_hover_text(
                                "Chưa mở, chờ xác nhận quy định và nhóm đăng.",
                            );

                        let mut upload_on = loaded.config.upload.enabled;
                        let toggle_label = if upload_on {
                            "Đăng truyện: BẬT"
                        } else {
                            "Đăng truyện: TẮT"
                        };
                        let toggle_resp = if upload_on {
                            primary_button(ui, toggle_label, SIZE_MICRO, true, &p)
                        } else {
                            secondary_button(ui, toggle_label, SIZE_MICRO, true, &p)
                        };
                        if toggle_resp.clicked() {
                            upload_on = !upload_on;
                            if upload_on {
                                loaded.upload_enable_confirm = true;
                            } else {
                                loaded.apply_upload_enabled(false);
                            }
                        }
                    });
                });

                ui.add_space(4.0);
                let bottom_micro = if !loaded.show_logs
                    && let Some(last) = loaded.logs.last()
                {
                    format!("Gần nhất: {last}")
                } else {
                    "Đăng thật chưa mở (chờ xác nhận quy định và nhóm đăng). Nút Dừng dừng gọn sau bước đang làm.".to_owned()
                };
                ui.label(regular_text(bottom_micro, SIZE_MICRO, p.muted));

                if loaded.show_logs && !loaded.logs.is_empty() {
                    ui.add_space(8.0);
                    Frame::new()
                        .fill(p.bg)
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ScrollArea::vertical()
                                .id_salt("progress_log")
                                .max_height(116.0)
                                .stick_to_bottom(true)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    for line in &loaded.logs {
                                        let color = if line.starts_with("[Lỗi]") {
                                            p.accent
                                        } else if line.starts_with("[Cảnh báo]") {
                                            p.ink
                                        } else {
                                            p.muted
                                        };
                                        ui.label(regular_text(line, SIZE_MICRO, color));
                                    }
                                });
                        });
                }
            });

        // Main content area (either image viewer or chapter list).
        if loaded.viewer.is_some() {
            let mut close_viewer = false;
            let has_modal = loaded.approve_confirm.is_some()
                || loaded.selected_error.is_some()
                || loaded.upload_enable_confirm
                || loaded.login_modal.is_some()
                || loaded.dry_run_modal.is_some();
            let (viewer_manga_id, viewer_chapter_id, viewer_chapter_label) = {
                let v = loaded.viewer.as_ref().expect("viewer present");
                (
                    v.manga_id.clone(),
                    v.chapter_id.clone(),
                    v.chapter_label.clone(),
                )
            };
            let viewer_status = loaded
                .state
                .mangas
                .get(&viewer_manga_id)
                .and_then(|m| m.chapters.get(&viewer_chapter_id))
                .map(|e| e.status);
            let viewer_can_approve = can_approve(viewer_status, is_busy, &loaded.health);

            if !has_modal {
                if ctx.input(|i| i.key_pressed(Key::Escape)) {
                    close_viewer = true;
                }
                if let Some(viewer) = &mut loaded.viewer {
                    if ctx.input(|i| i.key_pressed(Key::ArrowLeft)) {
                        viewer.set_index(viewer.current_index.saturating_sub(1));
                    }
                    if ctx.input(|i| i.key_pressed(Key::ArrowRight)) {
                        viewer.set_index(viewer.current_index + 1);
                    }
                }
            }

            let mut request_approve = None;
            egui::CentralPanel::default()
                .frame(
                    Frame::new()
                        .fill(p.bg)
                        .inner_margin(Margin::symmetric(20, 14)),
                )
                .show(root_ui, |ui| {
                    let viewer = loaded.viewer.as_mut().expect("viewer present");
                    viewer.poll_loaded(&ctx);

                    // Viewer toolbar card.
                    Frame::new()
                        .fill(p.surface)
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                if secondary_button(ui, "Quay lại", SIZE_BODY, true, &p).clicked() {
                                    close_viewer = true;
                                }
                                ui.add_space(6.0);
                                ui.label(bold_text(
                                    format!(
                                        "{} · Tập {}",
                                        viewer.manga_title, viewer.chapter_label
                                    ),
                                    SIZE_HEADING,
                                    p.ink,
                                ));

                                let total = viewer.pairs.len();
                                let cur_disp = if total == 0 {
                                    0
                                } else {
                                    viewer.current_index + 1
                                };
                                ui.add_space(8.0);
                                ui.label(bold_text(
                                    format!("Trang {cur_disp} / {total}"),
                                    SIZE_BODY,
                                    p.muted,
                                ));

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if primary_button(
                                        ui,
                                        "Duyệt",
                                        SIZE_BODY,
                                        viewer_can_approve,
                                        &p,
                                    )
                                    .on_disabled_hover_text(
                                        "Chỉ duyệt được tập đã dịch chờ duyệt hoặc đã duyệt khi đã kết nối Koharu.",
                                    )
                                    .clicked()
                                    {
                                        request_approve = Some((
                                            viewer_manga_id.clone(),
                                            viewer_chapter_label.clone(),
                                            viewer.manga_title.clone(),
                                        ));
                                    }

                                    let zoom_btn = if viewer.zoomed {
                                        "Vừa khung"
                                    } else {
                                        "Phóng to"
                                    };
                                    if secondary_button(ui, zoom_btn, SIZE_BODY, true, &p).clicked()
                                    {
                                        viewer.zoomed = !viewer.zoomed;
                                    }

                                    if secondary_button(
                                        ui,
                                        "Trang sau",
                                        SIZE_BODY,
                                        total > 0 && viewer.current_index + 1 < total,
                                        &p,
                                    )
                                    .clicked()
                                    {
                                        viewer.set_index(viewer.current_index + 1);
                                    }

                                    if secondary_button(
                                        ui,
                                        "Trang trước",
                                        SIZE_BODY,
                                        viewer.current_index > 0,
                                        &p,
                                    )
                                    .clicked()
                                    {
                                        viewer.set_index(viewer.current_index.saturating_sub(1));
                                    }
                                });
                            });
                        });
                    ui.add_space(4.0);
                    ui.label(regular_text(
                        "Dùng phím mũi tên trái/phải để chuyển trang, Esc để quay lại danh sách.",
                        SIZE_MICRO,
                        p.muted,
                    ));
                    ui.add_space(10.0);

                    if let Some(err) = &viewer.pair_error {
                        Frame::new()
                            .fill(p.surface)
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::same(16))
                            .show(ui, |ui| {
                                ui.label(regular_text(format!("[Lỗi] {err}"), SIZE_BODY, p.accent));
                            });
                        return;
                    }
                    if viewer.pairs.is_empty() {
                        Frame::new()
                            .fill(p.surface)
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::same(24))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.vertical_centered(|ui| {
                                    ui.label(bold_text(
                                        "Chưa có ảnh để xem",
                                        SIZE_HEADING,
                                        p.ink,
                                    ));
                                    ui.add_space(4.0);
                                    ui.label(regular_text(
                                        "Không tìm thấy ảnh nào trong thư mục en/vi của tập này.",
                                        SIZE_BODY,
                                        p.muted,
                                    ));
                                });
                            });
                        return;
                    }

                    let pair_stem = viewer.pairs[viewer.current_index].stem.clone();
                    let has_en_file = viewer.pairs[viewer.current_index].en_path.is_some();
                    let has_vi_file = viewer.pairs[viewer.current_index].vi_path.is_some();
                    let avail = ui.available_size();
                    let half_w = ((avail.x - 14.0) / 2.0).max(160.0);
                    let view_h = (avail.y - 28.0).max(160.0);
                    let cached = viewer.cache.get(viewer.current_index);

                    let draw_side = |ui: &mut egui::Ui,
                                     heading: &str,
                                     missing_msg: &str,
                                     has_file: bool,
                                     tex: Option<&Result<TextureHandle, String>>| {
                        ui.vertical(|ui| {
                            ui.set_min_width(half_w);
                            ui.set_max_width(half_w);
                            ui.horizontal(|ui| {
                                ui.label(bold_text(heading, SIZE_MICRO, p.ink));
                                ui.label(regular_text(format!("· {pair_stem}"), SIZE_MICRO, p.muted));
                            });
                            ui.add_space(4.0);
                            Frame::new()
                                .fill(p.surface)
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(Margin::same(10))
                                .show(ui, |ui| {
                                    let mat_w = (half_w - 20.0).max(80.0);
                                    let mat_h = (view_h - 24.0).max(80.0);
                                    ui.set_min_size(egui::vec2(mat_w, mat_h));
                                    if !has_file {
                                        ui.centered_and_justified(|ui| {
                                            ui.label(regular_text(
                                                missing_msg,
                                                SIZE_BODY,
                                                p.accent,
                                            ));
                                        });
                                        return;
                                    }
                                    match tex {
                                        None => {
                                            ui.centered_and_justified(|ui| {
                                                ui.label(regular_text(
                                                    "Đang tải ảnh...",
                                                    SIZE_BODY,
                                                    p.muted,
                                                ));
                                            });
                                        }
                                        Some(Err(err)) => {
                                            ui.centered_and_justified(|ui| {
                                                ui.label(regular_text(
                                                    format!("[Lỗi] {err}"),
                                                    SIZE_MICRO,
                                                    p.accent,
                                                ));
                                            });
                                        }
                                        Some(Ok(handle)) => {
                                            let sz = handle.resolution_vec2();
                                            if viewer.zoomed {
                                                let scale = viewer.zoom_scale;
                                                ScrollArea::both()
                                                    .id_salt(format!("zoom-{heading}"))
                                                    .max_height(mat_h)
                                                    .show(ui, |ui| {
                                                        ui.image((handle.id(), sz * scale));
                                                    });
                                            } else {
                                                let fit = (mat_w / sz.x.max(1.0))
                                                    .min(mat_h / sz.y.max(1.0))
                                                    .min(1.0);
                                                let disp = sz * fit;
                                                ui.centered_and_justified(|ui| {
                                                    ui.image((handle.id(), disp));
                                                });
                                            }
                                        }
                                    }
                                });
                        });
                    };

                    ui.horizontal(|ui| {
                        draw_side(
                            ui,
                            "Bản gốc (en)",
                            "Thiếu ảnh bản en",
                            has_en_file,
                            cached.and_then(|c| c.en.as_ref()),
                        );
                        ui.add_space(14.0);
                        draw_side(
                            ui,
                            "Bản dịch (vi)",
                            "Thiếu ảnh bản vi",
                            has_vi_file,
                            cached.and_then(|c| c.vi.as_ref()),
                        );
                    });
                });

            if let Some((mid, ch, title)) = request_approve {
                loaded.approve_confirm = Some((mid, ch, title));
            }
            if close_viewer {
                loaded.viewer = None;
            }
        } else {
            // Main content area: search card, summary stats, quick select & sticky-header table.
            egui::CentralPanel::default()
                .frame(
                    Frame::new()
                        .fill(p.bg)
                        .inner_margin(Margin::symmetric(20, 14)),
                )
                .show(root_ui, |ui| {
                    // Search card.
                    Frame::new()
                        .fill(p.surface)
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(14, 12))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            let mut trigger_search = false;
                            ui.horizontal(|ui| {
                                let input_w = (ui.available_width() - 96.0).max(160.0);
                                let resp = styled_input(
                                    ui,
                                    &mut self.search_draft,
                                    input_w,
                                    "Gõ tên truyện hoặc dán link / mã MangaDex...",
                                    !is_busy,
                                    &p,
                                );
                                if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                                    trigger_search = true;
                                }
                                let find_label = if loaded.searching || loaded.scanning {
                                    "Đang tìm..."
                                } else {
                                    "Tìm"
                                };
                                if primary_button(ui, find_label, SIZE_BODY, !is_busy, &p).clicked()
                                {
                                    trigger_search = true;
                                }
                            });
                            if trigger_search && !is_busy {
                                loaded.start_search_or_scan(&self.search_draft);
                            }
                            ui.add_space(3.0);
                            ui.label(regular_text(
                                "Nhập tên truyện để tìm, hoặc dán thẳng link/mã truyện MangaDex rồi nhấn Enter.",
                                SIZE_MICRO,
                                p.muted,
                            ));

                            if let Some(err) = &loaded.search_error {
                                ui.add_space(4.0);
                                ui.label(regular_text(
                                    format!("[Lỗi] {err}"),
                                    SIZE_MICRO,
                                    p.accent,
                                ));
                            }

                            // Structured search results list.
                            if !loaded.search_hits.is_empty() {
                                ui.add_space(10.0);
                                ui.label(bold_text("Kết quả tìm kiếm", SIZE_MICRO, p.muted));
                                ui.add_space(4.0);
                                let mut pick_hit: Option<MangaHit> = None;
                                ScrollArea::vertical()
                                    .id_salt("search_hits")
                                    .max_height(152.0)
                                    .show(ui, |ui| {
                                        for hit in &loaded.search_hits {
                                            Frame::new()
                                                .fill(p.bg)
                                                .corner_radius(CornerRadius::same(6))
                                                .inner_margin(Margin::symmetric(12, 8))
                                                .show(ui, |ui| {
                                                    ui.set_min_width(ui.available_width());
                                                    ui.horizontal(|ui| {
                                                        ui.vertical(|ui| {
                                                            ui.set_max_width(
                                                                (ui.available_width() - 110.0)
                                                                    .max(120.0),
                                                            );
                                                            ui.label(bold_text(
                                                                &hit.title,
                                                                SIZE_BODY,
                                                                p.ink,
                                                            ));
                                                            let author = hit
                                                                .author
                                                                .as_deref()
                                                                .unwrap_or("Chưa rõ tác giả");
                                                            let year = hit
                                                                .year
                                                                .map(|y| y.to_string())
                                                                .unwrap_or_else(|| "?".to_owned());
                                                            let vi = if hit.has_vi {
                                                                "đã có tập vi"
                                                            } else {
                                                                "chưa có tập vi"
                                                            };
                                                            ui.label(regular_text(
                                                                format!(
                                                                    "{author} · {year} · {} · {vi}",
                                                                    hit.status
                                                                ),
                                                                SIZE_MICRO,
                                                                p.muted,
                                                            ));
                                                        });
                                                        ui.with_layout(
                                                            Layout::right_to_left(Align::Center),
                                                            |ui| {
                                                                if secondary_button(
                                                                    ui,
                                                                    "Chọn truyện",
                                                                    SIZE_MICRO,
                                                                    !is_busy,
                                                                    &p,
                                                                )
                                                                .clicked()
                                                                {
                                                                    pick_hit = Some(hit.clone());
                                                                }
                                                            },
                                                        );
                                                    });
                                                });
                                            ui.add_space(4.0);
                                        }
                                    });
                                if let Some(hit) = pick_hit {
                                    loaded.start_scan_hit(&hit);
                                }
                            }
                        });

                    ui.add_space(12.0);

                    // Summary metrics strip (only shown when we have rows).
                    if !loaded.rows.is_empty() {
                        let counts = compute_summary_counts(&loaded.rows);
                        let avail_w = ui.available_width();
                        let gap = 10.0;
                        let card_w = if avail_w >= 620.0 {
                            (avail_w - gap * 3.0) / 4.0
                        } else {
                            (avail_w - gap) / 2.0
                        };
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(gap, gap);
                            draw_stat_card(
                                ui,
                                card_w,
                                counts.total,
                                "Tổng số tập",
                                "Đang hiển thị",
                                false,
                                &p,
                            );
                            draw_stat_card(
                                ui,
                                card_w,
                                counts.need_translate,
                                "Cần dịch",
                                "Chưa lưu bản vi",
                                false,
                                &p,
                            );
                            draw_stat_card(
                                ui,
                                card_w,
                                counts.waiting_review,
                                "Chờ duyệt",
                                "Sẵn sàng kiểm tra",
                                true,
                                &p,
                            );
                            draw_stat_card(
                                ui,
                                card_w,
                                counts.errors,
                                "Đang lỗi",
                                "Cần xem lại",
                                true,
                                &p,
                            );
                        });
                        ui.add_space(12.0);
                    }

                    if let Some(err) = &loaded.state_error {
                        Frame::new()
                            .fill(p.surface)
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::same(14))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    draw_status_dot(ui, p.accent, 8.0);
                                    ui.label(bold_text(
                                        "Không đọc được dữ liệu trạng thái",
                                        SIZE_HEADING,
                                        p.accent,
                                    ));
                                });
                                ui.add_space(4.0);
                                ui.label(regular_text(err.as_str(), SIZE_BODY, p.ink));
                                ui.label(regular_text(
                                    "Cửa sổ vẫn mở bình thường. Kiểm tra lại file rồi bấm Làm mới.",
                                    SIZE_MICRO,
                                    p.muted,
                                ));
                            });
                        ui.add_space(10.0);
                    }

                    // Table heading & quick selection toolbar.
                    ui.horizontal_wrapped(|ui| {
                        let heading = match &loaded.scanned {
                            Some(s) => s.title.clone(),
                            None => "Danh sách tập".to_owned(),
                        };
                        ui.label(bold_text(heading, SIZE_HEADING, p.ink));
                        ui.label(regular_text(
                            format!("({} tập)", loaded.rows.len()),
                            SIZE_BODY,
                            p.muted,
                        ));
                        if loaded.scanned.is_some()
                            && ghost_button(ui, "Xem toàn bộ đã lưu", SIZE_MICRO, true, false, &p)
                                .clicked()
                        {
                            loaded.scanned = None;
                            loaded.selected_keys.clear();
                            loaded.selected_manga_id = None;
                            loaded.rebuild_rows();
                        }
                    });
                    ui.add_space(6.0);

                    let mut do_apply_quick = false;
                    ui.horizontal_wrapped(|ui| {
                        if secondary_button(
                            ui,
                            "Chọn tất cả tập thiếu",
                            SIZE_MICRO,
                            !is_busy && !loaded.rows.is_empty(),
                            &p,
                        )
                        .clicked()
                        {
                            let target_manga = loaded
                                .scanned
                                .as_ref()
                                .map(|s| s.manga_id.clone())
                                .or_else(|| loaded.rows.first().map(|r| r.manga_id.clone()));
                            if let Some(mid) = target_manga {
                                loaded.selected_keys.clear();
                                for r in &loaded.rows {
                                    if r.manga_id == mid && can_select_row(r.status) {
                                        loaded.selected_keys.insert(RowKey {
                                            manga_id: r.manga_id.clone(),
                                            chapter_id: r.chapter_id.clone(),
                                        });
                                    }
                                }
                                loaded.selected_manga_id = if loaded.selected_keys.is_empty() {
                                    None
                                } else {
                                    Some(mid)
                                };
                                loaded.quick_select_error = None;
                            }
                        }

                        if ghost_button(
                            ui,
                            "Bỏ chọn",
                            SIZE_MICRO,
                            !is_busy && !loaded.selected_keys.is_empty(),
                            false,
                            &p,
                        )
                        .clicked()
                        {
                            loaded.selected_keys.clear();
                            loaded.selected_manga_id = None;
                            loaded.quick_select_error = None;
                        }

                        ui.add_space(6.0);
                        let q_resp = ui
                            .scope(|ui| {
                                let v = ui.visuals_mut();
                                v.extreme_bg_color = p.surface;
                                v.widgets.inactive.bg_fill = p.surface;
                                v.widgets.inactive.bg_stroke = Stroke::NONE;
                                v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.accent);
                                ui.add_enabled(
                                    !is_busy && !loaded.rows.is_empty(),
                                    TextEdit::singleline(&mut self.quick_select_draft)
                                        .desired_width(172.0)
                                        .hint_text("Ví dụ: 24, 25-27")
                                        .margin(egui::vec2(10.0, 5.0)),
                                )
                            })
                            .inner;
                        if q_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                            do_apply_quick = true;
                        }
                        if secondary_button(
                            ui,
                            "Chọn nhanh",
                            SIZE_MICRO,
                            !is_busy && !loaded.rows.is_empty(),
                            &p,
                        )
                        .clicked()
                        {
                            do_apply_quick = true;
                        }
                    });
                    if do_apply_quick {
                        let target_manga = loaded
                            .scanned
                            .as_ref()
                            .map(|s| s.manga_id.clone())
                            .or_else(|| loaded.selected_manga_id.clone())
                            .or_else(|| loaded.rows.first().map(|r| r.manga_id.clone()));
                        if let Some(mid) = target_manga {
                            let scoped: Vec<ChapterRow> = loaded
                                .rows
                                .iter()
                                .filter(|r| r.manga_id == mid)
                                .cloned()
                                .collect();
                            match apply_quick_selection(&self.quick_select_draft, &scoped) {
                                Ok(keys) => {
                                    loaded.selected_keys = keys.into_iter().collect();
                                    loaded.selected_manga_id = if loaded.selected_keys.is_empty() {
                                        None
                                    } else {
                                        Some(mid)
                                    };
                                    loaded.quick_select_error = None;
                                }
                                Err(err) => {
                                    loaded.quick_select_error = Some(err.to_string());
                                }
                            }
                        }
                    }
                    if let Some(err) = &loaded.quick_select_error {
                        ui.label(regular_text(format!("[Lỗi] {err}"), SIZE_MICRO, p.accent));
                    }
                    ui.label(regular_text(
                        "Sắp xếp theo số tập. Chọn nhanh hỗ trợ 24, 25-27, oneshot, all. Bấm vào dòng lỗi để xem đầy đủ.",
                        SIZE_MICRO,
                        p.muted,
                    ));
                    ui.add_space(8.0);

                    if loaded.rows.is_empty() && loaded.state_error.is_none() {
                        Frame::new()
                            .fill(p.surface)
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::symmetric(24, 32))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.vertical_centered(|ui| {
                                    ui.label(bold_text(
                                        "Chưa có tập nào để hiển thị",
                                        SIZE_HEADING,
                                        p.ink,
                                    ));
                                    ui.add_space(6.0);
                                    ui.label(regular_text(
                                        "Hãy tìm truyện ở ô phía trên để xem các tập còn thiếu bản tiếng Việt.",
                                        SIZE_BODY,
                                        p.muted,
                                    ));
                                });
                            });
                    } else if !loaded.rows.is_empty() {
                        let spacing_x = TABLE_SPACING_X;
                        let mut retry_target: Option<(String, String)> = None;
                        let mut approve_target: Option<(String, String, String)> = None;
                        let mut dry_run_target: Option<(String, String)> = None;
                        let mut view_target: Option<(
                            String,
                            String,
                            String,
                            String,
                            PathBuf,
                            PathBuf,
                        )> = None;
                        let mut toggled: Option<(RowKey, bool)> = None;

                        Frame::new()
                            .fill(p.surface)
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::symmetric(8, 8))
                            .show(ui, |ui| {
                                let outer_w = ui.available_width();
                                let row_pad_x = 10.0;
                                let cols_w = (outer_w - row_pad_x * 2.0).max(320.0);
                                let cols = compute_table_column_widths(cols_w, spacing_x);

                                // Sticky header row.
                                Frame::new()
                                    .fill(p.raised)
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(Margin::symmetric(row_pad_x as i8, 8))
                                    .show(ui, |ui| {
                                        ui.set_min_width(cols_w);
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = spacing_x;
                                            let hdr = |ui: &mut egui::Ui,
                                                       w: f32,
                                                       text: &str,
                                                       right: bool| {
                                                let layout = if right {
                                                    Layout::right_to_left(Align::Center)
                                                } else {
                                                    Layout::left_to_right(Align::Center)
                                                };
                                                ui.allocate_ui_with_layout(
                                                    egui::vec2(w, 18.0),
                                                    layout,
                                                    |ui| {
                                                        ui.set_min_width(w);
                                                        ui.set_max_width(w);
                                                        ui.label(bold_text(
                                                            text,
                                                            SIZE_MICRO,
                                                            p.muted,
                                                        ));
                                                    },
                                                );
                                            };
                                            hdr(ui, cols.check, "Chọn", false);
                                            hdr(ui, cols.title, "Truyện", false);
                                            hdr(ui, cols.chapter, "Tập", false);
                                            hdr(ui, cols.pages, "Trang", true);
                                            hdr(ui, cols.status, "Trạng thái", false);
                                            hdr(ui, cols.error, "Lỗi", false);
                                            hdr(ui, cols.actions, "Thao tác", false);
                                        });
                                    });

                                ui.add_space(4.0);

                                // Scrollable rounded rows with hover & selection highlight.
                                ScrollArea::vertical()
                                    .id_salt("chapters_scroll")
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        for (idx, row) in loaded.rows.iter().enumerate() {
                                            let key = RowKey {
                                                manga_id: row.manga_id.clone(),
                                                chapter_id: row.chapter_id.clone(),
                                            };
                                            let selectable = can_select_row(row.status);
                                            let cb_enabled = selectable && !is_busy;
                                            let mut checked = loaded.selected_keys.contains(&key);
                                            let row_bg_base = if checked {
                                                p.accent_soft
                                            } else if idx % 2 == 0 {
                                                p.bg
                                            } else {
                                                p.surface
                                            };
                                            let bg_shape_idx =
                                                ui.painter().add(egui::Shape::Noop);

                                            let row_frame = Frame::new()
                                                .fill(Color32::TRANSPARENT)
                                                .corner_radius(CornerRadius::same(6))
                                                .inner_margin(Margin::symmetric(row_pad_x as i8, 7))
                                                .show(ui, |ui| {
                                                    ui.set_min_width(cols_w);
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x = spacing_x;

                                                        // Checkbox.
                                                        ui.allocate_ui_with_layout(
                                                            egui::vec2(cols.check, 26.0),
                                                            Layout::left_to_right(Align::Center),
                                                            |ui| {
                                                                ui.set_min_width(cols.check);
                                                                ui.set_max_width(cols.check);
                                                                let cb_resp = styled_checkbox(
                                                                    ui,
                                                                    &mut checked,
                                                                    cb_enabled,
                                                                    &p,
                                                                );
                                                                set_checkbox_access_label(
                                                                    &cb_resp,
                                                                    cb_enabled,
                                                                    checked,
                                                                    checkbox_access_label(
                                                                        &row.chapter_label,
                                                                    ),
                                                                );
                                                                if !selectable {
                                                                    cb_resp.on_disabled_hover_text(
                                                                        "Tập đã lưu nên không chọn dịch lại.",
                                                                    );
                                                                } else if cb_resp.changed() {
                                                                    toggled = Some((key, checked));
                                                                }
                                                            },
                                                        );

                                                        // Manga title.
                                                        ui.allocate_ui_with_layout(
                                                            egui::vec2(cols.title, 26.0),
                                                            Layout::left_to_right(Align::Center),
                                                            |ui| {
                                                                ui.set_min_width(cols.title);
                                                                ui.set_max_width(cols.title);
                                                                ui.add(
                                                                    egui::Label::new(regular_text(
                                                                        &row.manga_title,
                                                                        SIZE_BODY,
                                                                        p.ink,
                                                                    ))
                                                                    .wrap(),
                                                                );
                                                            },
                                                        );

                                                        // Chapter number (bold for quick scanning).
                                                        ui.allocate_ui_with_layout(
                                                            egui::vec2(cols.chapter, 26.0),
                                                            Layout::left_to_right(Align::Center),
                                                            |ui| {
                                                                ui.set_min_width(cols.chapter);
                                                                ui.set_max_width(cols.chapter);
                                                                ui.label(bold_text(
                                                                    &row.chapter_label,
                                                                    SIZE_BODY,
                                                                    p.ink,
                                                                ));
                                                            },
                                                        );

                                                        // Page count (right-aligned).
                                                        ui.allocate_ui_with_layout(
                                                            egui::vec2(cols.pages, 26.0),
                                                            Layout::right_to_left(Align::Center),
                                                            |ui| {
                                                                ui.set_min_width(cols.pages);
                                                                ui.set_max_width(cols.pages);
                                                                ui.label(regular_text(
                                                                    row.page_count.to_string(),
                                                                    SIZE_BODY,
                                                                    p.muted,
                                                                ));
                                                            },
                                                        );

                                                        // Status dot + label (no pill).
                                                        let tone = status_tone(
                                                            row.status,
                                                            row.failure_full.is_some(),
                                                        );
                                                        let dot_color = match tone {
                                                            StatusTone::Muted => p.muted,
                                                            StatusTone::Primary => p.ink,
                                                            StatusTone::Accent => p.accent,
                                                        };
                                                        let text_color = match tone {
                                                            StatusTone::Muted => p.muted,
                                                            StatusTone::Primary => p.ink,
                                                            StatusTone::Accent => p.accent,
                                                        };
                                                        ui.allocate_ui_with_layout(
                                                            egui::vec2(cols.status, 26.0),
                                                            Layout::left_to_right(Align::Center),
                                                            |ui| {
                                                                ui.set_min_width(cols.status);
                                                                ui.set_max_width(cols.status);
                                                                draw_status_dot(ui, dot_color, 6.0);
                                                                ui.add(
                                                                    egui::Label::new(regular_text(
                                                                        row.status_label,
                                                                        SIZE_MICRO,
                                                                        text_color,
                                                                    ))
                                                                    .wrap(),
                                                                );
                                                            },
                                                        );

                                                        // Error inline clickable text.
                                                        ui.allocate_ui_with_layout(
                                                            egui::vec2(cols.error, 26.0),
                                                            Layout::left_to_right(Align::Center),
                                                            |ui| {
                                                                ui.set_min_width(cols.error);
                                                                ui.set_max_width(cols.error);
                                                                if let (
                                                                    Some(step),
                                                                    Some(short),
                                                                    Some(full),
                                                                ) = (
                                                                    &row.failure_step,
                                                                    &row.failure_short,
                                                                    &row.failure_full,
                                                                ) {
                                                                    let label = format!(
                                                                        "{step}: {short}"
                                                                    );
                                                                    let err_btn = ui
                                                                        .add(
                                                                            egui::Button::new(
                                                                                regular_text(
                                                                                    label,
                                                                                    SIZE_MICRO,
                                                                                    p.accent,
                                                                                ),
                                                                            )
                                                                            .fill(
                                                                                Color32::TRANSPARENT,
                                                                            )
                                                                            .stroke(Stroke::NONE)
                                                                            .wrap(),
                                                                        )
                                                                        .on_hover_text(
                                                                            "Bấm để xem đủ nội dung lỗi.",
                                                                        );
                                                                    set_access_label(
                                                                        &err_btn,
                                                                        true,
                                                                        format!(
                                                                            "Xem lỗi tập {}",
                                                                            row.chapter_label
                                                                        ),
                                                                    );
                                                                    if err_btn.clicked() {
                                                                        loaded.selected_error =
                                                                            Some((
                                                                                format!(
                                                                                    "{} · Tập {}",
                                                                                    row.manga_title,
                                                                                    row.chapter_label
                                                                                ),
                                                                                step.clone(),
                                                                                full.clone(),
                                                                            ));
                                                                    }
                                                                }
                                                            },
                                                        );

                                                        // Actions.
                                                        let dirs = chapter_dirs(
                                                            &loaded.config.library_dir,
                                                            &loaded.state,
                                                            &row.manga_id,
                                                            &row.chapter_id,
                                                        );
                                                        let can_view = dirs
                                                            .as_ref()
                                                            .is_some_and(|(_, vi)| {
                                                                has_vi_images(vi)
                                                            });
                                                        let approve_enabled = can_approve(
                                                            row.status,
                                                            is_busy,
                                                            &loaded.health,
                                                        );

                                                        ui.allocate_ui_with_layout(
                                                            egui::vec2(cols.actions, 26.0),
                                                            Layout::left_to_right(Align::Center),
                                                            |ui| {
                                                                ui.set_min_width(cols.actions);
                                                                ui.set_max_width(cols.actions);
                                                                ui.horizontal_wrapped(|ui| {
                                                                    ui.spacing_mut().item_spacing.x =
                                                                        4.0;
                                                                    let view_resp =
                                                                        secondary_button(
                                                                            ui,
                                                                            "Xem",
                                                                            SIZE_MICRO,
                                                                            can_view,
                                                                            &p,
                                                                        )
                                                                        .on_disabled_hover_text(
                                                                            "Tập này chưa có ảnh bản dịch.",
                                                                        );
                                                                    set_access_label(
                                                                        &view_resp,
                                                                        can_view,
                                                                        format!(
                                                                            "Xem tập {}",
                                                                            row.chapter_label
                                                                        ),
                                                                    );
                                                                    if view_resp.clicked()
                                                                        && let Some((
                                                                            en_dir,
                                                                            vi_dir,
                                                                        )) = dirs
                                                                    {
                                                                        view_target = Some((
                                                                            row.manga_id.clone(),
                                                                            row.manga_title.clone(),
                                                                            row.chapter_id.clone(),
                                                                            row.chapter_label
                                                                                .clone(),
                                                                            en_dir,
                                                                            vi_dir,
                                                                        ));
                                                                    }

                                                                    let appr_resp = if approve_enabled
                                                                    {
                                                                        primary_button(
                                                                            ui,
                                                                            "Duyệt",
                                                                            SIZE_MICRO,
                                                                            true,
                                                                            &p,
                                                                        )
                                                                    } else {
                                                                        ghost_button(
                                                                            ui,
                                                                            "Duyệt",
                                                                            SIZE_MICRO,
                                                                            false,
                                                                            false,
                                                                            &p,
                                                                        )
                                                                    }
                                                                    .on_disabled_hover_text(
                                                                        "Chỉ duyệt được tập đã dịch chờ duyệt hoặc đã duyệt khi đã kết nối Koharu.",
                                                                    );
                                                                    set_access_label(
                                                                        &appr_resp,
                                                                        approve_enabled,
                                                                        format!(
                                                                            "Duyệt tập {}",
                                                                            row.chapter_label
                                                                        ),
                                                                    );
                                                                    if appr_resp.clicked() {
                                                                        approve_target = Some((
                                                                            row.manga_id.clone(),
                                                                            row.chapter_label
                                                                                .clone(),
                                                                            row.manga_title.clone(),
                                                                        ));
                                                                    }

                                                                    if can_view {
                                                                        let check_resp =
                                                                            ghost_button(
                                                                                ui,
                                                                                "Kiểm tra",
                                                                                SIZE_MICRO,
                                                                                true,
                                                                                false,
                                                                                &p,
                                                                            )
                                                                            .on_hover_text(
                                                                                "Kiểm tra trước khi đăng.",
                                                                            );
                                                                        set_access_label(
                                                                            &check_resp,
                                                                            true,
                                                                            format!(
                                                                                "Kiểm tra trước khi đăng tập {}",
                                                                                row.chapter_label
                                                                            ),
                                                                        );
                                                                        if check_resp.clicked() {
                                                                            dry_run_target = Some((
                                                                                row.manga_id
                                                                                    .clone(),
                                                                                row.chapter_label
                                                                                    .clone(),
                                                                            ));
                                                                        }
                                                                    }

                                                                    if row.failure_full.is_some() {
                                                                        let retry_enabled = !is_busy
                                                                            && koharu_ready(
                                                                                &loaded.health,
                                                                            );
                                                                        let retry_resp =
                                                                            ghost_button(
                                                                                ui,
                                                                                "Chạy lại",
                                                                                SIZE_MICRO,
                                                                                retry_enabled,
                                                                                true,
                                                                                &p,
                                                                            );
                                                                        set_access_label(
                                                                            &retry_resp,
                                                                            retry_enabled,
                                                                            format!(
                                                                                "Chạy lại tập {}",
                                                                                row.chapter_label
                                                                            ),
                                                                        );
                                                                        if retry_resp.clicked() {
                                                                            retry_target = Some((
                                                                                row.manga_id
                                                                                    .clone(),
                                                                                row.chapter_label
                                                                                    .clone(),
                                                                            ));
                                                                        }
                                                                    }
                                                                });
                                                            },
                                                        );
                                                    });
                                                });

                                            let row_rect = row_frame.response.rect;
                                            let row_hovered = !checked
                                                && ui.rect_contains_pointer(row_rect);
                                            let final_bg = if row_hovered {
                                                p.raised
                                            } else {
                                                row_bg_base
                                            };
                                            ui.painter().set(
                                                bg_shape_idx,
                                                egui::Shape::rect_filled(
                                                    row_rect,
                                                    CornerRadius::same(6),
                                                    final_bg,
                                                ),
                                            );
                                            ui.add_space(2.0);
                                        }

                                        if let Some(scanned) = &loaded.scanned
                                            && !scanned.skipped.is_empty()
                                        {
                                            ui.add_space(10.0);
                                            Frame::new()
                                                .fill(p.bg)
                                                .corner_radius(CornerRadius::same(6))
                                                .inner_margin(Margin::symmetric(12, 10))
                                                .show(ui, |ui| {
                                                    ui.set_min_width(ui.available_width());
                                                    ui.label(bold_text(
                                                        format!(
                                                            "Tập bị bỏ qua ({})",
                                                            scanned.skipped.len()
                                                        ),
                                                        SIZE_MICRO,
                                                        p.muted,
                                                    ));
                                                    ui.add_space(4.0);
                                                    for (ch, reason) in &scanned.skipped {
                                                        let num =
                                                            ch.chapter.as_deref().unwrap_or("oneshot");
                                                        ui.label(regular_text(
                                                            format!(
                                                                "Tập {num}: {}",
                                                                skip_reason_vi(*reason)
                                                            ),
                                                            SIZE_MICRO,
                                                            p.muted,
                                                        ));
                                                    }
                                                });
                                        }
                                    });
                            });

                        if let Some((key, checked)) = toggled {
                            if checked {
                                if loaded.selected_manga_id.as_deref() != Some(&key.manga_id) {
                                    loaded.selected_keys.clear();
                                    loaded.selected_manga_id = Some(key.manga_id.clone());
                                }
                                loaded.selected_keys.insert(key);
                            } else {
                                loaded.selected_keys.remove(&key);
                                if loaded.selected_keys.is_empty() {
                                    loaded.selected_manga_id = None;
                                }
                            }
                        }

                        if let Some((manga_id, ch_label)) = retry_target {
                            loaded.start_translate(manga_id, vec![ch_label]);
                        }
                        if let Some((manga_id, ch_label, title)) = approve_target {
                            loaded.approve_confirm = Some((manga_id, ch_label, title));
                        }
                        if let Some((manga_id, ch_label)) = dry_run_target {
                            loaded.start_dry_run(manga_id, ch_label);
                        }
                        if let Some((mid, title, cid, clabel, en_dir, vi_dir)) = view_target {
                            loaded.viewer = Some(ViewerState::open(
                                mid,
                                title,
                                cid,
                                clabel,
                                en_dir,
                                vi_dir,
                                ctx.clone(),
                            ));
                        }
                    }
                });
        }

        // Upload enable confirmation dialog.
        let mut confirm_enable = false;
        let mut cancel_enable = false;
        if loaded.upload_enable_confirm {
            show_modal_card(
                &ctx,
                "modal_upload_enable",
                "Xác nhận bật đăng truyện",
                440.0,
                &p,
                |ui| {
                    ui.label(regular_text(
                        "Bật công tắc chỉ bật quyền đăng, app chưa đăng gì cả. Bạn cần xem quy định MangaDex trước khi bật.",
                        SIZE_BODY,
                        p.ink,
                    ));
                    ui.add_space(4.0);
                    ui.label(regular_text(
                        "Bạn có thể tắt lại công tắc này bất cứ lúc nào.",
                        SIZE_MICRO,
                        p.muted,
                    ));
                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if primary_button(ui, "Xác nhận bật", SIZE_BODY, true, &p).clicked()
                            {
                                confirm_enable = true;
                            }
                            if secondary_button(ui, "Hủy", SIZE_BODY, true, &p).clicked() {
                                cancel_enable = true;
                            }
                        });
                    });
                },
            );
        }
        if confirm_enable {
            loaded.upload_enable_confirm = false;
            loaded.apply_upload_enabled(true);
        } else if cancel_enable {
            loaded.upload_enable_confirm = false;
        }

        // MangaDex login modal.
        let mut submit_creds: Option<Credentials> = None;
        let mut close_login = false;
        if let Some(modal) = &mut loaded.login_modal {
            show_modal_card(
                &ctx,
                "modal_login",
                "Đăng nhập MangaDex",
                420.0,
                &p,
                |ui| {
                    let field_w = ui.available_width();
                    ui.label(bold_text("Tên đăng nhập", SIZE_MICRO, p.ink));
                    ui.add_space(2.0);
                    styled_input(
                        ui,
                        &mut modal.username,
                        field_w,
                        "Tên tài khoản MangaDex",
                        !modal.submitting,
                        &p,
                    );
                    ui.add_space(8.0);

                    ui.label(bold_text("Mật khẩu", SIZE_MICRO, p.ink));
                    ui.add_space(2.0);
                    let pw_resp = ui
                        .scope(|ui| {
                            let v = ui.visuals_mut();
                            v.extreme_bg_color = p.bg;
                            v.widgets.inactive.bg_fill = p.bg;
                            v.widgets.inactive.bg_stroke = Stroke::NONE;
                            v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.accent);
                            ui.add_enabled(
                                !modal.submitting,
                                TextEdit::singleline(&mut modal.password)
                                    .id(egui::Id::unique("login_password"))
                                    .password(true)
                                    .desired_width(field_w)
                                    .margin(egui::vec2(10.0, 7.0)),
                            )
                        })
                        .inner;
                    if pw_resp.changed() {
                        clear_text_edit_undo(&ctx, egui::Id::unique("login_password"));
                    }
                    ui.add_space(8.0);

                    ui.label(bold_text("Client ID", SIZE_MICRO, p.ink));
                    ui.add_space(2.0);
                    styled_input(
                        ui,
                        &mut modal.client_id,
                        field_w,
                        "Personal Client ID",
                        !modal.submitting,
                        &p,
                    );
                    ui.add_space(8.0);

                    ui.label(bold_text("Client secret", SIZE_MICRO, p.ink));
                    ui.add_space(2.0);
                    let cs_resp = ui
                        .scope(|ui| {
                            let v = ui.visuals_mut();
                            v.extreme_bg_color = p.bg;
                            v.widgets.inactive.bg_fill = p.bg;
                            v.widgets.inactive.bg_stroke = Stroke::NONE;
                            v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.accent);
                            ui.add_enabled(
                                !modal.submitting,
                                TextEdit::singleline(&mut modal.client_secret)
                                    .id(egui::Id::unique("login_client_secret"))
                                    .password(true)
                                    .desired_width(field_w)
                                    .margin(egui::vec2(10.0, 7.0)),
                            )
                        })
                        .inner;
                    if cs_resp.changed() {
                        clear_text_edit_undo(&ctx, egui::Id::unique("login_client_secret"));
                    }
                    ui.add_space(4.0);
                    ui.label(regular_text(
                        "Mật khẩu chỉ dùng một lần để lấy phiên đăng nhập, không lưu vào file.",
                        SIZE_MICRO,
                        p.muted,
                    ));

                    if let Some(err) = &modal.error {
                        ui.add_space(6.0);
                        ui.label(regular_text(format!("[Lỗi] {err}"), SIZE_MICRO, p.accent));
                    }

                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let btn_label = if modal.submitting {
                                "Đang đăng nhập..."
                            } else {
                                "Đăng nhập"
                            };
                            if primary_button(ui, btn_label, SIZE_BODY, !modal.submitting, &p)
                                .clicked()
                            {
                                let u = modal.username.trim().to_owned();
                                let pw = modal.password.clone();
                                let cid = modal.client_id.trim().to_owned();
                                let csec = modal.client_secret.trim().to_owned();
                                modal.zeroize_all(&ctx);
                                if u.is_empty()
                                    || pw.is_empty()
                                    || cid.is_empty()
                                    || csec.is_empty()
                                {
                                    modal.error = Some(
                                        "Vui lòng điền đủ cả 4 thông tin đăng nhập.".to_owned(),
                                    );
                                } else {
                                    modal.submitting = true;
                                    modal.error = None;
                                    submit_creds = Some(Credentials {
                                        username: u,
                                        password: pw,
                                        client_id: cid,
                                        client_secret: csec,
                                    });
                                }
                            }
                            if secondary_button(ui, "Đóng", SIZE_BODY, true, &p).clicked() {
                                close_login = true;
                            }
                        });
                    });
                },
            );
        }
        if let Some(creds) = submit_creds {
            loaded.start_login(creds);
        }
        if close_login && let Some(mut modal) = loaded.login_modal.take() {
            modal.zeroize_all(&ctx);
        }

        // Dry-run report modal.
        let mut close_dry_run = false;
        if let Some((title, report)) = &loaded.dry_run_modal {
            show_modal_card(
                &ctx,
                "modal_dry_run",
                &format!("Kiểm tra trước khi đăng: {title}"),
                520.0,
                &p,
                |ui| {
                    let overall = if report.passed {
                        "Đạt tất cả điều kiện"
                    } else {
                        "Còn điều kiện Không đạt"
                    };
                    ui.horizontal(|ui| {
                        draw_status_dot(ui, if report.passed { p.ink } else { p.accent }, 8.0);
                        ui.label(bold_text(
                            overall,
                            SIZE_BODY,
                            if report.passed { p.ink } else { p.accent },
                        ));
                    });
                    ui.add_space(10.0);
                    Frame::new()
                        .fill(p.bg)
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            for check in &report.checks {
                                ui.horizontal_wrapped(|ui| {
                                    let (tag, color) = if check.passed {
                                        ("Đạt", p.ink)
                                    } else {
                                        ("Không đạt", p.accent)
                                    };
                                    draw_status_dot(ui, color, 6.0);
                                    ui.label(bold_text(tag, SIZE_MICRO, color));
                                    ui.label(regular_text(&check.label, SIZE_BODY, p.ink));
                                    ui.label(regular_text(
                                        format!("({})", check.detail),
                                        SIZE_MICRO,
                                        p.muted,
                                    ));
                                });
                                ui.add_space(2.0);
                            }
                        });
                    ui.add_space(4.0);
                    ui.label(regular_text(
                        "Bước kiểm tra này không thay đổi trạng thái hay gửi dữ liệu lên MangaDex.",
                        SIZE_MICRO,
                        p.muted,
                    ));
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if primary_button(ui, "Đóng", SIZE_BODY, true, &p).clicked() {
                                close_dry_run = true;
                            }
                        });
                    });
                },
            );
        }
        if close_dry_run {
            loaded.dry_run_modal = None;
        }

        // Approve confirmation dialog.
        let mut do_approve: Option<(String, String)> = None;
        let mut cancel_approve = false;
        if let Some((mid, ch_label, title)) = &loaded.approve_confirm {
            show_modal_card(
                &ctx,
                "modal_approve",
                "Xác nhận duyệt",
                460.0,
                &p,
                |ui| {
                    ui.label(bold_text(
                        format!("{title} · Tập {ch_label}"),
                        SIZE_BODY,
                        p.ink,
                    ));
                    ui.add_space(6.0);
                    ui.label(regular_text(
                    "Thao tác này sẽ ghi đè toàn bộ ảnh trong thư mục vi bằng bản đang có trong Koharu. Các chỉnh sửa tay trong thư mục vi sẽ mất, chỉ giữ nội dung đang có trong Koharu. Tiếp tục?",
                    SIZE_BODY,
                    p.ink,
                ));
                    ui.add_space(4.0);
                    ui.label(regular_text(
                        "Bản ảnh cũ chỉ được thay khi export mới hoàn tất và khớp đủ số trang.",
                        SIZE_MICRO,
                        p.muted,
                    ));
                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if primary_button(ui, "Xác nhận duyệt", SIZE_BODY, true, &p).clicked()
                            {
                                do_approve = Some((mid.clone(), ch_label.clone()));
                            }
                            if secondary_button(ui, "Hủy", SIZE_BODY, true, &p).clicked() {
                                cancel_approve = true;
                            }
                        });
                    });
                },
            );
        }
        if let Some((mid, ch_label)) = do_approve {
            loaded.approve_confirm = None;
            loaded.start_approve(mid, ch_label);
        } else if cancel_approve {
            loaded.approve_confirm = None;
        }

        // Full error detail modal window.
        let mut close_modal = false;
        if let Some((title, step, full)) = &loaded.selected_error {
            show_modal_card(
                &ctx,
                "modal_error_detail",
                &format!("Chi tiết lỗi: {title}"),
                540.0,
                &p,
                |ui| {
                    ui.horizontal(|ui| {
                        draw_status_dot(ui, p.accent, 7.0);
                        ui.label(bold_text(format!("Bước lỗi: {step}"), SIZE_BODY, p.accent));
                    });
                    ui.add_space(8.0);
                    let mut text = full.clone();
                    Frame::new()
                        .fill(p.bg)
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                                ui.add(
                                    TextEdit::multiline(&mut text)
                                        .desired_width(f32::INFINITY)
                                        .interactive(true),
                                );
                            });
                        });
                    ui.add_space(4.0);
                    ui.label(regular_text(
                        "Nội dung chỉ xem, bạn có thể bôi đen để sao chép.",
                        SIZE_MICRO,
                        p.muted,
                    ));
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if primary_button(ui, "Đóng", SIZE_BODY, true, &p).clicked() {
                                close_modal = true;
                            }
                        });
                    });
                },
            );
        }
        if close_modal {
            loaded.selected_error = None;
        }

        // Close confirmation dialog when translating or approving.
        if loaded.close_state.show_confirm {
            show_modal_card(
                &ctx,
                "modal_close_confirm",
                "Đang xử lý",
                440.0,
                &p,
                |ui| {
                    ui.label(regular_text(
                    "Đang có lượt dịch hoặc duyệt chạy. Bạn muốn dừng sau bước này rồi đóng, hay ở lại?",
                    SIZE_BODY,
                    p.ink,
                ));
                    ui.add_space(4.0);
                    ui.label(regular_text(
                    "Nếu chọn dừng, app sẽ lưu trạng thái gọn gàng sau khi xong bước hiện tại rồi tự đóng.",
                    SIZE_MICRO,
                    p.muted,
                ));
                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let mut choice = None;
                            if primary_button(ui, "Dừng sau bước này rồi đóng", SIZE_BODY, true, &p)
                                .clicked()
                            {
                                choice = Some(CloseDialogChoice::StopAndClose);
                            }
                            if secondary_button(ui, "Ở lại", SIZE_BODY, true, &p).clicked() {
                                choice = Some(CloseDialogChoice::Stay);
                            }
                            if let Some(c) = choice {
                                let res = apply_close_choice(loaded.close_state, c);
                                loaded.close_state = res.state;
                                if res.send_cancel
                                    && let Some(flag) = &loaded.active_cancel
                                {
                                    flag.cancel();
                                }
                            }
                        });
                    });
                },
            );
        }
    }
}

impl eframe::App for KoharuGuiApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let current_theme = ctx.theme();
        if self.applied_theme != Some(current_theme) {
            if !matches!(self.mode, AppMode::FontMissing { .. }) {
                apply_style(&ctx);
            }
            self.applied_theme = Some(current_theme);
        }

        match &self.mode {
            AppMode::FontMissing { message } => {
                let msg = message.clone();
                Self::draw_font_missing(ui, &msg);
            }
            AppMode::NeedConfig { .. } => self.draw_need_config(ui),
            AppMode::Ready(_) => self.draw_ready(ui),
        }
    }
}

fn load_window_icon_from_ico(ico_bytes: &[u8]) -> Option<egui::IconData> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if ico_bytes.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico_bytes[0], ico_bytes[1]]);
    let ico_type = u16::from_le_bytes([ico_bytes[2], ico_bytes[3]]);
    let count = u16::from_le_bytes([ico_bytes[4], ico_bytes[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 {
        return None;
    }

    let mut best: Option<(u32, &[u8])> = None;
    for i in 0..count {
        let entry_start = 6usize.checked_add(i.checked_mul(16)?)?;
        let entry_end = entry_start.checked_add(16)?;
        let entry = ico_bytes.get(entry_start..entry_end)?;
        let width = if entry[0] == 0 {
            256u32
        } else {
            u32::from(entry[0])
        };
        let height = if entry[1] == 0 {
            256u32
        } else {
            u32::from(entry[1])
        };
        let size = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let frame_end = offset.checked_add(size)?;
        let frame = ico_bytes.get(offset..frame_end)?;
        if !frame.starts_with(PNG_SIG) {
            continue;
        }
        let area = width.saturating_mul(height);
        if best.is_none_or(|(best_area, _)| area > best_area) {
            best = Some((area, frame));
        }
    }

    let (_, png_frame) = best?;
    let decoded = image::load_from_memory_with_format(png_frame, image::ImageFormat::Png).ok()?;
    let rgba = decoded.into_rgba8();
    let (width, height) = rgba.dimensions();
    Some(egui::IconData {
        rgba: rgba.into_raw(),
        width,
        height,
    })
}

fn load_window_icon() -> Option<egui::IconData> {
    load_window_icon_from_ico(include_bytes!("../../icon.ico"))
}

pub fn run_gui() -> anyhow::Result<()> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let initial_config = find_config_path(&exe_dir);

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Koharu Auto")
        .with_inner_size([1000.0, 720.0])
        .with_min_inner_size([640.0, 480.0]);
    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Koharu Auto",
        options,
        Box::new(move |cc| Ok(Box::new(KoharuGuiApp::new(cc, initial_config)))),
    )
    .map_err(|err| anyhow::anyhow!("Không khởi động được cửa sổ Koharu Auto: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relative_luminance(c: Color32) -> f64 {
        let to_linear = |v: u8| {
            let s = f64::from(v) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * to_linear(c.r()) + 0.7152 * to_linear(c.g()) + 0.0722 * to_linear(c.b())
    }

    fn contrast_ratio(a: Color32, b: Color32) -> f64 {
        let la = relative_luminance(a);
        let lb = relative_luminance(b);
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn load_window_icon_decodes_largest_png_frame_from_embedded_ico() {
        let icon = load_window_icon().expect("embedded icon.ico must decode");
        assert_eq!(icon.width, 256);
        assert_eq!(icon.height, 256);
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
    }

    #[test]
    fn palettes_meet_wcag_aa_contrast_on_both_themes() {
        for theme in [Theme::Light, Theme::Dark] {
            let p = palette_for(theme);
            assert!(
                contrast_ratio(p.ink, p.bg) >= 4.5,
                "{theme:?} ink on bg contrast too low"
            );
            assert!(
                contrast_ratio(p.ink, p.surface) >= 4.5,
                "{theme:?} ink on surface contrast too low"
            );
            assert!(
                contrast_ratio(p.muted, p.bg) >= 4.5,
                "{theme:?} muted on bg contrast too low"
            );
            assert!(
                contrast_ratio(p.muted, p.surface) >= 4.5,
                "{theme:?} muted on surface contrast too low"
            );
            assert!(
                contrast_ratio(p.accent, p.bg) >= 4.5,
                "{theme:?} accent text on bg contrast too low"
            );
            assert!(
                contrast_ratio(p.on_accent, p.accent) >= 4.5,
                "{theme:?} on_accent on accent contrast too low"
            );
            assert!(
                contrast_ratio(p.bar_ink, p.bar_bg) >= 4.5,
                "{theme:?} bar_ink on bar_bg contrast too low"
            );
            assert!(
                contrast_ratio(p.ink, p.accent_soft) >= 4.5,
                "{theme:?} ink on accent_soft contrast too low"
            );
        }
    }
}
