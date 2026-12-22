//! Связь окна со службой. Служба перезапускается при обновлении и может упасть, поэтому окно
//! подключается снова само, а после каждого приветствия повторяет, чего хочет.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::pipe::{Ask, Lines, Pipe, Tell};
use crate::{service, updater};

// живёт один миг, пока идёт в поток окна
#[allow(clippy::large_enum_variant)]
pub enum News {
    Tell(Tell),
    /// Служба не отвечает уже несколько секунд.
    Lost,
    /// Служба новее окна: пора перезапуститься.
    Newer,
}

/// Просьба и кому сказать, что она ушла.
type Letter = (Ask, Option<Sender<()>>);

#[derive(Clone)]
pub struct Link(Sender<Letter>);

impl Link {
    /// Связь, на том конце которой никого нет.
    pub fn idle() -> Self {
        Self(channel().0)
    }

    pub fn start(on: impl Fn(News) + Send + Sync + 'static) -> Self {
        let (tx, rx) = channel();
        std::thread::spawn(move || keep_talking(&rx, &Arc::new(on)));
        Self(tx)
    }

    pub fn send(&self, a: Ask) {
        let _ = self.0.send((a, None));
    }

    /// Сказать службе, что человек вышел, и убедиться, что она это получит.
    pub fn leave(&self, wait: Duration) {
        let (done, sent) = channel();
        if self.0.send((Ask::Leave, Some(done))).is_ok() {
            let _ = sent.recv_timeout(wait);
        }
    }
}

fn keep_talking(rx: &Receiver<Letter>, on: &Arc<impl Fn(News) + Send + Sync + 'static>) {
    let mut quiet_since = Some(Instant::now());
    loop {
        if let Ok((pipe, lines, version)) = service::greet() {
            if updater::is_newer(&version, env!("CARGO_PKG_VERSION")) {
                return on(News::Newer);
            }
            // служба старее нас — её вот-вот сменит новая
            if version == env!("CARGO_PKG_VERSION") {
                // сразу оборвалось — считаем, что служба так и не ответила
                if talk(&pipe, lines, rx, on) {
                    quiet_since = Some(Instant::now());
                }
            }
        }
        if quiet_since.is_some_and(|t| t.elapsed() > Duration::from_secs(6)) {
            quiet_since = None;
            on(News::Lost);
        }
        // просьбы без связи никому не нужны
        match rx.recv_timeout(Duration::from_millis(500)) {
            Err(RecvTimeoutError::Disconnected) => return,
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Говорить, пока связь не кончится. true — служба что-то сказала.
fn talk(
    pipe: &Pipe,
    mut lines: Lines,
    rx: &Receiver<Letter>,
    on: &Arc<impl Fn(News) + Send + Sync + 'static>,
) -> bool {
    // устарело: после приветствия окно скажет всё заново
    while rx.try_recv().is_ok() {}
    let over = Arc::new(AtomicBool::new(false));
    let reader = {
        let (on, over) = (on.clone(), over.clone());
        std::thread::spawn(move || {
            let mut heard = false;
            while let Ok(t) = lines.next() {
                heard = true;
                on(News::Tell(t));
            }
            over.store(true, Ordering::Release);
            heard
        })
    };
    while !over.load(Ordering::Acquire) {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok((ask, done)) => {
                if pipe.send(&ask).is_err() {
                    break;
                }
                if let Some(d) = done {
                    let _ = d.send(());
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    pipe.hang_up();
    reader.join().unwrap_or(false)
}
