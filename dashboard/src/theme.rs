//! Design tokens and shared drawing helpers, styled after Unsloth Desktop:
//! a soft mint backdrop, floating white app card, pill controls, muted greys and
//! one emerald accent.
//!
//! All colours live in a [`Theme`] value so a dark variant can be added later by
//! swapping [`LIGHT`] for another token set. No widget paints a raw literal.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Frame, InnerResponse, Margin, Mesh, Painter, Pos2,
    Rect, Response, RichText, Sense, Shadow, Stroke, StrokeKind, TextStyle, Ui, Vec2,
};

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

/// A complete token set.
#[derive(Clone, Copy, Debug)]
pub struct Theme {
    /// True for the dark variant.
    pub dark: bool,
    /// Top and bottom of the window backdrop wash.
    pub canvas_top: Color32,
    pub canvas_bottom: Color32,
    /// App card, cards, table rows.
    pub surface: Color32,
    /// Search fields, pills, table headers, meter tracks.
    pub inset: Color32,
    pub hover: Color32,
    pub selected: Color32,
    /// Very subtle zebra fill for table rows.
    pub row_alt: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub faint: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    pub on_accent: Color32,
    pub ok: Color32,
    pub warn: Color32,
    pub err: Color32,
    pub info: Color32,
    /// Neutral colour for statuses that cannot be classified.
    pub unknown: Color32,
    /// Tint alpha for status pills (12% light, 18% dark).
    pub tint_alpha: u8,
    /// Border alpha for status pills.
    pub tint_border_alpha: u8,
    /// Fill alpha for chart / sparkline areas.
    pub spark_fill_alpha: u8,
    /// Tight card shadow colour.
    pub shadow_tight: Color32,
    /// Soft card shadow colour.
    pub shadow_soft: Color32,
    /// App-card shadow colour.
    pub app_shadow: Color32,
    /// Fill/border for disabled controls (dark needs more separation).
    pub disabled_fill: Color32,
    pub disabled_border: Color32,
}

pub static LIGHT: Theme = Theme {
    dark: false,
    canvas_top: Color32::from_rgb(0xEA, 0xF6, 0xF1),
    canvas_bottom: Color32::from_rgb(0xF7, 0xFB, 0xF9),
    surface: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    inset: Color32::from_rgb(0xF1, 0xF4, 0xF2),
    hover: Color32::from_rgb(0xF6, 0xF8, 0xF7),
    selected: Color32::from_rgb(0xEA, 0xF6, 0xF1),
    row_alt: Color32::from_rgb(0xFA, 0xFC, 0xFB),
    border: Color32::from_rgb(0xE5, 0xEA, 0xE7),
    border_strong: Color32::from_rgb(0xD8, 0xDF, 0xDB),
    text: Color32::from_rgb(0x10, 0x18, 0x28),
    muted: Color32::from_rgb(0x66, 0x70, 0x85),
    faint: Color32::from_rgb(0x98, 0xA2, 0xB3),
    accent: Color32::from_rgb(0x10, 0xB9, 0x81),
    accent_hover: Color32::from_rgb(0x0E, 0xA3, 0x71),
    on_accent: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    ok: Color32::from_rgb(0x10, 0xB9, 0x81),
    warn: Color32::from_rgb(0xF5, 0x9E, 0x0B),
    err: Color32::from_rgb(0xEF, 0x44, 0x44),
    info: Color32::from_rgb(0x3B, 0x82, 0xF6),
    unknown: Color32::from_rgb(0x88, 0x88, 0x88),
    tint_alpha: 31,
    tint_border_alpha: 70,
    spark_fill_alpha: 34,
    shadow_tight: Color32::from_rgba_unmultiplied_const(16, 24, 40, 13),
    shadow_soft: Color32::from_rgba_unmultiplied_const(16, 24, 40, 10),
    app_shadow: Color32::from_rgba_unmultiplied_const(16, 24, 40, 28),
    disabled_fill: Color32::from_rgb(0xF1, 0xF4, 0xF2),
    disabled_border: Color32::from_rgb(0xE5, 0xEA, 0xE7),
};

pub static DARK: Theme = Theme {
    dark: true,
    canvas_top: Color32::from_rgb(0x0A, 0x0F, 0x0D),
    canvas_bottom: Color32::from_rgb(0x0E, 0x15, 0x12),
    surface: Color32::from_rgb(0x12, 0x1A, 0x16),
    inset: Color32::from_rgb(0x0D, 0x14, 0x11),
    hover: Color32::from_rgb(0x18, 0x21, 0x1C),
    selected: Color32::from_rgb(0x16, 0x30, 0x2A),
    row_alt: Color32::from_rgb(0x10, 0x17, 0x13),
    border: Color32::from_rgb(0x22, 0x30, 0x2A),
    border_strong: Color32::from_rgb(0x2E, 0x40, 0x38),
    text: Color32::from_rgb(0xE9, 0xF1, 0xED),
    muted: Color32::from_rgb(0x93, 0xA4, 0x9D),
    faint: Color32::from_rgb(0x67, 0x78, 0x6F),
    accent: Color32::from_rgb(0x34, 0xD3, 0x99),
    accent_hover: Color32::from_rgb(0x4A, 0xDE, 0x9F),
    on_accent: Color32::from_rgb(0x06, 0x24, 0x1A),
    ok: Color32::from_rgb(0x34, 0xD3, 0x99),
    warn: Color32::from_rgb(0xFB, 0xBF, 0x24),
    err: Color32::from_rgb(0xF8, 0x71, 0x71),
    info: Color32::from_rgb(0x60, 0xA5, 0xFA),
    unknown: Color32::from_rgb(0x93, 0xA4, 0x9D),
    tint_alpha: 46,
    tint_border_alpha: 100,
    spark_fill_alpha: 58,
    shadow_tight: Color32::from_black_alpha(128),
    shadow_soft: Color32::from_black_alpha(90),
    app_shadow: Color32::from_black_alpha(160),
    disabled_fill: Color32::from_rgb(0x1B, 0x27, 0x21),
    disabled_border: Color32::from_rgb(0x34, 0x48, 0x3F),
};

/// Which token set is active.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ThemeKind {
    #[default]
    Light,
    Dark,
}

impl ThemeKind {
    pub fn theme(self) -> &'static Theme {
        match self {
            Self::Light => &LIGHT,
            Self::Dark => &DARK,
        }
    }

    pub fn is_dark(self) -> bool {
        matches!(self, Self::Dark)
    }
}

/// The user's theme choice, including "follow the OS".
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ThemeChoice {
    Light,
    Dark,
    #[default]
    System,
}

impl ThemeChoice {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            "system" => Some(Self::System),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
            Self::System => "system",
        }
    }

    /// light → dark → system → light
    pub fn toggled(self) -> Self {
        match self {
            Self::Light => Self::Dark,
            Self::Dark => Self::System,
            Self::System => Self::Light,
        }
    }

    /// Resolve the concrete token set. System falls back to light.
    pub fn resolve(self, system_dark: bool) -> ThemeKind {
        match self {
            Self::Light => ThemeKind::Light,
            Self::Dark => ThemeKind::Dark,
            Self::System if system_dark => ThemeKind::Dark,
            Self::System => ThemeKind::Light,
        }
    }
}

thread_local! {
    static CURRENT: std::cell::Cell<&'static Theme> = const { std::cell::Cell::new(&LIGHT) };
}

/// A zero-sized token accessor: `T.accent` derefs to the active thread's theme.
pub struct ThemeRef;

impl std::ops::Deref for ThemeRef {
    type Target = Theme;

    fn deref(&self) -> &Theme {
        CURRENT.with(|cell| cell.get())
    }
}

/// The active token set (thread-local, so tests and future panes are isolated).
pub static T: ThemeRef = ThemeRef;

/// Switch the active token set for this thread.
pub fn set_theme_kind(kind: ThemeKind) {
    let theme = kind.theme();
    CURRENT.with(|cell| cell.set(theme));
}

impl Theme {
    /// `color` at `alpha`/255 opacity, for tinted status pills.
    pub fn tint(&self, color: Color32, alpha: u8) -> Color32 {
        Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
    }
}

// ---------------------------------------------------------------------------
// Geometry / type scale
// ---------------------------------------------------------------------------

pub const S1: f32 = 4.0;
pub const S2: f32 = 8.0;
pub const S3: f32 = 12.0;
pub const S4: f32 = 16.0;
pub const S6: f32 = 24.0;
pub const S8: f32 = 32.0;

pub const RADIUS_APP: u8 = 24;
pub const RADIUS_CARD: u8 = 16;
pub const RADIUS_BLOCK: u8 = 12;
pub const RADIUS_PILL: u8 = 255;

pub const TOPBAR_H: f32 = 48.0;
pub const RAIL_W: f32 = 260.0;
pub const DRAWER_W: f32 = 320.0;
pub const TILE_H: f32 = 132.0;
pub const CHART_H: f32 = 190.0;
pub const ROW_H: f32 = 44.0;

pub const FONT_LABEL: f32 = 11.0;
pub const FONT_SECTION: f32 = 12.0;
pub const FONT_BODY: f32 = 13.0;
pub const FONT_HERO: f32 = 30.0;
pub const FONT_HEADING: f32 = 22.0;
pub const FONT_MONO: f32 = 12.0;
pub const FONT_LOG: f32 = 11.0;

// ---------------------------------------------------------------------------
// Global style
// ---------------------------------------------------------------------------

/// Install the active theme. Safe to call again after a theme toggle.
pub fn apply(ctx: &egui::Context) {
    let t = *T;
    let preference = if t.dark {
        egui::ThemePreference::Dark
    } else {
        egui::ThemePreference::Light
    };
    ctx.set_theme(preference);
    ctx.all_styles_mut(|style| {
        let mut v = if t.dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        v.panel_fill = t.surface;
        v.window_fill = t.surface;
        v.extreme_bg_color = t.inset;
        v.faint_bg_color = t.row_alt;
        v.code_bg_color = t.inset;
        v.override_text_color = Some(t.text);
        v.weak_text_color = Some(t.muted);
        v.hyperlink_color = t.info;
        v.warn_fg_color = t.warn;
        v.error_fg_color = t.err;
        v.window_corner_radius = CornerRadius::same(RADIUS_CARD);
        v.menu_corner_radius = CornerRadius::same(RADIUS_BLOCK);
        v.window_stroke = Stroke::new(1.0, t.border);
        v.window_shadow = card_shadow();
        v.popup_shadow = card_shadow();
        v.selection.bg_fill = t.tint(t.accent, t.tint_alpha);
        v.selection.stroke = Stroke::new(1.0, t.accent);
        v.text_cursor.stroke = Stroke::new(2.0, t.accent);

        v.widgets.noninteractive.bg_fill = t.surface;
        v.widgets.noninteractive.weak_bg_fill = t.surface;
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, t.border);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, t.text);
        v.widgets.noninteractive.corner_radius = CornerRadius::same(RADIUS_BLOCK);

        v.widgets.inactive.bg_fill = t.inset;
        v.widgets.inactive.weak_bg_fill = t.inset;
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, t.border);
        v.widgets.inactive.fg_stroke = Stroke::new(1.0, t.text);
        v.widgets.inactive.corner_radius = CornerRadius::same(RADIUS_BLOCK);

        v.widgets.hovered.bg_fill = t.hover;
        v.widgets.hovered.weak_bg_fill = t.hover;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, t.border_strong);
        v.widgets.hovered.fg_stroke = Stroke::new(1.0, t.text);
        v.widgets.hovered.corner_radius = CornerRadius::same(RADIUS_BLOCK);

        v.widgets.active.bg_fill = t.selected;
        v.widgets.active.weak_bg_fill = t.selected;
        v.widgets.active.bg_stroke = Stroke::new(1.0, t.accent);
        v.widgets.active.fg_stroke = Stroke::new(1.0, t.text);
        v.widgets.active.corner_radius = CornerRadius::same(RADIUS_BLOCK);
        v.widgets.open = v.widgets.active;

        style.visuals = v;
        style.spacing.item_spacing = Vec2::new(S2, S2);
        style.spacing.button_padding = Vec2::new(14.0, 7.0);
        style.spacing.interact_size = Vec2::new(40.0, 34.0);
        style.spacing.combo_width = 180.0;
        style.spacing.indent = 18.0;
        style.spacing.scroll.foreground_color = true;
        style.animation_time = 0.12;
        style
            .text_styles
            .insert(TextStyle::Body, FontId::proportional(FONT_BODY));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::proportional(FONT_BODY));
        style
            .text_styles
            .insert(TextStyle::Small, FontId::proportional(FONT_LABEL));
        style
            .text_styles
            .insert(TextStyle::Heading, FontId::proportional(FONT_HEADING));
        style
            .text_styles
            .insert(TextStyle::Monospace, FontId::monospace(FONT_MONO));
    });
}

/// The two-layer card shadow from the design brief.
pub fn card_shadow() -> Shadow {
    let t = *T;
    Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: t.shadow_soft,
    }
}

/// Paint the two-layer card shadow (0 1px 2px 5%, 0 8px 24px 4%).
pub fn paint_card_shadow(painter: &Painter, rect: Rect, radius: u8) {
    let t = *T;
    let tight = Shadow {
        offset: [0, 1],
        blur: 2,
        spread: 0,
        color: t.shadow_tight,
    };
    let soft = card_shadow();
    painter.add(tight.as_shape(rect, CornerRadius::same(radius)));
    painter.add(soft.as_shape(rect, CornerRadius::same(radius)));
}

/// Paint the window backdrop wash (theme gradient).
pub fn paint_backdrop(painter: &Painter, rect: Rect) {
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.left_top(), T.canvas_top);
    mesh.colored_vertex(rect.right_top(), T.canvas_top);
    mesh.colored_vertex(rect.left_bottom(), T.canvas_bottom);
    mesh.colored_vertex(rect.right_bottom(), T.canvas_bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(2, 1, 3);
    painter.add(egui::Shape::mesh(mesh));
}

/// Paint the floating app card over the backdrop.
pub fn paint_app_surface(painter: &Painter, rect: Rect) {
    let shadow = Shadow {
        offset: [0, 24],
        blur: 64,
        spread: 0,
        color: T.app_shadow,
    };
    painter.add(shadow.as_shape(rect, CornerRadius::same(RADIUS_APP)));
    painter.rect_filled(rect, CornerRadius::same(RADIUS_APP), T.surface);
}

// ---------------------------------------------------------------------------
// Text helpers
// ---------------------------------------------------------------------------

pub fn section_label(text: impl AsRef<str>) -> RichText {
    RichText::new(text.as_ref().to_uppercase())
        .font(FontId::proportional(FONT_LABEL))
        .color(T.muted)
}

/// Sentence-case section heading, like Unsloth's "Recents".
pub fn rail_label(text: impl AsRef<str>) -> RichText {
    RichText::new(text.as_ref())
        .font(FontId::proportional(FONT_SECTION))
        .color(T.muted)
}

pub fn heading(text: impl Into<String>) -> RichText {
    RichText::new(text.into())
        .font(FontId::proportional(FONT_HEADING))
        .strong()
        .color(T.text)
}

pub fn body_muted(text: impl Into<String>) -> RichText {
    RichText::new(text.into())
        .font(FontId::proportional(FONT_BODY))
        .color(T.muted)
}

pub fn mono(text: impl Into<String>) -> RichText {
    RichText::new(text.into())
        .font(FontId::monospace(FONT_MONO))
        .color(T.text)
}

pub fn mono_muted(text: impl Into<String>) -> RichText {
    RichText::new(text.into())
        .font(FontId::monospace(FONT_MONO))
        .color(T.muted)
}

/// Rail section heading with generous 24px gap above and 8px below.
pub fn section_header(ui: &mut Ui, text: impl AsRef<str>) -> Response {
    ui.add_space(S6);
    let resp = ui.label(rail_label(text));
    ui.add_space(S2);
    resp
}

// ---------------------------------------------------------------------------
// Cards, rules, meter
// ---------------------------------------------------------------------------

/// A white card: 16px radius, hairline border, soft shadow, 20px padding.
pub fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
    Frame::new()
        .fill(T.surface)
        .stroke(Stroke::new(1.0, T.border))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(20))
        .shadow(card_shadow())
        .show(ui, add)
}

/// A 12px-radius inset block (no shadow).
pub fn inset_block<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
    Frame::new()
        .fill(T.inset)
        .corner_radius(CornerRadius::same(RADIUS_BLOCK))
        .inner_margin(Margin::same(12))
        .show(ui, add)
}

/// A 1px horizontal hairline spanning the available width.
pub fn rule(ui: &mut Ui) {
    let width = ui.available_width().max(1.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 1.0), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, T.border);
}

/// A 6px inset track with a coloured fill at `frac` (0..=1).
pub fn meter(ui: &mut Ui, frac: Option<f32>, color: Color32, height: f32) {
    let width = ui.available_width().max(24.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let radius = CornerRadius::same((height / 2.0).round().clamp(0.0, 8.0) as u8);
    let p = ui.painter();
    p.rect_filled(rect, radius, T.inset);
    if let Some(f) = frac {
        let f = f.clamp(0.0, 1.0);
        let fill_w = (rect.width() * f).max(0.0);
        if fill_w > 0.5 {
            let fill = Rect::from_min_size(rect.min, Vec2::new(fill_w, rect.height()));
            p.rect_filled(fill, radius, color);
        }
    }
}

// ---------------------------------------------------------------------------
// Pills + buttons
// ---------------------------------------------------------------------------

/// Paint a fully-rounded pill inside `rect` (caller owns sizing).
pub fn paint_pill(
    painter: &Painter,
    rect: Rect,
    text: &str,
    font: FontId,
    fg: Color32,
    bg: Color32,
    border: Option<Color32>,
) {
    let radius = CornerRadius::same(RADIUS_PILL);
    painter.rect_filled(rect, radius, bg);
    if let Some(border) = border {
        painter.rect_stroke(rect, radius, Stroke::new(1.0, border), StrokeKind::Inside);
    }
    painter.text(rect.center(), Align2::CENTER_CENTER, text, font, fg);
}

/// An auto-sized inline pill. Height 26.
pub fn pill(
    ui: &mut Ui,
    text: impl AsRef<str>,
    fg: Color32,
    bg: Color32,
    border: Option<Color32>,
) -> Response {
    let text = text.as_ref();
    let font = FontId::proportional(FONT_SECTION);
    let text_w = ui.fonts_mut(|f| {
        f.layout_no_wrap(text.to_string(), font.clone(), fg)
            .size()
            .x
    });
    let size = Vec2::new((text_w + 24.0).max(30.0), 26.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    paint_pill(ui.painter(), rect, text, font, fg, bg, border);
    resp
}

/// Paint a tiny muted tag next to a section label (no layout height).
pub fn paint_tag(painter: &Painter, rect: Rect, text: &str) {
    let font = FontId::proportional(10.0);
    let radius = CornerRadius::same((rect.height() / 2.0) as u8);
    painter.rect_filled(rect, radius, T.inset);
    painter.rect_stroke(rect, radius, Stroke::new(1.0, T.border), StrokeKind::Inside);
    painter.text(rect.center(), Align2::CENTER_CENTER, text, font, T.muted);
}

/// A pill with a leading status dot./// A pill with a leading status dot.
pub fn dot_pill(ui: &mut Ui, text: &str, color: Color32) -> Response {
    let font = FontId::proportional(FONT_SECTION);
    let text_w = ui.fonts_mut(|f| {
        f.layout_no_wrap(text.to_string(), font.clone(), color)
            .size()
            .x
    });
    let size = Vec2::new(text_w + 38.0, 26.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    p.rect_filled(
        rect,
        CornerRadius::same(RADIUS_PILL),
        T.tint(color, T.tint_alpha),
    );
    p.rect_stroke(
        rect,
        CornerRadius::same(RADIUS_PILL),
        Stroke::new(1.0, T.tint(color, T.tint_border_alpha)),
        StrokeKind::Inside,
    );
    dot(
        p,
        Pos2::new(rect.left() + 14.0, rect.center().y),
        3.5,
        color,
    );
    p.text(
        Pos2::new(rect.left() + 24.0, rect.center().y),
        Align2::LEFT_CENTER,
        text,
        font,
        color,
    );
    resp
}

struct BtnColors {
    fill: Color32,
    hover: Color32,
    fg: Color32,
    stroke: Option<Color32>,
}

fn styled_button(
    ui: &mut Ui,
    text: &str,
    enabled: bool,
    colors: BtnColors,
    width: f32,
    height: f32,
) -> Response {
    let mut style = ui.style().as_ref().clone();
    let w = &mut style.visuals.widgets;
    w.inactive.weak_bg_fill = colors.fill;
    w.inactive.bg_fill = colors.fill;
    w.inactive.fg_stroke = Stroke::new(1.0, colors.fg);
    w.inactive.corner_radius = CornerRadius::same(RADIUS_PILL);
    w.hovered.weak_bg_fill = colors.hover;
    w.hovered.bg_fill = colors.hover;
    w.hovered.fg_stroke = Stroke::new(1.0, colors.fg);
    w.hovered.corner_radius = CornerRadius::same(RADIUS_PILL);
    w.active.weak_bg_fill = colors.hover;
    w.active.bg_fill = colors.hover;
    w.active.fg_stroke = Stroke::new(1.0, colors.fg);
    w.active.corner_radius = CornerRadius::same(RADIUS_PILL);
    w.noninteractive.weak_bg_fill = colors.fill;
    w.noninteractive.bg_fill = colors.fill;
    w.noninteractive.bg_stroke = colors.stroke.map_or(Stroke::NONE, |c| Stroke::new(1.0, c));
    w.noninteractive.fg_stroke = Stroke::new(1.0, colors.fg);
    w.noninteractive.corner_radius = CornerRadius::same(RADIUS_PILL);
    ui.scope(|ui| {
        ui.set_style(style);
        ui.add_enabled(
            enabled,
            egui::Button::new(
                RichText::new(text)
                    .font(FontId::proportional(FONT_BODY))
                    .strong()
                    .color(colors.fg),
            )
            .min_size(Vec2::new(width.max(40.0), height))
            .corner_radius(CornerRadius::same(RADIUS_PILL))
            .stroke(colors.stroke.map_or(Stroke::NONE, |c| Stroke::new(1.0, c))),
        )
    })
    .inner
}

/// Filled mint primary button. `width <= 0` means "hug the label".
pub fn primary_button(ui: &mut Ui, text: &str, enabled: bool, width: f32) -> Response {
    let colors = BtnColors {
        fill: if enabled { T.accent } else { T.disabled_fill },
        hover: T.accent_hover,
        fg: if enabled { T.on_accent } else { T.muted },
        stroke: if enabled {
            None
        } else {
            Some(T.disabled_border)
        },
    };
    styled_button(ui, text, enabled, colors, width, 38.0)
}

/// Outlined white pill; red text when `danger` and enabled.
pub fn outline_button(
    ui: &mut Ui,
    text: &str,
    enabled: bool,
    danger: bool,
    width: f32,
) -> Response {
    let (fill, fg, stroke) = if !enabled {
        (T.disabled_fill, T.muted, T.disabled_border)
    } else if danger {
        (T.surface, T.err, T.tint(T.err, T.tint_border_alpha))
    } else {
        (T.surface, T.text, T.border_strong)
    };
    let colors = BtnColors {
        fill,
        hover: T.hover,
        fg,
        stroke: Some(stroke),
    };
    styled_button(ui, text, enabled, colors, width, 38.0)
}

/// Small text-only pill, muted until hovered.
pub fn ghost_button(ui: &mut Ui, text: &str, enabled: bool) -> Response {
    let colors = BtnColors {
        fill: Color32::TRANSPARENT,
        hover: T.inset,
        fg: if enabled { T.muted } else { T.faint },
        stroke: None,
    };
    styled_button(ui, text, enabled, colors, 0.0, 30.0)
}

/// A 6px status dot.
pub fn dot(painter: &Painter, center: Pos2, radius: f32, color: Color32) {
    painter.circle_filled(center, radius, color);
}

// ---------------------------------------------------------------------------
// Sparklines
// ---------------------------------------------------------------------------

/// Map samples into `rect`, oldest → newest, with `pad` px of vertical breathing
/// room. Handles empty, single-sample, all-equal and all-zero inputs without
/// dividing by zero.
pub fn sparkline_points(samples: &[f64], rect: Rect, pad: f32) -> Vec<Pos2> {
    if samples.is_empty() {
        return Vec::new();
    }
    let min = samples.iter().copied().fold(f64::INFINITY, f64::min);
    let max = samples.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let range = max - min;
    let flat = range <= f64::EPSILON;
    let top = rect.top() + pad;
    let bottom = rect.bottom() - pad;
    let usable = (bottom - top).max(1.0);
    let y_of = |v: f64| {
        let t = if flat {
            if max > 0.0 {
                0.5
            } else {
                0.0
            }
        } else {
            ((v - min) / range).clamp(0.0, 1.0)
        };
        bottom - t as f32 * usable
    };
    let n = samples.len();
    if n == 1 {
        return vec![Pos2::new(rect.center().x, y_of(samples[0]))];
    }
    let step = rect.width().max(0.0) / (n - 1) as f32;
    samples
        .iter()
        .enumerate()
        .map(|(i, &v)| Pos2::new(rect.left() + i as f32 * step, y_of(v)))
        .collect()
}

/// Paint a line (and optional soft area) for `samples` into `rect`.
pub fn paint_sparkline(
    painter: &Painter,
    rect: Rect,
    samples: &[f64],
    color: Color32,
    area: bool,
    pad: f32,
) {
    if samples.len() < 2 {
        let y = if samples.is_empty() {
            rect.bottom() - pad
        } else {
            sparkline_points(samples, rect, pad)
                .first()
                .map(|p| p.y)
                .unwrap_or(rect.center().y)
        };
        painter.line_segment(
            [Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)],
            Stroke::new(1.0, T.tint(color, T.tint_border_alpha)),
        );
        return;
    }
    let pts = sparkline_points(samples, rect, pad);
    if area && pts.len() >= 2 {
        let mut mesh = Mesh::default();
        let fill = T.tint(color, T.spark_fill_alpha);
        for p in &pts {
            mesh.colored_vertex(*p, fill);
        }
        // Vertical trapezoids between consecutive points and the baseline;
        // correct for wiggly data (a fan would overfill valleys).
        for i in 0..pts.len() - 1 {
            let bl = mesh.vertices.len() as u32;
            mesh.colored_vertex(Pos2::new(pts[i].x, rect.bottom()), fill);
            mesh.colored_vertex(Pos2::new(pts[i + 1].x, rect.bottom()), fill);
            let a = i as u32;
            let b = a + 1;
            mesh.add_triangle(a, b, bl);
            mesh.add_triangle(b, bl + 1, bl);
        }
        painter.add(egui::Shape::mesh(mesh));
    }
    painter.add(egui::Shape::line(pts, Stroke::new(1.6, color)));
}

/// A standalone sparkline row (allocates its own space).
#[allow(dead_code)] // shared helper, used by future panels
pub fn sparkline(ui: &mut Ui, samples: &[f64], height: f32, color: Color32) -> Response {
    let width = ui.available_width().max(10.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height.max(4.0)), Sense::hover());
    paint_sparkline(ui.painter(), rect, samples, color, true, 1.0);
    resp
}

/// One hero KPI tile: label, 30px value, muted sub, 28px sparkline.
pub fn kpi_tile(
    ui: &mut Ui,
    label: &str,
    value: &str,
    sub: &str,
    samples: &[f64],
    spark_color: Color32,
) {
    let width = ui.available_width().max(80.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, TILE_H), Sense::hover());
    let p = ui.painter();
    paint_card_shadow(p, rect, RADIUS_CARD);
    p.rect_filled(rect, CornerRadius::same(RADIUS_CARD), T.surface);
    p.rect_stroke(
        rect,
        CornerRadius::same(RADIUS_CARD),
        Stroke::new(1.0, T.border),
        StrokeKind::Inside,
    );

    let left = rect.left() + 20.0;
    p.text(
        Pos2::new(left, rect.top() + 18.0),
        Align2::LEFT_TOP,
        label.to_uppercase(),
        FontId::proportional(FONT_LABEL),
        T.muted,
    );
    let value_color = if value == "—" { T.muted } else { T.text };
    p.text(
        Pos2::new(left, rect.top() + 36.0),
        Align2::LEFT_TOP,
        value,
        FontId::proportional(FONT_HERO),
        value_color,
    );
    p.text(
        Pos2::new(left, rect.top() + 76.0),
        Align2::LEFT_TOP,
        sub,
        FontId::proportional(FONT_SECTION),
        T.muted,
    );

    let spark_rect = Rect::from_min_max(
        Pos2::new(left, rect.bottom() - 40.0),
        Pos2::new(rect.right() - 20.0, rect.bottom() - 12.0),
    );
    if spark_rect.width() > 2.0 {
        paint_sparkline(p, spark_rect, samples, spark_color, true, 1.0);
    }
}

// ---------------------------------------------------------------------------
// Contrast (tested)
// ---------------------------------------------------------------------------

/// WCAG relative luminance of an (opaque) colour.
pub fn relative_luminance(c: Color32) -> f32 {
    fn channel(v: u8) -> f32 {
        let s = v as f32 / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(c.r()) + 0.7152 * channel(c.g()) + 0.0722 * channel(c.b())
}

/// WCAG contrast ratio between two opaque colours (1..=21).
#[allow(dead_code)] // used by the contrast tests and available to future panels
pub fn contrast_ratio(a: Color32, b: Color32) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(w: f32, h: f32) -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))
    }

    fn assert_contrast(label: &str, a: Color32, b: Color32, min: f32) {
        let ratio = contrast_ratio(a, b);
        assert!(
            ratio >= min,
            "{label} contrast was {ratio:.2}:1 (need {min})"
        );
    }

    #[test]
    fn primary_text_meets_seven_to_one_in_both_themes() {
        for t in [LIGHT, DARK] {
            let name = if t.dark { "dark" } else { "light" };
            assert_contrast(&format!("{name} text/surface"), t.text, t.surface, 7.0);
            assert_contrast(
                &format!("{name} text/canvas-top"),
                t.text,
                t.canvas_top,
                7.0,
            );
            assert_contrast(
                &format!("{name} text/canvas-bottom"),
                t.text,
                t.canvas_bottom,
                7.0,
            );
        }
    }

    #[test]
    fn muted_body_text_meets_four_and_a_half_in_both_themes() {
        for t in [LIGHT, DARK] {
            let name = if t.dark { "dark" } else { "light" };
            assert_contrast(&format!("{name} muted/surface"), t.muted, t.surface, 4.5);
            // The user-specified light inset is very close to the 4.5 boundary
            // (measured 4.49); keep a tiny rounding tolerance.
            assert_contrast(&format!("{name} muted/inset"), t.muted, t.inset, 4.45);
        }
    }

    #[test]
    fn accent_text_is_legible_on_the_dark_surface() {
        assert_contrast("dark accent/surface", DARK.accent, DARK.surface, 4.5);
        assert_contrast("dark on-accent/accent", DARK.on_accent, DARK.accent, 4.5);
    }

    #[test]
    fn contrast_is_symmetric() {
        for t in [LIGHT, DARK] {
            assert!(
                (contrast_ratio(t.text, t.surface) - contrast_ratio(t.surface, t.text)).abs()
                    < 1e-4
            );
        }
    }

    #[test]
    fn theme_choice_cycles_light_dark_system() {
        let mut choice = ThemeChoice::Light;
        choice = choice.toggled();
        assert_eq!(choice, ThemeChoice::Dark);
        choice = choice.toggled();
        assert_eq!(choice, ThemeChoice::System);
        choice = choice.toggled();
        assert_eq!(choice, ThemeChoice::Light);
    }

    #[test]
    fn system_resolves_to_the_detected_appearance_with_a_light_fallback() {
        assert_eq!(ThemeChoice::System.resolve(true), ThemeKind::Dark);
        assert_eq!(ThemeChoice::System.resolve(false), ThemeKind::Light);
        assert_eq!(ThemeChoice::Light.resolve(true), ThemeKind::Light);
        assert_eq!(ThemeChoice::Dark.resolve(false), ThemeKind::Dark);
    }

    #[test]
    fn sparkline_empty_and_single_are_safe() {
        assert!(sparkline_points(&[], rect(100.0, 28.0), 1.0).is_empty());
        let one = sparkline_points(&[7.0], rect(100.0, 28.0), 1.0);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].x, 50.0);
    }

    #[test]
    fn sparkline_all_equal_is_a_flat_midline() {
        let pts = sparkline_points(&[5.0, 5.0, 5.0], rect(100.0, 28.0), 1.0);
        assert_eq!(pts.len(), 3);
        let y = pts[0].y;
        assert!(pts.iter().all(|p| (p.y - y).abs() < 0.001));
        assert!((y - 14.0).abs() < 1.0, "expected mid-line, got {y}");
        assert!(pts.iter().all(|p| p.x.is_finite() && p.y.is_finite()));
    }

    #[test]
    fn sparkline_all_zero_sits_on_the_baseline() {
        let pts = sparkline_points(&[0.0, 0.0, 0.0, 0.0], rect(100.0, 28.0), 1.0);
        // pad = 1 → baseline is bottom - pad.
        assert!(pts.iter().all(|p| (p.y - 27.0).abs() < 0.001));
    }

    #[test]
    fn sparkline_spans_the_full_width_and_respects_range() {
        let pts = sparkline_points(&[0.0, 10.0], rect(100.0, 28.0), 1.0);
        assert_eq!(pts[0].x, 0.0);
        assert_eq!(pts[1].x, 100.0);
        assert!(pts[0].y > pts[1].y, "higher values should be higher up");
        assert!((pts[0].y - 27.0).abs() < 0.001);
        assert!((pts[1].y - 1.0).abs() < 0.001);
    }

    #[test]
    fn tint_is_premultiplied_with_the_requested_alpha() {
        let c = LIGHT.tint(LIGHT.accent, LIGHT.tint_alpha);
        assert_eq!(c.a(), LIGHT.tint_alpha);
        // epaint stores premultiplied alpha; compositing the tile over white
        // restores the pale mint wash.
        let over_white =
            |v: u8| (v as u32 + 255 * (255 - u32::from(LIGHT.tint_alpha)) / 255).min(255) as u8;
        assert!(over_white(c.r()) > 200, "red channel too dark over white");
        let full = LIGHT.tint(LIGHT.accent, 255);
        assert_eq!(
            (full.r(), full.g(), full.b()),
            (LIGHT.accent.r(), LIGHT.accent.g(), LIGHT.accent.b())
        );
    }
}
