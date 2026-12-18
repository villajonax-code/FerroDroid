//! Device profiles: what the emulated phone looks like to the app, and the
//! performance model used to turn executed instructions into estimated time
//! on that phone's CPU cores.
//!
//! What comes from the phone's public spec sheet: SoC, core types, core counts,
//! clock speeds, RAM, screen, refresh rate, Android version at launch.
//!
//! What is a FerroDroid *model* (an estimate, not a measurement):
//! - cycles per instruction of each core type, derived from one hand-tuned
//!   table for the Cortex-A76 scaled by a relative-IPC factor per core;
//! - thermal throttling, from rough per-tier defaults.
//!
//! Both can be corrected per phone with `ferrodroid calibrate` (a factor
//! measured by running the same benchmark on the real device).

use crate::cpu::class;
use serde_json::{json, Value};

#[derive(Clone, Debug)]
pub struct CoreModel {
    pub name: &'static str,
    pub count: u32,
    pub freq_mhz: f64,
    /// Average cycles per instruction for each cost class.
    pub cpi: [f64; class::COUNT],
    /// Relative IPC used to build `cpi` (Cortex-A76 = 1.0).
    pub ipc: f64,
}

/// Sustained-load throttling: after `onset_s` seconds of work on the fast
/// cores, their clock falls toward `sustained` x peak with time constant `tau_s`.
#[derive(Clone, Copy, Debug)]
pub struct Thermal {
    pub onset_s: f64,
    pub tau_s: f64,
    pub sustained: f64,
}

#[derive(Clone, Debug)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub maker: String,
    pub year: u32,
    /// Tier at launch: "low", "mid", "high" or "flagship".
    pub category: String,
    /// Spanish name of the tier ("baja", "media", "alta", "tope").
    pub category_es: String,
    /// false for iPhones: an Android emulator can't run iOS apps; these
    /// profiles only estimate how the same native code would run on that CPU.
    pub android: bool,
    pub android_version: String,
    pub sdk: u32,
    pub ram_mb: u64,
    pub screen_w: u32,
    pub screen_h: u32,
    pub dpi: u32,
    pub refresh_hz: u32,
    pub soc: String,
    pub gpu: String,
    pub abi: String,
    /// CPU clusters, fastest first.
    pub clusters: Vec<CoreModel>,
    pub thermal: Thermal,
    /// Multiplier applied to every estimate (1.0 = uncalibrated model).
    pub calibration: f64,
    pub source: String,
    pub notes: String,
}

// Cost classes: alu mul div load store branch fp fdiv_sqrt simd atomic system
const A76_CPI: [f64; class::COUNT] = [0.33, 1.0, 9.0, 0.5, 0.5, 0.5, 0.5, 8.0, 0.5, 10.0, 20.0];
const A55_CPI: [f64; class::COUNT] = [0.6, 1.5, 12.0, 1.0, 1.0, 0.8, 1.0, 12.0, 1.0, 14.0, 25.0];
const A53_CPI: [f64; class::COUNT] = [0.7, 1.7, 14.0, 1.1, 1.1, 0.9, 1.2, 14.0, 1.2, 16.0, 25.0];

fn scaled(base: &[f64; class::COUNT], ipc: f64) -> [f64; class::COUNT] {
    let mut c = *base;
    for (k, v) in c.iter_mut().enumerate() {
        // latency-bound classes (divide, atomics, system) improve less with IPC
        let f = if k == class::DIV || k == class::FDIV || k == class::ATOMIC || k == class::SYS { ipc.sqrt() } else { ipc };
        *v /= f;
    }
    c
}

/// Core types: (name, relative IPC vs Cortex-A76, in-order?).
/// Relative IPC figures are FerroDroid estimates assembled from public
/// per-clock benchmark comparisons (SPECint/Geekbench per GHz); treat them as
/// +-15%.
fn core(name: &'static str, count: u32, ghz: f64) -> CoreModel {
    let (ipc, inorder53, inorder55) = match name {
        "Cortex-A53" => (1.0, true, false),
        "Cortex-A55" => (1.0, false, true),
        "Cortex-A510" => (1.2, false, true),
        "Cortex-A520" => (1.3, false, true),
        "Cortex-A57" => (0.62, false, false),
        "Cortex-A72" => (0.70, false, false),
        "Cortex-A73" => (0.72, false, false),
        "Cortex-A75" => (0.85, false, false),
        "Cortex-A76" => (1.0, false, false),
        "Cortex-A77" => (1.18, false, false),
        "Cortex-A78" => (1.27, false, false),
        "Cortex-A710" => (1.33, false, false),
        "Cortex-A715" => (1.45, false, false),
        "Cortex-A720" => (1.55, false, false),
        "Cortex-X1" => (1.50, false, false),
        "Cortex-X2" => (1.65, false, false),
        "Cortex-X3" => (1.85, false, false),
        "Cortex-X4" => (2.00, false, false),
        "Exynos M1" => (0.80, false, false),
        "Exynos M2" => (0.85, false, false),
        "Exynos M3" => (1.05, false, false),
        "Exynos M4" => (1.10, false, false),
        "Exynos M5" => (1.20, false, false),
        "Kryo (SD820)" => (0.80, false, false),
        "Apple Twister" => (1.00, false, false),
        "Apple Hurricane" => (1.12, false, false),
        "Apple Zephyr" => (0.55, false, false),
        "Apple Monsoon" => (1.35, false, false),
        "Apple Mistral" => (0.65, false, false),
        "Apple Vortex" => (1.55, false, false),
        "Apple Tempest" => (0.75, false, false),
        "Apple Lightning" => (1.70, false, false),
        "Apple Thunder" => (0.80, false, false),
        "Apple Firestorm" => (1.90, false, false),
        "Apple Icestorm" => (0.85, false, false),
        "Apple Avalanche" => (2.00, false, false),
        "Apple Blizzard" => (0.95, false, false),
        "Apple Everest" => (2.05, false, false),
        "Apple Sawtooth" => (1.00, false, false),
        "Apple A17 P-core" => (2.15, false, false),
        "Apple A17 E-core" => (1.05, false, false),
        "Apple A18 P-core" => (2.35, false, false),
        "Apple A18 E-core" => (1.12, false, false),
        _ => (1.0, false, false),
    };
    let cpi = if inorder53 {
        A53_CPI
    } else if inorder55 {
        scaled(&A55_CPI, ipc)
    } else {
        scaled(&A76_CPI, ipc)
    };
    CoreModel { name, count, freq_mhz: ghz * 1000.0, cpi, ipc }
}

fn tier_es(t: &str) -> &'static str {
    match t {
        "low" => "baja",
        "mid" => "media",
        "high" => "alta",
        _ => "tope",
    }
}

fn thermal_for(tier: &str, android: bool) -> Thermal {
    let sustained = match (tier, android) {
        (_, false) => 0.75,
        ("low", _) => 0.92,
        ("mid", _) => 0.85,
        ("high", _) => 0.78,
        _ => 0.70,
    };
    Thermal { onset_s: 60.0, tau_s: 180.0, sustained }
}

#[allow(clippy::too_many_arguments)]
fn dev(
    id: &str,
    maker: &str,
    name: &str,
    year: u32,
    tier: &str,
    soc: &str,
    clusters: Vec<CoreModel>,
    ram_gb: f64,
    (w, h, dpi, hz): (u32, u32, u32, u32),
    (android_version, sdk): (&str, u32),
    gpu: &str,
) -> Profile {
    let android = maker != "Apple";
    Profile {
        id: id.into(),
        name: format!("{maker} {name}"),
        maker: maker.into(),
        year,
        category: tier.into(),
        category_es: tier_es(tier).into(),
        android,
        android_version: android_version.into(),
        sdk,
        ram_mb: (ram_gb * 1024.0) as u64,
        screen_w: w,
        screen_h: h,
        dpi,
        refresh_hz: hz,
        soc: soc.into(),
        gpu: format!("{gpu} (not emulated: apps draw in software)"),
        abi: "arm64-v8a".into(),
        clusters,
        thermal: thermal_for(tier, android),
        calibration: 1.0,
        source: format!(
            "Hardware: public spec sheet of the {maker} {name} (maker / GSMArena). Core IPC and throttling: FerroDroid estimates, uncalibrated."
        ),
        notes: if android {
            String::new()
        } else {
            "iOS device: FerroDroid can't run iPhone apps. This profile only estimates how the same native ARM64 code would run on this CPU, with this screen size.".into()
        },
    }
}

pub fn builtin() -> Vec<Profile> {
    let a53 = |n, g| core("Cortex-A53", n, g);
    let a55 = |n, g| core("Cortex-A55", n, g);
    let mut v = vec![
        // ------------------------------------------------------------ low
        dev("galaxy-j7-2015", "Samsung", "Galaxy J7 (2015, SM-J700F)", 2015, "low", "Exynos 7580 Octa (28 nm)",
            vec![a53(8, 1.5)], 1.5, (720, 1280, 267, 60), ("5.1", 22), "Mali-T720 MP2"),
        dev("galaxy-j7-prime", "Samsung", "Galaxy J7 Prime", 2016, "low", "Exynos 7870 Octa (14 nm)",
            vec![a53(8, 1.6)], 3.0, (1080, 1920, 401, 60), ("6.0.1", 23), "Mali-T830 MP1"),
        dev("galaxy-j7-pro", "Samsung", "Galaxy J7 Pro", 2017, "low", "Exynos 7870 Octa (14 nm)",
            vec![a53(8, 1.6)], 3.0, (1080, 1920, 401, 60), ("7.0", 24), "Mali-T830 MP1"),
        dev("moto-g5-plus", "Motorola", "Moto G5 Plus", 2017, "low", "Snapdragon 625 (14 nm)",
            vec![a53(8, 2.0)], 3.0, (1080, 1920, 424, 60), ("7.0", 24), "Adreno 506"),
        dev("redmi-note-4", "Xiaomi", "Redmi Note 4 (Snapdragon)", 2017, "low", "Snapdragon 625 (14 nm)",
            vec![a53(8, 2.0)], 3.0, (1080, 1920, 401, 60), ("6.0", 23), "Adreno 506"),
        dev("huawei-p20-lite", "Huawei", "P20 Lite", 2018, "low", "Kirin 659 (16 nm)",
            vec![a53(4, 2.36), a53(4, 1.7)], 4.0, (1080, 2280, 432, 60), ("8.0", 26), "Mali-T830 MP2"),
        dev("galaxy-a10", "Samsung", "Galaxy A10", 2019, "low", "Exynos 7884 (14 nm)",
            vec![core("Cortex-A73", 2, 1.6), a53(6, 1.35)], 2.0, (720, 1520, 271, 60), ("9", 28), "Mali-G71 MP2"),
        dev("redmi-9a", "Xiaomi", "Redmi 9A", 2020, "low", "MediaTek Helio G25 (12 nm)",
            vec![a53(8, 2.0)], 2.0, (720, 1600, 268, 60), ("10", 29), "PowerVR GE8320"),
        dev("galaxy-a12", "Samsung", "Galaxy A12", 2020, "low", "MediaTek Helio P35 (12 nm)",
            vec![a53(4, 2.35), a53(4, 1.8)], 3.0, (720, 1600, 264, 60), ("10", 29), "PowerVR GE8320"),
        dev("moto-g9-play", "Motorola", "Moto G9 Play", 2020, "low", "Snapdragon 662 (11 nm)",
            vec![core("Cortex-A73", 4, 2.0), a53(4, 1.8)], 4.0, (720, 1600, 269, 60), ("10", 29), "Adreno 610"),
        dev("galaxy-a13", "Samsung", "Galaxy A13 (SM-A135)", 2022, "low", "Exynos 850 (8 nm)",
            vec![a55(8, 2.0)], 4.0, (1080, 2408, 400, 60), ("12", 31), "Mali-G52"),
        dev("galaxy-a05s", "Samsung", "Galaxy A05s", 2023, "low", "Snapdragon 680 4G (6 nm)",
            vec![core("Cortex-A73", 4, 2.4), a53(4, 1.9)], 4.0, (1080, 2400, 396, 90), ("13", 33), "Adreno 610"),
        dev("moto-e13", "Motorola", "Moto E13", 2023, "low", "Unisoc T606 (12 nm)",
            vec![core("Cortex-A75", 2, 1.6), a55(6, 1.6)], 2.0, (720, 1600, 270, 60), ("13 (Go edition)", 33), "Mali-G57 MP1"),
        dev("redmi-a3", "Xiaomi", "Redmi A3", 2024, "low", "MediaTek Helio G36 (12 nm)",
            vec![a53(4, 2.2), a53(4, 1.6)], 3.0, (720, 1650, 268, 90), ("14 (Go edition)", 34), "PowerVR GE8320"),
        dev("galaxy-a15", "Samsung", "Galaxy A15 (4G)", 2023, "low", "MediaTek Helio G99 (6 nm)",
            vec![core("Cortex-A76", 2, 2.2), a55(6, 2.0)], 4.0, (1080, 2340, 396, 90), ("14", 34), "Mali-G57 MC2"),
        // ------------------------------------------------------------ mid
        dev("redmi-note-7", "Xiaomi", "Redmi Note 7", 2019, "mid", "Snapdragon 660 (14 nm)",
            vec![core("Cortex-A73", 4, 2.2), a53(4, 1.8)], 4.0, (1080, 2340, 409, 60), ("9", 28), "Adreno 512"),
        dev("galaxy-a50", "Samsung", "Galaxy A50", 2019, "mid", "Exynos 9610 (10 nm)",
            vec![core("Cortex-A73", 4, 2.3), a53(4, 1.7)], 4.0, (1080, 2340, 403, 60), ("9", 28), "Mali-G72 MP3"),
        dev("redmi-note-8", "Xiaomi", "Redmi Note 8", 2019, "mid", "Snapdragon 665 (11 nm)",
            vec![core("Cortex-A73", 4, 2.0), a53(4, 1.8)], 4.0, (1080, 2340, 409, 60), ("9", 28), "Adreno 610"),
        dev("galaxy-a32", "Samsung", "Galaxy A32 (4G)", 2021, "mid", "MediaTek Helio G80 (12 nm)",
            vec![core("Cortex-A75", 2, 2.0), a55(6, 1.8)], 4.0, (1080, 2400, 411, 90), ("11", 30), "Mali-G52 MC2"),
        dev("redmi-note-10", "Xiaomi", "Redmi Note 10", 2021, "mid", "Snapdragon 678 (11 nm)",
            vec![core("Cortex-A76", 2, 2.2), a55(6, 1.7)], 4.0, (1080, 2400, 409, 60), ("11", 30), "Adreno 612"),
        dev("galaxy-a52", "Samsung", "Galaxy A52", 2021, "mid", "Snapdragon 720G (8 nm)",
            vec![core("Cortex-A76", 2, 2.3), a55(6, 1.8)], 6.0, (1080, 2400, 405, 90), ("11", 30), "Adreno 618"),
        dev("moto-g60s", "Motorola", "Moto G60s", 2021, "mid", "MediaTek Helio G95 (12 nm)",
            vec![core("Cortex-A76", 2, 2.05), a55(6, 2.0)], 4.0, (1080, 2460, 395, 120), ("11", 30), "Mali-G76 MC4"),
        dev("redmi-note-12", "Xiaomi", "Redmi Note 12 (4G)", 2023, "mid", "Snapdragon 685 (6 nm)",
            vec![core("Cortex-A73", 4, 2.8), a53(4, 1.9)], 4.0, (1080, 2400, 395, 120), ("13", 33), "Adreno 610"),
        dev("galaxy-a25", "Samsung", "Galaxy A25 5G", 2023, "mid", "Exynos 1280 (5 nm)",
            vec![core("Cortex-A78", 2, 2.4), a55(6, 2.0)], 6.0, (1080, 2340, 396, 120), ("14", 34), "Mali-G68"),
        dev("moto-g54", "Motorola", "Moto G54 5G", 2023, "mid", "MediaTek Dimensity 7020 (6 nm)",
            vec![core("Cortex-A78", 2, 2.2), a55(6, 2.0)], 8.0, (1080, 2400, 405, 120), ("13", 33), "IMG BXM-8-256"),
        dev("moto-g84", "Motorola", "Moto G84 5G", 2023, "mid", "Snapdragon 695 5G (6 nm)",
            vec![core("Cortex-A78", 2, 2.2), a55(6, 1.8)], 12.0, (1080, 2400, 402, 120), ("13", 33), "Adreno 619"),
        dev("galaxy-a54", "Samsung", "Galaxy A54 5G", 2023, "mid", "Exynos 1380 (5 nm)",
            vec![core("Cortex-A78", 4, 2.4), a55(4, 2.0)], 8.0, (1080, 2340, 403, 120), ("13", 33), "Mali-G68 MP5"),
        dev("galaxy-a55", "Samsung", "Galaxy A55 5G", 2024, "mid", "Exynos 1480 (4 nm)",
            vec![core("Cortex-A78", 4, 2.75), a55(4, 2.0)], 8.0, (1080, 2340, 390, 120), ("14", 34), "Xclipse 530"),
        dev("redmi-note-13-pro-5g", "Xiaomi", "Redmi Note 13 Pro 5G", 2024, "mid", "Snapdragon 7s Gen 2 (4 nm)",
            vec![core("Cortex-A78", 4, 2.4), a55(4, 1.95)], 8.0, (1220, 2712, 446, 120), ("13", 33), "Adreno 710"),
        // ------------------------------------------------------------ high
        dev("poco-f1", "Xiaomi", "Poco F1", 2018, "high", "Snapdragon 845 (10 nm)",
            vec![core("Cortex-A75", 4, 2.8), a55(4, 1.77)], 6.0, (1080, 2246, 403, 60), ("8.1", 27), "Adreno 630"),
        dev("pixel-6", "Google", "Pixel 6", 2021, "high", "Google Tensor (5 nm)",
            vec![core("Cortex-X1", 2, 2.8), core("Cortex-A76", 2, 2.25), a55(4, 1.8)], 8.0, (1080, 2400, 411, 90), ("12", 31), "Mali-G78 MP20"),
        dev("poco-x3-pro", "Xiaomi", "Poco X3 Pro", 2021, "high", "Snapdragon 860 (7 nm)",
            vec![core("Cortex-A76", 1, 2.96), core("Cortex-A76", 3, 2.42), a55(4, 1.78)], 6.0, (1080, 2400, 395, 120), ("11", 30), "Adreno 640"),
        dev("pixel-8", "Google", "Pixel 8", 2023, "high", "Google Tensor G3 (4 nm)",
            vec![core("Cortex-X3", 1, 2.91), core("Cortex-A715", 4, 2.37), core("Cortex-A510", 4, 1.7)], 8.0, (1080, 2400, 428, 120), ("14", 34), "Mali-G715 MC7"),
        dev("poco-x6-pro", "Xiaomi", "Poco X6 Pro", 2024, "high", "MediaTek Dimensity 8300 Ultra (4 nm)",
            vec![core("Cortex-A715", 1, 3.35), core("Cortex-A715", 3, 3.2), core("Cortex-A510", 4, 2.2)], 8.0, (1220, 2712, 446, 120), ("14", 34), "Mali-G615 MC6"),
        // ------------------------------------------------------------ flagship
        dev("galaxy-s7", "Samsung", "Galaxy S7 (Exynos)", 2016, "flagship", "Exynos 8890 Octa (14 nm)",
            vec![core("Exynos M1", 4, 2.3), a53(4, 1.6)], 4.0, (1440, 2560, 577, 60), ("6.0", 23), "Mali-T880 MP12"),
        dev("galaxy-s8", "Samsung", "Galaxy S8 (Exynos)", 2017, "flagship", "Exynos 8895 (10 nm)",
            vec![core("Exynos M2", 4, 2.3), a53(4, 1.7)], 4.0, (1440, 2960, 570, 60), ("7.0", 24), "Mali-G71 MP20"),
        dev("galaxy-s9", "Samsung", "Galaxy S9 (Exynos)", 2018, "flagship", "Exynos 9810 (10 nm)",
            vec![core("Exynos M3", 4, 2.7), a55(4, 1.8)], 4.0, (1440, 2960, 570, 60), ("8.0", 26), "Mali-G72 MP18"),
        dev("galaxy-s10", "Samsung", "Galaxy S10 (Exynos)", 2019, "flagship", "Exynos 9820 (8 nm)",
            vec![core("Exynos M4", 2, 2.73), core("Cortex-A75", 2, 2.31), a55(4, 1.95)], 8.0, (1440, 3040, 550, 60), ("9", 28), "Mali-G76 MP12"),
        dev("galaxy-s20", "Samsung", "Galaxy S20 (Exynos)", 2020, "flagship", "Exynos 990 (7 nm)",
            vec![core("Exynos M5", 2, 2.73), core("Cortex-A76", 2, 2.5), a55(4, 2.0)], 8.0, (1440, 3200, 563, 120), ("10", 29), "Mali-G77 MP11"),
        dev("galaxy-s21", "Samsung", "Galaxy S21 (Exynos)", 2021, "flagship", "Exynos 2100 (5 nm)",
            vec![core("Cortex-X1", 1, 2.9), core("Cortex-A78", 3, 2.8), a55(4, 2.2)], 8.0, (1080, 2400, 421, 120), ("11", 30), "Mali-G78 MP14"),
        dev("galaxy-s22", "Samsung", "Galaxy S22 (Exynos)", 2022, "flagship", "Exynos 2200 (4 nm)",
            vec![core("Cortex-X2", 1, 2.8), core("Cortex-A710", 3, 2.52), core("Cortex-A510", 4, 1.82)], 8.0, (1080, 2340, 425, 120), ("12", 31), "Xclipse 920"),
        dev("galaxy-s23", "Samsung", "Galaxy S23", 2023, "flagship", "Snapdragon 8 Gen 2 for Galaxy (4 nm)",
            vec![core("Cortex-X3", 1, 3.36), core("Cortex-A715", 4, 2.8), core("Cortex-A510", 3, 2.0)], 8.0, (1080, 2340, 425, 120), ("13", 33), "Adreno 740"),
        dev("galaxy-s24", "Samsung", "Galaxy S24 (Exynos)", 2024, "flagship", "Exynos 2400 (4 nm)",
            vec![core("Cortex-X4", 1, 3.2), core("Cortex-A720", 5, 2.7), core("Cortex-A520", 4, 1.95)], 8.0, (1080, 2340, 416, 120), ("14", 34), "Xclipse 940"),
        // ------------------------------------------------------------ iPhone (performance estimate only)
        dev("iphone-6s", "Apple", "iPhone 6s", 2015, "flagship", "Apple A9 (14/16 nm)",
            vec![core("Apple Twister", 2, 1.85)], 2.0, (750, 1334, 326, 60), ("iOS 9", 0), "PowerVR GT7600"),
        dev("iphone-7", "Apple", "iPhone 7", 2016, "flagship", "Apple A10 Fusion (16 nm)",
            vec![core("Apple Hurricane", 2, 2.34), core("Apple Zephyr", 2, 1.05)], 2.0, (750, 1334, 326, 60), ("iOS 10", 0), "PowerVR GT7600 Plus class"),
        dev("iphone-8", "Apple", "iPhone 8", 2017, "flagship", "Apple A11 Bionic (10 nm)",
            vec![core("Apple Monsoon", 2, 2.39), core("Apple Mistral", 4, 1.42)], 2.0, (750, 1334, 326, 60), ("iOS 11", 0), "Apple GPU (3-core)"),
        dev("iphone-x", "Apple", "iPhone X", 2017, "flagship", "Apple A11 Bionic (10 nm)",
            vec![core("Apple Monsoon", 2, 2.39), core("Apple Mistral", 4, 1.42)], 3.0, (1125, 2436, 458, 60), ("iOS 11", 0), "Apple GPU (3-core)"),
        dev("iphone-xr", "Apple", "iPhone XR", 2018, "flagship", "Apple A12 Bionic (7 nm)",
            vec![core("Apple Vortex", 2, 2.49), core("Apple Tempest", 4, 1.59)], 3.0, (828, 1792, 326, 60), ("iOS 12", 0), "Apple GPU (4-core)"),
        dev("iphone-11", "Apple", "iPhone 11", 2019, "flagship", "Apple A13 Bionic (7 nm)",
            vec![core("Apple Lightning", 2, 2.65), core("Apple Thunder", 4, 1.8)], 4.0, (828, 1792, 326, 60), ("iOS 13", 0), "Apple GPU (4-core)"),
        dev("iphone-se-2020", "Apple", "iPhone SE (2020)", 2020, "high", "Apple A13 Bionic (7 nm)",
            vec![core("Apple Lightning", 2, 2.65), core("Apple Thunder", 4, 1.8)], 3.0, (750, 1334, 326, 60), ("iOS 13", 0), "Apple GPU (4-core)"),
        dev("iphone-12", "Apple", "iPhone 12", 2020, "flagship", "Apple A14 Bionic (5 nm)",
            vec![core("Apple Firestorm", 2, 3.0), core("Apple Icestorm", 4, 1.82)], 4.0, (1170, 2532, 460, 60), ("iOS 14", 0), "Apple GPU (4-core)"),
        dev("iphone-13", "Apple", "iPhone 13", 2021, "flagship", "Apple A15 Bionic (5 nm)",
            vec![core("Apple Avalanche", 2, 3.23), core("Apple Blizzard", 4, 2.02)], 4.0, (1170, 2532, 460, 60), ("iOS 15", 0), "Apple GPU (4-core)"),
        dev("iphone-14", "Apple", "iPhone 14", 2022, "flagship", "Apple A15 Bionic, 5-core GPU (5 nm)",
            vec![core("Apple Avalanche", 2, 3.23), core("Apple Blizzard", 4, 2.02)], 6.0, (1170, 2532, 460, 60), ("iOS 16", 0), "Apple GPU (5-core)"),
        dev("iphone-15", "Apple", "iPhone 15", 2023, "flagship", "Apple A16 Bionic (4 nm)",
            vec![core("Apple Everest", 2, 3.46), core("Apple Sawtooth", 4, 2.02)], 6.0, (1179, 2556, 461, 60), ("iOS 17", 0), "Apple GPU (5-core)"),
        dev("iphone-15-pro", "Apple", "iPhone 15 Pro", 2023, "flagship", "Apple A17 Pro (3 nm)",
            vec![core("Apple A17 P-core", 2, 3.78), core("Apple A17 E-core", 4, 2.11)], 8.0, (1179, 2556, 460, 120), ("iOS 17", 0), "Apple GPU (6-core)"),
        dev("iphone-16", "Apple", "iPhone 16", 2024, "flagship", "Apple A18 (3 nm)",
            vec![core("Apple A18 P-core", 2, 4.04), core("Apple A18 E-core", 4, 2.2)], 8.0, (1179, 2556, 460, 60), ("iOS 18", 0), "Apple GPU (5-core)"),
        dev("iphone-16-pro", "Apple", "iPhone 16 Pro", 2024, "flagship", "Apple A18 Pro (3 nm)",
            vec![core("Apple A18 P-core", 2, 4.05), core("Apple A18 E-core", 4, 2.2)], 8.0, (1206, 2622, 460, 120), ("iOS 18", 0), "Apple GPU (6-core)"),
    ];
    // two generic class profiles, kept for comparisons
    let mut g = dev("generic-low-end", "Generic", "low-end phone (8x Cortex-A53)", 2018, "low", "8x Cortex-A53 class",
        vec![a53(4, 1.8), a53(4, 1.4)], 2.0, (720, 1520, 270, 60), ("10", 29), "unknown");
    g.source = "Generic class profile, not a real phone.".into();
    v.push(g);
    let mut g = dev("generic-mid-2022", "Generic", "mid-range phone (2x A78 + 6x A55)", 2022, "mid", "Dimensity 900 class",
        vec![core("Cortex-A78", 2, 2.4), a55(6, 2.0)], 6.0, (1080, 2400, 400, 90), ("12", 31), "unknown");
    g.source = "Generic class profile, not a real phone.".into();
    v.push(g);
    v
}

impl Profile {
    pub fn cores(&self) -> u32 {
        self.clusters.iter().map(|c| c.count).sum()
    }

    /// Fraction of peak clock on a cluster after `busy_s` seconds of load.
    pub fn thermal_factor(&self, cluster: usize, busy_s: f64) -> f64 {
        let t = &self.thermal;
        if busy_s <= t.onset_s {
            return 1.0;
        }
        let f = t.sustained + (1.0 - t.sustained) * (-(busy_s - t.onset_s) / t.tau_s).exp();
        // the slowest cluster throttles less
        if cluster + 1 == self.clusters.len() && self.clusters.len() > 1 {
            f.sqrt()
        } else {
            f
        }
    }

    /// Nanoseconds for the given per-class instruction counts on a cluster.
    pub fn ns_for(&self, counts: &[u64; class::COUNT], cluster: usize, freq_factor: f64) -> f64 {
        let core = &self.clusters[cluster.min(self.clusters.len() - 1)];
        let mut cycles = 0.0;
        for c in 0..class::COUNT {
            cycles += counts[c] as f64 * core.cpi[c];
        }
        cycles / (core.freq_mhz * freq_factor) * 1000.0 * self.calibration
    }

    pub fn cpu_summary(&self) -> String {
        self.clusters
            .iter()
            .map(|c| format!("{}x {} @{:.2}", c.count, c.name.trim_start_matches("Apple ").trim_start_matches("Cortex-"), c.freq_mhz / 1000.0))
            .collect::<Vec<_>>()
            .join(" + ")
    }

    pub fn to_json(&self) -> Value {
        let core = |c: &CoreModel| {
            json!({"core": c.name, "count": c.count, "freq_mhz": c.freq_mhz, "relative_ipc_vs_a76": c.ipc,
                   "cpi": class::NAMES.iter().zip(c.cpi.iter()).map(|(n, v)| (n.to_string(), json!((v * 1000.0).round() / 1000.0))).collect::<serde_json::Map<_,_>>()})
        };
        json!({
            "id": self.id, "name": self.name, "maker": self.maker, "year": self.year,
            "category": self.category, "category_es": format!("gama {}", self.category_es),
            "runs_android_apps": self.android,
            "os_at_launch": if self.android { format!("Android {}", self.android_version) } else { self.android_version.clone() },
            "sdk": self.sdk, "ram_mb": self.ram_mb,
            "screen": {"width": self.screen_w, "height": self.screen_h, "dpi": self.dpi, "refresh_hz": self.refresh_hz},
            "soc": self.soc, "gpu": self.gpu, "abi": self.abi,
            "cpu": self.cpu_summary(),
            "clusters": self.clusters.iter().map(core).collect::<Vec<_>>(),
            "thermal_model": {"onset_s": self.thermal.onset_s, "tau_s": self.thermal.tau_s, "sustained_fraction": self.thermal.sustained,
                              "note": "rough per-tier estimate, not measured on this phone"},
            "calibration": self.calibration, "source": self.source, "notes": self.notes,
        })
    }
}

pub fn find(id: &str) -> Option<Profile> {
    let mut p = builtin().into_iter().find(|p| p.id == id)?;
    if let Some(c) = load_calibration(&p.id) {
        p.calibration = c;
        p.source = format!("{}; calibrated factor {:.3}", p.source, c);
    }
    Some(p)
}

pub fn calibration_path(id: &str) -> std::path::PathBuf {
    let base = std::env::var("FERRODROID_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("ferrodroid"));
    base.join(format!("calibration-{id}.txt"))
}

fn load_calibration(id: &str) -> Option<f64> {
    std::fs::read_to_string(calibration_path(id)).ok()?.trim().parse().ok()
}

#[allow(dead_code)]
pub fn save_calibration(id: &str, factor: f64) -> std::io::Result<std::path::PathBuf> {
    let p = calibration_path(id);
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&p, format!("{factor}\n"))?;
    Ok(p)
}
