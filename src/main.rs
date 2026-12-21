// Программа без консольного окна; всё остальное — в библиотеке, чтобы тесты не собирали её дважды.
#![windows_subsystem = "windows"]

fn main() {
    rusty_throttle::run();
}
