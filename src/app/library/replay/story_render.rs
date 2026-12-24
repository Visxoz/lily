//! Replay Story palettes and stage backdrops, drawn in software.

use std::sync::OnceLock;

use slint::{Color, Rgba8Pixel, SharedPixelBuffer};

use crate::{
    api, images,
    lru::LruCache,
    settings::{ReplayStorySlide, ReplayYearStory},
};

/// Small, as the GPU stretches it smoothly over the window.
pub(super) const LIVE_BACKDROP_W: u32 = 640;
pub(super) const LIVE_BACKDROP_H: u32 = 360;
/// The saved picture, and its pixels to the slide's 1280x720 points.
pub(super) const EXPORT_W: u32 = 1920;
pub(super) const EXPORT_H: u32 = 1080;
pub(super) const EXPORT_SCALE: f32 = 1.5;

const PALETTE_CACHE_CAP: usize = 12;
const GRAIN_EDGE: usize = 128;

/// Normalised sRGB colour in `[0.0, 1.0]` for lossless palette blending.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Rgb {
    pub r: f32,
    pub g: f32,
    pub b: f32,
}

impl Rgb {
    pub const WHITE: Self = Self::new(1.0, 1.0, 1.0);
    pub const BLACK: Self = Self::new(0.0, 0.0, 0.0);
    /// Deep charcoal-indigo ink shared across light pearl chrome and Listener Profile.
    pub const LIGHT_INK: Self = Self::new(0.11, 0.08, 0.20);
    pub const LIGHT_SECONDARY: Self = Self::new(0.30, 0.25, 0.42);
    #[cfg(test)]
    pub const LILY_FALLBACK: Self = Self::new(0.84, 0.36, 0.69);

    #[inline]
    pub const fn new(r: f32, g: f32, b: f32) -> Self {
        Self { r, g, b }
    }

    /// Blends `self` with `other` keeping `weight` of `self` and `1 - weight` of `other`.
    #[inline]
    pub fn mix(self, other: Self, weight: f32) -> Self {
        let inv = 1.0 - weight;
        Self {
            r: (self.r * weight + other.r * inv).clamp(0.0, 1.0),
            g: (self.g * weight + other.g * inv).clamp(0.0, 1.0),
            b: (self.b * weight + other.b * inv).clamp(0.0, 1.0),
        }
    }

    #[inline]
    pub fn from_color(c: Color) -> Self {
        Self {
            r: f32::from(c.red()) / 255.0,
            g: f32::from(c.green()) / 255.0,
            b: f32::from(c.blue()) / 255.0,
        }
    }

    #[inline]
    pub fn to_color(self) -> Color {
        Color::from_rgb_u8(to_u8(self.r), to_u8(self.g), to_u8(self.b))
    }

    #[inline]
    pub fn with_alpha(self, alpha: f32) -> Color {
        Color::from_argb_u8(to_u8(alpha), to_u8(self.r), to_u8(self.g), to_u8(self.b))
    }
}

#[inline]
fn to_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// Default vivid four-hue harmonic ramp used for chapters and dayparts.
const DEFAULT_CHAPTER_RAMP: [Rgb; 4] = [
    Rgb::new(0.36, 0.95, 0.80),
    Rgb::new(1.00, 0.50, 0.58),
    Rgb::new(1.00, 0.80, 0.36),
    Rgb::new(0.54, 0.74, 1.00),
];

/// Resolved jewel-tone or iridescent pearl palette for one Replay slide.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct StoryPalette {
    pub is_light_chrome: bool,
    pub accent: Rgb,
    pub secondary_accent: Rgb,
    pub glow: Rgb,
    pub text: Rgb,
    pub mesh: [Rgb; 16],
}

impl StoryPalette {
    pub fn resolved(
        slide: ReplayStorySlide,
        vivid_artwork: Option<Rgb>,
        fallback_accent: Rgb,
    ) -> Self {
        let world = World::for_slide(slide);
        let hint = vivid_artwork.or((slide == ReplayStorySlide::Cover).then_some(fallback_accent));
        let accent = infuse_accent(world.accent, hint, world.is_light_chrome, 0.18);
        let secondary_accent =
            infuse_accent(world.secondary_accent, hint, world.is_light_chrome, 0.14);
        let glow = infuse_glow(world.glow, vivid_artwork, world.is_light_chrome);
        let mesh = infuse_mesh(world.mesh, vivid_artwork, world.is_light_chrome);
        let text = if world.is_light_chrome {
            Rgb::LIGHT_INK
        } else {
            Rgb::WHITE
        };
        Self {
            is_light_chrome: world.is_light_chrome,
            accent,
            secondary_accent,
            glow,
            text,
            mesh,
        }
    }

    /// A slide's chapter ramp, which never depends on artwork.
    pub fn ramp_for(slide: ReplayStorySlide) -> [Rgb; 4] {
        World::for_slide(slide).chapter_ramp
    }

    #[inline]
    pub fn text_color(&self) -> Color {
        self.text.to_color()
    }

    #[inline]
    pub fn text_secondary_color(&self) -> Color {
        if self.is_light_chrome {
            Rgb::LIGHT_SECONDARY.to_color()
        } else {
            Rgb::WHITE.with_alpha(0.76)
        }
    }

    #[inline]
    pub fn accent_color(&self) -> Color {
        self.accent.to_color()
    }

    #[inline]
    pub fn secondary_accent_color(&self) -> Color {
        self.secondary_accent.to_color()
    }

    #[inline]
    pub fn hairline_color(&self) -> Color {
        self.text
            .with_alpha(if self.is_light_chrome { 0.14 } else { 0.18 })
    }

    #[inline]
    pub fn card_surface_color(&self) -> Color {
        if self.is_light_chrome {
            Rgb::WHITE.with_alpha(0.74)
        } else {
            Rgb::WHITE.with_alpha(0.09)
        }
    }

    /// Canonical cover URL driving each slide's subtle artwork colour infusion.
    pub fn anchor_artwork_url(slide: ReplayStorySlide, story: &ReplayYearStory) -> Option<&str> {
        let year_anchor = || {
            story
                .top_songs
                .first()
                .and_then(|s| s.thumbnail.as_deref())
                .or_else(|| {
                    story
                        .top_albums
                        .first()
                        .and_then(|a| a.thumbnail.as_deref())
                })
                .or_else(|| story.collage_thumbnails.first().map(String::as_str))
        };
        match slide {
            ReplayStorySlide::Cover
            | ReplayStorySlide::Totals
            | ReplayStorySlide::Consistency
            | ReplayStorySlide::Rhythm
            | ReplayStorySlide::Persona
            | ReplayStorySlide::Finale => year_anchor(),
            ReplayStorySlide::FirstPlay => story
                .opening_track
                .as_ref()
                .and_then(|o| o.thumbnail.as_deref())
                .or_else(year_anchor),
            ReplayStorySlide::TopSongs => story
                .top_songs
                .first()
                .and_then(|s| s.thumbnail.as_deref())
                .or_else(year_anchor),
            ReplayStorySlide::TopArtists => story
                .top_artists
                .first()
                .and_then(|a| a.thumbnail.as_deref())
                .or_else(year_anchor),
            ReplayStorySlide::TopAlbums => story
                .top_albums
                .first()
                .and_then(|a| a.thumbnail.as_deref())
                .or_else(year_anchor),
            ReplayStorySlide::MonthlyArc => story
                .busiest_month_index
                .and_then(|i| story.months.get(i))
                .and_then(|m| m.top_track.as_ref())
                .and_then(|t| t.thumbnail.as_deref())
                .or_else(year_anchor),
            ReplayStorySlide::BiggestDay => story
                .biggest_day
                .as_ref()
                .and_then(|b| b.top_track.as_ref())
                .and_then(|t| t.thumbnail.as_deref())
                .or_else(year_anchor),
        }
    }
}

struct World {
    is_light_chrome: bool,
    accent: Rgb,
    secondary_accent: Rgb,
    glow: Rgb,
    chapter_ramp: [Rgb; 4],
    mesh: [Rgb; 16],
}

impl World {
    #[allow(clippy::too_many_arguments)]
    fn dark(
        accent: Rgb,
        secondary_accent: Rgb,
        glow: Rgb,
        chapter_ramp: [Rgb; 4],
        tl: Rgb,
        tr: Rgb,
        bloom: Rgb,
        mid: Rgb,
        deep: Rgb,
    ) -> Self {
        let mesh = [
            tl,
            tl.mix(bloom, 0.48),
            tr.mix(bloom, 0.52),
            tr,
            tl.mix(mid, 0.45),
            bloom,
            bloom.mix(mid, 0.62),
            tr.mix(deep, 0.55),
            mid.mix(deep, 0.62),
            mid,
            bloom.mix(deep, 0.42),
            deep.mix(mid, 0.72),
            deep.mix(mid, 0.68),
            deep.mix(bloom, 0.74),
            deep,
            deep.mix(tl, 0.80),
        ];
        Self {
            is_light_chrome: false,
            accent,
            secondary_accent,
            glow,
            chapter_ramp,
            mesh,
        }
    }

    fn for_slide(slide: ReplayStorySlide) -> Self {
        let c = Rgb::new;
        match slide {
            ReplayStorySlide::Cover => Self::dark(
                c(0.96, 0.58, 0.88),
                c(0.68, 0.50, 1.00),
                c(0.88, 0.28, 0.72),
                DEFAULT_CHAPTER_RAMP,
                c(0.14, 0.06, 0.30),
                c(0.36, 0.10, 0.44),
                c(0.58, 0.14, 0.48),
                c(0.34, 0.10, 0.52),
                c(0.06, 0.04, 0.16),
            ),
            ReplayStorySlide::Totals => Self::dark(
                c(0.36, 0.88, 1.00),
                c(0.48, 0.68, 1.00),
                c(0.14, 0.66, 0.96),
                DEFAULT_CHAPTER_RAMP,
                c(0.05, 0.16, 0.48),
                c(0.05, 0.34, 0.62),
                c(0.08, 0.40, 0.74),
                c(0.05, 0.30, 0.52),
                c(0.03, 0.08, 0.24),
            ),
            ReplayStorySlide::FirstPlay => Self::dark(
                c(1.00, 0.66, 0.62),
                c(1.00, 0.46, 0.64),
                c(0.90, 0.28, 0.42),
                DEFAULT_CHAPTER_RAMP,
                c(0.30, 0.05, 0.16),
                c(0.48, 0.14, 0.24),
                c(0.62, 0.18, 0.30),
                c(0.46, 0.14, 0.22),
                c(0.16, 0.03, 0.10),
            ),
            ReplayStorySlide::TopSongs => Self::dark(
                c(0.94, 0.56, 1.00),
                c(1.00, 0.42, 0.80),
                c(0.76, 0.24, 0.94),
                DEFAULT_CHAPTER_RAMP,
                c(0.18, 0.07, 0.50),
                c(0.42, 0.10, 0.58),
                c(0.54, 0.14, 0.68),
                c(0.30, 0.10, 0.56),
                c(0.09, 0.04, 0.26),
            ),
            ReplayStorySlide::TopArtists => Self::dark(
                c(1.00, 0.82, 0.42),
                c(1.00, 0.62, 0.26),
                c(0.92, 0.56, 0.14),
                DEFAULT_CHAPTER_RAMP,
                c(0.22, 0.11, 0.05),
                c(0.40, 0.20, 0.06),
                c(0.54, 0.30, 0.08),
                c(0.36, 0.18, 0.06),
                c(0.13, 0.07, 0.04),
            ),
            ReplayStorySlide::TopAlbums => Self::dark(
                c(0.44, 0.96, 0.76),
                c(0.24, 0.84, 0.68),
                c(0.12, 0.74, 0.52),
                DEFAULT_CHAPTER_RAMP,
                c(0.03, 0.22, 0.16),
                c(0.06, 0.36, 0.28),
                c(0.08, 0.44, 0.34),
                c(0.05, 0.30, 0.24),
                c(0.02, 0.12, 0.10),
            ),
            ReplayStorySlide::MonthlyArc => Self::dark(
                c(0.40, 0.96, 0.88),
                c(0.36, 0.78, 1.00),
                c(0.14, 0.78, 0.76),
                DEFAULT_CHAPTER_RAMP,
                c(0.03, 0.20, 0.30),
                c(0.06, 0.38, 0.44),
                c(0.08, 0.44, 0.48),
                c(0.05, 0.28, 0.40),
                c(0.03, 0.11, 0.20),
            ),
            ReplayStorySlide::BiggestDay => Self::dark(
                c(1.00, 0.70, 0.44),
                c(1.00, 0.42, 0.42),
                c(0.94, 0.32, 0.20),
                DEFAULT_CHAPTER_RAMP,
                c(0.40, 0.05, 0.13),
                c(0.54, 0.16, 0.12),
                c(0.64, 0.20, 0.14),
                c(0.46, 0.11, 0.14),
                c(0.20, 0.04, 0.08),
            ),
            ReplayStorySlide::Rhythm => Self::dark(
                c(0.62, 0.80, 1.00),
                c(0.72, 0.62, 1.00),
                c(0.34, 0.52, 0.98),
                [
                    c(0.66, 0.62, 1.00),
                    c(1.00, 0.80, 0.44),
                    c(0.42, 0.88, 1.00),
                    c(0.98, 0.54, 0.82),
                ],
                c(0.07, 0.09, 0.28),
                c(0.12, 0.18, 0.46),
                c(0.18, 0.26, 0.58),
                c(0.12, 0.14, 0.42),
                c(0.05, 0.06, 0.20),
            ),
            ReplayStorySlide::Consistency => Self::dark(
                c(0.86, 0.66, 1.00),
                c(0.98, 0.50, 0.82),
                c(0.68, 0.28, 0.86),
                DEFAULT_CHAPTER_RAMP,
                c(0.22, 0.06, 0.34),
                c(0.38, 0.10, 0.46),
                c(0.48, 0.15, 0.54),
                c(0.34, 0.10, 0.42),
                c(0.12, 0.04, 0.22),
            ),
            ReplayStorySlide::Persona => Self {
                is_light_chrome: true,
                accent: c(0.58, 0.15, 0.62),
                secondary_accent: c(0.34, 0.20, 0.78),
                glow: c(0.84, 0.56, 0.94),
                chapter_ramp: [
                    c(0.66, 0.16, 0.64),
                    c(0.18, 0.40, 0.82),
                    c(0.82, 0.26, 0.36),
                    c(0.08, 0.56, 0.48),
                ],
                mesh: [
                    c(0.98, 0.95, 0.99),
                    c(0.93, 0.87, 0.99),
                    c(0.98, 0.91, 0.95),
                    c(0.99, 0.95, 0.92),
                    c(0.93, 0.91, 0.99),
                    c(0.99, 0.97, 1.00),
                    c(0.95, 0.88, 0.98),
                    c(0.99, 0.92, 0.94),
                    c(0.90, 0.94, 0.99),
                    c(0.96, 0.92, 0.99),
                    c(0.99, 0.94, 0.95),
                    c(0.98, 0.92, 0.89),
                    c(0.93, 0.95, 0.99),
                    c(0.94, 0.90, 0.98),
                    c(0.97, 0.92, 0.96),
                    c(0.99, 0.96, 0.93),
                ],
            },
            ReplayStorySlide::Finale => Self {
                is_light_chrome: false,
                accent: c(0.98, 0.64, 0.92),
                secondary_accent: c(1.00, 0.74, 0.58),
                glow: c(0.88, 0.30, 0.74),
                chapter_ramp: DEFAULT_CHAPTER_RAMP,
                mesh: [
                    c(0.10, 0.07, 0.28),
                    c(0.36, 0.12, 0.48),
                    c(0.56, 0.14, 0.50),
                    c(0.24, 0.08, 0.38),
                    c(0.20, 0.09, 0.44),
                    c(0.58, 0.16, 0.52),
                    c(0.60, 0.20, 0.42),
                    c(0.38, 0.12, 0.36),
                    c(0.14, 0.08, 0.34),
                    c(0.42, 0.14, 0.46),
                    c(0.56, 0.22, 0.34),
                    c(0.30, 0.11, 0.28),
                    c(0.07, 0.05, 0.20),
                    c(0.18, 0.07, 0.28),
                    c(0.28, 0.10, 0.26),
                    c(0.12, 0.06, 0.20),
                ],
            },
        }
    }
}

/// Blends up to 18% of vibrant cover colour into the accent while preserving contrast.
fn infuse_accent(base: Rgb, artwork: Option<Rgb>, light: bool, weight: f32) -> Rgb {
    let Some(art) = artwork else {
        return base;
    };
    let target = if light {
        Rgb::from_color(images::readable(art.to_color(), true))
    } else {
        art.mix(Rgb::WHITE, 0.68)
    };
    let mixed = base.mix(target, 1.0 - weight);
    if light {
        Rgb::from_color(images::readable(mixed.to_color(), true))
    } else {
        mixed
    }
}

fn infuse_glow(base: Rgb, artwork: Option<Rgb>, light: bool) -> Rgb {
    let Some(art) = artwork else {
        return base;
    };
    let weight = if light { 0.14 } else { 0.22 };
    let tinted = if light {
        art.mix(Rgb::WHITE, 0.45)
    } else {
        art
    };
    base.mix(tinted, 1.0 - weight)
}

fn infuse_mesh(mut mesh: [Rgb; 16], artwork: Option<Rgb>, light: bool) -> [Rgb; 16] {
    let Some(art) = artwork else {
        return mesh;
    };
    let tint = if light {
        art.mix(Rgb::WHITE, 0.18)
    } else {
        art.mix(Rgb::BLACK, 0.56)
    };
    for (idx, cell) in mesh.iter_mut().enumerate() {
        let row = idx / 4;
        let col = idx % 4;
        let focal = (row == 1 || row == 2) && (col == 1 || col == 2);
        let weight = match (light, focal) {
            (true, true) => 0.08,
            (true, false) => 0.04,
            (false, true) => 0.20,
            (false, false) => 0.12,
        };
        *cell = cell.mix(tint, 1.0 - weight);
    }
    mesh
}

/// Bounded 12-entry LRU caching extracted vivid artwork colours keyed by canonical URL.
pub(super) struct StoryPaletteCache {
    entries: LruCache<String, Option<Rgb>>,
}

impl Default for StoryPaletteCache {
    fn default() -> Self {
        Self {
            entries: LruCache::new(PALETTE_CACHE_CAP),
        }
    }
}

impl StoryPaletteCache {
    pub fn contains(&self, url: &str) -> bool {
        self.entries.peek(&api::canonical_key(url)).is_some()
    }

    pub fn insert(&mut self, url: &str, vivid: Option<Rgb>) -> bool {
        let key = api::canonical_key(url);
        let changed = self.entries.peek(&key).copied() != Some(vivid);
        self.entries.set(key, vivid);
        changed
    }

    pub fn vivid_for(&mut self, url: Option<&str>) -> Option<Rgb> {
        let url = url.filter(|u| !u.is_empty())?;
        self.entries
            .get(&api::canonical_key(url))
            .copied()
            .flatten()
    }

    pub fn palette(
        &mut self,
        slide: ReplayStorySlide,
        story: &ReplayYearStory,
        fallback_accent: Rgb,
    ) -> StoryPalette {
        let anchor = StoryPalette::anchor_artwork_url(slide, story);
        let vivid = self.vivid_for(anchor);
        StoryPalette::resolved(slide, vivid, fallback_accent)
    }
}

/// Extracts the vivid colour used for jewel-tone infusion from decoded RGBA pixels.
pub(super) fn extract_vivid_from_rgba(pixels: &SharedPixelBuffer<Rgba8Pixel>) -> Option<Rgb> {
    images::accent_from_rgba(pixels)
        .and_then(images::vivid)
        .map(Rgb::from_color)
}

/// Deterministic 128x128 monochrome xorshift64* micro-grain tile shared for the app session.
fn grain_tile() -> &'static [u8; GRAIN_EDGE * GRAIN_EDGE] {
    static TILE: OnceLock<[u8; GRAIN_EDGE * GRAIN_EDGE]> = OnceLock::new();
    TILE.get_or_init(|| {
        let mut out = [0u8; GRAIN_EDGE * GRAIN_EDGE];
        let mut seed: u64 = 0x517c_c1b7_2722_0a95;
        for byte in &mut out {
            seed ^= seed >> 12;
            seed ^= seed << 25;
            seed ^= seed >> 27;
            *byte = (seed.wrapping_mul(2_685_821_657_736_338_717) >> 56) as u8;
        }
        out
    })
}

/// Computes cubic B-spline axis weights across 4 mesh stops for `len` output samples.
fn bspline_axis(len: usize) -> Vec<[f32; 4]> {
    let denom = len.saturating_sub(1).max(1) as f32;
    (0..len)
        .map(|v| {
            let u = v as f32 / denom * 3.0;
            let mut weights = [0.0f32; 4];
            for k in -1..=4i32 {
                let x = (u - k as f32).abs();
                let weight = if x < 1.0 {
                    (4.0 - 6.0 * x * x + 3.0 * x * x * x) / 6.0
                } else {
                    (2.0 - x).max(0.0).powi(3) / 6.0
                };
                weights[k.clamp(0, 3) as usize] += weight;
            }
            weights
        })
        .collect()
}

/// Renders the opaque 4x4 B-spline stage backdrop with its blooms and grain.
pub(super) fn render_backdrop(
    palette: &StoryPalette,
    width: u32,
    height: u32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let w = width.max(1) as usize;
    let h = height.max(1) as usize;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w as u32, h as u32);
    let pixels = buf.make_mut_slice();

    let x_weights = bspline_axis(w);
    let y_weights = bspline_axis(h);

    // Separable Pass 1: interpolate the 4 mesh columns across each of the 4 rows.
    let mut horiz = vec![[0.0f32; 3]; 4 * w];
    for mr in 0..4 {
        let mrow = &palette.mesh[mr * 4..(mr + 1) * 4];
        let out_row = &mut horiz[mr * w..(mr + 1) * w];
        for (x, out) in out_row.iter_mut().enumerate() {
            let wx = x_weights[x];
            *out = [
                wx[0] * mrow[0].r + wx[1] * mrow[1].r + wx[2] * mrow[2].r + wx[3] * mrow[3].r,
                wx[0] * mrow[0].g + wx[1] * mrow[1].g + wx[2] * mrow[2].g + wx[3] * mrow[3].g,
                wx[0] * mrow[0].b + wx[1] * mrow[1].b + wx[2] * mrow[2].b + wx[3] * mrow[3].b,
            ];
        }
    }

    let grain = grain_tile();
    let grain_alpha = if palette.is_light_chrome {
        0.022f32
    } else {
        0.032f32
    };
    let wf = w as f32;
    let hf = h as f32;
    // By height, so a wide stage keeps its glow round rather than washed out.
    let scale = hf / 360.0;
    let light = palette.is_light_chrome;

    // Precompute radial bloom centres and radii in pixel coordinates.
    let (b1_cx, b1_cy, b1_r0, b1_r1, b1_col, b1_a0, b1_a1) = if light {
        (
            wf * 0.50,
            hf * 0.28,
            12.0 * scale,
            340.0 * scale,
            Rgb::WHITE,
            0.42f32,
            0.14f32,
        )
    } else {
        (
            wf * 0.70,
            hf * 0.42,
            14.0 * scale,
            350.0 * scale,
            palette.glow,
            0.28f32,
            0.09f32,
        )
    };
    let (b2_cx, b2_cy, b2_r0, b2_r1) = (wf * 0.85, hf * 0.14, 8.0 * scale, 280.0 * scale);
    let b1_inv_span = 1.0 / (b1_r1 - b1_r0).max(1.0);
    let b2_inv_span = 1.0 / (b2_r1 - b2_r0).max(1.0);

    // Separable Pass 2: vertical B-spline + bloom + vertical vignette + micro-grain in one sweep.
    for y in 0..h {
        let wy = y_weights[y];
        let yf = y as f32;
        let y_frac = yf / hf;
        let dy1 = yf - b1_cy;
        let dy1_sq = dy1 * dy1;
        let dy2 = yf - b2_cy;
        let dy2_sq = dy2 * dy2;
        let vignette = if light {
            0.0
        } else if y_frac <= 0.38 {
            lerp(0.22, 0.02, y_frac / 0.38)
        } else {
            lerp(0.02, 0.32, (y_frac - 0.38) / 0.62)
        };
        let grain_row = &grain[(y & (GRAIN_EDGE - 1)) * GRAIN_EDGE..][..GRAIN_EDGE];
        let dst_row = &mut pixels[y * w..(y + 1) * w];

        for (x, pixel) in dst_row.iter_mut().enumerate() {
            let mut r = wy[0] * horiz[x][0]
                + wy[1] * horiz[w + x][0]
                + wy[2] * horiz[2 * w + x][0]
                + wy[3] * horiz[3 * w + x][0];
            let mut g = wy[0] * horiz[x][1]
                + wy[1] * horiz[w + x][1]
                + wy[2] * horiz[2 * w + x][1]
                + wy[3] * horiz[3 * w + x][1];
            let mut b = wy[0] * horiz[x][2]
                + wy[1] * horiz[w + x][2]
                + wy[2] * horiz[2 * w + x][2]
                + wy[3] * horiz[3 * w + x][2];

            let xf = x as f32;
            let dx1 = xf - b1_cx;
            let d1 = (dx1 * dx1 + dy1_sq).sqrt();
            if d1 < b1_r1 {
                let t = ((d1 - b1_r0) * b1_inv_span).clamp(0.0, 1.0);
                let a = bloom_alpha(t, b1_a0, b1_a1);
                let inv = 1.0 - a;
                r = r * inv + b1_col.r * a;
                g = g * inv + b1_col.g * a;
                b = b * inv + b1_col.b * a;
            }

            if light {
                let dx2 = xf - b2_cx;
                let d2 = (dx2 * dx2 + dy2_sq).sqrt();
                if d2 < b2_r1 {
                    let t = ((d2 - b2_r0) * b2_inv_span).clamp(0.0, 1.0);
                    let a = bloom_alpha(t, 0.22, 0.06);
                    let inv = 1.0 - a;
                    r = r * inv + palette.glow.r * a;
                    g = g * inv + palette.glow.g * a;
                    b = b * inv + palette.glow.b * a;
                }
            } else {
                let keep = 1.0 - vignette;
                r *= keep;
                g *= keep;
                b *= keep;
            }

            let gv = f32::from(grain_row[x & (GRAIN_EDGE - 1)]) / 255.0;
            let inv = 1.0 - grain_alpha;
            r = r * inv + gv * grain_alpha;
            g = g * inv + gv * grain_alpha;
            b = b * inv + gv * grain_alpha;

            *pixel = Rgba8Pixel::new(to_u8(r), to_u8(g), to_u8(b), 255);
        }
    }

    buf
}

#[inline]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Two-step bloom falloff over `t` in 0..=1: peak to mid, then mid to nothing.
#[inline]
fn bloom_alpha(t: f32, peak: f32, mid: f32) -> f32 {
    if t < 0.5 {
        lerp(peak, mid, t * 2.0)
    } else {
        lerp(mid, 0.0, (t - 0.5) * 2.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_twelve_jewel_and_pearl_worlds() {
        for slide in ReplayStorySlide::ALL {
            let palette = StoryPalette::resolved(slide, None, Rgb::LILY_FALLBACK);
            assert_eq!(palette.is_light_chrome, slide == ReplayStorySlide::Persona);
            assert_eq!(palette.mesh.len(), 16);
            if slide == ReplayStorySlide::Persona {
                assert!(palette.mesh[5].r > 0.95 && palette.mesh[5].b > 0.95);
                assert_eq!(palette.text, Rgb::LIGHT_INK);
            } else {
                assert_eq!(palette.text, Rgb::WHITE);
            }
        }
    }

    #[test]
    fn artwork_infusion_nudges_focal_mesh_and_preserves_light_contrast() {
        let vivid = Rgb::new(0.10, 0.95, 0.25);
        let base_songs =
            StoryPalette::resolved(ReplayStorySlide::TopSongs, None, Rgb::LILY_FALLBACK);
        let infused_songs =
            StoryPalette::resolved(ReplayStorySlide::TopSongs, Some(vivid), Rgb::LILY_FALLBACK);
        assert_ne!(base_songs.accent, infused_songs.accent);
        assert_ne!(base_songs.mesh[5], infused_songs.mesh[5]);

        let infused_persona =
            StoryPalette::resolved(ReplayStorySlide::Persona, Some(vivid), Rgb::LILY_FALLBACK);
        assert!(infused_persona.is_light_chrome);
        // Pearl background stays light even with vivid artwork infusion.
        assert!(infused_persona.mesh[5].r > 0.90);
    }

    #[test]
    fn palette_cache_enforces_lru_cap_and_canonical_keys() {
        let mut cache = StoryPaletteCache::default();
        for i in 0..16 {
            let url = format!("https://lh3.googleusercontent.com/art{i}=w160-h160-l80-rj");
            cache.insert(&url, Some(Rgb::new(0.1 * (i % 10) as f32, 0.5, 0.8)));
        }
        // Oldest 4 evicted past capacity 12.
        assert!(!cache.contains("https://lh3.googleusercontent.com/art0=w544-h544-l90-rj"));
        assert!(cache.contains("https://lh3.googleusercontent.com/art15=w544-h544-l90-rj"));
        assert!(
            cache
                .vivid_for(Some(
                    "https://lh3.googleusercontent.com/art15=w60-h60-l80-rj"
                ))
                .is_some()
        );
        cache.entries.clear();
        assert!(!cache.contains("https://lh3.googleusercontent.com/art15=w544-h544-l90-rj"));
    }

    #[test]
    fn renders_opaque_backdrops() {
        let palette = StoryPalette::resolved(ReplayStorySlide::Rhythm, None, Rgb::LILY_FALLBACK);
        let backdrop = render_backdrop(&palette, 160, 90);
        assert_eq!((backdrop.width(), backdrop.height()), (160, 90));
        assert!(backdrop.as_slice().iter().all(|p| p.a == 255));

        let pearl = StoryPalette::resolved(ReplayStorySlide::Persona, None, Rgb::LILY_FALLBACK);
        let pearl_bg = render_backdrop(&pearl, 160, 90);
        assert!(pearl_bg.as_slice().iter().all(|p| p.a == 255));
        assert!(pearl_bg.as_slice()[0].r > 200);
    }

    #[test]
    fn grain_tile_is_deterministic_and_varied() {
        let g = grain_tile();
        let min = *g.iter().min().unwrap();
        let max = *g.iter().max().unwrap();
        assert!(max.saturating_sub(min) > 200);
        assert_eq!(g[0], grain_tile()[0]);
    }
}
