//! Obskura + Photos — tactile analog camera & darkroom gallery for VioletOS.
//!
//! Low-level raw Bayer pipeline (Moto G Pure Hi-1336 1280x720 RAW8 GBRG)
//! paired with a spring-animated Swiss/Leica-inspired interface in VioletOS's
//! embossed dark-paper language (`BAND_H = 72`, headers `y = 84..142`,
//! body `y >= 156`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use violet::camera::{Camera, Info, RAW10};
use violet::device::{
    FOCUS_LOST, KEY_DOWN, QUIT, TOUCH_DOWN, TOUCH_MOVE, TOUCH_UP,
};
use violet::paper;
use violet::{mix, rgb, Canvas, Color, Fonts, Rect, Screen, H, W};

// ---------- Layout (720 x 1600 portrait, Moto G Pure BAND_H = 72) ----------
// Trusted system notch bar: y = 0..72
// App header buttons: y = 84..142 (matching violet::HOME_BOX)
// Body content: y >= 156

const TOP_LEFT_BTN: Rect = violet::HOME_BOX; // Rect::new(28, 84, 188, 142)
const TOP_RIGHT_BTN: Rect = Rect::new(476, 84, 692, 142);

// Camera view
const VIEW: Rect = Rect::new(16, 156, W as i32 - 16, 1272); // 688 x 1116 pure glass
const DECK: Rect = Rect::new(0, 1272, W as i32, H as i32);
const DIAL_TRACK: Rect = Rect::new(24, 1296, W as i32 - 24, 1364); // symmetric concentric capsule
const SHUTTER_CX: i32 = 360;
const SHUTTER_CY: i32 = 1488;
const SHUTTER_R: i32 = 64;
const CAM_LEFT_BTN: Rect = Rect::new(36, 1428, 184, 1548);
const CAM_RIGHT_BTN: Rect = Rect::new(536, 1428, 684, 1548);

// Photos gallery view (all body content starts at y >= 156)
const GRID_TOGGLE_BTN: Rect = Rect::new(604, 162, 692, 224);
const FILTER_Y0: i32 = 246;
const FILTER_Y1: i32 = 302;
const GRID_RECT: Rect = Rect::new(18, 318, W as i32 - 18, H as i32 - 16);

// Lightbox view
const LB_ACTIONS_Y0: i32 = 1476;
const LB_ACTIONS_Y1: i32 = 1572;
const LB_STRIP_Y0: i32 = 1356;
const LB_STRIP_Y1: i32 = 1460;
const LB_DRAWER_H: i32 = 132;

const MAX_ROLL: usize = 12;
const THUMB_W: usize = 160;
const THUMB_H: usize = 220;
const STATE_PATH: &str = "/data/obskura";

// Machined anodized darkroom + VioletOS warm paper palette
const BG_DEEP: Color = rgb(18, 17, 16);       // optical darkroom obsidian
const BG_PAPER: Color = paper::PAPER;         // #2b2a28 warm dark paper
const SURFACE: Color = paper::PAPER_RAISED;   // #363431 embossed slab
const SURFACE_HI: Color = paper::PAPER_PRESSED;
const WELL: Color = paper::PAPER_DEEP;        // #1f1e1d recessed channel
const HAIRLINE: Color = rgb(62, 59, 54);
const INK: Color = paper::CREAM;              // #ece4d4 warm ivory
const MUTED: Color = paper::MUTED;            // #a8a193 warm stone
const DIM: Color = paper::DIM;                // #6e6960 subtle ticks
const BRASS: Color = rgb(236, 176, 78);       // Leica brass accent
const CRIMSON: Color = paper::ALERT;          // #e06c5f

// ---------- Motion & Spring Primitives ----------

#[derive(Clone, Copy, Debug)]
struct Spring {
    pos: f32,
    vel: f32,
    target: f32,
}

impl Spring {
    fn new(v: f32) -> Self {
        Self { pos: v, vel: 0.0, target: v }
    }
    fn step(&mut self, dt: f32, stiffness: f32, damping: f32) -> bool {
        let dt = dt.clamp(0.001, 0.033);
        let force = (self.target - self.pos) * stiffness - self.vel * damping;
        self.vel += force * dt;
        self.pos += self.vel * dt;
        if (self.target - self.pos).abs() < 0.002 && self.vel.abs() < 0.01 {
            self.pos = self.target;
            self.vel = 0.0;
            false
        } else {
            true
        }
    }
    fn active(&self) -> bool {
        (self.target - self.pos).abs() >= 0.002 || self.vel.abs() >= 0.01
    }
}

#[inline]
fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

#[inline]
fn lerp_i32(a: i32, b: i32, t: f32) -> i32 {
    (a as f32 + (b - a) as f32 * t).round() as i32
}

#[inline]
fn lerp_rect(a: Rect, b: Rect, t: f32) -> Rect {
    Rect::new(
        lerp_i32(a.x0, b.x0, t),
        lerp_i32(a.y0, b.y0, t),
        lerp_i32(a.x1, b.x1, t),
        lerp_i32(a.y1, b.y1, t),
    )
}

// ---------- Vintage Film Styles ----------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Style {
    Aero = 0,
    Gb89 = 1,
    Amber = 2,
    Lomo = 3,
    Dagur = 4,
}

const ALL_STYLES: [Style; 5] = [
    Style::Aero,
    Style::Gb89,
    Style::Amber,
    Style::Lomo,
    Style::Dagur,
];

impl Style {
    fn from_index(i: usize) -> Style {
        ALL_STYLES[i % ALL_STYLES.len()]
    }
    fn code(self) -> &'static str {
        match self {
            Style::Aero => "TRUE",
            Style::Gb89 => "GB-89",
            Style::Amber => "AMBER",
            Style::Lomo => "LOMO",
            Style::Dagur => "DAGUR",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Style::Aero => "NATURAL · TRUE COLOR",
            Style::Gb89 => "POCKET CAM '89",
            Style::Amber => "P3 PHOSPHOR '78",
            Style::Lomo => "EXPIRED SLIDE '74",
            Style::Dagur => "WET-PLATE 1848",
        }
    }
    fn accent(self) -> Color {
        match self {
            Style::Aero => rgb(235, 235, 230),
            Style::Gb89 => rgb(146, 182, 34),
            Style::Amber => rgb(252, 174, 42),
            Style::Lomo => rgb(88, 198, 186),
            Style::Dagur => rgb(206, 188, 158),
        }
    }
}

fn dial_slot_rect(idx: usize, track: Rect) -> Rect {
    let pad = 8;
    let inner_w = track.width() - pad * 2;
    let slot_w = inner_w / 5;
    let x0 = track.x0 + pad + (idx as i32) * slot_w;
    Rect::new(x0, track.y0 + pad, x0 + slot_w, track.y1 - pad)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum GalleryFilter {
    All,
    Favs,
    Stock(Style),
}

const ALL_FILTERS: [GalleryFilter; 7] = [
    GalleryFilter::All,
    GalleryFilter::Favs,
    GalleryFilter::Stock(Style::Aero),
    GalleryFilter::Stock(Style::Gb89),
    GalleryFilter::Stock(Style::Amber),
    GalleryFilter::Stock(Style::Lomo),
    GalleryFilter::Stock(Style::Dagur),
];

fn filter_rect(idx: usize) -> Rect {
    let x0 = 18 + (idx as i32) * 98;
    Rect::new(x0, FILTER_Y0, x0 + 92, FILTER_Y1)
}

fn lb_action_rect(idx: usize) -> Rect {
    let x0 = 20 + (idx as i32) * 172;
    Rect::new(x0, LB_ACTIONS_Y0, x0 + 162, LB_ACTIONS_Y1)
}

// ---------- Low-Level Raw Frame & Bayer Pipeline ----------

#[derive(Clone)]
struct RawFrame {
    info: Info,
    data: Vec<u8>,
}

struct Pipeline {
    gains: [f32; 3],
    wb_lut: [[u8; 256]; 3],
    s_curve: [u8; 256],
    amber_r: [u8; 256],
    amber_g: [u8; 256],
    amber_b: [u8; 256],
    dagur_r: [u8; 256],
    dagur_g: [u8; 256],
    dagur_b: [u8; 256],
    awb_locked: bool,
    wb_tick: u32,
    luma_meter: f32, // 0..1 smoothed scene brightness for viewfinder light meter
}

const BLACK_LEVEL: f32 = 16.0;

const BAYER4: [[u8; 4]; 4] = [
    [0, 8, 2, 10],
    [12, 4, 14, 6],
    [3, 11, 1, 9],
    [15, 7, 13, 5],
];

const GB_PALETTE: [u32; 4] = [
    0xFF0F_380F,
    0xFF30_6230,
    0xFF8B_AC0F,
    0xFF9B_BC0F,
];

impl Pipeline {
    fn new() -> Self {
        let mut p = Pipeline {
            gains: [1.55, 1.0, 1.55],
            wb_lut: [[0; 256]; 3],
            s_curve: [0; 256],
            amber_r: [0; 256],
            amber_g: [0; 256],
            amber_b: [0; 256],
            dagur_r: [0; 256],
            dagur_g: [0; 256],
            dagur_b: [0; 256],
            awb_locked: false,
            wb_tick: 0,
            luma_meter: 0.5,
        };
        p.rebuild_wb();
        p.build_style_luts();
        p
    }

    fn rebuild_wb(&mut self) {
        for c in 0..3 {
            for v in 0..256 {
                let x = ((v as f32 - BLACK_LEVEL).max(0.0) / (255.0 - BLACK_LEVEL)) * self.gains[c];
                // Smooth filmic highlight roll-off so bright monitors/windows keep detail instead of clipping white.
                let lin = (x * 1.18 / (1.0 + x * 0.55)).min(1.0);
                let g = lin.powf(1.0 / 2.2);
                let s = g * g * (3.0 - 2.0 * g);
                let out = (g * 0.78 + s * 0.22).clamp(0.0, 1.0);
                self.wb_lut[c][v] = (out * 255.0 + 0.5) as u8;
            }
        }
    }

    fn build_style_luts(&mut self) {
        for i in 0..256 {
            let t = i as f32 / 255.0;
            let s = t * t * (3.0 - 2.0 * t);
            let sc = (t * 0.35 + s * 0.65).clamp(0.0, 1.0);
            self.s_curve[i] = (sc * 255.0 + 0.5) as u8;

            let ar = (t.powf(0.75) * 255.0).clamp(0.0, 255.0) as u8;
            let ag = (t.powf(1.25) * 196.0).clamp(0.0, 255.0) as u8;
            let ab = ((t - 0.55).max(0.0) / 0.45).powf(1.4) * 145.0;
            self.amber_r[i] = ar;
            self.amber_g[i] = ag;
            self.amber_b[i] = ab.clamp(0.0, 255.0) as u8;

            let dc = s.powf(0.92);
            self.dagur_r[i] = (14.0 + dc * 234.0).clamp(0.0, 255.0) as u8;
            self.dagur_g[i] = (13.0 + dc * 222.0).clamp(0.0, 255.0) as u8;
            self.dagur_b[i] = (16.0 + dc * 204.0).clamp(0.0, 255.0) as u8;
        }
    }

    #[inline(always)]
    fn sample(f: &RawFrame, x: u32, y: u32) -> u8 {
        let row = (y * f.info.stride) as usize;
        let idx = if f.info.format & 0xff == RAW10 {
            (x / 4 * 5 + x % 4) as usize
        } else {
            x as usize
        };
        f.data.get(row + idx).copied().unwrap_or(0)
    }

    #[inline(always)]
    fn bayer_block(f: &RawFrame, bx: u32, by: u32) -> [u8; 3] {
        let x = bx * 2;
        let y = by * 2;
        let p0 = Self::sample(f, x, y);
        let p1 = Self::sample(f, x + 1, y);
        let p2 = Self::sample(f, x, y + 1);
        let p3 = Self::sample(f, x + 1, y + 1);
        let order = if f.info.sensor == 0x38ee { 2 } else { (f.info.format >> 8) & 0xff };
        match order {
            0 => [p0, ((p1 as u16 + p2 as u16) >> 1) as u8, p3],
            1 => [p1, ((p0 as u16 + p3 as u16) >> 1) as u8, p2],
            2 => [p2, ((p0 as u16 + p3 as u16) >> 1) as u8, p1],
            _ => [p3, ((p1 as u16 + p2 as u16) >> 1) as u8, p0],
        }
    }

    fn update_wb(&mut self, f: &RawFrame) {
        self.wb_tick = self.wb_tick.wrapping_add(1);
        if self.wb_tick > 3 && self.wb_tick % 4 != 0 {
            return;
        }
        let bw = f.info.width / 2;
        let bh = f.info.height / 2;
        let mut sum = [1.0f32; 3];
        let mut luma_acc = 0.0f32;
        let mut luma_n = 0.0f32;
        for by in (0..bh).step_by(11) {
            for bx in (0..bw).step_by(13) {
                let px = Self::bayer_block(f, bx, by);
                luma_acc += (px[1] as f32) / 255.0;
                luma_n += 1.0;
                if px[0] > 24 && px[0] < 240 && px[1] > 24 && px[1] < 240 && px[2] > 24 && px[2] < 240
                {
                    sum[0] += px[0] as f32 - BLACK_LEVEL;
                    sum[1] += px[1] as f32 - BLACK_LEVEL;
                    sum[2] += px[2] as f32 - BLACK_LEVEL;
                }
            }
        }
        if luma_n > 0.0 {
            let target_luma = (luma_acc / luma_n * 2.2).clamp(0.05, 0.98);
            self.luma_meter += (target_luma - self.luma_meter) * 0.25;
        }
        if self.awb_locked {
            return;
        }
        let tr = (sum[1] / sum[0]).clamp(0.75, 2.2);
        let tb = (sum[1] / sum[2]).clamp(0.75, 2.2);
        let avg_g = if luma_n > 0.0 {
            ((luma_acc / luma_n) * 255.0 - BLACK_LEVEL).max(6.0) / (255.0 - BLACK_LEVEL)
        } else {
            0.35
        };
        let target_ae = (0.36 / avg_g).clamp(0.65, 1.85);
        self.gains[1] += (target_ae - self.gains[1]) * 0.12;
        self.gains[0] += (tr * self.gains[1] - self.gains[0]) * 0.22;
        self.gains[2] += (tb * self.gains[1] - self.gains[2]) * 0.22;
        self.rebuild_wb();
    }

    #[inline(always)]
    fn grade(
        &self,
        style: Style,
        r: u8,
        g: u8,
        b: u8,
        ux: i32,
        uy: i32,
        uw: i32,
        uh: i32,
        seed: u32,
    ) -> u32 {
        match style {
            Style::Aero => {
                // Natural true color: subtle sRGB color-correction matrix (row sum = 256)
                // + gentle tonal contrast so raw CMOS sensor output looks crisp and lifelike.
                let ri = r as i32;
                let gi = g as i32;
                let bi = b as i32;
                let cr = ((ri * 316 - gi * 36 - bi * 24) >> 8).clamp(0, 255) as usize;
                let cg = ((-ri * 24 + gi * 304 - bi * 24) >> 8).clamp(0, 255) as usize;
                let cb = ((-ri * 20 - gi * 40 + bi * 316) >> 8).clamp(0, 255) as usize;
                let or = ((cr * 3 + self.s_curve[cr] as usize) >> 2) as u8;
                let og = ((cg * 3 + self.s_curve[cg] as usize) >> 2) as u8;
                let ob = ((cb * 3 + self.s_curve[cb] as usize) >> 2) as u8;
                pack_bgra(or, og, ob)
            }
            Style::Gb89 => {
                let luma = ((r as u32 * 77 + g as u32 * 150 + b as u32 * 29) >> 8) as i32;
                let c = self.s_curve[luma.clamp(0, 255) as usize] as i32;
                let thresh = (BAYER4[(uy as usize) & 3][(ux as usize) & 3] as i32) * 5 - 38;
                let q = ((c + thresh).clamp(0, 255) >> 6).clamp(0, 3) as usize;
                GB_PALETTE[q]
            }
            Style::Amber => {
                let luma = ((r as u32 * 84 + g as u32 * 144 + b as u32 * 28) >> 8) as usize;
                let vig = vignette_mul(ux, uy, uw, uh, 118);
                let scan = if (uy & 1) == 0 { 256 } else { 196 };
                let lv = (((luma as i32 * vig) >> 8) * scan >> 8).clamp(0, 255) as usize;
                pack_bgra(self.amber_r[lv], self.amber_g[lv], self.amber_b[lv])
            }
            Style::Lomo => {
                let grain = (fast_hash(ux as u32, uy as u32, seed) & 15) as i32 - 8;
                let rs = self.s_curve[r as usize] as i32;
                let gs = self.s_curve[g as usize] as i32;
                let bs = self.s_curve[b as usize] as i32;
                let mut or = ((rs * 290) >> 8) + 8 + grain;
                let mut og = ((gs * 252) >> 8) + 14 + (grain >> 1);
                let mut ob = ((bs * 218) >> 8) + 28 - (rs >> 4) + (grain >> 1);
                let vig = vignette_mul(ux, uy, uw, uh, 152);
                or = ((or.clamp(0, 255) * vig) >> 8).clamp(0, 255);
                og = ((og.clamp(0, 255) * vig) >> 8).clamp(0, 255);
                ob = ((ob.clamp(0, 255) * vig) >> 8).clamp(0, 255);
                pack_bgra(or as u8, og as u8, ob as u8)
            }
            Style::Dagur => {
                let ortho = ((r as u32 * 26 + g as u32 * 102 + b as u32 * 128) >> 8) as i32;
                let speck = (fast_hash(ux as u32, uy as u32, seed ^ 0x5A5A) & 15) as i32 - 7;
                let vig = vignette_mul(ux, uy, uw, uh, 178);
                let lv = (((ortho + speck).clamp(0, 255) * vig) >> 8).clamp(0, 255) as usize;
                pack_bgra(self.dagur_r[lv], self.dagur_g[lv], self.dagur_b[lv])
            }
        }
    }

    fn render_viewfinder(&self, f: &RawFrame, style: Style, c: &mut Canvas, r: Rect) {
        let fw = f.info.width as i32;
        let fh = f.info.height as i32;
        if fw < 4 || fh < 4 {
            c.fill(r, rgb(0, 0, 0));
            return;
        }
        let clip = r.intersect(c.clip());
        if clip.is_empty() {
            return;
        }

        let raw8 = (f.info.format & 0xff) != RAW10;
        // S5KJNS (0x38ee) Mode 2 with 0x0101=0x03 H+V flip outputs GBRG (2);
        // OV08F10 (0x0846) reports its own Bayer order in format >> 8.
        let is_front = f.info.sensor == 0x0846;
        let order = if f.info.sensor == 0x38ee { 2 } else { (f.info.format >> 8) & 0xff };
        let stride = f.info.stride as usize;
        let data = f.data.as_slice();
        let seed = f.info.sequence;
        let cw = c.w;
        let row_len = clip.width() as usize;

        // Fast full-bleed aspect-fill RAW8 demosaic (344 x 558 Bayer cells -> 688 x 1116 VIEW):
        // radial lens-shading correction + calibrated D65 3x3 CCM + edge sharpening -> ~25 FPS.
        if raw8 && style != Style::Gb89 && data.len() >= (fh as usize) * stride {
            let bw = (fw / 2) as i64;
            let bh = (fh / 2) as i64;
            let rw = r.width().max(1) as i64;
            let rh = r.height().max(1) as i64;
            let step_x = (bh << 16) / rw;
            let step_y = (bw << 16) / rh;
            let step = step_x.min(step_y).max(1);
            let start_u = ((bh << 16) - step * rw) / 2;
            let start_v = ((bw << 16) - step * rh) / 2;

            let half_cols = (row_len + 1) / 2;
            let mut by_row_off = vec![0usize; half_cols];
            let mut lsc_x = vec![0i32; half_cols];
            let half_rw = (rw / 2).max(1);
            let half_rh = (rh / 2).max(1);
            for k in 0..half_cols {
                let dx = (clip.x0 - r.x0 + (k as i32) * 2) as i64;
                let u = ((start_u + dx * step) >> 16).clamp(0, bh - 1) as usize;
                let by = (bh as usize - 1 - u).min(bh as usize - 1);
                by_row_off[k] = (by * 2) * stride;
                // Radial lens shading horizontal term (0 at center -> 22 at left/right edge).
                let nx = ((dx - half_rw) * 16) / half_rw;
                lsc_x[k] = ((nx * nx) * 22 / 256) as i32;
            }
            let mut row = vec![0xFF00_0000u32; row_len];
            let uw_i = r.width();
            let uh_i = r.height();
            let wb0 = &self.wb_lut[0];
            let wb1 = &self.wb_lut[1];
            let wb2 = &self.wb_lut[2];
            let ptr = data.as_ptr();

            let mut y = clip.y0;
            while y < clip.y1 {
                let dy = (y - r.y0) as i64;
                let v_idx = ((start_v + dy * step) >> 16).clamp(0, bw - 1) as usize;
                let bx = if is_front { (bw as usize - 1).saturating_sub(v_idx) } else { v_idx };
                let x2 = bx * 2;
                let rows = 2.min(clip.y1 - y);
                let ny = ((dy - half_rh) * 16) / half_rh;
                let lsc_y = ((ny * ny) * 24 / 256) as i32;
                if style == Style::Aero {
                    unsafe {
                        let mut prev_r = 0i32;
                        let mut prev_g = 0i32;
                        let mut prev_b = 0i32;
                        for k in 0..half_cols {
                            let r0 = *by_row_off.get_unchecked(k) + x2;
                            let r1 = r0 + stride;
                            let p0 = *ptr.add(r0);
                            let p1 = *ptr.add(r0 + 1);
                            let p2 = *ptr.add(r1);
                            let p3 = *ptr.add(r1 + 1);
                            let (rr, gg, bb) = match order {
                                0 => (p0 as usize, ((p1 as u16 + p2 as u16) >> 1) as usize, p3 as usize),
                                1 => (p1 as usize, ((p0 as u16 + p3 as u16) >> 1) as usize, p2 as usize),
                                2 => (p2 as usize, ((p0 as u16 + p3 as u16) >> 1) as usize, p1 as usize),
                                _ => (p3 as usize, ((p1 as u16 + p2 as u16) >> 1) as usize, p0 as usize),
                            };
                            // Radial Lens Shading Correction (256 at center -> ~302 at corners).
                            let lsc = 256 + *lsc_x.get_unchecked(k) + lsc_y;
                            let ri = ((*wb0.get_unchecked(rr) as i32) * lsc) >> 8;
                            let gi = ((*wb1.get_unchecked(gg) as i32) * lsc) >> 8;
                            let bi = ((*wb2.get_unchecked(bb) as i32) * lsc) >> 8;
                            // Calibrated D65 sRGB 3x3 Color Correction Matrix (row sums = 256).
                            let cr = ((ri * 348 - gi * 72 - bi * 20) >> 8).clamp(0, 255);
                            let cg = ((-ri * 32 + gi * 324 - bi * 36) >> 8).clamp(0, 255);
                            let cb = ((-ri * 16 - gi * 64 + bi * 336) >> 8).clamp(0, 255);
                            // Crisp edge sharpening + smooth horizontal interpolation across the 2px step.
                            let sr = if k > 0 { (cr + ((cr - prev_r) >> 2)).clamp(0, 255) } else { cr };
                            let sg = if k > 0 { (cg + ((cg - prev_g) >> 2)).clamp(0, 255) } else { cg };
                            let sb = if k > 0 { (cb + ((cb - prev_b) >> 2)).clamp(0, 255) } else { cb };
                            let dst = k * 2;
                            if k > 0 {
                                let mr = ((prev_r + cr) >> 1) as u32;
                                let mg = ((prev_g + cg) >> 1) as u32;
                                let mb = ((prev_b + cb) >> 1) as u32;
                                *row.get_unchecked_mut(dst - 1) = 0xFF00_0000 | (mr << 16) | (mg << 8) | mb;
                            }
                            let px = 0xFF00_0000 | ((sr as u32) << 16) | ((sg as u32) << 8) | (sb as u32);
                            *row.get_unchecked_mut(dst) = px;
                            if dst + 1 < row_len {
                                *row.get_unchecked_mut(dst + 1) = px;
                            }
                            prev_r = cr;
                            prev_g = cg;
                            prev_b = cb;
                        }
                    }
                } else {
                    let ux_y = y - r.y0;
                    for k in 0..half_cols {
                        let r0 = by_row_off[k] + x2;
                        let r1 = r0 + stride;
                        let p0 = data[r0];
                        let p1 = data[r0 + 1];
                        let p2 = data[r1];
                        let p3 = data[r1 + 1];
                        let [rr, gg, bb] = match order {
                            0 => [p0, ((p1 as u16 + p2 as u16) >> 1) as u8, p3],
                            1 => [p1, ((p0 as u16 + p3 as u16) >> 1) as u8, p2],
                            2 => [p2, ((p0 as u16 + p3 as u16) >> 1) as u8, p1],
                            _ => [p3, ((p1 as u16 + p2 as u16) >> 1) as u8, p0],
                        };
                        let px = self.grade(
                            style,
                            wb0[rr as usize],
                            wb1[gg as usize],
                            wb2[bb as usize],
                            clip.x0 - r.x0 + (k as i32) * 2,
                            ux_y,
                            uw_i,
                            uh_i,
                            seed,
                        );
                        let dst = k * 2;
                        row[dst] = px;
                        if dst + 1 < row_len {
                            row[dst + 1] = px;
                        }
                    }
                }
                for dy_i in 0..rows {
                    let at = (y + dy_i) as usize * cw + clip.x0 as usize;
                    c.px[at..at + row_len].copy_from_slice(&row);
                }
                y += rows;
            }
            return;
        }

        let bw = fw / 2;
        let bh = fh / 2;
        let scale = 2i32;
        let uw_px = bh * scale;
        let uh_px = bw * scale;
        let ox = r.x0 + (r.width() - uw_px) / 2;
        let oy = r.y0 + (r.height() - uh_px) / 2;

        let mut row = vec![0xFF00_0000u32; row_len];
        let step_y = if style == Style::Gb89 { 4 } else { scale };

        let mut y = clip.y0;
        while y < clip.y1 {
            let v = y - oy;
            let bx = v.div_euclid(scale);
            let rows = (step_y - v.rem_euclid(step_y)).min(clip.y1 - y);
            if v >= 0 && v < uh_px && bx >= 0 && bx < bw {
                let mut k = 0usize;
                while k < row_len {
                    let x = clip.x0 + k as i32;
                    let u = x - ox;
                    if u < 0 || u >= uw_px {
                        row[k] = 0xFF00_0000;
                        k += 1;
                    } else {
                        let ux = u / scale;
                        let by = bh - 1 - ux;
                        let [rr, gg, bb] = if raw8 {
                            bayer_block_raw8_fast(data, stride, bx as usize, by as usize, order)
                        } else {
                            Self::bayer_block(f, bx as u32, by as u32)
                        };
                        let cr = self.wb_lut[0][rr as usize];
                        let cg = self.wb_lut[1][gg as usize];
                        let cb = self.wb_lut[2][bb as usize];
                        let px = if style == Style::Gb89 {
                            self.grade(style, cr, cg, cb, ux >> 1, bx >> 1, bh >> 1, bw >> 1, seed)
                        } else {
                            self.grade(style, cr, cg, cb, ux, bx, bh, bw, seed)
                        };
                        let run = (step_y - u.rem_euclid(step_y)) as usize;
                        let end = (k + run).min(row_len);
                        for slot in &mut row[k..end] {
                            *slot = px;
                        }
                        k = end;
                    }
                }
            } else {
                row.fill(0xFF00_0000);
            }
            for dy in 0..rows {
                let at = (y + dy) as usize * cw + clip.x0 as usize;
                c.px[at..at + row_len].copy_from_slice(&row);
            }
            y += rows;
        }
    }

    fn build_thumb(&self, f: &RawFrame, style: Style) -> Vec<u32> {
        let mut out = vec![0xFF00_0000u32; THUMB_W * THUMB_H];
        let bw = (f.info.width / 2) as i32;
        let bh = (f.info.height / 2) as i32;
        if bw <= 0 || bh <= 0 {
            return out;
        }
        let raw8 = (f.info.format & 0xff) != RAW10;
        let order = (f.info.format >> 8) & 0xff;
        let stride = f.info.stride as usize;
        let data = f.data.as_slice();
        for ty in 0..THUMB_H {
            let bx = ((ty as i32) * bw / THUMB_H as i32).clamp(0, bw - 1);
            let row_off = ty * THUMB_W;
            for tx in 0..THUMB_W {
                let ux = ((tx as i32) * bh / THUMB_W as i32).clamp(0, bh - 1);
                let by = bh - 1 - ux;
                let [rr, gg, bb] = if raw8 {
                    bayer_block_raw8_fast(data, stride, bx as usize, by as usize, order)
                } else {
                    Self::bayer_block(f, bx as u32, by as u32)
                };
                out[row_off + tx] = self.grade(
                    style,
                    self.wb_lut[0][rr as usize],
                    self.wb_lut[1][gg as usize],
                    self.wb_lut[2][bb as usize],
                    ux,
                    bx,
                    bh,
                    bw,
                    f.info.sequence,
                );
            }
        }
        out
    }
}

fn blit_thumb(thumb: &[u32], c: &mut Canvas, dst: Rect) {
    let clip = dst.intersect(c.clip());
    if clip.is_empty() || thumb.len() < THUMB_W * THUMB_H {
        return;
    }
    let dw = dst.width().max(1);
    let dh = dst.height().max(1);
    let cw = c.w;
    for y in clip.y0..clip.y1 {
        let sy = (((y - dst.y0) * THUMB_H as i32) / dh).clamp(0, THUMB_H as i32 - 1) as usize;
        let src_row = sy * THUMB_W;
        let dst_row = y as usize * cw;
        for x in clip.x0..clip.x1 {
            let sx = (((x - dst.x0) * THUMB_W as i32) / dw).clamp(0, THUMB_W as i32 - 1) as usize;
            c.px[dst_row + x as usize] = thumb[src_row + sx];
        }
    }
}

/// True 3x3 bilinear Bayer demosaic at exact RAW8 pixel (x, y) (with 1 <= x < w-1, 1 <= y < h-1).
/// Preserves full 1020x574 sensor resolution without 2x2 mosaic blockiness.
#[inline(always)]
fn bayer_pixel_raw8_bilinear(
    data: &[u8],
    stride: usize,
    max_idx: usize,
    x: usize,
    y: usize,
    order: u32,
) -> [u8; 3] {
    let mid = y * stride + x;
    if mid + stride + 1 >= max_idx || mid < stride + 1 {
        return [0, 0, 0];
    }
    // Cell phase in canonical RGGB coordinates:
    //   0 = R, 1 = Gr (R-row), 2 = Gb (B-row), 3 = B
    let phase = (((y & 1) << 1) | (x & 1)) ^ (order as usize & 3);
    let c = data[mid] as u16;
    let l = data[mid - 1] as u16;
    let r = data[mid + 1] as u16;
    let u = data[mid - stride] as u16;
    let d = data[mid + stride] as u16;
    let ul = data[mid - stride - 1] as u16;
    let ur = data[mid - stride + 1] as u16;
    let dl = data[mid + stride - 1] as u16;
    let dr = data[mid + stride + 1] as u16;
    match phase {
        0 => [c as u8, ((l + r + u + d) >> 2) as u8, ((ul + ur + dl + dr) >> 2) as u8],
        1 => [((l + r) >> 1) as u8, c as u8, ((u + d) >> 1) as u8],
        2 => [((u + d) >> 1) as u8, c as u8, ((l + r) >> 1) as u8],
        _ => [((ul + ur + dl + dr) >> 2) as u8, ((l + r + u + d) >> 2) as u8, c as u8],
    }
}

#[inline(always)]
fn bayer_block_raw8_fast(
    data: &[u8],
    stride: usize,
    bx: usize,
    by: usize,
    order: u32,
) -> [u8; 3] {
    let x = bx * 2;
    let y = by * 2;
    let r0 = y * stride + x;
    let r1 = r0 + stride;
    if r1 + 1 >= data.len() {
        return [0, 0, 0];
    }
    let p0 = data[r0];
    let p1 = data[r0 + 1];
    let p2 = data[r1];
    let p3 = data[r1 + 1];
    match order {
        0 => [p0, ((p1 as u16 + p2 as u16) >> 1) as u8, p3],
        1 => [p1, ((p0 as u16 + p3 as u16) >> 1) as u8, p2],
        2 => [p2, ((p0 as u16 + p3 as u16) >> 1) as u8, p1],
        _ => [p3, ((p1 as u16 + p2 as u16) >> 1) as u8, p0],
    }
}

#[inline(always)]
fn pack_bgra(r: u8, g: u8, b: u8) -> u32 {
    0xFF00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

#[inline(always)]
fn vignette_mul(ux: i32, uy: i32, uw: i32, uh: i32, strength: i32) -> i32 {
    let nx = ((ux * 2 - uw) << 7) / uw.max(1);
    let ny = ((uy * 2 - uh) << 7) / uh.max(1);
    let d2 = (nx * nx + ny * ny) >> 7;
    (256 - ((d2 * strength) >> 8)).clamp(32, 256)
}

#[inline(always)]
fn fast_hash(x: u32, y: u32, seed: u32) -> u32 {
    let mut h = x.wrapping_mul(374_761_393)
        ^ y.wrapping_mul(668_265_263)
        ^ seed.wrapping_mul(1_442_695_041);
    h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
    h ^ (h >> 16)
}

// ---------- Bespoke Vector Icons (Canvas primitives) ----------

fn draw_grid_icon(c: &mut Canvas, r: Rect, cols: usize, col: Color) {
    let n = if cols == 2 { 2 } else { 3 };
    let size = 30;
    let gap = if n == 2 { 6 } else { 4 };
    let sq = (size - gap * (n - 1)) / n;
    let ox = r.x0 + (r.width() - size) / 2;
    let oy = r.y0 + (r.height() - size) / 2;
    for gy in 0..n {
        for gx in 0..n {
            let x0 = ox + gx * (sq + gap);
            let y0 = oy + gy * (sq + gap);
            c.round_rect(Rect::new(x0, y0, x0 + sq, y0 + sq), 3.0, col);
        }
    }
}

fn draw_aperture_icon(c: &mut Canvas, cx: f32, cy: f32, r: f32, col: Color, dot: Color) {
    c.ring(cx, cy, r, 2.5, col);
    c.circle(cx, cy, r * 0.38, dot);
}

/// Anti-aliased rounded-corner glass mask + 1px hairline optical bezel around `r`.
/// Only touches the 4 corner squares + 4 straight 1px edges (< 0.08 ms on ARMv7).
fn mask_rounded_glass(c: &mut Canvas, r: Rect, radius: i32, bg: Color, border: Color) {
    let rad = radius as f32;
    let cw = c.w;
    let corners = [
        (r.x0, r.y0, r.x0 as f32 + rad, r.y0 as f32 + rad),
        (r.x1 - radius, r.y0, r.x1 as f32 - rad, r.y0 as f32 + rad),
        (r.x0, r.y1 - radius, r.x0 as f32 + rad, r.y1 as f32 - rad),
        (r.x1 - radius, r.y1 - radius, r.x1 as f32 - rad, r.y1 as f32 - rad),
    ];
    for &(bx, by, cx, cy) in &corners {
        for py in by..(by + radius) {
            if py < 0 || py >= c.h as i32 { continue; }
            let dy = py as f32 + 0.5 - cy;
            let row = py as usize * cw;
            for px in bx..(bx + radius) {
                if px < 0 || px >= cw as i32 { continue; }
                let dx = px as f32 + 0.5 - cx;
                let dist = (dx * dx + dy * dy).sqrt();
                if dist > rad + 0.5 {
                    c.px[row + px as usize] = bg;
                } else if dist > rad - 1.2 {
                    let t = ((dist - (rad - 1.2)) / 1.7).clamp(0.0, 1.0);
                    let cur = c.px[row + px as usize];
                    let rim = mix(cur, border, 0.75);
                    c.px[row + px as usize] = mix(rim, bg, t);
                }
            }
        }
    }
    // Straight hairline edges between the rounded corners
    c.fill(Rect::new(r.x0 + radius, r.y0, r.x1 - radius, r.y0 + 1), border);
    c.fill(Rect::new(r.x0 + radius, r.y1 - 1, r.x1 - radius, r.y1), border);
    c.fill(Rect::new(r.x0, r.y0 + radius, r.x0 + 1, r.y1 - radius), border);
    c.fill(Rect::new(r.x1 - 1, r.y0 + radius, r.x1, r.y1 - radius), border);
}

/// Recessed machined well (matching simulator `.v-well`: dark base + subtle inner top shadow + bottom sheen).
fn draw_well(c: &mut Canvas, r: Rect, radius: f32) {
    c.round_rect(r, radius, WELL);
    c.fill(Rect::new(r.x0 + radius as i32, r.y0 + 1, r.x1 - radius as i32, r.y0 + 3), rgb(8, 8, 8));
    c.fill(Rect::new(r.x0 + radius as i32, r.y1 - 1, r.x1 - radius as i32, r.y1), rgb(44, 42, 39));
}

// ---------- Persistence (/data/obskura, <= 4 KiB) ----------

fn load_state() -> (Style, u32, usize) {
    let Ok(text) = std::fs::read_to_string(STATE_PATH) else {
        return (Style::Aero, 0, 2);
    };
    let mut parts = text.split_whitespace();
    let idx = parts.next().and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
    let shots = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let cols = parts.next().and_then(|s| s.parse::<usize>().ok()).unwrap_or(2);
    (Style::from_index(idx), shots, if cols == 3 { 3 } else { 2 })
}

fn save_state(style: Style, total_shots: u32, grid_cols: usize) {
    let _ = std::fs::write(
        STATE_PATH,
        format!("{} {} {}\n", style as usize, total_shots, grid_cols),
    );
}

// ---------- Camera Reader Thread ----------

enum CamMsg {
    Frame(RawFrame),
    Error(String),
}

fn spawn_camera_thread(stop: Arc<AtomicBool>) -> mpsc::Receiver<CamMsg> {
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut cam = match Camera::open() {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(CamMsg::Error(format!("Camera open failed: {e}")));
                return;
            }
        };
        while !stop.load(Ordering::Relaxed) {
            match cam.next() {
                Ok(f) => {
                    let frame = RawFrame {
                        info: f.info,
                        data: f.data.to_vec(),
                    };
                    let _ = tx.try_send(CamMsg::Frame(frame));
                }
                Err(e) => {
                    let _ = tx.send(CamMsg::Error(format!("{e}")));
                    std::thread::sleep(Duration::from_millis(300));
                }
            }
        }
    });
    rx
}

// ---------- App State & Animated Transitions ----------

struct Snap {
    frame: RawFrame,
    style: Style,
    shot_num: u32,
    fav: bool,
    thumb: Vec<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    ConsentPending,
    ConsentDenied,
    Camera,
    Gallery,
    Lightbox(usize),
}

struct HeroAnim {
    from: Rect,
    to: Rect,
    started: Instant,
    duration_ms: f32,
    closing: bool,
    roll_idx: usize,
}

struct App {
    mode: Mode,
    style: Style,
    total_shots: u32,
    pipe: Pipeline,
    latest: Option<RawFrame>,
    cam_error: Option<String>,
    roll: Vec<Snap>,
    focused: bool,

    // Gallery state & inertial scrolling
    filter: GalleryFilter,
    grid_cols: usize,
    scroll_y: f32,
    scroll_vel: f32,
    drag_start: Option<(i32, i32, f32)>,
    last_drag_y: i32,
    last_drag_time: Instant,
    dragged: bool,

    // Lightbox drawers
    show_redevelop: bool,
    show_info: bool,

    // Tactile physics & transitions
    dial_spring: Spring,     // 0.0..4.0 smooth sliding film-stock indicator
    shutter_spring: Spring,  // 0.0 (rest) .. 1.0 (pressed)
    thumb_spring: Spring,    // 1.0 (rest) -> 1.22 (bounce on snap)
    drawer_spring: Spring,   // 0.0 (closed) .. 1.0 (open)
    gallery_spring: Spring,  // 0.0 (Camera) .. 1.0 (Gallery sheet)
    slide_spring: Spring,    // horizontal offset in px when stepping Lightbox
    shutter_at: Option<Instant>,
    toast_at: Option<Instant>,
    hero: Option<HeroAnim>,
    last_tick: Instant,

    cam_stop: Arc<AtomicBool>,
    cam_rx: Option<mpsc::Receiver<CamMsg>>,
}

impl App {
    fn new() -> Self {
        let (style, total_shots, grid_cols) = load_state();
        let now = Instant::now();
        App {
            mode: Mode::ConsentPending,
            style,
            total_shots,
            pipe: Pipeline::new(),
            latest: None,
            cam_error: None,
            roll: Vec::new(),
            focused: true,
            filter: GalleryFilter::All,
            grid_cols,
            scroll_y: 0.0,
            scroll_vel: 0.0,
            drag_start: None,
            last_drag_y: 0,
            last_drag_time: now,
            dragged: false,
            show_redevelop: false,
            show_info: false,
            dial_spring: Spring::new(style as usize as f32),
            shutter_spring: Spring::new(0.0),
            thumb_spring: Spring::new(1.0),
            drawer_spring: Spring::new(0.0),
            gallery_spring: Spring::new(0.0),
            slide_spring: Spring::new(0.0),
            shutter_at: None,
            toast_at: Some(now),
            hero: None,
            last_tick: now,
            cam_stop: Arc::new(AtomicBool::new(false)),
            cam_rx: None,
        }
    }

    fn start_camera(&mut self) {
        if self.cam_rx.is_some() {
            return;
        }
        self.cam_stop.store(false, Ordering::Relaxed);
        self.cam_rx = Some(spawn_camera_thread(self.cam_stop.clone()));
        self.mode = Mode::Camera;
        self.gallery_spring = Spring::new(0.0);
        self.toast_at = Some(Instant::now());
        self.cam_error = None;
    }

    fn snap_photo(&mut self) {
        let Some(frame) = self.latest.clone() else {
            return;
        };
        self.total_shots = self.total_shots.saturating_add(1);
        save_state(self.style, self.total_shots, self.grid_cols);
        let thumb = self.pipe.build_thumb(&frame, self.style);
        self.roll.insert(
            0,
            Snap {
                frame,
                style: self.style,
                shot_num: self.total_shots,
                fav: false,
                thumb,
            },
        );
        if self.roll.len() > MAX_ROLL {
            if let Some(pos) = self.roll.iter().rposition(|s| !s.fav) {
                self.roll.remove(pos);
            } else {
                self.roll.pop();
            }
        }
        self.shutter_at = Some(Instant::now());
        self.thumb_spring.pos = 1.28;
        self.thumb_spring.vel = 0.0;
        self.thumb_spring.target = 1.0;
    }

    fn is_animating(&self) -> bool {
        self.dial_spring.active()
            || self.shutter_spring.active()
            || self.thumb_spring.active()
            || self.drawer_spring.active()
            || self.gallery_spring.active()
            || self.slide_spring.active()
            || self.shutter_at.is_some()
            || self.toast_at.is_some()
            || self.hero.is_some()
            || self.scroll_vel.abs() > 8.0
    }

    fn step_animations(&mut self) -> bool {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f32().clamp(0.001, 0.033);
        self.last_tick = now;

        let mut dirty = false;
        dirty |= self.dial_spring.step(dt, 420.0, 28.0);
        dirty |= self.shutter_spring.step(dt, 520.0, 32.0);
        dirty |= self.thumb_spring.step(dt, 320.0, 18.0);
        dirty |= self.drawer_spring.step(dt, 360.0, 28.0);
        dirty |= self.gallery_spring.step(dt, 340.0, 30.0);
        dirty |= self.slide_spring.step(dt, 380.0, 30.0);

        // Shutter mechanical blink finishes after 210 ms
        if let Some(at) = self.shutter_at {
            if now.duration_since(at).as_millis() >= 210 {
                self.shutter_at = None;
            }
            dirty = true;
        }

        // Film-stock HUD toast fades out after 1.35 s
        if let Some(at) = self.toast_at {
            if now.duration_since(at).as_millis() >= 1350 {
                self.toast_at = None;
            }
            dirty = true;
        }

        // Hero zoom transition
        if let Some(ref h) = self.hero {
            let elapsed = now.duration_since(h.started).as_secs_f32() * 1000.0;
            dirty = true;
            if elapsed >= h.duration_ms {
                let was_closing = h.closing;
                self.hero = None;
                if was_closing {
                    self.mode = Mode::Gallery;
                }
            }
        }

        // Inertial gallery scrolling + edge damping
        if self.mode == Mode::Gallery && self.drag_start.is_none() && self.scroll_vel.abs() > 8.0 {
            let max_s = self.max_scroll(self.filtered_indices().len()) as f32;
            self.scroll_y = (self.scroll_y + self.scroll_vel * dt).clamp(0.0, max_s);
            self.scroll_vel *= (1.0 - dt * 6.5).max(0.0);
            if self.scroll_y <= 0.0 || self.scroll_y >= max_s {
                self.scroll_vel *= 0.4;
            }
            dirty = true;
        }

        dirty
    }

    fn filtered_indices(&self) -> Vec<usize> {
        self.roll
            .iter()
            .enumerate()
            .filter(|(_, s)| match self.filter {
                GalleryFilter::All => true,
                GalleryFilter::Favs => s.fav,
                GalleryFilter::Stock(st) => s.style == st,
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn grid_cell_rect(&self, list_idx: usize) -> Rect {
        let cols = self.grid_cols as i32;
        let gap = 14;
        let cell_w = (GRID_RECT.width() - gap * (cols - 1)) / cols;
        let cell_h = (cell_w * 4) / 3;
        let col = (list_idx as i32) % cols;
        let row = (list_idx as i32) / cols;
        let x0 = GRID_RECT.x0 + col * (cell_w + gap);
        let y0 = GRID_RECT.y0 + row * (cell_h + gap) - self.scroll_y.round() as i32;
        Rect::new(x0, y0, x0 + cell_w, y0 + cell_h)
    }

    fn max_scroll(&self, count: usize) -> i32 {
        if count == 0 {
            return 0;
        }
        let cols = self.grid_cols as i32;
        let rows = ((count as i32) + cols - 1) / cols;
        let gap = 14;
        let cell_w = (GRID_RECT.width() - gap * (cols - 1)) / cols;
        let cell_h = (cell_w * 4) / 3;
        let content_h = rows * cell_h + (rows - 1) * gap;
        (content_h - GRID_RECT.height()).max(0)
    }

    fn lb_stage_rect(&self) -> Rect {
        let drawer_px = (self.drawer_spring.pos * (LB_DRAWER_H as f32 + 8.0)).round() as i32;
        Rect::new(16, 156, W as i32 - 16, LB_STRIP_Y0 - 12 - drawer_px)
    }

    // ---------- Drawing ----------

    fn draw_all(&self, c: &mut Canvas, fonts: &Fonts) {
        if let Some(ref hero) = self.hero {
            let t = ease_out_cubic(
                (Instant::now().duration_since(hero.started).as_secs_f32() * 1000.0)
                    / hero.duration_ms,
            );
            // Background dims smoothly between Gallery and Lightbox obsidian
            self.draw_gallery(c, fonts);
            let dim_a = if hero.closing { 1.0 - t } else { t };
            c.round_rect_alpha(Rect::new(0, 72, W as i32, H as i32), 0.0, BG_DEEP, dim_a * 0.96);
            let cur = if hero.closing {
                lerp_rect(hero.to, hero.from, t)
            } else {
                lerp_rect(hero.from, hero.to, t)
            };
            if let Some(snap) = self.roll.get(hero.roll_idx) {
                c.round_rect(cur.inset(-3), 18.0, HAIRLINE);
                c.set_clip(cur);
                blit_thumb(&snap.thumb, c, cur);
                c.reset_clip();
            }
            return;
        }

        match self.mode {
            Mode::ConsentPending | Mode::ConsentDenied | Mode::Camera => {
                self.draw_camera_chrome(c, fonts);
                self.draw_camera_viewfinder(c, fonts);
                // Smooth slide-down exit if returning from Gallery
                if self.gallery_spring.pos > 0.02 {
                    let y_off = ((1.0 - self.gallery_spring.pos) * 900.0) as i32;
                    let sheet = Rect::new(0, (156 + y_off).min(H as i32), W as i32, H as i32);
                    c.round_rect_alpha(sheet, 28.0, BG_PAPER, self.gallery_spring.pos * 0.92);
                }
            }
            Mode::Gallery => {
                self.draw_gallery(c, fonts);
            }
            Mode::Lightbox(idx) => {
                self.draw_lightbox(c, fonts, idx);
            }
        }
    }

    fn draw_top_header(
        &self,
        c: &mut Canvas,
        fonts: &Fonts,
        bg: Color,
        left: &str,
        right: &str,
        dot: Option<Color>,
    ) {
        c.fill(Rect::new(0, 0, W as i32, 156), bg);
        let f = fonts.regular(24.0);
        let by = TOP_LEFT_BTN.y0 + (TOP_LEFT_BTN.height() + f.ascent() - f.descent()) / 2;

        // True full-pill capsules (radius = 29.0 for 58px height)
        paper::slab(c, TOP_LEFT_BTN, 29.0, SURFACE);
        f.centered(c, left, TOP_LEFT_BTN.x0, TOP_LEFT_BTN.x1, by, INK);

        paper::slab(c, TOP_RIGHT_BTN, 29.0, SURFACE);
        if let Some(dc) = dot {
            draw_aperture_icon(
                c,
                TOP_RIGHT_BTN.x0 as f32 + 30.0,
                (TOP_RIGHT_BTN.y0 + TOP_RIGHT_BTN.y1) as f32 * 0.5,
                11.0,
                INK,
                dc,
            );
            f.centered(c, right, TOP_RIGHT_BTN.x0 + 44, TOP_RIGHT_BTN.x1 - 12, by, INK);
        } else {
            f.centered(c, right, TOP_RIGHT_BTN.x0, TOP_RIGHT_BTN.x1, by, INK);
        }
    }

    fn draw_camera_chrome(&self, c: &mut Canvas, fonts: &Fonts) {
        let (r_lbl, dot) = match self.mode {
            Mode::Camera => (
                format!("Photos · {}", self.roll.len()),
                Some(self.style.accent()),
            ),
            Mode::ConsentPending => ("Permission".to_string(), Some(BRASS)),
            Mode::ConsentDenied => ("Blocked".to_string(), Some(CRIMSON)),
            _ => (String::new(), None),
        };
        self.draw_top_header(c, fonts, BG_DEEP, "‹ Home", &r_lbl, dot);

        c.fill(Rect::new(0, 156, VIEW.x0, DECK.y0), BG_DEEP);
        c.fill(Rect::new(VIEW.x1, 156, W as i32, DECK.y0), BG_DEEP);
        c.fill(DECK, BG_DEEP);

        // Symmetric concentric film-stock dial (outer r=24 = inner r=16 + 8px pad)
        draw_well(c, DIAL_TRACK, 24.0);
        let slot0 = dial_slot_rect(0, DIAL_TRACK);
        let slot_w = slot0.width();
        let ind_x0 = slot0.x0 + (self.dial_spring.pos * slot_w as f32).round() as i32;
        let ind_r = Rect::new(ind_x0, slot0.y0, ind_x0 + slot_w, slot0.y1);
        c.round_rect(ind_r, 16.0, self.style.accent());

        // Machined scale ticks cleanly separated below the dial capsule
        for t in 0..33 {
            let tx = DIAL_TRACK.x0 + 24 + t * 20;
            if tx < DIAL_TRACK.x1 - 20 {
                let tall = if t % 8 == 0 { 8 } else { 4 };
                c.fill(Rect::new(tx, DIAL_TRACK.y1 + 10, tx + 2, DIAL_TRACK.y1 + 10 + tall), DIM);
            }
        }

        let f_dial = fonts.bold(22.0);
        for (idx, st) in ALL_STYLES.iter().enumerate() {
            let r = dial_slot_rect(idx, DIAL_TRACK);
            let dist = (self.dial_spring.pos - idx as f32).abs();
            let fg = if dist < 0.45 { BG_DEEP } else { MUTED };
            let by = r.y0 + (r.height() + f_dial.ascent() - f_dial.descent()) / 2;
            f_dial.centered(c, st.code(), r.x0, r.x1, by, fg);
        }

        // Left: Latest photo thumbnail with spring bounce on snap
        let scale = self.thumb_spring.pos;
        let extra_w = ((CAM_LEFT_BTN.width() as f32 * (scale - 1.0)) * 0.5) as i32;
        let extra_h = ((CAM_LEFT_BTN.height() as f32 * (scale - 1.0)) * 0.5) as i32;
        let thumb_box = Rect::new(
            CAM_LEFT_BTN.x0 - extra_w,
            CAM_LEFT_BTN.y0 - extra_h,
            CAM_LEFT_BTN.x1 + extra_w,
            CAM_LEFT_BTN.y1 + extra_h,
        );
        paper::slab(c, thumb_box, 20.0, SURFACE);
        if let Some(last) = self.roll.first() {
            let inner = thumb_box.inset(7);
            c.set_clip(inner);
            blit_thumb(&last.thumb, c, inner);
            c.reset_clip();
            let badge = Rect::new(thumb_box.x1 - 50, thumb_box.y1 - 34, thumb_box.x1 - 8, thumb_box.y1 - 8);
            c.round_rect_alpha(badge, 8.0, BG_DEEP, 0.82);
            let f_sm = fonts.bold(19.0);
            let by = badge.y0 + (badge.height() + f_sm.ascent() - f_sm.descent()) / 2;
            f_sm.centered(c, &format!("{}", self.roll.len()), badge.x0, badge.x1, by, INK);
        } else {
            draw_grid_icon(c, thumb_box, 2, MUTED);
        }

        // Center: Machined Leica-style shutter button (physically depresses on press!)
        let press = self.shutter_spring.pos;
        c.circle(SHUTTER_CX as f32, SHUTTER_CY as f32, SHUTTER_R as f32, INK);
        c.circle(SHUTTER_CX as f32, SHUTTER_CY as f32, (SHUTTER_R - 6) as f32, BG_DEEP);
        let inner_r = (SHUTTER_R as f32 - 12.0) * (1.0 - press * 0.14);
        let inner_col = if self.latest.is_some() {
            mix(self.style.accent(), INK, press * 0.35)
        } else {
            SURFACE_HI
        };
        c.circle(SHUTTER_CX as f32, SHUTTER_CY as f32, inner_r, inner_col);
        // Subtle brass center dimple
        c.circle(SHUTTER_CX as f32, SHUTTER_CY as f32, 6.0, BG_DEEP);

        // Right: Front / Rear Camera Flip button
        let is_selfie = self.latest.as_ref().map_or(false, |f| f.info.sensor == 0x0846);
        if is_selfie {
            c.round_rect(CAM_RIGHT_BTN, 20.0, BRASS);
        } else {
            paper::slab(c, CAM_RIGHT_BTN, 20.0, SURFACE);
        }
        let f_wb = fonts.bold(22.0);
        let f_sub = fonts.regular(18.0);
        let fg = if is_selfie { BG_DEEP } else { INK };
        let fg_sub = if is_selfie { BG_DEEP } else { MUTED };
        f_wb.centered(c, "FLIP", CAM_RIGHT_BTN.x0, CAM_RIGHT_BTN.x1, CAM_RIGHT_BTN.y0 + 54, fg);
        f_sub.centered(c, if is_selfie { "SELFIE" } else { "REAR" }, CAM_RIGHT_BTN.x0, CAM_RIGHT_BTN.x1, CAM_RIGHT_BTN.y0 + 84, fg_sub);
    }

    fn draw_camera_viewfinder(&self, c: &mut Canvas, fonts: &Fonts) {
        c.set_clip(VIEW);

        match self.mode {
            Mode::ConsentPending => {
                c.fill(VIEW, BG_PAPER);
                fonts.bold(40.0).centered(c, "Obskura", 40, W as i32 - 40, 620, INK);
                fonts.regular(26.0).centered(c, "Allow camera access when prompted", 40, W as i32 - 40, 680, MUTED);
            }
            Mode::ConsentDenied => {
                c.fill(VIEW, BG_PAPER);
                fonts.bold(40.0).centered(c, "Camera Blocked", 40, W as i32 - 40, 620, CRIMSON);
                fonts.regular(26.0).centered(c, "Tap shutter to retry permission", 40, W as i32 - 40, 680, MUTED);
            }
            Mode::Camera => {
                if let Some(ref f) = self.latest {
                    self.pipe.render_viewfinder(f, self.style, c, VIEW);
                    self.draw_optical_hud(c, fonts, VIEW, self.style, None);
                } else {
                    c.fill(VIEW, rgb(12, 12, 13));
                    let msg = self.cam_error.as_deref().unwrap_or("Warming sensor...");
                    fonts.medium(28.0).centered(c, msg, 40, W as i32 - 40, 680, MUTED);
                }
            }
            _ => {}
        }

        // Mechanical two-blade shutter curtain + warm film exposure flash
        if let Some(at) = self.shutter_at {
            let ms = Instant::now().duration_since(at).as_secs_f32() * 1000.0;
            if ms < 65.0 {
                let p = ease_out_cubic(ms / 65.0);
                let blade_h = ((VIEW.height() as f32 * 0.52) * p) as i32;
                c.fill(Rect::new(VIEW.x0, VIEW.y0, VIEW.x1, VIEW.y0 + blade_h), BG_DEEP);
                c.fill(Rect::new(VIEW.x0, VIEW.y1 - blade_h, VIEW.x1, VIEW.y1), BG_DEEP);
            } else if ms < 210.0 {
                let a = (1.0 - (ms - 65.0) / 145.0).clamp(0.0, 1.0);
                c.round_rect_alpha(VIEW, 0.0, rgb(252, 246, 234), a * a * 0.78);
            }
        }

        // Rounded optical glass corners + crisp 1px bezel (matches simulator rounded-2xl glass)
        mask_rounded_glass(c, VIEW, 32, BG_DEEP, HAIRLINE);
        c.reset_clip();
    }

    fn draw_optical_hud(
        &self,
        c: &mut Canvas,
        fonts: &Fonts,
        r: Rect,
        style: Style,
        shot_num: Option<u32>,
    ) {
        // Crisp optical corner reticles
        let corner = rgb(236, 228, 212);
        let pad = 26;
        let len = 28;
        c.fill(Rect::new(r.x0 + pad, r.y0 + pad, r.x0 + pad + len, r.y0 + pad + 3), corner);
        c.fill(Rect::new(r.x0 + pad, r.y0 + pad, r.x0 + pad + 3, r.y0 + pad + len), corner);
        c.fill(Rect::new(r.x1 - pad - len, r.y0 + pad, r.x1 - pad, r.y0 + pad + 3), corner);
        c.fill(Rect::new(r.x1 - pad - 3, r.y0 + pad, r.x1 - pad, r.y0 + pad + len), corner);
        c.fill(Rect::new(r.x0 + pad, r.y1 - pad - 3, r.x0 + pad + len, r.y1 - pad), corner);
        c.fill(Rect::new(r.x0 + pad, r.y1 - pad - len, r.x0 + pad + 3, r.y1 - pad), corner);
        c.fill(Rect::new(r.x1 - pad - len, r.y1 - pad - 3, r.x1 - pad, r.y1 - pad), corner);
        c.fill(Rect::new(r.x1 - pad - 3, r.y1 - pad - len, r.x1 - pad, r.y1 - pad), corner);

        // Live optical light meter on right edge (Camera mode only)
        if shot_num.is_none() {
            let mx = r.x1 - 18;
            let my0 = r.y0 + r.height() / 2 - 96;
            let my1 = r.y0 + r.height() / 2 + 96;
            c.round_rect(Rect::new(mx, my0, mx + 6, my1), 3.0, rgb(64, 60, 56));
            let level_y = my1 - ((my1 - my0) as f32 * self.pipe.luma_meter) as i32;
            c.round_rect(Rect::new(mx - 2, level_y - 10, mx + 8, level_y + 10), 4.0, style.accent());
        }

        // Persistent subtle film-stock glass pill (brightens on stock switch)
        let toast_alpha = if let Some(at) = self.toast_at {
            let ms = Instant::now().duration_since(at).as_secs_f32() * 1000.0;
            if ms < 160.0 {
                0.78 + 0.22 * (ms / 160.0)
            } else if ms < 950.0 {
                1.0
            } else {
                0.78 + 0.22 * (1.0 - (ms - 950.0) / 400.0).clamp(0.0, 1.0)
            }
        } else {
            0.78
        };

        let f_tag = fonts.bold(20.0);
        let txt = match shot_num {
            Some(n) => format!("#{:02}  {}", n, style.label()),
            None => style.label().to_string(),
        };
        let tw = f_tag.width(&txt) + 34;
        let tag_r = Rect::new(r.x0 + 26, r.y1 - 68, r.x0 + 26 + tw, r.y1 - 24);
        c.round_rect_alpha(tag_r, 14.0, BG_DEEP, 0.78 * toast_alpha);
        let by = tag_r.y0 + (tag_r.height() + f_tag.ascent() - f_tag.descent()) / 2;
        f_tag.draw(c, &txt, tag_r.x0 + 16, by, INK);

        // LOMO glowing analog date imprint
        if style == Style::Lomo {
            fonts.bold(26.0).draw(c, "'74  11  28", r.x1 - 204, r.y1 - 36, rgb(255, 118, 36));
        }
    }

    fn draw_gallery(&self, c: &mut Canvas, fonts: &Fonts) {
        c.fill(Rect::new(0, 0, W as i32, H as i32), BG_PAPER);
        self.draw_top_header(c, fonts, BG_PAPER, "‹ Home", "Camera", Some(BRASS));

        let slide_y = ((1.0 - self.gallery_spring.pos) * 140.0) as i32;
        let indices = self.filtered_indices();

        // Subheader (y >= 156)
        fonts.bold(42.0).draw(c, "Darkroom", 28, 200 + slide_y / 3, INK);
        let sub = format!(
            "{} print{} · Contact Sheet",
            indices.len(),
            if indices.len() == 1 { "" } else { "s" }
        );
        fonts.regular(23.0).draw(c, &sub, 28, 230 + slide_y / 3, MUTED);

        // Geometric 2-Col / 3-Col Grid Icon button
        paper::slab(c, GRID_TOGGLE_BTN, 18.0, SURFACE);
        draw_grid_icon(c, GRID_TOGGLE_BTN, self.grid_cols, INK);

        // Filter strip
        let f_chip = fonts.bold(19.0);
        for (idx, flt) in ALL_FILTERS.iter().enumerate() {
            let r = filter_rect(idx);
            let active = *flt == self.filter;
            let (lbl, accent) = match flt {
                GalleryFilter::All => ("ALL", INK),
                GalleryFilter::Favs => ("★", BRASS),
                GalleryFilter::Stock(st) => (st.code(), st.accent()),
            };
            if active {
                c.round_rect(r, 18.0, accent);
            } else {
                paper::slab(c, r, 18.0, SURFACE);
            }
            let cy = r.y0 + (r.height() + f_chip.ascent() - f_chip.descent()) / 2;
            f_chip.centered(c, lbl, r.x0, r.x1, cy, if active { BG_DEEP } else { INK });
        }

        // Scrollable Darkroom Contact Sheet (strictly clipped to GRID_RECT)
        c.set_clip(GRID_RECT);
        if indices.is_empty() {
            fonts.medium(30.0).centered(c, "No prints on this roll", 40, W as i32 - 40, 740, MUTED);
            fonts.regular(23.0).centered(c, "Tap Camera above to shoot", 40, W as i32 - 40, 788, DIM);
        } else {
            let f_num = fonts.bold(19.0);
            for (list_idx, &roll_idx) in indices.iter().enumerate() {
                let cell = self.grid_cell_rect(list_idx).offset(0, slide_y);
                if cell.y1 < GRID_RECT.y0 || cell.y0 > GRID_RECT.y1 {
                    continue;
                }
                let snap = &self.roll[roll_idx];
                // Subtle darkroom mount frame
                c.round_rect(cell, 16.0, BG_DEEP);
                let inner = cell.inset(5);
                blit_thumb(&snap.thumb, c, inner);

                // Minimal contact-sheet proof strip
                let bar = Rect::new(inner.x0 + 6, inner.y1 - 34, inner.x1 - 6, inner.y1 - 6);
                c.round_rect_alpha(bar, 8.0, BG_DEEP, 0.78);
                c.circle(bar.x0 as f32 + 13.0, (bar.y0 + bar.y1) as f32 * 0.5, 4.5, snap.style.accent());
                let ty = bar.y0 + (bar.height() + f_num.ascent() - f_num.descent()) / 2;
                let left_txt = format!("{:02}", snap.shot_num);
                f_num.draw(c, &left_txt, bar.x0 + 24, ty, INK);
                let right_txt = if snap.fav { "★" } else { snap.style.code() };
                let rw = f_num.width(right_txt);
                f_num.draw(c, right_txt, bar.x1 - rw - 8, ty, if snap.fav { BRASS } else { MUTED });
            }
        }
        c.reset_clip();
    }

    fn draw_lightbox(&self, c: &mut Canvas, fonts: &Fonts, list_idx: usize) {
        c.fill(Rect::new(0, 0, W as i32, H as i32), BG_DEEP);
        let indices = self.filtered_indices();
        if indices.is_empty() {
            return;
        }
        let clamped = list_idx.min(indices.len() - 1);
        let snap = &self.roll[indices[clamped]];

        let counter = format!("#{:02} · {}/{}", snap.shot_num, clamped + 1, indices.len());
        self.draw_top_header(c, fonts, BG_DEEP, "‹ Roll", &counter, Some(snap.style.accent()));

        // Full-res negative stage with horizontal slide spring + rounded glass bezel
        let stage = self.lb_stage_rect();
        let dx = self.slide_spring.pos.round() as i32;
        let shifted = stage.offset(dx, 0);
        c.set_clip(stage);
        self.pipe.render_viewfinder(&snap.frame, snap.style, c, shifted);
        self.draw_optical_hud(c, fonts, shifted, snap.style, Some(snap.shot_num));
        mask_rounded_glass(c, stage, 32, BG_DEEP, HAIRLINE);
        c.reset_clip();

        // Smoothly sliding Re-Develop / Info drawer
        let dp = self.drawer_spring.pos;
        if dp > 0.02 {
            let full_drawer = Rect::new(16, LB_STRIP_Y0 - LB_DRAWER_H - 4, W as i32 - 16, LB_STRIP_Y0 - 6);
            let slide_off = ((1.0 - dp) * LB_DRAWER_H as f32).round() as i32;
            let drawer = full_drawer.offset(0, slide_off);
            c.set_clip(full_drawer);
            c.round_rect(drawer, 20.0, BG_PAPER);
            if self.show_redevelop {
                fonts.bold(19.0).draw(c, "RE-DEVELOP RAW NEGATIVE", drawer.x0 + 20, drawer.y0 + 32, MUTED);
                let track = Rect::new(drawer.x0 + 10, drawer.y0 + 44, drawer.x1 - 10, drawer.y1 - 8);
                c.round_rect(track, 18.0, WELL);
                let f_pill = fonts.bold(21.0);
                for (idx, st) in ALL_STYLES.iter().enumerate() {
                    let r = dial_slot_rect(idx, track);
                    let active = *st == snap.style;
                    if active {
                        c.round_rect(r, 14.0, st.accent());
                    }
                    let by = r.y0 + (r.height() + f_pill.ascent() - f_pill.descent()) / 2;
                    f_pill.centered(c, st.code(), r.x0, r.x1, by, if active { BG_DEEP } else { MUTED });
                }
            } else if self.show_info {
                let f_k = fonts.medium(21.0);
                let f_v = fonts.bold(21.0);
                let x_l = drawer.x0 + 22;
                let x_r = drawer.x1 - 22;
                f_k.draw(c, "Sensor", x_l, drawer.y0 + 38, MUTED);
                let s_val = format!("Hi-1336 · {}x{} RAW8", snap.frame.info.width, snap.frame.info.height);
                f_v.draw(c, &s_val, x_r - f_v.width(&s_val), drawer.y0 + 38, INK);

                f_k.draw(c, "Film Stock", x_l, drawer.y0 + 76, MUTED);
                let st_val = snap.style.label();
                f_v.draw(c, st_val, x_r - f_v.width(st_val), drawer.y0 + 76, snap.style.accent());

                f_k.draw(c, "Negative", x_l, drawer.y0 + 112, MUTED);
                let n_val = format!("Shot #{:02} · {} KB raw", snap.shot_num, snap.frame.data.len() / 1024);
                f_v.draw(c, &n_val, x_r - f_v.width(&n_val), drawer.y0 + 112, INK);
            }
            c.reset_clip();
        }

        // Filmstrip Scrubber
        let strip_r = Rect::new(16, LB_STRIP_Y0, W as i32 - 16, LB_STRIP_Y1);
        c.round_rect(strip_r, 16.0, WELL);
        let slot_w = 78;
        let slot_gap = 10;
        let total_w = indices.len() as i32 * (slot_w + slot_gap) - slot_gap;
        let start_x = if total_w < strip_r.width() {
            strip_r.x0 + (strip_r.width() - total_w) / 2
        } else {
            (W as i32 / 2) - (clamped as i32) * (slot_w + slot_gap) - slot_w / 2
        };
        c.set_clip(strip_r);
        for (i, &roll_idx) in indices.iter().enumerate() {
            let x0 = start_x + (i as i32) * (slot_w + slot_gap);
            let cell = Rect::new(x0, LB_STRIP_Y0 + 8, x0 + slot_w, LB_STRIP_Y1 - 8);
            if cell.x1 < strip_r.x0 || cell.x0 > strip_r.x1 {
                continue;
            }
            if i == clamped {
                c.round_rect(cell, 8.0, INK);
                blit_thumb(&self.roll[roll_idx].thumb, c, cell.inset(4));
            } else {
                blit_thumb(&self.roll[roll_idx].thumb, c, cell.inset(3));
            }
        }
        c.reset_clip();

        // Bottom 4-button Action Bar
        let f_act = fonts.medium(23.0);
        let actions = [
            (if snap.fav { "★ Fav" } else { "☆ Fav" }, if snap.fav { BRASS } else { INK }, false),
            ("Develop", if self.show_redevelop { BG_DEEP } else { INK }, self.show_redevelop),
            ("Info", if self.show_info { BG_DEEP } else { INK }, self.show_info),
            ("Drop", CRIMSON, false),
        ];
        for (idx, (lbl, col, hi)) in actions.iter().enumerate() {
            let r = lb_action_rect(idx);
            if *hi {
                c.round_rect(r, 18.0, INK);
            } else {
                paper::slab(c, r, 18.0, SURFACE);
            }
            let by = r.y0 + (r.height() + f_act.ascent() - f_act.descent()) / 2;
            f_act.centered(c, lbl, r.x0, r.x1, by, *col);
        }
    }

    // ---------- Touch Handling ----------

    fn handle_touch_down(&mut self, x: i32, y: i32) -> (bool, bool) {
        if self.hero.is_some() {
            return (false, false);
        }
        // Physical shutter press feedback
        if self.mode == Mode::Camera {
            let dx = x - SHUTTER_CX;
            let dy = y - SHUTTER_CY;
            if dx * dx + dy * dy <= (SHUTTER_R + 14) * (SHUTTER_R + 14) {
                self.shutter_spring.target = 1.0;
                return (true, false);
            }
        }
        if self.mode == Mode::Gallery && GRID_RECT.contains(x, y) {
            self.drag_start = Some((x, y, self.scroll_y));
            self.last_drag_y = y;
            self.last_drag_time = Instant::now();
            self.scroll_vel = 0.0;
            self.dragged = false;
            return (false, false);
        }
        self.handle_tap(x, y)
    }

    fn handle_touch_move(&mut self, _x: i32, y: i32) -> bool {
        if self.mode != Mode::Gallery {
            return false;
        }
        let Some((_sx, sy, start_scroll)) = self.drag_start else {
            return false;
        };
        let dy = sy - y;
        if dy.abs() > 14 {
            self.dragged = true;
        }
        if self.dragged {
            let now = Instant::now();
            let dt = now.duration_since(self.last_drag_time).as_secs_f32().max(0.004);
            let inst_vel = (self.last_drag_y - y) as f32 / dt;
            self.scroll_vel = self.scroll_vel * 0.5 + inst_vel * 0.5;
            self.last_drag_y = y;
            self.last_drag_time = now;

            let max_s = self.max_scroll(self.filtered_indices().len()) as f32;
            let next = (start_scroll + dy as f32).clamp(0.0, max_s);
            if (next - self.scroll_y).abs() >= 0.5 {
                self.scroll_y = next;
                return true;
            }
        }
        false
    }

    fn handle_touch_up(&mut self, x: i32, y: i32) -> (bool, bool) {
        // Release physical shutter button -> snap!
        if self.shutter_spring.target > 0.5 {
            self.shutter_spring.target = 0.0;
            let dx = x - SHUTTER_CX;
            let dy = y - SHUTTER_CY;
            if self.mode == Mode::Camera && dx * dx + dy * dy <= (SHUTTER_R + 36) * (SHUTTER_R + 36)
            {
                self.snap_photo();
            }
            return (true, true);
        }

        if self.mode == Mode::Gallery {
            let was_drag = self.dragged;
            let had_start = self.drag_start.take().is_some();
            self.dragged = false;
            if had_start && !was_drag {
                return self.handle_gallery_grid_tap(x, y);
            }
        }
        (false, false)
    }

    fn handle_gallery_grid_tap(&mut self, x: i32, y: i32) -> (bool, bool) {
        let indices = self.filtered_indices();
        for (list_idx, &roll_idx) in indices.iter().enumerate() {
            let cell = self.grid_cell_rect(list_idx);
            if cell.contains(x, y) {
                self.show_redevelop = false;
                self.show_info = false;
                self.drawer_spring = Spring::new(0.0);
                self.slide_spring = Spring::new(0.0);
                self.mode = Mode::Lightbox(list_idx);
                self.hero = Some(HeroAnim {
                    from: cell,
                    to: self.lb_stage_rect(),
                    started: Instant::now(),
                    duration_ms: 230.0,
                    closing: false,
                    roll_idx,
                });
                return (true, true);
            }
        }
        (false, false)
    }

    fn open_gallery(&mut self) {
        self.mode = Mode::Gallery;
        self.scroll_y = 0.0;
        self.scroll_vel = 0.0;
        self.gallery_spring.pos = 0.0;
        self.gallery_spring.target = 1.0;
    }

    fn open_camera(&mut self) {
        self.mode = Mode::Camera;
        self.gallery_spring.pos = 1.0;
        self.gallery_spring.target = 0.0;
    }

    fn handle_tap(&mut self, x: i32, y: i32) -> (bool, bool) {
        match self.mode {
            Mode::ConsentPending | Mode::ConsentDenied | Mode::Camera => {
                if TOP_LEFT_BTN.contains(x, y) {
                    violet::home();
                    return (false, false);
                }
                if TOP_RIGHT_BTN.contains(x, y) && self.mode == Mode::Camera {
                    self.open_gallery();
                    return (true, true);
                }
                if DIAL_TRACK.contains(x, y) {
                    for (idx, st) in ALL_STYLES.iter().enumerate() {
                        if dial_slot_rect(idx, DIAL_TRACK).contains(x, y) {
                            self.style = *st;
                            self.dial_spring.target = idx as f32;
                            self.toast_at = Some(Instant::now());
                            save_state(self.style, self.total_shots, self.grid_cols);
                            return (true, true);
                        }
                    }
                }
                let dx = x - SHUTTER_CX;
                let dy = y - SHUTTER_CY;
                if self.mode == Mode::ConsentDenied
                    && dx * dx + dy * dy <= (SHUTTER_R + 14) * (SHUTTER_R + 14)
                {
                    self.mode = Mode::ConsentPending;
                    return (true, true);
                }
                if CAM_LEFT_BTN.contains(x, y) && self.mode == Mode::Camera {
                    self.open_gallery();
                    return (true, true);
                }
                if CAM_RIGHT_BTN.contains(x, y) && self.mode == Mode::Camera {
                    let _ = violet::sys("camera flip");
                    self.pipe.gains = [1.45, 1.0, 1.45];
                    self.pipe.rebuild_wb();
                    self.latest = None;
                    return (true, true);
                }
                (false, false)
            }
            Mode::Gallery => {
                if TOP_LEFT_BTN.contains(x, y) {
                    violet::home();
                    return (false, false);
                }
                if TOP_RIGHT_BTN.contains(x, y) {
                    self.open_camera();
                    return (true, true);
                }
                if GRID_TOGGLE_BTN.contains(x, y) {
                    self.grid_cols = if self.grid_cols == 2 { 3 } else { 2 };
                    self.scroll_y = 0.0;
                    self.scroll_vel = 0.0;
                    save_state(self.style, self.total_shots, self.grid_cols);
                    return (true, true);
                }
                for (idx, flt) in ALL_FILTERS.iter().enumerate() {
                    if filter_rect(idx).contains(x, y) {
                        self.filter = *flt;
                        self.scroll_y = 0.0;
                        self.scroll_vel = 0.0;
                        return (true, true);
                    }
                }
                (false, false)
            }
            Mode::Lightbox(list_idx) => {
                let indices = self.filtered_indices();
                if indices.is_empty() {
                    self.mode = Mode::Gallery;
                    return (true, true);
                }
                let clamped = list_idx.min(indices.len() - 1);
                let roll_idx = indices[clamped];

                if TOP_LEFT_BTN.contains(x, y) {
                    self.hero = Some(HeroAnim {
                        from: self.grid_cell_rect(clamped),
                        to: self.lb_stage_rect(),
                        started: Instant::now(),
                        duration_ms: 210.0,
                        closing: true,
                        roll_idx,
                    });
                    return (true, true);
                }

                // Re-develop drawer taps
                if self.show_redevelop && self.drawer_spring.pos > 0.7 {
                    let drawer = Rect::new(16, LB_STRIP_Y0 - LB_DRAWER_H - 4, W as i32 - 16, LB_STRIP_Y0 - 6);
                    let track = Rect::new(drawer.x0 + 10, drawer.y0 + 44, drawer.x1 - 10, drawer.y1 - 8);
                    for (idx, st) in ALL_STYLES.iter().enumerate() {
                        if dial_slot_rect(idx, track).contains(x, y) {
                            let new_thumb = self.pipe.build_thumb(&self.roll[roll_idx].frame, *st);
                            self.roll[roll_idx].style = *st;
                            self.roll[roll_idx].thumb = new_thumb;
                            return (true, true);
                        }
                    }
                }

                // Filmstrip scrubber taps
                let strip_r = Rect::new(16, LB_STRIP_Y0, W as i32 - 16, LB_STRIP_Y1);
                if strip_r.contains(x, y) {
                    let slot_w = 78;
                    let slot_gap = 10;
                    let total_w = indices.len() as i32 * (slot_w + slot_gap) - slot_gap;
                    let start_x = if total_w < strip_r.width() {
                        strip_r.x0 + (strip_r.width() - total_w) / 2
                    } else {
                        (W as i32 / 2) - (clamped as i32) * (slot_w + slot_gap) - slot_w / 2
                    };
                    for i in 0..indices.len() {
                        let x0 = start_x + (i as i32) * (slot_w + slot_gap);
                        if x >= x0 && x <= x0 + slot_w && i != clamped {
                            self.slide_spring.pos = if i > clamped { 180.0 } else { -180.0 };
                            self.slide_spring.target = 0.0;
                            self.mode = Mode::Lightbox(i);
                            return (true, true);
                        }
                    }
                }

                // Bottom 4-button action bar
                if lb_action_rect(0).contains(x, y) {
                    self.roll[roll_idx].fav = !self.roll[roll_idx].fav;
                    return (true, true);
                }
                if lb_action_rect(1).contains(x, y) {
                    self.show_redevelop = !self.show_redevelop;
                    if self.show_redevelop {
                        self.show_info = false;
                    }
                    self.drawer_spring.target = if self.show_redevelop || self.show_info { 1.0 } else { 0.0 };
                    return (true, true);
                }
                if lb_action_rect(2).contains(x, y) {
                    self.show_info = !self.show_info;
                    if self.show_info {
                        self.show_redevelop = false;
                    }
                    self.drawer_spring.target = if self.show_redevelop || self.show_info { 1.0 } else { 0.0 };
                    return (true, true);
                }
                if lb_action_rect(3).contains(x, y) {
                    self.roll.remove(roll_idx);
                    let remaining = self.filtered_indices().len();
                    if remaining == 0 {
                        self.mode = Mode::Gallery;
                    } else {
                        self.mode = Mode::Lightbox(clamped.min(remaining - 1));
                    }
                    return (true, true);
                }

                // Stage left/right edge taps for Prev / Next with horizontal slide spring
                let stage = self.lb_stage_rect();
                if stage.contains(x, y) && indices.len() > 1 {
                    if x < stage.x0 + 180 {
                        let prev = if clamped == 0 { indices.len() - 1 } else { clamped - 1 };
                        self.slide_spring.pos = -220.0;
                        self.slide_spring.target = 0.0;
                        self.mode = Mode::Lightbox(prev);
                        return (true, true);
                    } else if x > stage.x1 - 180 {
                        let next = (clamped + 1) % indices.len();
                        self.slide_spring.pos = 220.0;
                        self.slide_spring.target = 0.0;
                        self.mode = Mode::Lightbox(next);
                        return (true, true);
                    }
                }
                (false, false)
            }
        }
    }
}

fn main() {
    let mut screen = Screen::open().expect("open /dev/violet/screen");
    let events = violet::events().expect("open /dev/violet/events");
    let fonts = Fonts::regular_and_bold();
    let mut app = App::new();

    {
        let mut c = screen.canvas();
        app.draw_all(&mut c, &fonts);
        screen.show_all(&c);
    }

    let mut last_consent_poll = Instant::now() - Duration::from_secs(1);

    loop {
        if app.mode == Mode::ConsentPending
            && last_consent_poll.elapsed() >= Duration::from_millis(150)
        {
            last_consent_poll = Instant::now();
            match violet::sys("consent camera").as_str() {
                "allow" => {
                    app.start_camera();
                    let mut c = screen.canvas();
                    app.draw_all(&mut c, &fonts);
                    screen.show_all(&c);
                }
                "deny" => {
                    app.mode = Mode::ConsentDenied;
                    let mut c = screen.canvas();
                    app.draw_all(&mut c, &fonts);
                    screen.show_all(&c);
                }
                _ => {}
            }
        }

        let mut redraw_full = false;
        let mut redraw_view = false;
        let wait = if app.focused && (app.mode == Mode::Camera || app.is_animating()) {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(60)
        };

        if let Ok(first) = events.recv_timeout(wait) {
            let mut batch = vec![first];
            while let Ok(more) = events.try_recv() {
                batch.push(more);
            }
            for e in batch {
                if e.focus_gained() {
                    app.focused = true;
                    redraw_full = true;
                } else if e.kind == violet::device::LIFECYCLE && e.value == FOCUS_LOST {
                    app.focused = false;
                } else if e.kind == violet::device::LIFECYCLE && e.value == QUIT {
                    app.cam_stop.store(true, Ordering::Relaxed);
                    return;
                } else if e.low_memory() {
                    while app.roll.len() > 2 {
                        app.roll.pop();
                    }
                    if let Mode::Lightbox(_) = app.mode {
                        app.mode = Mode::Gallery;
                    }
                    redraw_full = true;
                } else if e.kind == TOUCH_DOWN {
                    let (rf, rv) = app.handle_touch_down(e.x, e.y);
                    redraw_full |= rf;
                    redraw_view |= rv;
                } else if e.kind == TOUCH_MOVE {
                    redraw_full |= app.handle_touch_move(e.x, e.y);
                } else if e.kind == TOUCH_UP {
                    let (rf, rv) = app.handle_touch_up(e.x, e.y);
                    redraw_full |= rf;
                    redraw_view |= rv;
                } else if e.kind == KEY_DOWN && (e.code == 1 || e.code == 2) {
                    if app.mode == Mode::Camera {
                        app.snap_photo();
                        redraw_full = true;
                    }
                }
            }
        }

        if app.step_animations() {
            redraw_full = true;
        }

        let mut got_new_frame = false;
        if let Some(ref rx) = app.cam_rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    CamMsg::Frame(f) => {
                        let sensor_changed = app
                            .latest
                            .as_ref()
                            .map_or(true, |prev| prev.info.sensor != f.info.sensor);
                        app.pipe.update_wb(&f);
                        app.latest = Some(f);
                        app.cam_error = None;
                        got_new_frame = true;
                        if sensor_changed {
                            redraw_full = true;
                        }
                    }
                    CamMsg::Error(err) => {
                        app.cam_error = Some(err);
                        redraw_view = true;
                    }
                }
            }
        }

        if app.mode == Mode::Camera && got_new_frame {
            redraw_view = true;
        }

        if app.focused && (redraw_full || redraw_view) {
            let mut c = screen.canvas();
            if redraw_full {
                app.draw_all(&mut c, &fonts);
                screen.show_all(&c);
            } else if app.mode == Mode::Camera {
                app.draw_camera_viewfinder(&mut c, &fonts);
                screen.show(&c, VIEW);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use violet::camera::RAW8;

    fn make_synthetic_frame(w: u32, h: u32, order: u32) -> RawFrame {
        let mut data = vec![0u8; (w * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let is_odd_x = x & 1;
                let is_odd_y = y & 1;
                let val = match (order, is_odd_y, is_odd_x) {
                    (0, 0, 0) | (1, 0, 1) | (2, 1, 0) | (3, 1, 1) => 180,
                    (0, 1, 1) | (1, 1, 0) | (2, 0, 1) | (3, 0, 0) => 90,
                    _ => 120,
                };
                data[(y * w + x) as usize] = val;
            }
        }
        RawFrame {
            info: Info {
                sequence: 7,
                width: w,
                height: h,
                stride: w,
                format: RAW8 | (order << 8),
                sensor: 0x1336,
                state: 2,
            },
            data,
        }
    }

    #[test]
    fn spring_converges_smoothly_to_target() {
        let mut s = Spring::new(0.0);
        s.target = 3.0;
        for _ in 0..120 {
            s.step(0.016, 420.0, 28.0);
        }
        assert!((s.pos - 3.0).abs() < 0.01);
        assert!(!s.active());
    }

    #[test]
    fn all_bayer_orders_demosaic_consistently() {
        for order in 0..4 {
            let f = make_synthetic_frame(64, 48, order);
            let slow = Pipeline::bayer_block(&f, 5, 5);
            let fast = bayer_block_raw8_fast(&f.data, f.info.stride as usize, 5, 5, order);
            assert_eq!(slow, [180, 120, 90]);
            assert_eq!(fast, [180, 120, 90]);
        }
    }

    #[test]
    fn all_states_and_transitions_render_cleanly() {
        let mut app = App::new();
        app.mode = Mode::Camera;
        app.latest = Some(make_synthetic_frame(320, 240, 2));
        app.snap_photo();
        app.style = Style::Lomo;
        app.dial_spring.target = 3.0;
        app.snap_photo();

        let fonts = Fonts::load();
        let mut canvas = Canvas::new(W, H);

        // Camera + shutter curtain + toast
        app.draw_all(&mut canvas, &fonts);
        // Gallery slide-in
        app.open_gallery();
        app.step_animations();
        app.draw_all(&mut canvas, &fonts);
        // Hero zoom into Lightbox
        app.handle_gallery_grid_tap(100, 420);
        assert!(app.hero.is_some());
        app.draw_all(&mut canvas, &fonts);
        // Lightbox + Re-Develop drawer
        app.hero = None;
        app.show_redevelop = true;
        app.drawer_spring = Spring::new(1.0);
        app.draw_all(&mut canvas, &fonts);
    }
}
