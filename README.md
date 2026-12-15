# RustyThrottle

Русский аналог ThrottleStop для Windows: контроль нагрева и шума процессора — **Intel** и **AMD Ryzen** (Rust + Slint, один exe без зависимостей).

![Главное окно (AMD Ryzen)](docs/screenshot-main-amd.png)

## Зачем

Ноутбук или мини-ПК с процессором «мощнее» охлаждения греется и шумит: заводские лимиты мощности и турбо-буст рассчитаны на «правильное» охлаждение. RustyThrottle ограничивает процессор по ваттам и температуре, а не по человеческому терпению.

- **Быстрый выбор режима** — три профиля («Тихий» / «Баланс» / «Турбо») с цветами, редактируются в панели профиля (имя, цвет, режим турбо, лимиты, напряжение, потолок температуры).
- **Лимиты мощности**: Intel — PL1/PL2 (0x610); AMD — STAPM / Slow PPT / Fast PPT через SMU.
- **Потолок температуры**: Intel — TCC offset (0x1A2); AMD — абсолютный Tctl Limit (70–95 °C).
- **Андервольт**: Intel — FIVR через OC Mailbox 0x150 (Core + Cache, −120…+50 мВ).
- **Телеметрия**: температура, потребление, живая частота (PDH), температуры ядер.
- **Watchdog** — раз в 2 с переприменяет значения (Windows/DPTF/BIOS любят их сбрасывать).
- **Трей**: попап с телеметрией и пресетами у курсора, открывается мгновенно, закрывается кликом мимо.
- **Самообновление** с GitHub Releases — предложение со шкалой загрузки прямо в окне.

![Полоса обновления](docs/screenshot-update.png)

## Поддерживаемые процессоры

| | Intel | AMD Ryzen (Zen) |
|---|---|---|
| Лимиты мощности | PL1/PL2 (MSR 0x610) | STAPM / Slow / Fast PPT (SMU MP1) |
| Потолок температуры | TCC offset 0x1A2 (может быть залочен BIOS) | Tctl Limit через SMU, 70–95 °C |
| Напряжение | FIVR 0x150 (может быть закрыт BIOS) | Curve Optimizer — пока заблокирован* |
| Ограничение частоты | множители 0x1AD / каскад HWP 0x774 | нет (лимиты мощности сами срезают частоту) |
| Телеметрия | per-core MSR | Tctl + Socket Power из PM Table |

\* честно: протокол Curve Optimizer ещё не верифицирован (его нет в ryzenadj) — ползунок виден, но неактивен. Десктопные Ryzen и неизвестные семейства — режим «Только телеметрия» (запись лимитов не поддерживается ryzenadj).

Поддержка AMD: Renoir, Lucienne, Cezanne, Rembrandt, Vangogh, Phoenix/Phoenix2, Hawk Point, Mero, Strix Point/Halo, Krackan Point, Dragon Range (запись лимитов) + Zen1/Zen2 APU (Raven/Picasso/Dali) + телеметрия остальных по PM Table.

## Установка

1. Скачайте `RustyThrottle.exe` со страницы [релизов](https://github.com/Ubronies/RustyThrottle/releases/latest) (SHA256 — в файле `RustyThrottle.exe.sha256`).
2. Запустите — программа сама попросит права администратора (нужны для MSR/SMU).
3. При первом запуске тихо ставится драйвер [PawnIO](https://github.com/namazso/PawnIO) (один раз на систему) — общесистемный, HVCI-совместимый, с подписанными модулями IntelMSR/RyzenSMU.
4. Дальше программа копирует себя в `%LOCALAPPDATA%\RustyThrottle` и предлагает автозапуск с Windows (задача планировщика `\RustyThrottle`).

Обновление: программа сама предложит новый релиз — «Обновить» скачает и подменит exe (текущий сохраняется рядом как `.exe.old`).

![Редактор профиля](docs/screenshot-editor-amd.png)

## Сборка из исходников

```
cargo build --release
```

Нужен Rust 1.85+ (edition 2024) — больше ничего, драйвер и модули вшиты в exe (`drivers/pawnio/`, официальные подписанные бинарники из [PawnIO.Modules](https://github.com/namazso/PawnIO.Modules)). Тесты: `cargo test` (тестовый бинарник — полный exe с UAC-манифестом, поэтому запускать с повышением). Диагностика железа без изменений: `RustyThrottle.exe --selftest`; симуляция SMU-команд AMD: `--dry-run-amd [кодовое_имя]`.

## Ограничения и безопасность

- MSR/SMU-записи меняют состояние процессора: лимиты, напряжение, потолки. Настройки применяются только по вашим действиям и держатся watchdog'ом, пока включен «Удерживать лимиты».
- Не запускать одновременно с ThrottleStop и подобными: пишут одни и те же регистры и перетирают друг друга.
- Конфиг лежит в `%APPDATA%\RustyThrottle\config.json`; конфиг с машины другого вендора (Intel ↔ AMD) не применяется к железу — переносится в `config.json.bak`, пресеты создаются заново.

## Как это работает

- Все MSR/SMU-обращения идут через открытый драйвер [PawnIO](https://github.com/namazso/PawnIO) с официальными подписанными модулями (никаких уязвимых WinRing0).
- Протоколы AMD (MP1 mailbox, команды, офсеты PM Table) сверены с [RyzenAdj](https://github.com/FlyGoat/RyzenAdj) и исходником RyzenSMU.p; протокол Intel — с Intel SDM и [intel-undervolt](https://github.com/kitsunyan/intel-undervolt).
- Код AMD-семейств (почтовые ящики, коды команд STAPM 0x14/Fast 0x15/Slow 0x16/Tctl 0x19) — в `src/backend.rs`; тесты раскладки MSR — `src/msr.rs`.

## Лицензия

MIT — см. [LICENSE](LICENSE).
