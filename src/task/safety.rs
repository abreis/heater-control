use crate::{
    memlog::SharedLogger,
    task::{
        ssr_control::{SsrCommand, SsrCommandPublisher},
        temp_sensor::TempSensorDynReceiver,
    },
};
use alloc::format;

// Lock the SSR if its temperature reaches this limit.
const SSR_LOCK_TEMP_C: f32 = 70.0;
// Unlock the SSR once it cools below this limit.
const SSR_UNLOCK_TEMP_C: f32 = 30.0;

#[embassy_executor::task]
pub async fn safety(
    mut tempsensor_receiver: TempSensorDynReceiver,
    ssrcontrol_command_sender: SsrCommandPublisher,
    memlog: SharedLogger,
) {
    let mut ssr_locked = false;

    loop {
        let reading = tempsensor_receiver.changed().await;

        match reading.temperature {
            Ok(temperature) => {
                if !ssr_locked && temperature >= SSR_LOCK_TEMP_C {
                    ssr_locked = true;
                    ssrcontrol_command_sender.publish_immediate(SsrCommand::Lock);
                    memlog.warn("safety: overtemperature, ssr locked");
                }

                if ssr_locked && temperature < SSR_UNLOCK_TEMP_C {
                    ssr_locked = false;
                    ssrcontrol_command_sender.publish_immediate(SsrCommand::Unlock);
                    memlog.info("safety: temperature lowered, ssr unlocked");
                }
            }

            Err(error) => {
                memlog.warn(format!("safety: temp read failed: {error:?}"));
            }
        }
    }
}
