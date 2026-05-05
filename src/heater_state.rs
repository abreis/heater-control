use crate::{
    memlog,
    task::{
        buzzer::{BuzzerAction, BuzzerChannel},
        ssr_control::SsrDutyDynSender,
    },
};
use alloc::{boxed::Box, format, string::String};
use core::ops::{Deref, DerefMut};
use embassy_sync::{blocking_mutex::raw::NoopRawMutex, mutex::Mutex, watch};
use embassy_time::{Duration, Instant, Timer};
use thiserror::Error;

const HEATER_STATE_WATCHERS: usize = 2;
const CONTROLLER_NOTIFICATION_PATTERN: [BuzzerAction; 3] = [
    BuzzerAction::Beep { ms: 75 },
    BuzzerAction::Pause { ms: 75 },
    BuzzerAction::Beep { ms: 75 },
];

// Remotes must check in periodically or the heater shuts off.
pub const REMOTE_CHECKIN_INTERVAL: Duration = Duration::from_secs(60);
// How often to poll for remote check-ins that have passed their expiry.
pub const REMOTE_EXPIRE_POLL_INTERVAL: Duration = Duration::from_millis(500);

pub type SharedState = &'static Mutex<NoopRawMutex, HeaterControlState>;
pub type HeaterControllerDynReceiver = watch::DynReceiver<'static, HeaterController>;

#[derive(Clone)]
pub struct HeaterControlState {
    duty: u8,
    controller: HeaterController,
    buzzer_channel: BuzzerChannel,
    // If set, broadcasts controller transitions over the watch channel.
    watch: Option<&'static watch::Watch<NoopRawMutex, HeaterController, HEATER_STATE_WATCHERS>>,
}

#[derive(Clone, Debug, Default)]
pub enum HeaterController {
    #[default]
    /// No remote or manual controller is supervising the heater.
    None,

    /// The heater is being controlled by a remote.
    Remote {
        // An identifier for the remote that is actively controlling the heater.
        remote_id: String,
        // Automatically turn off the heater if a remote has not been seen for some time.
        expires: embassy_time::Instant,
    },

    /// The heater is being controlled manually.
    Manual,
}

impl Deref for HeaterControlState {
    type Target = HeaterController;

    fn deref(&self) -> &Self::Target {
        &self.controller
    }
}
impl DerefMut for HeaterControlState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.controller
    }
}

pub fn init(buzzer_channel: BuzzerChannel) -> SharedState {
    let state = HeaterControlState {
        duty: 0,
        controller: HeaterController::default(),
        buzzer_channel,
        watch: None,
    };
    Box::leak(Box::new(Mutex::new(state)))
}

#[allow(dead_code)]
impl HeaterControlState {
    pub fn enable_watch(&mut self) {
        if self.watch.is_none() {
            self.watch = Some(Box::leak(Box::new(watch::Watch::new())));
        }
    }

    // Get a watcher to be notified of controller transitions.
    //
    // Returns None if watching is not enabled, or if the number of watchers is exhausted.
    pub fn watch(&self) -> Option<HeaterControllerDynReceiver> {
        self.watch.map(|watch| watch.dyn_receiver())?
    }

    pub fn is_remote(&self) -> bool {
        matches!(self.controller, HeaterController::Remote { .. })
    }

    pub fn is_manual(&self) -> bool {
        matches!(self.controller, HeaterController::Manual)
    }

    pub fn has_no_controller(&self) -> bool {
        matches!(self.controller, HeaterController::None)
    }

    /// Returns the ID of the currently controlling remote, if any.
    pub fn remote_id(&self) -> Option<&str> {
        if let HeaterController::Remote { remote_id, .. } = &self.controller {
            Some(remote_id.as_str())
        } else {
            None
        }
    }

    /// Clear any active controller.
    ///
    /// This transition is always possible.
    pub fn clear_control(&mut self) {
        let changed = !matches!(self.controller, HeaterController::None);

        self.controller = HeaterController::None;

        if changed && let Some(watch) = self.watch {
            watch.sender().send(self.controller.clone());
        }
    }

    /// Transition to Manual and set a duty cycle.
    ///
    /// This transition is always possible.
    pub fn transition_to_manual(&mut self, heater_duty: u8) {
        let changed = !matches!(self.controller, HeaterController::Manual);

        self.duty = heater_duty;
        self.controller = HeaterController::Manual;

        if changed {
            self.buzzer_channel
                .try_send(&CONTROLLER_NOTIFICATION_PATTERN)
                .ok();

            if let Some(watch) = self.watch {
                watch.sender().send(self.controller.clone());
            }
        }
    }

    /// Updates the duty cycle set by a remote.
    ///
    /// Returns an error if the requesting remote is not the active remote,
    /// which can also happen if it has failed to check in on time.
    pub fn remote_update_duty(
        &mut self,
        remote_id: impl Into<String>,
        heater_duty: u8,
    ) -> Result<(), StateError> {
        match &mut self.controller {
            //
            // Remotes can't grab the heater if it's under manual control.
            HeaterController::Manual => Err(StateError::ManualControl),

            //
            // A new remote announced itself.
            HeaterController::None => {
                // Set the mode to Remote, record the remote's identifier.
                self.controller = HeaterController::Remote {
                    remote_id: remote_id.into(),
                    expires: Instant::now() + REMOTE_CHECKIN_INTERVAL,
                };

                // Update the recorded duty.
                self.duty = heater_duty;

                // Sound the buzzer.
                self.buzzer_channel
                    .try_send(&CONTROLLER_NOTIFICATION_PATTERN)
                    .ok();

                // Notify the state change.
                if let Some(watch) = self.watch {
                    watch.sender().send(self.controller.clone());
                }

                Ok(())
            }

            //
            // Remote update while in remote control state.
            HeaterController::Remote {
                remote_id: current_remote,
                expires,
            } => {
                // See if the requesting remote is the one controlling the heater.
                let remote_id = remote_id.into();
                if *current_remote != remote_id {
                    return Err(StateError::RemoteMismatch);
                }

                // See if the expiry time has elapsed.
                // We use checked_duration_since because if `expires` is in the future, a regular duration
                // calculation would underflow since Duration is unsigned.
                if Instant::now().checked_duration_since(*expires).is_some() {
                    return Err(StateError::RemoteExpired);
                }

                // Update the recorded duty.
                self.duty = heater_duty;

                // Set a new expiry time.
                *expires = Instant::now() + REMOTE_CHECKIN_INTERVAL;

                Ok(())
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Error)]
pub enum StateError {
    #[error("the heater is being controlled by another remote")]
    RemoteMismatch,
    #[error("the heater is being controlled manually")]
    ManualControl,
    #[error("the remote failed to check in and has expired")]
    RemoteExpired,
}

// Periodically checks if a remote has expired, and sets the heater duty to zero.
#[embassy_executor::task]
pub async fn expire_remote(
    ssrcontrol_duty_sender: SsrDutyDynSender,
    memlog: memlog::SharedLogger,
    state: SharedState,
) {
    loop {
        Timer::after(REMOTE_EXPIRE_POLL_INTERVAL).await;

        let mut state = state.lock().await;
        if let HeaterController::Remote { remote_id, expires } = &state.controller {
            let remote_id = remote_id.clone();

            if Instant::now().checked_duration_since(*expires).is_some() {
                ssrcontrol_duty_sender.send(0);
                state.clear_control();
                memlog.warn(format!("remote {remote_id} expired, duty set to 0"));
            }
        }
    }
}
