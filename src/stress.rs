//! Проверка под нагрузкой: все потоки считают, мы записываем скорость, нагрев и ошибки вычислений.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Итог проверки: средние за последнюю треть, когда всё уже прогрелось.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Outcome {
    pub preset: String,
    /// Миллионов блоков расчёта в секунду — «скорость», сравнима только на этом же ПК.
    pub speed: f32,
    pub temp: f32,
    pub top_temp: f32,
    pub watts: f32,
    pub mhz: f32,
    /// Расчёт разошёлся с эталоном: процессор ошибается, напряжение слишком низкое.
    pub errors: u64,
}

struct Shared {
    stop: AtomicBool,
    blocks: AtomicU64,
    errors: AtomicU64,
}

pub struct Test {
    shared: Arc<Shared>,
    preset: String,
    started: Instant,
    length: Duration,
    tail: Option<(Instant, u64)>,
    seen: Vec<(f32, f32, f32)>,
    top: f32,
}

impl Test {
    pub fn start(preset: String, length: Duration) -> Self {
        let shared = Arc::new(Shared {
            stop: false.into(),
            blocks: 0.into(),
            errors: 0.into(),
        });
        let n = std::thread::available_parallelism().map_or(4, |n| n.get());
        for i in 0..n {
            let s = shared.clone();
            std::thread::spawn(move || work(&s, i as u64));
        }
        Self {
            shared,
            preset,
            started: Instant::now(),
            length,
            tail: None,
            seen: Vec::new(),
            top: 0.0,
        }
    }

    /// Очередное измерение. Some — проверка закончена.
    pub fn sample(&mut self, temp: Option<f32>, watts: Option<f32>, mhz: u32) -> Option<Outcome> {
        self.top = self.top.max(temp.unwrap_or(0.0));
        let past = self.started.elapsed();
        let done = self.shared.blocks.load(Ordering::Relaxed);
        if past >= self.length * 2 / 3 {
            self.tail.get_or_insert((Instant::now(), done));
            self.seen
                .push((temp.unwrap_or(0.0), watts.unwrap_or(0.0), mhz as f32));
        }
        // ошибка вычислений — ждать дальше незачем
        if past < self.length && self.errors() == 0 {
            return None;
        }
        self.shared.stop.store(true, Ordering::Relaxed);
        let (at, from) = self.tail.unwrap_or((self.started, 0));
        let mean = |f: fn(&(f32, f32, f32)) -> f32| {
            self.seen.iter().map(f).sum::<f32>() / self.seen.len().max(1) as f32
        };
        Some(Outcome {
            preset: self.preset.clone(),
            speed: ((done - from) as f64 / at.elapsed().as_secs_f64().max(0.001) / 1000.0) as f32,
            temp: mean(|s| s.0),
            top_temp: self.top,
            watts: mean(|s| s.1),
            mhz: mean(|s| s.2),
            errors: self.errors(),
        })
    }

    pub fn errors(&self) -> u64 {
        self.shared.errors.load(Ordering::Relaxed)
    }

    /// Доля пройденного, 0..1.
    pub fn progress(&self) -> f32 {
        (self.started.elapsed().as_secs_f32() / self.length.as_secs_f32()).min(1.0)
    }

    pub fn left(&self) -> Duration {
        self.length.saturating_sub(self.started.elapsed())
    }
}

impl Drop for Test {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

fn work(s: &Shared, seed: u64) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST,
    };
    // SAFETY: псевдохэндл своего потока. Окно и трей остаются отзывчивыми
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST) };
    let wide = std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma");
    // SAFETY: наличие AVX2 проверено
    let run = |seed| {
        if wide {
            unsafe { block_avx2(seed) }
        } else {
            block(seed)
        }
    };
    let expected = run(seed);
    while !s.stop.load(Ordering::Relaxed) {
        if run(std::hint::black_box(seed)) != expected {
            s.errors.fetch_add(1, Ordering::Relaxed);
        }
        s.blocks.fetch_add(1, Ordering::Relaxed);
    }
}

#[target_feature(enable = "avx2,fma")]
unsafe fn block_avx2(seed: u64) -> u64 {
    block(seed)
}

/// Логистическое отображение: хаотично, поэтому сбой в одном бите меняет весь результат.
#[inline(always)]
fn block(seed: u64) -> u64 {
    let mut x: [f64; 32] =
        std::array::from_fn(|i| 0.1 + (seed % 97) as f64 / 1000.0 + i as f64 / 50.0);
    for _ in 0..4000 {
        for v in &mut x {
            *v = 3.9 * *v * (1.0 - *v);
        }
    }
    x.iter().fold(0, |h, v| h.rotate_left(7) ^ v.to_bits())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn math_is_the_same_on_every_path() {
        assert_eq!(block(5), block(5));
        assert_ne!(block(5), block(6));
        if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            // SAFETY: наличие AVX2 проверено
            assert_eq!(unsafe { block_avx2(5) }, block(5));
        }
    }

    #[test]
    fn short_run_measures() {
        let mut t = Test::start("Тихий".into(), Duration::from_millis(600));
        let r = loop {
            std::thread::sleep(Duration::from_millis(50));
            if let Some(r) = t.sample(Some(60.0), Some(30.0), 4000) {
                break r;
            }
        };
        assert!(r.speed > 0.0 && r.errors == 0, "{r:?}");
        assert_eq!(
            (r.temp, r.watts, r.mhz, r.top_temp),
            (60.0, 30.0, 4000.0, 60.0)
        );
        assert_eq!(t.progress(), 1.0);
    }
}
