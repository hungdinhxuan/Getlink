#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(target_os = "windows")]
mod browser;
mod desktop;
mod downloads;
mod mirrors;
mod privatebin;
mod queue;
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
mod updater;

fn main() -> eframe::Result {
    desktop::run()
}
