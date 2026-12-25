//! Tile grid proof image (Gemini fix-5): all 13 categories at the
//! 51px master (150% DPI), enlarged 2x nearest for inspection,
//! written as binary PPM to argv[1]. Original programmatic art.
use spotlight_common::icons::{render_tile, IconCategory};
fn main() {
    let path = std::env::args().nth(1).expect("output .ppm path");
    let px = 51i32;
    let zoom = 2i32;
    let cols = 7i32;
    let rows = 2i32;
    let gap = 14i32;
    let cell = px * zoom + gap;
    let w = cols * cell + gap;
    let h = rows * cell + gap;
    // light background like the search window
    let mut img = vec![247u8; (w * h * 3) as usize];
    for (i, cat) in IconCategory::ALL.iter().enumerate() {
        let tile = render_tile(*cat, px);
        let cx = gap + (i as i32 % cols) * cell;
        let cy = gap + (i as i32 / cols) * cell;
        for y in 0..px * zoom {
            for x in 0..px * zoom {
                let s = (((y / zoom) * px + x / zoom) * 4) as usize;
                let (b, g, r, a) = (tile[s] as u32, tile[s + 1] as u32, tile[s + 2] as u32, tile[s + 3] as u32);
                let d = (((cy + y) * w + cx + x) * 3) as usize;
                // premultiplied over bg 247
                img[d] = (r + 247 * (255 - a) / 255) as u8;
                img[d + 1] = (g + 247 * (255 - a) / 255) as u8;
                img[d + 2] = (b + 247 * (255 - a) / 255) as u8;
            }
        }
    }
    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    out.extend_from_slice(&img);
    std::fs::write(&path, out).unwrap();
    println!("wrote {path} {w}x{h}");
}
