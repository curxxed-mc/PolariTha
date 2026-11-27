//! Live lighting for the Talitha: the PC renders every frame and streams it
//! with the vendor's real-time command (wired cmd 8). Nothing is written to
//! the keyboard's flash; when streaming stops it goes back to its own effect.
//!
//! A scene is read from $XDG_CONFIG_HOME/polaritha/live.json (or a path given
//! on the command line):
//!
//! ```json
//! {
//!   "fps": 20,
//!   "brightness": 1.0,
//!   "background": { "type": "rainbow", "speed": 0.15, "spread": 1.0, "skip_hue": [150, 210], "brightness": 0.3 },
//!   "keys": { "Esc": "ff8800" }
//! }
//! ```
//!
//! `speed` is rainbow cycles per second, `spread` how many hue cycles fit
//! across the keyboard, and `skip_hue` a hue range (degrees) the rainbow never
//! shows; its `brightness` dims only the rainbow. `keys` pins keys, by label
//! or matrix index, to fixed colours.
//!
//! A key sent as pure black shows the keyboard's own effect instead, so set
//! that effect to Off for dark keys. Frames need a pause between them: sending
//! them back to back made the keyboard drop off USB.

use crate::talitha::{self, Key, MATRIX_LEN};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Scene {
    pub fps: f32,
    pub brightness: f32,
    pub background: Background,
    pub keys: BTreeMap<String, String>,
}

impl Default for Scene {
    fn default() -> Self {
        Self { fps: 20.0, brightness: 1.0, background: Background::default(), keys: BTreeMap::new() }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Background {
    Rainbow {
        #[serde(default = "default_speed")]
        speed: f32,
        #[serde(default = "default_spread")]
        spread: f32,
        #[serde(default)]
        skip_hue: Option<[f32; 2]>,
        /// Scales only the rainbow, so pinned keys stand out (0..1).
        #[serde(default = "default_bg_brightness")]
        brightness: f32,
    },
    Solid {
        color: String,
    },
    Off,
}

fn default_speed() -> f32 {
    0.15
}
fn default_spread() -> f32 {
    1.0
}
fn default_bg_brightness() -> f32 {
    1.0
}

impl Default for Background {
    fn default() -> Self {
        Background::Rainbow { speed: default_speed(), spread: default_spread(), skip_hue: None, brightness: 1.0 }
    }
}

pub fn parse_hex(s: &str) -> Option<[u8; 3]> {
    let v = u32::from_str_radix(s.trim_start_matches('#'), 16).ok()?;
    (s.trim_start_matches('#').len() == 6).then_some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

/// HSV with s = v = 1; `h` in degrees.
pub fn hue_rgb(h: f32) -> [u8; 3] {
    let h = h.rem_euclid(360.0) / 60.0;
    let x = 1.0 - (h % 2.0 - 1.0).abs();
    let (r, g, b) = match h as u32 {
        0 => (1.0, x, 0.0),
        1 => (x, 1.0, 0.0),
        2 => (0.0, 1.0, x),
        3 => (0.0, x, 1.0),
        4 => (x, 0.0, 1.0),
        _ => (1.0, 0.0, x),
    };
    [(r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8]
}

/// Maps `t` (cycles, any real) onto the hue circle minus `skip`, so the
/// rainbow runs continuously through every hue except the skipped arc.
pub fn rainbow_hue(t: f32, skip: Option<[f32; 2]>) -> f32 {
    let t = t.rem_euclid(1.0);
    match skip {
        Some([a, b]) => {
            let (a, b) = (a.rem_euclid(360.0), b.rem_euclid(360.0));
            let gap = (b - a).rem_euclid(360.0);
            b + t * (360.0 - gap)
        }
        None => t * 360.0,
    }
}

/// A scene resolved against the layout, ready to render.
pub struct Renderer {
    scene: Scene,
    /// (matrix index, horizontal position 0..1) for every key.
    keys: Vec<(usize, f32)>,
    pinned: BTreeMap<usize, [u8; 3]>,
}

impl Renderer {
    pub fn new(scene: Scene, layout: &[Key]) -> Result<Self, String> {
        let (lo, hi) = layout
            .iter()
            .filter(|k| k.rect[2] > 0)
            .fold((i32::MAX, i32::MIN), |(lo, hi), k| (lo.min(k.rect[0]), hi.max(k.rect[2])));
        let w = (hi - lo).max(1) as f32;
        let keys = layout
            .iter()
            .filter(|k| k.matrix < MATRIX_LEN)
            .map(|k| (k.matrix, ((k.rect[0] + k.rect[2]) as f32 / 2.0 - lo as f32) / w))
            .collect();
        let mut pinned = BTreeMap::new();
        for (name, hex) in &scene.keys {
            let c = parse_hex(hex).ok_or_else(|| format!("bad colour \"{hex}\" for key {name}"))?;
            let m = match name.parse::<usize>() {
                Ok(m) if m < MATRIX_LEN => m,
                _ => layout
                    .iter()
                    .find(|k| k.label.eq_ignore_ascii_case(name))
                    .map(|k| k.matrix)
                    .ok_or_else(|| format!("unknown key \"{name}\""))?,
            };
            pinned.insert(m, c);
        }
        if let Background::Solid { color } = &scene.background {
            parse_hex(color).ok_or_else(|| format!("bad background colour \"{color}\""))?;
        }
        Ok(Self { scene, keys, pinned })
    }

    pub fn frame(&self, secs: f32) -> [[u8; 3]; MATRIX_LEN] {
        let mut f = [[0u8; 3]; MATRIX_LEN];
        for &(m, x) in &self.keys {
            f[m] = match &self.scene.background {
                Background::Rainbow { speed, spread, skip_hue, brightness } => {
                    let b = brightness.clamp(0.0, 1.0);
                    hue_rgb(rainbow_hue(secs * speed - x * spread, *skip_hue)).map(|v| (v as f32 * b).round() as u8)
                }
                Background::Solid { color } => parse_hex(color).unwrap_or_default(),
                Background::Off => [0; 3],
            };
        }
        for (&m, &c) in &self.pinned {
            f[m] = c;
        }
        let b = self.scene.brightness.clamp(0.0, 1.0);
        for c in f.iter_mut() {
            for v in c.iter_mut() {
                *v = (*v as f32 * b).round() as u8;
            }
        }
        f
    }
}

pub fn load_scene(path: Option<&Path>) -> Result<Scene, String> {
    let p = path.map(Path::to_path_buf).unwrap_or_else(|| crate::config::dir().join("live.json"));
    let s = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    serde_json::from_str(&s).map_err(|e| format!("{}: {e}", p.display()))
}

/// Streams `scene` until `stop` is set. Waits for the keyboard's cable and
/// reconnects after unplugging or suspend.
pub fn run(scene: Scene, stop: &AtomicBool, verbose: bool) -> Result<(), String> {
    let r = Renderer::new(scene.clone(), &talitha::layout())?;
    let period = Duration::from_secs_f32(1.0 / scene.fps.clamp(1.0, 30.0));
    let start = Instant::now();
    let mut waiting = false;
    while !stop.load(Ordering::Relaxed) {
        let dev = match talitha::Device::open_wired() {
            Ok(d) => d,
            Err(e) => {
                if !waiting {
                    eprintln!("waiting for the Talitha's USB cable ({e})");
                    waiting = true;
                }
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
        };
        if waiting || verbose {
            eprintln!("streaming to the Talitha");
        }
        waiting = false;
        if let Err(e) = stream(&dev, &r, start, period, stop) {
            eprintln!("keyboard lost: {e}");
            std::thread::sleep(Duration::from_secs(2));
        }
    }
    Ok(())
}

fn stream(dev: &talitha::Device, r: &Renderer, start: Instant, period: Duration, stop: &AtomicBool) -> io::Result<()> {
    let mut next = Instant::now();
    // After the app has used the keyboard, give it a moment before resuming.
    let mut busy_until = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        if Instant::now() >= busy_until && !dev.stream_frame(&r.frame(start.elapsed().as_secs_f32()))? {
            busy_until = Instant::now() + Duration::from_millis(500);
        }
        next += period;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipped_hues_never_appear() {
        for i in 0..1000 {
            let h = rainbow_hue(i as f32 / 1000.0, Some([150.0, 210.0])).rem_euclid(360.0);
            assert!(!(150.0 < h && h < 210.0), "hue {h}");
        }
    }

    #[test]
    fn pins_override_background() {
        let mut keys = BTreeMap::new();
        keys.insert("K".to_string(), "ff8800".to_string());
        let scene = Scene { keys, ..Scene::default() };
        let layout = talitha::layout();
        let r = Renderer::new(scene, &layout).unwrap();
        let k = layout.iter().find(|k| k.label == "K").unwrap().matrix;
        assert_eq!(r.frame(3.0)[k], [0xff, 0x88, 0x00]);
    }
}
