//! A few lines of the lyrics shown as a picture over the artwork's colours,
//! saved or copied, and the drawing and sending every share card takes.
//! Lily sends them nowhere.

use std::{
    io::{self, BufWriter, Write},
    rc::Rc,
};

use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use slint::{
    ComponentHandle, Image, Model, ModelRc, PhysicalSize, Rgba8Pixel, SharedPixelBuffer,
    SharedString, VecModel, platform::WindowEvent,
};

use super::super::App;
use crate::{
    LyricCardWindow, LyricShare, Theme,
    api::lyrics::is_break,
    i18n::{self, tr},
    images,
    platform::file_dialog::Pick,
    settings,
};

/// Lines a card holds at most.
const MOST_LINES: usize = 5;
/// The picture's pixels to the card's points, so 1080 by 1350.
const SCALE: f32 = 3.0;
const PICTURE: PhysicalSize = PhysicalSize::new(1080, 1350);

pub(in crate::app) type Picture = SharedPixelBuffer<Rgba8Pixel>;

impl App {
    /// Opens the card on the line being sung, with the artwork in hand.
    pub(in crate::app) fn share_lyrics(self: &Rc<Self>) {
        let ui = self.ui();
        let (lines, start, id, thumb) = {
            let state = self.state.borrow();
            let panel = &state.lyrics;
            let Some(track) = (state.queue.current()).filter(|t| panel.shown_song() == Some(&t.id))
            else {
                return;
            };
            let shown = &panel.shown.lines;
            let current =
                usize::try_from(ui.get_lyrics_current()).map_or(0, |i| i.min(shown.len()));
            // Breaks left out, so none is picked alone or counts towards the five.
            let lines: Vec<SharedString> = (shown.iter())
                .filter(|line| !is_break(line))
                .map(Into::into)
                .collect();
            // In a break, the line sung next.
            let start = shown[..current]
                .iter()
                .filter(|line| !is_break(line))
                .count();
            (lines, start, track.id.clone(), track.thumb.clone())
        };
        let Some(last) = lines.len().checked_sub(1) else {
            return;
        };
        let start = start.min(last);
        let share = ui.global::<LyricShare>();
        share.set_title(ui.get_np_title());
        share.set_artists(ui.get_np_artists());
        share.set_backdrop(ui.get_np_backdrop());
        share.set_lines(ModelRc::new(VecModel::from(lines)));
        share.set_start(start as i32);
        set_run(&share, (start, start));
        share.set_open(true);
        // The full player's, else the bar's until one the card's size loads.
        let cover = ui.get_np_cover();
        if cover.size().width > 0 {
            share.set_cover(cover);
            return;
        }
        share.set_cover(ui.get_np_art());
        let wanted =
            move |app: &Rc<Self>| app.ui().global::<LyricShare>().get_open() && app.is_current(&id);
        self.load_image_while(thumb, images::HEADER, wanted.clone(), move |app, image| {
            if wanted(app) {
                app.ui().global::<LyricShare>().set_cover(image);
            }
        });
    }

    pub(in crate::app) fn pick_lyric_line(&self, index: i32) {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        let (Ok(index), Ok(first), Ok(last)) = (
            usize::try_from(index),
            usize::try_from(share.get_first()),
            usize::try_from(share.get_last()),
        ) else {
            return;
        };
        set_run(&share, picking(index, (first, last)));
    }

    pub(in crate::app) fn save_lyric_card(self: &Rc<Self>) {
        let name = file_name(&self.ui().global::<LyricShare>().get_title());
        self.save_card(name, Self::lyric_card);
    }

    pub(in crate::app) fn copy_lyric_card(self: &Rc<Self>) {
        self.copy_card(self.lyric_card());
    }

    /// Saves the picture `card` draws once a place is picked, so a cancel
    /// costs nothing.
    pub(in crate::app) fn save_card(
        self: &Rc<Self>,
        name: String,
        card: fn(&Rc<Self>) -> Option<Picture>,
    ) {
        self.pick(
            Pick::Save(name),
            |path| path,
            move |app, path| {
                let save = move |picture: &Picture| {
                    settings::write_atomic_parts(&path, |file| {
                        let mut out = BufWriter::new(file);
                        png(picture, &mut out)?;
                        out.flush()
                    })
                    .map_err(|e| e.to_string())
                };
                app.send_card(
                    card(app),
                    save,
                    tr!("Picture saved"),
                    tr!("Couldn't save the picture: {}"),
                );
            },
        );
    }

    pub(in crate::app) fn copy_card(self: &Rc<Self>, picture: Option<Picture>) {
        self.send_card(
            picture,
            copy,
            tr!("Picture copied"),
            tr!("Couldn't copy the picture: {}"),
        );
    }

    /// Hands the picture to `send` off the UI thread; `failed` is filled
    /// with the error.
    fn send_card(
        self: &Rc<Self>,
        picture: Option<Picture>,
        send: impl FnOnce(&Picture) -> Result<(), String> + Send + 'static,
        done: &'static str,
        failed: &'static str,
    ) {
        let Some(picture) = picture else {
            return;
        };
        let sending = async move {
            (tokio::task::spawn_blocking(move || send(&picture)).await)
                .map_err(|e| e.to_string())?
        };
        self.spawn(sending, move |app, sent| match sent {
            Ok(()) => app.toast(done),
            Err(e) => app.toast(i18n::fill(failed, None, &[&e])),
        });
    }

    /// Lets go of the card's lines and artwork once it has gone.
    pub(in crate::app) fn lyric_share_closed(&self) {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        share.set_lines(ModelRc::default());
        share.set_picked(ModelRc::default());
        share.set_cover(Image::default());
        share.set_backdrop(Image::default());
    }

    /// The card as picked.
    fn lyric_card(self: &Rc<Self>) -> Option<Picture> {
        let ui = self.ui();
        let share = ui.global::<LyricShare>();
        // Gone while the save dialog was open.
        if !share.get_open() || share.get_picked().row_count() == 0 {
            return None;
        }
        self.draw_card(LyricCardWindow::new(), |card| {
            card.set_song(share.get_title());
            card.set_artists(share.get_artists());
            card.set_lines(share.get_picked());
            card.set_cover(share.get_cover());
            card.set_backdrop(share.get_backdrop());
        })
    }

    /// A card window `fill`ed and drawn off screen at the picture's size,
    /// never shown, and gone with its drawing once read.
    pub(in crate::app) fn draw_card<W>(
        self: &Rc<Self>,
        card: Result<W, slint::PlatformError>,
        fill: impl FnOnce(&W),
    ) -> Option<Picture>
    where
        W: ComponentHandle,
        for<'a> Theme<'a>: slint::Global<'a, W>,
    {
        let drawn = card.map_err(|e| e.to_string()).and_then(|card| {
            card.global::<Theme>()
                .set_accent(self.ui().global::<Theme>().get_accent());
            fill(&card);
            draw(&card)
        });
        drawn
            .inspect_err(|e| {
                log::warn!("couldn't draw a card: {e}");
                self.toast(tr!("Couldn't draw the picture"));
            })
            .ok()
    }
}

/// Never shown, so drawn by the CPU rather than the GPU.
fn draw(card: &impl ComponentHandle) -> Result<Picture, String> {
    let window = card.window();
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: SCALE,
    });
    window.set_size(PICTURE);
    window.take_snapshot().map_err(|e| e.to_string())
}

/// Sets the run picked, `first` to `last`, and the card's lines.
fn set_run(share: &LyricShare, (first, last): (usize, usize)) {
    let lines = share.get_lines();
    let picked: Vec<SharedString> = (first..=last).filter_map(|i| lines.row_data(i)).collect();
    share.set_first(first as i32);
    share.set_last(last as i32);
    share.set_picked(ModelRc::new(VecModel::from(picked)));
}

/// The run once `index` is clicked: an end of a longer run lets go, a line
/// beside it joins, the far end letting go past five, and any other starts
/// afresh.
fn picking(index: usize, (first, last): (usize, usize)) -> (usize, usize) {
    if first < last && index == first {
        (first + 1, last)
    } else if first < last && index == last {
        (first, last - 1)
    } else if index + 1 == first {
        (index, last.min(index + MOST_LINES - 1))
    } else if index == last + 1 {
        (first.max((index + 1).saturating_sub(MOST_LINES)), index)
    } else {
        (index, index)
    }
}

/// The song's title as a file's name, without what Windows won't take.
fn file_name(title: &str) -> String {
    let name: String = (title.chars())
        .filter(|&c| !c.is_control() && !r#"\/:*?"<>|"#.contains(c))
        .collect();
    // Windows drops a name's trailing dots and spaces.
    let name = name.trim().trim_end_matches(['.', ' ']);
    let name = if name.is_empty() { "Lily" } else { name };
    format!("{}.png", tr!("{} lyrics", name))
}

fn png(picture: &Picture, out: impl Write) -> io::Result<()> {
    PngEncoder::new(out)
        .write_image(
            picture.as_bytes(),
            picture.width(),
            picture.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(io::Error::other)
}

/// As a bitmap, which every app takes, and as the PNG browsers and chat
/// apps prefer.
fn copy(picture: &Picture) -> Result<(), String> {
    let mut encoded = Vec::new();
    png(picture, &mut encoded).map_err(|e| e.to_string())?;
    let bitmap = dib(picture);
    let _open = clipboard_win::Clipboard::new_attempts(10).map_err(|e| e.to_string())?;
    clipboard_win::raw::set(clipboard_win::formats::CF_DIB, &bitmap).map_err(|e| e.to_string())?;
    if let Some(format) = clipboard_win::raw::register_format("PNG") {
        clipboard_win::raw::set_without_clear(format.get(), &encoded).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// A 32-bit device-independent bitmap: its header, then the rows from the
/// bottom up in blue, green, red and alpha.
fn dib(picture: &Picture) -> Vec<u8> {
    const HEADER: u32 = 40;
    let (width, height) = (picture.width(), picture.height());
    let pixels = picture.as_slice();
    let mut dib = Vec::with_capacity(HEADER as usize + pixels.len() * 4);
    for field in [HEADER, width, height] {
        dib.extend_from_slice(&field.to_le_bytes());
    }
    // One plane of 32 bits.
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    // Uncompressed, its size, no resolution, and no palette.
    for field in [0, width * height * 4, 0, 0, 0, 0] {
        dib.extend_from_slice(&field.to_le_bytes());
    }
    for row in pixels.chunks_exact(width as usize).rev() {
        for pixel in row {
            dib.extend_from_slice(&[pixel.b, pixel.g, pixel.r, pixel.a]);
        }
    }
    dib
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_lines_as_one_run_of_up_to_five() {
        assert_eq!(picking(3, (3, 3)), (3, 3), "a lone line stays");
        assert_eq!(picking(4, (3, 3)), (3, 4), "a neighbour joins");
        assert_eq!(picking(2, (3, 4)), (2, 4));
        assert_eq!(picking(2, (2, 4)), (3, 4), "an end lets go");
        assert_eq!(picking(4, (3, 4)), (3, 3));
        assert_eq!(picking(8, (3, 7)), (4, 8), "the far end lets go past five");
        assert_eq!(picking(2, (3, 7)), (2, 6));
        assert_eq!(picking(5, (2, 7)), (5, 5), "a line inside starts afresh");
        assert_eq!(picking(9, (2, 4)), (9, 9));
        assert_eq!(picking(0, (1, 1)), (0, 1));
    }

    #[test]
    fn names_the_picture_after_the_song() {
        assert_eq!(
            file_name("Who? / What: \"Now\""),
            "Who  What Now lyrics.png"
        );
        assert_eq!(file_name("Fin. "), "Fin lyrics.png");
        assert_eq!(file_name("<>"), "Lily lyrics.png");
    }

    #[test]
    fn bitmaps_run_from_the_bottom_in_bgra() {
        let mut picture = Picture::new(1, 2);
        picture.make_mut_slice()[0] = Rgba8Pixel::new(1, 2, 3, 255);
        picture.make_mut_slice()[1] = Rgba8Pixel::new(4, 5, 6, 255);
        let dib = dib(&picture);
        assert_eq!(dib.len(), 40 + 8);
        assert_eq!(dib[..4], 40u32.to_le_bytes());
        assert_eq!(dib[8..12], 2u32.to_le_bytes(), "positive height, bottom up");
        assert_eq!(dib[40..], [6, 5, 4, 255, 3, 2, 1, 255]);
    }

    /// `cargo test --locked draws_a_card -- --ignored --test-threads=1`
    /// writes it to the temp folder to look at.
    #[test]
    #[ignore = "draws through the window system"]
    fn draws_a_card() {
        let card = LyricCardWindow::new().unwrap();
        card.set_song("A song with a long title that runs past the card's edge".into());
        card.set_artists("Its artist".into());
        // Long enough to need smaller type than the steps give.
        let lines: Vec<SharedString> = (1..=5)
            .map(|i| {
                format!(
                    "Line {i} of the lyrics, {}",
                    "long enough to wrap, ".repeat(6)
                )
                .into()
            })
            .collect();
        card.set_lines(ModelRc::new(VecModel::from(lines)));
        let image = |pixels: [Rgba8Pixel; 4]| {
            let mut buffer = Picture::new(2, 2);
            buffer.make_mut_slice().copy_from_slice(&pixels);
            Image::from_rgba8(buffer)
        };
        let (red, green, blue, grey) = (
            Rgba8Pixel::new(120, 20, 40, 255),
            Rgba8Pixel::new(20, 90, 40, 255),
            Rgba8Pixel::new(20, 40, 120, 255),
            Rgba8Pixel::new(60, 60, 60, 255),
        );
        card.set_backdrop(image([red, green, blue, grey]));
        card.set_cover(image([grey, red, green, blue]));
        draw_to_temp(&card, "lily lyric card.png");
    }

    /// `cargo test --locked draws_a_replay_card -- --ignored --test-threads=1`
    /// writes it to the temp folder to look at.
    #[test]
    #[ignore = "draws through the window system"]
    fn draws_a_replay_card() {
        let card = crate::ReplayCardWindow::new().unwrap();
        card.set_year(2026);
        card.set_minutes(12345);
        card.set_plays(crate::api::plays(2345).into());
        card.set_song(crate::StoryRow {
            title: "A song with a long title that runs past the card's edge".into(),
            subtitle: "Its artist".into(),
            art: Image::default(),
        });
        card.set_artist("The artist played most".into());
        let mut cover = Picture::new(2, 2);
        let grey = Rgba8Pixel::new(60, 60, 60, 255);
        cover.make_mut_slice().fill(grey);
        card.set_cover(Image::from_rgba8(cover));
        draw_to_temp(&card, "lily replay card.png");
    }

    fn draw_to_temp(card: &impl ComponentHandle, name: &str) {
        let picture = draw(card).unwrap();
        assert_eq!((picture.width(), picture.height()), (1080, 1350));
        let path = std::env::temp_dir().join(name);
        png(&picture, std::fs::File::create(&path).unwrap()).unwrap();
        println!("{}", path.display());
    }
}
