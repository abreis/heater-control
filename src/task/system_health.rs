use crate::cpu_usage;
use alloc::boxed::Box;
use embassy_sync::{blocking_mutex::raw::NoopRawMutex, watch};
use embassy_time::{Duration, Timer};
use esp_hal::tsens;
use serde::Serialize;

#[derive(Clone, Copy, Debug, Serialize)]
pub struct SystemHealth {
    pub mcu_temp_c: u8,
    pub cpu_idle_pct: Option<u8>,
    pub trans_psec: Option<u32>,
}

pub type SystemHealthWatch<const WATCHERS: usize> =
    &'static watch::Watch<NoopRawMutex, SystemHealth, WATCHERS>;
pub type SystemHealthDynSender = watch::DynSender<'static, SystemHealth>;
pub type SystemHealthDynReceiver = watch::DynReceiver<'static, SystemHealth>;

pub fn init<const WATCHERS: usize>() -> SystemHealthWatch<WATCHERS> {
    Box::leak(Box::new(watch::Watch::new()))
}

#[embassy_executor::task]
pub async fn system_health(
    onboard_sensor: tsens::TemperatureSensor<'static>,
    health_sender: SystemHealthDynSender,
    interval_secs: Option<u64>,
) {
    let interval_secs = interval_secs.unwrap_or(60);
    let interval = Duration::from_secs(interval_secs);

    loop {
        Timer::after(interval).await;

        let cpu_sample = cpu_usage::sample();
        let cpu_idle_pct = cpu_sample.map(|s| s.idle_percent);
        let trans_psec = cpu_sample.map(|s| s.transitions / interval_secs as u32);

        let health = SystemHealth {
            mcu_temp_c: onboard_sensor.get_temperature().to_celsius() as u8,
            cpu_idle_pct,
            trans_psec,
        };

        health_sender.send(health);
    }
}
