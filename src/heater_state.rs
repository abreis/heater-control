use crate::{memlog, task::ssr_control::SsrDutyDynSender};
use alloc::{boxed::Box, format, string::String};
use core::ops::{Deref, DerefMut};
use embassy_sync::{blocking_mutex::raw::NoopRawMutex, mutex::Mutex};
use embassy_time::{Duration, Instant, Timer};
use thiserror::Error;

// Remotes must check in periodically or the heater shuts off.
pub const REMOTE_CHECKIN_INTERVAL: Duration = Duration::from_secs(60);
// How often to poll for remote check-ins that have passed their expiry.
pub const REMOTE_EXPIRE_POLL_INTERVAL: Duration = Duration::from_millis(500);

pub type SharedState = &'static Mutex<NoopRawMutex, HeaterControlState>;

#[derive(Clone, Debug, Default)]
pub struct HeaterControlState {
    duty: u8,
    state: HeaterState,
}

#[derive(Clone, Debug, Default)]
pub enum HeaterState {
    #[default]
    Off,

    // The heater is being controlled by a remote.
    Remote {
        // An identifier for the remote that is actively controlling the heater.
        remote_id: String,
        // Automatically turn off the heater if a remote has not been seen for some time.
        expires: embassy_time::Instant,
    },

    // The heater is being controlled manually.
    Manual,
}

impl Deref for HeaterControlState {
    type Target = HeaterState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}
impl DerefMut for HeaterControlState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

pub fn init() -> SharedState {
    Box::leak(Box::new(Mutex::new(HeaterControlState::default())))
}

#[allow(dead_code)]
impl HeaterControlState {
    pub fn is_remote(&self) -> bool {
        matches!(self.state, HeaterState::Remote { .. })
    }

    pub fn is_manual(&self) -> bool {
        matches!(self.state, HeaterState::Manual)
    }

    pub fn is_off(&self) -> bool {
        matches!(self.state, HeaterState::Off)
    }

    /// Returns the ID of the currently controlling remote, if any.
    pub fn remote_id(&self) -> Option<&str> {
        if let HeaterState::Remote { remote_id, .. } = &self.state {
            Some(remote_id.as_str())
        } else {
            None
        }
    }

    /// Transition to Off.
    ///
    /// This transition is always possible.
    pub fn transition_to_off(&mut self) {
        self.duty = 0;
        self.state = HeaterState::Off
    }

    /// Transition to Manual and set a duty cycle.
    ///
    /// This transition is always possible.
    pub fn transition_to_manual(&mut self, heater_duty: u8) {
        self.duty = heater_duty;
        self.state = HeaterState::Manual;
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
        match &mut self.state {
            // Remotes can't grab the heater if it's under manual control.
            HeaterState::Manual => Err(StateError::ManualControl),

            // A new remote announced itself.
            HeaterState::Off => {
                // Set the mode to Remote, record the remote's identifier.
                self.state = HeaterState::Remote {
                    remote_id: remote_id.into(),
                    expires: Instant::now() + REMOTE_CHECKIN_INTERVAL,
                };

                // Update the recorded duty.
                self.duty = heater_duty;

                Ok(())
            }

            // Remote update while in remote control state.
            HeaterState::Remote {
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
        if let HeaterState::Remote { remote_id, expires } = &state.state {
            let remote_id = remote_id.clone();

            if Instant::now().checked_duration_since(*expires).is_some() {
                ssrcontrol_duty_sender.send(0);
                state.transition_to_off();
                memlog.warn(format!("remote {remote_id} expired, duty set to 0"));
            }
        }
    }
}
