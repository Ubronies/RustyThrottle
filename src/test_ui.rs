//! Окна в тестах: программный рендер в память, без окон Windows.
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use std::cell::RefCell;
use std::rc::Rc;

thread_local! {
    static LAST: RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { RefCell::new(None) };
}

struct Headless;
impl slint::platform::Platform for Headless {
    fn create_window_adapter(
        &self,
    ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
        let w = MinimalSoftwareWindow::new(Default::default());
        LAST.with(|l| *l.borrow_mut() = Some(w.clone()));
        Ok(w)
    }
}

/// Вызвать до создания первого окна.
pub fn init() {
    let _ = slint::platform::set_platform(Box::new(Headless));
}

/// Последнее созданное окно размером `w`×`h` логических точек — в картинку PPM двойного размера.
pub fn save(path: &str, w: u32, h: u32) {
    let (w, h) = (w * 2, h * 2);
    slint::platform::update_timers_and_animations();
    let mut buf = vec![PremultipliedRgbaColor::default(); (w * h) as usize];
    LAST.with(|l| {
        let l = l.borrow();
        let win = l.as_ref().expect("окно не создано");
        win.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor: 2.0 });
        win.set_size(slint::PhysicalSize::new(w, h));
        win.request_redraw();
        win.draw_if_needed(|r| {
            r.render(&mut buf, w as usize);
        });
    });
    let mut f = format!("P6 {w} {h} 255\n").into_bytes();
    f.extend(buf.iter().flat_map(|p| [p.red, p.green, p.blue]));
    std::fs::write(path, f).unwrap();
}
