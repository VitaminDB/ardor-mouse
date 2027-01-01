//! Транспорт и команды высокого уровня поверх него.

pub mod hidraw;
pub mod sim;

use crate::protocol::eeprom::Region;
#[cfg(test)]
use crate::protocol::eeprom::{DecodeWarnings, DeviceConfig};
use crate::protocol::model::{Model, PRIME_Z3_CID, PRIME_Z3_MID};
use crate::protocol::packet::{checksum, cmd, to_hex, Packet, Response, MAX_DATA, PACKET_SIZE};
use std::fmt;
use syngui::t;
use std::time::{Duration, Instant};

/// Сколько ждать ответ (оригинал: 50 × 20 мс).
const RESPONSE_TIMEOUT: Duration = Duration::from_millis(1000);
/// Повторы команды (`DAT_005f4870`).
const RETRIES: usize = 3;
/// Пауза между пакетами записи (оригинал: `Sleep(10)`).
const WRITE_GAP: Duration = Duration::from_millis(10);

#[derive(Debug)]
pub enum Error {
    /// Ни одна поддерживаемая мышь / её приёмник не подключены.
    NotFound,
    /// Нет прав на `/dev/hidrawN` (нужно udev-правило).
    Permission(String),
    Io(std::io::Error),
    /// Устройство не ответило (для беспроводной мыши — обычно спит).
    Timeout { cmd: u8 },
    /// Устройство ответило ошибкой.
    Rejected { cmd: u8, status: u8 },
    /// Режим `--read-only`: команда изменила бы мышь и не отправлена.
    ReadOnly { cmd: u8 },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cmd_hex = |c: &u8| format!("0x{c:02X}");
        let text = match self {
            Error::NotFound => t!("приёмник мыши не найден"),
            Error::Permission(p) => t!("нет доступа к {path} — установите udev-правило", path = p),
            Error::Io(e) => t!("ошибка ввода-вывода: {error}", error = e),
            Error::ReadOnly { cmd } => {
                t!("режим только чтения: команда {cmd} не отправлена", cmd = cmd_hex(cmd))
            }
            Error::Timeout { cmd } => {
                t!("мышь не ответила на команду {cmd} — пошевелите ей", cmd = cmd_hex(cmd))
            }
            Error::Rejected { cmd, status } => t!(
                "мышь отклонила команду {cmd} (статус {status})",
                cmd = cmd_hex(cmd),
                status = cmd_hex(status)
            ),
        };
        f.write_str(&text)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Низкоуровневый канал: отправка команды (report 0x08) и чтение input reports.
pub trait Transport: Send {
    /// Мышь на том конце — от неё зависят формат обмена и разбор памяти.
    fn model(&self) -> Model;
    /// Сменить модель после идентификации (CheckPsd): донгл 25a7:fa7c/fa7b
    /// общий у нескольких OEM-мышей, [`Model::from_usb`] знает только Edge.
    /// Реализация по умолчанию — ничего не делать (модель неизменяема).
    fn set_model(&mut self, _model: Model) {}
    fn send(&mut self, pkt: &Packet) -> Result<()>;
    /// Следующий input report или `None` по таймауту.
    fn read_report(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>>;
    fn name(&self) -> String;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    pub percent: u8,
    pub charging: bool,
}

/// Мышь: команды JM03 поверх любого [`Transport`].
pub struct Device {
    t: Box<dyn Transport>,
    /// `ARDOR_TRACE=1` — печатать все пакеты в stderr.
    trace: bool,
    /// Отправлять только команды, которые ничего не меняют в мыши.
    read_only: bool,
}

impl Device {
    pub fn new(t: Box<dyn Transport>) -> Self {
        Self { t, trace: std::env::var_os("ARDOR_TRACE").is_some(), read_only: false }
    }

    /// Запретить всё, кроме чтения ([`cmd::is_read_only`]).
    pub fn read_only(mut self, on: bool) -> Self {
        self.read_only = on;
        self
    }

    pub fn name(&self) -> String {
        self.t.name()
    }

    pub fn model(&self) -> Model {
        self.t.model()
    }

    /// Отправить команду и дождаться ответа с тем же кодом (3 попытки).
    pub fn transact(&mut self, pkt: &Packet) -> Result<Response> {
        if self.read_only && !cmd::is_read_only(pkt.cmd()) {
            return Err(Error::ReadOnly { cmd: pkt.cmd() });
        }
        let response_id = self.t.model().spec().response_id;
        let mut last = Error::Timeout { cmd: pkt.cmd() };
        for _ in 0..RETRIES {
            // Сбросить накопившиеся отчёты (клавиатура/мультимедиа того же интерфейса).
            while self.t.read_report(Duration::ZERO)?.is_some() {}
            if self.trace {
                eprintln!("-> {}", pkt.to_hex());
            }
            self.t.send(pkt)?;
            let deadline = Instant::now() + RESPONSE_TIMEOUT;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    last = Error::Timeout { cmd: pkt.cmd() };
                    break;
                }
                let Some(raw) = self.t.read_report(left)? else { continue };
                if self.trace {
                    eprintln!("<- {}", to_hex(&raw));
                }
                let Some(r) = Response::parse(&raw, response_id) else { continue };
                if r.cmd != pkt.cmd() {
                    continue;
                }
                if r.status != 0 {
                    last = Error::Rejected { cmd: r.cmd, status: r.status };
                    break;
                }
                return Ok(r);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(last)
    }

    /// Мышь на связи с приёмником (у проводного подключения — всегда).
    pub fn is_connected(&mut self) -> Result<bool> {
        let r = self.transact(&Packet::simple(cmd::CONNECT_STATUS))?;
        Ok(r.payload().first() == Some(&1))
    }

    /// CheckPsd (0x01) с нонсом → `(CID, MID)` — идентификаторы модели.
    /// Формат как в утилитах: `payload[4]=8` + 4 байта нонса; в ответе эхо
    /// нонса, за ним CID и MID (`data[4]`, `data[5]`). Живой ответ Prime Z V3:
    /// `09 01 00 00 00 08 3B 79 DD 21 08 02` → CID 0x08, MID 0x02.
    pub fn check_psd(&mut self) -> Result<(u8, u8)> {
        // нонс + нули до длины 8 — проверено на живой мыши
        let mut pkt = Packet::new(cmd::CHECK_PSD, 0, &[0x5A, 0xA5, 0x12, 0x34, 0, 0, 0, 0]);
        let end = PACKET_SIZE - 1;
        pkt.0[end] = checksum(&pkt.0[..end]);
        let r = self.transact(&pkt)?;
        let d = r.payload();
        Ok((d.get(4).copied().unwrap_or(0), d.get(5).copied().unwrap_or(0)))
    }

    /// Финальный выбор модели для донгла 25a7:fa7c/fa7b — на нём сидят
    /// несколько OEM-мышей (Edge Air Ultra, Prime Z V3, Redragon M693, …).
    /// [`Model::from_usb`] для этих USB-ID возвращает Edge; CheckPsd
    /// уточняет. При таймауте (мышь спит) остаётся прежний выбор.
    pub fn identify(&mut self) -> Model {
        if self.t.model() == Model::EdgeAirUltra {
            if let Ok((cid, mid)) = self.check_psd() {
                if (cid, mid) == (PRIME_Z3_CID, PRIME_Z3_MID) {
                    self.t.set_model(Model::PrimeZ3);
                }
            }
        }
        self.t.model()
    }

    pub fn battery(&mut self) -> Result<Battery> {
        let r = self.transact(&Packet::simple(cmd::BATTERY))?;
        let d = r.payload();
        Ok(Battery {
            percent: d.first().copied().unwrap_or(0).min(100),
            charging: d.get(1).is_some_and(|&v| v != 0),
        })
    }

    pub fn read_eeprom(&mut self, addr: u16, len: usize) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let a = addr + out.len() as u16;
            let n = (len - out.len()).min(MAX_DATA);
            let r = self.transact(&Packet::read_eeprom(a, n as u8))?;
            out.extend_from_slice(&r.data[..n]);
        }
        Ok(out)
    }

    pub fn write_eeprom(&mut self, addr: u16, data: &[u8]) -> Result<()> {
        for (i, chunk) in data.chunks(MAX_DATA).enumerate() {
            let a = addr + (i * MAX_DATA) as u16;
            self.transact(&Packet::write_eeprom(a, chunk))?;
            std::thread::sleep(WRITE_GAP);
        }
        Ok(())
    }

    /// Сырой образ профиля — столько байт, сколько читает оригинальная утилита.
    pub fn read_profile(&mut self) -> Result<Vec<u8>> {
        let len = self.model().spec().profile_len;
        self.read_eeprom(0, len)
    }

    /// Прочитать и разобрать весь профиль.
    #[cfg(test)]
    pub fn read_config(&mut self) -> Result<(DeviceConfig, DecodeWarnings)> {
        let mem = self.read_profile()?;
        Ok(DeviceConfig::decode(&mem, self.model()))
    }

    /// Записать изменённые участки. `progress(i, n, name)` — перед каждым.
    pub fn write_regions(
        &mut self,
        regions: &[Region],
        mut progress: impl FnMut(usize, usize, &str),
    ) -> Result<()> {
        for (i, r) in regions.iter().enumerate() {
            progress(i, regions.len(), r.name);
            self.write_eeprom(r.addr, &r.data)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::sim::SimTransport;
    use super::*;
    use crate::protocol::eeprom::PollingRate;
    use crate::protocol::led::LedMode;

    fn sim_device() -> Device {
        Device::new(Box::new(SimTransport::new()))
    }

    fn sim_rukh() -> Device {
        Device::new(Box::new(SimTransport::with_model(Model::Rukh)))
    }

    #[test]
    fn status_commands() {
        let mut d = sim_device();
        assert!(d.is_connected().unwrap());
        let b = d.battery().unwrap();
        assert!(b.percent <= 100);
    }

    #[test]
    fn full_read_modify_write_cycle() {
        let mut d = sim_device();
        let (orig, warn) = d.read_config().unwrap();
        assert!(warn.is_empty(), "{warn:?}");

        let mut cfg = orig.clone();
        cfg.polling = PollingRate::Hz500;
        cfg.dpi[3].dpi = 12_300;
        cfg.led.mode = LedMode::Neon;
        cfg.debounce_ms = 8;
        let regions = cfg.changed_regions(&orig);
        assert_eq!(regions.len(), 4);
        let mut seen = Vec::new();
        d.write_regions(&regions, |_, _, n| seen.push(n.to_string())).unwrap();
        assert_eq!(seen.len(), 4);

        let (back, warn) = d.read_config().unwrap();
        assert!(warn.is_empty(), "{warn:?}");
        assert_eq!(back, cfg);
    }

    #[test]
    fn rukh_read_modify_write_cycle() {
        let mut d = sim_rukh();
        let (orig, warn) = d.read_config().unwrap();
        assert!(warn.is_empty(), "{warn:?}");
        assert_eq!(orig.model, Model::Rukh);

        let mut cfg = orig.clone();
        cfg.dpi[1].dpi = 26_000;
        cfg.debounce_ms = 2;
        d.write_regions(&cfg.changed_regions(&orig), |_, _, _| {}).unwrap();
        let (back, _) = d.read_config().unwrap();
        assert_eq!(back, cfg);
    }

    #[test]
    fn read_only_blocks_writes_before_sending() {
        let mut d = sim_rukh().read_only(true);
        assert!(d.read_config().is_ok());
        assert!(d.battery().is_ok());
        assert!(matches!(d.write_eeprom(0x0C, &[1, 2]), Err(Error::ReadOnly { cmd: 0x07 })));
        assert!(matches!(
            d.transact(&Packet::simple(cmd::FACTORY_RESET)),
            Err(Error::ReadOnly { cmd: 0x09 })
        ));
        // в память симулятора ничего не попало
        let (cfg, _) = d.read_config().unwrap();
        assert_eq!(cfg, DeviceConfig::factory(Model::Rukh));
    }

    #[test]
    fn identify_separates_prime_z3_from_edge() {
        // донгл 25a7:fa7c: по умолчанию Edge, CheckPsd с (0x08, 0x02) → Prime Z V3
        let mut sim = SimTransport::with_model(Model::EdgeAirUltra);
        sim.psd = Some((PRIME_Z3_CID, PRIME_Z3_MID));
        let mut d = Device::new(Box::new(sim));
        assert_eq!(d.identify(), Model::PrimeZ3);
        assert_eq!(d.model(), Model::PrimeZ3);

        // неизвестная мышь с тем же донглом (00 00) остаётся Edge
        let mut d = sim_device();
        assert_eq!(d.identify(), Model::EdgeAirUltra);

        // Rukh не трогаем: идентификация не шлёт CheckPsd
        let mut d = sim_rukh();
        assert_eq!(d.identify(), Model::Rukh);
    }

    #[test]
    fn asleep_mouse_times_out() {
        let mut sim = SimTransport::new();
        sim.asleep = true;
        let mut d = Device::new(Box::new(sim));
        assert!(!d.is_connected().unwrap());
        assert!(matches!(d.read_eeprom(0, 2), Err(Error::Timeout { cmd: 0x08 })));
    }
}
