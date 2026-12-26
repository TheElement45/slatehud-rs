//! Build script for `slate-app`:
//! 1. Generates multi-resolution `OUT_DIR/slatehud.ico` (16, 24, 32, 48, 64, 128, 256 px)
//!    and `OUT_DIR/app_icon_64.png` from `assets/icon.png` with automatic uniform-background
//!    squircle cutout and anti-aliased edge decontamination (never mutating tracked `assets/`).
//! 2. Compiles `assets/slatehud.rc` with Windows SDK `rc.exe` (`/i <OUT_DIR>`) and links the
//!    `.res` file into `slate-app.exe` so Explorer, Task Manager, Start Menu, and Alt+Tab show
//!    the icon and `VERSIONINFO` metadata.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use image::imageops::{FilterType, resize};
use image::{ImageFormat, ImageReader, Rgba, RgbaImage};

const ICO_SIZES: &[u32] = &[16, 24, 32, 48, 64, 128, 256];

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let assets_dir = workspace_root.join("assets");
    let icon_src = assets_dir.join("icon.png");
    let rc_src = assets_dir.join("slatehud.rc");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let ico_dst = out_dir.join("slatehud.ico");
    let preview_png = out_dir.join("app_icon_64.png");

    println!("cargo:rerun-if-changed={}", icon_src.display());
    println!("cargo:rerun-if-changed={}", rc_src.display());

    if !icon_src.is_file() {
        panic!("missing required icon source: {}", icon_src.display());
    }

    let need_ico = is_stale(&icon_src, &ico_dst);
    let need_preview = is_stale(&icon_src, &preview_png);

    if need_ico || need_preview {
        let prepared = prepare_squircle_icon(&icon_src);
        if need_ico {
            let ico_bytes = encode_ico(&prepared, ICO_SIZES);
            write_atomic(&ico_dst, &ico_bytes);
        }
        if need_preview {
            let png64 = encode_png(&resize(&prepared, 64, 64, FilterType::Lanczos3));
            write_atomic(&preview_png, &png64);
        }
    }

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "windows" {
        if !rc_src.is_file() {
            panic!("missing required Windows resource script: {}", rc_src.display());
        }
        if !ico_dst.is_file() {
            panic!(
                "missing generated icon {} (expected from {})",
                ico_dst.display(),
                icon_src.display()
            );
        }
        let rc_exe = find_rc_exe().expect(
            "Windows SDK rc.exe not found; ensure a Windows 10/11 SDK or rc.exe is in PATH",
        );
        let out_res = out_dir.join("slatehud.res");
        let status = Command::new(&rc_exe)
            .arg("/nologo")
            .arg("/c65001")
            .arg("/fo")
            .arg(&out_res)
            .arg("/i")
            .arg(&out_dir)
            .arg(&rc_src)
            .status()
            .unwrap_or_else(|err| panic!("failed to invoke {}: {err}", rc_exe.display()));
        if !status.success() {
            panic!("rc.exe failed with status {status}");
        }
        println!("cargo:rustc-link-arg-bins={}", out_res.display());
    }
}

fn mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

fn is_stale(src: &Path, dst: &Path) -> bool {
    let Ok(meta) = fs::metadata(dst) else {
        return true;
    };
    if meta.len() < 128 {
        return true;
    }
    match (mtime(src), meta.modified().ok()) {
        (Some(s), Some(d)) => s > d,
        _ => true,
    }
}

fn write_atomic(dst: &Path, bytes: &[u8]) {
    if let Some(parent) = dst.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = dst.with_extension(format!(
        "{}.tmp",
        dst.extension().and_then(|e| e.to_str()).unwrap_or("bin")
    ));
    fs::write(&tmp, bytes).unwrap_or_else(|err| panic!("writing {}: {err}", tmp.display()));
    fs::rename(&tmp, dst)
        .unwrap_or_else(|err| panic!("renaming {} -> {}: {err}", tmp.display(), dst.display()));
}

#[inline]
fn luma(rgb: [f32; 3]) -> f32 {
    0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]
}

fn prepare_squircle_icon(src_path: &Path) -> RgbaImage {
    let mut img = ImageReader::open(src_path)
        .unwrap_or_else(|err| panic!("opening {}: {err}", src_path.display()))
        .with_guessed_format()
        .unwrap_or_else(|err| panic!("detecting format of {}: {err}", src_path.display()))
        .decode()
        .unwrap_or_else(|err| panic!("decoding {}: {err}", src_path.display()))
        .to_rgba8();

    let w = img.width() as usize;
    let h = img.height() as usize;
    if w == 0 || h == 0 {
        panic!("icon source image is empty");
    }

    // Check if the source already carries genuine corner alpha transparency.
    let corners = [
        img.get_pixel(0, 0).0[3],
        img.get_pixel((w - 1) as u32, 0).0[3],
        img.get_pixel(0, (h - 1) as u32).0[3],
        img.get_pixel((w - 1) as u32, (h - 1) as u32).0[3],
    ];
    let already_transparent = corners.iter().any(|&a| a < 250);

    if !already_transparent {
        let corner_bg = average_corner_bg(&img);
        let bg_l = luma(corner_bg);
        let light_bg = bg_l > 128.0;

        // BFS from the image perimeter through the uniform outer background (and soft outer drop
        // shadow on light backgrounds) stopping cleanly at the crisp squircle rim.
        let mut is_exterior = vec![false; w * h];
        let mut queue = VecDeque::new();

        let is_bg_candidate = |p: [u8; 4]| -> bool {
            let pl = luma([f32::from(p[0]), f32::from(p[1]), f32::from(p[2])]);
            if light_bg {
                pl >= 145.0
            } else {
                pl <= 110.0
            }
        };

        let mut try_seed = |x: usize, y: usize| {
            let idx = y * w + x;
            if !is_exterior[idx] && is_bg_candidate(img.get_pixel(x as u32, y as u32).0) {
                is_exterior[idx] = true;
                queue.push_back((x, y));
            }
        };

        for x in 0..w {
            try_seed(x, 0);
            try_seed(x, h - 1);
        }
        for y in 0..h {
            try_seed(0, y);
            try_seed(w - 1, y);
        }

        while let Some((x, y)) = queue.pop_front() {
            for (nx, ny) in [
                (x.wrapping_sub(1), y),
                (x + 1, y),
                (x, y.wrapping_sub(1)),
                (x, y + 1),
            ] {
                if nx < w && ny < h {
                    let nidx = ny * w + nx;
                    if !is_exterior[nidx] && is_bg_candidate(img.get_pixel(nx as u32, ny as u32).0)
                    {
                        is_exterior[nidx] = true;
                        queue.push_back((nx, ny));
                    }
                }
            }
        }

        // Compute boundary flags so outer/inner 1 px anti-aliased edge pixels get clean alpha
        // and RGB color decontamination against the local background (no white halo on dark UI).
        let mut adj_interior = vec![false; w * h];
        let mut adj_exterior = vec![false; w * h];
        for y in 0..h {
            for x in 0..w {
                let idx = y * w + x;
                let ext = is_exterior[idx];
                let mut found_other = false;
                'nbr: for dy in -1isize..=1 {
                    for dx in -1isize..=1 {
                        if dx == 0 && dy == 0 {
                            continue;
                        }
                        let nx = x as isize + dx;
                        let ny = y as isize + dy;
                        if nx >= 0 && ny >= 0 && (nx as usize) < w && (ny as usize) < h {
                            let n_ext = is_exterior[ny as usize * w + nx as usize];
                            if n_ext != ext {
                                found_other = true;
                                break 'nbr;
                            }
                        }
                    }
                }
                if found_other {
                    if ext {
                        adj_interior[idx] = true;
                    } else {
                        adj_exterior[idx] = true;
                    }
                }
            }
        }

        let orig = img.clone();
        for y in 0..h {
            for x in 0..w {
                let idx = y * w + x;
                if is_exterior[idx] && !adj_interior[idx] {
                    img.put_pixel(x as u32, y as u32, Rgba([0, 0, 0, 0]));
                    continue;
                }
                if !is_exterior[idx] && !adj_exterior[idx] {
                    continue;
                }

                // Fringe pixel (either 1 px outside or 1 px inside the BFS contour).
                let px = orig.get_pixel(x as u32, y as u32).0;
                let px_rgb = [f32::from(px[0]), f32::from(px[1]), f32::from(px[2])];
                let bg_rgb = sample_local_rgb(&orig, &is_exterior, &adj_interior, x, y, true, 3)
                    .unwrap_or(corner_bg);
                let fg_rgb = sample_local_rgb(&orig, &is_exterior, &adj_exterior, x, y, false, 3)
                    .unwrap_or(px_rgb);

                let local_bg_l = luma(bg_rgb);
                let local_fg_l = luma(fg_rgb);
                let px_l = luma(px_rgb);
                let denom = local_bg_l - local_fg_l;
                if denom.abs() < 25.0 {
                    let a = if is_exterior[idx] { 0 } else { 255 };
                    img.put_pixel(x as u32, y as u32, Rgba([px[0], px[1], px[2], a]));
                    continue;
                }
                let t = ((local_bg_l - px_l) / denom).clamp(0.0, 1.0);
                if is_exterior[idx] && t <= 0.08 {
                    img.put_pixel(x as u32, y as u32, Rgba([0, 0, 0, 0]));
                } else if !is_exterior[idx] && t >= 0.94 {
                    img.put_pixel(x as u32, y as u32, Rgba([px[0], px[1], px[2], 255]));
                } else {
                    let alpha = (t * 255.0).round().clamp(0.0, 255.0) as u8;
                    let unmix = |pc: f32, bc: f32| -> u8 {
                        if t < 0.12 {
                            bc.round().clamp(0.0, 255.0) as u8
                        } else {
                            ((pc - bc * (1.0 - t)) / t).round().clamp(0.0, 255.0) as u8
                        }
                    };
                    img.put_pixel(
                        x as u32,
                        y as u32,
                        Rgba([
                            unmix(px_rgb[0], bg_rgb[0]),
                            unmix(px_rgb[1], bg_rgb[1]),
                            unmix(px_rgb[2], bg_rgb[2]),
                            alpha,
                        ]),
                    );
                }
            }
        }
    }

    // Tight crop to opaque/semi-opaque icon bounds, then center in a square with ~3.2% margin
    // per side so the icon fills Windows Start Menu / Taskbar / Alt+Tab slots cleanly.
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (w, h, 0usize, 0usize);
    for y in 0..h {
        for x in 0..w {
            if img.get_pixel(x as u32, y as u32).0[3] >= 16 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if min_x > max_x || min_y > max_y {
        return resize(&img, 512, 512, FilterType::Lanczos3);
    }

    let bw = max_x - min_x + 1;
    let bh = max_y - min_y + 1;
    let content_max = bw.max(bh) as f32;
    let canvas_side = (content_max / 0.936).ceil() as u32;
    let mut square = RgbaImage::from_pixel(canvas_side, canvas_side, Rgba([0, 0, 0, 0]));
    let dst_x = (canvas_side as usize).saturating_sub(bw) / 2;
    let dst_y = (canvas_side as usize).saturating_sub(bh) / 2;
    for y in 0..bh {
        for x in 0..bw {
            let p = *img.get_pixel((min_x + x) as u32, (min_y + y) as u32);
            if p.0[3] > 0 {
                square.put_pixel((dst_x + x) as u32, (dst_y + y) as u32, p);
            }
        }
    }

    resize(&square, 512, 512, FilterType::Lanczos3)
}

fn average_corner_bg(img: &RgbaImage) -> [f32; 3] {
    let w = img.width();
    let h = img.height();
    let patch = 16.min(w / 4).min(h / 4).max(1);
    let mut sum = [0.0f64; 3];
    let mut count = 0.0f64;
    let origins = [
        (0, 0),
        (w - patch, 0),
        (0, h - patch),
        (w - patch, h - patch),
    ];
    for (ox, oy) in origins {
        for dy in 0..patch {
            for dx in 0..patch {
                let p = img.get_pixel(ox + dx, oy + dy).0;
                sum[0] += f64::from(p[0]);
                sum[1] += f64::from(p[1]);
                sum[2] += f64::from(p[2]);
                count += 1.0;
            }
        }
    }
    [
        (sum[0] / count) as f32,
        (sum[1] / count) as f32,
        (sum[2] / count) as f32,
    ]
}

fn sample_local_rgb(
    img: &RgbaImage,
    is_exterior: &[bool],
    is_fringe: &[bool],
    cx: usize,
    cy: usize,
    want_exterior: bool,
    radius: isize,
) -> Option<[f32; 3]> {
    let w = img.width() as usize;
    let h = img.height() as usize;
    let mut sum = [0.0f64; 3];
    let mut count = 0.0f64;
    for dy in -radius..=radius {
        for dx in -radius..=radius {
            let nx = cx as isize + dx;
            let ny = cy as isize + dy;
            if nx < 0 || ny < 0 || (nx as usize) >= w || (ny as usize) >= h {
                continue;
            }
            let nidx = ny as usize * w + nx as usize;
            if is_exterior[nidx] == want_exterior && !is_fringe[nidx] {
                let p = img.get_pixel(nx as u32, ny as u32).0;
                sum[0] += f64::from(p[0]);
                sum[1] += f64::from(p[1]);
                sum[2] += f64::from(p[2]);
                count += 1.0;
            }
        }
    }
    (count > 0.0).then_some([
        (sum[0] / count) as f32,
        (sum[1] / count) as f32,
        (sum[2] / count) as f32,
    ])
}

fn encode_png(img: &RgbaImage) -> Vec<u8> {
    let mut buf = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .expect("encoding PNG frame");
    buf
}

fn encode_dib_frame(img: &RgbaImage) -> Vec<u8> {
    let sz = img.width();
    debug_assert_eq!(sz, img.height());
    let mask_stride = ((sz + 31) / 32) * 4;
    let pixel_bytes = (sz * sz * 4) as usize;
    let mask_bytes = (mask_stride * sz) as usize;
    let mut out = Vec::with_capacity(40 + pixel_bytes + mask_bytes);

    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&(sz as i32).to_le_bytes()); // biWidth
    out.extend_from_slice(&((sz * 2) as i32).to_le_bytes()); // biHeight (XOR + AND)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&((pixel_bytes + mask_bytes) as u32).to_le_bytes()); // biSizeImage
    out.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    // Bottom-up 32-bit BGRA XOR mask
    for y in (0..sz).rev() {
        for x in 0..sz {
            let p = img.get_pixel(x, y).0;
            out.push(p[2]); // B
            out.push(p[1]); // G
            out.push(p[0]); // R
            out.push(p[3]); // A
        }
    }

    // Bottom-up 1-bit AND mask (bit=1 => transparent pixel for legacy GDI viewers)
    let mut row = vec![0u8; mask_stride as usize];
    for y in (0..sz).rev() {
        row.fill(0);
        for x in 0..sz {
            if img.get_pixel(x, y).0[3] < 128 {
                let byte_idx = (x / 8) as usize;
                let bit = 7 - (x % 8);
                row[byte_idx] |= 1u8 << bit;
            }
        }
        out.extend_from_slice(&row);
    }

    out
}

fn encode_ico(master: &RgbaImage, sizes: &[u32]) -> Vec<u8> {
    let mut payloads = Vec::with_capacity(sizes.len());
    for &sz in sizes {
        let frame = resize(master, sz, sz, FilterType::Lanczos3);
        let bytes = if sz >= 256 {
            encode_png(&frame)
        } else {
            encode_dib_frame(&frame)
        };
        payloads.push((sz, bytes));
    }

    let header_len = 6 + payloads.len() * 16;
    let total_len: usize = header_len + payloads.iter().map(|(_, b)| b.len()).sum::<usize>();
    let mut ico = Vec::with_capacity(total_len);

    // ICONDIR
    ico.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // idType = ICO
    ico.extend_from_slice(&(payloads.len() as u16).to_le_bytes()); // idCount

    let mut offset = header_len as u32;
    for (sz, bytes) in &payloads {
        let dim = if *sz >= 256 { 0u8 } else { *sz as u8 };
        ico.push(dim); // bWidth
        ico.push(dim); // bHeight
        ico.push(0); // bColorCount
        ico.push(0); // bReserved
        ico.extend_from_slice(&1u16.to_le_bytes()); // wPlanes
        ico.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
        ico.extend_from_slice(&(bytes.len() as u32).to_le_bytes()); // dwBytesInRes
        ico.extend_from_slice(&offset.to_le_bytes()); // dwImageOffset
        offset += bytes.len() as u32;
    }

    for (_, bytes) in payloads {
        ico.extend_from_slice(&bytes);
    }

    ico
}

fn find_rc_exe() -> Option<PathBuf> {
    // 1. Check PATH first.
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // 2. Check active WindowsSdkDir / WindowsSDKVersion env vars.
    if let (Ok(sdk_dir), Ok(sdk_ver)) = (env::var("WindowsSdkDir"), env::var("WindowsSDKVersion")) {
        let ver = sdk_ver.trim().trim_end_matches(['\\', '/']);
        let candidate = PathBuf::from(&sdk_dir)
            .join("bin")
            .join(ver)
            .join("x64")
            .join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    // 3. Probe standard Windows Kits install roots and pick the numerically newest 10.* SDK.
    let kits_root = env::var_os("ProgramFiles(x86)")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"))
        .join(r"Windows Kits\10\bin");

    let mut versions: Vec<(Vec<u32>, PathBuf)> = Vec::new();
    if let Ok(entries) = fs::read_dir(&kits_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(parsed) = parse_sdk_version(&name) {
                let candidate = entry.path().join(r"x64\rc.exe");
                if candidate.is_file() {
                    versions.push((parsed, candidate));
                }
            }
        }
    }
    versions.sort_by(|a, b| b.0.cmp(&a.0));
    versions.into_iter().next().map(|(_, path)| path)
}

fn parse_sdk_version(name: &str) -> Option<Vec<u32>> {
    if !name.starts_with("10.") {
        return None;
    }
    name.split('.').map(|part| part.parse::<u32>().ok()).collect()
}
