#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::path::PathBuf;

const DIM: u32 = 64;

fn pixel_rgba(x: u32, y: u32) -> [u8; 4] {
    let fx = x as f32 + 0.5;
    let fy = y as f32 + 0.5;
    let cx = 32.0_f32;
    let cy = 32.0_f32;

    let half = 28.0_f32;
    let r = 13.0_f32;
    let qx = (fx - cx).abs() - (half - r);
    let qy = (fy - cy).abs() - (half - r);
    let out_dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;

    if out_dist > 0.8 {
        return [0, 0, 0, 0];
    }
    let edge_alpha = ((0.8 - out_dist) / 1.6).clamp(0.0, 1.0);

    let t = (fy / 64.0).clamp(0.0, 1.0);
    let mut red = (16.0 + 8.0 * (1.0 - t)) as u8;
    let mut green = (24.0 + 28.0 * (1.0 - t)) as u8;
    let mut blue = (30.0 + 20.0 * (1.0 - t)) as u8;

    if out_dist > -2.4 {
        red = 39;
        green = 196;
        blue = 122;
    }

    let dx = (fx - cx).abs();
    let roof_y = 17.0 + dx * 0.78;
    let on_roof = dx <= 16.5 && (fy - roof_y).abs() <= 2.4;
    let on_walls = (10.5..=13.3).contains(&dx) && (28.0..=45.5).contains(&fy);
    let on_base = dx <= 13.3 && (43.0..=45.8).contains(&fy);
    let on_core = (fx - cx).hypot(fy - 36.0) <= 4.6;

    if on_roof || on_walls || on_base {
        red = 242;
        green = 250;
        blue = 246;
    } else if on_core {
        red = 46;
        green = 213;
        blue = 132;
    }

    [red, green, blue, (edge_alpha * 255.0) as u8]
}

fn generate_ico_bytes() -> Vec<u8> {
    let xor_bytes = DIM * DIM * 4;
    let and_row_bytes = DIM.div_ceil(32) * 4;
    let and_bytes = and_row_bytes * DIM;
    let dib_size = 40 + xor_bytes + and_bytes;

    let mut out = Vec::with_capacity(22 + dib_size as usize);
    out.extend_from_slice(&[0, 0, 1, 0, 1, 0]);
    out.push(DIM as u8);
    out.push(DIM as u8);
    out.push(0);
    out.push(0);
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&dib_size.to_le_bytes());
    out.extend_from_slice(&22u32.to_le_bytes());

    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(DIM as i32).to_le_bytes());
    out.extend_from_slice(&((DIM * 2) as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(xor_bytes + and_bytes).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]);

    for y_rev in 0..DIM {
        let y = (DIM - 1) - y_rev;
        for x in 0..DIM {
            let [r, g, b, a] = pixel_rgba(x, y);
            out.extend_from_slice(&[b, g, r, a]);
        }
    }
    out.resize(out.len() + and_bytes as usize, 0u8);
    out
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let Some(out_os) = env::var_os("OUT_DIR") else {
        return;
    };
    let ico_path = PathBuf::from(out_os).join("free-home-line.ico");
    let ico_bytes = generate_ico_bytes();
    let _ = fs::write(&ico_path, ico_bytes);

    if cfg!(windows) && env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        if let Some(ico_str) = ico_path.to_str() {
            res.set_icon(ico_str);
        }
        let _ = res.compile();
    }
}
