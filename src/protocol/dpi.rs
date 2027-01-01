//! Кодирование ступеней DPI. Формат ступени в EEPROM общий для мышей на JM03:
//! `[code_x][code_y][flags][0x55 − Σ]`, а вот как `code`/`flags` превращаются
//! в DPI, зависит от сенсора — см. [`Sensor`].

use super::packet::checksum;

/// Сенсор мыши: диапазон DPI и кодек ступени.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sensor {
    /// PixArt PMW3370 (Edge Air Ultra): 50…19 000.
    Pmw3370,
    /// PixArt PAW3950 (Rukh): 50…30 000 шаг 50.
    Paw3950,
    /// PixArt PAW3335 (ZET GAMING Prime Z V3): 100…16 000 шаг 100.
    Paw3335,
}

impl Sensor {
    pub fn name(self) -> &'static str {
        match self {
            Sensor::Pmw3370 => "PMW3370",
            Sensor::Paw3950 => "PAW3950",
            Sensor::Paw3335 => "PAW3335",
        }
    }

    pub fn min(self) -> u16 {
        match self {
            Sensor::Pmw3370 => pmw3370::MIN,
            Sensor::Paw3950 => paw3950::MIN,
            Sensor::Paw3335 => paw3335::MIN,
        }
    }

    pub fn max(self) -> u16 {
        match self {
            Sensor::Pmw3370 => pmw3370::MAX,
            Sensor::Paw3950 => paw3950::MAX,
            Sensor::Paw3335 => paw3335::MAX,
        }
    }

    /// Приводит значение к сетке DPI, которую умеет сенсор.
    pub fn snap(self, dpi: u16) -> u16 {
        match self {
            Sensor::Pmw3370 => pmw3370::snap(dpi),
            Sensor::Paw3950 => paw3950::snap(dpi),
            Sensor::Paw3335 => paw3335::snap(dpi),
        }
    }

    /// Кодирует ступень DPI (одинаковый X/Y) в 4 байта EEPROM.
    pub fn encode_level(self, dpi: u16) -> [u8; 4] {
        match self {
            Sensor::Pmw3370 => pmw3370::encode_level(dpi),
            Sensor::Paw3950 => paw3950::encode_level(dpi),
            Sensor::Paw3335 => paw3335::encode_level(dpi),
        }
    }

    /// Декодирует ступень DPI (берётся ось X). `None` — битая контрольная сумма
    /// или значение вне диапазона сенсора.
    pub fn decode_level(self, raw: &[u8]) -> Option<u16> {
        if raw.len() < 4 || raw[3] != checksum(&raw[..3]) {
            return None;
        }
        match self {
            Sensor::Pmw3370 => pmw3370::decode_level(raw),
            Sensor::Paw3950 => paw3950::decode_level(raw),
            Sensor::Paw3335 => paw3335::decode_level(raw),
        }
    }
}

/// PMW3370 — RE `FUN_0040b9c0` (DPI → код) и `FUN_0040bd90` (код → DPI)
/// из `OemDrv.exe`.
///
/// `flags = mul_x | mul_y << 4`, `dpi = base(mul) · (code + 1)`, где
/// `base = 50` (mul 0), `100` (mul 1/2), `200` (mul 3).
pub mod pmw3370 {
    use super::checksum;

    /// Минимальный DPI (`DPIRANGE=50,…`).
    pub const MIN: u16 = 50;
    /// Максимальный DPI для этой мыши (`DPIRANGE=…,19000,100`).
    pub const MAX: u16 = 19_000;
    /// До этого значения шаг 50, дальше — 100.
    pub const FINE_LIMIT: u16 = 10_000;

    /// DPI → (код, множитель).
    pub fn encode(dpi: u16) -> (u8, u8) {
        let dpi = snap(dpi) as u32;
        let (code, mul) = if dpi <= 10_000 {
            (dpi / 50 - 1, 0)
        } else if dpi <= 19_000 {
            (dpi / 100 - 1, 2)
        } else if dpi <= 19_999 {
            (dpi / 100 - 1, 1)
        } else {
            (dpi / 200 - 1, 3)
        };
        (code as u8, mul)
    }

    /// (код, множитель) → DPI.
    pub fn decode(code: u8, mul: u8) -> u16 {
        let base: u32 = if mul & 2 != 0 { 100 } else { 50 };
        let v = base * (code as u32 + 1);
        (if mul & 1 != 0 { v * 2 } else { v }) as u16
    }

    /// Приводит значение к допустимой сетке: 50…10000 шаг 50, 10100…19000 шаг 100.
    pub fn snap(dpi: u16) -> u16 {
        let dpi = dpi.clamp(MIN, MAX);
        if dpi < FINE_LIMIT + 50 {
            ((dpi + 25) / 50 * 50).min(FINE_LIMIT)
        } else {
            ((dpi + 50) / 100 * 100).clamp(FINE_LIMIT + 100, MAX)
        }
    }

    pub fn encode_level(dpi: u16) -> [u8; 4] {
        let (code, mul) = encode(dpi);
        let flags = (mul & 0x0F) | (mul << 4);
        [code, code, flags, checksum(&[code, code, flags])]
    }

    /// Контрольная сумма уже проверена в [`super::Sensor::decode_level`].
    pub fn decode_level(raw: &[u8]) -> Option<u16> {
        let dpi = decode(raw[0], raw[2] & 0x03);
        (MIN..=38_000).contains(&dpi).then_some(dpi)
    }
}

/// PAW3950 — из `DPIControl.cs` утилиты Rukh («Mouse Drive Beta» 1.0.0.43,
/// ветка `Sensor.Type == "3950"`, `DPIRange=50,30000,50,0x00`).
///
/// Код 10-битный: младшие 8 бит — в `code_x`/`code_y`, старшие 2 бита — в
/// `flags`: биты 7–6 для X, биты 3–2 для Y. `dpi = 50 · (code + 1)`.
/// Флаги множителя `0x22` (база 100) и `0x11` (×2) эта мышь не использует,
/// но при чтении учитываются так же, как в оригинале.
pub mod paw3950 {
    use super::checksum;

    pub const MIN: u16 = 50;
    pub const MAX: u16 = 30_000;
    pub const STEP: u16 = 50;

    pub fn snap(dpi: u16) -> u16 {
        let dpi = dpi.clamp(MIN, MAX);
        ((dpi + STEP / 2) / STEP * STEP).clamp(MIN, MAX)
    }

    pub fn encode_level(dpi: u16) -> [u8; 4] {
        let code = snap(dpi) / STEP - 1;
        let hi = (code >> 8) as u8 & 0x03;
        let lo = code as u8;
        let flags = (hi << 6) | (hi << 2);
        [lo, lo, flags, checksum(&[lo, lo, flags])]
    }

    /// Контрольная сумма уже проверена в [`super::Sensor::decode_level`].
    pub fn decode_level(raw: &[u8]) -> Option<u16> {
        let flags = raw[2];
        let code = raw[0] as u32 | ((flags as u32 >> 6) << 8);
        let base = if flags & 0x22 != 0 { 100 } else { 50 };
        let mut dpi = (code + 1) * base;
        if flags & 0x11 != 0 {
            dpi *= 2;
        }
        (MIN as u32..=MAX as u32).contains(&dpi).then_some(dpi as u16)
    }
}

/// PAW3335 — таблица кодов из утилиты «ZET GAMING Prime Z Wireless Setup v1.0»
/// (`OemDrv.exe`, инициализатор таблиц сенсоров `FUN_0040b1e0`): значение
/// `VA 0x5D41E8` — DPI (160 × dword), код `VA 0x5D4468` — байт сенсора.
/// Диапазон 100…16 000 с шагом 100, кодирование табличное, не формульное.
///
/// Сверка с живой мышью: дефолтная 6-я ступень `DPI=…,6400` из `Cfg.ini`
/// утилиты — код `0x4C`; дамп реальной Prime Z V3 даёт те же пары
/// `0x13→1700, 0x2D→3800, 0x4E→6600, 0xAB→14 300, 0xBD→16 000`.
pub mod paw3335 {
    pub const MIN: u16 = 100;
    pub const MAX: u16 = 16_000;
    pub const STEP: u16 = 100;

    /// `CODES[i]` — код EEPROM для DPI `100·(i+1)`.
    pub const CODES: [u8; 160] = [
        0x00, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x09, 0x0A, 0x0B, //
        0x0C, 0x0D, 0x0E, 0x10, 0x11, 0x12, 0x13, 0x14, 0x16, 0x17, //
        0x18, 0x19, 0x1A, 0x1B, 0x1D, 0x1E, 0x1F, 0x20, 0x21, 0x23, //
        0x25, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x2C, 0x2D, 0x2E, 0x2F, //
        0x30, 0x32, 0x33, 0x34, 0x35, 0x36, 0x38, 0x39, 0x3A, 0x3B, //
        0x3C, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x44, 0x45, 0x46, 0x47, //
        0x48, 0x4A, 0x4B, 0x4C, 0x4D, 0x4E, 0x50, 0x51, 0x52, 0x53, //
        0x54, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x5C, 0x5D, 0x5E, 0x5F, //
        0x60, 0x62, 0x63, 0x64, 0x65, 0x66, 0x68, 0x69, 0x6A, 0x6B, //
        0x6C, 0x6E, 0x6F, 0x70, 0x71, 0x72, 0x74, 0x75, 0x76, 0x77, //
        0x78, 0x7A, 0x7B, 0x7C, 0x7D, 0x7E, 0x80, 0x81, 0x82, 0x83, //
        0x84, 0x86, 0x87, 0x88, 0x89, 0x8A, 0x8C, 0x8D, 0x8E, 0x8F, //
        0x90, 0x92, 0x93, 0x94, 0x95, 0x96, 0x98, 0x99, 0x9A, 0x9B, //
        0x9C, 0x9E, 0x9F, 0xA0, 0xA1, 0xA2, 0xA4, 0xA5, 0xA6, 0xA7, //
        0xA8, 0xAA, 0xAB, 0xAC, 0xAD, 0xAE, 0xB0, 0xB1, 0xB2, 0xB3, //
        0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xBB, 0xBC, 0xBD, //
    ];

    pub fn snap(dpi: u16) -> u16 {
        let dpi = dpi.clamp(MIN, MAX);
        (dpi / STEP * STEP).clamp(MIN, MAX)
    }

    pub fn encode_level(dpi: u16) -> [u8; 4] {
        let code = CODES[(snap(dpi) / STEP - 1) as usize];
        [code, code, 0x00, super::checksum(&[code, code, 0x00])]
    }

    /// Контрольная сумма уже проверена в [`super::Sensor::decode_level`].
    pub fn decode_level(raw: &[u8]) -> Option<u16> {
        let i = CODES.iter().position(|&c| c == raw[0])?;
        Some((i as u16 + 1) * STEP)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_eeprom_levels() {
        // Реальная таблица 0x0C…0x2B с мыши Edge Air Ultra.
        let live: [[u8; 4]; 8] = [
            [0x07, 0x07, 0x00, 0x47],
            [0x0F, 0x0F, 0x00, 0x37],
            [0x1F, 0x1F, 0x00, 0x17],
            [0x2F, 0x2F, 0x00, 0xF7],
            [0x3F, 0x3F, 0x00, 0xD7],
            [0x7F, 0x7F, 0x00, 0x57],
            [0x77, 0x77, 0x22, 0x45],
            [0xBD, 0xBD, 0x22, 0xB9],
        ];
        let expect = [400, 800, 1600, 2400, 3200, 6400, 12_000, 19_000];
        let s = Sensor::Pmw3370;
        for (raw, dpi) in live.iter().zip(expect) {
            assert_eq!(s.decode_level(raw), Some(dpi));
            assert_eq!(&s.encode_level(dpi), raw, "encode {dpi}");
        }
    }

    #[test]
    fn snapping() {
        let s = Sensor::Pmw3370;
        assert_eq!(s.snap(0), 50);
        assert_eq!(s.snap(820), 800);
        assert_eq!(s.snap(830), 850);
        assert_eq!(s.snap(10_020), 10_000);
        assert_eq!(s.snap(10_060), 10_100);
        assert_eq!(s.snap(25_000), 19_000);
    }

    #[test]
    fn roundtrip_whole_range() {
        let mut d = pmw3370::MIN;
        while d <= pmw3370::MAX {
            let (c, m) = pmw3370::encode(d);
            assert_eq!(pmw3370::decode(c, m), d);
            d += if d < pmw3370::FINE_LIMIT { 50 } else { 100 };
        }
    }

    #[test]
    fn broken_checksum_rejected() {
        assert_eq!(Sensor::Pmw3370.decode_level(&[0x07, 0x07, 0x00, 0x48]), None);
        assert_eq!(Sensor::Paw3950.decode_level(&[0x07, 0x07, 0x00, 0x48]), None);
    }

    #[test]
    fn paw3950_matches_vendor_formula() {
        let s = Sensor::Paw3950;
        // 400: код 7, старших бит нет.
        assert_eq!(s.encode_level(400), [0x07, 0x07, 0x00, 0x47]);
        // 12 800: код 255 — ещё 8 бит.
        assert_eq!(&s.encode_level(12_800)[..3], &[0xFF, 0xFF, 0x00]);
        // 12 850: код 256 → старшая единица в битах 6 и 2 (0x44).
        assert_eq!(&s.encode_level(12_850)[..3], &[0x00, 0x00, 0x44]);
        // 30 000: код 599 = 0x257 → lo 0x57, hi 2 → 0x88.
        assert_eq!(&s.encode_level(30_000)[..3], &[0x57, 0x57, 0x88]);
    }

    #[test]
    fn paw3950_roundtrip_whole_range() {
        let s = Sensor::Paw3950;
        let mut d = paw3950::MIN;
        while d <= paw3950::MAX {
            assert_eq!(s.decode_level(&s.encode_level(d)), Some(d), "{d}");
            d += paw3950::STEP;
        }
    }

    #[test]
    fn paw3950_snapping() {
        let s = Sensor::Paw3950;
        assert_eq!(s.snap(0), 50);
        assert_eq!(s.snap(820), 800);
        assert_eq!(s.snap(26_030), 26_050);
        assert_eq!(s.snap(40_000), 30_000);
    }

    #[test]
    fn paw3950_multiplier_flags_like_vendor() {
        let s = Sensor::Paw3950;
        let level = |code: u8, flags: u8| [code, code, flags, checksum(&[code, code, flags])];
        // 0x22 — база 100, 0x11 — удвоение (как в DPIControl.UpdateUI).
        assert_eq!(s.decode_level(&level(7, 0x22)), Some(800));
        assert_eq!(s.decode_level(&level(7, 0x11)), Some(800));
        assert_eq!(s.decode_level(&level(7, 0x33)), Some(1600));
    }

    /// Ступени живой Prime Z V3 (EEPROM 0x0C…0x2B, дамп с реальной мыши).
    #[test]
    fn paw3335_live_prime_z3_stages() {
        let s = Sensor::Paw3335;
        let live: [[u8; 4]; 8] = [
            [0x13, 0x13, 0x00, 0x2F],
            [0x2D, 0x2D, 0x00, 0xFB],
            [0x4E, 0x4E, 0x00, 0xB9],
            [0xAB, 0xAB, 0x00, 0xFF],
            [0xBD, 0xBD, 0x00, 0xDB],
            [0x89, 0x89, 0x00, 0x43],
            [0x4C, 0x4C, 0x00, 0xBD],
            [0x4C, 0x4C, 0x00, 0xBD],
        ];
        let expect = [1700, 3800, 6600, 14_300, 16_000, 11_500, 6400, 6400];
        for (raw, dpi) in live.iter().zip(expect) {
            assert_eq!(s.decode_level(raw), Some(dpi), "decode {raw:02X?}");
            assert_eq!(&s.encode_level(dpi), raw, "encode {dpi}");
        }
    }

    /// Дефолтная 6-я ступень из `Cfg.ini` утилиты (`DPI=…,6400`) — код 0x4C:
    /// сверка таблицы с официальным софтом.
    #[test]
    fn paw3335_matches_vendor_default_stage() {
        assert_eq!(&Sensor::Paw3335.encode_level(6400)[..3], &[0x4C, 0x4C, 0x00]);
        assert_eq!(&Sensor::Paw3335.encode_level(400)[..3], &[0x04, 0x04, 0x00]);
    }

    #[test]
    fn paw3335_roundtrip_whole_range() {
        let s = Sensor::Paw3335;
        let mut d = paw3335::MIN;
        while d <= paw3335::MAX {
            assert_eq!(s.decode_level(&s.encode_level(d)), Some(d), "{d}");
            d += paw3335::STEP;
        }
        assert_eq!(s.decode_level(&[0xFF, 0xFF, 0x00, 0x56]), None); // код вне таблицы
    }

    #[test]
    fn paw3335_snapping() {
        let s = Sensor::Paw3335;
        assert_eq!(s.snap(0), 100);
        assert_eq!(s.snap(80), 100);
        assert_eq!(s.snap(830), 800);
        assert_eq!(s.snap(16_500), 16_000);
    }
}
