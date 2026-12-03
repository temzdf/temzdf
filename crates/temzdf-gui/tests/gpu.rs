//! Offscreen rendering on a software GPU (Mesa's lavapipe, from the dev
//! shell's `TEMZDF_LAVAPIPE_ICD`): image layers against a CPU reference,
//! text by its properties (no stored images to compare with). Skipped when
//! no adapter is found (the `ci` shell has none).

use temzdf_gui::drawlist::{self, Grid};
use temzdf_gui::palette::Colors;
use temzdf_gui::render::{Renderer, offscreen_device};
use temzdf_scene::{Attrs, Cell, Color, CursorShape, Frame, GlyphOverflow, Images, Layer, Rect, TextGrid};
use termpix_core::raster::{Blending, RgbaImage, RgbaRef, blit_blended};

fn main() {
    // cargo-nextest asks a test program for its tests first, as libtest
    // answers (`--list --format terse`, and `--ignored` for the ignored
    // ones): to it this program is one test, `gpu`, run with any other
    // arguments.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--list") {
        if !args.iter().any(|a| a == "--ignored") {
            println!("gpu: test");
        }
        return;
    }
    if let Ok(icd) = std::env::var("TEMZDF_LAVAPIPE_ICD") {
        // SAFETY: the first thing this test program does, before any other
        // thread exists (no test harness: `harness = false`).
        unsafe { std::env::set_var("VK_DRIVER_FILES", icd) };
    }
    let Ok(fonts_dir) = std::env::var("TEMZDF_TEST_FONTS") else {
        eprintln!("SKIPPED: no TEMZDF_TEST_FONTS (the dev shell sets it)");
        return;
    };
    let (device, queue) = match offscreen_device() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("SKIPPED: {e:#}");
            return;
        }
    };
    let fonts = temzdf_gui::fonts::from_dir(std::path::Path::new(&fonts_dir));
    let mut r = Renderer::new(device, queue, wgpu::TextureFormat::Rgba8Unorm, fonts, 1.0);
    r.set_font(&[temzdf_scene::FontEntry { family: "UDEV Gothic NF".into(), size: Some(14.0) }], &[], 1.0);
    layers_match_the_cpu_reference(&mut r);
    text_lands_in_its_cells(&mut r);
    images_beyond_the_limit_do_not_crash(&mut r);
    icons_spill_into_a_blank_cell(&mut r);
    images_upload_when_drawn_the_last_of_each_only(&mut r);
    println!("gpu: 5 tests passed");
}

/// Images are uploaded when drawn, the last set of each key only: a hidden
/// window (no draws) keeps one image a key, not every frame that came
/// (wgpu frees uploads only at a submit).
fn images_upload_when_drawn_the_last_of_each_only(r: &mut Renderer) {
    let mut images = Images::new();
    let shown = images.add(1, 1, vec![0u8; 4]);
    let gone = images.add(1, 1, vec![9u8, 9, 9, 255]);
    let before = r.uploads();
    for i in 0..50u8 {
        images.replace(shown, 2, 2, [i, 100, 200 - i, 255].repeat(4));
        r.set_image(shown, images.get(shown).unwrap());
    }
    r.set_image(gone, images.get(gone).unwrap());
    r.remove_image(gone);
    r.reclaim();
    assert_eq!(r.uploads(), before, "nothing uploaded before a draw");
    let layer = |key, image, x| Layer { key, image, src: Rect::new(0, 0, 1, 1), dst: Rect::new(x, 0, 8, 16), z: 0 };
    let frame = Frame { layers: vec![layer(1, shown, 0), layer(2, gone, 8)], ..Frame::default() };
    let colors = Colors::default();
    let grid = Grid { cols: 2, rows: 1, cell_w: 8, cell_h: 16 };
    let px =
        r.draw_offscreen(&drawlist::build(&frame, grid, &colors, GlyphOverflow::default()), grid, (16, 16)).unwrap();
    assert_eq!(r.uploads(), before + 1, "one upload: the last image of the key set 50 times");
    assert_eq!(&px[..4], &[49, 100, 151, 255], "the last image drawn");
    let bg = colors.background;
    assert_eq!(&px[8 * 4..8 * 4 + 4], &[bg[0], bg[1], bg[2], 255], "the removed image never drawn");
    println!("gpu: images upload when drawn, the last of each key only");
}

/// A program in a terminal pane may show an image wider than the GPU takes:
/// it is scaled down, not a crash (wgpu's default error handler panics).
fn images_beyond_the_limit_do_not_crash(r: &mut Renderer) {
    let limit = r.device().limits().max_texture_dimension_2d;
    let mut images = Images::new();
    let wide = images.add(limit + 1, 2, vec![255u8; ((limit + 1) * 2 * 4) as usize]);
    r.set_image(wide, images.get(wide).unwrap());
    let frame = Frame {
        layers: vec![Layer {
            key: 1,
            image: wide,
            src: Rect::new(0, 0, limit + 1, 2),
            dst: Rect::new(0, 0, 32, 4),
            z: 0,
        }],
        ..Frame::default()
    };
    let grid = Grid { cols: 4, rows: 1, cell_w: 8, cell_h: 16 };
    let px = r
        .draw_offscreen(&drawlist::build(&frame, grid, &Colors::default(), GlyphOverflow::default()), grid, (32, 16))
        .unwrap();
    assert_eq!(&px[..4], &[255, 255, 255, 255], "the image, scaled down");
    // Sizes the GPU cannot draw at are refused, not a crash.
    assert!(
        r.draw_offscreen(&drawlist::build(&frame, grid, &Colors::default(), GlyphOverflow::default()), grid, (0, 16))
            .is_err()
    );
    assert!(
        r.draw_offscreen(
            &drawlist::build(&frame, grid, &Colors::default(), GlyphOverflow::default()),
            grid,
            (limit + 1, 16)
        )
        .is_err()
    );
    println!("gpu: images beyond the limit are scaled down");
}

fn layers_match_the_cpu_reference(r: &mut Renderer) {
    let (w, h) = (64u32, 48u32);
    let mut images = Images::new();
    let opaque: Vec<u8> = (0..16 * 16).flat_map(|i| [(i * 7) as u8, (i * 3) as u8, 200, 255]).collect();
    let translucent = [255u8, 0, 0, 128].repeat(20 * 10);
    let a = images.add(16, 16, opaque.clone());
    let b = images.add(20, 10, translucent.clone());
    for (k, i) in [(a, &opaque), (b, &translucent)] {
        let _ = i;
        r.set_image(k, images.get(k).unwrap());
    }
    let frame = Frame {
        layers: vec![
            Layer { key: 1, image: a, src: Rect::new(0, 0, 16, 16), dst: Rect::new(5, 7, 16, 16), z: -1_073_741_900 },
            Layer { key: 2, image: a, src: Rect::new(4, 4, 8, 8), dst: Rect::new(30, 2, 8, 8), z: -1_073_741_900 },
            Layer { key: 3, image: b, src: Rect::new(0, 0, 20, 10), dst: Rect::new(10, 15, 20, 10), z: -10 },
        ],
        ..Frame::default()
    };
    let colors = Colors::default();
    let grid = Grid { cols: 8, rows: 3, cell_w: 8, cell_h: 16 };
    let got =
        r.draw_offscreen(&drawlist::build(&frame, grid, &colors, GlyphOverflow::default()), grid, (w, h)).unwrap();
    let bg = colors.background;
    let mut want = RgbaImage::new(w, h, [bg[0], bg[1], bg[2], 255]);
    blit_blended(
        &mut want,
        Rect::new(5, 7, 16, 16),
        RgbaRef { width: 16, height: 16, data: &opaque },
        Rect::new(0, 0, 16, 16),
        Blending::Srgb,
    );
    blit_blended(
        &mut want,
        Rect::new(30, 2, 8, 8),
        RgbaRef { width: 16, height: 16, data: &opaque },
        Rect::new(4, 4, 8, 8),
        Blending::Srgb,
    );
    blit_blended(
        &mut want,
        Rect::new(10, 15, 20, 10),
        RgbaRef { width: 20, height: 10, data: &translucent },
        Rect::new(0, 0, 20, 10),
        Blending::Srgb,
    );
    let worst = got.iter().zip(&want.data).map(|(g, w)| g.abs_diff(*w)).max().unwrap();
    assert!(worst <= 2, "layers differ from the CPU reference by up to {worst}");
}

fn text_lands_in_its_cells(r: &mut Renderer) {
    let m = r.metrics();
    let grid = Grid { cols: 8, rows: 2, cell_w: m.width, cell_h: m.height };
    let size = (grid.cols as u32 * m.width, grid.rows as u32 * m.height);
    let cell = |text: &str, width, fg, bg| Cell { text: text.into(), width, fg, bg, attrs: Attrs::default() };
    let frame = Frame {
        text: vec![TextGrid {
            col: 0,
            row: 0,
            rows: vec![vec![
                cell("", 1, Color::Default, Color::Default),
                cell("A", 1, Color::Rgb([255, 0, 0]), Color::Rgb([0, 0, 255])),
                cell("数", 2, Color::Rgb([0, 255, 0]), Color::Default),
                cell("", 0, Color::Default, Color::Default),
                cell("x", 1, Color::Default, Color::Default),
            ]],
        }],
        cursor: Some((4, 0)),
        cursor_shape: CursorShape::Block { blink: false },
        ..Frame::default()
    };
    let colors = Colors::default();
    let px = r.draw_offscreen(&drawlist::build(&frame, grid, &colors, GlyphOverflow::default()), grid, size).unwrap();
    let at = |x: u32, y: u32| -> [u8; 3] {
        let i = ((y * size.0 + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2]]
    };
    let cell_px = |col: u32, cols: u32| {
        (col * m.width..(col + cols) * m.width).flat_map(move |x| (0..m.height).map(move |y| (x, y)))
    };
    let bg = colors.background;
    assert!(cell_px(0, 1).all(|(x, y)| at(x, y) == bg), "an empty cell shows the background exactly");
    let blue = cell_px(1, 1).filter(|&(x, y)| at(x, y) == [0, 0, 255]).count();
    let red = cell_px(1, 1)
        .filter(|&(x, y)| {
            let c = at(x, y);
            c[0] > 150 && c[2] < 100
        })
        .count();
    assert!(blue > (m.width * m.height / 2) as usize && red > 5, "A: red on blue ({red} red, {blue} blue)");
    for half in [2, 3] {
        let green = cell_px(half, 1).filter(|&(x, y)| at(x, y)[1] > 120 && at(x, y)[0] < 100).count();
        assert!(green > 3, "数 spans both of its cells (cell {half}: {green})");
    }
    // The block cursor: the foreground colour, its character in the
    // background colour.
    let fg = colors.foreground;
    let on = cell_px(4, 1).filter(|&(x, y)| at(x, y) == fg).count();
    let dark = cell_px(4, 1)
        .filter(|&(x, y)| {
            let c = at(x, y);
            c[0] < 100
        })
        .count();
    assert!(on > (m.width * m.height / 2) as usize && dark > 3, "cursor over x ({on} lit, {dark} dark)");
    assert!(cell_px(5, 3).all(|(x, y)| at(x, y) == bg), "nothing beyond");
}

/// A Nerd Font icon of UDEV Gothic NF (U+E5FF: one cell wide, its picture
/// nearly two) is drawn whole before a blank cell, and cut at its own
/// before a character or with `GlyphOverflow::Never`.
fn icons_spill_into_a_blank_cell(r: &mut Renderer) {
    let m = r.metrics();
    let grid = Grid { cols: 4, rows: 1, cell_w: m.width, cell_h: m.height };
    let size = (grid.cols as u32 * m.width, m.height);
    let green = Color::Rgb([0, 255, 0]);
    let cell = |text: &str, fg| Cell { text: text.into(), width: 1, fg, bg: Color::Default, attrs: Attrs::default() };
    let colors = Colors::default();
    // Green pixels in cell `col` with the icon followed by `next`.
    let spilled = |r: &mut Renderer, next: &str, overflow| {
        let frame = Frame {
            text: vec![TextGrid {
                col: 0,
                row: 0,
                rows: vec![vec![cell("\u{e5ff}", green), cell(next, Color::Rgb([255, 0, 0]))]],
            }],
            ..Frame::default()
        };
        let px = r.draw_offscreen(&drawlist::build(&frame, grid, &colors, overflow), grid, size).unwrap();
        let greens = |col: u32| {
            (col * m.width..(col + 1) * m.width)
                .flat_map(|x| (0..m.height).map(move |y| (x, y)))
                .filter(|&(x, y)| {
                    let i = ((y * size.0 + x) * 4) as usize;
                    px[i + 1] > 120 && px[i] < 100 && px[i + 2] < 100
                })
                .count()
        };
        (greens(0), greens(1))
    };
    let (own, next) = spilled(r, " ", GlyphOverflow::BeforeSpace);
    assert!(own > 3 && next > 3, "drawn into the blank cell ({own} in its own, {next} in the next)");
    let (own, next) = spilled(r, "x", GlyphOverflow::BeforeSpace);
    assert!(own > 3 && next == 0, "cut before a character ({own}, {next})");
    let (own, next) = spilled(r, " ", GlyphOverflow::Never);
    assert!(own > 3 && next == 0, "cut with never ({own}, {next})");
}
