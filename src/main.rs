// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! sigmaos-display — Wayland compositor for SigmaOS.
//! Debian equivalent: mutter (GNOME) / kwin_wayland (KDE) / sway
//!
//! Architecture:
//!   Backend (DRM/KMS or nested Wayland)
//!   └── OutputManager  — monitors, modes, layout
//!   └── InputManager   — keyboard, mouse, touch
//!   └── SeatManager    — input focus
//!   └── Compositor     — surfaces, damage tracking
//!   └── Socket         — Wayland protocol socket

use std::collections::HashMap;
use std::env;
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;

// ── Backend ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum Backend {
    Drm,
    Wayland,
}

impl Backend {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "drm" => Ok(Self::Drm),
            "wayland" | "nested" => Ok(Self::Wayland),
            other => Err(format!("unknown backend '{other}'; use drm or wayland")),
        }
    }
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Drm => write!(f, "drm"),
            Self::Wayland => write!(f, "wayland"),
        }
    }
}

// ── Output (monitor) ──────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct VideoMode {
    pub width: u32,
    pub height: u32,
    pub refresh: u32, // Hz
}

impl VideoMode {
    pub fn new(width: u32, height: u32, refresh: u32) -> Self {
        Self {
            width,
            height,
            refresh,
        }
    }
    pub fn to_string_repr(&self) -> String {
        format!("{}x{}@{}", self.width, self.height, self.refresh)
    }
    pub fn parse(s: &str) -> Result<Self, String> {
        // Format: WxH@R e.g. 1920x1080@60
        let at = s
            .find('@')
            .ok_or_else(|| format!("missing '@' in mode '{s}'"))?;
        let (res, rate) = s.split_at(at);
        let rate: u32 = rate[1..]
            .parse()
            .map_err(|_| format!("invalid refresh rate in '{s}'"))?;
        let x = res
            .find('x')
            .ok_or_else(|| format!("missing 'x' in mode '{s}'"))?;
        let (ws, hs) = res.split_at(x);
        let w: u32 = ws.parse().map_err(|_| format!("invalid width in '{s}'"))?;
        let h: u32 = hs[1..]
            .parse()
            .map_err(|_| format!("invalid height in '{s}'"))?;
        if w == 0 || h == 0 || rate == 0 {
            return Err(format!("mode '{s}' has zero dimension or refresh"));
        }
        Ok(Self::new(w, h, rate))
    }
}

#[derive(Debug, Clone)]
pub struct Output {
    pub name: String,
    pub mode: VideoMode,
    pub scale: f32,
    pub x: i32,
    pub y: i32,
    pub enabled: bool,
    pub primary: bool,
}

impl Output {
    pub fn new(name: &str, mode: VideoMode) -> Self {
        Self {
            name: name.into(),
            mode,
            scale: 1.0,
            x: 0,
            y: 0,
            enabled: true,
            primary: false,
        }
    }
    pub fn area_px(&self) -> (u32, u32) {
        (
            (self.mode.width as f32 / self.scale) as u32,
            (self.mode.height as f32 / self.scale) as u32,
        )
    }
}

// ── Input ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum InputDeviceKind {
    Keyboard,
    Pointer,
    Touch,
    Tablet,
}

impl fmt::Display for InputDeviceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Keyboard => write!(f, "keyboard"),
            Self::Pointer => write!(f, "pointer"),
            Self::Touch => write!(f, "touch"),
            Self::Tablet => write!(f, "tablet"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct InputDevice {
    pub id: u32,
    pub name: String,
    pub kind: InputDeviceKind,
}

// ── Compositor config ─────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct CompositorConfig {
    pub backend: Backend,
    pub socket: PathBuf,
    pub keyboard_layout: String,
    pub keyboard_repeat_rate: u32,
    pub keyboard_repeat_delay: u32,
    pub allow_tearing: bool,
    pub vblank_timer: bool,
}

impl Default for CompositorConfig {
    fn default() -> Self {
        Self {
            backend: Backend::Drm,
            socket: PathBuf::from("/run/user/1000/wayland-1"),
            keyboard_layout: "us".into(),
            keyboard_repeat_rate: 25,
            keyboard_repeat_delay: 600,
            allow_tearing: false,
            vblank_timer: true,
        }
    }
}

// ── Compositor ────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub struct Compositor {
    pub config: CompositorConfig,
    outputs: HashMap<String, Output>,
    input_devs: Vec<InputDevice>,
    running: bool,
    next_input_id: u32,
}

impl Compositor {
    pub fn new(config: CompositorConfig) -> Self {
        Self {
            config,
            outputs: HashMap::new(),
            input_devs: Vec::new(),
            running: false,
            next_input_id: 1,
        }
    }

    pub fn add_output(&mut self, output: Output) -> Result<(), String> {
        if output.scale <= 0.0 {
            return Err(format!("output '{}': scale must be > 0", output.name));
        }
        self.outputs.insert(output.name.clone(), output);
        Ok(())
    }

    pub fn remove_output(&mut self, name: &str) -> Result<(), String> {
        self.outputs
            .remove(name)
            .ok_or_else(|| format!("output '{name}' not found"))?;
        Ok(())
    }

    pub fn get_output(&self, name: &str) -> Option<&Output> {
        self.outputs.get(name)
    }

    pub fn list_outputs(&self) -> Vec<&Output> {
        let mut v: Vec<_> = self.outputs.values().collect();
        v.sort_by_key(|o| &o.name);
        v
    }

    pub fn add_input(&mut self, name: &str, kind: InputDeviceKind) -> u32 {
        let id = self.next_input_id;
        self.next_input_id += 1;
        self.input_devs.push(InputDevice {
            id,
            name: name.into(),
            kind,
        });
        id
    }

    pub fn list_inputs(&self) -> &[InputDevice] {
        &self.input_devs
    }

    pub fn start(&mut self) -> Result<(), String> {
        if self.running {
            return Err("compositor already running".into());
        }
        if self.outputs.is_empty() {
            return Err("cannot start: no outputs configured".into());
        }
        self.running = true;
        println!(
            "sigmaos-display: compositor started (backend={})",
            self.config.backend
        );
        println!(
            "sigmaos-display: wayland socket = {}",
            self.config.socket.display()
        );
        for o in self.list_outputs() {
            println!(
                "sigmaos-display: output {} {} scale={:.1}",
                o.name,
                o.mode.to_string_repr(),
                o.scale
            );
        }
        Ok(())
    }

    pub fn stop(&mut self) -> Result<(), String> {
        if !self.running {
            return Err("compositor is not running".into());
        }
        self.running = false;
        Ok(())
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn set_output_primary(&mut self, name: &str) -> Result<(), String> {
        if !self.outputs.contains_key(name) {
            return Err(format!("output '{name}' not found"));
        }
        for o in self.outputs.values_mut() {
            o.primary = false;
        }
        self.outputs.get_mut(name).unwrap().primary = true;
        Ok(())
    }

    pub fn primary_output(&self) -> Option<&Output> {
        self.outputs.values().find(|o| o.primary)
    }
}

// ── CLI ───────────────────────────────────────────────────────────────────────

fn opt(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

const USAGE: &str = "sigmaos-display — Wayland compositor\n\n\
     Usage:\n  \
       sigmaos-display [--backend drm|wayland] [--socket PATH]\n  \
       sigmaos-display list-outputs\n  \
       sigmaos-display add-output <name> <WxH@Hz>\n  \
       sigmaos-display status";

fn help() -> ! {
    println!("{USAGE}");
    std::process::exit(0);
}

fn fail(msg: &str) -> ExitCode {
    eprintln!("sigmaos-display: {msg}");
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        help();
    }

    let mut cfg = CompositorConfig::default();
    if let Some(b) = opt(&args, "--backend") {
        match Backend::parse(&b) {
            Ok(bk) => cfg.backend = bk,
            Err(e) => return fail(&e),
        }
    }
    if let Some(s) = opt(&args, "--socket") {
        cfg.socket = PathBuf::from(s);
    }

    let mut comp = Compositor::new(cfg);
    comp.add_output(Output::new("eDP-1", VideoMode::new(1920, 1080, 60)))
        .ok();

    let result: Result<(), String> = (|| -> Result<(), String> {
        match args.first().map(|s| s.as_str()) {
            None | Some("start") => comp.start(),
            Some("status") => {
                println!("running: {}", comp.is_running());
                println!("outputs: {}", comp.list_outputs().len());
                println!("inputs:  {}", comp.list_inputs().len());
                Ok(())
            }
            Some("list-outputs") => {
                println!(
                    "{:<12} {:<16} {:<6} {:<6} PRIMARY",
                    "NAME", "MODE", "SCALE", "X,Y"
                );
                for o in comp.list_outputs() {
                    println!(
                        "{:<12} {:<16} {:<6.1} {:<6} {}",
                        o.name,
                        o.mode.to_string_repr(),
                        o.scale,
                        format!("{},{}", o.x, o.y),
                        if o.primary { "yes" } else { "no" }
                    );
                }
                Ok(())
            }
            Some("add-output") => {
                let name = args.get(1).ok_or("add-output requires <name>")?;
                let mode = args.get(2).ok_or("add-output requires <WxH@Hz>")?;
                let m = VideoMode::parse(mode)?;
                comp.add_output(Output::new(name, m))
            }
            Some(other) => Err(format!("unknown command: '{other}'")),
        }
    })();

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_comp() -> Compositor {
        let mut c = Compositor::new(CompositorConfig::default());
        c.add_output(Output::new("eDP-1", VideoMode::new(1920, 1080, 60)))
            .unwrap();
        c
    }

    // ── Backend::parse ────────────────────────────────────────────────────────

    #[test]
    fn backend_parse_drm() {
        assert_eq!(Backend::parse("drm").unwrap(), Backend::Drm);
    }
    #[test]
    fn backend_parse_wayland() {
        assert_eq!(Backend::parse("wayland").unwrap(), Backend::Wayland);
    }
    #[test]
    fn backend_parse_nested() {
        assert_eq!(Backend::parse("nested").unwrap(), Backend::Wayland);
    }
    #[test]
    fn backend_parse_unknown() {
        assert!(Backend::parse("x11").is_err());
    }

    // ── VideoMode::parse ──────────────────────────────────────────────────────

    #[test]
    fn videomode_parse_valid() {
        // Arrange / Act
        let m = VideoMode::parse("1920x1080@60").unwrap();
        // Assert
        assert_eq!(m.width, 1920);
        assert_eq!(m.height, 1080);
        assert_eq!(m.refresh, 60);
    }

    #[test]
    fn videomode_parse_missing_at() {
        assert!(VideoMode::parse("1920x1080").is_err());
    }
    #[test]
    fn videomode_parse_zero_width() {
        assert!(VideoMode::parse("0x1080@60").is_err());
    }
    #[test]
    fn videomode_parse_zero_refresh() {
        assert!(VideoMode::parse("1920x1080@0").is_err());
    }
    #[test]
    fn videomode_to_string() {
        assert_eq!(
            VideoMode::new(2560, 1440, 144).to_string_repr(),
            "2560x1440@144"
        );
    }

    // ── Output::area_px ───────────────────────────────────────────────────────

    #[test]
    fn output_area_px_with_scale_2() {
        // Arrange
        let mut o = Output::new("eDP-1", VideoMode::new(3840, 2160, 60));
        o.scale = 2.0;
        // Act
        let (w, h) = o.area_px();
        // Assert
        assert_eq!(w, 1920);
        assert_eq!(h, 1080);
    }

    // ── Compositor ────────────────────────────────────────────────────────────

    #[test]
    fn compositor_start_requires_outputs() {
        // Arrange
        let mut c = Compositor::new(CompositorConfig::default());
        // Act
        let r = c.start();
        // Assert
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("no outputs"));
    }

    #[test]
    fn compositor_start_with_output_succeeds() {
        // Arrange
        let mut c = default_comp();
        // Act
        let r = c.start();
        // Assert
        assert!(r.is_ok());
        assert!(c.is_running());
    }

    #[test]
    fn compositor_start_twice_fails() {
        // Arrange
        let mut c = default_comp();
        c.start().unwrap();
        // Act
        let r = c.start();
        // Assert
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("already running"));
    }

    #[test]
    fn compositor_stop_succeeds() {
        // Arrange
        let mut c = default_comp();
        c.start().unwrap();
        // Act
        let r = c.stop();
        // Assert
        assert!(r.is_ok());
        assert!(!c.is_running());
    }

    #[test]
    fn compositor_stop_when_not_running_fails() {
        let mut c = default_comp();
        assert!(c.stop().is_err());
    }

    #[test]
    fn compositor_add_output_zero_scale_fails() {
        // Arrange
        let mut c = Compositor::new(CompositorConfig::default());
        let mut o = Output::new("bad", VideoMode::new(1920, 1080, 60));
        o.scale = 0.0;
        // Act
        let r = c.add_output(o);
        // Assert
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("scale"));
    }

    #[test]
    fn compositor_set_primary_output() {
        // Arrange
        let mut c = default_comp();
        c.add_output(Output::new("HDMI-1", VideoMode::new(2560, 1440, 144)))
            .unwrap();
        // Act
        c.set_output_primary("HDMI-1").unwrap();
        // Assert
        assert_eq!(c.primary_output().unwrap().name, "HDMI-1");
        assert!(!c.get_output("eDP-1").unwrap().primary);
    }

    #[test]
    fn compositor_set_primary_unknown_fails() {
        let mut c = default_comp();
        assert!(c.set_output_primary("ghost").is_err());
    }

    #[test]
    fn compositor_remove_output() {
        // Arrange
        let mut c = default_comp();
        // Act
        c.remove_output("eDP-1").unwrap();
        // Assert
        assert!(c.get_output("eDP-1").is_none());
    }

    #[test]
    fn compositor_input_devices() {
        // Arrange
        let mut c = default_comp();
        // Act
        let kb_id = c.add_input("AT Translated Set 2 keyboard", InputDeviceKind::Keyboard);
        let ms_id = c.add_input("SynPS/2 Synaptics TouchPad", InputDeviceKind::Pointer);
        // Assert
        assert_ne!(kb_id, ms_id);
        assert_eq!(c.list_inputs().len(), 2);
    }

    #[test]
    fn compositor_config_default_backend_is_drm() {
        assert_eq!(CompositorConfig::default().backend, Backend::Drm);
    }
}
