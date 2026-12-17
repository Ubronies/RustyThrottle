// Тот же код, что в EXE, без запуска приложения и без административных прав.
#[path = "../src/main.rs"]
pub mod app;
use app::{backend, control, driver, msr, power};
