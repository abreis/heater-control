use crate::task::ssr_control::{SsrCommand, SsrCommandPublisher};

// Hysteresis temperature ranges for locking and unlocking the SSR control.
const TEMP_LIMIT_HIGH: f32 = 70.0;
const TEMP_LIMIT_LOW: f32 = 30.0;

fn unimplemented() {
    // // Lock the SSR if the temperature reading exceeds a limit.
    // // Unlock with hysteresis.
    // if let Ok(SensorData { temperature, .. }) = &sensor_reading {
    //     if temperature_exceeded && *temperature < TEMP_LIMIT_LOW {
    //         temperature_exceeded = false;
    //         ssrcontrol_command_sender.publish(SsrCommand::Unlock).await;
    //     } else if !temperature_exceeded && *temperature >= TEMP_LIMIT_HIGH {
    //         temperature_exceeded = true;
    //         ssrcontrol_command_sender.publish(SsrCommand::Lock).await;
    //     }
    // }
}
