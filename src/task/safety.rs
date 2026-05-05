use crate::{
    memlog::SharedLogger,
    task::{
        buzzer::{BuzzerAction, BuzzerChannel},
        ssr_control::{SsrCommand, SsrCommandPublisher},
        temp_sensor::{
            CHECKSUM_RETRIES, SENSOR_MEASUREMENT_TIME, TEMP_READING_INTERVAL, TempSensorDynReceiver,
        },
    },
};
use embassy_time::{Duration, Instant, with_timeout};

// Lock the SSR if its temperature reaches this limit.
const SSR_LOCK_TEMP_C: f32 = 70.0;
// Unlock the SSR once it cools below this limit.
const SSR_UNLOCK_TEMP_C: f32 = 30.0;
const SSR_LOCKED_PATTERN: [BuzzerAction; 3] = [
    BuzzerAction::Beep { ms: 400 },
    BuzzerAction::Pause { ms: 200 },
    BuzzerAction::Beep { ms: 400 },
];

#[embassy_executor::task]
pub async fn safety(
    mut tempsensor_receiver: TempSensorDynReceiver,
    ssrcontrol_command_sender: SsrCommandPublisher,
    buzzer_channel: BuzzerChannel,
    memlog: SharedLogger,
) {
    let missing_temp_window =
        4 * (TEMP_READING_INTERVAL + SENSOR_MEASUREMENT_TIME * (CHECKSUM_RETRIES as u32));
    let mut missing_temp_deadline = Instant::now() + missing_temp_window;
    let mut ssr_locked = false;

    loop {
        let timeout = {
            let now = Instant::now();
            if missing_temp_deadline <= now {
                Duration::from_millis(0)
            } else {
                missing_temp_deadline - now
            }
        };

        match with_timeout(timeout, tempsensor_receiver.changed()).await {
            Ok(reading) => {
                if let Ok(temp_c) = reading.temperature {
                    missing_temp_deadline = reading.timestamp + missing_temp_window;

                    if !ssr_locked && temp_c >= SSR_LOCK_TEMP_C {
                        ssr_locked = true;
                        ssrcontrol_command_sender.publish_immediate(SsrCommand::Lock);
                        buzzer_channel.try_send(&SSR_LOCKED_PATTERN).ok();
                        memlog.warn("safety: overtemperature, ssr locked");
                    }

                    if ssr_locked && temp_c < SSR_UNLOCK_TEMP_C {
                        ssr_locked = false;
                        ssrcontrol_command_sender.publish_immediate(SsrCommand::Unlock);
                        memlog.info("safety: temperature decreasing, ssr unlocked");
                    }
                }
            }

            Err(_timeout) => {
                missing_temp_deadline = Instant::now() + missing_temp_window;

                if !ssr_locked {
                    ssr_locked = true;
                    ssrcontrol_command_sender.publish_immediate(SsrCommand::Lock);
                    buzzer_channel.try_send(&SSR_LOCKED_PATTERN).ok();
                    memlog.warn("safety: no valid temperature updates, ssr locked");
                }
            }
        }
    }
}
