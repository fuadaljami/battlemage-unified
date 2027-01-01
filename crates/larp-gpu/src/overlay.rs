//! Panels of text the layer draws over the frame it presents: the settings
//! menu (`larp_hle::settings`) in the middle, the performance panel
//! ([`perf`]) in the top left corner, and the pipelines' progress
//! (`crate::pipeline`) in the middle of the top, each shown and hidden on
//! its own.
//! Drawn on the host side, at the output size, after the title's frame is
//! copied into the swap chain's buffer.
//!
//! A panel is opaque. It is drawn into pixels on the processor once per
//! change of its content, into an upload buffer of its own, and each
//! present while it shows copies that buffer into the back buffer
//! (`CopyTextureRegion`), on either path a picture reaches the swap chain
//! by (`Host::present`, and frame generation's own presents). With none
//! shown, the present reads one flag and nothing else is done; nothing runs
//! on the recording threads.

pub mod bench;
mod font;
pub mod fonts;
pub mod perf;
mod painted;
pub mod panels;

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// The colour of a span of text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Heading,
    Text,
    Dim,
    /// A value as it stands.
    Value,
    /// A value fixed elsewhere (by the environment).
    Fixed,
    /// "Takes effect at once".
    Now,
    /// "Takes effect at the next start".
    Later,
    /// A colour of its own (the performance panel's memory pools).
    Rgb([u8; 3]),
}

/// What a row is, which sets its height and its background.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Band {
    Plain,
    /// The panel's title row.
    Title,
    /// The row the cursor is on.
    Selected,
    /// A thin row with a line across.
    Rule,
    /// A bar graph across the row, oldest bar first, the newest against
    /// the right margin: each bar's height (255 the row's) and colour.
    /// Its spans are not drawn.
    Bars(Vec<(u8, Tone)>),
    /// A row of two lines' height whose first span is drawn at twice the
    /// size (each of its characters takes two columns); the other spans
    /// stand on its baseline.
    Head,
    /// A thin bar across the row, `thick` pixels high before scaling, a
    /// pixel below the row's top: a dim track, the parts laid on it from
    /// the left (each's length in 65,535ths of the track, and its colour),
    /// and a light mark across the row's height at `mark` (the same
    /// scale). The row is three pixels higher than the bar. Its spans are
    /// not drawn.
    Meter { parts: Vec<(u16, [u8; 3])>, mark: Option<u16>, thick: u8 },
}

/// Text at a column of the panel's grid.
#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub column: u16,
    pub text: String,
    pub tone: Tone,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub band: Band,
    pub spans: Vec<Span>,
}

/// A panel: rows of spans on a grid `columns` characters wide (what is
/// past the edge is cut).
#[derive(Debug, Clone, PartialEq)]
pub struct Panel {
    pub columns: u16,
    pub rows: Vec<Row>,
}

/// The columns kept clear between a row's left text and a value held
/// against its right edge, by [`Panel::fit`].
const FIT_GAP: u16 = 2;

impl Panel {
    /// Widens the panel to what its rows need, at least `least` columns, and
    /// moves every span held against the right edge (its last column the
    /// edge's) out with it. A row needs a span that ends past the edge, and
    /// a value at the edge [`FIT_GAP`] columns clear of the text before it.
    /// The panels lay their values against a width their English labels fit
    /// in; translated labels run longer ("não nomeada por nenhum pool" is 27
    /// columns of a 30-column panel), and a fixed width drew them under their
    /// values. A head row's first span takes two columns a character.
    pub fn fit(mut self, least: u16) -> Self {
        let edge = self.columns;
        let width = |row: &Row, i: usize| {
            let big = if row.band == Band::Head && i == 0 { 2 } else { 1 };
            larp_core::i18n::display_width(&row.spans[i].text) as u16 * big
        };
        let mut wanted = edge.max(least);
        for row in &self.rows {
            if matches!(row.band, Band::Bars(_) | Band::Meter { .. } | Band::Rule) {
                continue;
            }
            let mut spans: Vec<(u16, u16)> =
                (0..row.spans.len()).map(|i| (row.spans[i].column, row.spans[i].column + width(row, i))).collect();
            spans.sort_unstable();
            let mut reach = 0u16;
            for (start, end) in spans {
                if end == edge && start > 0 && reach > 0 {
                    // Moved out by what it lacks, it ends that far past the edge.
                    wanted = wanted.max(edge + (reach + FIT_GAP).saturating_sub(start));
                } else {
                    wanted = wanted.max(end);
                }
                reach = reach.max(end);
            }
        }
        let moved = wanted - edge;
        if moved > 0 {
            for row in &mut self.rows {
                for i in 0..row.spans.len() {
                    if row.spans[i].column + width(row, i) == edge && row.spans[i].column > 0 {
                        row.spans[i].column += moved;
                    }
                }
            }
        }
        self.columns = wanted;
        self
    }
}

/// A place a panel is drawn at, each with a panel of its own: the middle
/// of the output (the menu's, [`show`]), its top left corner
/// ([`show_in_corner`]), the middle of its top ([`show_at_top`]), and the
/// bottom center (the benchmark pill, [`show_painted_bench`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Middle = 0,
    Corner = 1,
    Top = 2,
    Bench = 3,
}

#[allow(dead_code)]
const PLACES: [Place; 4] = [Place::Middle, Place::Corner, Place::Top, Place::Bench];

/// A place's panel: whether it shows, and the panel with its number (one
/// more at each show, over all places).
struct Slot {
    shown: AtomicBool,
    panel: Mutex<Option<(u64, Content)>>,
}

/// A painted straight-alpha RGBA picture, shared behind `Arc` so presents never clone pixels.
#[derive(Clone)]
pub struct PaintedStrip {
    pub width: u32,
    pub height: u32,
    pub pixels: std::sync::Arc<[[u8; 4]]>,
    /// When true, anchor horizontally centered at the top or bottom edge (`Bar` preset).
    pub centered_x: bool,
}

impl PaintedStrip {
    pub fn new(width: u32, height: u32, pixels: Vec<[u8; 4]>) -> Self {
        Self { width, height, pixels: pixels.into(), centered_x: false }
    }

    pub fn centered_x(mut self, centered: bool) -> Self {
        self.centered_x = centered;
        self
    }
}

/// Paints a picture for an output `width` x `height`: its size and its
/// pixels (RGBA in display values, rows top to bottom; the alpha is how
/// solid each pixel is over the frame), or none if it does not fit.
pub type Painter = std::sync::Arc<dyn Fn(u32, u32) -> Option<std::sync::Arc<PaintedStrip>> + Send + Sync>;

/// What a place shows: a panel of text, or a picture painted by its owner.
#[derive(Clone)]
enum Content {
    Panel(Panel),
    Painted(Painter),
}

static SLOTS: [Slot; 4] = [const { Slot { shown: AtomicBool::new(false), panel: Mutex::new(None) } }; 4];
/// Whether any panel shows: the one thing the present reads while none does.
static SHOWN: AtomicBool = AtomicBool::new(false);
/// Held while a place's flag and [`SHOWN`] change together, so that one
/// place hiding does not clear [`SHOWN`] while the other is being shown.
static CHANGING: Mutex<()> = Mutex::new(());
static NUMBER: AtomicU64 = AtomicU64::new(0);

fn put(place: Place, panel: Panel) {
    put_content(place, Content::Panel(panel));
}

fn put_content(place: Place, panel: Content) {
    let slot = &SLOTS[place as usize];
    let number = NUMBER.fetch_add(1, Ordering::Relaxed) + 1;
    *slot.panel.lock().unwrap_or_else(|e| e.into_inner()) = Some((number, panel));
    let _changing = CHANGING.lock().unwrap_or_else(|e| e.into_inner());
    slot.shown.store(true, Ordering::Release);
    SHOWN.store(true, Ordering::Release);
}

fn take_away(place: Place) {
    let _changing = CHANGING.lock().unwrap_or_else(|e| e.into_inner());
    SLOTS[place as usize].shown.store(false, Ordering::Release);
    SHOWN.store(SLOTS.iter().any(|s| s.shown.load(Ordering::Acquire)), Ordering::Release);
}

/// Shows `panel` in the middle from the next present on, in place of the
/// one shown there.
pub fn show(panel: Panel) {
    put(Place::Middle, panel);
}

/// Shows in the middle, from the next present on, the picture `painter`
/// paints for the output (called again on each show and output change).
pub fn show_painted(painter: Painter) {
    put_content(Place::Middle, Content::Painted(painter));
}

/// Shows no panel in the middle from the next present on.
pub fn hide() {
    take_away(Place::Middle);
}

/// Shows in the corner, from the next present on, the picture `painter` paints.
#[allow(dead_code)]
pub(crate) fn show_painted_in_corner(painter: Painter) {
    put_content(Place::Corner, Content::Painted(painter));
}

/// Shows `panel` in the top left corner from the next present on, in place
/// of the one shown there.
#[allow(dead_code)]
pub(crate) fn show_in_corner(panel: Panel) {
    put(Place::Corner, panel);
}

/// Shows no panel in the corner from the next present on.
#[allow(dead_code)]
pub(crate) fn hide_corner() {
    take_away(Place::Corner);
}

/// Shows `panel` in the middle of the top from the next present on, in
/// place of the one shown there.
#[allow(dead_code)]
pub(crate) fn show_at_top(panel: Panel) {
    put(Place::Top, panel);
}

/// Shows the painted picture `painter` paints, centered at the top edge.
pub(crate) fn show_painted_at_top(painter: Painter) {
    put_content(Place::Top, Content::Painted(painter));
}

/// Shows no panel at the top from the next present on.
pub(crate) fn hide_top() {
    take_away(Place::Top);
}

#[cfg(test)]
pub(crate) use painted::format_pipeline_progress;
pub(crate) use painted::render_pipeline_progress;

/// Shows the painted benchmark HUD pill at the bottom center.
#[allow(dead_code)]
pub(crate) fn show_painted_bench(painter: Painter) {
    put_content(Place::Bench, Content::Painted(painter));
}

/// Hides the benchmark HUD pill from the next present on.
#[allow(dead_code)]
pub(crate) fn hide_bench() {
    take_away(Place::Bench);
}

/// Whether a panel (menu, top banner, F9 HUD, or Bench pill) is to be drawn.
pub(crate) fn shown() -> bool {
    SHOWN.load(Ordering::Acquire) || perf::size() != perf::Size::Off || bench::is_active()
}

/// Seeds overlay runtime state and starts the single below-normal HUD worker
/// thread off-submit before the first title present.
pub fn start_worker() {
    perf::seed_runtime();
    painted::start_worker();
}

/// A cell of the grid before scaling: the smoothed glyph (10 x 18) and a
/// pixel of space on either side and below it.
const CELL_W: u32 = 12;
const GLYPH_H: u32 = 18;
/// Rows' heights before scaling, and the panel's margin.
const ROW_H: u32 = 26;
const TITLE_H: u32 = 34;
const RULE_H: u32 = 12;
const MARGIN: u32 = 20;

/// How a panel is drawn: the scale of its pixels, and its spacing before
/// scaling.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Look {
    /// Pixels of the picture for one before scaling; need not be whole.
    scale: f32,
    /// Around the rows, and between the panel's sides and its text.
    margin: u32,
    /// A plain row's height.
    row: u32,
    /// A line around the panel.
    border: bool,
}

impl Look {
    /// The settings menu's, at a whole scale.
    fn menu(scale: u32) -> Look {
        Look { scale: scale as f32, margin: MARGIN, row: ROW_H, border: true }
    }

    /// The corner panel's: clean padding with subtle 1px border & top accent stripe.
    fn corner(scale: f32) -> Look {
        Look { scale, margin: 14, row: 23, border: true }
    }

    /// A length before scaling, in the picture's pixels.
    fn px(&self, v: u32) -> u32 {
        (v as f32 * self.scale).round() as u32
    }
}

const MARK: [u8; 3] = [248, 250, 252];

fn mix_rgb(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    std::array::from_fn(|i| {
        (f32::from(a[i]) + (f32::from(b[i]) - f32::from(a[i])) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    })
}

/// Dynamic obsidian card palette derived from the active `panels::colour()` theme.
struct Palette {
    background: [u8; 3],
    border: [u8; 3],
    accent: [u8; 3],
    title_band: [u8; 3],
    selected_band: [u8; 3],
    rule: [u8; 3],
    track: [u8; 3],
}

impl Palette {
    fn active() -> Self {
        let theme = panels::colour();
        let accent = theme.accent;
        // Ground the card in rich obsidian while preserving a subtle tint of the active theme.
        let tl = theme.background[0];
        let background = [
            ((tl[0] * 0.22) + 8.0).round().clamp(6.0, 24.0) as u8,
            ((tl[1] * 0.22) + 10.0).round().clamp(6.0, 24.0) as u8,
            ((tl[2] * 0.22) + 14.0).round().clamp(8.0, 30.0) as u8,
        ];
        Self {
            background,
            border: mix_rgb(background, accent, 0.34),
            accent,
            title_band: mix_rgb(background, [255, 255, 255], 0.05),
            selected_band: mix_rgb(background, accent, 0.18),
            rule: mix_rgb(background, [255, 255, 255], 0.11),
            track: mix_rgb(background, [255, 255, 255], 0.04),
        }
    }

    fn tone(&self, tone: Tone) -> [u8; 3] {
        match tone {
            Tone::Heading => [248, 250, 252],
            Tone::Text => [226, 232, 240],
            Tone::Dim => [148, 163, 184],
            Tone::Value => self.accent,
            Tone::Fixed => [251, 191, 36],
            Tone::Now => [52, 211, 153],
            Tone::Later => [245, 158, 11],
            Tone::Rgb(colour) => colour,
        }
    }
}

fn row_height(band: &Band, look: &Look) -> u32 {
    match band {
        Band::Title => TITLE_H,
        Band::Rule => RULE_H,
        Band::Bars(_) | Band::Head => 2 * look.row,
        Band::Meter { thick, .. } => u32::from(*thick) + 3,
        Band::Plain | Band::Selected => look.row,
    }
}

/// Where the first row starts before scaling: a title row against the
/// border, any other a margin below it.
fn top(panel: &Panel, look: &Look) -> u32 {
    if panel.rows.first().is_some_and(|r| r.band == Band::Title) { 1 } else { look.margin }
}

/// The panel's size in pixels before scaling.
fn size(panel: &Panel, look: &Look) -> (u32, u32) {
    let width = 2 * look.margin + u32::from(panel.columns) * CELL_W;
    let height = top(panel, look) + look.margin + panel.rows.iter().map(|r| row_height(&r.band, look)).sum::<u32>();
    (width, height)
}

/// The largest whole scale at which the menu's panel fits the output, from
/// one for each 1080 rows of it; 0 if it does not fit at 1.
fn scale(panel: &Panel, width: u32, height: u32) -> u32 {
    let (w, h) = size(panel, &Look::menu(1));
    let mut s = (height / 1080).max(1);
    while s > 0 && (w * s > width || h * s > height) {
        s -= 1;
    }
    s
}

/// A panel drawn: `width` x `height` pixels, RGB, rows top to bottom.
pub(crate) struct Picture {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pixels: Vec<[u8; 3]>,
    /// A painted picture's own pixels with their alpha: blended over the
    /// frame where the pass for it can be made (`blend`).
    pub(crate) rgba: Option<std::sync::Arc<[[u8; 4]]>>,
    /// Horizontally centered along top/bottom edge instead of a corner.
    pub(crate) centered_x: bool,
}

/// Draws `panel` as `look` has it. An edge is its place before scaling
/// times the look's scale, rounded to a pixel. A glyph's pixels are laid
/// over the picture by how much of each of the picture's they cover, so
/// text keeps its shape at a scale that is not whole; at a whole scale
/// every pixel is covered wholly or not at all.
fn raster(panel: &Panel, look: Look) -> Picture {
    let pal = Palette::active();
    let (w, h) = size(panel, &look);
    let px = |v: u32| look.px(v);
    let (width, height) = (px(w).max(1), px(h).max(1));
    let one = px(1).max(1);
    let stripe = px(2).max(2);
    let mut pixels = vec![pal.background; (width * height) as usize];
    let mut fill = |x0: u32, y0: u32, x1: u32, y1: u32, colour: [u8; 3]| {
        let (x0, x1) = (x0.min(width), x1.min(width));
        for y in y0..y1.min(height) {
            let row = (y * width) as usize;
            if x0 < x1 {
                pixels[row + x0 as usize..row + x1 as usize].fill(colour);
            }
        }
    };
    if look.border {
        fill(0, 0, width, one, pal.border);
        fill(0, height - one, width, height, pal.border);
        fill(0, 0, one, height, pal.border);
        fill(width - one, 0, width, height, pal.border);
        // Crisp top 2px theme accent stripe across the card header.
        fill(0, 0, width, stripe, pal.accent);
    }
    let mut y = top(panel, &look);
    // Text, drawn once the bands are down: column, top before scaling, the
    // glyphs' size (1, or 2 for a head row's first span), text, colour.
    let mut texts: Vec<(u32, u32, u32, &str, [u8; 3])> = Vec::new();
    for row in &panel.rows {
        let rh = row_height(&row.band, &look);
        let (y0, y1) = (px(y), px(y + rh));
        match &row.band {
            Band::Title => {
                fill(one, y0.max(stripe), width - one, y1, pal.title_band);
                fill(one, y1.saturating_sub(one), width - one, y1, pal.border);
            }
            Band::Selected => {
                let x0 = px(look.margin / 2);
                let x1 = width.saturating_sub(px(look.margin / 2));
                fill(x0, y0, x1, y1, pal.selected_band);
                // Crisp 3px left accent indicator bar on the active row.
                fill(x0, y0, x0 + px(3).max(2), y1, pal.accent);
            }
            Band::Rule => {
                let line = px(y + rh / 2);
                fill(px(look.margin), line, width - px(look.margin), line + one, pal.rule);
            }
            Band::Bars(bars) => {
                // A subtle dark graph track, baseline, and accent/hitch bars in slots of three.
                let (left, right) = (look.margin, w - look.margin);
                let base = y + rh - 1;
                fill(px(left), y0, px(right), px(base), pal.track);
                fill(px(left), px(base), px(right), y1, pal.rule);
                let shown = bars.len().min(((right - left) / 3) as usize);
                let mut x = right - shown as u32 * 3;
                for &(tall, tone_of) in &bars[bars.len() - shown..] {
                    let bar = (u32::from(tall) * (rh - 2) / 255).max(u32::from(tall > 0));
                    fill(px(x), px(base - bar), px(x + 2), px(base), pal.tone(tone_of));
                    x += 3;
                }
                y += rh;
                continue;
            }
            Band::Meter { parts, mark, thick } => {
                let (left, right) = (px(look.margin), px(w - look.margin));
                let (top, bottom) = (px(y + 1), px(y + 1 + u32::from(*thick)));
                let bottom = bottom.max(top + 1);
                fill(left, top, right, bottom, pal.rule);
                let along = |at: u64| left + (at * u64::from(right - left) / u64::from(u16::MAX)) as u32;
                let mut at = 0u64;
                for &(len, colour) in parts {
                    let next = (at + u64::from(len)).min(u64::from(u16::MAX));
                    fill(along(at), top, along(next), bottom, colour);
                    at = next;
                }
                if let Some(mark) = mark {
                    let x = along(u64::from(*mark)).min(right - one);
                    fill(x, y0, x + one, y1, MARK);
                }
                y += rh;
                continue;
            }
            Band::Plain | Band::Head => {}
        }
        // Glyphs sit in the middle of their row. In a head row the first
        // span's are twice the size and the others stand on its baseline (a
        // glyph's is 14 of its 18 rows down).
        let head = row.band == Band::Head;
        let first = y + rh.saturating_sub(GLYPH_H * if head { 2 } else { 1 }) / 2;
        for (n, span) in row.spans.iter().enumerate() {
            let (big, at) = match (head, n) {
                (true, 0) => (2, first),
                (true, _) => (1, first + 14),
                (false, _) => (1, first),
            };
            texts.push((u32::from(span.column), at, big, span.text.as_str(), pal.tone(span.tone)));
        }
        y += rh;
    }
    let is_zh_tw = larp_core::i18n::language() == "zh-TW";
    for (column, top, big, text, colour) in texts {
        let mut col = column;
        for c in text.chars() {
            let cw = larp_core::i18n::char_width(c) as u32 * big;
            if col + cw > u32::from(panel.columns) {
                break;
            }
            if c == ' ' {
                col += cw;
                continue;
            }
            if c.is_ascii() {
                let glyph = font::glyph(c);
                let left = look.margin + col * CELL_W + big;
                // The picture's pixels for one of the glyph's.
                let k = look.scale * big as f32;
                let (x0, y0) = (px(left), px(top));
                let x1 = px(left + glyph[0].len() as u32 * big).min(width);
                let y1 = px(top + GLYPH_H * big).min(height);
                for y in y0..y1 {
                    let (v0, v1) = ((y - y0) as f32 / k, (y + 1 - y0) as f32 / k);
                    for x in x0..x1 {
                        let (u0, u1) = ((x - x0) as f32 / k, (x + 1 - x0) as f32 / k);
                        let mut cover = 0.0f32;
                        for gy in (v0 as usize)..glyph.len().min(v1.ceil() as usize) {
                            let tall = v1.min(gy as f32 + 1.0) - v0.max(gy as f32);
                            for gx in (u0 as usize)..glyph[gy].len().min(u1.ceil() as usize) {
                                if glyph[gy][gx] {
                                    cover += tall * (u1.min(gx as f32 + 1.0) - u0.max(gx as f32));
                                }
                            }
                        }
                        let cover = (cover / ((u1 - u0) * (v1 - v0))).clamp(0.0, 1.0);
                        if cover > 0.0 {
                            let at = (y * width + x) as usize;
                            let under = pixels[at];
                            pixels[at] = std::array::from_fn(|n| {
                                (f32::from(under[n]) + (f32::from(colour[n]) - f32::from(under[n])) * cover).round() as u8
                            });
                        }
                    }
                }
            } else {
                let left = look.margin + col * CELL_W;
                let (x0, y0) = (px(left), px(top));
                let cell_w_px = px(cw * CELL_W).max(1);
                let cell_h_px = px(GLYPH_H * big).max(1);
                if let Some(mask) = font::rasterize_unicode(c, cell_w_px, cell_h_px, is_zh_tw) {
                    let x1 = (x0 + cell_w_px).min(width);
                    let y1 = (y0 + cell_h_px).min(height);
                    for y in y0..y1 {
                        let my = (y - y0) as usize;
                        for x in x0..x1 {
                            let mx = (x - x0) as usize;
                            let alpha = mask[my * cell_w_px as usize + mx];
                            if alpha > 0 {
                                let cover = f32::from(alpha) / 255.0;
                                let at = (y * width + x) as usize;
                                let under = pixels[at];
                                pixels[at] = std::array::from_fn(|n| {
                                    (f32::from(under[n]) + (f32::from(colour[n]) - f32::from(under[n])) * cover).round()
                                        as u8
                                });
                            }
                        }
                    }
                }
            }
            col += cw;
        }
    }
    Picture {
        width,
        height,
        pixels,
        rgba: None,
        centered_x: false,
    }
}

/// How a back buffer's texel is laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Texel {
    Rgba8,
    Bgra8,
    Rgb10a2,
    /// Four half floats; the colours are made linear.
    Rgba16f,
}

impl Texel {
    pub(crate) fn bytes(self) -> usize {
        if self == Texel::Rgba16f { 8 } else { 4 }
    }
}

/// An f32 in [0, 1] as an IEEE half (normal values and zero only).
fn half(v: f32) -> u16 {
    if v <= 0.0 {
        return 0;
    }
    let bits = v.to_bits();
    let exp = ((bits >> 23) & 0xFF) as i32 - 127 + 15;
    if exp <= 0 {
        return 0;
    }
    ((exp as u16) << 10) | ((bits >> 13) & 0x3FF) as u16
}

/// Writes `picture` into `to`, rows `pitch` bytes apart, as `texel`s.
/// The colours are display values: stored as they are in the eight- and
/// ten-bit formats (which the title's frame fills with display values),
/// made linear for the float one.
///
/// # Safety
/// `to` must be writable for `pitch * picture.height` bytes, and `pitch`
/// at least `picture.width * texel.bytes()`.
pub(crate) unsafe fn encode(picture: &Picture, texel: Texel, to: *mut u8, pitch: usize) {
    let linear = |v: u8| {
        let c = f32::from(v) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    for y in 0..picture.height as usize {
        let row = &picture.pixels[y * picture.width as usize..(y + 1) * picture.width as usize];
        // SAFETY: inside the caller's rows.
        let out = unsafe { to.add(y * pitch) };
        for (x, &[r, g, b]) in row.iter().enumerate() {
            // SAFETY: as above; `x` is below the width.
            unsafe {
                match texel {
                    Texel::Rgba8 => out
                        .add(4 * x)
                        .cast::<[u8; 4]>()
                        .write_unaligned([r, g, b, 255]),
                    Texel::Bgra8 => out
                        .add(4 * x)
                        .cast::<[u8; 4]>()
                        .write_unaligned([b, g, r, 255]),
                    Texel::Rgb10a2 => {
                        let ten = |v: u8| u32::from(v) * 1023 / 255;
                        let v = ten(r) | ten(g) << 10 | ten(b) << 20 | 3 << 30;
                        out.add(4 * x).cast::<u32>().write_unaligned(v);
                    }
                    Texel::Rgba16f => {
                        let v = [half(linear(r)), half(linear(g)), half(linear(b)), half(1.0)];
                        out.add(8 * x).cast::<[u16; 4]>().write_unaligned(v);
                    }
                }
            }
        }
    }
}

/// The panel to draw at `place`: its number, its picture and the look it
/// was drawn with (`look_of` gives it, or none if the panel does not fit),
/// unless it is the one numbered `drawn`. Drawn outside the place's lock,
/// which [`show`] takes.
fn picture(
    place: Place,
    drawn: u64,
    output: (u32, u32),
    squeeze_by: (f32, f32),
    draw: impl FnOnce(&Panel) -> Option<(Picture, u32)>,
) -> Option<(u64, Picture, u32)> {
    let (number, panel) = {
        let panel = SLOTS[place as usize].panel.lock().unwrap_or_else(|e| e.into_inner());
        let (number, panel) = panel.as_ref()?;
        if *number == drawn {
            return None;
        }
        (*number, panel.clone())
    };
    match panel {
        Content::Panel(panel) => {
            let (picture, inset) = draw(&panel)?;
            Some((number, picture, inset))
        }
        Content::Painted(paint) => {
            let strip = paint(output.0, output.1)?;
            let (width, height) = (strip.width, strip.height);
            if width == 0 || height == 0 || strip.pixels.len() != (width * height) as usize {
                return None;
            }
            let picture = Picture {
                width,
                height,
                pixels: Vec::new(),
                rgba: Some(std::sync::Arc::clone(&strip.pixels)),
                centered_x: strip.centered_x,
            };
            Some((number, squeeze(picture, squeeze_by.0, squeeze_by.1), 0))
        }
    }
}

/// `picture` made `fx` as wide and `fy` as high, each pixel the mean of what it covers:
/// the window stretches the swap chain's buffer to another shape (a monitor wider than
/// 16:9), and the title's picture is drawn narrower to make up for it
/// (`planes::aspect_viewport`); so is a panel, or the window would stretch it.
fn squeeze(picture: Picture, fx: f32, fy: f32) -> Picture {
    let (w, h) = (picture.width as usize, picture.height as usize);
    let nw = ((w as f32 * fx).round() as usize).clamp(1, w.max(1));
    let nh = ((h as f32 * fy).round() as usize).clamp(1, h.max(1));
    if nw == w && nh == h {
        return picture;
    }
    // Each of `to` taking the mean of the `from` it covers, along one axis.
    fn weights(from: usize, to: usize) -> Vec<Vec<(usize, f32)>> {
        let step = from as f32 / to as f32;
        (0..to)
            .map(|i| {
                let (a, b) = (i as f32 * step, (i + 1) as f32 * step);
                (a.floor() as usize..(b.ceil() as usize).min(from))
                    .map(|j| (j, ((j + 1) as f32).min(b) - (j as f32).max(a)))
                    .filter(|&(_, wt)| wt > 0.0)
                    .map(|(j, wt)| (j, wt / step))
                    .collect()
            })
            .collect()
    }
    // The pixels of `N` channels, `w` x `h`, made `nw` x `nh`.
    fn resample<const N: usize>(from: &[[u8; N]], (w, h): (usize, usize), (nw, nh): (usize, usize)) -> Vec<[u8; N]> {
        let (wx, wy) = (weights(w, nw), weights(h, nh));
        let mut across = vec![[0f32; N]; nw * h];
        for y in 0..h {
            for (x, taps) in wx.iter().enumerate() {
                let mut sum = [0f32; N];
                for &(j, wt) in taps {
                    let p = from[y * w + j];
                    for n in 0..N {
                        sum[n] += f32::from(p[n]) * wt;
                    }
                }
                across[y * nw + x] = sum;
            }
        }
        let mut pixels = vec![[0u8; N]; nw * nh];
        for (y, taps) in wy.iter().enumerate() {
            for x in 0..nw {
                let mut sum = [0f32; N];
                for &(j, wt) in taps {
                    let p = across[j * nw + x];
                    for n in 0..N {
                        sum[n] += p[n] * wt;
                    }
                }
                pixels[y * nw + x] = sum.map(|v| v.round().clamp(0.0, 255.0) as u8);
            }
        }
        pixels
    }
    let rgba: Option<std::sync::Arc<[[u8; 4]]>> =
        picture.rgba.as_deref().map(|p| resample(p, (w, h), (nw, nh)).into());
    let pixels = match &rgba {
        Some(_) => Vec::new(),
        None => resample(&picture.pixels, (w, h), (nw, nh)),
    };
    Picture { width: nw as u32, height: nh as u32, pixels, rgba, centered_x: picture.centered_x }
}

/// How much narrower (or lower) a panel is drawn on an output `width` x `height`, so that
/// the window's stretch gives it back its shape, in 4096ths: `(4096, 4096)` when the
/// window has the buffer's shape.
fn squeeze_of(width: u32, height: u32) -> (u32, u32) {
    match crate::planes::aspect_viewport([width, height]) {
        Some(vp) if width > 0 && height > 0 => (
            ((vp.Width / width as f32) * 4096.0).round().clamp(256.0, 4096.0) as u32,
            ((vp.Height / height as f32) * 4096.0).round().clamp(256.0, 4096.0) as u32,
        ),
        _ => (4096, 4096),
    }
}

pub(crate) use copy::record;

/// A painted picture blended over the back buffer by each pixel's alpha:
/// one triangle whose pixel shader reads the picture from an upload
/// buffer (after Darner's see-through pass, host/overlay.rs).
mod blend {
    use std::sync::{Mutex, OnceLock};

    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::core::s;

    use crate::host::{Host, transition};

    const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=8, b0), SRV(t0)"
cbuffer Set : register(b0) { uint left; uint top; uint pitch; uint linear_light; uint wide; uint high; uint pq; float paper_white; };
ByteAddressBuffer picture : register(t0);
static const float PQ_M1 = 0.1593017578125, PQ_M2 = 78.84375;
static const float PQ_C1 = 0.8359375, PQ_C2 = 18.8515625, PQ_C3 = 18.6875;
static const float3x3 BT709_TO_BT2020 = {
    0.6274039, 0.3292830, 0.0433131,
    0.0690973, 0.9195404, 0.0113623,
    0.0163914, 0.0880133, 0.8955953,
};
[RootSignature(RS)]
float4 corner(uint i : SV_VertexID) : SV_Position {
    return float4(float(i & 1) * 4.0 - 1.0, float(i >> 1) * 4.0 - 1.0, 0.0, 1.0);
}
[RootSignature(RS)]
float4 shade(float4 at : SV_Position) : SV_Target {
    // Kept inside the picture: helper lanes past its edge must not read
    // outside the buffer (a root view has no bounds check).
    uint2 p = uint2(clamp(int2(at.xy) - int2(left, top), int2(0, 0), int2(wide, high) - 1));
    uint word = picture.Load(p.y * pitch + p.x * 4);
    float4 c = float4(word & 255, (word >> 8) & 255, (word >> 16) & 255, word >> 24) / 255.0;
    if (linear_light != 0) {
        float3 lo = c.rgb / 12.92;
        float3 hi = pow((c.rgb + 0.055) / 1.055, 2.4);
        c.rgb = lerp(hi, lo, step(c.rgb, 0.04045));
    }
    if (pq != 0) {
        c.rgb = mul(BT709_TO_BT2020, pow(c.rgb, 2.2)) * (paper_white / 10000.0);
        float3 q = pow(saturate(c.rgb), PQ_M1);
        c.rgb = pow((PQ_C1 + PQ_C2 * q) / (1 + PQ_C3 * q), PQ_M2);
    }
    return c;
}
"#;

    struct Pass {
        root: ID3D12RootSignature,
        vs: Vec<u8>,
        ps: Vec<u8>,
        made: Mutex<Vec<(i32, Option<ID3D12PipelineState>)>>,
    }
    // SAFETY: D3D12 objects are free-threaded.
    unsafe impl Send for Pass {}
    // SAFETY: as above.
    unsafe impl Sync for Pass {}

    fn pass(host: &Host) -> Option<&'static Pass> {
        static PASS: OnceLock<Option<Pass>> = OnceLock::new();
        PASS.get_or_init(|| {
            let made = || -> windows::core::Result<Pass> {
                let vs = crate::host::compile(SOURCE, s!("corner"), s!("vs_5_1"))?;
                let ps = crate::host::compile(SOURCE, s!("shade"), s!("ps_5_1"))?;
                // SAFETY: the root signature is inside the pixel shader.
                let root: ID3D12RootSignature = unsafe { crate::root::make_host(&host.device, &ps[..])? };
                Ok(Pass { root, vs, ps, made: Mutex::default() })
            };
            made().inspect_err(|e| tracing::warn!(error = %e, "overlay: no blend pass, the menu is drawn solid")).ok()
        })
        .as_ref()
    }

    fn pipeline(host: &Host, pass: &Pass, format: DXGI_FORMAT) -> Option<ID3D12PipelineState> {
        let mut made = pass.made.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, p)) = made.iter().find(|m| m.0 == format.0) {
            return p.clone();
        }
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() };
        let mut blend = D3D12_BLEND_DESC::default();
        blend.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D12_BLEND_SRC_ALPHA,
            DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ZERO,
            DestBlendAlpha: D3D12_BLEND_ONE,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            RenderTargetWriteMask: 0x7,
            ..Default::default()
        };
        let mut formats = [DXGI_FORMAT(0); 8];
        formats[0] = format;
        // SAFETY: the description points at live data and never releases its pointer.
        let p = unsafe {
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&pass.root),
                VS: code(&pass.vs[..]),
                PS: code(&pass.ps[..]),
                BlendState: blend,
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                RTVFormats: formats,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            host.device.CreateGraphicsPipelineState::<ID3D12PipelineState>(&desc)
        }
        .inspect_err(|e| tracing::warn!(error = %e, format = format.0, "overlay: no blend pipeline for this format"))
        .ok();
        made.push((format.0, p.clone()));
        p
    }

    fn takes(format: DXGI_FORMAT) -> bool {
        [DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT]
            .contains(&format)
    }

    /// Whether a picture can be blended over a back buffer of `format`.
    pub(super) fn ready(host: &Host, format: DXGI_FORMAT) -> bool {
        takes(format) && pass(host).is_some_and(|p| pipeline(host, p, format).is_some())
    }

    /// Prepares `(root_signature, pipeline_state)` for `format` off the submit thread
    /// (called by the HUD worker so the record path never locks `pass.made`).
    pub(super) fn prepare_pipeline(
        host: &Host,
        format: DXGI_FORMAT,
    ) -> Option<(ID3D12RootSignature, ID3D12PipelineState)> {
        if !takes(format) {
            return None;
        }
        let pass = pass(host)?;
        let pso = pipeline(host, pass, format)?;
        Some((pass.root.clone(), pso))
    }

    /// Lock-free draw body using a worker-prepared root signature and PSO.
    /// Never acquires any mutex; uses the caller thread's local RTV slot.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_prepared(
        host: &Host,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        format: DXGI_FORMAT,
        (width, height): (u32, u32),
        root: &ID3D12RootSignature,
        pipeline: &ID3D12PipelineState,
        picture: &ID3D12Resource,
        pitch: u32,
        at: (u32, u32),
        size: (u32, u32),
    ) -> bool {
        if !takes(format) || at.0 >= width || at.1 >= height {
            return false;
        }
        let rtv = host.rtv(0, Some(back), None);
        let linear = u32::from(format == DXGI_FORMAT_R16G16B16A16_FLOAT);
        let pq = u32::from(format == DXGI_FORMAT_R10G10B10A2_UNORM && crate::hdr::hdr_active());
        let words = [at.0, at.1, pitch, linear, size.0.max(1), size.1.max(1), pq, crate::hdr::paper_white().to_bits()];
        let rect = RECT {
            left: at.0 as i32,
            top: at.1 as i32,
            right: (at.0 + size.0).min(width) as i32,
            bottom: (at.1 + size.1).min(height) as i32,
        };
        // SAFETY: an open list; live resources; root signature and PSO are owned by ReadyHud / Pass.
        unsafe {
            list.ResourceBarrier(&[transition(back, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
            list.SetGraphicsRootSignature(root);
            list.SetPipelineState(pipeline);
            list.SetGraphicsRoot32BitConstants(0, words.len() as u32, words.as_ptr().cast(), 0);
            list.SetGraphicsRootShaderResourceView(1, picture.GetGPUVirtualAddress());
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.RSSetViewports(&[D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: width as f32,
                Height: height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]);
            list.RSSetScissorRects(&[rect]);
            list.IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4));
            list.DrawInstanced(3, 1, 0, 0);
            list.ResourceBarrier(&[transition(back, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_DEST)]);
        }
        true
    }

    /// Records `picture` (RGBA rows `pitch` bytes apart, `size` pixels)
    /// blended over `back` (a copy destination, left so) at `at`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw(
        host: &Host,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        format: DXGI_FORMAT,
        (width, height): (u32, u32),
        picture: &ID3D12Resource,
        pitch: u32,
        at: (u32, u32),
        size: (u32, u32),
    ) -> bool {
        let Some((root, pipeline)) = prepare_pipeline(host, format) else {
            return false;
        };
        draw_prepared(host, list, back, format, (width, height), &root, &pipeline, picture, pitch, at, size)
    }
}

/// The copy of the drawn panel into the back buffer (D3D12).
pub(super) mod copy {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    use super::{
        Look, PaintedStrip, Panel, Picture, Place, SLOTS, Texel, encode, panels, perf, picture,
        raster, scale, size, squeeze, squeeze_of,
    };

    /// Zero-dependency lock-free atomic ownership slot around `AtomicPtr<T>`.
    /// Replaces `crossbeam-utils::AtomicCell` with zero extra Cargo dependencies.
    /// `T: Send` is required at the type boundary so non-`Send` values (e.g. `Rc<()>`)
    /// cannot cross threads through safe swaps.
    pub(super) struct ReadySlot<T: Send>(AtomicPtr<T>);

    // SAFETY: `ReadySlot<T>` transfers unique `Box<T>` ownership via atomic swap and requires `T: Send`.
    unsafe impl<T: Send> Send for ReadySlot<T> {}
    // SAFETY: concurrent swaps only exchange unique `Box<T>` ownership across threads (`T: Send`).
    unsafe impl<T: Send> Sync for ReadySlot<T> {}

    impl<T: Send> ReadySlot<T> {
        pub(super) const fn empty() -> Self {
            Self(AtomicPtr::new(std::ptr::null_mut()))
        }

        #[inline]
        pub(super) fn is_empty(&self) -> bool {
            self.0.load(Ordering::Acquire).is_null()
        }

        #[inline]
        pub(super) fn swap(&self, next: Option<Box<T>>) -> Option<Box<T>> {
            let raw = next.map_or(std::ptr::null_mut(), Box::into_raw);
            let prev = self.0.swap(raw, Ordering::AcqRel);
            if prev.is_null() {
                None
            } else {
                // SAFETY: every non-null pointer stored in `ReadySlot` came from
                // `Box::into_raw` and is uniquely reclaimed by this atomic swap.
                Some(unsafe { Box::from_raw(prev) })
            }
        }

        #[inline]
        pub(super) fn take(&self) -> Option<Box<T>> {
            self.swap(None)
        }

        #[inline]
        pub(super) fn drain(&self) {
            drop(self.take());
        }
    }

    impl<T: Send> Drop for ReadySlot<T> {
        fn drop(&mut self) {
            let prev = *self.0.get_mut();
            if !prev.is_null() {
                // SAFETY: `&mut self` guarantees exclusive access; `prev` came from `Box::into_raw`.
                drop(unsafe { Box::from_raw(prev) });
            }
        }
    }

    /// 3-slot (`next`, `current`, `retired`) + `recording` non-blocking handoff mailbox.
    /// - Worker reclaims `retired`, swaps `next` (dropping any displaced pending item itself).
    /// - Recorder claims `recording` with one CAS, takes `current`, promotes `next` only when
    ///   `retired.is_empty()`, moves previous `current` into `retired` without dropping, and
    ///   restores `current` via RAII guard before releasing `recording`.
    pub(super) struct Mailbox<T: Send> {
        next: ReadySlot<T>,
        current: ReadySlot<T>,
        retired: ReadySlot<T>,
        recording: AtomicBool,
    }

    impl<T: Send> Mailbox<T> {
        pub(super) const fn new() -> Self {
            Self {
                next: ReadySlot::empty(),
                current: ReadySlot::empty(),
                retired: ReadySlot::empty(),
                recording: AtomicBool::new(false),
            }
        }

        /// Worker-side reclamation of retired payloads.
        #[inline]
        pub(super) fn reclaim(&self) {
            self.retired.drain();
        }

        /// Worker-side non-blocking publication: reclaims retired, installs `item` in `next`,
        /// and drops any displaced pending item on the worker thread.
        #[inline]
        pub(super) fn publish(&self, item: Option<Box<T>>) {
            self.retired.drain();
            drop(self.next.swap(item));
        }

        /// Worker-side non-blocking inactive reclamation: when HUD and Bench are both off,
        /// takes the `recording` CAS, rechecks `still_inactive()`, moves stale `next`,
        /// `current`, and `retired` out under the claim, and drops them on the worker thread
        /// after releasing `recording` (never dropping GPU resources on the submit thread and
        /// never touching in-flight list holds).
        pub(super) fn clear_if_inactive(&self, still_inactive: impl FnOnce() -> bool) -> bool {
            self.retired.drain();
            if self
                .recording
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                return false;
            }
            struct ClaimGuard<'a, T: Send>(&'a Mailbox<T>);
            impl<T: Send> Drop for ClaimGuard<'_, T> {
                fn drop(&mut self) {
                    self.0.recording.store(false, Ordering::Release);
                }
            }
            let guard = ClaimGuard(self);
            if !still_inactive() {
                return false;
            }
            let old_next = self.next.take();
            let old_cur = self.current.take();
            let old_ret = self.retired.take();
            drop(guard);
            drop(old_next);
            drop(old_cur);
            drop(old_ret);
            true
        }

        /// Drains all slots after recording stops (shutdown / tests).
        #[cfg_attr(not(test), allow(dead_code))]
        pub(super) fn drain_all(&self) {
            self.retired.drain();
            self.next.drain();
            self.current.drain();
        }

        /// Recorder-side non-blocking borrow of the latest ready item.
        /// Never allocates, never drops `T`, and never blocks on contention.
        pub(super) fn with_current<R>(&self, f: impl FnOnce(Option<&T>) -> R) -> Option<R> {
            if self
                .recording
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                return None;
            }
            struct RecordGuard<'a, T: Send> {
                mailbox: &'a Mailbox<T>,
                current: Option<Box<T>>,
            }
            impl<T: Send> Drop for RecordGuard<'_, T> {
                fn drop(&mut self) {
                    let prev = self.mailbox.current.swap(self.current.take());
                    debug_assert!(prev.is_none());
                    self.mailbox.recording.store(false, Ordering::Release);
                }
            }
            let mut guard = RecordGuard {
                mailbox: self,
                current: self.current.take(),
            };
            if self.retired.is_empty()
                && !self.next.is_empty()
                && let Some(fresh) = self.next.take()
            {
                if let Some(old) = guard.current.replace(fresh) {
                    let displaced = self.retired.swap(Some(old));
                    debug_assert!(displaced.is_none());
                }
            }
            Some(f(guard.current.as_deref()))
        }
    }

    /// Prepared GPU upload buffer + footprint for one painted strip (F9 or Bench).
    #[derive(Clone)]
    pub(super) struct ReadyStrip {
        pub(super) upload: ID3D12Resource,
        pub(super) footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        #[allow(dead_code)]
        pub(super) at: (u32, u32),
        pub(super) centered_x: bool,
        pub(super) is_blend: bool,
    }
    // SAFETY: D3D12 resources are free-threaded COM interfaces.
    unsafe impl Send for ReadyStrip {}
    // SAFETY: as above.
    unsafe impl Sync for ReadyStrip {}

    /// Immutable worker-prepared HUD pair for one target key `(W, H, format, squeeze)`.
    pub(super) struct ReadyHud {
        pub(super) output: (u32, u32, i32, (u32, u32)),
        pub(super) toggles: u32,
        pub(super) style: u64,
        pub(super) bench_epoch: u64,
        pub(super) gap: u32,
        pub(super) blend: Option<(ID3D12RootSignature, ID3D12PipelineState)>,
        pub(super) corner: Option<ReadyStrip>,
        pub(super) bench: Option<ReadyStrip>,
    }
    // SAFETY: D3D12 objects are free-threaded COM interfaces.
    unsafe impl Send for ReadyHud {}
    // SAFETY: as above.
    unsafe impl Sync for ReadyHud {}

    // Compile-time lock-freedom check for the atomic pointer mailbox.
    const _: () = assert!(size_of::<AtomicPtr<ReadyHud>>() == size_of::<*mut ReadyHud>());

    /// Maximum distinct concurrent swap-chain / FG target keys tracked simultaneously.
    pub(super) const TARGET_SLOTS: usize = 4;
    const TARGET_ACTIVE_MS: u64 = 5_000;

    /// One target key entry with odd/even CAS sequence publication + dedicated mailbox.
    struct TargetSlot {
        seq: AtomicU64,
        fields: [AtomicU32; 5],
        last_seen_ms: AtomicU64,
        mailbox: Mailbox<ReadyHud>,
    }

    impl TargetSlot {
        const fn new() -> Self {
            Self {
                seq: AtomicU64::new(0),
                fields: [const { AtomicU32::new(0) }; 5],
                last_seen_ms: AtomicU64::new(0),
                mailbox: Mailbox::new(),
            }
        }

        fn read_key(&self) -> Option<((u32, u32, i32, (u32, u32)), u64)> {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 == 0 || (s1 & 1) != 0 {
                return None;
            }
            let w = self.fields[0].load(Ordering::Relaxed);
            let h = self.fields[1].load(Ordering::Relaxed);
            let fmt = self.fields[2].load(Ordering::Relaxed) as i32;
            let sq_x = self.fields[3].load(Ordering::Relaxed);
            let sq_y = self.fields[4].load(Ordering::Relaxed);
            let seen = self.last_seen_ms.load(Ordering::Relaxed);
            std::sync::atomic::fence(Ordering::Acquire);
            let s2 = self.seq.load(Ordering::Acquire);
            if s1 != s2 || w == 0 || h == 0 {
                return None;
            }
            Some(((w, h, fmt, (sq_x, sq_y)), seen))
        }

        fn try_write_key(&self, key: (u32, u32, i32, (u32, u32)), now_ms: u64) -> bool {
            let s = self.seq.load(Ordering::Acquire);
            if s & 1 != 0 {
                return false;
            }
            let odd = s.wrapping_add(1);
            if self
                .seq
                .compare_exchange(s, odd, Ordering::AcqRel, Ordering::Relaxed)
                .is_err()
            {
                return false;
            }
            self.fields[0].store(key.0, Ordering::Relaxed);
            self.fields[1].store(key.1, Ordering::Relaxed);
            self.fields[2].store(key.2 as u32, Ordering::Relaxed);
            self.fields[3].store(key.3.0, Ordering::Relaxed);
            self.fields[4].store(key.3.1, Ordering::Relaxed);
            self.last_seen_ms.store(now_ms, Ordering::Relaxed);
            self.seq.store(odd.wrapping_add(1), Ordering::Release);
            true
        }
    }

    static TARGETS: [TargetSlot; TARGET_SLOTS] = [const { TargetSlot::new() }; TARGET_SLOTS];

    /// Publishes an actual record target `(W, H, format, squeeze)` lock-free before looking
    /// for ready HUD data. Returns `(slot_idx, newly_registered)`.
    fn register_target(key: (u32, u32, i32, (u32, u32)), now_ms: u64) -> Option<(usize, bool)> {
        if key.0 == 0 || key.1 == 0 {
            return None;
        }
        let mut empty_idx = None;
        let mut oldest_idx = 0usize;
        let mut oldest_ms = u64::MAX;
        for (i, slot) in TARGETS.iter().enumerate() {
            match slot.read_key() {
                Some((k, _seen)) if k == key => {
                    slot.last_seen_ms.store(now_ms, Ordering::Relaxed);
                    return Some((i, false));
                }
                Some((_, seen)) => {
                    if seen < oldest_ms {
                        oldest_ms = seen;
                        oldest_idx = i;
                    }
                }
                None => {
                    if empty_idx.is_none() {
                        empty_idx = Some(i);
                    }
                }
            }
        }
        let chosen = empty_idx.unwrap_or(oldest_idx);
        if TARGETS[chosen].try_write_key(key, now_ms) {
            Some((chosen, true))
        } else {
            None
        }
    }

    /// Returns recently active target slots for the shared HUD worker.
    pub(super) fn active_targets(now_ms: u64) -> Vec<(usize, (u32, u32, i32, (u32, u32)))> {
        let mut out = Vec::new();
        for (i, slot) in TARGETS.iter().enumerate() {
            if let Some((key, seen)) = slot.read_key()
                && now_ms.saturating_sub(seen) <= TARGET_ACTIVE_MS
            {
                out.push((i, key));
            }
        }
        out
    }

    /// Worker-side reclamation across all target mailboxes.
    pub(super) fn reclaim_mailboxes() {
        for slot in &TARGETS {
            slot.mailbox.reclaim();
        }
    }

    /// Worker-side inactive cleanup across all target mailboxes when both F9 and Bench are off.
    pub(super) fn clear_inactive_mailboxes(still_inactive: impl Fn() -> bool) {
        for slot in &TARGETS {
            let _ = slot.mailbox.clear_if_inactive(&still_inactive);
        }
    }

    /// Worker-side publication to target slot `slot_idx`.
    pub(super) fn publish_hud(slot_idx: usize, hud: ReadyHud) {
        if let Some(slot) = TARGETS.get(slot_idx) {
            slot.mailbox.publish(Some(Box::new(hud)));
        }
    }

    /// Worker-side preparation of one painted strip (applies aspect squeeze once, prepares
    /// blend RGBA upload buffer or aligned solid fallback upload buffer).
    pub(super) fn prepare_strip(
        host: &crate::host::Host,
        strip: &PaintedStrip,
        output: (u32, u32, i32, (u32, u32)),
        blend_ok: bool,
        is_bench: bool,
    ) -> Option<ReadyStrip> {
        let (width, height, fmt_raw, sq) = output;
        let format = DXGI_FORMAT(fmt_raw);
        let texel = texel(format)?;
        if strip.width == 0
            || strip.height == 0
            || strip.pixels.len() != (strip.width * strip.height) as usize
        {
            return None;
        }
        let (fx, fy) = (sq.0 as f32 / 4096.0, sq.1 as f32 / 4096.0);
        let pic = squeeze(
            Picture {
                width: strip.width,
                height: strip.height,
                pixels: Vec::new(),
                rgba: Some(std::sync::Arc::clone(&strip.pixels)),
                centered_x: strip.centered_x,
            },
            fx,
            fy,
        );
        if pic.width == 0 || pic.height == 0 || pic.width > width || pic.height > height {
            return None;
        }
        let at = if is_bench {
            panels::place_bench((pic.width, pic.height), (width, height), panels::bench_margin(height))
        } else if pic.centered_x {
            panels::place_bar((pic.width, pic.height), (width, height), 0)
        } else {
            panels::place((pic.width, pic.height), (width, height), panels::painted_margin(height))
        };

        if blend_ok
            && let Some(rgba) = pic.rgba.as_ref()
        {
            let pitch = u64::from(pic.width) * 4;
            let (upload, data) = host.upload_buffer(
                crate::hostmem::Pool::Upload,
                pitch * u64::from(pic.height),
            )?;
            // SAFETY: fresh mapped upload buffer sized for `rgba.len() * 4` bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(rgba.as_ptr().cast::<u8>(), data, rgba.len() * 4);
            }
            let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    Width: pic.width,
                    Height: pic.height,
                    Depth: 1,
                    RowPitch: pitch as u32,
                },
            };
            return Some(ReadyStrip {
                upload,
                footprint,
                at,
                centered_x: pic.centered_x,
                is_blend: true,
            });
        }

        // Solid copy fallback with aligned row pitch and identical rect.
        let mut solid = pic;
        if solid.pixels.is_empty()
            && let Some(rgba) = &solid.rgba
        {
            solid.pixels = rgba.iter().map(|&[r, g, b, _]| [r, g, b]).collect();
        }
        let pitch = (solid.width as u64 * texel.bytes() as u64)
            .next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT));
        let (upload, data) = host.upload_buffer(
            crate::hostmem::Pool::Upload,
            pitch * u64::from(solid.height),
        )?;
        let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: format,
                Width: solid.width,
                Height: solid.height,
                Depth: 1,
                RowPitch: pitch as u32,
            },
        };
        // SAFETY: fresh mapped upload buffer sized for `pitch * solid.height`.
        unsafe { encode(&solid, texel, data, pitch as usize) };
        Some(ReadyStrip {
            upload,
            footprint,
            at,
            centered_x: solid.centered_x,
            is_blend: false,
        })
    }

    /// A place's drawn panel (used for F10 `Middle` and `Top` banners).
    struct Drawn {
        output: (u32, u32, i32, (u32, u32)),
        buffer: Option<(ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)>,
        number: u64,
        inset: u32,
        blend: bool,
        centered_x: bool,
    }

    /// Between the corner's panel and the output's edges, before scaling.
    const CORNER_INSET: u32 = 16;

    fn corner_scale(back_height: u32) -> f32 {
        const AT_96_DPI: f32 = 0.75;
        let (dpi, client_height) = crate::host::shown_dpi().unwrap_or((96, back_height));
        let stretch = if client_height > 0 { back_height as f32 / client_height as f32 } else { 1.0 };
        let user = super::panels::scale();
        ((dpi as f32 / 96.0 * AT_96_DPI * stretch * user * 8.0).round() / 8.0).clamp(0.5, 4.0)
    }

    static DRAWN: [Mutex<Option<Drawn>>; 4] = [const { Mutex::new(None) }; 4];

    fn texel(format: DXGI_FORMAT) -> Option<Texel> {
        Some(match format {
            DXGI_FORMAT_R8G8B8A8_UNORM => Texel::Rgba8,
            DXGI_FORMAT_B8G8R8A8_UNORM => Texel::Bgra8,
            DXGI_FORMAT_R10G10B10A2_UNORM => Texel::Rgb10a2,
            DXGI_FORMAT_R16G16B16A16_FLOAT => Texel::Rgba16f,
            _ => return None,
        })
    }

    /// Records one prepared `ReadyStrip` at resolved physical origin `(x, y)` via either
    /// lock-free `blend::draw_prepared` or `CopyTextureRegion` solid fallback.
    #[allow(clippy::too_many_arguments)]
    fn record_ready_strip(
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        format: DXGI_FORMAT,
        (width, height): (u32, u32),
        blend_pso: Option<&(ID3D12RootSignature, ID3D12PipelineState)>,
        strip: &ReadyStrip,
        at: (u32, u32),
    ) -> Option<ID3D12Resource> {
        let f = strip.footprint.Footprint;
        if at.0 + f.Width > width || at.1 + f.Height > height {
            return None;
        }
        if strip.is_blend {
            let (root, pso) = blend_pso?;
            super::blend::draw_prepared(
                host,
                list,
                back,
                format,
                (width, height),
                root,
                pso,
                &strip.upload,
                f.RowPitch,
                at,
                (f.Width, f.Height),
            )
            .then(|| strip.upload.clone())
        } else {
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: borrowed pointer not released by the copy location.
                pResource: unsafe { std::mem::transmute_copy(&strip.upload) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: strip.footprint },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(back) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            // SAFETY: open list, back buffer in COPY_DEST, upload kept alive by caller.
            unsafe { list.CopyTextureRegion(&to, at.0, at.1, 0, &from, None) };
            Some(strip.upload.clone())
        }
    }

    /// Records into `list` all visible overlays into `back` (`COPY_DEST` -> `COPY_DEST`).
    /// - `Place::Middle` (F10) and `Place::Top` keep their existing renderer.
    /// - F9 and Bench bypass `SLOTS.panel`, `DRAWN`, and `pass.made` completely via the
    ///   lock-free `ReadySlot` mailbox and single per-record arbitration pass.
    pub(crate) fn record(
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        format: DXGI_FORMAT,
        width: u32,
        height: u32,
    ) -> Option<Vec<ID3D12Resource>> {
        let texel = texel(format)?;
        let sq = squeeze_of(width, height);
        let output_key = (width, height, format.0, sq);

        // Single Acquire snapshot of visibility flags for this record.
        let middle_shown = SLOTS[Place::Middle as usize].shown.load(Ordering::Acquire);
        let top_shown = SLOTS[Place::Top as usize].shown.load(Ordering::Acquire);
        let f9_active = perf::size() != perf::Size::Off;
        let bench_active = super::bench::is_active();

        // Always publish actual `(W, H, format, squeeze)` BEFORE looking up ready data
        // (covers Bench-only and pre-first-strip frames).
        let target_slot = if f9_active || bench_active {
            let now_ms = perf::mono_ms();
            let reg = register_target(output_key, now_ms);
            if let Some((_, true)) = reg {
                super::painted::wake();
            }
            reg.map(|(idx, _)| idx)
        } else {
            None
        };

        let mut buffers: Vec<ID3D12Resource> = Vec::new();

        // 1. F10 Settings menu (`Place::Middle`): untouched renderer.
        if middle_shown
            && let Some((buf, _)) =
                record_one(host, list, back, format, texel, width, height, Place::Middle)
        {
            buffers.push(buf);
        }

        // 2. Top status banner (`Place::Top`): record first so we know its exact rect.
        let top_rect = if top_shown {
            if let Some((buf, rect)) =
                record_one(host, list, back, format, texel, width, height, Place::Top)
            {
                buffers.push(buf);
                rect
            } else {
                None
            }
        } else {
            None
        };

        // 3. F9 HUD + Bench pill: visually suppressed while F10 `Middle` is visible.
        if !middle_shown
            && (f9_active || bench_active)
            && let Some(slot_idx) = target_slot
        {
            let cur_toggles = perf::toggle_epoch();
            let cur_style = panels::revision();
            let cur_bench_epoch = super::bench::activation_epoch();
            let sides = panels::sides();
            let f9_margin = panels::painted_margin(height);
            let b_margin = panels::bench_margin(height);

            let _ = TARGETS[slot_idx].mailbox.with_current(|maybe_hud| {
                let Some(hud) = maybe_hud else {
                    return;
                };
                if hud.output != output_key {
                    return;
                }
                // If Bench is active with a newer epoch than what this pair was built for,
                // its docking is unresolved: suppress the pair until worker catches up.
                if bench_active && hud.bench_epoch != cur_bench_epoch {
                    return;
                }
                let f9_strip = (f9_active
                    && hud.toggles == cur_toggles
                    && hud.style == cur_style)
                    .then_some(hud.corner.as_ref())
                    .flatten();
                let bench_strip = (bench_active
                    && hud.bench_epoch == cur_bench_epoch
                    && hud.style == cur_style)
                    .then_some(hud.bench.as_ref())
                    .flatten();

                let f9_arg = f9_strip.map(|s| {
                    let f = s.footprint.Footprint;
                    ((f.Width, f.Height), s.centered_x)
                });
                let bench_arg = bench_strip.map(|s| {
                    let f = s.footprint.Footprint;
                    (f.Width, f.Height)
                });

                let resolved = panels::resolve_hud_rects(
                    (width, height),
                    sides,
                    f9_arg,
                    f9_margin,
                    bench_arg,
                    b_margin,
                    middle_shown,
                    top_shown,
                    top_rect,
                    hud.gap,
                );

                if let (Some(strip), Some(r)) = (f9_strip, resolved.f9)
                    && let Some(buf) = record_ready_strip(
                        host,
                        list,
                        back,
                        format,
                        (width, height),
                        hud.blend.as_ref(),
                        strip,
                        (r.x, r.y),
                    )
                {
                    buffers.push(buf);
                }
                if let (Some(strip), Some(r)) = (bench_strip, resolved.bench)
                    && let Some(buf) = record_ready_strip(
                        host,
                        list,
                        back,
                        format,
                        (width, height),
                        hud.blend.as_ref(),
                        strip,
                        (r.x, r.y),
                    )
                {
                    buffers.push(buf);
                }
            });
        }

        (!buffers.is_empty()).then_some(buffers)
    }

    /// [`record`] for the menu/top panel at `place`. Returns `(upload_buffer, drawn_rect)`.
    #[allow(clippy::too_many_arguments)]
    fn record_one(
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        format: DXGI_FORMAT,
        texel: Texel,
        width: u32,
        height: u32,
        place: Place,
    ) -> Option<(ID3D12Resource, Option<panels::Rect>)> {
        let mut drawn = DRAWN[place as usize].lock().unwrap_or_else(|e| e.into_inner());
        let sq = squeeze_of(width, height);
        let output = (width, height, format.0, sq);
        if drawn.as_ref().is_some_and(|d| d.output != output) {
            *drawn = None;
        }
        let d = drawn.get_or_insert_with(|| Drawn { output, buffer: None, number: 0, inset: 0, blend: false, centered_x: false });
        let (fx, fy) = (sq.0 as f32 / 4096.0, sq.1 as f32 / 4096.0);
        let draw = |panel: &Panel| {
            let (picture, inset) = match place {
                Place::Middle => {
                    let s = scale(panel, width, height);
                    (s > 0).then_some(())?;
                    (raster(panel, Look::menu(s)), 0)
                }
                Place::Corner | Place::Top | Place::Bench => {
                    let look = Look::corner(corner_scale(height));
                    let (w, h) = size(panel, &look);
                    (look.px(w + 2 * CORNER_INSET) <= width && look.px(h + 2 * CORNER_INSET) <= height).then_some(())?;
                    (raster(panel, look), look.px(CORNER_INSET))
                }
            };
            Some((squeeze(picture, fx, fy), inset))
        };
        if let Some((number, picture, inset)) = picture(place, d.number, (width, height), (fx, fy), draw) {
            if let Some(rgba) = picture.rgba.as_ref().filter(|_| super::blend::ready(host, format)) {
                let pitch = u64::from(picture.width) * 4;
                let (resource, data) = host.upload_buffer(crate::hostmem::Pool::Upload, pitch * u64::from(picture.height))?;
                // SAFETY: the new buffer, mapped, holds the picture's rows; nothing reads it yet.
                unsafe { std::ptr::copy_nonoverlapping(rgba.as_ptr().cast::<u8>(), data, rgba.len() * 4) };
                let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        Width: picture.width,
                        Height: picture.height,
                        Depth: 1,
                        RowPitch: pitch as u32,
                    },
                };
                d.buffer = Some((resource, footprint));
                d.number = number;
                d.inset = 0;
                d.blend = true;
                d.centered_x = picture.centered_x;
                return blended(host, list, back, format, width, height, d, place);
            }
            let mut picture = picture;
            if picture.pixels.is_empty()
                && let Some(rgba) = &picture.rgba
            {
                picture.pixels = rgba.iter().map(|&[r, g, b, _]| [r, g, b]).collect();
            }
            d.blend = false;
            d.centered_x = picture.centered_x;
            let pitch = (picture.width as u64 * texel.bytes() as u64)
                .next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT));
            let (resource, data) = host.upload_buffer(crate::hostmem::Pool::Upload, pitch * u64::from(picture.height))?;
            let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: format,
                    Width: picture.width,
                    Height: picture.height,
                    Depth: 1,
                    RowPitch: pitch as u32,
                },
            };
            // SAFETY: the new buffer, mapped, is `pitch` bytes a row for the
            // picture's rows, and nothing reads it yet.
            unsafe { encode(&picture, texel, data, pitch as usize) };
            d.buffer = Some((resource, footprint));
            d.number = number;
            d.inset = inset;
        }
        if d.blend {
            return blended(host, list, back, format, width, height, d, place);
        }
        let (buffer, footprint) = d.buffer.as_ref()?;
        let f = footprint.Footprint;
        let inset = d.inset;
        if f.Width + inset > width || f.Height + inset > height {
            return None;
        }
        let (x, y) = match place {
            Place::Middle => ((width - f.Width) / 2, (height - f.Height) / 2),
            Place::Corner => super::place_corner((f.Width, f.Height), (width, height), inset, d.centered_x),
            Place::Top => super::place_top(
                (f.Width, f.Height),
                (width, height),
                if inset == 0 { panels::painted_margin(height) } else { inset },
            ),
            Place::Bench => panels::place_bench((f.Width, f.Height), (width, height), inset),
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
        };
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(back) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        // SAFETY: an open list; the back buffer is a copy destination and
        // holds the footprint at (x, y); the caller keeps the buffer until
        // the list has run.
        unsafe { list.CopyTextureRegion(&to, x, y, 0, &from, None) };
        Some((buffer.clone(), Some(panels::Rect::new(x, y, f.Width, f.Height))))
    }

    /// The painted picture in `d`, blended over the output.
    fn blended(
        host: &crate::host::Host,
        list: &ID3D12GraphicsCommandList,
        back: &ID3D12Resource,
        format: DXGI_FORMAT,
        width: u32,
        height: u32,
        d: &Drawn,
        place: Place,
    ) -> Option<(ID3D12Resource, Option<panels::Rect>)> {
        let (buffer, footprint) = d.buffer.as_ref()?;
        let f = footprint.Footprint;
        if f.Width > width || f.Height > height {
            return None;
        }
        let at = match place {
            Place::Corner => {
                let margin = panels::painted_margin(height);
                super::place_corner((f.Width, f.Height), (width, height), margin, d.centered_x)
            }
            Place::Top => {
                let margin = panels::painted_margin(height);
                super::place_top((f.Width, f.Height), (width, height), margin)
            }
            Place::Bench => {
                let margin = panels::bench_margin(height);
                panels::place_bench((f.Width, f.Height), (width, height), margin)
            }
            Place::Middle => ((width - f.Width) / 2, (height - f.Height) / 2),
        };
        super::blend::draw(host, list, back, format, (width, height), buffer, f.RowPitch, at, (f.Width, f.Height))
            .then(|| (buffer.clone(), Some(panels::Rect::new(at.0, at.1, f.Width, f.Height))))
    }

}

#[cfg(windows)]
fn place_corner(size: (u32, u32), output: (u32, u32), margin: u32, centered_x: bool) -> (u32, u32) {
    if centered_x {
        panels::place_bar(size, output, margin)
    } else {
        panels::place(size, output, margin)
    }
}

#[cfg(windows)]
fn place_top((w, h): (u32, u32), (width, height): (u32, u32), margin: u32) -> (u32, u32) {
    (width.saturating_sub(w) / 2, margin.min(height.saturating_sub(h)))
}

#[cfg(test)]
mod tests {
    use super::{Band, Panel, Row, Span, Tone};

    fn row(spans: &[(u16, &str)]) -> Row {
        Row {
            band: Band::Plain,
            spans: spans.iter().map(|&(column, text)| Span { column, text: text.into(), tone: Tone::Text }).collect(),
        }
    }

    fn columns(row: &Row) -> Vec<u16> {
        row.spans.iter().map(|s| s.column).collect()
    }

    #[test]
    fn a_panel_whose_labels_fit_keeps_its_width() {
        let panel = Panel { columns: 30, rows: vec![row(&[(0, "named by no pool"), (24, "504 MB")])] }.fit(0);
        assert_eq!(panel.columns, 30);
        assert_eq!(columns(&panel.rows[0]), [0, 24]);
    }

    #[test]
    fn a_long_label_widens_the_panel_and_moves_its_value_out() {
        let panel = Panel {
            columns: 30,
            rows: vec![row(&[(0, "não nomeada por nenhum pool"), (24, "504 MB")]), row(&[(0, "RAM"), (24, "6.3 GB")])],
        }
        .fit(0);
        // 27 columns of label, two clear, six of value.
        assert_eq!(panel.columns, 35);
        assert_eq!(columns(&panel.rows[0]), [0, 29]);
        assert_eq!(columns(&panel.rows[1]), [0, 29]);
    }

    #[test]
    fn a_title_past_the_edge_widens_the_panel() {
        let panel = Panel { columns: 40, rows: vec![row(&[(0, "Carregando cache de pipelines"), (27, "46016 / 84251")])] }
            .fit(0);
        assert_eq!(panel.columns, 44);
        assert_eq!(columns(&panel.rows[0]), [0, 31]);
    }

    #[test]
    fn the_width_does_not_fall_under_the_least_asked() {
        let panel = Panel { columns: 30, rows: vec![row(&[(0, "RAM"), (24, "6.3 GB")])] }.fit(33);
        assert_eq!(panel.columns, 33);
        assert_eq!(columns(&panel.rows[0]), [0, 27]);
    }

    #[test]
    fn a_head_rows_large_figure_counts_twice() {
        let head = Row {
            band: Band::Head,
            spans: vec![
                Span { column: 0, text: "144".into(), tone: Tone::Heading },
                Span { column: 7, text: "(288)".into(), tone: Tone::Text },
                Span { column: 13, text: "fps".into(), tone: Tone::Dim },
                Span { column: 23, text: "6.9 ms".into(), tone: Tone::Value },
            ],
        };
        let panel = Panel { columns: 29, rows: vec![head] }.fit(0);
        assert_eq!(panel.columns, 29);
    }

    #[cfg(windows)]
    #[test]
    fn copy_and_blend_corner_placement_centers_bar_horizontally() {
        let (x, y) = super::place_corner((940, 28), (1920, 1080), 17, true);
        assert_eq!((x, y), (490, 0));
    }

    #[cfg(windows)]
    #[test]
    fn copy_and_blend_top_placement_centers_horizontally_at_top_margin() {
        let (x, y) = super::place_top((400, 44), (1920, 1080), 17);
        assert_eq!((x, y), (760, 17));
        // Clamps safely when output is tight.
        assert_eq!(super::place_top((500, 44), (400, 50), 17), (0, 6));
    }

    #[test]
    fn ready_slot_mailbox_concurrent_handoff_is_lock_free_and_leaks_zero_boxes() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct Tracked {
            id: usize,
            live: Arc<AtomicUsize>,
        }
        impl Tracked {
            fn new(id: usize, live: Arc<AtomicUsize>) -> Box<Self> {
                live.fetch_add(1, Ordering::AcqRel);
                Box::new(Self { id, live })
            }
        }
        impl Drop for Tracked {
            fn drop(&mut self) {
                self.live.fetch_sub(1, Ordering::AcqRel);
            }
        }

        let live = Arc::new(AtomicUsize::new(0));
        let mb = Arc::new(super::copy::Mailbox::<Tracked>::new());
        let done = Arc::new(AtomicBool::new(false));

        // Recorder thread: repeatedly borrows current (never drops, never blocks).
        let mb_r = Arc::clone(&mb);
        let done_r = Arc::clone(&done);
        let recorder = std::thread::spawn(move || {
            let mut max_seen = 0usize;
            while !done_r.load(Ordering::Acquire) {
                let _ = mb_r.with_current(|cur| {
                    if let Some(item) = cur {
                        assert!(item.id >= max_seen, "mailbox must never move backwards");
                        max_seen = item.id;
                    }
                });
            }
            max_seen
        });

        // Contending second recorder verifies non-blocking skip on RECORDING contention.
        let mb_r2 = Arc::clone(&mb);
        let done_r2 = Arc::clone(&done);
        let recorder2 = std::thread::spawn(move || {
            let mut ops = 0usize;
            while !done_r2.load(Ordering::Acquire) {
                let _ = mb_r2.with_current(|_| {
                    ops += 1;
                });
            }
            ops
        });

        // Worker publishes 5,000 updates while reclaiming retired slots.
        for i in 1..=5_000usize {
            mb.publish(Some(Tracked::new(i, Arc::clone(&live))));
            if i % 64 == 0 {
                std::thread::yield_now();
            }
        }
        done.store(true, Ordering::Release);
        let max_seen = recorder.join().expect("recorder join");
        let _ = recorder2.join().expect("recorder2 join");
        assert!(max_seen > 0);

        // Drain on shutdown must reclaim every single allocated Box (zero leaks).
        mb.drain_all();
        assert_eq!(live.load(Ordering::Acquire), 0, "all ReadyHud boxes must be reclaimed");
    }

    #[test]
    fn ready_slot_holds_back_next_when_retired_is_occupied_and_recorder_never_drops() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FlagDrop(Arc<AtomicBool>);
        impl Drop for FlagDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let mb = super::copy::Mailbox::<(u32, FlagDrop)>::new();
        let d1 = Arc::new(AtomicBool::new(false));
        let d2 = Arc::new(AtomicBool::new(false));
        let d3 = Arc::new(AtomicBool::new(false));

        mb.publish(Some(Box::new((1, FlagDrop(Arc::clone(&d1))))));
        assert_eq!(mb.with_current(|c| c.unwrap().0), Some(1));

        // Publish #2 -> recorder moves #1 into retired (must NOT drop #1 on recorder!).
        mb.publish(Some(Box::new((2, FlagDrop(Arc::clone(&d2))))));
        assert_eq!(mb.with_current(|c| c.unwrap().0), Some(2));
        assert!(!d1.load(Ordering::Acquire), "recorder must never drop previous ReadyHud");

        // Publish #3 WITHOUT worker reclaim? publish() reclaims retired first, so d1 drops on worker.
        mb.publish(Some(Box::new((3, FlagDrop(Arc::clone(&d3))))));
        assert!(d1.load(Ordering::Acquire), "worker publish must reclaim retired slot");
        assert_eq!(mb.with_current(|c| c.unwrap().0), Some(3));
        assert!(!d2.load(Ordering::Acquire), "recorder must defer #2 drop to worker");

        mb.reclaim();
        assert!(d2.load(Ordering::Acquire), "worker reclaim must drop #2");
        mb.drain_all();
        assert!(d3.load(Ordering::Acquire));
    }

    #[test]
    fn m2_clear_if_inactive_reclaims_stale_current_without_dropping_on_recorder() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FlagDrop(Arc<AtomicBool>);
        impl Drop for FlagDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let mb = super::copy::Mailbox::<(u32, FlagDrop)>::new();
        let d1 = Arc::new(AtomicBool::new(false));
        mb.publish(Some(Box::new((1, FlagDrop(Arc::clone(&d1))))));
        assert_eq!(mb.with_current(|c| c.unwrap().0), Some(1));
        assert!(!d1.load(Ordering::Acquire));

        // If the recheck observes reactivation (still_inactive == false), current stays intact.
        assert!(!mb.clear_if_inactive(|| false));
        assert!(!d1.load(Ordering::Acquire));
        assert_eq!(mb.with_current(|c| c.unwrap().0), Some(1));

        // While a recorder holds `recording`, clear_if_inactive backs off non-blockingly.
        let backed_off = mb.with_current(|c| {
            assert_eq!(c.unwrap().0, 1);
            mb.clear_if_inactive(|| true)
        });
        assert_eq!(backed_off, Some(false));
        assert!(!d1.load(Ordering::Acquire));

        // Once both F9 and Bench are off and no recorder is active, stale current is reclaimed.
        assert!(mb.clear_if_inactive(|| true));
        assert!(d1.load(Ordering::Acquire), "stale inactive current must be dropped on worker");
        assert_eq!(mb.with_current(|c| c.is_some()), Some(false));
    }

    #[test]
    fn encode_solid_fallback_formats_sdr_bgra_rgb10a2_and_fp16_linear() {
        use super::{Picture, Texel, encode};
        let pic = Picture {
            width: 2,
            height: 1,
            pixels: vec![[255, 0, 128], [0, 255, 0]],
            rgba: None,
            centered_x: false,
        };
        for texel in [Texel::Rgba8, Texel::Bgra8, Texel::Rgb10a2, Texel::Rgba16f] {
            let pitch = (2 * texel.bytes()).next_multiple_of(256);
            let mut buf = vec![0u8; pitch];
            // SAFETY: buf is `pitch * 1` bytes.
            unsafe { encode(&pic, texel, buf.as_mut_ptr(), pitch) };
            match texel {
                Texel::Rgba8 => assert_eq!(&buf[0..4], &[255, 0, 128, 255]),
                Texel::Bgra8 => assert_eq!(&buf[0..4], &[128, 0, 255, 255]),
                Texel::Rgb10a2 => {
                    let w = u32::from_le_bytes(buf[0..4].try_into().unwrap());
                    assert_eq!(w & 0x3FF, 1023);
                    assert_eq!((w >> 10) & 0x3FF, 0);
                    assert_eq!(w >> 30, 3);
                }
                Texel::Rgba16f => {
                    let r = u16::from_le_bytes(buf[0..2].try_into().unwrap());
                    let g = u16::from_le_bytes(buf[2..4].try_into().unwrap());
                    let a = u16::from_le_bytes(buf[6..8].try_into().unwrap());
                    assert_eq!(r, 0x3C00); // 1.0 in f16
                    assert_eq!(g, 0);
                    assert_eq!(a, 0x3C00);
                }
            }
        }
    }
}
