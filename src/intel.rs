//! Intel: лимиты мощности, потолок температуры, множители и напряжение через подписанный модуль IntelMSR.

use std::time::Instant;

use crate::driver::{self, Driver};
use crate::hw::{Factory, Hardware, Info, Limits, Reading, Reason};
use crate::msr::*;

pub struct Intel {
    d: Driver,
    info: Info,
    unit: f64,
    energy: Option<(u32, Instant)>,
    factory: Option<Factory>,
    /// Множители при старте: от них считается потолок частоты. None — частоту держит только Windows.
    ratios: Option<u64>,
    freq_held: bool,
    /// Что стоит в почтовом ящике после нас: повторно туда не ходим. None — не трогали.
    voltage: Option<Voltage>,
}

/// Напряжение ядер и кэша, мВ. `done` — оба записаны; запись могла оборваться посередине.
#[derive(Clone, Copy, PartialEq)]
struct Voltage {
    core: i32,
    cache: i32,
    done: bool,
}

/// Номер модели Intel по CPUID.
fn model() -> u32 {
    let v = std::arch::x86_64::__cpuid(1).eax;
    v >> 4 & 0xF | v >> 12 & 0xF0
}

/// Есть и производительные, и экономичные ядра.
fn is_hybrid() -> bool {
    std::arch::x86_64::__cpuid(0).eax >= 7
        && std::arch::x86_64::__cpuid_count(7, 0).edx >> 15 & 1 == 1
}

impl Intel {
    pub fn open() -> Result<Self, String> {
        let d = Driver::intel()?;
        let unit = power_unit(d.read_msr(MSR_RAPL_POWER_UNIT)?);
        let target = d.read_msr(MSR_TEMPERATURE_TARGET).ok();
        let power = d.read_msr(MSR_PKG_POWER_LIMIT).ok();
        let cpu = driver::cpu_name();
        let ratios = d.read_msr(MSR_TURBO_RATIO_LIMIT).ok().filter(|v| *v != 0);

        // только чтение: проба записью могла бы снять чужой андервольт
        let offset = |domain| on_cpu(0, || oc_read_offset(&d, domain)).ok();
        let (voltage_mv, cache_mv) = (offset(OC_DOMAIN_CORE), offset(OC_DOMAIN_CACHE));
        let now = Factory::Intel {
            power,
            temp: target,
            ratios,
            voltage_mv,
            cache_mv,
        };
        let factory = crate::hw::factory(Some(now));
        let (mut stock_power, mut stock_ratios) = (power, ratios);
        let mut voltage = None;
        if let Some(Factory::Intel {
            power,
            ratios,
            voltage_mv: core0,
            cache_mv: cache0,
            ..
        }) = factory
        {
            (stock_power, stock_ratios) = (power, ratios);
            // прошлый запуск оборвался и оставил своё напряжение: помним, что его надо вернуть
            if let (Some(core), Some(cache)) = (voltage_mv, cache_mv) {
                if (Some(core), Some(cache)) != (core0, cache0) {
                    let done = true;
                    voltage = Some(Voltage { core, cache, done });
                }
            }
        }

        let tjmax = target
            .map(tjmax_from_target)
            .filter(|t| (60..=120).contains(t))
            .unwrap_or(100);
        let platform = d.read_msr(MSR_PLATFORM_INFO).unwrap_or(0);
        let base_mhz = (platform >> 8 & 0xFF) as u32 * 100;
        let base_mhz = if base_mhz == 0 {
            cpuid_base_mhz()
        } else {
            base_mhz
        };
        let top_ratio = stock_ratios.map_or(0, |v| {
            turbo_ratios(v).into_iter().max().unwrap_or(0) as u32 * 100
        });
        let max_mhz = top_ratio
            .max(crate::hw::bios_max_mhz().unwrap_or(0))
            .max(base_mhz);
        let tdp = d
            .read_msr(MSR_PKG_POWER_INFO)
            .map(|v| ((v & 0x7FFF) as f64 * unit).round() as u32)
            .unwrap_or(0);
        let tdp = if tdp == 0 {
            // не сообщает TDP — ориентируемся на заводской PL1, если он похож на правду
            stock_power
                .map(|v| parse_pkg_power_limit(v, unit).0.round() as u32)
                .filter(|w| (3..=300).contains(w))
                .unwrap_or(0)
        } else {
            tdp
        };
        // N100 и родня бывают от 6 до 15 Вт: другое число значит, что BIOS назвал не то
        let tdp = if model() == 0xBE && !(1..=15).contains(&tdp) {
            6
        } else {
            tdp
        };
        let locked = power.is_none_or(|v| parse_pkg_power_limit(v, unit).2);
        // бит 30: отступ от предельной температуры можно менять (у старых процессоров нельзя)
        let temp = platform >> 30 & 1 == 1 && target.is_some_and(|v| !tcc_locked(v));
        let note = match (locked, temp) {
            (true, true) => "BIOS закрыл лимиты мощности, температура и частота работают.",
            (true, false) => "Лимиты мощности и температуры закрыты, частота работает.",
            (false, false) => "Предел температуры закрыт, мощность и частота работают.",
            (false, true) => "",
        };
        let info = Info {
            amd: false,
            ratios: stock_ratios.map(turbo_ratios).unwrap_or_default(),
            cpu: short_name(&cpu),
            base_mhz,
            max_mhz,
            tdp,
            tjmax,
            watts: !locked,
            pl_min: if tdp >= 35 { 10 } else { 4 },
            pl_max: pl_max(tdp),
            temp,
            temp_min: (tjmax - 40).max(50) as u8,
            temp_max: tjmax as u8,
            voltage: voltage_mv.is_some() && cache_mv.is_some(),
            curve: 0,
            core_temps: true,
            note: note.into(),
        };
        Ok(Self {
            d,
            info,
            unit,
            energy: None,
            factory,
            // у N100 и родни (модель 0xBE) в 0x1AD нет множителей, а у гибридных он держит только
            // производительные ядра: там потолок частоты остаётся за Windows
            ratios: stock_ratios.filter(|_| model() != 0xBE && !is_hybrid()),
            freq_held: false,
            voltage,
        })
    }

    fn watts(&mut self) -> Option<f32> {
        let unit = energy_unit(self.d.read_msr(MSR_RAPL_POWER_UNIT).ok()?)?;
        // не прочиталось — пропускаем, а не считаем нулём: получился бы скачок в тысячи ватт
        let now = (
            self.d.read_msr(MSR_PKG_ENERGY_STATUS).ok()? as u32,
            Instant::now(),
        );
        let (old, at) = self.energy.replace(now)?;
        crate::hw::watts(old, now.0, unit, now.1.duration_since(at).as_secs_f64())
    }

    fn reason(&self) -> Reason {
        if let Ok(v) = self.d.read_msr(MSR_CORE_PERF_LIMIT_REASONS) {
            return reason_from_limits(v);
        }
        self.d
            .read_msr(MSR_IA32_THERM_STATUS)
            .map(reason_from_therm)
            .unwrap_or_default()
    }

    fn write_power(&self, pl1: u32, pl2: u32, force: bool) -> Result<(), String> {
        let cur = self.d.read_msr(MSR_PKG_POWER_LIMIT)?;
        let want = build_pkg_power_limit(cur, pl1.into(), pl2.into(), self.unit);
        if cur == want && !force {
            return Ok(());
        }
        self.d.write_msr(MSR_PKG_POWER_LIMIT, want)?;
        let (a, b, _) = parse_pkg_power_limit(self.d.read_msr(MSR_PKG_POWER_LIMIT)?, self.unit);
        if (a - pl1 as f64).abs() > 0.5 || (b - pl2 as f64).abs() > 0.5 {
            return Err(format!("процессор оставил {a:.0} и {b:.0} Вт"));
        }
        Ok(())
    }

    fn write_temp(&self, temp: u8) -> Result<(), String> {
        let cur = self.d.read_msr(MSR_TEMPERATURE_TARGET)?;
        let want = tcc_with_offset(cur, self.info.tjmax.saturating_sub(temp.into()));
        if cur == want {
            return Ok(());
        }
        self.d.write_msr(MSR_TEMPERATURE_TARGET, want)?;
        if tcc_offset(self.d.read_msr(MSR_TEMPERATURE_TARGET)?) != tcc_offset(want) {
            return Err("процессор не принял значение".into());
        }
        Ok(())
    }

    /// true — потолок встал в множителях, схема Windows не нужна.
    fn write_ratios(&self, l: &Limits) -> bool {
        let Some(stock) = self.ratios else {
            return false;
        };
        let freq_mhz = l.freq_mhz;
        let want = match (l.ratios, freq_mhz) {
            // ноль — процессор такого числа ядер не знает, туда не пишем
            (Some(r), _) => u64::from_le_bytes(std::array::from_fn(|n| {
                if turbo_ratios(stock)[n] == 0 { 0 } else { r[n] }
            })),
            (None, Some(f)) => clamp_turbo_ratios(stock, (f / 100).clamp(1, 255) as u8),
            (None, None) => stock,
        };
        let set = || -> Result<bool, String> {
            if self.d.read_msr(MSR_TURBO_RATIO_LIMIT)? != want {
                self.d.write_msr(MSR_TURBO_RATIO_LIMIT, want)?;
            }
            Ok(self.d.read_msr(MSR_TURBO_RATIO_LIMIT)? == want)
        };
        // множители режут только буст: ниже базовой частоты справится лишь схема Windows
        set().unwrap_or(false) && freq_mhz.is_some_and(|f| f >= self.info.base_mhz)
    }

    /// Заводское напряжение ядер и кэша.
    fn factory_voltage(&self) -> (i32, i32) {
        match self.factory {
            Some(Factory::Intel {
                voltage_mv,
                cache_mv,
                ..
            }) => (voltage_mv.unwrap_or(0), cache_mv.unwrap_or(0)),
            _ => (0, 0),
        }
    }

    /// После сна процессор забывает смещение, поэтому `force` пишет заново.
    fn write_voltage(&mut self, (core, cache): (i32, i32), force: bool) -> Result<(), String> {
        let mut v = Voltage {
            core,
            cache,
            done: true,
        };
        if self.voltage == Some(v) && !force {
            return Ok(());
        }
        // запоминаем до записи: оборвётся на кэше — ядра уже изменены, и их надо будет вернуть
        v.done = false;
        self.voltage = Some(v);
        on_cpu(0, || {
            oc_write_offset(&self.d, OC_DOMAIN_CORE, core)?;
            oc_write_offset(&self.d, OC_DOMAIN_CACHE, cache)
        })?;
        v.done = true;
        self.voltage = Some(v);
        Ok(())
    }
}

impl Hardware for Intel {
    fn info(&self) -> &Info {
        &self.info
    }

    fn read(&mut self) -> Reading {
        // у старых Atom нет датчика корпуса, есть только у ядер
        let temp = [MSR_PACKAGE_THERM_STATUS, MSR_IA32_THERM_STATUS]
            .into_iter()
            .filter_map(|reg| self.d.read_msr(reg).ok())
            .find_map(|v| temp_from_status(v, self.info.tjmax));
        Reading {
            temp: temp.map(|t| t as f32),
            watts: self.watts(),
            reason: self.reason(),
            cap: None,
        }
    }

    fn core_temp(&self, logical: u32) -> Option<u32> {
        temp_from_status(
            on_cpu(logical, || self.d.read_msr(MSR_IA32_THERM_STATUS)).ok()?,
            self.info.tjmax,
        )
    }

    fn write(&mut self, l: &Limits, force: bool) -> Vec<String> {
        let mut errors = Vec::new();
        if let (Some(a), Some(b), true) = (l.pl1, l.pl2, self.info.watts) {
            if let Err(e) = self.write_power(a, b, force) {
                errors.push(format!("Мощность не изменилась: {e}"));
            }
        }
        if let (Some(t), true) = (l.temp, self.info.temp) {
            if let Err(e) = self.write_temp(t) {
                errors.push(format!("Предел температуры не изменился: {e}"));
            }
        }
        self.freq_held = self.write_ratios(l);
        if self.info.voltage {
            // профиль без напряжения возвращает прежнее, но сам ящик зря не трогает
            let want = match l.voltage_mv {
                Some(mv) => Some((mv.into(), mv.into())),
                None => self.voltage.map(|_| self.factory_voltage()),
            };
            if let Some(Err(e)) = want.map(|v| self.write_voltage(v, force)) {
                errors.push(format!("Напряжение не изменилось: {e}"));
            }
        }
        errors
    }

    fn holds_freq(&self) -> bool {
        self.freq_held
    }

    fn restore(&mut self) -> bool {
        if self.voltage.is_some() {
            if let Err(e) = self.write_voltage(self.factory_voltage(), true) {
                crate::win::log(&format!("напряжение не вернулось: {e}"));
            }
        }
        let Some(Factory::Intel {
            power,
            temp,
            ratios,
            ..
        }) = self.factory
        else {
            return false;
        };
        let mut ok = true;
        for (reg, value, open) in [
            (MSR_PKG_POWER_LIMIT, power, self.info.watts),
            (MSR_TEMPERATURE_TARGET, temp, self.info.temp),
            (MSR_TURBO_RATIO_LIMIT, ratios, self.ratios.is_some()),
        ] {
            if let (Some(v), true) = (value, open) {
                if let Err(e) = self.d.write_msr(reg, v) {
                    crate::win::log(&format!("заводское значение не вернулось: {e}"));
                    ok = false;
                }
            }
        }
        ok
    }

    fn undervolted(&self) -> bool {
        self.voltage
            .is_some_and(|v| !v.done || (v.core, v.cache) != self.factory_voltage())
    }

    fn details(&mut self) -> Vec<String> {
        [
            ("0xCE платформа", MSR_PLATFORM_INFO),
            ("0x610 лимиты мощности", MSR_PKG_POWER_LIMIT),
            ("0x614 заводская мощность", MSR_PKG_POWER_INFO),
            ("0x1A2 потолок температуры", MSR_TEMPERATURE_TARGET),
            ("0x1AD множители", MSR_TURBO_RATIO_LIMIT),
            ("0x64F причины", MSR_CORE_PERF_LIMIT_REASONS),
        ]
        .into_iter()
        .map(|(name, reg)| match self.d.read_msr(reg) {
            Ok(v) => format!("{name}: {v:#018x}"),
            Err(e) => format!("{name}: {e}"),
        })
        .collect()
    }
}

/// Потолок ползунка: вдвое выше заводской мощности, но не меньше 32 Вт.
fn pl_max(tdp: u32) -> u32 {
    match tdp {
        0 => 65,
        1..=16 => 32,
        w => (w * 2).min(400),
    }
}

fn cpuid_base_mhz() -> u32 {
    let mhz = if std::arch::x86_64::__cpuid(0).eax >= 0x16 {
        std::arch::x86_64::__cpuid(0x16).eax
    } else {
        0
    };
    if (400..=8000).contains(&mhz) {
        mhz
    } else {
        crate::cores::base_mhz()
    }
}

/// «Intel(R) Core(TM) i7-10700K CPU @ 3.80GHz» → «Intel Core i7-10700K».
pub fn short_name(name: &str) -> String {
    let s = name.replace("(R)", "").replace("(TM)", "");
    let s = s.split(" @ ").next().unwrap_or(&s).replace(" CPU", "");
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 0x64F, состояние сейчас: 0 — внешний сигнал платы, 1 и 5 — нагрев, 6–8 — питание платы, 10 — PL1, 11 — PL2.
fn reason_from_limits(v: u64) -> Reason {
    let on = |bits: &[u32]| bits.iter().any(|b| v >> b & 1 == 1);
    if on(&[1, 5]) {
        Reason::Temp
    } else if on(&[0, 6, 7, 8]) {
        Reason::Board
    } else if on(&[10]) {
        Reason::Long
    } else if on(&[11]) {
        Reason::Peak
    } else {
        Reason::Nothing
    }
}

/// 0x19C для процессоров без 0x64F: 0 — нагрев, 2 — внешний сигнал, 10 — лимит мощности.
fn reason_from_therm(v: u64) -> Reason {
    match (v & 1, v >> 2 & 1, v >> 10 & 1) {
        (1, ..) => Reason::Temp,
        (_, 1, _) => Reason::Board,
        (.., 1) => Reason::Long,
        _ => Reason::Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(
            short_name("Intel(R) Core(TM) i7-10700K CPU @ 3.80GHz"),
            "Intel Core i7-10700K"
        );
        assert_eq!(short_name("Intel(R) N100"), "Intel N100");
    }

    #[test]
    fn reasons() {
        assert_eq!(reason_from_limits(0), Reason::Nothing);
        assert_eq!(reason_from_limits(1 << 10), Reason::Long);
        assert_eq!(reason_from_limits(1 << 11), Reason::Peak);
        assert_eq!(reason_from_limits(1 << 1 | 1 << 10), Reason::Temp);
        assert_eq!(reason_from_limits(1), Reason::Board);
        // старшая половина — журнал прошлого, на «сейчас» не влияет
        assert_eq!(reason_from_limits(0x0C03 << 16), Reason::Nothing);
        assert_eq!(reason_from_therm(1 << 2), Reason::Board);
        assert_eq!(reason_from_therm(1 << 10), Reason::Long);
    }

    #[test]
    fn slider_ceiling() {
        assert_eq!(
            (pl_max(6), pl_max(15), pl_max(65), pl_max(125), pl_max(0)),
            (32, 32, 130, 250, 65)
        );
    }
}
