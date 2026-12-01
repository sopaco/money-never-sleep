//! Small presentation primitives shared by every page.
//!
//! The look is a cool-paper dashboard: white cards with a two-layer shadow,
//! one saturated brand colour, and a type scale that keeps numbers louder than
//! labels. Primitives live here so six pages cannot drift apart.

use gpui_kit::StatefulInteractiveElement;
use gpui_kit::assets::IconName;
use gpui_kit::base::StyledExt;
use gpui_kit::component::Disableable;
use gpui_kit::component::button::ButtonVariants;
use gpui_kit::*;

use super::help_links::HelpLink;
use super::theme::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Gain,
    Loss,
    Accent,
    Warning,
    Muted,
}

pub fn tone_color(tone: Tone) -> u32 {
    match tone {
        Tone::Gain => GAIN,
        Tone::Loss => LOSS,
        Tone::Accent => ACCENT,
        Tone::Warning => WARNING,
        Tone::Muted => TEXT_TERTIARY,
    }
}

pub fn tone_soft(tone: Tone) -> u32 {
    match tone {
        Tone::Gain => GAIN_SOFT,
        Tone::Loss => LOSS_SOFT,
        Tone::Accent => ACCENT_SOFT,
        Tone::Warning => WARNING_SOFT,
        Tone::Muted => NEUTRAL_SOFT,
    }
}

/// Gain/loss tone for a signed number. Zero is neutral: colouring it would
/// claim a direction the data does not have.
pub fn signed_tone(value: f64) -> Tone {
    if value > 0.0001 {
        Tone::Gain
    } else if value < -0.0001 {
        Tone::Loss
    } else {
        Tone::Muted
    }
}

// ── Number formatting ──────────────────────────────────────────────────

fn group_digits(value: i64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn money(value: f64) -> String {
    let sign = if value < 0.0 { "-" } else { "" };
    let cents = (value.abs() * 100.0).round() as i64;
    format!("{sign}¥{}.{:02}", group_digits(cents / 100), cents % 100)
}

pub fn money_signed(value: f64) -> String {
    if value > 0.0 {
        format!("+{}", money(value))
    } else {
        money(value)
    }
}

/// Compact Chinese units for headline figures: ¥12.35万.
pub fn money_compact(value: f64) -> String {
    let abs = value.abs();
    let sign = if value < 0.0 { "-" } else { "" };
    if abs >= 100_000_000.0 {
        format!("{sign}¥{:.2}亿", abs / 100_000_000.0)
    } else if abs >= 10_000.0 {
        format!("{sign}¥{:.2}万", abs / 10_000.0)
    } else {
        money(value)
    }
}

/// `fraction` is 0.1234 for +12.34%.
pub fn pct_signed(fraction: f64) -> String {
    format!("{:+.2}%", fraction * 100.0)
}

/// Expression already in percentage points, e.g. a 52.3% weight.
pub fn pct_points(points: f64) -> String {
    format!("{points:.1}%")
}

pub fn pp_signed(points: f64) -> String {
    format!("{points:+.1}pp")
}

/// 追踪天数副标题。样本不足 30 天时补一句，避免把短窗口年化当成真实收益
/// （CLI `performance` 用同一门槛）。
pub fn tracking_note(days: i64) -> String {
    if days < 30 {
        format!("追踪 {days} 天 · 样本过短")
    } else {
        format!("追踪 {days} 天")
    }
}

// ── Surfaces ───────────────────────────────────────────────────────────

pub fn card() -> Div {
    div()
        .v_flex()
        .flex_none()
        .bg(rgb(SURFACE))
        .border_1()
        .border_color(rgb(BORDER))
        .rounded(px(RADIUS))
        .shadow(shadow_card())
        .overflow_hidden()
}

pub fn card_pad() -> Div {
    card().p(px(20.)).gap(px(14.))
}

pub fn divider() -> Div {
    div().h(px(1.)).w_full().bg(rgb(DIVIDER))
}

pub fn caption(text: impl IntoElement) -> Div {
    div()
        .text_size(px(13.))
        .text_color(rgb(TEXT_SECONDARY))
        .child(text)
}

/// Small caps-ish label above a value.
pub fn overline(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(TEXT_SECONDARY))
        .child(text.into())
}

pub fn section_title(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(15.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(TEXT))
        .child(text.into())
}

/// A glyph bled into the corner of a panel and drained of contrast.
///
/// Placing an icon *next to* a label makes a row of bullet points; placing it
/// *behind* the content makes the panel feel material, like a printed card with
/// a watermark. `size` is in pixels and deliberately larger than the visible
/// area so the shape is clipped by the card edge.
pub fn watermark(icon: IconName, color: u32, size: f32, alpha: f32) -> Div {
    div()
        .absolute()
        .right(px(-size * 0.16))
        .top(px(-size * 0.12))
        .text_size(px(size))
        .text_color(rgb(color).opacity(alpha))
        .child(icon)
}

pub fn pill(text: impl Into<SharedString>, fg: u32, bg: u32) -> Div {
    div()
        .h_flex()
        .items_center()
        .gap(px(5.))
        .px(px(8.))
        .py(px(3.))
        .rounded(px(999.))
        .bg(rgb(bg))
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(fg))
        .child(text.into())
}

pub fn dot(color: u32) -> Div {
    div().w(px(6.)).h(px(6.)).rounded(px(3.)).bg(rgb(color))
}

pub fn status_pill(label: impl Into<SharedString>, fg: u32, bg: u32) -> Div {
    let label = label.into();
    div()
        .h_flex()
        .items_center()
        .gap(px(6.))
        .px(px(9.))
        .py(px(4.))
        .rounded(px(999.))
        .bg(rgb(bg))
        .child(dot(fg))
        .child(div().text_size(px(12.5)).text_color(rgb(fg)).child(label))
}

/// A headline metric: one loud number, a quiet label above it, and the reading
/// help below. The glyph lives in the corner as a watermark so the eye lands on
/// the value first — the opposite of the icon-then-text ordering every admin
/// template uses.
pub fn stat_tile(
    icon: IconName,
    tone: Tone,
    label: &'static str,
    value: String,
    sub: Option<(String, Tone)>,
    hint: Option<String>,
) -> Div {
    let fg = tone_color(tone);
    // An em-dash at 28px reads as a value that happens to look like a minus.
    // Shrinking it to the label scale turns it back into "no number yet".
    let missing = value == "—";
    let mut tile = card_pad()
        .flex_1()
        .min_w(px(168.))
        .relative()
        // 账户体检要在一屏里看全四张：内边距与行距都比通用卡片紧一点。
        .p(px(13.))
        .gap(px(3.))
        .child(watermark(icon, fg, 84., 0.068))
        .child(overline(label))
        .child(if missing {
            div()
                .py(px(5.))
                .text_size(px(20.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(TEXT_TERTIARY))
                .child(value)
        } else {
            // 长数字必须单行：折行会让 "+1632388774" / "0.18%" 看起来像两个
            // 数字。按长度降一档字号，尽量完整放进卡片。
            let size = match value.chars().count() {
                0..=10 => 28.,
                11..=13 => 23.,
                14..=16 => 20.,
                _ => 17.,
            };
            div()
                .text_size(px(size))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(TEXT))
                .whitespace_nowrap()
                .child(value)
        });
    if let Some((text, tone)) = sub {
        tile = tile.child(
            div()
                .text_size(px(13.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(tone_color(tone)))
                .child(text),
        );
    }
    if let Some(hint) = hint {
        tile = tile.child(
            div()
                .text_size(px(12.5))
                .text_color(rgb(TEXT_TERTIARY))
                .child(hint),
        );
    }
    tile
}

pub fn kv_row(label: &'static str, value: String) -> Div {
    div()
        .h_flex()
        .items_center()
        .justify_between()
        .py(px(7.))
        .child(
            div()
                .text_size(px(13.))
                .text_color(rgb(TEXT_SECONDARY))
                .child(label),
        )
        .child(div().text_size(px(13.)).text_color(rgb(TEXT)).child(value))
}

/// Progress track: `fraction` is 0..=1, clamped so overflow cannot paint
/// outside the track.
pub fn hbar(fraction: f32, color: u32, height: f32) -> Div {
    let width = fraction.clamp(0.0, 1.0);
    div()
        .h(px(height))
        .w_full()
        .rounded(px(height / 2.0))
        .bg(rgb(0xeef1f7))
        .child(
            div()
                .h_full()
                .w(relative(width))
                .rounded(px(height / 2.0))
                .bg(rgb(color)),
        )
}

pub fn empty_state(icon: IconName, title: &'static str, body: impl Into<SharedString>) -> Div {
    div()
        .v_flex()
        .items_center()
        .justify_center()
        .gap(px(10.))
        .py(px(22.))
        .w_full()
        .child(
            div()
                .w(px(48.))
                .h(px(48.))
                .rounded(px(999.))
                .bg(rgb(ACCENT_TINT))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(22.))
                .text_color(rgb(ACCENT))
                .child(icon),
        )
        .child(
            div()
                .text_size(px(14.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(TEXT))
                .child(title),
        )
        .child(
            div()
                .text_size(px(13.))
                .text_color(rgb(TEXT_TERTIARY))
                .child(body.into()),
        )
}

/// Table header label, aligned with the row cells in each page.
pub fn th(text: &'static str) -> Div {
    div()
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(TEXT_TERTIARY))
        .child(text)
}

/// Monospace stack for engine output (reports, traces). The CLI-side artifacts
/// are laid out assuming fixed-width glyphs; a proportional font breaks their
/// table alignment.
pub fn mono_family() -> &'static str {
    if cfg!(target_os = "windows") {
        "Consolas"
    } else if cfg!(target_os = "macos") {
        "Menlo"
    } else {
        "DejaVu Sans Mono"
    }
}

/// 一个 16px 的问号徽标：点开就跳到对应帮助页。
///
/// 刻意做得比按钮轻——无阴影、细描边、字重中等，只靠一层极浅的底色
/// 区别于正文，悬停时才染上品牌色。帮助入口的价值在于「需要时找得到」，
/// 不在于「一直在喊」；把它做成实心按钮会让每张卡片多一个视觉噪音，
/// 最后谁都不点。
///
/// 悬停提示不是装饰：同一个「总览」页上，页名旁和「配置位置」卡旁的问号
/// 去往不同的页，得先告诉用户会打开什么。
pub fn help_badge(link: HelpLink) -> gpui_kit::Stateful<Div> {
    let HelpLink { slug, tip } = link;
    let tip = SharedString::from(tip);
    div()
        .id(SharedString::from(format!("help-badge-{slug}")))
        .h_flex()
        .items_center()
        .justify_center()
        .size(px(16.))
        .flex_none()
        // 中文墨迹的中心比 15px 行盒的中心低约 1px（盒高按上伸/下伸对称分配，
        // 而汉字重心压在基线上），圆环本身没有下伸部分，按盒居中就会整体偏高，
        // 视觉上像浮在文字右上角。align-self: center 居中 margin box，
        // 因此 2px 上外边距正好把圆压下去 1px。
        .mt(px(2.))
        .self_center()
        .rounded(px(999.))
        .border_1()
        // BORDER 是分隔线用的，画在白色卡片上只剩一道影子；问号要能被一眼找到，
        // 描边和字形都上调一档，并用极浅的品牌蓝底说明它是可点的。
        .border_color(rgb(0xc4d2e6))
        .bg(rgb(ACCENT_TINT))
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(TEXT_SECONDARY))
        .cursor_pointer()
        .hover(|style| {
            // 悬停必须比待机更深：描边刚从 e4e9f2 提到 c4d2e6，若还沿用旧的
            // bfd4f7，鼠标一上去反而变淡，看着像被禁用。
            style
                .bg(rgb(ACCENT_SOFT))
                .border_color(rgb(0x8fb2ea))
                .text_color(rgb(ACCENT))
        })
        .tooltip(move |window, cx| {
            gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
        })
        .on_click(move |_, _, _| {
            if let Err(error) = crate::gui::open_help_center(Some(slug)) {
                eprintln!("打开帮助失败：{error}");
            }
        })
        .child("?")
}

/// Every button in the app should read as clickable.
///
/// `gpui_component::button::Button` paints `cursor_default()` on its root, so a
/// hand cursor set by a parent is overridden. Wrapping it and re-asserting
/// `cursor_pointer()` on the button itself keeps the library's visuals, hover
/// states, focus ring and keyboard activation while making the pointer explicit.
#[derive(IntoElement)]
pub struct Button {
    inner: gpui_kit::component::button::Button,
    disabled: bool,
}

impl Button {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            inner: gpui_kit::component::button::Button::new(id),
            disabled: false,
        }
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.inner = self.inner.label(label);
        self
    }

    /// 前置图标。名称取自应用图标集，和左侧导航栏用的是同一套。
    pub fn icon(mut self, icon: IconName) -> Self {
        self.inner = self.inner.icon(icon);
        self
    }

    pub fn primary(mut self) -> Self {
        self.inner = self.inner.primary();
        self
    }

    pub fn outline(mut self) -> Self {
        self.inner = self.inner.outline();
        self
    }

    pub fn compact(mut self) -> Self {
        self.inner = self.inner.compact();
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self.inner = Disableable::disabled(self.inner, disabled);
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.inner = self.inner.on_click(handler);
        self
    }
}

impl RenderOnce for Button {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        // 禁用态保持箭头，避免“看起来可点”的误导。
        if self.disabled {
            self.inner
        } else {
            self.inner.cursor_pointer()
        }
    }
}
