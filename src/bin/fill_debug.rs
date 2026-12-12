//! Throwaway diagnostic: run the frame background key-out with parent
//! tracking, trace how the fill reached the controller body, scan the
//! outline transitions, and write a magenta composite of what survives.

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

fn decode_png(path: &Path) -> Result<(Vec<u8>, usize, usize), String> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut decoder = png::Decoder::new(BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut buf = vec![0u8; reader.output_buffer_size().unwrap_or(0)];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let (w, h) = (info.width as usize, info.height as usize);
    let raw = &buf[..info.line_size.saturating_mul(h).min(buf.len())];
    let mut rgba = Vec::with_capacity(w * h * 4);
    match info.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(&raw[..(w * h * 4).min(raw.len())]),
        png::ColorType::Rgb => {
            for p in raw[..(w * h * 3).min(raw.len())].chunks_exact(3) {
                rgba.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
        }
        other => return Err(format!("unhandled {other:?}")),
    }
    Ok((rgba, w, h))
}

fn colour_step(px: &[u8], i: usize, j: usize) -> i32 {
    let a = &px[i * 4..i * 4 + 3];
    let b = &px[j * 4..j * 4 + 3];
    a.iter()
        .zip(b.iter())
        .map(|(x, y)| (*x as i32 - *y as i32).abs())
        .max()
        .unwrap_or(0)
}

fn seed(
    px: &[u8],
    visited: &mut [bool],
    parents: &mut [usize],
    queue: &mut VecDeque<usize>,
    w: usize,
    x: usize,
    y: usize,
) {
    let i = y * w + x;
    if !visited[i] && px[i * 4 + 3] > 0 {
        visited[i] = true;
        parents[i] = usize::MAX; // root
        queue.push_back(i);
    }
}

fn key_out(px: &mut [u8], w: usize, h: usize, parents: &mut [usize]) {
    const TOL: i32 = 18;
    const OUTLINE_FLOOR: i32 = 60; // see main.rs: dark outline = barrier
    let mut visited = vec![false; w * h];
    let mut queue: VecDeque<usize> = VecDeque::new();

    for x in 0..w {
        seed(px, &mut visited, parents, &mut queue, w, x, 0);
        seed(px, &mut visited, parents, &mut queue, w, x, h - 1);
    }
    for y in 0..h {
        seed(px, &mut visited, parents, &mut queue, w, 0, y);
        seed(px, &mut visited, parents, &mut queue, w, w - 1, y);
    }
    seed(px, &mut visited, parents, &mut queue, w, 455, 250);
    seed(px, &mut visited, parents, &mut queue, w, 1463, 250);

    while let Some(i) = queue.pop_front() {
        px[i * 4 + 3] = 0;
        let (x, y) = (i % w, i / w);
        let mut nb = [0usize; 4];
        let mut n = 0;
        if x + 1 < w { nb[n] = i + 1; n += 1; }
        if x > 0 { nb[n] = i - 1; n += 1; }
        if y + 1 < h { nb[n] = i + w; n += 1; }
        if y > 0 { nb[n] = i - w; n += 1; }
        for &j in &nb[..n] {
            if visited[j] || px[j * 4 + 3] == 0 { continue; }
            if (px[j * 4] as i32 + px[j * 4 + 1] as i32 + px[j * 4 + 2] as i32) / 3
                < OUTLINE_FLOOR
            {
                continue;
            }
            if colour_step(px, i, j) <= TOL {
                visited[j] = true;
                parents[j] = i;
                queue.push_back(j);
            }
        }
    }
}

fn trace(px: &[u8], w: usize, parents: &[usize], label: &str, target: (usize, usize)) {
    let mut i = target.1 * w + target.0;
    if px[i * 4 + 3] != 0 {
        println!("trace {label}: target NOT eaten");
        return;
    }
    let mut path = Vec::new();
    let mut guard = 0;
    loop {
        path.push(i);
        let p = parents[i];
        if p == usize::MAX { break; }
        i = p;
        guard += 1;
        if guard > 5_000_000 { println!("trace {label}: runaway"); return; }
    }
    println!(
        "trace {label}: {} steps, root=({},{}) colour=({},{},{})",
        path.len(),
        path.last().unwrap() % w,
        path.last().unwrap() / w,
        px[path.last().unwrap() * 4],
        px[path.last().unwrap() * 4 + 1],
        px[path.last().unwrap() * 4 + 2],
    );
    // Print the path root -> target, sampling: every step if short, else
    // every 10th plus any big colour jump.
    let mut prev_rgb = (0i32, 0i32, 0i32);
    for (k, &idx) in path.iter().rev().enumerate() {
        let rgb = (
            px[idx * 4] as i32,
            px[idx * 4 + 1] as i32,
            px[idx * 4 + 2] as i32,
        );
        let jump = (rgb.0 - prev_rgb.0).abs().max((rgb.1 - prev_rgb.1).abs()).max((rgb.2 - prev_rgb.2).abs());
        if k < 12 || k + 12 >= path.len() || k % 10 == 0 || jump > 25 {
            println!(
                "  #{k:>5} ({:>4},{:>4}) rgb=({:>3},{:>3},{:>3}) jump={jump}",
                idx % w,
                idx / w,
                rgb.0,
                rgb.1,
                rgb.2
            );
        }
        prev_rgb = rgb;
    }
}

fn scan_row(px: &[u8], w: usize, label: &str, fixed: usize, from: usize, to: usize, step: usize, vertical: bool) {
    print!("scan {label}: ");
    for v in (from..=to).step_by(step) {
        let (x, y) = if vertical { (fixed, v) } else { (v, fixed) };
        let i = (y * w + x) * 4;
        print!("[{}:{}:{}:{}:{}a{}] ", x, y, px[i], px[i + 1], px[i + 2], px[i + 3]);
    }
    println!();
}

fn main() {
    let dir = std::env::args().nth(1).unwrap_or_else(|| "assets".into());
    let dir = Path::new(&dir);

    let (mut px, w, h) = decode_png(&dir.join("gamepadframe.png")).expect("decode frame");
    println!("frame: {w}x{h}");

    println!("== colour transitions BEFORE fill ==");
    scan_row(&px, w, "vertical x=960 (top edge)", 960, 150, 360, 6, true);
    scan_row(&px, w, "horizontal y=600 (left grip)", 600, 380, 620, 6, false);
    scan_row(&px, w, "horizontal y=250 (left box->body)", 250, 420, 620, 6, false);
    scan_row(&px, w, "vertical x=1237 (yellow button)", 1237, 230, 340, 4, true);

    let mut parents = vec![usize::MAX; w * h];
    key_out(&mut px, w, h, &mut parents);

    println!("== traces AFTER fill ==");
    trace(&px, w, &parents, "body centre", (960, 530));
    trace(&px, w, &parents, "yellow face", (1237, 297));

    // magenta composite
    let mut out = Vec::with_capacity(w * h * 3);
    for p in px.chunks_exact(4) {
        let a = p[3] as u32;
        for c in 0..3 {
            let v = (p[c] as u32 * a + [255u32, 0, 255][c] * (255 - a)) / 255;
            out.push(v as u8);
        }
    }
    let file = File::create("/tmp/opencode/frame_keyed.png").expect("create");
    let mut encoder = png::Encoder::new(file, w as u32, h as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .expect("header")
        .write_image_data(&out)
        .expect("data");
    println!("wrote /tmp/opencode/frame_keyed.png");
}
